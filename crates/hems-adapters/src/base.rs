//! Gedeelde adapter-interface voor alle hardware-koppelingen.
//!
//! Rust-port van `hems/adapters/base.py`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hems_core::domain::{
    AssetConfig, AssetKind, AssetState, Capability, CommandResult, ControlCommand, DeviceHealth,
    MeterReading,
};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

const MAX_EVENTS: usize = 2000;
const MAX_WARNINGS: usize = 100;

/// Eén gebeurtenis die de adapter aan de rest van de app afgeeft.
///
/// `kind` is een vrije string; de runtime en het grootboek begrijpen in ieder
/// geval `ev_session_started`, `ev_session_stopped`, `ev_meter` en `state`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AdapterEvent {
    pub kind: String,
    pub asset_id: String,
    pub ts: DateTime<Utc>,
    pub data: Value,
}

/// Momentopname van alle assets die deze adapter beheert.
#[derive(Debug, Clone, Default)]
pub struct AdapterSnapshot {
    pub states: Vec<AssetState>,
    pub meter: Option<MeterReading>,
    pub warnings: Vec<String>,
}

/// Deelbare mutabele adaptertoestand (gezondheid, waarschuwingen, events).
#[derive(Debug)]
pub struct AdapterShared {
    health: DeviceHealth,
    health_message: String,
    warnings: VecDeque<String>,
    events: VecDeque<AdapterEvent>,
}

impl Default for AdapterShared {
    fn default() -> Self {
        Self {
            health: DeviceHealth::Unknown,
            health_message: "nog niet gestart".to_string(),
            warnings: VecDeque::new(),
            events: VecDeque::new(),
        }
    }
}

impl AdapterShared {
    pub fn set_health(&mut self, health: DeviceHealth, message: &str) {
        self.health = health;
        if !message.is_empty() {
            self.health_message = message.to_string();
        }
    }

    pub fn health(&self) -> DeviceHealth {
        self.health
    }

    pub fn health_message(&self) -> &str {
        &self.health_message
    }

    /// Onthoud een waarschuwing (o.a. voor de snapshot) en log hem.
    pub fn warning(&mut self, message: &str) {
        if self.warnings.back().map(String::as_str) != Some(message) {
            self.warnings.push_back(message.to_string());
            while self.warnings.len() > MAX_WARNINGS {
                self.warnings.pop_front();
            }
            tracing::warn!("{message}");
        }
    }

    pub fn warnings(&self) -> Vec<String> {
        self.warnings.iter().cloned().collect()
    }

    pub fn emit(&mut self, kind: &str, asset_id: &str, data: Value) -> AdapterEvent {
        let event = AdapterEvent {
            kind: kind.to_string(),
            asset_id: asset_id.to_string(),
            ts: Utc::now(),
            data,
        };
        self.events.push_back(event.clone());
        while self.events.len() > MAX_EVENTS {
            self.events.pop_front();
        }
        event
    }

    pub fn drain_events(&mut self) -> Vec<AdapterEvent> {
        self.events.drain(..).collect()
    }
}

/// Basis die elke adapter insluit: identiteit, opties, assets en de
/// deelbare toestand.
pub struct AdapterCore {
    adapter_id: String,
    shared: Mutex<AdapterShared>,
    safe_mode: std::sync::atomic::AtomicBool,
    pub assets: Vec<AssetConfig>,
    pub options: Map<String, Value>,
}

impl AdapterCore {
    pub fn new(
        adapter_id: &str,
        options: &Map<String, Value>,
        assets: Vec<AssetConfig>,
    ) -> Self {
        Self {
            adapter_id: adapter_id.to_string(),
            shared: Mutex::new(AdapterShared::default()),
            safe_mode: std::sync::atomic::AtomicBool::new(false),
            assets,
            options: options.clone(),
        }
    }

    pub fn adapter_id(&self) -> &str {
        &self.adapter_id
    }

    pub fn shared(&self) -> MutexGuard<'_, AdapterShared> {
        // Vergrendelingsfouten zijn hier niet te verwachten (geen geneste
        // aanroepen); een poison zou een eerdere bug impliceren.
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_health(&self, health: DeviceHealth, message: &str) {
        self.shared().set_health(health, message);
    }

    pub fn health(&self) -> DeviceHealth {
        self.shared().health()
    }

    pub fn health_message(&self) -> String {
        self.shared().health_message().to_string()
    }

    pub fn warning(&self, message: &str) {
        self.shared().warning(message);
    }

    pub fn warnings(&self) -> Vec<String> {
        self.shared().warnings()
    }

    pub fn emit(&self, kind: &str, asset_id: &str, data: Value) {
        self.shared().emit(kind, asset_id, data);
    }

    pub fn drain_events(&self) -> Vec<AdapterEvent> {
        self.shared().drain_events()
    }

    pub fn safe_mode(&self) -> bool {
        self.safe_mode.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_safe_mode(&self, enabled: bool) {
        self.safe_mode.store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn asset(&self, asset_id: &str) -> Option<&AssetConfig> {
        self.assets.iter().find(|a| a.id == asset_id)
    }

    pub fn first_asset_of_kind(&self, kind: AssetKind) -> Option<&AssetConfig> {
        self.assets.iter().find(|a| a.kind == kind)
    }

    pub fn assets_of_kind(&self, kind: AssetKind) -> Vec<&AssetConfig> {
        self.assets.iter().filter(|a| a.kind == kind).collect()
    }

    pub fn capabilities(&self, asset_id: &str) -> Vec<Capability> {
        self.asset(asset_id)
            .map(|a| a.capabilities.clone())
            .unwrap_or_default()
    }

    // -- hulpfuncties voor subsystemen (zoals `_option_*` in Python) --------

    pub fn option_bool(&self, key: &str, default: bool) -> bool {
        match self.options.get(key) {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => matches!(
                s.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "ja" | "on" | "aan"
            ),
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
            _ => default,
        }
    }

    pub fn option_float(&self, key: &str, default: f64) -> f64 {
        self.options
            .get(key)
            .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(default)
    }

    pub fn option_int(&self, key: &str, default: i64) -> i64 {
        self.options
            .get(key)
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .unwrap_or(default)
    }

    pub fn option_str(&self, key: &str) -> String {
        self.options
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    }

    /// Bouw een CommandResult zoals `_result` in Python.
    pub fn result(
        &self,
        command: &ControlCommand,
        ok: bool,
        applied: bool,
        message: &str,
    ) -> CommandResult {
        CommandResult {
            asset_id: command.asset_id.clone(),
            command_id: if command.command_id.is_empty() {
                format!("{}-{}", self.adapter_id, command.action.as_str())
            } else {
                command.command_id.clone()
            },
            ok,
            applied,
            message: message.to_string(),
            ts: Utc::now(),
        }
    }

    /// Veilige technische momentopname voor de UI. Geheimen en tokens worden
    /// nooit via dit kanaal getoond.
    pub fn diagnostics(&self, adapter_type: &str, extra: Value) -> Value {
        let mut options_redacted = Value::Object(self.options.clone());
        redact_value(&mut options_redacted);
        let warnings: Vec<Value> = self
            .warnings()
            .iter()
            .rev()
            .take(10)
            .rev()
            .map(|w| Value::String(w.clone()))
            .collect();
        let mut map = match json!({
            "adapter_id": self.adapter_id,
            "type": adapter_type,
            "health": format!("{:?}", self.health()).to_lowercase(),
            "health_message": self.health_message(),
            "started": self.health() != DeviceHealth::Unknown || !self.warnings().is_empty(),
            "warnings": warnings,
            "options": options_redacted,
        }) {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        if let Value::Object(extra_map) = extra {
            for (key, value) in extra_map {
                map.insert(key, value);
            }
        }
        Value::Object(map)
    }
}

/// Verwijder tokens en wachtwoorden uit diagnostiek (zoals `redact_value`).
pub fn redact_value(value: &mut Value) {
    const SECRET_KEYS: [&str; 6] = ["token", "password", "api_key", "apikey", "secret", "access_token"];
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if SECRET_KEYS.contains(&key.to_lowercase().as_str()) {
                    *item = Value::String("***".to_string());
                } else {
                    redact_value(item);
                }
            }
        }
        Value::Array(list) => {
            for item in list.iter_mut() {
                redact_value(item);
            }
        }
        _ => {}
    }
}

/// Abstracte basisklasse voor alle hardware-adapters.
pub const REGISTER_READ_UNSUPPORTED: &str =
    "Deze adapter ondersteunt geen registeruitlezing";

#[async_trait]
pub trait Adapter: Send + Sync {
    /// Naam die in de configuratie als `AdapterConfig.type` gebruikt wordt.
    fn adapter_type(&self) -> &'static str;

    fn core(&self) -> &AdapterCore;

    /// Hogere waarde wint als meerdere adapters een netmeter leveren.
    fn meter_priority(&self) -> i32 {
        0
    }

    /// Start achtergrondwerk (verbinding, poll-lus). Mag niet blokkeren.
    ///
    /// Neemt `Arc<Self>` mee zodat de adapter zijn poll-lus kan spawnen met
    /// gedeelde state; de manager houdt zelf ook een `Arc` vast.
    async fn start(self: Arc<Self>) -> anyhow::Result<()>;

    /// Stop alle achtergrondtaken en sluit verbindingen netjes.
    async fn stop(self: Arc<Self>) -> anyhow::Result<()>;

    /// Lees de huidige toestand. Gooit nooit een fout.
    async fn read(&self) -> AdapterSnapshot;

    /// Lees een blok holding-registers voor diagnostiek. Alleen adapters met
    /// registertoegang (Deye) ondersteunen dit; de standaard meldt hetzelfde
    /// als Python's `NotImplementedError`.
    async fn read_register_block(
        &self,
        _address: u16,
        _count: u16,
    ) -> Result<Vec<u16>, String> {
        Err(REGISTER_READ_UNSUPPORTED.to_string())
    }

    /// Voer een commando uit. Standaard: niet ondersteund, geen fout.
    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        self.core().result(
            command,
            false,
            false,
            &format!(
                "adapter '{}' ondersteunt geen schrijfcommando's",
                self.core().adapter_id()
            ),
        )
    }

    fn health(&self) -> DeviceHealth {
        self.core().health()
    }

    fn health_message(&self) -> String {
        self.core().health_message()
    }

    fn warnings(&self) -> Vec<String> {
        self.core().warnings()
    }

    fn drain_events(&self) -> Vec<AdapterEvent> {
        self.core().drain_events()
    }

    fn set_safe_mode(&self, enabled: bool) {
        self.core().set_safe_mode(enabled);
    }

    fn diagnostics(&self) -> Value {
        self.core().diagnostics(self.adapter_type(), json!({}))
    }

    /// Optionele besturingsstatus voor `/api/status.battery_control`.
    /// Alleen adapters met een eigen batterijcontroller (Deye) vullen dit.
    fn control_status(&self) -> Option<Value> {
        None
    }

    /// Hulpprobe:asset hoort bij deze adapter?
    fn owns_asset(&self, asset_id: &str) -> bool {
        self.core().asset(asset_id).is_some()
    }
}

/// Bouw een AssetState met de adaptergezondheid als default (zoals `_state`).
pub fn make_state(
    core: &AdapterCore,
    asset: &AssetConfig,
    power_w: f64,
    soc_pct: Option<f64>,
    energy_kwh: Option<f64>,
    temperature_c: Option<f64>,
    current_a: Option<f64>,
    phases: Option<i64>,
    phase: Option<i64>,
    online: Option<bool>,
    detail: &str,
    extra: Value,
) -> AssetState {
    AssetState {
        asset_id: asset.id.clone(),
        kind: asset.kind,
        ts: Utc::now(),
        received_ts: None,
        source_ts: None,
        quality: hems_core::domain::MeasurementQuality::Good,
        sequence: 0,
        online: online.unwrap_or(core.health() == DeviceHealth::Online),
        power_w,
        soc_pct,
        energy_kwh,
        temperature_c,
        current_a,
        phases,
        phase,
        health: core.health(),
        detail: detail.to_string(),
        extra: extra.as_object().cloned().unwrap_or_default(),
    }
}
