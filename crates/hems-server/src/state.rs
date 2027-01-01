//! Gedeelde runtime-toestand tussen de lussen en de API.

use crate::mqtt::MqttExporter;
use chrono::{DateTime, Utc};
use hems_adapters::AdapterManager;
use hems_core::config::HemsConfig;
use hems_core::control_plane::ControlPlane;
use hems_core::forecast::ForecastService;
use crate::tasks_engine::TasksEngine;
use crate::tasks_runtime::PlugHoldStore;
use hems_core::domain::{
    HouseState, OptimizerStatus, Plan, PriceSeries, SafetyStatus, WatchdogStatus,
};
use hems_ledger::{LedgerRecorder, LedgerStore};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;

pub struct CoreState {
    pub config: HemsConfig,
    pub house: HouseState,
    pub plan: Option<Plan>,
    pub optimizer_status: OptimizerStatus,
    pub safety_status: SafetyStatus,
    pub watchdog: WatchdogStatus,
    pub prices: Option<PriceSeries>,
    pub safe_mode: bool,
    pub version: String,
    /// Adaptergezondheid: adapter-id -> status ("online"/"offline"/"unknown").
    pub adapter_health: BTreeMap<String, String>,
    /// Zelfde informatie als JSON-map voor de status-API.
    pub adapters: Map<String, Value>,
    pub warnings: Vec<String>,
    /// Runtime-vlag voor handmatige EV-accu-ondersteuning (alleen modus `fast`).
    pub ev_assist_active: bool,
    /// Handmatige batterijmodus: "auto", "charge" of "discharge".
    pub manual_battery_mode: String,
    /// Reden van de laatste EV-regelbeslissing (voor UI/status).
    pub ev_status_reason: String,
}

pub struct MqttStatus {
    pub enabled: bool,
    pub connected: bool,
    pub broker: String,
    pub last_publish: Option<DateTime<Utc>>,
    pub last_error: String,
}

impl Default for MqttStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            connected: false,
            broker: String::new(),
            last_publish: None,
            last_error: String::new(),
        }
    }
}

pub struct AppState {
    pub core: Arc<RwLock<CoreState>>,
    pub store: Arc<LedgerStore>,
    pub adapters: Arc<RwLock<AdapterManager>>,
    pub recorder: Arc<tokio::sync::Mutex<LedgerRecorder>>,
    /// Laatste EV-payload-onderdelen voor de MQTT-export (sync leesbaar).
    pub mqtt_cache: Arc<std::sync::RwLock<Value>>,
    pub mqtt_exporter: Arc<tokio::sync::Mutex<Option<MqttExporter>>>,
    pub mqtt_status: Arc<RwLock<MqttStatus>>,
    pub config_path: PathBuf,
    pub started_at: DateTime<Utc>,
    /// Beheerderstoken uit de HA App-opties (`admin_password`); leeg = open.
    pub auth_token: String,
    pub dev_api: bool,
    pub direct_api: bool,
    pub trust_ingress: bool,
    /// Centrale commandoregie met prioriteit, locks en commando-levenscyclus.
    pub control_plane: Arc<ControlPlane>,
    /// Forecastservice met cache en kwaliteitsregistratie.
    pub forecast: Arc<tokio::sync::Mutex<ForecastService>>,
    /// Taken-engine met evaluatiestatus, sporen en meldingen.
    pub tasks: Arc<tokio::sync::Mutex<TasksEngine>>,
    /// Datamap van de installatie (configuratie, plug_holds.json e.d.).
    pub data_dir: PathBuf,
    /// Aangehouden stekkerstanden met hersteladministratie.
    pub plug_holds: Arc<tokio::sync::Mutex<PlugHoldStore>>,
    /// Sein voor de planuitvoering om direct opnieuw toe te passen na een
    /// wijziging van taak-overrides.
    pub plan_notify: Arc<tokio::sync::Notify>,
    /// Shutdown-signaal voor alle runtime-lussen. Broadcast: elke lus kan
    /// zijn eigen (clone-bare) Receiver nemen en wacht hierop in een
    /// `select!` naast zijn interval-tick.
    pub shutdown: Arc<tokio::sync::broadcast::Sender<()>>,
}

impl AppState {
    /// Bouw de serialiseerbare `/api/status`-payload (RuntimeStatus-vorm).
    pub fn status_payload(&self, state: &CoreState) -> Value {
        serde_json::to_value(RuntimeStatusView {
            started_at: self.started_at,
            setup_required: !state.config.setup_completed,
            now: Utc::now(),
            mode: "dry_run",
            demo: state
                .config
                .adapters
                .iter()
                .any(|a| a.adapter_type == "simulator" && a.enabled),
            safe_mode: state.safe_mode,
            battery_manual: "auto",
            strategy: state.config.optimizer.strategy,
            house: &state.house,
            optimizer: &state.optimizer_status,
            safety: &state.safety_status,
            watchdog: &state.watchdog,
            adapters: &state.adapters,
            version: &state.version,
            warnings: &state.warnings,
        })
        .unwrap_or_else(|_| Value::Null)
    }
}

/// Hulpstructuur voor de status-JSON (velden in Python-volgorde).
#[derive(serde::Serialize)]
struct RuntimeStatusView<'a> {
    started_at: DateTime<Utc>,
    setup_required: bool,
    now: DateTime<Utc>,
    mode: &'static str,
    demo: bool,
    safe_mode: bool,
    battery_manual: &'static str,
    strategy: hems_core::domain::StrategyName,
    house: &'a HouseState,
    optimizer: &'a OptimizerStatus,
    safety: &'a SafetyStatus,
    watchdog: &'a WatchdogStatus,
    adapters: &'a Map<String, Value>,
    version: &'a str,
    warnings: &'a [String],
}
