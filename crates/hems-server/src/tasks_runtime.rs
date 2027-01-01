//! Toepassing van taken op de runtime (port van de taakblokken in
//! `hems/runtime/engine.py`).
//!
//! Hier staan de kleine, pure omzettingen (`_task_battery`, `_task_reason`),
//! de hardware-events (`_apply_task_event`), het vasthouden van stekkers
//! (`_apply_plug_holds`) en de overrides wanneer de planner uit staat
//! (`_apply_task_overrides_without_plan`). De runtime-lussen roepen deze
//! functies aan na een taken-tick.

use crate::state::AppState;
use chrono::{DateTime, Duration, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    AssetKind, Capability, CommandAction, ControlCommand, ControlSource, HouseState,
};
use hems_core::tasks::{TaskEvent, TaskOverrides};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

/// Port van `PLUG_HOLD_RETRY_S`.
pub const PLUG_HOLD_RETRY_S: f64 = 10.0;
/// Port van `PLUG_HOLD_WARN_AFTER`.
pub const PLUG_HOLD_WARN_AFTER: i64 = 3;

/// Port van `_command_supported`: welke actie vraagt welke capability? Een
/// onbekende actie (Noop) is altijd toegestaan.
pub fn command_supported(config: &HemsConfig, command: &ControlCommand) -> bool {
    let Some(asset) = config.asset(&command.asset_id) else {
        return false;
    };
    let required = match command.action {
        CommandAction::SetPower => Some(Capability::SetPower),
        CommandAction::SetCurrent => Some(Capability::SetCurrent),
        CommandAction::SetOnOff => Some(Capability::SetOnOff),
        CommandAction::SetChargingProfile => Some(Capability::SetChargingProfile),
        CommandAction::SetSocTarget => Some(Capability::SetSocTarget),
        CommandAction::SetPhaseMode => Some(Capability::SetPhaseMode),
        CommandAction::Curtail => Some(Capability::Curtail),
        CommandAction::SgReady => Some(Capability::SgReady),
        CommandAction::Noop => None,
    };
    required
        .map(|capability| asset.capabilities.contains(&capability))
        .unwrap_or(true)
}

/// Port van `_task_reason`: voeg de namen van de taken toe die de opgegeven
/// override-sleutels leverden.
pub fn task_reason(overrides: &TaskOverrides, reason: &str, keys: &[&str]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for key in keys {
        if let Some(list) = overrides.sources.get(*key) {
            for name in list {
                if !names.contains(&name.as_str()) {
                    names.push(name.as_str());
                }
            }
        }
    }
    if names.is_empty() {
        reason.to_string()
    } else {
        format!("{reason} \u{00b7} taak: {}", names.join(", "))
    }
}

/// Port van `_task_battery`: pas de aangehouden accu-overrides toe op een
/// geplande waarde en stand.
pub fn task_battery(
    value: f64,
    mode: &str,
    reason: &str,
    overrides: &TaskOverrides,
) -> (f64, String, String) {
    if !overrides.active() {
        return (value, mode.to_string(), reason.to_string());
    }
    let mut value = value;
    let mut mode = mode.to_string();
    if overrides.battery_block_discharge && (value < 0.0 || mode == "self_consumption") {
        value = 0.0;
        mode = "hold".to_string();
    }
    if overrides.battery_mode.as_deref() == Some("hold") {
        value = 0.0;
        mode = "hold".to_string();
    } else if overrides.battery_mode.as_deref() == Some("setpoint") {
        value = overrides.battery_power_w.unwrap_or(0.0);
        mode = if value.abs() < 1.0 {
            "hold".to_string()
        } else {
            "setpoint".to_string()
        };
    }
    let reason = task_reason(
        overrides,
        reason,
        &["battery_mode", "battery_block_discharge"],
    );
    (value, mode, reason)
}

/// Port van `_PlugHoldState`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlugHoldRecord {
    #[serde(default)]
    pub desired: bool,
    #[serde(default = "default_true")]
    pub restore_to: bool,
    #[serde(skip)]
    pub last_sent_value: Option<bool>,
    #[serde(skip)]
    pub last_sent_at: Option<Instant>,
    #[serde(skip)]
    pub attempts: i64,
    #[serde(skip)]
    pub warned: bool,
}

fn default_true() -> bool {
    true
}

/// Administratie van stekkerstanden die door taken worden vastgehouden.
#[derive(Debug, Clone, Default)]
pub struct PlugHoldStore {
    pub holds: BTreeMap<String, PlugHoldRecord>,
}

impl PlugHoldStore {
    /// Lees `plug_holds.json` (best-effort; een kapotte statefile mag de
    /// start niet blokkeren, net als in Python).
    pub fn load(data_dir: &Path) -> Self {
        let mut store = Self::default();
        let path = data_dir.join("plug_holds.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return store;
        };
        let Ok(payload) = serde_json::from_str::<Value>(&text) else {
            return store;
        };
        let Some(holds) = payload.get("holds").and_then(Value::as_object) else {
            return store;
        };
        for (asset_id, item) in holds {
            let Some(item) = item.as_object() else {
                continue;
            };
            let restore_to = item
                .get("restore_to")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let desired = item
                .get("desired")
                .and_then(Value::as_bool)
                .unwrap_or(restore_to);
            store.holds.insert(
                asset_id.clone(),
                PlugHoldRecord {
                    desired,
                    restore_to,
                    last_sent_value: None,
                    last_sent_at: None,
                    attempts: 0,
                    warned: false,
                },
            );
        }
        store
    }

    /// Bewaar alleen `desired` en `restore_to` (alsof de app halverwege een
    /// trage adapter-call wegvalt).
    pub fn save(&self, data_dir: &Path) {
        let path = data_dir.join("plug_holds.json");
        if self.holds.is_empty() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        let holds: BTreeMap<String, Value> = self
            .holds
            .iter()
            .map(|(asset_id, state)| {
                (
                    asset_id.clone(),
                    json!({"desired": state.desired, "restore_to": state.restore_to}),
                )
            })
            .collect();
        let payload = json!({"version": 1, "holds": holds});
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            let temporary = path.with_extension("tmp");
            if std::fs::write(&temporary, text).is_ok() {
                let _ = std::fs::rename(&temporary, &path);
            }
        }
    }

    fn reset_send(record: &mut PlugHoldRecord) {
        record.last_sent_value = None;
        record.last_sent_at = None;
        record.attempts = 0;
        record.warned = false;
    }
}

/// Port van `_plug_switch_state`: de door de adapter gemelde schakelaarstand.
fn plug_switch_state(config: &HemsConfig, house: &HouseState, asset_id: &str) -> Option<bool> {
    let state = house.assets.iter().find(|item| item.asset_id == asset_id)?;
    if let Some(Value::Bool(value)) = state.extra.get("switch_on") {
        return Some(*value);
    }
    let asset = config.asset(asset_id)?;
    if asset.kind == AssetKind::HeatPump {
        if let Some(Value::Bool(value)) = state.extra.get("on") {
            return Some(*value);
        }
    }
    None
}

/// Port van `_plug_switch_observable`.
fn plug_switch_observable(config: &HemsConfig, house: &HouseState, asset_id: &str) -> bool {
    let Some(state) = house.assets.iter().find(|item| item.asset_id == asset_id) else {
        return false;
    };
    if state.extra.contains_key("switch_on") {
        return true;
    }
    config
        .asset(asset_id)
        .map(|asset| asset.kind == AssetKind::HeatPump && state.extra.contains_key("on"))
        .unwrap_or(false)
}

/// Port van `_command_plug`: stuur één schakelopdracht voor een stekker.
async fn command_plug(
    state: &Arc<AppState>,
    config: &HemsConfig,
    asset_id: &str,
    on: bool,
    reason: &str,
    now: DateTime<Utc>,
) -> bool {
    let command = ControlCommand {
        asset_id: asset_id.to_string(),
        action: CommandAction::SetOnOff,
        value: Some(if on { 1.0 } else { 0.0 }),
        mode: "setpoint".to_string(),
        payload: Default::default(),
        source: ControlSource::Task,
        reason: reason.to_string(),
        valid_until: Some(now + Duration::seconds(60)),
        created_at: now,
        command_id: String::new(),
    };
    if !command_supported(config, &command) {
        return false;
    }
    let result = crate::runtime::dispatch_command(state, &command).await;
    if !result.ok {
        tracing::debug!(
            "stekkercommando {} op {} niet toegepast: {}",
            command.action.as_str(),
            asset_id,
            result.message
        );
    }
    true
}

/// Port van `_apply_plug_holds`: pas vastgehouden stekkerstanden toe en
/// herstel ze wanneer de taak vervalt. Geeft nieuwe waarschuwingen terug.
pub async fn apply_plug_holds(
    state: &Arc<AppState>,
    config: &HemsConfig,
    house: &HouseState,
    overrides: &TaskOverrides,
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut target: BTreeMap<String, bool> = overrides.plug_holds.clone();
    let hp_asset_id = config.heat_pump.asset_id.clone();
    if config.heat_pump.enabled && overrides.hp_on.is_some() {
        if let Some(asset) = config.asset(&hp_asset_id) {
            if asset.capabilities.contains(&Capability::SetOnOff) {
                target.insert(hp_asset_id.clone(), overrides.hp_on.unwrap_or(false));
            }
        }
    }
    let now_monotonic = Instant::now();
    let mut warnings: Vec<String> = Vec::new();
    let mut guard = state.plug_holds.lock().await;
    let mut dirty = false;

    // Een verdwenen asset kan niet meer worden hersteld; ruim de state op.
    let disappeared: Vec<String> = guard
        .holds
        .keys()
        .filter(|asset_id| config.asset(asset_id).is_none())
        .cloned()
        .collect();
    for asset_id in disappeared {
        warnings.push(format!(
            "Stekker {asset_id}: apparaat bestaat niet meer; vasthouden vervalt"
        ));
        guard.holds.remove(&asset_id);
        dirty = true;
    }

    for (asset_id, held) in &target {
        if config.asset(asset_id).is_none() {
            continue;
        }
        if let Some(record) = guard.holds.get_mut(asset_id) {
            if record.desired != *held {
                record.desired = *held;
                PlugHoldStore::reset_send(record);
                dirty = true;
            }
            continue;
        }
        let actual = plug_switch_state(config, house, asset_id);
        let restore_to = if !*held {
            true
        } else {
            actual.unwrap_or(false)
        };
        guard.holds.insert(
            asset_id.clone(),
            PlugHoldRecord {
                desired: *held,
                restore_to,
                last_sent_value: None,
                last_sent_at: None,
                attempts: 0,
                warned: false,
            },
        );
        dirty = true;
    }

    for (asset_id, record) in guard.holds.iter_mut() {
        if target.contains_key(asset_id) {
            continue;
        }
        if record.desired != record.restore_to {
            record.desired = record.restore_to;
            PlugHoldStore::reset_send(record);
            dirty = true;
        }
    }

    // Bewaar de administratie vóórdat er een schakelopdracht wordt verstuurd.
    if dirty {
        guard.save(&state.data_dir);
        dirty = false;
    }

    let asset_ids: Vec<String> = guard.holds.keys().cloned().collect();
    for asset_id in asset_ids {
        let (desired, last_sent_value, warned) = {
            let Some(record) = guard.holds.get(&asset_id) else {
                continue;
            };
            (record.desired, record.last_sent_value, record.warned)
        };
        let actual = plug_switch_state(config, house, &asset_id);
        let observable = plug_switch_observable(config, house, &asset_id);
        if observable && actual.is_some() && actual == Some(desired) {
            if !target.contains_key(&asset_id) {
                guard.holds.remove(&asset_id);
                dirty = true;
                continue;
            }
            if let Some(record) = guard.holds.get_mut(&asset_id) {
                // Bevestigd; een latere afwijking mag direct worden hersteld.
                PlugHoldStore::reset_send(record);
            }
            continue;
        }
        if !observable && last_sent_value == Some(desired) {
            if !target.contains_key(&asset_id) {
                guard.holds.remove(&asset_id);
                dirty = true;
            }
            continue;
        }
        let allowed = {
            let Some(record) = guard.holds.get(&asset_id) else {
                continue;
            };
            if record.last_sent_value != Some(desired) {
                true
            } else {
                record
                    .last_sent_at
                    .map(|at| now_monotonic.duration_since(at).as_secs_f64() >= PLUG_HOLD_RETRY_S)
                    .unwrap_or(true)
            }
        };
        if !allowed {
            continue;
        }
        let reason = if target.contains_key(&asset_id) {
            "Taak: apparaat vastgehouden"
        } else {
            "Taak vervallen: apparaat hersteld"
        };
        let attempted = command_plug(state, config, &asset_id, desired, reason, now).await;
        let mut warn_text: Option<String> = None;
        if let Some(record) = guard.holds.get_mut(&asset_id) {
            record.attempts += 1;
            if attempted {
                record.last_sent_value = Some(desired);
                record.last_sent_at = Some(now_monotonic);
            }
            if record.attempts >= PLUG_HOLD_WARN_AFTER && !record.warned {
                record.warned = true;
                warn_text = Some(format!(
                    "Stekker {asset_id}: stand {} is nog niet bevestigd; HEMS blijft proberen",
                    if desired { "aan" } else { "uit" }
                ));
            }
        }
        if let Some(text) = warn_text {
            warnings.push(text);
        }
    }

    if dirty {
        guard.save(&state.data_dir);
    }
    warnings
}

/// Port van `_apply_task_overrides_without_plan`: alleen taken met
/// `run_without_planner` leveren hier overrides op. De veiligheidslus, DLB en
/// het noodpad houden voorrang.
pub async fn apply_task_overrides_without_plan(
    state: &Arc<AppState>,
    overrides: &TaskOverrides,
    interval_s: f64,
    now: DateTime<Utc>,
) -> Vec<String> {
    let (config, safety, battery_online) = {
        let core = state.core.read().await;
        (
            core.config.clone(),
            core.safety_status.clone(),
            core.house
                .battery
                .as_ref()
                .map(|b| b.online)
                .unwrap_or(false),
        )
    };
    if safety.emergency_active || !overrides.active() {
        return Vec::new();
    }
    let valid_until = Some(now + Duration::seconds((3.0 * interval_s).max(60.0) as i64));
    let mut commands: Vec<ControlCommand> = Vec::new();
    if config.battery.enabled
        && battery_online
        && (overrides.battery_mode.is_some() || overrides.battery_block_discharge)
    {
        let (value, mode, reason) = task_battery(0.0, "hold", "Taak (planner uit)", overrides);
        commands.push(ControlCommand {
            asset_id: config.battery.asset_id.clone(),
            action: CommandAction::SetPower,
            value: Some(value),
            mode,
            payload: Default::default(),
            source: ControlSource::Task,
            reason,
            valid_until,
            created_at: now,
            command_id: String::new(),
        });
    }
    let hp_caps = config
        .asset(&config.heat_pump.asset_id)
        .map(|asset| asset.capabilities.clone())
        .unwrap_or_default();
    if config.heat_pump.enabled
        && overrides.hp_on.is_some()
        && hp_caps.contains(&Capability::SetOnOff)
    {
        commands.push(ControlCommand {
            asset_id: config.heat_pump.asset_id.clone(),
            action: CommandAction::SetOnOff,
            value: Some(if overrides.hp_on.unwrap_or(false) {
                1.0
            } else {
                0.0
            }),
            mode: "setpoint".to_string(),
            payload: Default::default(),
            source: ControlSource::Task,
            reason: "Taak (planner uit): warmtepompstand".to_string(),
            valid_until,
            created_at: now,
            command_id: String::new(),
        });
    }
    let mut warnings = Vec::new();
    for command in commands {
        if !command_supported(&config, &command) {
            continue;
        }
        let result = crate::runtime::dispatch_command(state, &command).await;
        if !result.ok {
            warnings.push(format!(
                "Taakcommando {} op {}: {}",
                command.action.as_str(),
                command.asset_id,
                result.message
            ));
        }
    }
    warnings
}

/// Port van `_apply_task_event`: voer een eenmalige taakactie uit. Geeft een
/// foutmelding terug wanneer de opdracht niet uitgevoerd kon worden; de
/// aanroeper registreert die als taakfout.
pub async fn apply_task_event(state: &Arc<AppState>, event: &TaskEvent) -> Result<(), String> {
    let card = &event.card;
    if card.card_type == "notify" {
        let message = arg_text(card.args.get("message")).unwrap_or_default();
        let level = arg_text(card.args.get("level")).unwrap_or_else(|| "info".to_string());
        let payload = {
            let mut engine = state.tasks.lock().await;
            engine.notify(&event.task_id, &event.task_name, &message, &level)
        };
        let _ = state.store.audit("tasks", "notification", Some(&payload));
        return Ok(());
    }
    let config = state.core.read().await.config.clone();
    let asset_id = arg_text(card.args.get("asset")).unwrap_or_default();
    let Some(asset) = config.asset(&asset_id) else {
        return Err(format!("onbekend apparaat '{asset_id}'"));
    };
    let now = Utc::now();
    let command = match card.card_type.as_str() {
        "plug_set_on" => ControlCommand {
            asset_id: asset_id.clone(),
            action: CommandAction::SetOnOff,
            value: Some(
                if card.args.get("on").and_then(Value::as_str) == Some("on") {
                    1.0
                } else {
                    0.0
                },
            ),
            mode: "setpoint".to_string(),
            payload: Default::default(),
            source: ControlSource::Task,
            reason: format!("Taak: {}", event.task_name),
            valid_until: Some(now + Duration::seconds(30)),
            created_at: now,
            command_id: String::new(),
        },
        "asset_set_power" => {
            let mut value = card
                .args
                .get("w")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .max(0.0);
            if let Some(max) = asset.limits.max_power_w {
                value = value.min(max.max(0.0));
            }
            ControlCommand {
                asset_id: asset_id.clone(),
                action: CommandAction::SetPower,
                value: Some(hems_core::domain::round_to(value, 1)),
                mode: "setpoint".to_string(),
                payload: Default::default(),
                source: ControlSource::Task,
                reason: format!("Taak: {}", event.task_name),
                valid_until: Some(now + Duration::seconds(30)),
                created_at: now,
                command_id: String::new(),
            }
        }
        _ => return Ok(()),
    };
    if !command_supported(&config, &command) {
        return Err(format!(
            "{asset_id} ondersteunt {} niet",
            command.action.as_str()
        ));
    }
    let result = crate::runtime::dispatch_command(state, &command).await;
    let mut engine = state.tasks.lock().await;
    if result.ok {
        engine.record_success(&event.task_id);
    } else {
        engine.record_failure(&event.task_id, &result.message);
        engine
            .warnings
            .push(format!("Taak '{}': {}", event.task_name, result.message));
        if engine.warnings.len() > 20 {
            let len = engine.warnings.len();
            engine.warnings = engine.warnings.split_off(len - 20);
        }
    }
    Ok(())
}

/// Port van Python `str(value)` voor taakargumenten.
fn python_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => {
            if *flag {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

/// Port van Python `str(value or "")`: `None`/leeg wordt een lege tekst.
fn arg_text(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(other) => Some(python_string(other)),
    }
}

/// Voeg waarschuwingen toe aan de taken-engine (maximaal 20, zonder dubbele).
pub async fn add_warnings(state: &Arc<AppState>, warnings: Vec<String>) {
    if warnings.is_empty() {
        return;
    }
    let mut engine = state.tasks.lock().await;
    for warning in warnings {
        if !engine.warnings.contains(&warning) {
            engine.warnings.push(warning);
        }
    }
    if engine.warnings.len() > 20 {
        let len = engine.warnings.len();
        engine.warnings = engine.warnings.split_off(len - 20);
    }
}

/// Registreer een mislukte taakopdracht met waarschuwing (port van de
/// foutafhandeling in `_apply_tasks_tick`).
pub async fn record_task_error(
    state: &Arc<AppState>,
    task_id: &str,
    task_name: &str,
    message: &str,
) {
    let mut engine = state.tasks.lock().await;
    engine.record_failure(task_id, message);
    let text = format!("Taak '{task_name}': {message}");
    if !engine.warnings.contains(&text) {
        engine.warnings.push(text);
    }
    if engine.warnings.len() > 20 {
        let len = engine.warnings.len();
        engine.warnings = engine.warnings.split_off(len - 20);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hems_core::tasks::TaskOverrides;

    fn overrides() -> TaskOverrides {
        TaskOverrides::default()
    }

    #[test]
    fn task_battery_applies_block_discharge_hold_and_setpoint() {
        let mut o = overrides();
        o.battery_block_discharge = true;
        o.sources
            .insert("battery_block_discharge".into(), vec!["Blokkeer".into()]);
        let (value, mode, reason) = task_battery(-1200.0, "setpoint", "plan", &o);
        assert_eq!(value, 0.0);
        assert_eq!(mode, "hold");
        assert_eq!(reason, "plan \u{00b7} taak: Blokkeer");

        let mut o = overrides();
        o.battery_mode = Some("setpoint".into());
        o.battery_power_w = Some(1500.0);
        o.sources
            .insert("battery_mode".into(), vec!["Laad".into(), "Laad".into()]);
        let (value, mode, reason) = task_battery(0.0, "self_consumption", "plan", &o);
        assert_eq!(value, 1500.0);
        assert_eq!(mode, "setpoint");
        assert_eq!(reason, "plan \u{00b7} taak: Laad");

        let mut o = overrides();
        o.battery_mode = Some("hold".into());
        let (value, mode, _) = task_battery(2000.0, "setpoint", "plan", &o);
        assert_eq!(value, 0.0);
        assert_eq!(mode, "hold");
    }

    #[test]
    fn task_battery_without_overrides_is_unchanged() {
        let (value, mode, reason) = task_battery(900.0, "setpoint", "plan", &overrides());
        assert_eq!(value, 900.0);
        assert_eq!(mode, "setpoint");
        assert_eq!(reason, "plan");
    }

    #[test]
    fn case_supported_checks_capabilities() {
        let mut config = HemsConfig::default();
        config.assets = serde_json::from_value(json!([
            {"id": "plug", "name": "Stekker", "kind": "smart_plug", "adapter": "sim", "capabilities": ["set_on_off"]},
            {"id": "battery", "name": "Accu", "kind": "battery", "adapter": "sim", "capabilities": ["set_power"]}
        ]))
        .unwrap();
        let command = |asset_id: &str, action: CommandAction| ControlCommand {
            asset_id: asset_id.to_string(),
            action,
            value: Some(0.0),
            mode: "setpoint".to_string(),
            payload: Default::default(),
            source: ControlSource::Task,
            reason: String::new(),
            valid_until: None,
            created_at: Utc::now(),
            command_id: String::new(),
        };
        assert!(command_supported(
            &config,
            &command("plug", CommandAction::SetOnOff)
        ));
        assert!(!command_supported(
            &config,
            &command("plug", CommandAction::SetPower)
        ));
        assert!(command_supported(
            &config,
            &command("battery", CommandAction::SetPower)
        ));
        assert!(!command_supported(
            &config,
            &command("bestaat_niet", CommandAction::SetPower)
        ));
    }

    #[test]
    fn plug_hold_store_roundtrip_and_cleanup() {
        let dir = std::env::temp_dir().join(format!("oef-plug-holds-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut store = PlugHoldStore::default();
        store.holds.insert(
            "plug".to_string(),
            PlugHoldRecord {
                desired: false,
                restore_to: true,
                last_sent_value: Some(false),
                last_sent_at: Some(Instant::now()),
                attempts: 2,
                warned: false,
            },
        );
        store.save(&dir);
        let mut loaded = PlugHoldStore::load(&dir);
        let record = loaded.holds.get("plug").expect("record");
        assert!(!record.desired);
        assert!(record.restore_to);
        assert!(record.last_sent_value.is_none());
        assert_eq!(record.attempts, 0);
        let payload: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("plug_holds.json")).unwrap())
                .unwrap();
        assert_eq!(payload["version"], json!(1));
        assert_eq!(payload["holds"]["plug"]["desired"], json!(false));
        assert_eq!(payload["holds"]["plug"]["restore_to"], json!(true));
        // Lege administratie verwijdert het bestand.
        loaded.holds.clear();
        loaded.save(&dir);
        assert!(!dir.join("plug_holds.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
