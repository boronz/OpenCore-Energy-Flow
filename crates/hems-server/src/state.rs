//! Gedeelde runtime-toestand tussen de lussen en de API.

use crate::mqtt::MqttExporter;
use chrono::{DateTime, Utc};
use hems_adapters::AdapterManager;
use hems_core::config::HemsConfig;
use hems_core::control_plane::ControlPlane;
use hems_core::forecast::ForecastService;
use hems_core::limits::meter_health;
use hems_safety::DeadmanSwitch;
use crate::tasks_engine::TasksEngine;
use crate::tasks_runtime::PlugHoldStore;
use crate::battery_target::BatteryTargetController;
use crate::vehicle_soc::VehicleSocService;
use hems_core::domain::{
    BatteryState, HouseState, OptimizerStatus, Plan, PriceSeries, SafetyStatus, WatchdogStatus,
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
    /// Laatste snapshotwaarschuwingen van de adapterlus (maximaal 5), zoals
    /// Python `_adapter_warnings`; deze verdwijnen weer zodra de meting herstelt.
    pub snapshot_warnings: Vec<String>,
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
    /// HA-App-modus (`HEMS_OPTIONS_FILE` ingesteld): de directe-poortbewaking
    /// is actief, net als Python's `settings.options_file is not None`.
    pub direct_api_guard: bool,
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
    /// Sein voor de planner om direct te herberekenen na een strategie- of
    /// configuratiewijziging.
    pub planner_notify: Arc<tokio::sync::Notify>,
    /// Dead-man-bewaking van de MPC-/besturingscyclus, gedeeld tussen de
    /// planner (touch) en de watchdoglus (check).
    pub deadman: Arc<std::sync::Mutex<DeadmanSwitch>>,
    /// Laatste moment waarop de veiligheidslus een ronde heeft afgerond.
    pub last_safety_at: Arc<std::sync::RwLock<Option<DateTime<Utc>>>>,
    /// Ophoging bij elke live configuratiewijziging; lussen gebruiken dit om
    /// hun controller/interval direct bij te werken.
    pub config_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Dynamische accu-doelstelling en LFP-kalibratie-administratie.
    pub battery_target: Arc<std::sync::Mutex<BatteryTargetController>>,
    /// Auto-SoC via Home Assistant, gedeeld tussen de SoC-lus en de status.
    pub vehicle_soc: Arc<VehicleSocService>,
    /// Laatste Deye-besturingsstatus voor `/api/status` (sync leesbaar).
    pub battery_control: Arc<std::sync::RwLock<Option<Value>>>,
    /// Actief voertuig gekozen door stekkerdetectie; leeg/`None` = configuratie.
    pub active_vehicle_override: Arc<std::sync::RwLock<Option<String>>>,
    /// Shutdown-signaal voor alle runtime-lussen. Broadcast: elke lus kan
    /// zijn eigen (clone-bare) Receiver nemen en wacht hierop in een
    /// `select!` naast zijn interval-tick.
    pub shutdown: Arc<tokio::sync::broadcast::Sender<()>>,
}

impl AppState {
    /// Effectief actief voertuig: een door stekkerdetectie gekozen profiel
    /// gaat voor zolang het nog bestaat; anders de gekozen configuratie-auto.
    pub fn effective_vehicle_id(&self, config: &HemsConfig) -> String {
        let override_id = self
            .active_vehicle_override
            .read()
            .ok()
            .and_then(|value| value.clone());
        if let Some(id) = override_id {
            if config.ev.vehicles.iter().any(|vehicle| vehicle.id == id) {
                return id;
            }
        }
        config
            .ev
            .active_profile()
            .map(|profile| profile.id.clone())
            .unwrap_or_default()
    }

    /// Bouw de serialiseerbare `/api/status`-payload (RuntimeStatus-vorm).
    pub fn status_payload(&self, state: &CoreState) -> Value {
        self.status_payload_with_tasks(
            state,
            Value::Object(Default::default()),
            &[],
        )
    }

    /// Zoals `status_payload`, maar met de actuele takenstatus (die asynchroon
    /// uit de taken-engine komt) en de adapterwaarschuwingen. Die laatste
    /// worden buiten de core-lock opgehaald, omdat de adapterlus de locks in
    /// de omgekeerde volgorde neemt.
    pub fn status_payload_with_tasks(
        &self,
        state: &CoreState,
        tasks: Value,
        adapter_warnings: &[String],
    ) -> Value {
        let now = Utc::now();
        let demo = runtime_demo(&state.config);
        let mode = runtime_mode(&state.config);
        let warnings = runtime_warnings(
            &state.config,
            state.house.battery.as_ref(),
            &state.warnings,
            adapter_warnings,
            &state.snapshot_warnings,
        );
        let mut data_health = Map::new();
        data_health.insert(
            "meter".to_string(),
            Value::Object(meter_health(state.house.meter.as_ref(), Some(now))),
        );
        let active_vehicle = self.effective_vehicle_id(&state.config);
        let battery_target = self
            .battery_target
            .lock()
            .ok()
            .and_then(|controller| controller.info_for_status(now));
        let vehicle_soc = Some(self.vehicle_soc.state().as_dict());
        let battery_control = self
            .battery_control
            .read()
            .ok()
            .and_then(|value| value.clone());
        serde_json::to_value(RuntimeStatusView {
            started_at: self.started_at,
            setup_required: !state.config.setup_completed,
            now,
            mode,
            demo,
            safe_mode: state.safe_mode,
            battery_manual: &state.manual_battery_mode,
            strategy: state.config.optimizer.strategy,
            house: &state.house,
            optimizer: &state.optimizer_status,
            safety: &state.safety_status,
            watchdog: &state.watchdog,
            adapters: &state.adapters,
            battery_target,
            vehicle_soc,
            battery_control,
            active_vehicle,
            ev_assist: state.ev_assist_active,
            tasks,
            data_health,
            control_plane: self.control_plane.status(),
            warnings: &warnings,
            version: &state.version,
        })
        .unwrap_or_else(|_| Value::Null)
    }
}

/// Port van de waarschuwingssamenvoeging in Python `runtime.status()`:
/// eigen waarschuwingen plus adapterwaarschuwingen, laatste 25, ontdubbeld.
pub fn merge_warnings(own: &[String], adapter: &[String]) -> Vec<String> {
    let mut all: Vec<String> = own.to_vec();
    all.extend(adapter.iter().cloned());
    let start = all.len().saturating_sub(25);
    let mut warnings: Vec<String> = Vec::new();
    for warning in all.into_iter().skip(start) {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    warnings
}

/// Port van de dynamische waarschuwingen in Python `runtime.status()`:
/// naast eigen en adapterwaarschuwingen ook de Deye-zelfconsumptieherinnering
/// en de accutemperatuurwaarschuwingen.
pub fn runtime_warnings(
    config: &HemsConfig,
    battery: Option<&BatteryState>,
    own: &[String],
    adapter: &[String],
    snapshot: &[String],
) -> Vec<String> {
    let mut all: Vec<String> = own.to_vec();
    all.extend(adapter.iter().cloned());
    all.extend(snapshot.iter().cloned());
    let start = all.len().saturating_sub(25);
    let mut warnings: Vec<String> = Vec::new();
    for warning in all.into_iter().skip(start) {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    let mut push = |warning: String| {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    };
    if config.battery.enabled && !config.battery.deye_self_consumption_ack {
        if let Some(asset) = config.asset(&config.battery.asset_id) {
            let is_deye = config
                .adapters
                .iter()
                .find(|adapter| adapter.id == asset.adapter)
                .map(|adapter| adapter.adapter_type == "deye")
                .unwrap_or(false);
            if is_deye {
                push(
                    "Stel de Deye-omvormer in het omvormermenu in op zelfconsumptie: dat \
                     is de veilige fallback wanneer de HEMS (Remote Mode) niet aanstuurt. \
                     Bevestig dit onder Instellingen \u{2192} Accu."
                        .to_string(),
                );
            }
        }
    }
    if let Some(temperature) = battery.and_then(|battery| battery.temperature_c) {
        let cfg = &config.battery;
        if temperature <= cfg.temp_charge_block_low_c {
            push(format!(
                "Accutemperatuur {temperature:.0} \u{00b0}C: laden geblokkeerd (kans op lithium-plating)."
            ));
        } else if temperature <= cfg.temp_warn_low_c {
            push(format!(
                "Accutemperatuur {temperature:.0} \u{00b0}C: koud, laden voorzichtig."
            ));
        }
        if temperature >= cfg.temp_charge_block_high_c {
            push(format!(
                "Accutemperatuur {temperature:.0} \u{00b0}C: laden geblokkeerd (oververhitting)."
            ));
        } else if temperature >= cfg.temp_warn_high_c {
            push(format!(
                "Accutemperatuur {temperature:.0} \u{00b0}C: warm, versnelde veroudering."
            ));
        }
    }
    warnings
}

/// Of de installatie een actieve simulator-adapter heeft (Python `demo`).
pub fn runtime_demo(config: &HemsConfig) -> bool {
    config
        .adapters
        .iter()
        .any(|adapter| adapter.adapter_type == "simulator" && adapter.enabled)
}

/// Port van de Python `mode`-eigenschap: simulation/dry_run/live.
pub fn runtime_mode(config: &HemsConfig) -> &'static str {
    if runtime_demo(config) {
        "simulation"
    } else if config.assets.is_empty() || config.optimizer.dry_run {
        "dry_run"
    } else {
        "live"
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
    battery_manual: &'a str,
    strategy: hems_core::domain::StrategyName,
    house: &'a HouseState,
    optimizer: &'a OptimizerStatus,
    safety: &'a SafetyStatus,
    watchdog: &'a WatchdogStatus,
    adapters: &'a Map<String, Value>,
    battery_target: Option<Value>,
    vehicle_soc: Option<Value>,
    battery_control: Option<Value>,
    active_vehicle: String,
    ev_assist: bool,
    tasks: Value,
    data_health: Map<String, Value>,
    control_plane: Value,
    warnings: &'a [String],
    version: &'a str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_warnings_keeps_last_25_unique() {
        let own: Vec<String> = (0..20).map(|i| format!("eigen-{i}")).collect();
        let mut adapter: Vec<String> = (15..30).map(|i| format!("adapter-{i}")).collect();
        adapter.push("eigen-19".to_string());
        let merged = merge_warnings(&own, &adapter);
        assert_eq!(merged.len(), 24);
        assert_eq!(merged.last().map(String::as_str), Some("adapter-29"));
        // De dubbele waarschuwing staat maar één keer in het venster.
        assert_eq!(
            merged.iter().filter(|item| item.as_str() == "eigen-19").count(),
            1
        );
    }
}
