//! Beheer van alle adapters: starten, lezen, schrijven en veilig terugvallen.
//!
//! Rust-port van `hems/runtime/manager.py`.

use crate::base::{Adapter, AdapterSnapshot};
use crate::house;
use chrono::{DateTime, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    AssetKind, Capability, CommandResult, ControlCommand, ControlSource, DeviceHealth,
    MeterReading,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Een netmeter die langer dan deze tijd niet is bijgewerkt, is niet leidend.
pub const METER_FRESHNESS_S: f64 = 10.0;
/// Een andere meter die meer dan dit aantal ampère hoger meet, wint als
/// conservatieve beveiligingswaarde.
pub const METER_CURRENT_SANITY_A: f64 = 2.0;

#[derive(Debug, Default, Clone)]
pub struct AggregatedSnapshot {
    pub states: Vec<hems_core::domain::AssetState>,
    pub meter: Option<MeterReading>,
    pub warnings: Vec<String>,
    pub health: BTreeMap<String, String>,
}

fn meter_max_current(meter: &MeterReading) -> f64 {
    meter
        .current_l1_a
        .max(meter.current_l2_a)
        .max(meter.current_l3_a)
}

fn meter_net_w(meter: &MeterReading) -> f64 {
    meter.power_import_w - meter.power_export_w
}

/// Kies de primaire netmeter met fallback en conservatieve kruiscontrole.
///
/// Een externe P1-meter is de voorkeursbron. Als die ontbreekt of verouderd
/// is, valt de selectie terug op de eerstvolgende verse meter. Meet een
/// andere verse meter substantieel hoger, dan wordt die conservatieve waarde
/// gebruikt en verschijnt een waarschuwing.
pub fn select_meter(
    candidates: &[(i32, String, MeterReading)],
    now: DateTime<Utc>,
) -> (Option<MeterReading>, Vec<String>) {
    if candidates.is_empty() {
        return (None, Vec::new());
    }
    let enriched: Vec<(i32, String, MeterReading, f64)> = candidates
        .iter()
        .map(|(priority, adapter_id, meter)| {
            let stamp = meter.received_ts.unwrap_or(meter.ts);
            let age_s = ((now - stamp).num_milliseconds() as f64 / 1000.0).max(0.0);
            (*priority, adapter_id.clone(), meter.clone(), age_s)
        })
        .collect();
    let fresh: Vec<_> = enriched.iter().filter(|item| item.3 <= METER_FRESHNESS_S).cloned().collect();
    let mut warnings = Vec::new();
    if fresh.is_empty() {
        let mut pool = enriched.clone();
        pool.sort_by(|a, b| b.0.cmp(&a.0));
        warnings.push("Geen verse netmeting beschikbaar; beveiliging wacht op een nieuwe meting.".to_string());
        return (pool.into_iter().next().map(|item| item.2), warnings);
    }

    let mut fresh_sorted = fresh.clone();
    fresh_sorted.sort_by(|a, b| b.0.cmp(&a.0));
    let baseline = &fresh_sorted[0];

    let mut enriched_sorted = enriched.clone();
    enriched_sorted.sort_by(|a, b| b.0.cmp(&a.0));
    for (priority, adapter_id, _meter, _age) in &enriched_sorted {
        if *priority > baseline.0 {
            warnings.push(format!(
                "Netmeter {adapter_id} is verouderd; {} wordt gebruikt.",
                baseline.1
            ));
            break;
        }
    }

    let mut highest_current = fresh_sorted.clone();
    highest_current.sort_by(|a, b| {
        meter_max_current(&a.2)
            .partial_cmp(&meter_max_current(&b.2))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let highest = highest_current.last().cloned().unwrap();
    if meter_max_current(&highest.2) > meter_max_current(&baseline.2) + METER_CURRENT_SANITY_A {
        warnings.push(format!(
            "Netmeters verschillen: {} meet {:.1} A, {} {:.1} A; {} wordt als conservatieve beveiligingswaarde gebruikt.",
            highest.1,
            meter_max_current(&highest.2),
            baseline.1,
            meter_max_current(&baseline.2),
            highest.1
        ));
    }

    let primary = if meter_max_current(&highest.2) > meter_max_current(&baseline.2) + METER_CURRENT_SANITY_A {
        highest.clone()
    } else {
        baseline.clone()
    };

    for (_, adapter_id, meter, _age) in &fresh_sorted {
        if *adapter_id == primary.1 {
            continue;
        }
        let primary_w = meter_net_w(&primary.2);
        let other_w = meter_net_w(meter);
        let tolerance = 500.0f64.max(0.2 * primary_w.abs().max(other_w.abs()));
        if (primary_w - other_w).abs() > tolerance {
            warnings.push(format!(
                "Netmeters verschillen in vermogen: {} {:.0} W, {} {:.0} W.",
                primary.1, primary_w, adapter_id, other_w
            ));
        }
    }
    (Some(primary.2), warnings)
}

pub struct AdapterManager {
    adapters: Vec<Arc<dyn Adapter>>,
    asset_adapter: HashMap<String, String>,
    /// Safe mode blokkeert schrijfacties; interior mutability zodat de
    /// manager achter een deellib-delen(RwLock) kan worden gebruikt zonder
    /// write-lock voor elke toggle.
    safe_mode: std::sync::atomic::AtomicBool,
    writes_enabled: std::sync::atomic::AtomicBool,
}

impl AdapterManager {
    pub fn build(config: &HemsConfig) -> Self {
        let adapters = crate::registry::build_adapters(config);
        let mut asset_adapter = HashMap::new();
        for asset in &config.assets {
            if adapters.iter().any(|a| a.core().adapter_id() == asset.adapter) {
                asset_adapter.insert(asset.id.clone(), asset.adapter.clone());
            }
        }
        Self {
            adapters,
            asset_adapter,
            safe_mode: std::sync::atomic::AtomicBool::new(false),
            writes_enabled: std::sync::atomic::AtomicBool::new(true),
        }
    }

    pub fn set_safe_mode(&self, enabled: bool) {
        self.safe_mode.store(enabled, std::sync::atomic::Ordering::Relaxed);
        self.writes_enabled
            .store(!enabled, std::sync::atomic::Ordering::Relaxed);
        for adapter in &self.adapters {
            adapter.set_safe_mode(enabled);
        }
    }

    pub fn safe_mode(&self) -> bool {
        self.safe_mode.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn is_empty(&self) -> bool {
        self.adapters.is_empty()
    }

    pub fn len(&self) -> usize {
        self.adapters.len()
    }

    pub fn adapter_ids(&self) -> Vec<String> {
        self.adapters
            .iter()
            .map(|a| a.core().adapter_id().to_string())
            .collect()
    }

    pub fn has_adapter(&self, adapter_id: &str) -> bool {
        self.adapters
            .iter()
            .any(|adapter| adapter.core().adapter_id() == adapter_id)
    }

    /// Diagnostische registeruitlezing via de adapter met deze id.
    pub async fn read_register_block(
        &self,
        adapter_id: &str,
        address: u16,
        count: u16,
    ) -> Result<Vec<u16>, String> {
        let Some(adapter) = self
            .adapters
            .iter()
            .find(|adapter| adapter.core().adapter_id() == adapter_id)
        else {
            return Err(format!("Adapter {adapter_id:?} niet gevonden."));
        };
        adapter.read_register_block(address, count).await
    }

    fn adapter_for_asset(&self, asset_id: &str) -> Option<&Arc<dyn Adapter>> {
        let adapter_id = self.asset_adapter.get(asset_id)?;
        self.adapters
            .iter()
            .find(|a| a.core().adapter_id() == adapter_id)
    }

    pub async fn start_all(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.adapters.is_empty() {
            return vec!["Geen adapters geconfigureerd.".to_string()];
        }
        for adapter in &self.adapters {
            match tokio::time::timeout(std::time::Duration::from_secs(15), adapter.clone().start()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    errors.push(format!("Adapter {} starten mislukt: {err}", adapter.core().adapter_id()));
                    tracing::error!("Adapter {} starten mislukt: {err}", adapter.core().adapter_id());
                }
                Err(_) => {
                    errors.push(format!("Adapter {} starten op timeout", adapter.core().adapter_id()));
                }
            }
        }
        errors
    }

    pub async fn stop_all(&self) {
        for adapter in &self.adapters {
            let result = tokio::time::timeout(std::time::Duration::from_secs(10), adapter.clone().stop()).await;
            if !matches!(result, Ok(Ok(()))) {
                tracing::warn!("Adapter {} stoppen mislukt", adapter.core().adapter_id());
            }
        }
    }

    /// Lees alle adapters en agreggeer tot één snapshot.
    pub async fn read_all(&self) -> AggregatedSnapshot {
        if self.adapters.is_empty() {
            return AggregatedSnapshot::default();
        }
        // Echte adapters gaan vóór de simulator.
        let mut ordered: Vec<&Arc<dyn Adapter>> = self.adapters.iter().collect();
        ordered.sort_by_key(|a| a.adapter_type() == "simulator");

        let mut aggregated = AggregatedSnapshot::default();
        let mut meter_candidates: Vec<(i32, String, MeterReading)> = Vec::new();
        for adapter in ordered {
            aggregated
                .health
                .insert(adapter.core().adapter_id().to_string(), format!("{:?}", adapter.health()).to_lowercase());
            let snapshot = adapter.read().await;
            aggregated.states.extend(snapshot.states);
            aggregated.warnings.extend(snapshot.warnings);
            if let Some(meter) = snapshot.meter {
                meter_candidates.push((adapter.meter_priority(), adapter.core().adapter_id().to_string(), meter));
            }
        }
        let (meter, meter_warnings) = select_meter(&meter_candidates, Utc::now());
        aggregated.meter = meter;
        aggregated.warnings.extend(meter_warnings);
        aggregated
    }

    pub async fn apply(&self, command: &ControlCommand) -> CommandResult {
        if !self.writes_enabled.load(std::sync::atomic::Ordering::Relaxed) {
            return CommandResult {
                asset_id: command.asset_id.clone(),
                command_id: if command.command_id.is_empty() { "safe-mode".to_string() } else { command.command_id.clone() },
                ok: false,
                applied: false,
                message: "Veilige modus: schrijfacties zijn geblokkeerd".to_string(),
                ts: Utc::now(),
            };
        }
        let Some(adapter) = self.adapter_for_asset(&command.asset_id) else {
            return CommandResult {
                asset_id: command.asset_id.clone(),
                command_id: if command.command_id.is_empty() { "geen-adapter".to_string() } else { command.command_id.clone() },
                ok: false,
                applied: false,
                message: format!("Geen adapter voor asset '{}'", command.asset_id),
                ts: Utc::now(),
            };
        };
        match tokio::time::timeout(std::time::Duration::from_secs(10), adapter.apply(command)).await {
            Ok(result) => result,
            Err(_) => CommandResult {
                asset_id: command.asset_id.clone(),
                command_id: command.command_id.clone(),
                ok: false,
                applied: false,
                message: "adapter-commando op timeout".to_string(),
                ts: Utc::now(),
            },
        }
    }

    /// Zet alle schrijfbare assets in een veilige, passieve stand (dead-man).
    pub async fn safe_defaults(
        &self,
        config: &HemsConfig,
        include_ev: bool,
        ev_current: Option<f64>,
    ) -> Vec<CommandResult> {
        let now = Utc::now();
        let mut commands: Vec<ControlCommand> = Vec::new();
        if config.ev.enabled && include_ev {
            let value = ev_current.unwrap_or(0.0).max(0.0);
            commands.push(ControlCommand {
                asset_id: config.ev.asset_id.clone(),
                action: hems_core::domain::CommandAction::SetCurrent,
                value: Some(hems_core::domain::round_to(value, 1)),
                mode: "setpoint".to_string(),
                payload: Default::default(),
                source: ControlSource::Deadman,
                reason: if value <= 0.0 {
                    "Dead-man: veilig terugvalprofiel".to_string()
                } else {
                    "Nette herstart: EV-sessie behouden op minimumstroom".to_string()
                },
                valid_until: None,
                created_at: now,
                command_id: String::new(),
            });
        }
        if config.battery.enabled {
            let mut battery_ids: Vec<String> = config
                .assets
                .iter()
                .filter(|a| a.kind == AssetKind::Battery && a.enabled)
                .map(|a| a.id.clone())
                .collect();
            if !config.battery.asset_ids.is_empty() {
                let selected: Vec<String> = config
                    .battery
                    .asset_ids
                    .iter()
                    .filter(|id| battery_ids.contains(id))
                    .cloned()
                    .collect();
                if !selected.is_empty() {
                    battery_ids = selected;
                }
            }
            if battery_ids.is_empty() {
                battery_ids.push(config.battery.asset_id.clone());
            }
            for asset_id in battery_ids {
                commands.push(ControlCommand {
                    asset_id,
                    action: hems_core::domain::CommandAction::SetPower,
                    value: Some(0.0),
                    mode: "setpoint".to_string(),
                    payload: Default::default(),
                    source: ControlSource::Deadman,
                    reason: "Dead-man: batterij passief".to_string(),
                    valid_until: None,
                    created_at: now,
                    command_id: String::new(),
                });
            }
        }
        let hp_asset = config.assets.iter().find(|a| a.id == config.heat_pump.asset_id);
        let hp_caps: Vec<Capability> = hp_asset.map(|a| a.capabilities.clone()).unwrap_or_default();
        if config.heat_pump.enabled
            && (hp_caps.contains(&Capability::SgReady) || hp_caps.contains(&Capability::SetOnOff))
        {
            commands.push(ControlCommand {
                asset_id: config.heat_pump.asset_id.clone(),
                action: hems_core::domain::CommandAction::SgReady,
                value: Some(2.0),
                mode: "setpoint".to_string(),
                payload: Default::default(),
                source: ControlSource::Deadman,
                reason: "Dead-man: SG-Ready normaal".to_string(),
                valid_until: None,
                created_at: now,
                command_id: String::new(),
            });
        }
        let mut results = Vec::new();
        for command in &commands {
            results.push(self.apply(command).await);
        }
        results
    }

    pub fn health_map(&self) -> BTreeMap<String, String> {
        self.adapters
            .iter()
            .map(|a| (a.core().adapter_id().to_string(), format!("{:?}", a.health()).to_lowercase()))
            .collect()
    }

    /// Gezondheidsstatus van één adapter (voor de apparaatpagina).
    pub fn adapter_health(&self, adapter_id: &str) -> Option<String> {
        self.adapters
            .iter()
            .find(|a| a.core().adapter_id() == adapter_id)
            .map(|a| format!("{:?}", a.health()).to_lowercase())
    }

    /// Laatste vijf waarschuwingen van één adapter (zoals de Python-API toont).
    pub fn adapter_warnings(&self, adapter_id: &str) -> Vec<String> {
        let Some(adapter) = self
            .adapters
            .iter()
            .find(|a| a.core().adapter_id() == adapter_id)
        else {
            return Vec::new();
        };
        let mut warnings = adapter.warnings();
        let len = warnings.len();
        warnings.split_off(len.saturating_sub(5))
    }

    pub fn all_online(&self) -> bool {
        self.adapters.iter().all(|a| {
            matches!(a.health(), DeviceHealth::Online | DeviceHealth::Degraded)
        })
    }

    pub fn warnings(&self) -> Vec<String> {
        let mut messages = Vec::new();
        for adapter in &self.adapters {
            messages.extend(adapter.warnings());
        }
        let len = messages.len();
        messages.split_off(len.saturating_sub(20))
    }

    pub fn diagnostics(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for adapter in &self.adapters {
            map.insert(adapter.core().adapter_id().to_string(), adapter.diagnostics());
        }
        serde_json::Value::Object(map)
    }

    /// Besturingsstatus van de eerste Deye-adapter (port van
    /// `engine.py::_battery_control_status`). Python geeft `None` zonder
    /// Deye-adapter; de status-API toont dan `battery_control: null`.
    pub fn battery_control_status(&self) -> Option<serde_json::Value> {
        self.adapters
            .iter()
            .find(|adapter| adapter.adapter_type() == "deye")
            .and_then(|adapter| adapter.control_status())
    }

    /// Of er een adapter met een eigen batterijcontroller (Deye) aanwezig is.
    /// Hiermee kan de statuscache een tijdelijke `None` (lock bezet tijdens een
    /// poll) onderscheiden van het echt verwijderen van de Deye-adapter.
    pub fn has_battery_controller(&self) -> bool {
        self.adapters
            .iter()
            .any(|adapter| adapter.adapter_type() == "deye")
    }

    /// Verzamel events van alle adapters (voor het grootboek).
    pub fn drain_events(&self) -> Vec<crate::base::AdapterEvent> {
        let mut events = Vec::new();
        for adapter in &self.adapters {
            events.extend(adapter.drain_events());
        }
        events
    }
}
