//! MQTT-export met Home Assistant Discovery.
//!
//! Rust-port van `hems/runtime/mqtt.py`. De export is opzettelijk
//! losgekoppeld van de adapters: de runtime levert een kleine, read-only
//! payload en deze module publiceert die. Home Assistant maakt de entiteiten
//! automatisch aan via retained discovery-topics.

use chrono::{DateTime, Utc};
use hems_core::config::MqttConfig;
use rumqttc::{Client, Event, MqttOptions, Packet, QoS, Transport};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn slug(value: &str) -> String {
    let cleaned: String = value
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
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
            handles: Vec::new(),
        }
    }

    pub fn node_id(&self) -> String {
        format!("oce_ev_{}", slug(&self.asset_id))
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

    /// Start de exportthread's; retourneert false als MQTT uitstaat.
    pub fn start(&mut self) -> bool {
        if !self.config.enabled || self.config.host.is_empty() {
            return false;
        }
        if self.config.tls {
            tracing::warn!(
                "MQTT TLS is ingesteld maar de Rust-export ondersteunt nog geen TLS; \
                 gebruik een plain-text broker (core-mosquitto:1883)."
            );
            return false;
        }
        self.stop.store(false, Ordering::Relaxed);
        let mut options = MqttOptions::new(
            format!("opencore-{}-{}", slug(&self.config.device_name), slug(&self.asset_id)),
            self.config.host.clone(),
            self.config.port,
        );
        options.set_keep_alive(Duration::from_secs(30));
        if !self.config.username.is_empty() {
            options.set_credentials(self.config.username.clone(), self.config.password.clone());
        }
        let (client, mut connection) = Client::new(options, 10);
        // Client is goedkoop te klonen (Arc); de publiceerthread krijgt een
        // eigen kop voordat de oorspronkelijke naar de event-loop thread gaat.
        let client_publish = client.clone();

        let connected = self.connected.clone();
        let stop = self.stop.clone();
        let status_topic = self.status_topic();
        let discovery = self.build_discovery();

        // Event-loop thread: verbinding, discovery bij (her)verbinding.
        let handle = std::thread::spawn(move || {
            let mut published_discovery = false;
            for event in connection.iter() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match event {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        connected.store(true, Ordering::Relaxed);
                        let _ = client.publish(
                            status_topic.clone(),
                            QoS::AtLeastOnce,
                            true,
                            "online".as_bytes().to_vec(),
                        );
                        if !published_discovery {
                            for (topic, payload) in &discovery {
                                let _ = client.publish(
                                    topic.clone(),
                                    QoS::AtLeastOnce,
                                    true,
                                    payload.as_bytes().to_vec(),
                                );
                            }
                            published_discovery = true;
                        }
                    }
                    Err(_) => {
                        connected.store(false, Ordering::Relaxed);
                        published_discovery = false;
                    }
                    _ => {}
                }
            }
            connected.store(false, Ordering::Relaxed);
        });
        self.handles.push(handle);

        // Publice-thread: elke interval de EV-payload.
        let config = self.config.clone();
        let payload_fn = self.payload_fn.clone();
        let state_topic = self.state_topic();
        let stop_publish = self.stop.clone();
        let connected_publish = self.connected.clone();
        let handle = std::thread::spawn(move || {
            let interval = Duration::from_secs(config.interval_s.max(2) as u64);
            while !stop_publish.load(Ordering::Relaxed) {
                std::thread::sleep(interval);
                if stop_publish.load(Ordering::Relaxed) {
                    break;
                }
                if !connected_publish.load(Ordering::Relaxed) {
                    continue;
                }
                let payload = payload_fn();
                let _ = client_publish.publish(
                    state_topic.clone(),
                    QoS::AtLeastOnce,
                    true,
                    compact_json(&payload).into_bytes(),
                );
            }
        });
        self.handles.push(handle);
        true
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // De entiteiten hebben `expire_after`; een laatste "offline"-publicatie
        // is daarom niet vereist.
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
            "manufacturer": "OpenCore Energy Flow",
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
    let mut options = MqttOptions::new(format!("opencore-test-{}", Utc::now().timestamp()), config.host.clone(), config.port);
    options.set_keep_alive(Duration::from_secs(10));
    if !config.username.is_empty() {
        options.set_credentials(config.username.clone(), config.password.clone());
    }
    let (client, mut connection) = Client::new(options, 5);
    let config = config.clone();
    let result = std::thread::spawn(move || {
        for event in connection.iter().take(20) {
            match event {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    let _ = client.publish(
                        format!("{}/test", config.topic_prefix),
                        QoS::AtMostOnce,
                        false,
                        compact_json(&json!({"ok": true, "source": "opencore-energy-flow"})).into_bytes(),
                    );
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