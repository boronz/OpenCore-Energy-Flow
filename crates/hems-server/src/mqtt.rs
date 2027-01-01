//! MQTT-export met Home Assistant Discovery.
//!
//! Rust-port van `hems/runtime/mqtt.py`. De export is opzettelijk
//! losgekoppeld van de adapters: de runtime levert een kleine, read-only
//! payload en deze module publiceert die. Home Assistant maakt de entiteiten
//! automatisch aan via retained discovery-topics.

use chrono::{DateTime, Utc};
use hems_adapters::mqtt_tls::tls_transport;
use hems_core::config::MqttConfig;
use rumqttc::{Client, Event, LastWill, MqttOptions, Outgoing, Packet, QoS};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn slug(value: &str) -> String {
    // Equivalent van Python's `re.sub(r"[^a-zA-Z0-9_]+", "_", value.strip())`:
    // een reeks ongeldige tekens wordt één underscore.
    let mut cleaned = String::new();
    let mut previous_invalid = false;
    for character in value.trim().chars() {
        if character.is_ascii_alphanumeric() || character == '_' {
            cleaned.push(character);
            previous_invalid = false;
        } else if !previous_invalid {
            cleaned.push('_');
            previous_invalid = true;
        }
    }
    let cleaned = cleaned.trim_matches('_').to_lowercase();
    if cleaned.is_empty() {
        "ev".to_string()
    } else {
        cleaned
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
}

fn set_last_error(slot: &Arc<Mutex<String>>, message: impl Into<String>) {
    let mut value = slot.lock().unwrap_or_else(|error| error.into_inner());
    *value = message.into();
}

fn set_last_publish(slot: &Arc<Mutex<Option<DateTime<Utc>>>>) {
    let mut value = slot.lock().unwrap_or_else(|error| error.into_inner());
    *value = Some(Utc::now());
}

fn mqtt_options(
    config: &MqttConfig,
    client_id: String,
    keep_alive_s: u64,
) -> Result<MqttOptions, String> {
    if config.host.is_empty() {
        return Err("MQTT-host is niet ingesteld".to_string());
    }
    let mut options = MqttOptions::new(client_id, config.host.clone(), config.port);
    options.set_keep_alive(Duration::from_secs(keep_alive_s));
    if !config.username.is_empty() {
        options.set_credentials(config.username.clone(), config.password.clone());
    }
    if config.tls {
        if config.tls_insecure {
            tracing::warn!(
                "MQTT-export: tls_insecure is ingeschakeld; het servercertificaat wordt niet gevalideerd"
            );
        }
        options.set_transport(tls_transport(config.tls_insecure)?);
    }
    Ok(options)
}

fn try_publish_retained(
    client: &Client,
    topic: String,
    payload: Vec<u8>,
    last_error: &Arc<Mutex<String>>,
) -> bool {
    match client.try_publish(topic, QoS::AtLeastOnce, true, payload) {
        Ok(()) => true,
        Err(_) => {
            set_last_error(last_error, "MQTT-publicatie geweigerd");
            false
        }
    }
}

fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(200)));
    }
}

/// Entity-specificaties, identiek aan de Python-versie.
fn entity_specs() -> Vec<(&'static str, Value)> {
    vec![
        (
            "power",
            json!({
                "name": "EV-laadvermogen",
                "value_template": "{{ value_json.power_w | float(0) | round(0) }}",
                "device_class": "power",
                "unit_of_measurement": "W",
                "state_class": "measurement",
                "icon": "mdi:ev-station",
                "expire_after": 120,
            }),
        ),
        (
            "energy_total",
            json!({
                "name": "EV-energie totaal",
                "value_template": "{{ value_json.energy_total_kwh | float(0) | round(3) }}",
                "device_class": "energy",
                "unit_of_measurement": "kWh",
                "state_class": "total_increasing",
                "icon": "mdi:counter",
            }),
        ),
        (
            "energy_today",
            json!({
                "name": "EV-energie vandaag",
                "value_template": "{{ value_json.energy_today_kwh | float(0) | round(3) }}",
                "device_class": "energy",
                "unit_of_measurement": "kWh",
                "state_class": "total_increasing",
                "icon": "mdi:calendar-today",
            }),
        ),
        (
            "session_energy",
            json!({
                "name": "EV-sessie-energie",
                "value_template": "{{ value_json.session_energy_kwh | float(0) | round(3) }}",
                "device_class": "energy",
                "unit_of_measurement": "kWh",
                "state_class": "measurement",
                "icon": "mdi:battery-charging",
            }),
        ),
        (
            "session_cost",
            json!({
                "name": "EV-sessiekosten",
                "value_template": "{{ value_json.session_cost_eur | float(0) | round(2) }}",
                "device_class": "monetary",
                "unit_of_measurement": "EUR",
                "state_class": "measurement",
                "icon": "mdi:currency-eur",
            }),
        ),
        (
            "soc",
            json!({
                "name": "EV-SOC",
                "value_template": "{{ value_json.soc_pct | float(0) | round(0) }}",
                "device_class": "battery",
                "unit_of_measurement": "%",
                "state_class": "measurement",
                "icon": "mdi:battery",
                "expire_after": 900,
            }),
        ),
        (
            "charging",
            json!({
                "name": "EV laadt",
                "value_template": "{{ 'ON' if value_json.charging else 'OFF' }}",
                "device_class": "power",
                "payload_on": "ON",
                "payload_off": "OFF",
                "binary": true,
                "icon": "mdi:ev-plug-ccs2",
                "expire_after": 120,
            }),
        ),
        (
            "status",
            json!({
                "name": "EV-status",
                "value_template": "{{ value_json.status }}",
                "icon": "mdi:information-outline",
                "entity_category": "diagnostic",
            }),
        ),
    ]
}

pub struct MqttExporter {
    config: MqttConfig,
    asset_id: String,
    asset_name: String,
    version: String,
    payload_fn: Arc<dyn Fn() -> Value + Send + Sync>,
    connected: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    client: Option<Client>,
    last_publish: Arc<Mutex<Option<DateTime<Utc>>>>,
    last_error: Arc<Mutex<String>>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl MqttExporter {
    pub fn new(
        config: MqttConfig,
        payload_fn: Arc<dyn Fn() -> Value + Send + Sync>,
        asset_id: &str,
        asset_name: &str,
        version: &str,
    ) -> Self {
        Self {
            config,
            asset_id: asset_id.to_string(),
            asset_name: asset_name.to_string(),
            version: version.to_string(),
            payload_fn,
            connected: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            client: None,
            last_publish: Arc::new(Mutex::new(None)),
            last_error: Arc::new(Mutex::new(String::new())),
            handles: Vec::new(),
        }
    }

    pub fn node_id(&self) -> String {
        format!("kden_ev_{}", slug(&self.asset_id))
    }

    pub fn state_topic(&self) -> String {
        format!("{}/ev/{}/state", self.config.topic_prefix, slug(&self.asset_id))
    }

    pub fn status_topic(&self) -> String {
        format!("{}/status", self.config.topic_prefix)
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    pub fn last_publish(&self) -> Option<DateTime<Utc>> {
        *self
            .last_publish
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn last_error(&self) -> String {
        self.last_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Start de exportthreads. Een ongeldige TLS-configuratie of een
    /// ontbrekende host wordt als fout teruggegeven (Python zet die in
    /// `_last_error` en start niet).
    pub fn start(&mut self) -> Result<(), String> {
        if !self.config.enabled {
            return Err("MQTT-export staat uit".to_string());
        }
        let client_id = format!(
            "kden-{}-{}",
            slug(&self.config.device_name),
            slug(&self.asset_id)
        );
        let mut options = mqtt_options(&self.config, client_id, 30)?;
        // Net als Python: de broker publiceert "offline" als de verbinding
        // onverwacht wegvalt.
        options.set_last_will(LastWill::new(
            self.status_topic(),
            b"offline".to_vec(),
            QoS::AtLeastOnce,
            true,
        ));
        self.connected.store(false, Ordering::Relaxed);
        self.stop.store(false, Ordering::Relaxed);
        // Ruime wachtrij: status + 8 discovery-berichten + statuspayload.
        let (client, mut connection) = Client::new(options, 64);
        self.client = Some(client.clone());
        // Client is goedkoop te klonen (Arc); de publiceerthread en de
        // event-loop krijgen elk een eigen kop.
        let client_event = client.clone();
        let client_publish = client.clone();

        let connected = self.connected.clone();
        let stop = self.stop.clone();
        let status_topic = self.status_topic();
        let discovery = self.build_discovery();
        let state_topic_event = self.state_topic();
        let payload_event = self.payload_fn.clone();
        let last_publish_event = self.last_publish.clone();
        let last_error_event = self.last_error.clone();

        // Event-loop thread: verbinding, status/discovery bij (her)verbinding
        // en direct de eerste state-publicatie, zoals Python's `_loop`.
        let handle = std::thread::spawn(move || {
            let mut published_discovery = false;
            for event in connection.iter() {
                match event {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        connected.store(true, Ordering::Relaxed);
                        set_last_error(&last_error_event, "");
                        try_publish_retained(
                            &client_event,
                            status_topic.clone(),
                            b"online".to_vec(),
                            &last_error_event,
                        );
                        if !published_discovery {
                            for (topic, payload) in &discovery {
                                try_publish_retained(
                                    &client_event,
                                    topic.clone(),
                                    payload.as_bytes().to_vec(),
                                    &last_error_event,
                                );
                            }
                            published_discovery = true;
                        }
                        let payload = payload_event();
                        if try_publish_retained(
                            &client_event,
                            state_topic_event.clone(),
                            compact_json(&payload).into_bytes(),
                            &last_error_event,
                        ) {
                            set_last_publish(&last_publish_event);
                            set_last_error(&last_error_event, "");
                        }
                    }
                    Ok(Event::Outgoing(Outgoing::Disconnect)) => break,
                    Err(error) => {
                        connected.store(false, Ordering::Relaxed);
                        published_discovery = false;
                        set_last_error(
                            &last_error_event,
                            format!("MQTT-verbinding mislukt: {error}"),
                        );
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            connected.store(false, Ordering::Relaxed);
        });
        self.handles.push(handle);

        // Publiceerthread: elke interval de EV-payload zolang verbonden.
        let config = self.config.clone();
        let payload_fn = self.payload_fn.clone();
        let state_topic = self.state_topic();
        let stop_publish = self.stop.clone();
        let connected_publish = self.connected.clone();
        let last_publish_publish = self.last_publish.clone();
        let last_error_publish = self.last_error.clone();
        let handle = std::thread::spawn(move || {
            let interval = Duration::from_secs(config.interval_s.clamp(2, 300) as u64);
            while !stop_publish.load(Ordering::Relaxed) {
                if connected_publish.load(Ordering::Relaxed) {
                    let payload = payload_fn();
                    if try_publish_retained(
                        &client_publish,
                        state_topic.clone(),
                        compact_json(&payload).into_bytes(),
                        &last_error_publish,
                    ) {
                        set_last_publish(&last_publish_publish);
                        set_last_error(&last_error_publish, "");
                    }
                }
                sleep_interruptible(interval, &stop_publish);
            }
        });
        self.handles.push(handle);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let status_topic = self.status_topic();
        if let Some(client) = self.client.take() {
            if self.connected.load(Ordering::Relaxed) {
                let _ = client.try_publish(
                    status_topic,
                    QoS::AtLeastOnce,
                    true,
                    b"offline".to_vec(),
                );
            }
            // Verbreekt de verbinding en laat de event-loop eindigen; anders
            // bleef `join()` wachten tot de broker weer iets stuurde.
            let _ = client.try_disconnect();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
        self.connected.store(false, Ordering::Relaxed);
    }

    fn build_discovery(&self) -> Vec<(String, String)> {
        let node = self.node_id();
        let device = json!({
            "identifiers": [node],
            "name": self.asset_name,
            "manufacturer": "KD Energy Control",
            "model": "HEMS EV-export",
            "sw_version": self.version,
        });
        let availability = json!({
            "availability_topic": self.status_topic(),
            "payload_available": "online",
            "payload_not_available": "offline",
        });
        let mut result = Vec::new();
        for (object_id, spec) in entity_specs() {
            let mut config_map = Map::new();
            if let Some(object) = spec.as_object() {
                for (key, value) in object {
                    config_map.insert(key.clone(), value.clone());
                }
            }
            let is_binary = config_map
                .get("binary")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            config_map.remove("binary");
            config_map.insert("name".to_string(), config_map.get("name").cloned().unwrap_or(Value::Null));
            config_map.insert(
                "unique_id".to_string(),
                Value::String(format!("{node}_{object_id}")),
            );
            config_map.insert(
                "object_id".to_string(),
                Value::String(format!("{node}_{object_id}")),
            );
            config_map.insert(
                "state_topic".to_string(),
                Value::String(self.state_topic()),
            );
            if let Some(availability_map) = availability.as_object() {
                for (key, value) in availability_map {
                    config_map.insert(key.clone(), value.clone());
                }
            }
            config_map.insert("device".to_string(), device.clone());
            let kind = if is_binary { "binary_sensor" } else { "sensor" };
            let topic = format!("{}/{}/{}/{}/config", self.config.discovery_prefix, kind, node, object_id);
            result.push((topic, compact_json(&Value::Object(config_map))));
        }
        result
    }
}

/// Synchrone verbindingstest voor `/api/mqtt/test`.
pub fn test_connection(config: &MqttConfig) -> Value {
    if config.host.is_empty() {
        return json!({"ok": false, "message": "MQTT-host is niet ingesteld"});
    }
    let options = match mqtt_options(
        config,
        format!("kden-test-{}", Utc::now().timestamp()),
        10,
    ) {
        Ok(options) => options,
        Err(error) => {
            return json!({"ok": false, "message": format!("MQTT-verbinding mislukt: {error}")})
        }
    };
    let (client, mut connection) = Client::new(options, 8);
    let config = config.clone();
    let result = std::thread::spawn(move || {
        let mut queued = false;
        for event in connection.iter().take(60) {
            match event {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    if let Err(error) = client.try_publish(
                        format!("{}/test", config.topic_prefix),
                        QoS::AtMostOnce,
                        false,
                        compact_json(&json!({"ok": true, "source": "kd-energy-control"}))
                            .into_bytes(),
                    ) {
                        return json!({"ok": false, "message": format!("MQTT-publicatie mislukt: {error}")});
                    }
                    // Wacht tot de publicatie én de disconnect door de
                    // eventloop zijn verwerkt; anders sluit de socket voordat
                    // de testpublicatie de deur uit is.
                    let _ = client.try_disconnect();
                    queued = true;
                }
                Ok(Event::Outgoing(Outgoing::Disconnect)) if queued => {
                    return json!({"ok": true, "message": format!("Verbonden met {}:{}", config.host, config.port)});
                }
                Err(err) => {
                    return json!({"ok": false, "message": format!("MQTT-verbinding mislukt: {err}")});
                }
                _ => {}
            }
        }
        json!({"ok": false, "message": "MQTT-broker bereikbaar, maar verbinding kwam niet tot stand"})
    });
    result.join().unwrap_or(json!({"ok": false, "message": "testthread mislukt"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumqttc::{TlsConfiguration, Transport};

    fn exporter(config: MqttConfig) -> MqttExporter {
        MqttExporter::new(
            config,
            Arc::new(|| json!({})),
            "ev_charger",
            "EV-laadpaal",
            "0.2.18",
        )
    }

    #[test]
    fn discovery_identity_and_topics_match_python() {
        let exporter = exporter(MqttConfig::default());
        assert_eq!(exporter.node_id(), "kden_ev_ev_charger");
        assert_eq!(exporter.state_topic(), "kden/ev/ev_charger/state");
        assert_eq!(exporter.status_topic(), "kden/status");
        let discovery = exporter.build_discovery();
        assert_eq!(discovery.len(), 8);

        let power_topic = "homeassistant/sensor/kden_ev_ev_charger/power/config";
        let (_, raw) = discovery
            .iter()
            .find(|(topic, _)| topic == power_topic)
            .expect("power-discovery");
        let payload: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(payload["unique_id"], json!("kden_ev_ev_charger_power"));
        assert_eq!(payload["object_id"], json!("kden_ev_ev_charger_power"));
        assert_eq!(payload["state_topic"], json!("kden/ev/ev_charger/state"));
        assert_eq!(payload["availability_topic"], json!("kden/status"));
        assert_eq!(
            payload["device"]["identifiers"],
            json!(["kden_ev_ev_charger"])
        );
        assert_eq!(payload["device"]["name"], json!("EV-laadpaal"));
        assert_eq!(
            payload["device"]["manufacturer"],
            json!("KD Energy Control")
        );
        assert!(payload.get("binary").is_none());
        assert!(discovery.iter().any(|(topic, _)| {
            topic == "homeassistant/binary_sensor/kden_ev_ev_charger/charging/config"
        }));
    }

    #[test]
    fn slug_collapses_invalid_runs_like_python() {
        assert_eq!(slug("  Wasmachine  plug! "), "wasmachine_plug");
        assert_eq!(slug("EV--laadpaal (simulator)"), "ev_laadpaal_simulator");
        assert_eq!(slug("___"), "ev");
        assert_eq!(slug("A__B"), "a__b");
    }

    #[test]
    fn options_use_tls_only_when_configured() {
        let mut config = MqttConfig::default();
        config.host = "localhost".to_string();
        let options = mqtt_options(&config, "kden-test".to_string(), 10).unwrap();
        assert!(matches!(options.transport(), Transport::Tcp));

        config.tls = true;
        let options = mqtt_options(&config, "kden-test".to_string(), 10).unwrap();
        assert!(matches!(
            options.transport(),
            Transport::Tls(TlsConfiguration::Rustls(_))
        ));

        config.tls_insecure = true;
        let options = mqtt_options(&config, "kden-test".to_string(), 10).unwrap();
        assert!(matches!(
            options.transport(),
            Transport::Tls(TlsConfiguration::Rustls(_))
        ));
    }

    #[test]
    fn start_reports_disabled_or_missing_host_without_panicking() {
        let mut config = MqttConfig::default();
        assert_eq!(
            exporter(config.clone()).start().unwrap_err(),
            "MQTT-export staat uit"
        );
        config.enabled = true;
        config.host.clear();
        assert_eq!(
            exporter(config).start().unwrap_err(),
            "MQTT-host is niet ingesteld"
        );
    }
}
