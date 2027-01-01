//! Optionele SG-Ready-adapter: vier standen via twee potential-vrije relais.
//!
//! Rust-port van `hems/adapters/sg_ready.py`. De relais worden geschakeld via
//! twee Home Assistant-`switch`-entiteiten (of configureerbare services).
//! Er is geen terugkoppeling van de warmtepomp zelf; de adapter is daarom een
//! "zwakke" adapter: bij een fout gaat de gezondheid naar DEGRADED/OFFLINE en
//! blijft de rest van het HEMS draaien.
//!
//! Standaard waarheidstabel (configureerbaar met `options.mode_relays`):
//!
//! | stand | betekenis | relais 1 | relais 2 |
//! | --- | --- | --- | --- |
//! | 1 | blokkeren | uit | uit |
//! | 2 | normaal | uit | aan |
//! | 3 | boost | aan | uit |
//! | 4 | nood | aan | aan |

use crate::base::{make_state, Adapter, AdapterCore, AdapterSnapshot};
use async_trait::async_trait;
use hems_core::config::AdapterConfig;
use hems_core::domain::{
    AssetConfig, AssetKind, CommandAction, CommandResult, ControlCommand, DeviceHealth,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_MODE_RELAYS: [(i64, (bool, bool)); 4] = [
    (1, (false, false)),
    (2, (false, true)),
    (3, (true, false)),
    (4, (true, true)),
];

#[derive(Debug)]
struct RelayState {
    mode: i64,
    relay_1: bool,
    relay_2: bool,
}

pub struct SgReadyAdapter {
    core: Arc<AdapterCore>,
    url: String,
    token: String,
    timeout_s: f64,
    verify_ssl: bool,
    relay_entities: HashMap<i64, String>,
    services: Map<String, Value>,
    mode_relays: HashMap<i64, (bool, bool)>,
    configured: bool,
    state: tokio::sync::Mutex<RelayState>,
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(text) => !text.is_empty(),
        Value::Null => false,
        _ => true,
    }
}

/// Port van `_parse_mode_relays`: lees een optionele tabel `stand -> [r1, r2]`.
fn parse_mode_relays(raw: Option<&Value>) -> HashMap<i64, (bool, bool)> {
    let mut modes: HashMap<i64, (bool, bool)> = DEFAULT_MODE_RELAYS.into_iter().collect();
    let Some(entries) = raw.and_then(Value::as_object) else {
        return modes;
    };
    for (key, value) in entries {
        let Ok(state) = key.parse::<i64>() else {
            continue;
        };
        if !modes.contains_key(&state) {
            continue;
        }
        let Some(pair) = value.as_array() else {
            continue;
        };
        if pair.len() != 2 {
            continue;
        }
        modes.insert(state, (truthy(&pair[0]), truthy(&pair[1])));
    }
    modes
}

fn relay_entities_from(options: &Map<String, Value>) -> HashMap<i64, String> {
    let mut entities = HashMap::new();
    let Some(raw) = options.get("entities").and_then(Value::as_object) else {
        return entities;
    };
    for (index, primary, alias) in [
        (1, "relay_1", "sg_ready_relay_1"),
        (2, "relay_2", "sg_ready_relay_2"),
    ] {
        let entity = raw
            .get(primary)
            .or_else(|| raw.get(alias))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if let Some(entity) = entity {
            entities.insert(index, entity.to_string());
        }
    }
    entities
}

/// Bouw de SG-Ready-adapter uit de configuratie.
pub fn build(
    adapter_config: &AdapterConfig,
    assets: Vec<AssetConfig>,
    _tz: chrono_tz::Tz,
) -> SgReadyAdapter {
    let core = Arc::new(AdapterCore::new(
        &adapter_config.id,
        &adapter_config.options,
        assets,
    ));
    let url = core.option_str("url").trim_end_matches('/').to_string();
    let token = core.option_str("token");
    let timeout_s = core.option_float("timeout_s", 5.0).max(0.5);
    let verify_ssl = core.option_bool("verify_ssl", true);
    let relay_entities = relay_entities_from(&core.options);
    let services = core
        .options
        .get("services")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mode_relays = parse_mode_relays(core.options.get("mode_relays"));
    let configured = !relay_entities.is_empty();
    if url.is_empty() && !configured {
        core.set_health(DeviceHealth::Unknown, "SG-Ready niet geconfigureerd");
    } else {
        core.set_health(DeviceHealth::Unknown, "SG-Ready klaar; wacht op commando");
    }
    SgReadyAdapter {
        core,
        url,
        token,
        timeout_s,
        verify_ssl,
        relay_entities,
        services,
        mode_relays,
        configured,
        state: tokio::sync::Mutex::new(RelayState {
            mode: 2,
            relay_1: false,
            relay_2: true,
        }),
    }
}

impl SgReadyAdapter {
    fn failure(&self, command: &ControlCommand, message: &str) -> CommandResult {
        self.core.warning(message);
        self.core.result(command, false, false, message)
    }

    fn configured(&self) -> bool {
        self.configured
    }

    async fn set_relay(&self, index: i64, on: bool) -> Result<(), String> {
        let Some(entity) = self.relay_entities.get(&index) else {
            if !self.url.is_empty() {
                return Err(format!("geen entiteit voor SG-Ready-relais {index}"));
            }
            return Err(format!("geen relais {index} geconfigureerd"));
        };
        let key = format!("relay_{index}_{}", if on { "on" } else { "off" });
        let (domain, service_name) = self
            .services
            .get(&key)
            .and_then(Value::as_object)
            .and_then(|service| {
                let domain = service.get("domain").and_then(Value::as_str)?;
                let name = service.get("service").and_then(Value::as_str)?;
                if domain.is_empty() || name.is_empty() {
                    None
                } else {
                    Some((domain.to_string(), name.to_string()))
                }
            })
            .unwrap_or_else(|| {
                (
                    "switch".to_string(),
                    if on { "turn_on" } else { "turn_off" }.to_string(),
                )
            });
        if self.url.is_empty() || self.token.is_empty() {
            return Err("Home Assistant-url of token ontbreekt".to_string());
        }
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs_f64(self.timeout_s))
            .redirect(reqwest::redirect::Policy::none());
        if !self.verify_ssl {
            builder = builder.danger_accept_invalid_certs(true);
        }
        let client = builder.build().map_err(|err| format!("HA-client: {err}"))?;
        let endpoint = format!(
            "{}/api/services/{}/{}",
            self.url.trim_end_matches('/'),
            domain,
            service_name
        );
        let response = client
            .post(&endpoint)
            .bearer_auth(&self.token)
            .json(&json!({"entity_id": entity}))
            .send()
            .await
            .map_err(|err| err.to_string())?;
        let status = response.status().as_u16();
        if status >= 400 {
            return Err(format!("POST {domain}.{service_name} gaf HTTP {status}"));
        }
        Ok(())
    }
}

#[async_trait]
impl Adapter for SgReadyAdapter {
    fn adapter_type(&self) -> &'static str {
        "sg_ready"
    }

    fn core(&self) -> &AdapterCore {
        &self.core
    }

    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        if !self.configured() && self.url.is_empty() {
            self.core
                .set_health(DeviceHealth::Unknown, "SG-Ready niet geconfigureerd");
            self.core
                .warning("SG-Ready: geen HA-url/token of callables; adapter is uitgeschakeld");
            return Ok(());
        }
        if !self.url.is_empty() && self.token.is_empty() {
            self.core
                .set_health(DeviceHealth::Unknown, "SG-Ready: token ontbreekt");
            self.core
                .warning("SG-Ready: token ontbreekt; schrijven is uitgeschakeld");
            return Ok(());
        }
        self.core
            .set_health(DeviceHealth::Unknown, "SG-Ready klaar; wacht op commando");
        Ok(())
    }

    async fn stop(self: Arc<Self>) -> anyhow::Result<()> {
        self.core
            .set_health(DeviceHealth::Offline, "SG-Ready gestopt");
        Ok(())
    }

    async fn read(&self) -> AdapterSnapshot {
        let state = self.state.lock().await;
        let online = self.core.health() == DeviceHealth::Online;
        let mut states = Vec::new();
        for asset in self.core.assets_of_kind(AssetKind::HeatPump) {
            states.push(make_state(
                &self.core,
                asset,
                0.0,
                None,
                None,
                None,
                None,
                None,
                asset.phase,
                Some(online),
                &format!("SG-Ready stand {}", state.mode),
                json!({
                    "sg_ready_state": state.mode,
                    "relay_1": state.relay_1,
                    "relay_2": state.relay_2,
                    "configured": self.configured,
                }),
            ));
        }
        drop(state);
        let mut warnings: Vec<String> = Vec::new();
        if !self.configured && self.url.is_empty() {
            warnings.push("SG-Ready is niet geconfigureerd".to_string());
        }
        for warning in self.core.warnings() {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        AdapterSnapshot {
            states,
            meter: None,
            warnings,
        }
    }

    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        // De plugin adverteert zowel SET_ON_OFF als SG_READY. De Python-adapter
        // weigerde SET_ON_OFF terwijl het manifest die actie wel aanbiedt; hier
        // wordt aan/uit vertaald naar de veilige standen 2 (normaal) en
        // 1 (blokkeren), zodat planner, dead-man en taken alle drie werken.
        let state = match command.action {
            CommandAction::SgReady => {
                let Some(raw) = command.value else {
                    return self.failure(command, "SG_READY zonder stand");
                };
                if !raw.is_finite() {
                    return self.failure(command, "ongeldige SG-Ready-stand");
                }
                let state = raw.round() as i64;
                if !self.mode_relays.contains_key(&state) {
                    return self.failure(command, "SG-Ready stand moet 1..4 zijn");
                }
                state
            }
            CommandAction::SetOnOff => {
                let Some(raw) = command.value else {
                    return self.failure(command, "SET_ON_OFF zonder waarde");
                };
                if raw > 0.0 {
                    2
                } else {
                    1
                }
            }
            other => {
                return self.failure(
                    command,
                    &format!(
                        "SG-Ready ondersteunt alleen SG_READY en SET_ON_OFF, niet '{}'",
                        other.as_str()
                    ),
                )
            }
        };
        if !self.configured && self.url.is_empty() {
            return self.core.result(
                command,
                false,
                false,
                "SG-Ready is niet geconfigureerd (geen relais/callables)",
            );
        }
        let desired = self.mode_relays[&state];
        for (index, on) in [(1i64, desired.0), (2i64, desired.1)] {
            if let Err(error) = self.set_relay(index, on).await {
                self.core.set_health(
                    DeviceHealth::Degraded,
                    &format!("SG-Ready-relais faalde: {error}"),
                );
                return self.core.result(
                    command,
                    false,
                    false,
                    &format!("relais zetten faalde: {error}"),
                );
            }
            let mut relay = self.state.lock().await;
            if index == 1 {
                relay.relay_1 = on;
            } else {
                relay.relay_2 = on;
            }
        }
        {
            let mut relay = self.state.lock().await;
            relay.mode = state;
        }
        self.core
            .set_health(DeviceHealth::Online, &format!("SG-Ready stand {state}"));
        self.core.emit(
            "state",
            &command.asset_id,
            json!({
                "sg_ready_state": state,
                "relay_1": desired.0,
                "relay_2": desired.1,
            }),
        );
        self.core.result(
            command,
            true,
            true,
            &format!(
                "SG-Ready stand {state} (relais {}/{})",
                if desired.0 { 1 } else { 0 },
                if desired.1 { 1 } else { 0 }
            ),
        )
    }

    fn diagnostics(&self) -> Value {
        let state = self
            .state
            .try_lock()
            .map(|value| (value.mode, value.relay_1, value.relay_2))
            .unwrap_or((0, false, false));
        self.core.diagnostics(
            self.adapter_type(),
            json!({
                "sg_ready_state": state.0,
                "relay_1": state.1,
                "relay_2": state.2,
                "configured": self.configured,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use hems_core::domain::ControlSource;

    fn adapter_config(port: u16, options_extra: Value) -> AdapterConfig {
        let mut config = AdapterConfig::default();
        config.id = "sg".into();
        config.adapter_type = "sg_ready".into();
        config.enabled = true;
        config
            .options
            .insert("url".into(), json!(format!("http://127.0.0.1:{port}")));
        config.options.insert("token".into(), json!("GEHEIM"));
        config.options.insert(
            "entities".into(),
            json!({"relay_1": "switch.sg1", "relay_2": "switch.sg2"}),
        );
        if let Some(extra) = options_extra.as_object() {
            for (key, value) in extra {
                config.options.insert(key.clone(), value.clone());
            }
        }
        config
    }

    fn heat_pump() -> AssetConfig {
        serde_json::from_value(json!({
            "id": "heat_pump",
            "name": "Warmtepomp",
            "kind": "heat_pump",
            "adapter": "sg",
            "capabilities": ["set_on_off", "sg_ready", "read_temperature"]
        }))
        .unwrap()
    }

    fn command(action: CommandAction, value: Option<f64>) -> ControlCommand {
        ControlCommand {
            asset_id: "heat_pump".into(),
            action,
            value,
            mode: "setpoint".into(),
            payload: Default::default(),
            source: ControlSource::User,
            reason: "test".into(),
            valid_until: None,
            created_at: Utc::now(),
            command_id: "cmd-1".into(),
        }
    }

    #[test]
    fn parses_default_and_custom_mode_table() {
        let defaults = parse_mode_relays(None);
        assert_eq!(defaults[&1], (false, false));
        assert_eq!(defaults[&2], (false, true));
        assert_eq!(defaults[&3], (true, false));
        assert_eq!(defaults[&4], (true, true));
        let custom = parse_mode_relays(Some(&json!({
            "1": [true, true],
            "2": [false, false],
            "5": [true, true],
            "3": "onzin"
        })));
        assert_eq!(custom[&1], (true, true));
        assert_eq!(custom[&2], (false, false));
        assert_eq!(custom[&3], (true, false));
        assert_eq!(custom.len(), 4);
    }

    #[tokio::test]
    async fn sg_ready_sets_both_relays_via_home_assistant() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let read = stream.read(&mut chunk).unwrap();
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buffer);
                    if let Some(position) = text.find("\r\n\r\n") {
                        let headers = &text[..position];
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let lower = line.to_lowercase();
                                lower
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buffer.len() >= position + 4 + length {
                            break;
                        }
                    }
                }
                requests.push(String::from_utf8_lossy(&buffer).to_string());
                let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]";
                stream.write_all(response.as_bytes()).unwrap();
            }
            requests
        });
        let config = adapter_config(port, json!({}));
        let adapter = Arc::new(build(
            &config,
            vec![heat_pump()],
            "Europe/Amsterdam".parse().unwrap(),
        ));
        Arc::clone(&adapter).start().await.unwrap();
        let initial = adapter.read().await;
        assert_eq!(initial.states.len(), 1);
        assert_eq!(initial.states[0].extra["sg_ready_state"], json!(2));
        assert_eq!(initial.states[0].extra["relay_1"], json!(false));
        assert_eq!(initial.states[0].extra["relay_2"], json!(true));
        assert_eq!(initial.states[0].online, false);

        let result = adapter
            .apply(&command(CommandAction::SgReady, Some(4.0)))
            .await;
        assert!(result.ok, "{}", result.message);
        assert!(result.applied);
        assert_eq!(result.message, "SG-Ready stand 4 (relais 1/1)");

        // SET_ON_OFF uit -> stand 1 (blokkeren): beide relais uit.
        let result = adapter
            .apply(&command(CommandAction::SetOnOff, Some(0.0)))
            .await;
        assert!(result.ok, "{}", result.message);
        assert_eq!(result.message, "SG-Ready stand 1 (relais 0/0)");
        let requests = handle.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(
            requests[0].starts_with("POST /api/services/switch/turn_on HTTP/1.1"),
            "{}",
            requests[0]
        );
        assert!(requests[0]
            .to_lowercase()
            .contains("authorization: bearer geheim"));
        assert!(
            requests[0].contains("\"entity_id\":\"switch.sg1\""),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].contains("\"entity_id\":\"switch.sg2\""),
            "{}",
            requests[1]
        );
        assert!(
            requests[2].starts_with("POST /api/services/switch/turn_off HTTP/1.1"),
            "{}",
            requests[2]
        );
        assert!(
            requests[3].starts_with("POST /api/services/switch/turn_off HTTP/1.1"),
            "{}",
            requests[3]
        );
        assert!(
            requests[2].contains("\"entity_id\":\"switch.sg1\""),
            "{}",
            requests[2]
        );
        assert!(
            requests[3].contains("\"entity_id\":\"switch.sg2\""),
            "{}",
            requests[3]
        );

        let after = adapter.read().await;
        assert_eq!(after.states[0].extra["sg_ready_state"], json!(1));
        assert_eq!(after.states[0].extra["relay_1"], json!(false));
        assert_eq!(after.states[0].extra["relay_2"], json!(false));
        assert_eq!(after.states[0].online, true);
        assert_eq!(adapter.health(), DeviceHealth::Online);
    }

    #[tokio::test]
    async fn sg_ready_rejects_invalid_commands_and_reports_unconfigured() {
        let config = adapter_config(1, json!({}));
        let adapter = Arc::new(build(
            &config,
            vec![heat_pump()],
            "Europe/Amsterdam".parse().unwrap(),
        ));
        // Ongeldige stand 0 en 5 (de manifest-modi zijn 1..4).
        let invalid = adapter
            .apply(&command(CommandAction::SgReady, Some(0.0)))
            .await;
        assert!(!invalid.ok);
        assert_eq!(invalid.message, "SG-Ready stand moet 1..4 zijn");
        let invalid = adapter
            .apply(&command(CommandAction::SgReady, Some(5.0)))
            .await;
        assert!(!invalid.ok);
        let missing = adapter.apply(&command(CommandAction::SgReady, None)).await;
        assert_eq!(missing.message, "SG_READY zonder stand");
        let missing_on_off = adapter.apply(&command(CommandAction::SetOnOff, None)).await;
        assert_eq!(missing_on_off.message, "SET_ON_OFF zonder waarde");
        let wrong_action = adapter
            .apply(&command(CommandAction::SetCurrent, Some(6.0)))
            .await;
        assert!(!wrong_action.ok);
        assert!(wrong_action.message.contains("SG_READY en SET_ON_OFF"));
        let mut unconfigured = AdapterConfig::default();
        unconfigured.id = "sg".into();
        unconfigured.adapter_type = "sg_ready".into();
        let adapter = build(
            &unconfigured,
            vec![heat_pump()],
            "Europe/Amsterdam".parse().unwrap(),
        );
        let result = adapter
            .apply(&command(CommandAction::SgReady, Some(2.0)))
            .await;
        assert!(!result.ok);
        assert_eq!(
            result.message,
            "SG-Ready is niet geconfigureerd (geen relais/callables)"
        );
        let snapshot = adapter.read().await;
        assert_eq!(snapshot.warnings, vec!["SG-Ready is niet geconfigureerd"]);
    }
}
