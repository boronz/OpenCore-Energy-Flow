//! HomeWizard P1-adapter: pollt API v1/v2 en levert een canonieke MeterReading.
//!
//! Rust-port van `hems/plugins/homewizard_p1/`. De P1-meter gebruikt HTTPS met
//! een certificaat op hostnaam `appliance/p1dongle/<serial>`. reqwest kan de
//! SNI-hostnaam niet overschrijven (upstream-issue seanmonstar/reqwest#2179),
//! dus valideren we de certificaatketen tegen het meegeleverde HomeWizard-CA
//! en laten we de hostnaamcontrole los; de ketenvalidatie blijft gehandhaafd.

use crate::base::{Adapter, AdapterCore, AdapterSnapshot};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hems_core::config::AdapterConfig;
use hems_core::domain::{
    AssetConfig, AssetKind, AssetState, CommandResult, ControlCommand, DeviceHealth, MeterReading,
};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const HOMEWIZARD_CA_PEM: &str = include_str!("../../assets/homewizard-ca.pem");

// ---------------------------------------------------------------------------
// Fouten
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum HomeWizardError {
    #[error("{0}")]
    Auth(String),
    #[error("{0}")]
    Other(String),
}

// ---------------------------------------------------------------------------
// Meetmodel (API v2-vorm; v1 wordt eerst genormaliseerd)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct HomeWizardMeasurement {
    pub unique_id: Option<String>,
    pub protocol_version: Option<i64>,
    pub meter_model: Option<String>,
    pub timestamp: Option<String>,
    pub tariff: Option<i64>,

    pub energy_import_kwh: Option<f64>,
    pub energy_import_t1_kwh: Option<f64>,
    pub energy_import_t2_kwh: Option<f64>,
    pub energy_import_t3_kwh: Option<f64>,
    pub energy_import_t4_kwh: Option<f64>,
    pub energy_export_kwh: Option<f64>,
    pub energy_export_t1_kwh: Option<f64>,
    pub energy_export_t2_kwh: Option<f64>,
    pub energy_export_t3_kwh: Option<f64>,
    pub energy_export_t4_kwh: Option<f64>,

    pub power_w: Option<f64>,
    pub power_l1_w: Option<f64>,
    pub power_l2_w: Option<f64>,
    pub power_l3_w: Option<f64>,
    pub voltage_v: Option<f64>,
    pub voltage_l1_v: Option<f64>,
    pub voltage_l2_v: Option<f64>,
    pub voltage_l3_v: Option<f64>,
    pub current_a: Option<f64>,
    pub current_l1_a: Option<f64>,
    pub current_l2_a: Option<f64>,
    pub current_l3_a: Option<f64>,
    pub frequency_hz: Option<f64>,

    pub external: Vec<Value>,
}

impl HomeWizardMeasurement {
    pub fn import_total(&self) -> Option<f64> {
        if let Some(v) = self.energy_import_kwh {
            return Some(v);
        }
        let present: Vec<f64> = [
            self.energy_import_t1_kwh,
            self.energy_import_t2_kwh,
            self.energy_import_t3_kwh,
            self.energy_import_t4_kwh,
        ]
        .into_iter()
        .flatten()
        .collect();
        if present.is_empty() {
            None
        } else {
            Some(present.iter().sum())
        }
    }

    pub fn export_total(&self) -> Option<f64> {
        if let Some(v) = self.energy_export_kwh {
            return Some(v);
        }
        let present: Vec<f64> = [
            self.energy_export_t1_kwh,
            self.energy_export_t2_kwh,
            self.energy_export_t3_kwh,
            self.energy_export_t4_kwh,
        ]
        .into_iter()
        .flatten()
        .collect();
        if present.is_empty() {
            None
        } else {
            Some(present.iter().sum())
        }
    }

    pub fn gas_m3(&self) -> Option<f64> {
        for external in &self.external {
            let is_gas = external.get("type").and_then(|v| v.as_str()) == Some("gas_meter")
                && external.get("unit").and_then(|v| v.as_str()) == Some("m3");
            if is_gas {
                if let Some(value) = external.get("value").and_then(|v| v.as_f64()) {
                    return Some(value);
                }
            }
        }
        None
    }

    pub fn phases(&self) -> i64 {
        if [self.power_l3_w, self.voltage_l3_v, self.current_l3_a]
            .iter()
            .any(|v| v.is_some())
        {
            return 3;
        }
        if [self.power_l2_w, self.voltage_l2_v, self.current_l2_a]
            .iter()
            .any(|v| v.is_some())
        {
            return 2;
        }
        1
    }
}

/// Vertaal HomeWizard API v1-veldnamen naar het v2-model.
pub fn normalize_v1(payload: &Value) -> Value {
    let Value::Object(map) = payload else {
        return payload.clone();
    };
    let mut normalized = map.clone();
    const MAPPINGS: [(&str, &str); 24] = [
        ("energy_import_kwh", "total_power_import_kwh"),
        ("energy_import_t1_kwh", "total_power_import_t1_kwh"),
        ("energy_import_t2_kwh", "total_power_import_t2_kwh"),
        ("energy_import_t3_kwh", "total_power_import_t3_kwh"),
        ("energy_import_t4_kwh", "total_power_import_t4_kwh"),
        ("energy_export_kwh", "total_power_export_kwh"),
        ("energy_export_t1_kwh", "total_power_export_t1_kwh"),
        ("energy_export_t2_kwh", "total_power_export_t2_kwh"),
        ("energy_export_t3_kwh", "total_power_export_t3_kwh"),
        ("energy_export_t4_kwh", "total_power_export_t4_kwh"),
        ("power_w", "active_power_w"),
        ("power_l1_w", "active_power_l1_w"),
        ("power_l2_w", "active_power_l2_w"),
        ("power_l3_w", "active_power_l3_w"),
        ("voltage_v", "active_voltage_v"),
        ("voltage_l1_v", "active_voltage_l1_v"),
        ("voltage_l2_v", "active_voltage_l2_v"),
        ("voltage_l3_v", "active_voltage_l3_v"),
        ("current_a", "active_current_a"),
        ("current_l1_a", "active_current_l1_a"),
        ("current_l2_a", "active_current_l2_a"),
        ("current_l3_a", "active_current_l3_a"),
        ("frequency_hz", "active_frequency_hz"),
        ("protocol_version", "smr_version"),
    ];
    for (target, source) in MAPPINGS {
        if !normalized.contains_key(target) {
            if let Some(value) = map.get(source) {
                normalized.insert(target.to_string(), value.clone());
            }
        }
    }
    if !normalized.contains_key("energy_import_kwh") {
        let parts: Vec<f64> = (1..=4)
            .filter_map(|i| {
                map.get(&format!("total_power_import_t{i}_kwh"))
                    .and_then(|v| v.as_f64())
            })
            .collect();
        if !parts.is_empty() {
            normalized.insert("energy_import_kwh".to_string(), json!(parts.iter().sum::<f64>()));
        }
    }
    if !normalized.contains_key("energy_export_kwh") {
        let parts: Vec<f64> = (1..=4)
            .filter_map(|i| {
                map.get(&format!("total_power_export_t{i}_kwh"))
                    .and_then(|v| v.as_f64())
            })
            .collect();
        if !parts.is_empty() {
            normalized.insert("energy_export_kwh".to_string(), json!(parts.iter().sum::<f64>()));
        }
    }
    if !normalized.contains_key("voltage_l1_v") {
        if let Some(v) = normalized.get("voltage_v").cloned() {
            normalized.insert("voltage_l1_v".to_string(), v);
        }
    }
    if !normalized.contains_key("current_l1_a") {
        if let Some(v) = normalized.get("current_a").cloned() {
            normalized.insert("current_l1_a".to_string(), v);
        }
    }
    if let Some(gas) = map.get("total_gas_m3") {
        let external_empty = normalized
            .get("external")
            .and_then(|v| v.as_array())
            .map(Vec::is_empty)
            .unwrap_or(true);
        if external_empty {
            normalized.insert(
                "external".to_string(),
                json!([{
                    "type": "gas_meter",
                    "value": gas,
                    "unit": "m3",
                    "timestamp": map.get("gas_timestamp").cloned().unwrap_or(Value::Null),
                }]),
            );
        }
    }
    Value::Object(normalized)
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct HomeWizardClient {
    token: String,
    api_version: String,
    base_url: String,
    http: Option<reqwest::Client>,
    build_error: String,
}

impl HomeWizardClient {
    pub fn new(
        host: &str,
        port: u16,
        token: &str,
        timeout_s: f64,
        _verify_tls: bool,
        api_version: &str,
    ) -> Self {
        let api_version = if api_version.trim().is_empty() { "2" } else { api_version.trim() };
        let scheme = if api_version == "1" { "http" } else { "https" };
        let base_url = format!("{scheme}://{host}:{port}");
        let mut builder = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs_f64(timeout_s.max(0.5)))
            .user_agent("OpenCore-Energy-Flow/1.0");
        if api_version != "1" {
            match reqwest::Certificate::from_pem(HOMEWIZARD_CA_PEM.as_bytes()) {
                Ok(cert) => {
                    builder = builder.add_root_certificate(cert);
                    // Zie module-documentatie: SNI-override is niet beschikbaar
                    // in reqwest; de CA-ketenvalidatie blijft gehandhaafd.
                    builder = builder.danger_accept_invalid_hostnames(true);
                }
                Err(e) => {
                    return Self {
                        token: token.to_string(),
                        api_version: api_version.to_string(),
                        base_url,
                        http: None,
                        build_error: format!("HomeWizard CA-certificaat ongeldig: {e}"),
                    };
                }
            }
        }
        match builder.build() {
            Ok(http) => Self {
                token: token.to_string(),
                api_version: api_version.to_string(),
                base_url,
                http: Some(http),
                build_error: String::new(),
            },
            Err(e) => Self {
                token: token.to_string(),
                api_version: api_version.to_string(),
                base_url,
                http: None,
                build_error: format!("HTTP-client bouwen mislukt: {e}"),
            },
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn request(&self, path: &str) -> Result<Value, HomeWizardError> {
        let Some(http) = &self.http else {
            return Err(HomeWizardError::Other(self.build_error.clone()));
        };
        let url = format!("{}{path}", self.base_url);
        let mut req = http.get(&url).header("Accept", "application/json");
        if self.api_version != "1" {
            req = req.header("X-Api-Version", "2");
            if self.token.is_empty() {
                return Err(HomeWizardError::Auth("HomeWizard-token ontbreekt".into()));
            }
            req = req.header("Authorization", format!("Bearer {}", self.token));
        }
        let response = req
            .send()
            .await
            .map_err(|e| HomeWizardError::Other(format!("HomeWizard niet bereikbaar: {e}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(HomeWizardError::Auth("HomeWizard wees het token af (401)".into()));
        }
        if !status.is_success() {
            return Err(HomeWizardError::Other(format!("HomeWizard gaf HTTP {status}")));
        }
        let payload: Value = response
            .json()
            .await
            .map_err(|_| HomeWizardError::Other("HomeWizard gaf geen geldige JSON".into()))?;
        Ok(payload)
    }

    pub async fn measurement(&self) -> Result<Value, HomeWizardError> {
        let path = if self.api_version == "1" { "/api/v1/data" } else { "/api/measurement" };
        let payload = self.request(path).await?;
        if !payload.is_object() {
            return Err(HomeWizardError::Other("HomeWizard meting gaf geen object".into()));
        }
        Ok(payload)
    }

    pub async fn device_info(&self) -> Result<Value, HomeWizardError> {
        let payload = self.request("/api").await?;
        if !payload.is_object() {
            return Err(HomeWizardError::Other("HomeWizard device-info gaf geen object".into()));
        }
        Ok(payload)
    }
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct P1State {
    measurement: Option<HomeWizardMeasurement>,
    last_ok: Option<DateTime<Utc>>,
    last_error: String,
    consecutive_errors: i64,
    device_info: Value,
    serial: String,
}

pub struct HomeWizardP1Adapter {
    core: Arc<AdapterCore>,
    client: HomeWizardClient,
    state: Arc<tokio::sync::Mutex<P1State>>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<tokio::sync::Notify>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    host: String,
    port: u16,
    token: String,
    api_version: String,
    poll_interval_s: f64,
    stale_after_s: f64,
    phases_default: i64,
}

impl HomeWizardP1Adapter {
    fn stale_snapshot(&self, warning: &str) -> AdapterSnapshot {
        let now = Utc::now();
        let asset_id = self
            .core
            .first_asset_of_kind(AssetKind::GridMeter)
            .map(|a| a.id.clone())
            .unwrap_or_else(|| self.core.adapter_id().to_string());
        let state = AssetState {
            asset_id,
            kind: AssetKind::GridMeter,
            ts: now,
            received_ts: None,
            source_ts: None,
            quality: hems_core::domain::MeasurementQuality::Unknown,
            sequence: 0,
            online: false,
            power_w: 0.0,
            soc_pct: None,
            energy_kwh: None,
            temperature_c: None,
            current_a: None,
            phases: None,
            phase: None,
            health: DeviceHealth::Offline,
            detail: warning.to_string(),
            extra: Map::new(),
        };
        let mut warnings = vec![warning.to_string()];
        for w in self.core.warnings() {
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
        AdapterSnapshot {
            states: vec![state],
            meter: None,
            warnings,
        }
    }

    fn meter_reading(
        &self,
        measurement: &HomeWizardMeasurement,
        now: DateTime<Utc>,
        serial: &str,
        device_info: &Value,
    ) -> MeterReading {
        let phase_powers: Vec<f64> = [
            measurement.power_l1_w,
            measurement.power_l2_w,
            measurement.power_l3_w,
        ]
        .into_iter()
        .flatten()
        .collect();
        let power = measurement.power_w.unwrap_or_else(|| phase_powers.iter().sum());
        let phases = measurement.phases().max(self.phases_default).max(1);
        let voltage = measurement.voltage_v.or(measurement.voltage_l1_v).unwrap_or(230.0);
        let mut l1 = measurement.current_l1_a;
        let mut l2 = measurement.current_l2_a;
        let mut l3 = measurement.current_l3_a;
        if l1.is_none() {
            if let Some(p) = measurement.power_l1_w {
                if voltage > 0.0 {
                    l1 = Some(p.abs() / voltage);
                }
            }
        }
        if l2.is_none() {
            if let Some(p) = measurement.power_l2_w {
                if voltage > 0.0 {
                    l2 = Some(p.abs() / voltage);
                }
            }
        }
        if l3.is_none() {
            if let Some(p) = measurement.power_l3_w {
                if voltage > 0.0 {
                    l3 = Some(p.abs() / voltage);
                }
            }
        }
        let mut extra = Map::new();
        extra.insert("unique_id".into(), json!(measurement.unique_id));
        extra.insert("meter_model".into(), json!(measurement.meter_model));
        extra.insert("protocol_version".into(), json!(measurement.protocol_version));
        extra.insert("meter_timestamp".into(), json!(measurement.timestamp));
        extra.insert("frequency_hz".into(), json!(measurement.frequency_hz));
        extra.insert("power_l1_w".into(), json!(measurement.power_l1_w));
        extra.insert("power_l2_w".into(), json!(measurement.power_l2_w));
        extra.insert("power_l3_w".into(), json!(measurement.power_l3_w));
        extra.insert("serial".into(), json!(serial));
        extra.insert("device_info".into(), device_info.clone());
        MeterReading {
            ts: now,
            received_ts: Some(now),
            source_ts: None,
            quality: hems_core::domain::MeasurementQuality::Good,
            sequence: 0,
            power_import_w: power.max(0.0),
            power_export_w: (-power).max(0.0),
            current_l1_a: l1.unwrap_or(0.0).abs(),
            current_l2_a: if phases >= 2 { l2.unwrap_or(0.0).abs() } else { 0.0 },
            current_l3_a: if phases >= 3 { l3.unwrap_or(0.0).abs() } else { 0.0 },
            voltage_l1_v: measurement.voltage_l1_v.unwrap_or(voltage),
            voltage_l2_v: measurement.voltage_l2_v.unwrap_or(voltage),
            voltage_l3_v: measurement.voltage_l3_v.unwrap_or(voltage),
            import_energy_kwh: measurement.import_total(),
            export_energy_kwh: measurement.export_total(),
            gas_m3: measurement.gas_m3(),
            tariff_indicator: measurement.tariff,
            phases,
            source: "homewizard_p1".to_string(),
            extra,
        }
    }
}

#[async_trait]
impl Adapter for HomeWizardP1Adapter {
    fn adapter_type(&self) -> &'static str {
        "homewizard_p1"
    }

    fn core(&self) -> &AdapterCore {
        &self.core
    }

    /// Een externe P1-meter is leidend boven de inverter-CT (Deye: 100).
    fn meter_priority(&self) -> i32 {
        110
    }

    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        if self.host.is_empty() {
            self.core.set_health(DeviceHealth::Offline, "HomeWizard host ontbreekt");
            self.core.warning("HomeWizard: host ontbreekt");
            return Ok(());
        }
        if self.api_version != "1" && self.token.is_empty() {
            self.core
                .set_health(DeviceHealth::Offline, "HomeWizard-token ontbreekt; koppel het apparaat eerst");
            self.core.warning("HomeWizard: token ontbreekt");
            return Ok(());
        }
        if self.task.lock().await.is_some() {
            return Ok(());
        }
        self.stop.store(false, Ordering::Relaxed);
        let state = self.state.clone();
        let core = self.core.clone();
        let client = self.client.clone();
        let stop = self.stop.clone();
        let stop_notify = self.stop_notify.clone();
        let api_version = self.api_version.clone();
        let poll_interval_s = self.poll_interval_s;
        let task = tokio::spawn(async move {
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let started = std::time::Instant::now();
                let errors;
                match client.measurement().await {
                    Ok(payload) => {
                        let normalized = if api_version == "1" {
                            normalize_v1(&payload)
                        } else {
                            payload
                        };
                        let measurement =
                            serde_json::from_value::<HomeWizardMeasurement>(normalized).unwrap_or_default();
                        let mut st = state.lock().await;
                        if measurement.unique_id.is_some() && st.serial.is_empty() {
                            // Handmatige configuratie zonder mDNS-serial.
                            st.serial = measurement.unique_id.clone().unwrap_or_default();
                        }
                        st.measurement = Some(measurement);
                        st.last_ok = Some(Utc::now());
                        st.consecutive_errors = 0;
                        st.last_error = String::new();
                        errors = 0;
                        drop(st);
                        core.set_health(DeviceHealth::Online, "HomeWizard P1 online");
                    }
                    Err(HomeWizardError::Auth(err)) => {
                        let mut st = state.lock().await;
                        st.last_error = err.clone();
                        st.consecutive_errors += 1;
                        errors = st.consecutive_errors;
                        drop(st);
                        core.set_health(DeviceHealth::Offline, &err);
                        core.warning("HomeWizard: token geweigerd; koppel opnieuw.");
                    }
                    Err(HomeWizardError::Other(err)) => {
                        let mut st = state.lock().await;
                        st.last_error = err.clone();
                        st.consecutive_errors += 1;
                        errors = st.consecutive_errors;
                        drop(st);
                        core.set_health(DeviceHealth::Offline, &err);
                        if errors == 1 {
                            core.warning(&format!("HomeWizard: {err}"));
                        }
                    }
                }
                let elapsed = started.elapsed().as_secs_f64();
                let wait = if errors == 0 {
                    (poll_interval_s - elapsed).max(0.5)
                } else {
                    (2.0 * (errors - 1).max(0) as f64).min(30.0).max(poll_interval_s)
                };
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs_f64(wait)) => {}
                    _ = stop_notify.notified() => break,
                }
            }
        });
        *self.task.lock().await = Some(task);
        self.core
            .set_health(DeviceHealth::Unknown, "wacht op eerste meting");
        Ok(())
    }

    async fn stop(self: Arc<Self>) -> anyhow::Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.stop_notify.notify_waiters();
        if let Some(task) = self.task.lock().await.take() {
            let _ = task.await;
        }
        self.core.set_health(DeviceHealth::Offline, "gestopt");
        Ok(())
    }

    async fn read(&self) -> AdapterSnapshot {
        let now = Utc::now();
        let st = self.state.lock().await;
        let (Some(measurement), Some(last_ok)) = (&st.measurement, st.last_ok) else {
            return self.stale_snapshot("nog geen HomeWizard-meting");
        };
        let age = (now - last_ok).num_milliseconds() as f64 / 1000.0;
        if age > self.stale_after_s {
            drop(st);
            self.core
                .set_health(DeviceHealth::Offline, &format!("laatste meting {age:.0} s oud"));
            return self.stale_snapshot(&format!("laatste meting {age:.0} s oud"));
        }
        let reading = self.meter_reading(measurement, now, &st.serial, &st.device_info);
        let grid = self.core.first_asset_of_kind(AssetKind::GridMeter);
        let asset_id = grid
            .map(|a| a.id.clone())
            .unwrap_or_else(|| self.core.adapter_id().to_string());
        let mut extra = Map::new();
        extra.insert("current_l1_a".into(), json!(reading.current_l1_a));
        extra.insert("current_l2_a".into(), json!(reading.current_l2_a));
        extra.insert("current_l3_a".into(), json!(reading.current_l3_a));
        extra.insert("import_energy_kwh".into(), json!(reading.import_energy_kwh));
        extra.insert("export_energy_kwh".into(), json!(reading.export_energy_kwh));
        extra.insert("serial".into(), json!(st.serial));
        extra.insert("device_info".into(), st.device_info.clone());
        let state = AssetState {
            asset_id,
            kind: AssetKind::GridMeter,
            ts: now,
            received_ts: Some(now),
            source_ts: None,
            quality: hems_core::domain::MeasurementQuality::Good,
            sequence: 0,
            online: true,
            power_w: reading.net_power_w(),
            soc_pct: None,
            energy_kwh: reading.import_energy_kwh,
            temperature_c: None,
            current_a: Some(reading.max_current_a()),
            phases: Some(reading.phases),
            phase: None,
            health: DeviceHealth::Online,
            detail: "HomeWizard P1".to_string(),
            extra,
        };
        AdapterSnapshot {
            states: vec![state],
            meter: Some(reading),
            warnings: self.core.warnings(),
        }
    }

    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        self.core.result(
            command,
            false,
            false,
            "HomeWizard P1 is een meetapparaat en kan niet worden aangestuurd",
        )
    }

    fn diagnostics(&self) -> Value {
        let st = self.state.try_lock();
        let (serial, last_read_at, decoded) = match st {
            Ok(st) => (
                st.serial.clone(),
                st.last_ok.map(|t| t.to_rfc3339()),
                json!({
                    "power_w": st.measurement.as_ref().and_then(|m| m.power_w),
                    "import_kwh": st.measurement.as_ref().and_then(|m| m.import_total()),
                    "export_kwh": st.measurement.as_ref().and_then(|m| m.export_total()),
                    "gas_m3": st.measurement.as_ref().and_then(|m| m.gas_m3()),
                }),
            ),
            Err(_) => (String::new(), None, json!({})),
        };
        self.core.diagnostics(
            self.adapter_type(),
            json!({
                "plugin": "homewizard_p1",
                "api_version": self.api_version,
                "host": self.host,
                "port": self.port,
                "serial": serial,
                "last_read_at": last_read_at,
                "decoded": decoded,
            }),
        )
    }
}

pub fn build(
    adapter_config: &AdapterConfig,
    assets: Vec<AssetConfig>,
    _tz: chrono_tz::Tz,
) -> HomeWizardP1Adapter {
    let core = Arc::new(AdapterCore::new(&adapter_config.id, &adapter_config.options, assets));
    let host = core.option_str("host");
    let port = core.option_int("port", 443) as u16;
    let token = core.option_str("token");
    let poll_interval_s = core.option_float("poll_interval_s", 1.0).max(0.5);
    let timeout_s = core.option_float("timeout_s", 2.5).max(0.5);
    let stale_after_s = core.option_float("stale_after_s", 5.0).max(2.0);
    let verify_tls = core.option_bool("verify_tls", true);
    let api_version = {
        let v = core.option_str("api_version");
        if v.is_empty() { "2".to_string() } else { v }
    };
    let grid = core.first_asset_of_kind(AssetKind::GridMeter);
    let phases_default = grid.map(|a| a.limits.phases).filter(|p| *p > 0).unwrap_or(3);

    let client = HomeWizardClient::new(&host, port, &token, timeout_s, verify_tls, &api_version);

    HomeWizardP1Adapter {
        core,
        client,
        state: Arc::new(tokio::sync::Mutex::new(P1State::default())),
        stop: Arc::new(AtomicBool::new(false)),
        stop_notify: Arc::new(tokio::sync::Notify::new()),
        task: tokio::sync::Mutex::new(None),
        host,
        port,
        token,
        api_version,
        poll_interval_s,
        stale_after_s,
        phases_default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn v2_measurement_parses() {
        let payload = json!({
            "unique_id": "abc123",
            "power_w": -1500.0,
            "energy_import_kwh": 1234.5,
            "energy_export_kwh": 678.9,
            "current_l1_a": 3.2,
            "current_l2_a": 2.1,
            "current_l3_a": 1.0,
            "voltage_l1_v": 230.0,
            "timestamp": "2026-06-01T12:00:00+00:00",
            "external": [{"type": "gas_meter", "value": 99.5, "unit": "m3"}],
        });
        let m: HomeWizardMeasurement = serde_json::from_value(payload).unwrap();
        assert_eq!(m.import_total(), Some(1234.5));
        assert_eq!(m.export_total(), Some(678.9));
        assert_eq!(m.gas_m3(), Some(99.5));
        assert_eq!(m.phases(), 3);
    }

    #[test]
    fn import_total_sums_tariff_segments() {
        let payload = json!({
            "energy_import_t1_kwh": 100.0,
            "energy_import_t2_kwh": 50.0,
            "energy_import_t3_kwh": 25.0,
            "energy_import_t4_kwh": 25.0,
        });
        let m: HomeWizardMeasurement = serde_json::from_value(payload).unwrap();
        assert_eq!(m.import_total(), Some(200.0));
        assert_eq!(m.export_total(), None);
    }

    #[test]
    fn v1_normalization_maps_fields() {
        let payload = json!({
            "total_power_import_kwh": 1000.0,
            "total_power_export_kwh": 200.0,
            "active_power_w": -300.0,
            "active_current_l1_a": 2.0,
            "active_voltage_l1_v": 230.0,
            "active_voltage_v": 230.0,
            "smr_version": 5,
            "total_gas_m3": 42.0,
        });
        let normalized = normalize_v1(&payload);
        assert_eq!(normalized["energy_import_kwh"], json!(1000.0));
        assert_eq!(normalized["energy_export_kwh"], json!(200.0));
        assert_eq!(normalized["power_w"], json!(-300.0));
        assert_eq!(normalized["current_l1_a"], json!(2.0));
        assert_eq!(normalized["protocol_version"], json!(5));
        let m: HomeWizardMeasurement = serde_json::from_value(normalized).unwrap();
        assert_eq!(m.gas_m3(), Some(42.0));
        assert_eq!(m.phases(), 1);
    }

    #[test]
    fn v1_normalization_sums_tariff_segments() {
        let payload = json!({
            "total_power_import_t1_kwh": 10.0,
            "total_power_import_t2_kwh": 20.0,
            "total_power_export_t1_kwh": 5.0,
        });
        let normalized = normalize_v1(&payload);
        assert_eq!(normalized["energy_import_kwh"], json!(30.0));
        assert_eq!(normalized["energy_export_kwh"], json!(5.0));
    }

    #[test]
    fn phases_detection() {
        let m: HomeWizardMeasurement = serde_json::from_value(json!({"power_l2_w": 100.0})).unwrap();
        assert_eq!(m.phases(), 2);
        let m: HomeWizardMeasurement = serde_json::from_value(json!({"power_w": 100.0})).unwrap();
        assert_eq!(m.phases(), 1);
    }
}