//! Zigbee2MQTT-adapter voor slimme stekkers, schakelaars en energiemeters.
//!
//! Rust-port van `hems/plugins/zigbee2mqtt/adapter.py`, `mapping.py` en
//! `plugin.py`: verbindt met een MQTT-broker, abonneert op het state-,
//! availability- en bridge-topic van één Zigbee2MQTT-apparaat en vertaalt de
//! payload naar HEMS-waarden. Schakelen gebeurt via `SET_ON_OFF` → een JSON-
//! publicatie op het state-topic met bevestiging binnen 5 seconden.

use crate::base::{make_state, Adapter, AdapterCore, AdapterSnapshot};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hems_core::config::AdapterConfig;
use hems_core::domain::{
    AssetConfig, Capability, CommandAction, CommandResult, ControlCommand, DeviceHealth,
};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS, TlsConfiguration, Transport};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Maximale wachttijd voor de bevestiging van een schakelactie (zoals Python).
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);

/// Timeout van de live preview van de wizard.
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(4);

// ---------------------------------------------------------------------------
// Mapping: payloads en topics (port van `mapping.py`)
// ---------------------------------------------------------------------------

pub fn state_topic(base_topic: &str, friendly_name: &str) -> String {
    format!(
        "{}/{}",
        base_topic.trim_end_matches('/'),
        friendly_name.trim()
    )
}

pub fn availability_topic(base_topic: &str, friendly_name: &str) -> String {
    format!("{}/availability", state_topic(base_topic, friendly_name))
}

/// Parse een JSON-object; ongeldige JSON of een niet-object geeft een lege map.
pub fn parse_payload(raw: &[u8]) -> Map<String, Value> {
    let text = String::from_utf8_lossy(raw);
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Numerieke waarde uit een payload; strings zoals `"12.5"` tellen ook mee.
pub fn number(data: &Map<String, Value>, key: &str) -> Option<f64> {
    match data.get(key)? {
        Value::Number(value) => value.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// Schakelaarstand uit een payload: bool, getal, of tekst ON/OPEN/TRUE/1.
pub fn switch_on(data: &Map<String, Value>, field: &str) -> Option<bool> {
    match data.get(field)? {
        Value::Bool(value) => Some(*value),
        Value::Number(value) => Some(value.as_f64().map(|v| v != 0.0).unwrap_or(false)),
        Value::Null => None,
        Value::String(text) => Some(matches!(
            text.trim().to_uppercase().as_str(),
            "ON" | "OPEN" | "TRUE" | "1"
        )),
        _ => Some(false),
    }
}

/// `online` (hoofdletterongevoelig) op een niet-leeg topic.
pub fn availability_online(topic: &str, payload: &[u8]) -> bool {
    if topic.is_empty() {
        return false;
    }
    let text = String::from_utf8_lossy(payload);
    text.trim().eq_ignore_ascii_case("online")
}

// ---------------------------------------------------------------------------
// Configuratie
// ---------------------------------------------------------------------------

fn value_as_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn option_int(options: &Map<String, Value>, key: &str, default: i64) -> i64 {
    match options.get(key) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(default),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| text.trim().parse::<f64>().ok().map(|value| value as i64))
            .unwrap_or(default),
        _ => default,
    }
}

fn option_float(options: &Map<String, Value>, key: &str, default: f64) -> f64 {
    match options.get(key) {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(default),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok().unwrap_or(default),
        _ => default,
    }
}

fn option_bool(options: &Map<String, Value>, key: &str, default: bool) -> bool {
    match options.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(text)) => match text.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "ja" | "on" | "aan" => true,
            "0" | "false" | "no" | "nee" | "off" | "uit" => false,
            _ => default,
        },
        _ => default,
    }
}

/// Effectieve opties van de adapter (optiewaarden uit `assets[0].options`
/// hebben voor enkele velden voorrang, net als in de Python-adapter).
#[derive(Debug, Clone)]
struct ZigbeeConfig {
    host: String,
    port: u16,
    username: String,
    password: String,
    tls: bool,
    tls_insecure: bool,
    base_topic: String,
    friendly_name: String,
    state_topic: String,
    state_field: String,
    power_field: String,
    energy_field: String,
    current_field: String,
    stale_after_s: f64,
}

impl ZigbeeConfig {
    fn from_options(options: &Map<String, Value>, assets: &[AssetConfig]) -> Self {
        let asset_options = assets.first().map(|asset| &asset.options);
        let host = options
            .get("host")
            .and_then(value_as_text)
            .unwrap_or_default()
            .trim()
            .to_string();
        let port = option_int(options, "port", 1883).clamp(1, u16::MAX as i64) as u16;
        let username = options
            .get("username")
            .and_then(value_as_text)
            .unwrap_or_default();
        let password = options
            .get("password")
            .and_then(value_as_text)
            .unwrap_or_default();
        let tls = option_bool(options, "tls", false);
        let tls_insecure = option_bool(options, "tls_insecure", false);

        let base_raw = options
            .get("base_topic")
            .and_then(value_as_text)
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| "zigbee2mqtt".to_string());
        let base_topic = base_raw.trim().trim_end_matches('/').to_string();
        let base_topic = if base_topic.is_empty() {
            "zigbee2mqtt".to_string()
        } else {
            base_topic
        };

        let friendly_name = options
            .get("friendly_name")
            .and_then(value_as_text)
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .or_else(|| {
                asset_options
                    .and_then(|options| options.get("friendly_name"))
                    .and_then(value_as_text)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty())
            })
            .unwrap_or_default();

        let explicit_state_topic = options
            .get("state_topic")
            .and_then(value_as_text)
            .filter(|text| !text.is_empty())
            .or_else(|| {
                asset_options
                    .and_then(|options| options.get("state_topic"))
                    .and_then(value_as_text)
                    .filter(|text| !text.is_empty())
            });
        let state_topic =
            explicit_state_topic.unwrap_or_else(|| state_topic(&base_topic, &friendly_name));

        let pick = |key: &str, default: &str| -> String {
            asset_options
                .and_then(|options| options.get(key))
                .and_then(value_as_text)
                .filter(|text| !text.is_empty())
                .or_else(|| {
                    options
                        .get(key)
                        .and_then(value_as_text)
                        .filter(|text| !text.is_empty())
                })
                .unwrap_or_else(|| default.to_string())
        };

        ZigbeeConfig {
            host,
            port,
            username,
            password,
            tls,
            tls_insecure,
            base_topic,
            friendly_name,
            state_topic,
            state_field: pick("state_field", "state"),
            power_field: pick("power_field", "power"),
            energy_field: pick("energy_field", "energy"),
            current_field: pick("current_field", "current"),
            stale_after_s: option_float(options, "stale_after_s", 300.0).max(30.0),
        }
    }
}

// ---------------------------------------------------------------------------
// TLS
// ---------------------------------------------------------------------------

/// Certificaatverificatie uitschakelen voor `tls_insecure` (zoals paho's
/// `tls_insecure_set(True)`): de handtekening van de server wordt nog wel
/// gecontroleerd, de certificaatketen en hostnaam niet.
#[derive(Debug)]
struct NoCertificateVerification;

impl rumqttc::tokio_rustls::rustls::client::danger::ServerCertVerifier
    for NoCertificateVerification
{
    fn verify_server_cert(
        &self,
        _end_entity: &rumqttc::tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rumqttc::tokio_rustls::rustls::pki_types::CertificateDer<'_>],
        _server_name: &rumqttc::tokio_rustls::rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rumqttc::tokio_rustls::rustls::pki_types::UnixTime,
    ) -> Result<
        rumqttc::tokio_rustls::rustls::client::danger::ServerCertVerified,
        rumqttc::tokio_rustls::rustls::Error,
    > {
        Ok(rumqttc::tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rumqttc::tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        dss: &rumqttc::tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        rumqttc::tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        rumqttc::tokio_rustls::rustls::Error,
    > {
        let provider = rumqttc::tokio_rustls::rustls::crypto::ring::default_provider();
        rumqttc::tokio_rustls::rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rumqttc::tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        dss: &rumqttc::tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        rumqttc::tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        rumqttc::tokio_rustls::rustls::Error,
    > {
        let provider = rumqttc::tokio_rustls::rustls::crypto::ring::default_provider();
        rumqttc::tokio_rustls::rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rumqttc::tokio_rustls::rustls::SignatureScheme> {
        rumqttc::tokio_rustls::rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn tls_transport(insecure: bool) -> Result<Transport, String> {
    let provider = rumqttc::tokio_rustls::rustls::crypto::ring::default_provider();
    let builder =
        rumqttc::tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?;
    if !insecure {
        // Niet `TlsConfiguration::default()` gebruiken: dat paniekt in
        // rumqttc 0.24 als de systeemcertificaatstore niet geladen kan worden
        // (bijvoorbeeld in een sandbox of container). Hier wordt zo'n fout een
        // gewone foutmelding en valt de adapter terug op de Mozilla-roots.
        let config = builder
            .with_root_certificates(tls_root_store())
            .with_no_client_auth();
        return Ok(Transport::Tls(TlsConfiguration::Rustls(Arc::new(config))));
    }
    let config = builder
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoCertificateVerification))
        .with_no_client_auth();
    Ok(Transport::Tls(TlsConfiguration::Rustls(Arc::new(config))))
}

fn tls_root_store() -> rumqttc::tokio_rustls::rustls::RootCertStore {
    let mut roots = rumqttc::tokio_rustls::rustls::RootCertStore::empty();
    match rustls_native_certs::load_native_certs() {
        Ok(certs) => {
            for cert in certs {
                let _ = roots.add(cert);
            }
        }
        Err(error) => {
            tracing::warn!(
                "Zigbee2MQTT: systeemcertificaten konden niet geladen worden ({error}); Mozilla-roots worden gebruikt"
            );
        }
    }
    if roots.is_empty() {
        roots.roots = webpki_roots::TLS_SERVER_ROOTS.to_vec();
    }
    roots
}

fn mqtt_options(
    client_id: &str,
    config: &ZigbeeConfig,
    keep_alive_s: u64,
) -> Result<MqttOptions, String> {
    if config.host.is_empty() {
        return Err("MQTT-host ontbreekt".to_string());
    }
    let mut options = MqttOptions::new(client_id.to_string(), config.host.clone(), config.port);
    options.set_keep_alive(Duration::from_secs(keep_alive_s));
    if !config.username.is_empty() {
        options.set_credentials(config.username.clone(), config.password.clone());
    }
    if config.tls {
        if config.tls_insecure {
            tracing::warn!(
                "Zigbee2MQTT {}: tls_insecure is ingeschakeld; het servercertificaat wordt niet gevalideerd",
                client_id
            );
        }
        options.set_transport(tls_transport(config.tls_insecure)?);
    }
    Ok(options)
}

/// Stel de verbindingstimeout in op de eventloop (rumqttc gebruikt standaard
/// 5 seconden; de preview moet een onbereikbare broker eerder melden).
fn set_connect_timeout(connection: &mut rumqttc::EventLoop, connect_timeout_s: u64) {
    let mut network = rumqttc::NetworkOptions::new();
    network.set_connection_timeout(connect_timeout_s);
    connection.set_network_options(network);
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ZigbeeState {
    values: Map<String, Value>,
    last_message: Option<DateTime<Utc>>,
    connected: bool,
    available: bool,
    last_error: String,
}

impl Default for ZigbeeState {
    fn default() -> Self {
        Self {
            values: Map::new(),
            last_message: None,
            connected: false,
            // Zoals Python: `_available` start op True en wordt pas aangepast
            // door een bridge-/availability-bericht.
            available: true,
            last_error: String::new(),
        }
    }
}

pub struct Zigbee2MqttAdapter {
    core: Arc<AdapterCore>,
    config: ZigbeeConfig,
    state: Mutex<ZigbeeState>,
    client: Mutex<Option<AsyncClient>>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    stop: AtomicBool,
}

impl Zigbee2MqttAdapter {
    fn failure(&self, command: &ControlCommand, message: &str) -> CommandResult {
        self.core.result(command, false, false, message)
    }

    fn state_recency(&self) -> (bool, bool, bool, Option<DateTime<Utc>>) {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let recent = state
            .last_message
            .map(|last| {
                (Utc::now() - last).num_milliseconds() as f64 / 1000.0 <= self.config.stale_after_s
            })
            .unwrap_or(false);
        (state.connected, state.available, recent, state.last_message)
    }

    /// Werk de gezondheid bij op basis van verbinding, availability en de
    /// ouderdom van het laatste state-bericht.
    fn refresh_health(&self) {
        let (connected, available, recent, _) = self.state_recency();
        if !connected {
            self.core
                .set_health(DeviceHealth::Offline, "Zigbee2MQTT offline");
        } else if !available {
            self.core
                .set_health(DeviceHealth::Offline, "Zigbee2MQTT niet beschikbaar");
        } else if recent {
            self.core
                .set_health(DeviceHealth::Online, "Zigbee2MQTT online");
        } else {
            self.core
                .set_health(DeviceHealth::Unknown, "wacht op Zigbee2MQTT-status");
        }
    }

    /// Verwerk een inkomend MQTT-bericht. Geeft `true` als het een
    /// state-bericht met bruikbare payload betrof.
    fn handle_publish(&self, topic: &str, payload: &[u8], bridge_topic: &str, availability: &str) {
        if topic == bridge_topic || topic == availability {
            let online = availability_online(topic, payload);
            {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.available = online;
            }
            self.refresh_health();
            return;
        }
        if topic != self.config.state_topic {
            return;
        }
        let parsed = parse_payload(payload);
        if parsed.is_empty() {
            return;
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.values = parsed;
            state.last_message = Some(Utc::now());
            state.last_error.clear();
        }
        self.refresh_health();
    }

    fn diagnostics_payload(&self) -> Value {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        self.core.diagnostics(
            self.adapter_type(),
            json!({
                "connected": state.connected,
                "available": state.available,
                "friendly_name": self.config.friendly_name,
                "state_topic": self.config.state_topic,
                "values": state.values,
                "last_error": state.last_error,
            }),
        )
    }
}

pub fn build(
    adapter_config: &AdapterConfig,
    assets: Vec<AssetConfig>,
    _tz: chrono_tz::Tz,
) -> Zigbee2MqttAdapter {
    let core = Arc::new(AdapterCore::new(
        &adapter_config.id,
        &adapter_config.options,
        assets,
    ));
    let config = ZigbeeConfig::from_options(&adapter_config.options, &core.assets);
    Zigbee2MqttAdapter {
        core,
        config,
        state: Mutex::new(ZigbeeState::default()),
        client: Mutex::new(None),
        task: tokio::sync::Mutex::new(None),
        stop: AtomicBool::new(false),
    }
}

#[async_trait]
impl Adapter for Zigbee2MqttAdapter {
    fn adapter_type(&self) -> &'static str {
        "zigbee2mqtt"
    }

    fn core(&self) -> &AdapterCore {
        &self.core
    }

    fn meter_priority(&self) -> i32 {
        30
    }

    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        if self.config.host.is_empty() || self.config.friendly_name.is_empty() {
            self.core.set_health(
                DeviceHealth::Offline,
                "Zigbee2MQTT host of friendly name ontbreekt",
            );
            self.core
                .warning("Zigbee2MQTT: host en friendly name zijn verplicht");
            return Ok(());
        }
        if self.task.lock().await.is_some() {
            return Ok(());
        }
        let client_id = format!("kden-z2m-{}", self.core.adapter_id().replace(' ', "_"));
        let options = match mqtt_options(&client_id, &self.config, 30) {
            Ok(options) => options,
            Err(message) => {
                self.core.set_health(
                    DeviceHealth::Offline,
                    &format!("MQTT starten mislukt: {message}"),
                );
                self.core.warning(&format!(
                    "Zigbee2MQTT {}: {message}",
                    self.core.adapter_id()
                ));
                return Ok(());
            }
        };
        let (client, mut connection) = AsyncClient::new(options, 10);
        set_connect_timeout(&mut connection, 10);
        {
            let mut slot = self
                .client
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *slot = Some(client.clone());
        }
        self.stop.store(false, Ordering::Relaxed);
        self.core
            .set_health(DeviceHealth::Unknown, "wacht op Zigbee2MQTT-status");

        let adapter = Arc::clone(&self);
        let task = tokio::spawn(async move {
            let state_topic = adapter.config.state_topic.clone();
            let availability =
                availability_topic(&adapter.config.base_topic, &adapter.config.friendly_name);
            let bridge_topic = format!("{}/bridge/state", adapter.config.base_topic);
            let mut warned = false;
            // Als paho's reconnect_delay_set(min_delay=1, max_delay=30).
            let mut backoff_s = 1u64;
            loop {
                if adapter.stop.load(Ordering::Relaxed) {
                    break;
                }
                match connection.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        warned = false;
                        backoff_s = 1;
                        {
                            let mut state = adapter
                                .state
                                .lock()
                                .unwrap_or_else(|error| error.into_inner());
                            state.connected = true;
                            state.last_error.clear();
                        }
                        for topic in [&state_topic, &availability, &bridge_topic] {
                            if let Err(error) =
                                client.subscribe(topic.clone(), QoS::AtLeastOnce).await
                            {
                                tracing::warn!(
                                    "Zigbee2MQTT {}: abonneren op {topic} mislukt: {error}",
                                    adapter.core.adapter_id()
                                );
                            }
                        }
                        adapter.refresh_health();
                    }
                    Ok(Event::Incoming(Packet::Publish(publish))) => {
                        adapter.handle_publish(
                            &publish.topic,
                            &publish.payload,
                            &bridge_topic,
                            &availability,
                        );
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let was_connected = {
                            let mut state = adapter
                                .state
                                .lock()
                                .unwrap_or_else(|error| error.into_inner());
                            let was_connected = state.connected;
                            state.connected = false;
                            state.last_error = error.to_string();
                            was_connected
                        };
                        adapter
                            .core
                            .set_health(DeviceHealth::Offline, "Zigbee2MQTT-verbinding verbroken");
                        if was_connected || !warned {
                            adapter.core.warning(&format!(
                                "Zigbee2MQTT {}: {error}",
                                adapter.core.adapter_id()
                            ));
                            warned = true;
                        }
                        crate::plugins::zigbee2mqtt::sleep_or_stop(
                            &adapter,
                            Duration::from_secs(backoff_s),
                        )
                        .await;
                        backoff_s = (backoff_s * 2).min(30);
                    }
                }
            }
            let mut state = adapter
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.connected = false;
        });
        *self.task.lock().await = Some(task);
        Ok(())
    }

    async fn stop(self: Arc<Self>) -> anyhow::Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        let client = {
            let mut slot = self
                .client
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            slot.take()
        };
        if let Some(client) = client {
            let _ = client.disconnect().await;
        }
        if let Some(task) = self.task.lock().await.take() {
            task.abort();
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.connected = false;
        }
        self.core.set_health(DeviceHealth::Offline, "gestopt");
        Ok(())
    }

    async fn read(&self) -> AdapterSnapshot {
        let now = Utc::now();
        let (values, last_message, connected, available) = {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            (
                state.values.clone(),
                state.last_message,
                state.connected,
                state.available,
            )
        };
        let mut online = connected
            && last_message
                .map(|last| {
                    (now - last).num_milliseconds() as f64 / 1000.0 <= self.config.stale_after_s
                })
                .unwrap_or(false);
        if !available {
            online = false;
        }
        let mut warnings = Vec::new();
        if !online {
            warnings.push("Zigbee2MQTT-status is verouderd of offline".to_string());
        }
        let power = number(&values, &self.config.power_field);
        let energy = number(&values, &self.config.energy_field);
        let current = number(&values, &self.config.current_field);
        let switch = switch_on(&values, &self.config.state_field);
        let health = if online {
            DeviceHealth::Online
        } else {
            DeviceHealth::Offline
        };
        let mut states = Vec::new();
        for asset in &self.core.assets {
            let mut state = make_state(
                &self.core,
                asset,
                power.unwrap_or(0.0).max(0.0),
                None,
                energy,
                None,
                current,
                Some(1),
                asset.phase,
                Some(online),
                if online {
                    "Zigbee2MQTT"
                } else {
                    "Zigbee2MQTT offline"
                },
                json!({
                    "values": values,
                    "switch_on": switch,
                    "friendly_name": self.config.friendly_name,
                    "state_topic": self.config.state_topic,
                }),
            );
            state.health = health;
            states.push(state);
        }
        AdapterSnapshot {
            states,
            meter: None,
            warnings,
        }
    }

    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        if self.core.safe_mode() {
            return self.failure(
                command,
                "Veilige modus: Zigbee2MQTT-schakelacties zijn geblokkeerd",
            );
        }
        if command.action != CommandAction::SetOnOff {
            return self.failure(
                command,
                &format!("Zigbee2MQTT ondersteunt '{}' niet", command.action.as_str()),
            );
        }
        let switchable = self
            .core
            .asset(&command.asset_id)
            .map(|asset| asset.capabilities.contains(&Capability::SetOnOff))
            .unwrap_or(false);
        if !switchable {
            return self.failure(command, "Dit Zigbee2MQTT-apparaat is niet schakelbaar");
        }
        let client = {
            let slot = self
                .client
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            slot.clone()
        };
        let connected = {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.connected && client.is_some()
        };
        let Some(client) = client.filter(|_| connected) else {
            return self.failure(command, "Zigbee2MQTT is niet verbonden");
        };
        let desired_on = command.value.unwrap_or(0.0) >= 0.5;
        let desired = if desired_on { "ON" } else { "OFF" };
        let mut payload = Map::new();
        payload.insert(
            self.config.state_field.clone(),
            Value::String(desired.to_string()),
        );
        let payload = Value::Object(payload).to_string();
        if let Err(error) = client
            .publish(
                self.config.state_topic.clone(),
                QoS::AtLeastOnce,
                false,
                payload.into_bytes(),
            )
            .await
        {
            return self.failure(command, &format!("Zigbee2MQTT schakelen mislukt: {error}"));
        }
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let current = {
                let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                switch_on(&state.values, &self.config.state_field)
            };
            if current == Some(desired_on) {
                return self
                    .core
                    .result(command, true, true, &format!("Zigbee2MQTT {desired}"));
            }
        }
        self.failure(
            command,
            "Zigbee2MQTT bevestigde de schakelactie niet binnen 5 seconden",
        )
    }

    fn diagnostics(&self) -> Value {
        self.diagnostics_payload()
    }
}

/// Wacht kort, maar breek af zodra `stop` gezet is.
async fn sleep_or_stop(adapter: &Zigbee2MqttAdapter, duration: Duration) {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        if adapter.stop.load(Ordering::Relaxed) {
            return;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(100))).await;
    }
}

// ---------------------------------------------------------------------------
// Live preview voor de wizard
// ---------------------------------------------------------------------------

fn body_field<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    body.get(key).filter(|value| !value.is_null()).or_else(|| {
        body.get("options")
            .and_then(|options| options.get(key))
            .filter(|value| !value.is_null())
    })
}

/// Preview-opties uit de request-body van `POST /api/setup/preview`.
fn preview_config(body: &Value) -> ZigbeeConfig {
    let mut options = Map::new();
    for key in [
        "host",
        "port",
        "username",
        "password",
        "tls",
        "tls_insecure",
        "base_topic",
        "friendly_name",
        "state_topic",
        "state_field",
        "power_field",
        "energy_field",
        "voltage_field",
        "current_field",
        "stale_after_s",
    ] {
        if let Some(value) = body_field(body, key) {
            options.insert(key.to_string(), value.clone());
        }
    }
    ZigbeeConfig::from_options(&options, &[])
}

fn preview_error(message: &str) -> Value {
    json!({"ok": false, "message": message})
}

/// Live preview: verbind met de broker, abonneer op het state-topic en wacht
/// maximaal 4 seconden op een bruikbare payload (zoals de Python-preview).
pub async fn preview(body: &Value) -> Value {
    preview_with_timeout(body, PREVIEW_TIMEOUT).await
}

async fn preview_with_timeout(body: &Value, timeout: Duration) -> Value {
    let config = preview_config(body);
    if config.host.is_empty() || config.friendly_name.is_empty() {
        return preview_error("Vul de MQTT-host en de Zigbee2MQTT-naam in");
    }
    let state_topic = config.state_topic.clone();
    let bridge_topic = format!("{}/bridge/state", config.base_topic);
    let client_id = format!("kden-z2m-preview-{}", Utc::now().timestamp());
    let options = match mqtt_options(&client_id, &config, 10) {
        Ok(options) => options,
        Err(message) => {
            return preview_error(&format!("Zigbee2MQTT-preview mislukt: {message}"));
        }
    };
    let (client, mut connection) = AsyncClient::new(options, 10);
    set_connect_timeout(&mut connection, 3);
    let (sender, mut receiver) =
        tokio::sync::mpsc::channel::<Result<Map<String, Value>, String>>(4);
    let subscribe_client = client.clone();
    let subscribe_topic = state_topic.clone();
    let task = tokio::spawn(async move {
        loop {
            match connection.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    let _ = subscribe_client
                        .subscribe(subscribe_topic.clone(), QoS::AtLeastOnce)
                        .await;
                    let _ = subscribe_client
                        .subscribe(bridge_topic.clone(), QoS::AtLeastOnce)
                        .await;
                }
                Ok(Event::Incoming(Packet::Publish(publish))) => {
                    if publish.topic == subscribe_topic {
                        let payload = parse_payload(&publish.payload);
                        if !payload.is_empty() {
                            let _ = sender.send(Ok(payload)).await;
                            break;
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = sender.send(Err(error.to_string())).await;
                    break;
                }
            }
        }
    });
    let received = tokio::time::timeout(timeout, receiver.recv()).await;
    let payload = match received {
        Err(_) | Ok(None) => {
            let _ = client.disconnect().await;
            task.abort();
            return preview_error(&format!(
                "Geen state ontvangen op {state_topic}. Controleer de friendly name."
            ));
        }
        Ok(Some(Err(error))) => {
            let _ = client.disconnect().await;
            task.abort();
            return preview_error(&format!("Zigbee2MQTT-preview mislukt: {error}"));
        }
        Ok(Some(Ok(payload))) => payload,
    };
    let _ = client.disconnect().await;
    task.abort();

    let state_field = config.state_field.clone();
    let state_value = payload.get(&state_field).cloned().unwrap_or(Value::Null);
    let power_w = number(&payload, &config.power_field);
    let energy_kwh = number(&payload, &config.energy_field);
    let voltage_v = number(&payload, "voltage");
    let current_a = number(&payload, "current");
    let linkquality = payload.get("linkquality").cloned().unwrap_or(Value::Null);
    let switch = switch_on(&payload, &state_field)
        .map(Value::Bool)
        .unwrap_or(Value::Null);
    let state_text = match &state_value {
        Value::Null => "None".to_string(),
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    };
    let power_text = format!("{:.0}", power_w.unwrap_or(0.0));
    json!({
        "ok": true,
        "model": config.friendly_name,
        "values": {
            "state": state_value,
            "power_w": power_w.map(Value::from).unwrap_or(Value::Null),
            "energy_kwh": energy_kwh.map(Value::from).unwrap_or(Value::Null),
            "voltage_v": voltage_v.map(Value::from).unwrap_or(Value::Null),
            "current_a": current_a.map(Value::from).unwrap_or(Value::Null),
            "linkquality": linkquality,
        },
        "switch_on": switch,
        "message": format!(
            "{} · state {} · {} W",
            config.friendly_name, state_text, power_text
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hems_core::domain::ControlSource;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::{broadcast, mpsc};

    // -- mapping ----------------------------------------------------------

    #[test]
    fn mapping_matches_python() {
        assert_eq!(
            state_topic("zigbee2mqtt/", " wasmachine_plug "),
            "zigbee2mqtt/wasmachine_plug"
        );
        assert_eq!(
            availability_topic("zigbee2mqtt/", "wasmachine_plug"),
            "zigbee2mqtt/wasmachine_plug/availability"
        );
        let payload =
            parse_payload(br#"{"state":"ON","power":"12.5","energy":1.25,"linkquality":99}"#);
        assert_eq!(payload["state"], json!("ON"));
        assert_eq!(number(&payload, "power"), Some(12.5));
        assert_eq!(number(&payload, "energy"), Some(1.25));
        assert_eq!(number(&payload, "missing"), None);
        assert_eq!(number(&payload, "state"), None);
        assert_eq!(number(&parse_payload(br#"{"x":true}"#), "x"), Some(1.0));
        // Ongeldige JSON, een lijst of lege bytes geven een lege map.
        assert!(parse_payload(b"geen json").is_empty());
        assert!(parse_payload(br#"[1,2,3]"#).is_empty());
        assert!(parse_payload(b"").is_empty());

        let on = parse_payload(br#"{"state":"ON"}"#);
        let off = parse_payload(br#"{"state":"off"}"#);
        let open = parse_payload(br#"{"state":" OPEN "}"#);
        let numeric = parse_payload(br#"{"state":1}"#);
        let zero = parse_payload(br#"{"state":0}"#);
        let boolean = parse_payload(br#"{"state":true}"#);
        let empty = parse_payload(br#"{"state":null}"#);
        let missing = parse_payload(br#"{"power":1}"#);
        assert_eq!(switch_on(&on, "state"), Some(true));
        assert_eq!(switch_on(&off, "state"), Some(false));
        assert_eq!(switch_on(&open, "state"), Some(true));
        assert_eq!(switch_on(&numeric, "state"), Some(true));
        assert_eq!(switch_on(&zero, "state"), Some(false));
        assert_eq!(switch_on(&boolean, "state"), Some(true));
        assert_eq!(switch_on(&empty, "state"), None);
        assert_eq!(switch_on(&missing, "state"), None);
        // Een tekst die niet in de ON-lijst staat is uit, zoals in Python.
        assert_eq!(
            switch_on(&parse_payload(br#"{"state":"open"}"#), "state"),
            Some(true)
        );
        assert_eq!(
            switch_on(&parse_payload(br#"{"state":"UNKNOWN"}"#), "state"),
            Some(false)
        );

        assert!(availability_online("t", b" Online "));
        assert!(!availability_online("", b"online"));
        assert!(!availability_online("t", b"offline"));
    }

    // -- mock-MQTT-broker -------------------------------------------------

    #[derive(Clone)]
    struct MockBroker {
        port: u16,
        published: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
        subscribed: Arc<Mutex<Vec<String>>>,
        broadcast: broadcast::Sender<(String, Vec<u8>)>,
    }

    impl MockBroker {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (broadcast, _) = broadcast::channel(64);
            let broker = MockBroker {
                port,
                published: Arc::new(Mutex::new(Vec::new())),
                subscribed: Arc::new(Mutex::new(Vec::new())),
                broadcast,
            };
            let accept_broker = broker.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let connection_broker = accept_broker.clone();
                    tokio::spawn(async move {
                        connection_broker.handle(stream).await;
                    });
                }
            });
            broker
        }

        fn publish(&self, topic: &str, payload: &[u8]) {
            let _ = self.broadcast.send((topic.to_string(), payload.to_vec()));
        }

        async fn wait_subscribed(&self, count: usize) {
            for _ in 0..200 {
                if self.subscribed.lock().unwrap().len() >= count {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!(
                "broker kreeg niet genoeg abonnementen: {:?}",
                self.subscribed.lock().unwrap()
            );
        }

        async fn wait_published(&self, topic: &str, payload: &str) -> Vec<u8> {
            for _ in 0..200 {
                if let Some((_, received)) = self
                    .published
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(t, p)| t == topic && p == payload.as_bytes())
                {
                    return received.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!(
                "geen publicatie van {topic} met {payload:?}: {:?}",
                self.published.lock().unwrap()
            );
        }

        async fn handle(&self, stream: tokio::net::TcpStream) {
            let (mut reader, mut writer) = stream.into_split();
            let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(64);
            let mut incoming = self.broadcast.subscribe();
            let broker = self.clone();
            let reader_task = tokio::spawn(async move {
                loop {
                    let Ok((first, body)) = read_packet(&mut reader).await else {
                        break;
                    };
                    match first >> 4 {
                        1 => {
                            // CONNECT → CONNACK (geen sessie, geaccepteerd).
                            let _ = out_tx.send(vec![0x20, 0x02, 0x00, 0x00]).await;
                        }
                        3 => {
                            // PUBLISH van de client.
                            let qos = (first >> 1) & 0x03;
                            let topic_len = u16::from_be_bytes([body[0], body[1]]) as usize;
                            let mut index = 2 + topic_len;
                            let topic =
                                String::from_utf8_lossy(&body[2..2 + topic_len]).to_string();
                            let mut packet_id = Vec::new();
                            if qos > 0 {
                                packet_id = vec![body[index], body[index + 1]];
                                index += 2;
                            }
                            let payload = body[index..].to_vec();
                            broker.published.lock().unwrap().push((topic, payload));
                            if qos == 1 {
                                let _ = out_tx
                                    .send(vec![0x40, 0x02, packet_id[0], packet_id[1]])
                                    .await;
                            }
                        }
                        8 => {
                            // SUBSCRIBE → SUBACK met de gevraagde QoS (max 1).
                            let packet_id = [body[0], body[1]];
                            let mut index = 2;
                            let mut granted = Vec::new();
                            while index + 2 <= body.len() {
                                let len =
                                    u16::from_be_bytes([body[index], body[index + 1]]) as usize;
                                index += 2;
                                if index + len + 1 > body.len() {
                                    break;
                                }
                                let topic =
                                    String::from_utf8_lossy(&body[index..index + len]).to_string();
                                index += len;
                                let qos = body[index];
                                index += 1;
                                broker.subscribed.lock().unwrap().push(topic);
                                granted.push(qos.min(1));
                            }
                            let mut frame = vec![
                                0x90u8,
                                (2 + granted.len()) as u8,
                                packet_id[0],
                                packet_id[1],
                            ];
                            frame.extend(granted);
                            let _ = out_tx.send(frame).await;
                        }
                        12 => {
                            // PINGREQ → PINGRESP.
                            let _ = out_tx.send(vec![0xD0, 0x00]).await;
                        }
                        14 => break,
                        _ => {}
                    }
                }
            });
            loop {
                tokio::select! {
                    frame = out_rx.recv() => {
                        let Some(frame) = frame else { break; };
                        if writer.write_all(&frame).await.is_err() {
                            break;
                        }
                        let _ = writer.flush().await;
                    }
                    message = incoming.recv() => {
                        match message {
                            Ok((topic, payload)) => {
                                // QoS 0 PUBLISH van de broker naar de client.
                                let topic_bytes = topic.as_bytes();
                                let mut frame = vec![0x30u8];
                                frame.extend(encode_remaining(
                                    2 + topic_bytes.len() + payload.len(),
                                ));
                                frame.extend((topic_bytes.len() as u16).to_be_bytes());
                                frame.extend_from_slice(topic_bytes);
                                frame.extend_from_slice(&payload);
                                if writer.write_all(&frame).await.is_err() {
                                    break;
                                }
                                let _ = writer.flush().await;
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
            reader_task.abort();
        }
    }

    async fn read_packet<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<(u8, Vec<u8>)> {
        let first = reader.read_u8().await?;
        let mut remaining = 0usize;
        let mut multiplier = 1usize;
        loop {
            let byte = reader.read_u8().await?;
            remaining += (byte & 0x7F) as usize * multiplier;
            if byte & 0x80 == 0 {
                break;
            }
            multiplier *= 128;
        }
        let mut body = vec![0u8; remaining];
        reader.read_exact(&mut body).await?;
        Ok((first, body))
    }

    fn encode_remaining(mut length: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            let mut byte = (length % 128) as u8;
            length /= 128;
            if length > 0 {
                byte |= 0x80;
            }
            bytes.push(byte);
            if length == 0 {
                break;
            }
        }
        bytes
    }

    // -- helpers ----------------------------------------------------------

    fn adapter_config(port: u16, host: &str, friendly: &str) -> AdapterConfig {
        let mut config = AdapterConfig::default();
        config.id = "zigbee2mqtt".into();
        config.adapter_type = "zigbee2mqtt".into();
        config.enabled = true;
        config.options.insert("host".into(), json!(host));
        config.options.insert("port".into(), json!(port));
        config
            .options
            .insert("friendly_name".into(), json!(friendly));
        config
            .options
            .insert("base_topic".into(), json!("zigbee2mqtt"));
        config
    }

    fn build_adapter(port: u16, capabilities: Vec<Capability>) -> Arc<Zigbee2MqttAdapter> {
        let config = adapter_config(port, "127.0.0.1", "wasmachine_plug");
        let caps: Vec<&str> = capabilities.iter().map(Capability::as_str).collect();
        let asset: AssetConfig = serde_json::from_value(json!({
            "id": "plug",
            "name": "Wasmachine",
            "kind": "smart_plug",
            "adapter": "zigbee2mqtt",
            "capabilities": caps,
            "limits": {"phases": 1, "max_current_a": 16.0, "max_power_w": 3680.0},
            "options": {
                "friendly_name": "wasmachine_plug",
                "state_field": "state",
                "power_field": "power",
                "energy_field": "energy",
                "voltage_field": "voltage",
                "current_field": "current"
            }
        }))
        .unwrap();
        Arc::new(build(
            &config,
            vec![asset],
            "Europe/Amsterdam".parse().unwrap(),
        ))
    }

    fn switch_command(asset: &str, action: CommandAction, value: Option<f64>) -> ControlCommand {
        ControlCommand {
            asset_id: asset.to_string(),
            action,
            value,
            mode: "setpoint".into(),
            payload: Default::default(),
            source: ControlSource::User,
            reason: "test".into(),
            valid_until: None,
            created_at: Utc::now(),
            command_id: String::new(),
        }
    }

    async fn wait_for<F>(adapter: &Arc<Zigbee2MqttAdapter>, predicate: F) -> AdapterSnapshot
    where
        F: Fn(&AdapterSnapshot) -> bool,
    {
        let mut last = adapter.read().await;
        for _ in 0..200 {
            if predicate(&last) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            last = adapter.read().await;
        }
        let status = last
            .states
            .first()
            .map(|state| (state.online, state.health));
        panic!("voorwaarde niet bereikt; laatste status: {status:?}");
    }

    // -- adapter ----------------------------------------------------------

    #[tokio::test]
    async fn polls_switches_and_tracks_availability_against_mock_broker() {
        let broker = MockBroker::start().await;
        let adapter = build_adapter(
            broker.port,
            vec![
                Capability::MeasurePower,
                Capability::MeasureEnergy,
                Capability::SetOnOff,
            ],
        );
        adapter.clone().start().await.unwrap();
        broker.wait_subscribed(3).await;
        {
            let topics = broker.subscribed.lock().unwrap().clone();
            assert!(topics.contains(&"zigbee2mqtt/wasmachine_plug".to_string()));
            assert!(topics.contains(&"zigbee2mqtt/wasmachine_plug/availability".to_string()));
            assert!(topics.contains(&"zigbee2mqtt/bridge/state".to_string()));
        }

        // Nog geen state ontvangen: offline met waarschuwing.
        let initial = adapter.read().await;
        assert_eq!(initial.states.len(), 1);
        assert!(!initial.states[0].online);
        assert_eq!(initial.states[0].health, DeviceHealth::Offline);
        assert!(initial
            .warnings
            .iter()
            .any(|warning| warning.contains("verouderd of offline")));

        // Bridge en apparaat online, daarna een state-bericht.
        broker.publish("zigbee2mqtt/bridge/state", b"online");
        broker.publish("zigbee2mqtt/wasmachine_plug/availability", b"online");
        broker.publish(
            "zigbee2mqtt/wasmachine_plug",
            br#"{"state":"OFF","power":812.5,"energy":12.5,"current":3.2,"voltage":230,"linkquality":120}"#,
        );
        let snapshot = wait_for(&adapter, |snapshot| {
            snapshot
                .states
                .first()
                .map(|state| state.online)
                .unwrap_or(false)
        })
        .await;
        let state = &snapshot.states[0];
        assert_eq!(state.power_w, 812.5);
        assert_eq!(state.energy_kwh, Some(12.5));
        assert_eq!(state.current_a, Some(3.2));
        assert_eq!(state.soc_pct, None);
        assert_eq!(state.phases, Some(1));
        assert_eq!(state.health, DeviceHealth::Online);
        assert_eq!(state.extra["switch_on"], json!(false));
        assert_eq!(state.extra["friendly_name"], json!("wasmachine_plug"));
        assert_eq!(
            state.extra["state_topic"],
            json!("zigbee2mqtt/wasmachine_plug")
        );
        assert_eq!(state.extra["values"]["linkquality"], json!(120));
        assert!(snapshot.warnings.is_empty());

        let diagnostics = adapter.diagnostics();
        assert_eq!(diagnostics["type"], json!("zigbee2mqtt"));
        assert_eq!(diagnostics["connected"], json!(true));
        assert_eq!(diagnostics["available"], json!(true));
        assert_eq!(diagnostics["friendly_name"], json!("wasmachine_plug"));
        assert_eq!(
            diagnostics["state_topic"],
            json!("zigbee2mqtt/wasmachine_plug")
        );
        assert_eq!(diagnostics["values"]["power"], json!(812.5));
        assert!(diagnostics["options"]["password"].is_null());

        // Availability offline maakt de asset offline, ook al is de MQTT-
        // verbinding in orde; de metingen blijven in de payload staan.
        broker.publish("zigbee2mqtt/wasmachine_plug/availability", b"offline");
        let offline = wait_for(&adapter, |snapshot| {
            snapshot
                .states
                .first()
                .map(|state| !state.online)
                .unwrap_or(false)
        })
        .await;
        assert_eq!(offline.states[0].health, DeviceHealth::Offline);
        assert_eq!(offline.states[0].power_w, 812.5);
        assert!(offline
            .warnings
            .iter()
            .any(|warning| warning.contains("verouderd of offline")));
        assert_eq!(adapter.diagnostics()["available"], json!(false));

        broker.publish("zigbee2mqtt/wasmachine_plug/availability", b"online");
        let _ = wait_for(&adapter, |snapshot| {
            snapshot
                .states
                .first()
                .map(|state| state.online)
                .unwrap_or(false)
        })
        .await;

        // SET_ON_OFF 1 → {"state":"ON"} op het state-topic; bevestiging via
        // een nieuw state-bericht.
        let apply_adapter = adapter.clone();
        let handle = tokio::spawn(async move {
            apply_adapter
                .apply(&switch_command("plug", CommandAction::SetOnOff, Some(1.0)))
                .await
        });
        let payload = broker
            .wait_published("zigbee2mqtt/wasmachine_plug", r#"{"state":"ON"}"#)
            .await;
        assert_eq!(payload, br#"{"state":"ON"}"#.to_vec());
        broker.publish(
            "zigbee2mqtt/wasmachine_plug",
            br#"{"state":"ON","power":812.5,"energy":12.6}"#,
        );
        let result = tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .unwrap()
            .unwrap();
        assert!(result.ok, "{}", result.message);
        assert!(result.applied);
        assert_eq!(result.message, "Zigbee2MQTT ON");
        assert_eq!(
            adapter.read().await.states[0].extra["switch_on"],
            json!(true)
        );

        // SET_ON_OFF 0 → {"state":"OFF"}.
        let apply_adapter = adapter.clone();
        let handle = tokio::spawn(async move {
            apply_adapter
                .apply(&switch_command("plug", CommandAction::SetOnOff, Some(0.0)))
                .await
        });
        broker
            .wait_published("zigbee2mqtt/wasmachine_plug", r#"{"state":"OFF"}"#)
            .await;
        broker.publish(
            "zigbee2mqtt/wasmachine_plug",
            br#"{"state":"OFF","power":0.0,"energy":12.6}"#,
        );
        let result = tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .unwrap()
            .unwrap();
        assert!(result.ok, "{}", result.message);
        assert_eq!(result.message, "Zigbee2MQTT OFF");
        assert_eq!(
            adapter.read().await.states[0].extra["switch_on"],
            json!(false)
        );

        // Bridge offline zet de availability ook uit, los van het device.
        broker.publish("zigbee2mqtt/bridge/state", b"offline");
        let _ = wait_for(&adapter, |snapshot| {
            snapshot
                .states
                .first()
                .map(|state| !state.online)
                .unwrap_or(false)
        })
        .await;
        broker.publish("zigbee2mqtt/bridge/state", b"online");

        adapter.clone().stop().await.unwrap();
        let stopped = adapter.read().await;
        assert!(!stopped.states[0].online);
        assert!(stopped
            .warnings
            .iter()
            .any(|warning| warning.contains("verouderd of offline")));
        assert_eq!(adapter.diagnostics()["connected"], json!(false));
    }

    #[tokio::test]
    async fn apply_errors_and_safe_mode_are_reported() {
        // Zonder start (niet verbonden) en zonder SetOnOff-capability.
        let meter = build_adapter(1, vec![Capability::MeasurePower, Capability::MeasureEnergy]);
        let result = meter
            .apply(&switch_command("plug", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert!(!result.ok);
        assert_eq!(
            result.message,
            "Dit Zigbee2MQTT-apparaat is niet schakelbaar"
        );

        let switcher = build_adapter(
            1,
            vec![
                Capability::MeasurePower,
                Capability::MeasureEnergy,
                Capability::SetOnOff,
            ],
        );
        let result = switcher
            .apply(&switch_command(
                "plug",
                CommandAction::SetPower,
                Some(100.0),
            ))
            .await;
        assert!(!result.ok);
        assert_eq!(result.message, "Zigbee2MQTT ondersteunt 'set_power' niet");

        let result = switcher
            .apply(&switch_command("plug", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert!(!result.ok);
        assert_eq!(result.message, "Zigbee2MQTT is niet verbonden");

        switcher.set_safe_mode(true);
        let result = switcher
            .apply(&switch_command("plug", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert!(!result.ok);
        assert_eq!(
            result.message,
            "Veilige modus: Zigbee2MQTT-schakelacties zijn geblokkeerd"
        );
        switcher.set_safe_mode(false);

        // Onbekend asset-ID is evenmin schakelbaar.
        let result = switcher
            .apply(&switch_command(
                "onbekend",
                CommandAction::SetOnOff,
                Some(1.0),
            ))
            .await;
        assert_eq!(
            result.message,
            "Dit Zigbee2MQTT-apparaat is niet schakelbaar"
        );
    }

    #[tokio::test]
    async fn start_requires_host_and_friendly_name() {
        let config = adapter_config(1883, "", "");
        let asset: AssetConfig = serde_json::from_value(json!({
            "id": "plug",
            "name": "Stekker",
            "kind": "smart_plug",
            "adapter": "zigbee2mqtt"
        }))
        .unwrap();
        let adapter = Arc::new(build(
            &config,
            vec![asset],
            "Europe/Amsterdam".parse().unwrap(),
        ));
        adapter.clone().start().await.unwrap();
        assert_eq!(adapter.health(), DeviceHealth::Offline);
        assert_eq!(
            adapter.health_message(),
            "Zigbee2MQTT host of friendly name ontbreekt"
        );
        assert!(adapter
            .warnings()
            .iter()
            .any(|warning| warning.contains("host en friendly name zijn verplicht")));
        assert_eq!(adapter.diagnostics()["connected"], json!(false));
        adapter.clone().stop().await.unwrap();
    }

    #[test]
    fn tls_options_build_without_panicking() {
        let config = |tls: bool, insecure: bool| {
            let mut options = Map::new();
            options.insert("host".into(), json!("localhost"));
            options.insert("friendly_name".into(), json!("plug"));
            options.insert("tls".into(), json!(tls));
            options.insert("tls_insecure".into(), json!(insecure));
            ZigbeeConfig::from_options(&options, &[])
        };
        // Geen TLS: gewone TCP-transport.
        let options = mqtt_options("test-plain", &config(false, false), 30).unwrap();
        assert!(matches!(options.transport(), Transport::Tcp));
        // TLS met systeemcerts (of de Mozilla-fallback) mag nooit panieken,
        // ook niet als de platformcertificaten niet geladen kunnen worden.
        let options = mqtt_options("test-tls", &config(true, false), 30).unwrap();
        assert!(matches!(
            options.transport(),
            Transport::Tls(TlsConfiguration::Rustls(_))
        ));
        // TLS zonder certificaatvalidatie gebruikt de eigen verifier.
        let options = mqtt_options("test-tls-insecure", &config(true, true), 30).unwrap();
        assert!(matches!(
            options.transport(),
            Transport::Tls(TlsConfiguration::Rustls(_))
        ));
    }

    // -- preview ----------------------------------------------------------

    #[tokio::test]
    async fn preview_reads_live_state_and_reports_errors() {
        let broker = MockBroker::start().await;
        let body = json!({
            "plugin_id": "zigbee2mqtt",
            "host": "127.0.0.1",
            "port": broker.port,
            "friendly_name": "wasmachine_plug",
            "base_topic": "zigbee2mqtt"
        });
        let preview_body = body.clone();
        let handle = tokio::spawn(async move {
            preview_with_timeout(&preview_body, Duration::from_secs(3)).await
        });
        broker.wait_subscribed(1).await;
        broker.publish(
            "zigbee2mqtt/wasmachine_plug",
            br#"{"state":"ON","power":812.5,"energy":12.5,"voltage":230,"current":3.2,"linkquality":120}"#,
        );
        let result = tokio::time::timeout(Duration::from_secs(4), handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result["ok"], json!(true));
        assert_eq!(result["model"], json!("wasmachine_plug"));
        assert_eq!(result["values"]["state"], json!("ON"));
        assert_eq!(result["values"]["power_w"], json!(812.5));
        assert_eq!(result["values"]["energy_kwh"], json!(12.5));
        assert_eq!(result["values"]["voltage_v"], json!(230.0));
        assert_eq!(result["values"]["current_a"], json!(3.2));
        assert_eq!(result["values"]["linkquality"], json!(120));
        assert_eq!(result["switch_on"], json!(true));
        assert_eq!(
            result["message"],
            json!("wasmachine_plug · state ON · 812 W")
        );

        // Zonder host of friendly name: validatiefout zonder netwerk.
        let missing = preview_with_timeout(
            &json!({"plugin_id": "zigbee2mqtt"}),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(missing["ok"], json!(false));
        assert_eq!(
            missing["message"],
            json!("Vul de MQTT-host en de Zigbee2MQTT-naam in")
        );

        // Verbonden, maar geen state op het topic → duidelijke timeoutmelding.
        let no_state = preview_with_timeout(&body, Duration::from_millis(300)).await;
        assert_eq!(no_state["ok"], json!(false));
        assert!(no_state["message"]
            .as_str()
            .unwrap()
            .starts_with("Geen state ontvangen op zigbee2mqtt/wasmachine_plug"));

        // Onbereikbare broker → foutmelding van de preview.
        let free_port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let unreachable = preview_with_timeout(
            &json!({"host": "127.0.0.1", "port": free_port, "friendly_name": "wasmachine_plug"}),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(unreachable["ok"], json!(false));
        assert!(
            unreachable["message"]
                .as_str()
                .unwrap()
                .starts_with("Zigbee2MQTT-preview mislukt:"),
            "{}",
            unreachable["message"]
        );
    }
}
