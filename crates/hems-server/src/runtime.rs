//! Runtime-lussen: adapters, prijzen, planner, veiligheid, planuitvoering,
//! grootboek en MQTT-export.
//!
//! Rust-port van de orkestratie in `hems/runtime/engine.py` en
//! `hems/runtime/manager.py` (kerngedeelte).

use crate::state::{AppState, CoreState};
use chrono::{DateTime, Datelike, Timelike, Utc};
use hems_adapters::house;
use hems_adapters::AdapterManager;
use hems_core::config::HemsConfig;
use hems_core::domain::{
    Capability, CommandAction, CommandResult, ControlCommand, ControlSource, HouseState, OptimizationInput,
    OptimizationParams, Plan, PlanReason, PlanSlot, PriceSeries, PriceSource, StrategyName, TimeSlot,
};
use hems_core::home_model::HomeModel;
use hems_core::load_profile::default_profile_w;
use hems_core::pricing::PriceService;
use hems_core::tasks::PlannerIntents;
use hems_core::timeutil::{floor_to, quarter_floor, slot_grid, tz_or, QUARTER_MINUTES};
use hems_ledger::LedgerStore;
use hems_ledger::recorder::LedgerRecorder;
use hems_optimizer::optimize;
use hems_safety::{CommandGate, SafetyController};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Port van `_ensure_home_model`: laad het per-woning model of train het
/// opnieuw wanneer het ontbreekt of ouder dan 24 uur is.
pub fn ensure_home_model(
    store: &LedgerStore,
    config: &HemsConfig,
    now: DateTime<Utc>,
) -> Option<HomeModel> {
    let current = hems_ledger::home_model::load_home_model(store);
    let needs_training = match &current {
        None => true,
        Some(model) => now - model.trained_at >= chrono::Duration::hours(24),
    };
    if !needs_training {
        return current;
    }
    let tz = tz_or(&config.site.timezone);
    match hems_ledger::home_model::train_home_model(
        store,
        tz,
        Some(now),
        hems_core::home_model::TRAIN_DAYS,
    ) {
        Ok(model) => {
            if let Err(err) = hems_ledger::home_model::save_home_model(store, &model) {
                tracing::warn!("thuismodel opslaan mislukt: {err}");
            }
            Some(model)
        }
        Err(err) => {
            tracing::warn!("thuismodel trainen mislukt: {err}; bestaand model of fallback gebruikt");
            current
        }
    }
}

/// Port van `_persisted_pv_w`: de gemeten PV-vorm van gisteren per kwartier
/// van de dag, als goedkope fallback zonder forecast of geleerd PV-profiel.
fn persisted_pv_w(
    store: Option<&LedgerStore>,
    config: &HemsConfig,
    slots: &[TimeSlot],
) -> Vec<f64> {
    if slots.is_empty() {
        return Vec::new();
    }
    let Some(store) = store else {
        return vec![0.0; slots.len()];
    };
    let tz = tz_or(&config.site.timezone);
    let first_local = slots[0].start.with_timezone(&tz);
    let day_start = hems_core::timeutil::local_day_bounds(first_local.date_naive(), tz).0;
    let rows = match store.energy_intervals(day_start - chrono::Duration::days(1), day_start) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!("PV-persistence lezen mislukt; 0 W-fallback gebruikt: {err}");
            return vec![0.0; slots.len()];
        }
    };
    let mut buckets: std::collections::HashMap<(u32, u32), Vec<f64>> =
        std::collections::HashMap::new();
    for row in &rows {
        let Some(raw) = row.get("interval_start").and_then(|value| value.as_str()) else {
            continue;
        };
        let Ok(moment) = hems_core::timeutil::parse_datetime(raw) else {
            continue;
        };
        let local = moment.with_timezone(&tz);
        let kwh = row
            .get("solar_kwh")
            .and_then(|value| value.as_f64())
            .unwrap_or(0.0);
        buckets
            .entry((local.hour(), local.minute()))
            .or_default()
            .push(kwh * 4.0 * 1000.0);
    }
    slots
        .iter()
        .map(|slot| {
            let local = slot.start.with_timezone(&tz);
            match buckets.get(&(local.hour(), local.minute())) {
                Some(values) if !values.is_empty() => {
                    values.iter().sum::<f64>() / values.len() as f64
                }
                _ => 0.0,
            }
        })
        .collect()
}

/// Port van de battery-exportguard in `_optimizer_params`.
pub fn battery_export_guard(config: &HemsConfig) -> bool {
    config.battery.allow_export
        && config.battery.allow_grid_charge
        && config.battery.grid_charge_tax_ack
        && config.tariffs.tax_correction != "supplier"
}

/// Adaptertype van de batterij die HEMS bestuurt.
fn battery_adapter_type(config: &HemsConfig) -> &str {
    config
        .asset(&config.battery.asset_id)
        .and_then(|asset| {
            config
                .adapters
                .iter()
                .find(|adapter| adapter.id == asset.adapter)
        })
        .map(|adapter| adapter.adapter_type.as_str())
        .unwrap_or("")
}

/// Ondersteunt de batterijadapter de lokale CT-modus (`self_consumption`)?
fn battery_supports_local_ct(config: &HemsConfig) -> bool {
    hems_core::device_registry::battery_control_modes(battery_adapter_type(config))
        .iter()
        .any(|mode| mode == "self_consumption")
}

/// Kan de aangesloten EV op dit moment laden (en dus door de accu worden
/// ondersteund als de CT-loop actief is)?
fn ev_can_charge(house: &HouseState) -> bool {
    house
        .ev
        .as_ref()
        .map(|ev| ev.connected && ev.mode != "off")
        .unwrap_or(false)
}

/// Laadt de EV op dit moment echt?
fn ev_is_charging(house: &HouseState) -> bool {
    house
        .ev
        .as_ref()
        .map(|ev| ev.connected && ev.mode != "off" && (ev.charging || ev.power_w > 100.0))
        .unwrap_or(false)
}

/// Huislast exclusief EV die de accu lokaal mag dekken (na aftrek van PV).
fn house_only_deficit_w(house: &HouseState) -> f64 {
    let hp_power = house
        .thermal
        .as_ref()
        .map(|thermal| thermal.power_w.max(0.0))
        .unwrap_or(0.0);
    (house.baseload_w.max(0.0) + hp_power - house.pv_power_w.max(0.0)).max(0.0)
}

/// Weigert een actieve taak de accu-ondersteuning voor de auto?
fn ev_support_blocked(planner: Option<&PlannerIntents>) -> bool {
    planner.and_then(|intent| intent.ev_battery_support) == Some(false)
}

/// Bewaak de accu-opdracht tegen ongewenste EV-ondersteuning.
///
/// Een CT-loop ziet alleen de netmeter en kan een EV niet uitsluiten. Daarom:
/// * bij een actieve taak "accu mag auto niet ondersteunen" en een
///   **ladende** EV wordt een CT-opdracht vervangen door een huis-only
///   setpoint of hold; is de auto alleen aangesloten en laadt hij niet, dan
///   mag de CT-loop het huis wel voeden;
/// * in kostenoptimalisatie wordt een CT-opdracht ook uitgezet zodra de EV
///   daadwerkelijk laadt (het plan kent die last niet);
/// * een negatief setpoint wordt bij een actieve EV-taak begrensd tot het
///   huisverbruik exclusief EV.
///
/// Een expliciete handmatige EV-boost (`manual_assist`) blijft leidend, tenzij
/// de taak die boost al heeft geblokkeerd (dan is `manual_assist` false).
#[allow(clippy::too_many_arguments)]
fn ev_battery_guard(
    value: f64,
    mode: &str,
    reason: &str,
    strategy: StrategyName,
    ev_blocked: bool,
    ev_connected: bool,
    ev_charging: bool,
    house_limit_w: f64,
    battery_max_discharge_w: f64,
    manual_assist: bool,
) -> (f64, String, String, bool) {
    let mut value = value;
    let mut mode = mode.to_string();
    let mut reason = reason.to_string();
    if manual_assist {
        return (value, mode, reason, false);
    }
    if ev_blocked
        && ev_connected
        && mode != "self_consumption"
        && mode != "hold"
        && value.abs() < 5.0
    {
        // Een leeg setpoint (plan 0 W) zou normaal geen commando opleveren;
        // daardoor kan een Deye die lokaal (CT) is blijven regelen toch de
        // accu laten ontladen. Bij een actieve EV-taak forceren we daarom
        // een expliciete hold (0 W) zodat Remote Mode weer actief wordt.
        return (
            0.0,
            "hold".to_string(),
            "taak: accu mag auto niet ondersteunen".to_string(),
            true,
        );
    }
    if mode == "self_consumption" {
        // De CT-loop mag het huis voeden zolang de auto niet laadt. Zodra de
        // EV-laadstroom zichtbaar is, moet de accu stoppen met het voeden van
        // de auto; een huis-only setpoint houdt de woning wel gedekt.
        let ev_conflict =
            ev_charging && (ev_blocked || strategy == StrategyName::CostMinimization);
        if !ev_conflict {
            return (value, mode, reason, false);
        }
        // Gebruik het werkelijke huisverbruik (exclusief EV), niet het
        // (mogelijk verouderde) geplande ontlaadvermogen: de CT-loop zou het
        // huis anders ook volledig dekken.
        let target = house_limit_w.min(battery_max_discharge_w);
        if target >= 5.0 {
            value = -hems_core::domain::round_to(target, 1);
            mode = "setpoint".to_string();
            reason = if ev_blocked {
                "taak: accu mag auto niet ondersteunen (alleen huis)".to_string()
            } else {
                "EV laadt: lokaal CT uit, alleen huis".to_string()
            };
        } else {
            value = 0.0;
            mode = "hold".to_string();
            reason = if ev_blocked {
                "taak: accu mag auto niet ondersteunen".to_string()
            } else {
                "EV laadt: lokaal CT uit".to_string()
            };
        }
        return (value, mode, reason, true);
    }
    if value < -1.0 && ev_blocked && ev_connected {
        let target = (-value)
            .min(house_limit_w)
            .min(battery_max_discharge_w);
        if target >= 5.0 {
            value = -hems_core::domain::round_to(target, 1);
            mode = "setpoint".to_string();
        } else {
            value = 0.0;
            mode = "hold".to_string();
        }
        reason = "taak: accu mag auto niet ondersteunen (alleen huis)".to_string();
        return (value, mode, reason, true);
    }
    (value, mode, reason, false)
}

/// Port van de vroege planner-guards in `run_optimizer`.
pub fn planner_guard_error(config: &HemsConfig) -> Option<&'static str> {
    if !config.setup_completed {
        Some("Setup nog niet voltooid; doorloop de prijsbron-wizard.")
    } else if config.assets.is_empty() {
        Some("Geen apparaten geconfigureerd; voeg je P1-meter toe.")
    } else {
        None
    }
}

/// Port van `_enter_planner_off`: zet de planner uit en geef elke bestuurbare
/// asset een eindopdracht. Er blijft geen plan of setpoint achter: de accu gaat
/// naar de omvormer (of hold), SG-Ready naar normaal, curtailment opgeheven en
/// een lopende slimme EV-sessie gestopt.
pub async fn enter_planner_off(state: &Arc<AppState>, config: &HemsConfig) {
    let now = Utc::now();
    {
        let mut core = state.core.write().await;
        core.plan = None;
        core.optimizer_status = hems_core::domain::OptimizerStatus {
            last_run: Some(now),
            next_run: None,
            last_solve_ms: 0.0,
            solver: "off".to_string(),
            feasible: true,
            objective_eur: 0.0,
            strategy: StrategyName::Off,
            error: String::new(),
            dry_run: config.optimizer.dry_run,
        };
    }
    let house = state.core.read().await.house.clone();
    let make = |asset_id: String,
                action: CommandAction,
                value: Option<f64>,
                mode: &str,
                reason: &str,
                valid_until: Option<DateTime<Utc>>| ControlCommand {
        asset_id,
        action,
        value,
        mode: mode.to_string(),
        payload: Default::default(),
        source: ControlSource::Optimizer,
        reason: reason.to_string(),
        valid_until,
        created_at: now,
        command_id: String::new(),
    };
    let mut commands: Vec<ControlCommand> = Vec::new();
    if config.battery.enabled && house.battery.is_some() {
        let adapter_type = config
            .asset(&config.battery.asset_id)
            .and_then(|asset| {
                config
                    .adapters
                    .iter()
                    .find(|adapter| adapter.id == asset.adapter)
            })
            .map(|adapter| adapter.adapter_type.as_str())
            .unwrap_or("");
        let modes = hems_core::device_registry::battery_control_modes(adapter_type);
        let ev_blocked = {
            let engine = state.tasks.lock().await;
            ev_support_blocked(Some(&engine.step.planner))
        };
        let ct_allowed =
            modes.iter().any(|mode| mode == "self_consumption") && !(ev_blocked && ev_can_charge(&house));
        let (mode, reason) = if ct_allowed {
            (
                "self_consumption",
                "Planner uit: accu overgedragen aan de omvormer",
            )
        } else if ev_blocked && ev_can_charge(&house) {
            (
                "hold",
                "Taak: accu mag auto niet ondersteunen (planner uit)",
            )
        } else {
            (
                "hold",
                "Planner uit: accu passief (adapter kent geen lokale CT)",
            )
        };
        commands.push(make(
            config.battery.asset_id.clone(),
            CommandAction::SetPower,
            Some(0.0),
            mode,
            reason,
            None,
        ));
    }
    if config.heat_pump.enabled {
        if let Some(asset) = config
            .assets
            .iter()
            .find(|asset| asset.id == config.heat_pump.asset_id)
        {
            if asset.capabilities.contains(&Capability::SgReady) {
                commands.push(make(
                    asset.id.clone(),
                    CommandAction::SgReady,
                    Some(2.0),
                    "setpoint",
                    "Planner uit: SG-Ready normaal",
                    None,
                ));
            } else if asset.capabilities.contains(&Capability::SetOnOff) {
                commands.push(make(
                    asset.id.clone(),
                    CommandAction::SetOnOff,
                    Some(1.0),
                    "setpoint",
                    "Planner uit: warmtepomp normaal",
                    None,
                ));
            }
        }
    }
    if let Some(pv_asset) = config.assets.iter().find(|asset| {
        asset.kind == hems_core::domain::AssetKind::PvInverter
            && asset.capabilities.contains(&Capability::Curtail)
    }) {
        commands.push(make(
            pv_asset.id.clone(),
            CommandAction::Curtail,
            Some(0.0),
            "setpoint",
            "Planner uit: curtailment opheffen",
            None,
        ));
    }
    // Alleen een slimme sessie wordt door de planner gestopt; in fast/pv-modi
    // bepaalt de laadpaal of gebruiker start en stop.
    if config.ev.enabled && config.ev.mode == "smart" {
        if let Some(ev) = house.ev.as_ref() {
            let active = ev.connected && (ev.charging || ev.power_w.abs() > 100.0);
            if active {
                commands.push(make(
                    config.ev.asset_id.clone(),
                    CommandAction::SetCurrent,
                    Some(0.0),
                    "setpoint",
                    "Planner uit: EV-sessie gestopt",
                    None,
                ));
            }
        }
    }
    for command in &commands {
        let result = dispatch_command(state, command).await;
        if result.ok {
            continue;
        }
        let warning = format!(
            "Eindopdracht bij planner uit op {}: {}",
            command.asset_id, result.message
        );
        {
            let mut core = state.core.write().await;
            if !core.warnings.iter().any(|item| item == &warning) {
                core.warnings.push(warning);
            }
            if core.warnings.len() > 50 {
                core.warnings.remove(0);
            }
        }
        if command.asset_id == config.battery.asset_id && command.mode == "self_consumption" {
            // Port van `_fallback_battery_hold`: laat het oude setpoint niet
            // staan als overdragen aan de omvormer mislukt.
            let fallback = make(
                config.battery.asset_id.clone(),
                CommandAction::SetPower,
                Some(0.0),
                "hold",
                "Planner uit: overdracht mislukt, accu passief",
                None,
            );
            let fallback_result = dispatch_command(state, &fallback).await;
            let mut core = state.core.write().await;
            let message = if fallback_result.ok {
                "Accu-overdracht mislukt; de accu staat nu expliciet op 0 W.".to_string()
            } else {
                format!(
                    "Terugval naar 0 W mislukt: {}. Controleer de accu.",
                    fallback_result.message
                )
            };
            if !core.warnings.iter().any(|item| item == &message) {
                core.warnings.push(message);
            }
            if core.warnings.len() > 50 {
                core.warnings.remove(0);
            }
        }
    }
    state
        .deadman
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .touch(Some(now));
}

/// Port van `_zero_export_phase_step`: per-faseregeling voor meerdere
/// batterij-units op verschillende fasen. Retourneert `true` als de
/// per-faseregeling de ronde heeft afgehandeld.
async fn zero_export_phase_step(
    state: &Arc<AppState>,
    config: &HemsConfig,
    house: &HouseState,
    plan_power_w: f64,
    phase_last: &mut BTreeMap<i64, f64>,
) -> bool {
    let cfg = &config.battery;
    let units = house::battery_units(config, &house.assets);
    let phased: Vec<&house::BatteryUnit> = units
        .iter()
        .filter(|unit| matches!(unit.phase(), Some(1..=3)))
        .collect();
    if phased.is_empty() {
        return false;
    }
    let Some(meter) = house.meter.as_ref() else {
        return false;
    };
    let phase_power = crate::zero_export::meter_phase_power(meter);
    if phase_power.is_empty() {
        return false;
    }
    let total_weight = phased
        .iter()
        .map(|unit| unit.max_charge_w().max(unit.max_discharge_w()))
        .sum::<f64>()
        .max(1.0);
    let mut targets: BTreeMap<String, f64> = BTreeMap::new();
    for phase in 1..=3 {
        let phase_units: Vec<house::BatteryUnit> = phased
            .iter()
            .filter(|unit| unit.phase() == Some(phase))
            .map(|unit| (*unit).clone())
            .collect();
        if phase_units.is_empty() {
            continue;
        }
        let weight = phase_units
            .iter()
            .map(|unit| unit.max_charge_w().max(unit.max_discharge_w()))
            .sum::<f64>()
            / total_weight;
        let plan_phase = plan_power_w * weight;
        let net = phase_power.get(&phase).copied().unwrap_or(0.0);
        let max_charge: f64 = phase_units
            .iter()
            .filter(|unit| unit.online())
            .map(|unit| unit.max_charge_w())
            .sum();
        let max_discharge: f64 = phase_units
            .iter()
            .filter(|unit| unit.online())
            .map(|unit| unit.max_discharge_w())
            .sum();
        let mut target = (plan_phase - net * cfg.zero_export_gain)
            .clamp(-max_discharge, max_charge);
        let soc_weight = phase_units
            .iter()
            .map(|unit| unit.capacity_kwh())
            .sum::<f64>()
            .max(1.0);
        let soc = phase_units
            .iter()
            .map(|unit| unit.soc_pct() * unit.capacity_kwh())
            .sum::<f64>()
            / soc_weight;
        if target > 0.0 && soc >= cfg.max_soc_pct - 0.5 {
            target = 0.0;
        }
        if target < 0.0
            && soc
                <= cfg.min_soc_pct.max(cfg.reserve_soc_pct) + 0.5
        {
            target = 0.0;
        }
        if target.abs() < cfg.zero_export_deadband_w {
            target = 0.0;
        }
        if (target - phase_last.get(&phase).copied().unwrap_or(0.0)).abs() < 25.0 {
            continue;
        }
        let split = house::split_power(config, &phase_units, target, None);
        if !split.is_empty() {
            targets.extend(split);
            phase_last.insert(phase, target);
        }
    }
    if targets.is_empty() {
        return true;
    }
    let now = Utc::now();
    let valid_until =
        now + chrono::Duration::seconds((3.0 * cfg.zero_export_interval_s).max(10.0) as i64);
    let mut any_ok = false;
    for (asset_id, watts) in targets {
        let command = ControlCommand {
            asset_id,
            action: CommandAction::SetPower,
            value: Some(hems_core::domain::round_to(watts, 1)),
            mode: "setpoint".to_string(),
            payload: Default::default(),
            source: ControlSource::Optimizer,
            reason: "Zero-export per fase".to_string(),
            valid_until: Some(valid_until),
            created_at: now,
            command_id: String::new(),
        };
        let result = dispatch_command(state, &command).await;
        any_ok |= result.ok;
    }
    if !any_ok {
        let mut core = state.core.write().await;
        let warning = "Zero-export per fase mislukt".to_string();
        if !core.warnings.iter().any(|item| item == &warning) {
            core.warnings.push(warning);
        }
        if core.warnings.len() > 50 {
            core.warnings.remove(0);
        }
    }
    true
}

/// Port van `_historical_baseload_w`: gemiddeld gemeten baseloadprofiel per
/// weekdag/weekend en kwartier, met het geleerde model of het vaste profiel
/// als terugval.
fn historical_baseload_w(
    store: Option<&LedgerStore>,
    config: &HemsConfig,
    home_model: Option<&HomeModel>,
    slots: &[TimeSlot],
    now: DateTime<Utc>,
) -> Vec<f64> {
    let tz = tz_or(&config.site.timezone);
    let fallback: Vec<f64> = slots
        .iter()
        .map(|slot| {
            let local = slot.start.with_timezone(&tz);
            default_profile_w(
                local.hour(),
                local.minute(),
                local.weekday().num_days_from_monday() >= 5,
            )
        })
        .collect();
    if let Some(model) = home_model {
        if model.status != "insufficient" {
            return slots
                .iter()
                .map(|slot| model.baseload_w(slot.start, tz))
                .collect();
        }
    }
    let Some(store) = store else {
        return fallback;
    };
    if slots.is_empty() {
        return fallback;
    }
    let rows = match store.energy_intervals(now - chrono::Duration::days(14), now) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!("Historisch baseloadprofiel lezen mislukt; profielfallback gebruikt: {err}");
            return fallback;
        }
    };
    let mut buckets: std::collections::HashMap<(bool, u32, u32), Vec<f64>> =
        std::collections::HashMap::new();
    for row in &rows {
        let Some(raw) = row.get("interval_start").and_then(|value| value.as_str()) else {
            continue;
        };
        let Ok(moment) = hems_core::timeutil::parse_datetime(raw) else {
            continue;
        };
        let local = moment.with_timezone(&tz);
        let kwh = row
            .get("baseload_kwh")
            .and_then(|value| value.as_f64())
            .unwrap_or(0.0);
        buckets
            .entry((
                local.weekday().num_days_from_monday() >= 5,
                local.hour(),
                local.minute(),
            ))
            .or_default()
            .push(kwh * 4.0 * 1000.0);
    }
    let averages: std::collections::HashMap<(bool, u32, u32), f64> = buckets
        .into_iter()
        .filter(|(_, values)| !values.is_empty())
        .map(|(key, values)| {
            let mean = values.iter().sum::<f64>() / values.len() as f64;
            (key, mean)
        })
        .collect();
    slots
        .iter()
        .zip(fallback.iter())
        .map(|(slot, default)| {
            let local = slot.start.with_timezone(&tz);
            let key = (
                local.weekday().num_days_from_monday() >= 5,
                local.hour(),
                local.minute(),
            );
            averages.get(&key).copied().unwrap_or(*default)
        })
        .collect()
}

/// Bouw de MPC-invoer voor de komende 24 uur uit de huidige toestand.
pub fn build_optimization_input(
    config: &HemsConfig,
    house_state: &HouseState,
    prices: Option<&PriceSeries>,
    forecast: Option<&hems_core::forecast::ForecastSeries>,
    store: Option<&LedgerStore>,
    home_model: Option<&HomeModel>,
    now: DateTime<Utc>,
) -> OptimizationInput {
    build_optimization_input_with_planner(
        config,
        house_state,
        prices,
        forecast,
        store,
        home_model,
        now,
        None,
    )
}

/// Bouw de MPC-invoer en pas de planner-intents uit Taken toe
/// (`_optimization_params` in `hems/runtime/engine.py`).
#[allow(clippy::too_many_arguments)]
pub fn build_optimization_input_with_planner(
    config: &HemsConfig,
    house_state: &HouseState,
    prices: Option<&PriceSeries>,
    forecast: Option<&hems_core::forecast::ForecastSeries>,
    store: Option<&LedgerStore>,
    home_model: Option<&HomeModel>,
    now: DateTime<Utc>,
    planner: Option<&PlannerIntents>,
) -> OptimizationInput {
    let start = floor_to(now, QUARTER_MINUTES);
    let end = start + chrono::Duration::hours(24);
    let starts = slot_grid(start, end, QUARTER_MINUTES);
    let slots: Vec<TimeSlot> = starts
        .iter()
        .filter_map(|s| TimeSlot::new(*s, *s + chrono::Duration::minutes(15)).ok())
        .collect();

    // Prijzen per slot: uit de serie, anders statische terugval.
    let fallback_import = config.tariffs.fixed_import_eur_kwh;
    let fallback_export = config.tariffs.fixed_export_eur_kwh;
    let price_slots: Vec<hems_core::domain::PriceSlot> = slots
        .iter()
        .map(|slot| {
            let found = prices.and_then(|series| series.at(slot.start));
            hems_core::domain::PriceSlot {
                start: slot.start,
                end: slot.end,
                import_eur_kwh: found.map(|p| p.import_eur_kwh).unwrap_or(fallback_import),
                export_eur_kwh: found.map(|p| p.export_eur_kwh).unwrap_or(fallback_export),
                market_eur_kwh: found.and_then(|p| p.market_eur_kwh),
                components: found.map(|p| p.components.clone()).unwrap_or_default(),
                source: found.map(|p| p.source).unwrap_or(PriceSource::Fallback),
                confidence: found.map(|p| p.confidence).unwrap_or(1.0),
            }
        })
        .collect();

    let tz = tz_or(&config.site.timezone);
    // Baseload: leerprofielfunctie zoals Python `_historical_baseload_w`.
    let mut baseload_w = historical_baseload_w(store, config, home_model, &slots, now);

    // PV: forecast → geleerd PV-profiel (alleen bij `use_learned_pv_profile`) →
    // PV-vorm van gisteren → 0 W. Het eerste kwartier krijgt altijd de actuele
    // meting; baseload idem wanneer er een positieve meting is.
    let pv_now = house_state.pv_power_w.max(0.0);
    let baseload_now = house_state.baseload_w.max(0.0);
    let pv_forecast = forecast.filter(|series| series.pv_available && config.forecast.use_pv);
    let mut pv_w: Vec<f64> = match pv_forecast {
        Some(series) => slots
            .iter()
            .map(|slot| {
                let midpoint = slot.start + (slot.end - slot.start) / 2;
                series.pv_at(midpoint).max(0.0)
            })
            .collect(),
        None => {
            let learned = if config.optimizer.use_learned_pv_profile {
                home_model
                    .filter(|model| model.status != "insufficient" && model.pv_coverage >= 0.5)
            } else {
                None
            };
            match learned {
                Some(model) => slots
                    .iter()
                    .map(|slot| model.pv_w(slot.start, tz))
                    .collect(),
                None => persisted_pv_w(store, config, &slots),
            }
        }
    };
    if !pv_w.is_empty() {
        pv_w[0] = pv_now;
    }
    if let Some(first) = baseload_w.first_mut() {
        if baseload_now > 0.0 {
            *first = baseload_now;
        }
    }
    let thermal = house_state.thermal.clone().map(|mut thermal| {
        if config.forecast.use_temperature {
            if let (Some(series), Some(slot)) = (forecast, slots.first()) {
                let midpoint = slot.start + (slot.end - slot.start) / 2;
                if let Some(temperature) = series.temperature_at(midpoint) {
                    thermal.outdoor_temp_c = Some(temperature);
                }
            }
        }
        thermal
    });

    // Planner-intents uit Taken: netladen, maximale laadprijs, reserve en
    // EV-accu-ondersteuning. Zonder intent blijft de configuratie leidend.
    let grid_charge = config.battery.allow_grid_charge
        && config.battery.grid_charge_tax_ack
        && planner.and_then(|intent| intent.battery_grid_charge) != Some(false);
    let mut max_charge_price = config.battery.max_charge_price_eur_kwh;
    if let Some(task_price) = planner.and_then(|intent| intent.battery_max_charge_price_eur_kwh) {
        max_charge_price = if max_charge_price > 0.0 {
            max_charge_price.min(task_price)
        } else {
            task_price
        };
    }
    let reserve_until_pct = planner
        .and_then(|intent| intent.battery_reserve_pct)
        .unwrap_or(0.0);
    let reserve_until = planner.and_then(|intent| intent.battery_reserve_until);
    let ev_allow_battery_support = planner
        .and_then(|intent| intent.ev_battery_support)
        .unwrap_or(true);
    // Net als Python `_optimization_params`: de planner gebruikt de werkelijke
    // EV-toestand (met het effectieve voertuigprofiel na stekkerdetectie) en
    // plant alleen in slimme modus, met een aangesloten laadpaal die
    // SET_CURRENT ondersteunt.
    let ev_state = house_state.ev.as_ref();
    let ev_profile = config.ev.active_profile();
    let ev_enabled = config.ev.enabled
        && config.ev.mode == "smart"
        && ev_state.map(|ev| ev.connected).unwrap_or(false)
        && config
            .asset(&config.ev.asset_id)
            .map(|asset| asset.capabilities.contains(&Capability::SetCurrent))
            .unwrap_or(false);
    let ev_target_soc_pct = ev_state
        .map(|ev| ev.target_soc_pct)
        .or_else(|| ev_profile.map(|profile| profile.target_soc_pct))
        .unwrap_or(config.ev.target_soc_pct);
    let ev_minimum_soc_pct = ev_state
        .map(|ev| ev.minimum_soc_pct)
        .or_else(|| ev_profile.map(|profile| profile.minimum_soc_pct))
        .unwrap_or(0.0);
    let ev_deadline_hard = ev_state
        .map(|ev| ev.deadline_hard)
        .or_else(|| ev_profile.map(|profile| profile.deadline_hard))
        .unwrap_or(config.ev.deadline_hard);
    let ev_battery_capacity_kwh = ev_state
        .map(|ev| ev.battery_capacity_kwh)
        .or_else(|| ev_profile.map(|profile| profile.capacity_kwh))
        .unwrap_or(config.ev.battery_capacity_kwh);
    // Port van `_optimizer_params`: de accu telt alleen mee als die online is
    // en SET_POWER ondersteunt; zonder belastingcorrectie mag netstroom uit de
    // accu niet als batterij-export worden verkocht.
    let battery_online = house_state
        .battery
        .as_ref()
        .map(|battery| battery.online)
        .unwrap_or(false);
    let battery_set_power = config
        .asset(&config.battery.asset_id)
        .map(|asset| asset.capabilities.contains(&Capability::SetPower))
        .unwrap_or(false);
    let battery_enabled = config.battery.enabled && battery_online && battery_set_power;
    let battery_allow_export = config.battery.allow_export && !battery_export_guard(config);

    let params = OptimizationParams {
        strategy: config.optimizer.strategy,
        use_milp: config.optimizer.use_milp,
        time_limit_s: config.optimizer.time_limit_s,
        mip_gap: config.optimizer.mip_gap,
        prefer_full_power: config.optimizer.prefer_full_power,
        full_power_penalty_eur_kwh: config.optimizer.full_power_penalty_eur_kwh,
        soft_constraint_penalty_eur_kwh: config.optimizer.soft_constraint_penalty_eur_kwh,
        allow_curtailment: config.optimizer.allow_curtailment,
        self_consumption_weight_eur_kwh: config.optimizer.self_consumption_weight_eur_kwh,
        battery_enabled,
        battery_min_soc_pct: config.battery.min_soc_pct,
        battery_max_soc_pct: config.battery.max_soc_pct,
        battery_reserve_soc_pct: config.battery.reserve_soc_pct,
        battery_degradation_eur_kwh: config.battery.degradation_cost_eur_kwh,
        battery_terminal_value_eur_kwh: config.battery.terminal_value_eur_kwh,
        battery_allow_export,
        battery_allow_grid_charge: grid_charge,
        battery_grid_charge_tax_ack: config.battery.grid_charge_tax_ack,
        battery_local_ct: battery_enabled
            && config.battery.local_self_consumption
            && battery_supports_local_ct(config),
        battery_max_charge_price_eur_kwh: max_charge_price,
        battery_reserve_until_pct: reserve_until_pct,
        battery_reserve_until: reserve_until,
        ev_enabled,
        ev_min_current_a: config.ev.min_current_a,
        ev_max_current_a: config.ev.max_current_a,
        ev_phases: config.ev.phases,
        ev_voltage_v: config.ev.voltage_v,
        ev_target_soc_pct,
        ev_minimum_soc_pct,
        ev_departure: ev_state.and_then(|ev| ev.departure),
        ev_deadline_hard,
        ev_allow_battery_support,
        ev_battery_capacity_kwh,
        ev_charge_efficiency: config.ev.charge_efficiency,
        heat_pump_enabled: config.heat_pump.enabled && hems_core::config::heat_pump_is_controllable(config),
        heat_pump_max_w: config.heat_pump.max_power_w,
        heat_pump_min_w: config.heat_pump.min_power_w,
        heat_pump_min_run_slots: config.heat_pump.min_run_slots,
        heat_pump_min_off_slots: config.heat_pump.min_off_slots,
        grid_fuse_a: config.grid.fuse_a,
        grid_phases: config.grid.phases,
        grid_voltage_v: config.grid.voltage_v,
        grid_safety_margin_a: config.grid.safety_margin_a,
        max_grid_import_w: config.grid.max_import_w,
        max_grid_export_w: config.grid.max_export_w,
        comfort_band_c: config.heat_pump.comfort_band_c,
        ..Default::default()
    };

    OptimizationInput::new(
        now,
        slots,
        price_slots,
        pv_w,
        baseload_w,
        house_state.battery.clone(),
        house_state.ev.clone(),
        thermal,
        params,
    )
    .unwrap_or_else(|_| {
        OptimizationInput::new(
            now,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
            OptimizationParams::default(),
        )
        .unwrap()
    })
}

/// Haal de forecast op (met cache) voor de komende 24 uur en registreer de
/// actuele PV-meting als kwaliteitsmeting.
pub async fn refresh_forecast(
    state: &Arc<AppState>,
    config: &HemsConfig,
    house_state: &HouseState,
    now: DateTime<Utc>,
) -> Option<hems_core::forecast::ForecastSeries> {
    if !hems_core::forecast::ForecastService::enabled(config) {
        return None;
    }
    let start = floor_to(now, QUARTER_MINUTES);
    let end = start + chrono::Duration::hours(24);
    let mut service = state.forecast.lock().await;
    let series = service.get(config, start, end).await;
    if let Some(series) = &series {
        if series.pv_available && config.forecast.use_pv {
            service.record_actual(series.pv_at(now), house_state.pv_power_w.max(0.0));
        }
    }
    series
}

/// Schrijf control-plane-gebeurtenissen naar het auditlog.
pub async fn flush_control_plane_events(state: &AppState) {
    for event in state.control_plane.take_events() {
        let name = event
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or("event")
            .to_string();
        let payload = event.get("payload").cloned().unwrap_or(Value::Null);
        if let Err(err) = state.store.audit("control_plane", &name, Some(&payload)) {
            tracing::debug!("control-plane audit mislukt: {err}");
        }
    }
}

/// Voer één commando uit via de control-plane en adapter-manager en log het
/// resultaat in het grootboek. Elke bron (planner, taak, gebruiker, veiligheid,
/// dead-man) heeft een eigen autoriteitsniveau.
pub async fn dispatch_command(state: &AppState, command: &ControlCommand) -> CommandResult {
    let config = state.core.read().await.config.clone();
    let adapters = state.adapters.clone();
    let store = state.store.clone();
    let result = state
        .control_plane
        .submit(command.clone(), &config, |command| async move {
            let result = adapters.read().await.apply(&command).await;
            let mut logged = command.clone();
            if logged.command_id.is_empty() {
                logged.command_id = result.command_id.clone();
            }
            if let Err(err) = store.log_command(&logged, &result) {
                tracing::debug!("commando loggen mislukt: {err}");
            }
            result
        })
        .await;
    flush_control_plane_events(state).await;
    if result.ok {
        tracing::debug!(
            "commando toegepast: {} {} = {:?}",
            command.asset_id,
            command.action.as_str(),
            command.value
        );
    } else {
        tracing::warn!(
            "commando niet toegepast ({} {}): {}",
            command.asset_id,
            command.action.as_str(),
            result.message
        );
    }
    result
}

pub fn spawn_runtime(state: Arc<AppState>) {
    // Python `HemsRuntime.start()`: de besturingscyclus begint met een
    // geldige dead-man-tijd, zodat de eerste watchdowntik niet meteen grijpt.
    {
        let mut deadman = state
            .deadman
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        deadman.touch(Some(Utc::now()));
    }

    // --- Prijzen ---------------------------------------------------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            // Python `_mpc_loop` ververst prijzen elke 300 seconden.
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
            loop {
                // Werk eerst, wacht daarna: de eerste ophalron vindt direct
                // bij het starten plaats.
                let (config, store) = {
                    let core = state.core.read().await;
                    (core.config.clone(), state.store.clone())
                };
                let service = PriceService::new(&config);
                // Port van `refresh_prices`: een uur terug plus de volledige
                // planningshorizon (48 u) en drie uur marge.
                let start = floor_to(Utc::now(), QUARTER_MINUTES) - chrono::Duration::hours(1);
                let end = start + chrono::Duration::hours(51);
                match service.get_prices(start, end).await {
                    Ok(series) => {
                        if let Err(err) = store.save_prices(&series) {
                            tracing::warn!("prijzen opslaan mislukt: {err}");
                        }
                        let mut core = state.core.write().await;
                        core.prices = Some(series);
                    }
                    Err(err) => {
                        tracing::warn!("prijzen ophalen mislukt: {err}");
                        let warning = format!("Prijzen ophalen mislukt: {err}");
                        // Port van de fallback in `refresh_prices`: eerst de
                        // laatst opgeslagen reeks, anders een synthetische
                        // reeks op basis van het vaste importtarief.
                        let mut fallback = store.price_series(start, end).unwrap_or_else(|_| {
                            hems_core::domain::PriceSeries::new(
                                Vec::new(),
                                PriceSource::Manual,
                            )
                            .unwrap_or(hems_core::domain::PriceSeries {
                                slots: Vec::new(),
                                source: PriceSource::Manual,
                                generated_at: Utc::now(),
                                currency: "EUR".to_string(),
                                warnings: Vec::new(),
                            })
                        });
                        if fallback.slots.is_empty() {
                            let engine = hems_core::pricing::TariffEngine::new(&config);
                            let table = engine.tax_table(start);
                            let market = (config.tariffs.fixed_import_eur_kwh
                                / table.vat_factor()
                                - table.energy_tax_electricity_excl_vat())
                            .max(0.0);
                            let provider =
                                hems_core::pricing::providers::StaticProvider::new(market);
                            let prices = provider.fetch(start, end);
                            match engine.build(
                                &prices,
                                start,
                                end,
                                None,
                                Some(config.tariffs.price_source),
                            ) {
                                Ok(series) => fallback = series,
                                Err(error) => {
                                    tracing::warn!(
                                        "synthetische prijsfallback mislukt: {error}"
                                    );
                                }
                            }
                        }
                        let mut core = state.core.write().await;
                        core.warnings.push(warning);
                        if core.warnings.len() > 50 {
                            core.warnings.remove(0);
                        }
                        if !fallback.slots.is_empty() {
                            if let Err(error) = store.save_prices(&fallback) {
                                tracing::warn!("fallbackprijzen opslaan mislukt: {error}");
                            }
                            core.prices = Some(fallback);
                        }
                    }
                }
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }

    // --- Planner -----------------------------------------------------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut planner_was_off = false;
            // Wacht tot de adapter-lus metingen heeft geleverd (max ~5 s),
            // anders plant de eerste run op een leeg huis.
            for _ in 0..10 {
                let has_meter = state.core.read().await.house.meter.is_some();
                if has_meter {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {},
                    _ = shutdown_rx.recv() => return,
                }
            }
            loop {
                // Werk eerst, wacht daarna: de eerste solve vindt direct
                // plaats zodra er metingen zijn.
                let (config, prices, house_state, store) = {
                    let core = state.core.read().await;
                    (
                        core.config.clone(),
                        core.prices.clone(),
                        core.house.clone(),
                        state.store.clone(),
                    )
                };
                let guard_error = if config.optimizer.strategy == StrategyName::Off {
                    None
                } else {
                    planner_guard_error(&config)
                };
                if config.optimizer.strategy != StrategyName::Off && guard_error.is_none() {
                    planner_was_off = false;
                    let now = Utc::now();
                    let forecast = refresh_forecast(&state, &config, &house_state, now).await;
                    let home_model = ensure_home_model(&state.store, &config, now);
                    let planner = state.tasks.lock().await.step.planner.clone();
                    let mut input = build_optimization_input_with_planner(
                        &config,
                        &house_state,
                        prices.as_ref(),
                        forecast.as_ref(),
                        Some(state.store.as_ref()),
                        home_model.as_ref(),
                        now,
                        Some(&planner),
                    );
                    let tz = tz_or(&config.site.timezone);
                    {
                        let mut controller = state
                            .battery_target
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        controller.apply(
                            &config,
                            Some(store.as_ref()),
                            &house_state,
                            &mut input,
                            now,
                            tz,
                        );
                    }
                    tracing::debug!("planner: solve start ({} slots)", input.slots.len());
                    // De solver is CPU-gebonden: draai hem in een blocking
                    // task, anders blokkeert een lange solve een tokio-worker
                    // en raakt de HTTP-server in de war.
                    let mut plan = hems_optimizer::optimize_async(input.clone()).await;
                    {
                        let controller = state
                            .battery_target
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        controller.warn_target_shortfall(&mut plan, &input);
                    }
                    // Port van `validate_plan`: voeg onmogelijke of onveilige
                    // planslots toe aan de planwaarschuwingen.
                    let manifests = hems_adapters::setup::plugin_manifests();
                    let registry = hems_core::device_registry::DeviceRegistry::new(
                        &config, &manifests,
                    );
                    for issue in hems_core::plan_validation::validate_plan(
                        &plan,
                        &config,
                        None,
                        Some(&registry),
                    ) {
                        if !plan.warnings.contains(&issue) {
                            plan.warnings.push(issue);
                        }
                    }
                    tracing::debug!(
                        "planner: solve klaar (solver={}, slots={}, warnings={:?})",
                        plan.solver,
                        plan.slots.len(),
                        plan.warnings
                    );
                    tracing::debug!("planner: save_plan start");
                    let optimizer_status = hems_optimizer::OptimizerEngine.status(
                        &plan,
                        config.optimizer.interval_s,
                        config.optimizer.dry_run,
                    );
                    if let Err(err) = store.save_plan(&plan) {
                        tracing::warn!("plan opslaan mislukt: {err}");
                    }
                    tracing::debug!("planner: save_plan klaar");
                    let export_guard = battery_export_guard(&config);
                    let battery_warning = "Batterij niet in plan: besturing (SET_POWER) is niet beschikbaar of de batterij is offline.";
                    let battery_missing = config.battery.enabled && !input.params.battery_enabled;
                    if export_guard {
                        let message = "Batterij-export uitgeschakeld: er is geen belastingcorrectie voor netstroom in de batterij geconfigureerd.";
                        if !plan.warnings.iter().any(|item| item == message) {
                            plan.warnings.push(message.to_string());
                        }
                    }
                    if battery_missing && !plan.warnings.iter().any(|item| item == battery_warning) {
                        plan.warnings.push(battery_warning.to_string());
                    }
                    let mut core = state.core.write().await;
                    tracing::debug!("planner: core-write verkregen");
                    core.optimizer_status = optimizer_status;
                    if export_guard {
                        let message = "Batterij-export uitgeschakeld: er is geen belastingcorrectie voor netstroom in de batterij geconfigureerd.";
                        if !core.warnings.iter().any(|item| item == message) {
                            core.warnings.push(message.to_string());
                        }
                    }
                    if battery_missing {
                        if !core.warnings.iter().any(|item| item == battery_warning) {
                            core.warnings.push(battery_warning.to_string());
                        }
                    } else {
                        core.warnings.retain(|item| item != battery_warning);
                    }
                    if core.warnings.len() > 50 {
                        let excess = core.warnings.len() - 50;
                        core.warnings.drain(0..excess);
                    }
                    core.plan = Some(plan);
                    tracing::debug!("planner: plan vastgelegd in state");
                    drop(core);
                    // De dead-man bewaakt de MPC-cyclus; een geslaagde run
                    // (ook dry-run) houdt de besturing dus levend.
                    state
                        .deadman
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .touch(Some(Utc::now()));
                    state.plan_notify.notify_one();
                } else if let Some(error) = guard_error {
                    // Port van de vroege guards in `run_optimizer`: geen
                    // onvolledige of lege configuratie plannen.
                    planner_was_off = false;
                    let now = Utc::now();
                    let mut core = state.core.write().await;
                    core.optimizer_status = hems_core::domain::OptimizerStatus {
                        last_run: Some(now),
                        next_run: Some(
                            now + chrono::Duration::seconds(config.optimizer.interval_s),
                        ),
                        last_solve_ms: 0.0,
                        solver: String::new(),
                        feasible: false,
                        objective_eur: 0.0,
                        strategy: config.optimizer.strategy,
                        error: error.to_string(),
                        dry_run: config.optimizer.dry_run,
                    };
                } else {
                    if !planner_was_off {
                        // Port van `_enter_planner_off` (ook bij de start met
                        // planner uit): eenmalig elke asset naar zijn eindstand.
                        enter_planner_off(&state, &config).await;
                        planner_was_off = true;
                    } else {
                        // In OFF blijft de MPC-cyclus draaien voor de dead-man.
                        state
                            .deadman
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .touch(Some(Utc::now()));
                    }
                }
                // Python `_mpc_loop` herberekent de wachttijd elke ronde uit de
                // actuele configuratie; een gewijzigd interval geldt dus live.
                let wait = config.optimizer.interval_s.max(60) as u64;
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(wait)) => {},
                    _ = state.planner_notify.notified() => {},
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }

    // --- Adapter-lus (1s): lezen, huis bouwen, events, samples -------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            let mut sample_counter = 0u32;
            loop {
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = shutdown_rx.recv() => break,
                }
                let (mut config, tz, ev_status_reason) = {
                    let core = state.core.read().await;
                    (
                        core.config.clone(),
                        hems_core::timeutil::tz_or(&core.config.site.timezone),
                        core.ev_status_reason.clone(),
                    )
                };
                // Stekkerdetectie kan een ander voertuigprofiel actief maken.
                let effective_vehicle = state.effective_vehicle_id(&config);
                if !effective_vehicle.is_empty() {
                    config.ev.active_vehicle = effective_vehicle;
                }
                let (snapshot, battery_control, has_battery_controller) = {
                    let adapters = state.adapters.read().await;
                    let snapshot = adapters.read_all().await;
                    let battery_control = adapters.battery_control_status();
                    (
                        snapshot,
                        battery_control,
                        adapters.has_battery_controller(),
                    )
                };
                // Houd de laatst bekende status vast wanneer de Deye-state even
                // bezet is; wis hem pas als er geen Deye-adapter meer is.
                if battery_control.is_some() || !has_battery_controller {
                    if let Ok(mut cache) = state.battery_control.write() {
                        *cache = battery_control;
                    }
                }

                // Events naar het grootboek (EV-sessies e.d.).
                {
                    let events = state.adapters.read().await.drain_events();
                    if !events.is_empty() {
                        let mut recorder = state.recorder.lock().await;
                        for event in &events {
                            if let Err(err) = recorder.handle_event(&event.kind, &event.asset_id, event.ts, &event.data) {
                                tracing::warn!("adapterevent verwerken mislukt: {err}");
                            }
                        }
                    }
                }

                let vehicle_soc = state.vehicle_soc.state();
                let mut house_state = house::build_house(
                    &config,
                    snapshot.states.clone(),
                    snapshot.meter,
                    tz,
                    Some(&vehicle_soc),
                );
                if let Some(ev) = house_state.ev.as_mut() {
                    ev.status_reason = ev_status_reason;
                }

                // Meetmomenten vastleggen op het grootboek-interval.
                sample_counter += 1;
                let sample_interval = (config.ledger.sample_interval_s.max(5)) as u32;
                if sample_counter >= sample_interval {
                    sample_counter = 0;
                    if let Some(meter) = &house_state.meter {
                        if let Err(err) = state.store.add_meter_reading(meter) {
                            tracing::debug!("metermonster vastleggen: {err}");
                        }
                    }
                    if !house_state.assets.is_empty() {
                        if let Err(err) = state.store.add_asset_states(&house_state.assets) {
                            tracing::debug!("assetmonsters vastleggen: {err}");
                        }
                    }
                }

                // MQTT-cache (EV-onderdelen) sync bijwerken.
                {
                    let ev = house_state.ev.as_ref();
                    let status = match ev {
                        None => "geen laadpaal".to_string(),
                        Some(ev) if !ev.status_reason.is_empty() => ev.status_reason.clone(),
                        Some(ev) if ev.charging => "laden".to_string(),
                        Some(ev) if ev.connected => "verbonden".to_string(),
                        Some(_) => "vrij".to_string(),
                    };
                    let payload = json!({
                        "power_w": ev.map(|e| e.power_w.max(0.0)).unwrap_or(0.0),
                        "soc_pct": ev.and_then(|e| e.soc_pct),
                        "charging": ev.map(|e| e.charging).unwrap_or(false),
                        "connected": ev.map(|e| e.connected).unwrap_or(false),
                        "status": status,
                    });
                    if let Ok(mut cache) = state.mqtt_cache.write() {
                        *cache = payload;
                    }
                }

                // Markeer gecommitteerde commando's als `observed` zodra de
                // nieuwe huisstatus het gevraagde effect bevestigt.
                state.control_plane.observe_house(&house_state, Utc::now());
                flush_control_plane_events(&state).await;

                let mut core = state.core.write().await;
                core.adapter_health = snapshot.health.clone();
                core.adapters = snapshot
                    .health
                    .iter()
                    .map(|(key, value)| (key.clone(), json!(value)))
                    .collect();
                // Port van `_adapter_warnings`: alleen de laatste vijf
                // snapshotwaarschuwingen bewaren; een herstelde meting ruimt
                // oude meldingen op.
                core.snapshot_warnings = snapshot
                    .warnings
                    .iter()
                    .rev()
                    .take(5)
                    .rev()
                    .cloned()
                    .collect();
                core.house = house_state;
            }
        });
    }

    // --- Auto-SoC via Home Assistant (30s) ---------------------------------
    //
    // Port van `engine.py::_soc_loop`: lees de SoC van het actieve profiel en
    // detecteer via stekkerentiteiten welke auto daadwerkelijk is aangesloten.
    // Die auto wordt het actieve profiel (tot de gebruiker er weer een kiest).
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = shutdown_rx.recv() => break,
                }
                let config = { state.core.read().await.config.clone() };
                let current_id = state.effective_vehicle_id(&config);
                let current_profile = config.ev.profile(Some(&current_id)).cloned();
                state
                    .vehicle_soc
                    .refresh(&config, current_profile.as_ref(), false)
                    .await;
                let plugs = state.vehicle_soc.refresh_plugs(&config).await;
                if let Some((plugged, _)) = plugs.iter().find(|(_, on)| *on) {
                    if *plugged != current_id {
                        if let Ok(mut override_id) = state.active_vehicle_override.write() {
                            *override_id = Some(plugged.clone());
                        }
                        let profile = config.ev.profile(Some(plugged)).cloned();
                        state
                            .vehicle_soc
                            .refresh(&config, profile.as_ref(), true)
                            .await;
                    }
                }
            }
        });
    }

    // --- Veiligheid (1s) ----------------------------------------------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let initial_config = { state.core.read().await.config.clone() };
            let mut controller = SafetyController::new(initial_config.clone());
            let mut gate = CommandGate::new(initial_config.safety.write_throttle_s, 0.1, 120);
            let mut seen_generation =
                state.config_generation.load(std::sync::atomic::Ordering::Relaxed);
            loop {
                let now = Utc::now();
                let (config, meter, ev, plan, states) = {
                    let core = state.core.read().await;
                    (
                        core.config.clone(),
                        core.house.meter.clone(),
                        core.house.ev.clone(),
                        core.plan.clone(),
                        core.house.assets.clone(),
                    )
                };
                // Python `update_config` maakt de SafetyController en
                // CommandGate bij elke configuratiewijziging opnieuw aan. Ook
                // een gewijzigd safety-interval geldt daardoor direct.
                let generation =
                    state.config_generation.load(std::sync::atomic::Ordering::Relaxed);
                if generation != seen_generation {
                    controller = SafetyController::new(config.clone());
                    gate = CommandGate::new(config.safety.write_throttle_s, 0.1, 120);
                    seen_generation = generation;
                }
                let (status, commands) = controller.evaluate(
                    meter.as_ref(),
                    ev.as_ref(),
                    plan.as_ref(),
                    Some(&states),
                    Some(now),
                );
                // Commando's toepassen via de adapter-manager (safe mode blokkeert).
                for command in &commands {
                    if !gate.allow(
                        &command.asset_id,
                        command.action.as_str(),
                        command.value.unwrap_or(0.0),
                        now,
                        false,
                    ) {
                        continue;
                    }
                    let _ = dispatch_command(&state, command).await;
                }
                let mut core = state.core.write().await;
                let mut status = status;
                status.deadman_triggered = core.watchdog.triggered;
                core.safety_status = status;
                drop(core);
                // De aparte watchdoglus gebruikt dit tijdstip om een
                // vastgelopen veiligheidslus te detecteren.
                if let Ok(mut last) = state.last_safety_at.write() {
                    *last = Some(Utc::now());
                }
                let wait = config.safety.interval_s.max(0.5);
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs_f64(wait)) => {},
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }

    // --- Watchdog (5s): dead-man en stilstand van de veiligheidslus ----------
    //
    // Port van `_watchdog_loop`. De dead-man bewaakt de MPC-cyclus: de
    // planner toucht hem na elke geslaagde run, de OFF-tak en de
    // adapter-reload. Daarnaast mag de veiligheidslus zelf niet stilvallen.
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            let mut safe_applied = false;
            loop {
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = shutdown_rx.recv() => break,
                }
                let now = Utc::now();
                let (mut should_trigger, mut status) = {
                    let mut deadman = state
                        .deadman
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    deadman.check(Some(now))
                };
                let safety_limit = {
                    let core = state.core.read().await;
                    (core.config.safety.interval_s as f64 * 10.0).max(30.0)
                };
                let safety_age_s = state
                    .last_safety_at
                    .read()
                    .ok()
                    .and_then(|value| *value)
                    .map(|last| (now - last).num_milliseconds() as f64 / 1000.0);
                if let Some(age) = safety_age_s {
                    if age > safety_limit {
                        should_trigger = true;
                        status.ok = false;
                        status.triggered = true;
                        status.reason = format!("veiligheidslus {age:.0} s stil");
                    }
                }
                let trigger_now = should_trigger && !safe_applied;
                {
                    let mut core = state.core.write().await;
                    core.watchdog = status.clone();
                    core.safety_status.deadman_triggered = status.triggered;
                }
                if trigger_now {
                    safe_applied = true;
                    let config = { state.core.read().await.config.clone() };
                    {
                        let mut core = state.core.write().await;
                        core.plan = None;
                        let warning = "Dead-man geactiveerd: veilige standen toegepast.";
                        if !core.warnings.iter().any(|item| item == warning) {
                            core.warnings.push(warning.to_string());
                        }
                        if core.warnings.len() > 50 {
                            let excess = core.warnings.len() - 50;
                            core.warnings.drain(0..excess);
                        }
                    }
                    let reason = if status.reason.is_empty() {
                        "dead-man geactiveerd".to_string()
                    } else {
                        status.reason.clone()
                    };
                    tracing::error!("Dead-man geactiveerd; veilige standen worden toegepast: {reason}");
                    // Eerst de core-lock loslaten: de adapterlus neemt de
                    // locks in de omgekeerde volgorde.
                    let results = state
                        .adapters
                        .read()
                        .await
                        .safe_defaults(&config, true, None)
                        .await;
                    state.control_plane.record_emergency(&reason, &results);
                    flush_control_plane_events(&state).await;
                    for result in &results {
                        tracing::info!(
                            "dead-man {}: {} {}",
                            result.asset_id,
                            if result.applied { " toegepast" } else { "niet toegepast" },
                            result.message
                        );
                    }
                } else if !status.triggered && safe_applied {
                    safe_applied = false;
                }
            }
        });
    }

    // --- Planuitvoering (1s controle, dispatch per kwartier/planwijziging) ---
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            let mut last_dispatch_quarter: Option<DateTime<Utc>> = None;
            let mut last_plan_id: Option<String> = None;
            let mut force_dispatch = false;
            let mut interrupted = true;
            let mut dlb_was_active = false;
            let mut last_ev_key: Option<(bool, bool, bool, bool, String, i64)> = None;
            let mut guard_violation_since: Option<DateTime<Utc>> = None;
            let mut guard_violation_warned = false;
            loop {
                let notified = tokio::select! {
                    _ = interval.tick() => false,
                    // Direct opnieuw toepassen bij een nieuw plan of gewijzigde
                    // taak-overrides.
                    _ = state.plan_notify.notified() => true,
                    _ = shutdown_rx.recv() => break,
                };
                if notified {
                    force_dispatch = true;
                }
                let now = Utc::now();
                let quarter = quarter_floor(now);
                let (config, plan, states, safe_mode, house, ev_assist_active, safety) = {
                    let core = state.core.read().await;
                    (
                        core.config.clone(),
                        core.plan.clone(),
                        core.house.assets.clone(),
                        core.safe_mode,
                        core.house.clone(),
                        core.ev_assist_active,
                        core.safety_status.clone(),
                    )
                };
                // De CT-loop van de omvormer ziet alleen de netmeter en kan
                // een EV niet uitsluiten. Daarom bij een wijziging in de
                // EV-toestand of de EV-taak direct opnieuw dispatchen, ook
                // midden in een kwartier (zoals Python bij sessiestart/stop).
                let (ev_key, guard_violation) = {
                    let blocked = {
                        let engine = state.tasks.lock().await;
                        ev_support_blocked(Some(&engine.step.planner))
                    };
                    let connected = ev_can_charge(&house);
                    let charging = ev_is_charging(&house);
                    let house_limit = house_only_deficit_w(&house);
                    // Zolang de EV laadt en de CT-loop om die reden uit is
                    // (taak of kostenoptimalisatie), moet een huis-only
                    // setpoint het werkelijke huisverbruik blijven volgen.
                    // Anders blijft een setpoint van 0 W staan wanneer de
                    // EV-meter eerder bijwerkt dan de netmeter en de accu
                    // daarna onnodig op hold blijft. Alleen een wijziging in
                    // de huislast (in stappen van 100 W) forceert opnieuw
                    // dispatchen; in CT-modus regelt de omvormer zelf.
                    let cost_strategy = plan
                        .as_ref()
                        .map(|item| item.strategy == StrategyName::CostMinimization)
                        .unwrap_or(false);
                    let guard_load_bucket = if charging && connected && (blocked || cost_strategy) {
                        (house_limit / 100.0).round() as i64
                    } else {
                        0
                    };
                    let battery_discharge = house
                        .battery
                        .as_ref()
                        .map(|battery| (-battery.power_w).max(0.0))
                        .unwrap_or(0.0);
                    let violation = blocked
                        && connected
                        && charging
                        && battery_discharge > house_limit + 250.0;
                    (
                        (
                            connected,
                            charging,
                            blocked,
                            ev_assist_active,
                            config.ev.mode.clone(),
                            guard_load_bucket,
                        ),
                        violation,
                    )
                };
                if last_ev_key.as_ref() != Some(&ev_key) {
                    if last_ev_key.is_some() && plan.is_some() {
                        force_dispatch = true;
                    }
                    last_ev_key = Some(ev_key);
                }
                if guard_violation {
                    // De accu levert merkbaar meer dan het huis terwijl de
                    // taak EV-ondersteuning verbiedt. Forceer één keer een
                    // hersynchronisatie van de accu-opdracht en meld het als
                    // het aanhoudt, zodat een lokaal regelen Deye of een
                    // vastgelopen Remote Mode niet onopgemerkt blijft.
                    if guard_violation_since.is_none() {
                        guard_violation_since = Some(now);
                        if plan.is_some() {
                            force_dispatch = true;
                        }
                    }
                    let since = guard_violation_since.unwrap_or(now);
                    if !guard_violation_warned && (now - since).num_seconds() >= 10 {
                        guard_violation_warned = true;
                        let warning = "Let op: de accu ontlaadt nog steeds terwijl de taak 'accu mag auto niet ondersteunen' actief is. Controleer de Deye-besturing (battery_control) of herstart de add-on.";
                        let mut core = state.core.write().await;
                        if !core.warnings.iter().any(|item| item == warning) {
                            core.warnings.push(warning.to_string());
                            if core.warnings.len() > 50 {
                                core.warnings.remove(0);
                            }
                        }
                    }
                } else {
                    guard_violation_since = None;
                    guard_violation_warned = false;
                }
                if safety.dlb_active {
                    dlb_was_active = true;
                }
                if dlb_was_active && !safety.dlb_active {
                    dlb_was_active = false;
                    force_dispatch = true;
                }
                // Port van `_apply_slot`: tijdens noodafschakeling, dry-run en
                // met de planner uit wordt geen plan uitgevoerd. De tracking
                // wordt gewist zodat na herstel direct opnieuw wordt toegepast.
                if safe_mode
                    || config.optimizer.dry_run
                    || config.optimizer.strategy == StrategyName::Off
                    || safety.emergency_active
                {
                    last_dispatch_quarter = None;
                    last_plan_id = None;
                    force_dispatch = false;
                    interrupted = true;
                    continue;
                }
                let Some(plan) = plan else {
                    last_dispatch_quarter = None;
                    last_plan_id = None;
                    interrupted = true;
                    continue;
                };
                // Python `_slot_at`: het slot dat nu loopt, niet alleen een
                // slot dat exact op de kwartiergrens start.
                let Some(slot) = plan
                    .slots
                    .iter()
                    .find(|s| s.start <= now && now < s.end)
                else {
                    continue;
                };
                let new_plan = last_plan_id.as_deref() != Some(plan.plan_id.as_str());
                if !(force_dispatch
                    || interrupted
                    || new_plan
                    || last_dispatch_quarter != Some(quarter))
                {
                    continue;
                }
                force_dispatch = false;
                interrupted = false;
                last_dispatch_quarter = Some(quarter);
                last_plan_id = Some(plan.plan_id.clone());
                let now = Utc::now();
                let mut commands: Vec<ControlCommand> = Vec::new();

                let make = |asset_id: String,
                            action: CommandAction,
                            value: Option<f64>,
                            mode: &str,
                            reason: &str,
                            payload: serde_json::Map<String, Value>,
                            valid_until: Option<DateTime<Utc>>| {
                    ControlCommand {
                        asset_id,
                        action,
                        value,
                        mode: mode.to_string(),
                        payload,
                        source: ControlSource::Optimizer,
                        reason: reason.to_string(),
                        valid_until,
                        created_at: now,
                        command_id: String::new(),
                    }
                };

                // Taken: aangehouden accu-, warmtepomp- en EV-overrides.
                let (task_overrides, task_planner) = {
                    let engine = state.tasks.lock().await;
                    (engine.step.overrides.clone(), engine.step.planner.clone())
                };

                // Batterij: volg het planslot, tenzij de omvormer zelf regelt.
                // Net als Python alleen aansturen als de accu online is.
                let battery_online = house
                    .battery
                    .as_ref()
                    .map(|battery| battery.online)
                    .unwrap_or(false);
                if config.battery.enabled && battery_online {
                    let manual_assist = ev_assist_active
                        && config.ev.mode == "fast"
                        && !(ev_support_blocked(Some(&task_planner)) && ev_can_charge(&house))
                        && house
                            .ev
                            .as_ref()
                            .map(|ev| ev.connected && ev.power_w > 100.0)
                            .unwrap_or(false);
                    let (plan_value, plan_mode, plan_reason) = if manual_assist {
                        let ev_power = house.ev.as_ref().map(|ev| ev.power_w).unwrap_or(0.0);
                        let battery_max = house
                            .battery
                            .as_ref()
                            .map(|battery| battery.max_discharge_w)
                            .unwrap_or(0.0);
                        let assist = ev_power.min(config.battery.max_discharge_w).min(battery_max);
                        let value = if assist >= 100.0 {
                            -hems_core::domain::round_to(assist, 1)
                        } else {
                            0.0
                        };
                        (
                            value,
                            if value.abs() < 1.0 { "hold" } else { "setpoint" },
                            "EV handmatige boost: accu ondersteunt".to_string(),
                        )
                    } else {
                        match slot.battery_mode.as_str() {
                            "self_consumption" => (
                                0.0,
                                "self_consumption",
                                "plan: lokaal eigen verbruik".to_string(),
                            ),
                            "hold" => (0.0, "hold", "plan: accu hold".to_string()),
                            _ => {
                                let explicit_self_consumption =
                                    matches!(slot.reason, PlanReason::SelfConsumption)
                                        || (plan.strategy == StrategyName::SelfConsumption
                                            && matches!(slot.reason, PlanReason::Idle));
                                let local_self_consumption =
                                    config.battery.local_self_consumption
                                        && explicit_self_consumption
                                        && slot.grid_export_w <= 1.0
                                        && slot.curtail_w <= 1.0
                                        && slot.battery_charge_w <= 1.0
                                        && slot.battery_discharge_w <= 1.0
                                        && slot.ev_power_w <= 1.0;
                                if local_self_consumption {
                                    (
                                        0.0,
                                        "self_consumption",
                                        "MPC: lokaal eigen verbruik".to_string(),
                                    )
                                } else {
                                    (
                                        slot.battery_charge_w - slot.battery_discharge_w,
                                        "setpoint",
                                        "plan: accu-setpoint".to_string(),
                                    )
                                }
                            }
                        }
                    };
                    // Port van `_task_battery`: een taak kan de accu vasthouden,
                    // een setpoint opleggen of ontladen blokkeren.
                    let (mut value, mut mode, mut reason) = crate::tasks_runtime::task_battery(
                        plan_value,
                        plan_mode,
                        &plan_reason,
                        &task_overrides,
                    );
                    // Port van `_temp_blocks_charge`: laad niet als de
                    // accutemperatuur buiten het veilige bereik ligt.
                    let temp_blocks_charge = house
                        .battery
                        .as_ref()
                        .and_then(|battery| battery.temperature_c)
                        .map(|temperature| {
                            temperature <= config.battery.temp_charge_block_low_c
                                || temperature >= config.battery.temp_charge_block_high_c
                        })
                        .unwrap_or(false);
                    if value > 0.0 && temp_blocks_charge {
                        value = 0.0;
                        mode = "hold".to_string();
                        reason = "Accutemperatuur buiten veilig laadbereik".to_string();
                    }
                    // Taak- en EV-bewaking op de uitvoering. De CT-loop mag
                    // nooit (ongemerkt) de auto voeden:
                    // * bij een actieve taak "accu mag auto niet ondersteunen"
                    //   en een ladende EV wordt de CT-loop vervangen door een
                    //   huis-only setpoint (of hold); staat de auto alleen
                    //   aangesloten en laadt hij niet, dan mag de CT-loop het
                    //   huis wel voeden;
                    // * in kostenoptimalisatie wordt de CT-loop ook uitgezet
                    //   zodra de EV daadwerkelijk laadt, omdat het plan die
                    //   onvoorspelde last niet kent;
                    // * een (negatief) setpoint wordt bij een actieve EV-taak
                    //   begrensd tot het huisverbruik exclusief EV.
                    let ev_guard_applied = {
                        let house_limit = house_only_deficit_w(&house);
                        let battery_max_discharge = house
                            .battery
                            .as_ref()
                            .map(|battery| battery.max_discharge_w.max(0.0))
                            .unwrap_or(0.0)
                            .min(config.battery.max_discharge_w.max(0.0));
                        let (guarded_value, guarded_mode, guarded_reason, applied) =
                            ev_battery_guard(
                                value,
                                &mode,
                                &reason,
                                plan.strategy,
                                ev_support_blocked(Some(&task_planner)),
                                ev_can_charge(&house),
                                ev_is_charging(&house),
                                house_limit,
                                battery_max_discharge,
                                manual_assist,
                            );
                        value = guarded_value;
                        mode = guarded_mode;
                        reason = guarded_reason;
                        applied
                    };
                    let task_battery_override = task_overrides.battery_mode.is_some()
                        || task_overrides.battery_block_discharge;
                    let send = task_battery_override
                        || manual_assist
                        || ev_guard_applied
                        || mode == "self_consumption"
                        || mode == "hold"
                        || (mode == "setpoint" && value.abs() >= 5.0);
                    if send {
                        let grid_charge = config.battery.allow_grid_charge
                            && config.battery.grid_charge_tax_ack
                            && task_planner.battery_grid_charge != Some(false);
                        let mut payload = serde_json::Map::new();
                        payload.insert(
                            "allow_grid_charge".into(),
                            json!(if manual_assist {
                                config.battery.allow_grid_charge
                            } else {
                                grid_charge
                            }),
                        );
                        payload.insert(
                            "max_soc_pct".into(),
                            json!(config.battery.max_soc_pct),
                        );
                        if mode == "self_consumption" {
                            commands.push(make(
                                config.battery.asset_id.clone(),
                                CommandAction::SetPower,
                                Some(0.0),
                                "self_consumption",
                                &reason,
                                payload,
                                Some(slot.end),
                            ));
                        } else if mode == "hold" || value.abs() < 1.0 {
                            commands.push(make(
                                config.battery.asset_id.clone(),
                                CommandAction::SetPower,
                                Some(0.0),
                                "hold",
                                &reason,
                                payload,
                                Some(slot.end),
                            ));
                        } else {
                            let units = house::battery_units(&config, &states);
                            let targets = house::split_power(&config, &units, value, None);
                            if targets.is_empty() {
                                commands.push(make(
                                    config.battery.asset_id.clone(),
                                    CommandAction::SetPower,
                                    Some(hems_core::domain::round_to(value, 1)),
                                    "setpoint",
                                    &reason,
                                    payload,
                                    Some(slot.end),
                                ));
                            } else {
                                for (asset_id, watts) in targets {
                                    commands.push(make(
                                        asset_id,
                                        CommandAction::SetPower,
                                        Some(watts),
                                        "setpoint",
                                        &format!("{reason} (groep)"),
                                        payload.clone(),
                                        Some(slot.end),
                                    ));
                                }
                            }
                        }
                    }
                }

                // Warmtepomp: aan/uit volgens plan (alleen bestuurbare pomp).
                if config.heat_pump.enabled && hems_core::config::heat_pump_is_controllable(&config) {
                    if let Some(asset) = config.assets.iter().find(|a| a.id == config.heat_pump.asset_id) {
                        let hp_on = task_overrides.hp_on.unwrap_or(slot.hp_on);
                        if asset.capabilities.contains(&Capability::SetOnOff) {
                            let reason = crate::tasks_runtime::task_reason(
                                &task_overrides,
                                "plan: warmtepomp",
                                &["hp_on"],
                            );
                            commands.push(make(
                                asset.id.clone(),
                                CommandAction::SetOnOff,
                                Some(if hp_on { 1.0 } else { 0.0 }),
                                "setpoint",
                                &reason,
                                Default::default(),
                                Some(slot.end),
                            ));
                        } else if asset.capabilities.contains(&Capability::SgReady) {
                            let reason = crate::tasks_runtime::task_reason(
                                &task_overrides,
                                "plan: warmtepomp SG-Ready",
                                &["hp_on"],
                            );
                            commands.push(make(
                                asset.id.clone(),
                                CommandAction::SgReady,
                                // SG-Ready kent de standen 1..4 (1 = blokkeren,
                                // 2 = normaal); 0 is ongeldig.
                                Some(if hp_on { 2.0 } else { 1.0 }),
                                "setpoint",
                                &reason,
                                Default::default(),
                                Some(slot.end),
                            ));
                        }
                    }
                }

                // Port van `_apply_slot`: curtailing alleen sturen naar een
                // PV-omvormer die dit echt ondersteunt.
                if let Some(pv_asset) = config.assets.iter().find(|asset| {
                    asset.kind == hems_core::domain::AssetKind::PvInverter
                        && asset.capabilities.contains(&Capability::Curtail)
                }) {
                    let curtail_w = hems_core::domain::round_to(slot.curtail_w.max(0.0), 1);
                    commands.push(make(
                        pv_asset.id.clone(),
                        CommandAction::Curtail,
                        Some(curtail_w),
                        "setpoint",
                        if curtail_w > 0.0 {
                            "MPC curtailment"
                        } else {
                            "MPC curtailment opheffen"
                        },
                        Default::default(),
                        Some(slot.end),
                    ));
                }

                for command in &commands {
                    let _ = dispatch_command(&state, command).await;
                }
            }
        });
    }

    // --- Grootboek: intervallen afsluiten -----------------------------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut record_interval = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = record_interval.tick() => {
                        let config = { state.core.read().await.config.clone() };
                        let store = state.store.clone();
                        let mut recorder = LedgerRecorder::new(store.clone(), config.clone());
                        match recorder.finalize(Some(Utc::now())) {
                            Ok(written) if written > 0 => {
                                tracing::info!("{written} kwartierinterval(len) afgesloten");
                            }
                            Ok(_) => {}
                            Err(err) => tracing::warn!("intervallen afsluiten: {err}"),
                        }
                        // Port van `_refresh_active_sessions`: werk de kosten
                        // van lopende EV-sessies elke minuut bij, zodat de UI
                        // tijdens het laden al actuele bedragen toont.
                        match store.active_ev_sessions() {
                            Ok(sessions) => {
                                let costs = hems_ledger::ev_costs::EvCostService::new(
                                    &store, &config,
                                );
                                for session in sessions {
                                    if session.energy_kwh <= 0.0 {
                                        continue;
                                    }
                                    if let Err(err) =
                                        costs.finalize_session(&session.session_id)
                                    {
                                        tracing::warn!(
                                            "actieve EV-sessie {} bijwerken mislukt: {err}",
                                            session.session_id
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!("actieve EV-sessies lezen mislukt: {err}");
                            }
                        }
                    }
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }

    // --- MQTT-export ---------------------------------------------------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            // Ook wanneer MQTT bij de start uitstaat, blijft de statuspoller
            // draaien: MQTT kan later via PUT /api/config worden aangezet.
            let initial = { state.core.read().await.config.mqtt.clone() };
            {
                let mut status = state.mqtt_status.write().await;
                status.enabled = initial.enabled;
                status.broker = if initial.host.is_empty() {
                    String::new()
                } else {
                    format!("{}:{}", initial.host, initial.port)
                };
            }
            // Wacht tot de eerste huisstatus er is, dan de exporter starten.
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let (mqtt_config, version) = {
                let core = state.core.read().await;
                (core.config.mqtt.clone(), core.version.clone())
            };
            if mqtt_config.enabled && !mqtt_config.host.is_empty() {
                start_mqtt(&state, mqtt_config, version).await;
            }
            // Statuspoller tot shutdown.
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {},
                    _ = shutdown_rx.recv() => break,
                }
                let (connected, last_publish, last_error, present) = {
                    let exporter = state.mqtt_exporter.lock().await;
                    match exporter.as_ref() {
                        Some(exporter) => (
                            exporter.is_connected(),
                            exporter.last_publish(),
                            exporter.last_error(),
                            true,
                        ),
                        None => (false, None, String::new(), false),
                    }
                };
                let mut status = state.mqtt_status.write().await;
                status.connected = connected;
                if present {
                    if last_publish.is_some() {
                        status.last_publish = last_publish;
                    }
                    status.last_error = last_error;
                }
            }
        });
    }

    // --- Zero-export (config.battery.zero_export_interval_s, min. 1 s) ------
    //
    // Port van `_zero_export_loop`/`_zero_export_step`: corrigeer het
    // kwartiersetpoint op de werkelijke P1-meter, met een aparte per-fase-
    // regeling voor meerdere batterijen op verschillende fasen.
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut policy = crate::zero_export::BatteryZeroExportPolicy::new();
            let mut phase_last: BTreeMap<i64, f64> = BTreeMap::new();
            loop {
                let (config, house, plan, safety, safe_mode, manual) = {
                    let core = state.core.read().await;
                    (
                        core.config.clone(),
                        core.house.clone(),
                        core.plan.clone(),
                        core.safety_status.clone(),
                        core.safe_mode,
                        core.manual_battery_mode.clone(),
                    )
                };
                let ev_blocked = {
                    let engine = state.tasks.lock().await;
                    ev_support_blocked(Some(&engine.step.planner))
                };
                let ev_can = ev_can_charge(&house);
                let cfg = &config.battery;
                let interval_s = cfg.zero_export_interval_s.max(1.0);
                let now = Utc::now();
                let applicable = crate::zero_export::applicable(&config);
                let asset_ok = config
                    .asset(&cfg.asset_id)
                    .map(|asset| asset.capabilities.contains(&Capability::SetPower))
                    .unwrap_or(false);
                let can_run = applicable
                    && asset_ok
                    && !config.optimizer.dry_run
                    && !safe_mode
                    && manual == "auto"
                    && !safety.dlb_active
                    && !safety.emergency_active
                    && !(ev_blocked && ev_can);
                if can_run {
                    let battery = house.battery.as_ref();
                    let meter = house.meter.as_ref();
                    let slot = plan.as_ref().and_then(|plan| {
                        plan.slots
                            .iter()
                            .find(|slot| slot.start <= now && now < slot.end)
                    });
                    if let (Some(battery), Some(meter), Some(slot)) = (battery, meter, slot) {
                        if slot.battery_mode == "self_consumption" {
                            // De omvormer regelt dit slot lokaal; de generieke
                            // zero-exportregeling mag daar niet doorheen sturen.
                            policy.reset();
                        } else if battery.online {
                            let plan_power_w =
                                slot.battery_charge_w - slot.battery_discharge_w;
                            let units = house::battery_units(&config, &house.assets);
                            let handled = if cfg.zero_export_per_phase
                                && units.len() > 1
                                && meter.phases > 1
                                && slot.grid_export_w <= 50.0
                                && slot.battery_charge_w <= 50.0
                            {
                                zero_export_phase_step(
                                    &state,
                                    &config,
                                    &house,
                                    plan_power_w,
                                    &mut phase_last,
                                )
                                .await
                            } else {
                                false
                            };
                            if !handled {
                                let decision =
                                    policy.decide(crate::zero_export::ZeroExportInput {
                                        enabled: true,
                                        net_power_w: meter.net_power_w(),
                                        plan_power_w,
                                        soc_pct: battery.soc_pct,
                                        reserve_pct: cfg.reserve_soc_pct,
                                        min_soc_pct: cfg.min_soc_pct,
                                        max_soc_pct: cfg.max_soc_pct,
                                        max_charge_w: cfg.max_charge_w,
                                        max_discharge_w: cfg.max_discharge_w,
                                        deadband_w: cfg.zero_export_deadband_w,
                                        gain: cfg.zero_export_gain,
                                        export_planned: slot.grid_export_w > 50.0,
                                        charge_planned: slot.battery_charge_w > 50.0,
                                    });
                                if let Some(decision) = decision {
                                    let valid_until = now
                                        + chrono::Duration::seconds(
                                            (3.0 * cfg.zero_export_interval_s).max(10.0) as i64,
                                        );
                                    let command = ControlCommand {
                                        asset_id: cfg.asset_id.clone(),
                                        action: CommandAction::SetPower,
                                        value: Some(hems_core::domain::round_to(
                                            decision.power_w,
                                            1,
                                        )),
                                        mode: "setpoint".to_string(),
                                        payload: Default::default(),
                                        source: ControlSource::Optimizer,
                                        reason: format!("Zero-export: {}", decision.reason),
                                        valid_until: Some(valid_until),
                                        created_at: now,
                                        command_id: String::new(),
                                    };
                                    let result = dispatch_command(&state, &command).await;
                                    if !result.ok {
                                        // Python liet de policy na een mislukking
                                        // staan; dan bleef dezelfde opdracht
                                        // vastzitten. Reset zodat de volgende
                                        // ronde het opnieuw probeert.
                                        policy.reset();
                                        let mut core = state.core.write().await;
                                        let warning = format!(
                                            "Zero-exportcommando mislukt: {}",
                                            result.message
                                        );
                                        if !core.warnings.iter().any(|item| item == &warning) {
                                            core.warnings.push(warning);
                                        }
                                        if core.warnings.len() > 50 {
                                            core.warnings.remove(0);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs_f64(interval_s)) => {},
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }

    // --- Achtergronddiscovery (300s) ----------------------------------------
    //
    // Port van `_discovery_loop`: nooit automatisch een meter koppelen; de
    // UI toont de resultaten en de gebruiker bevestigt.
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                let result = crate::discovery::scan(None).await;
                if let Some(error) = result.get("error").and_then(Value::as_str) {
                    if !error.is_empty() {
                        tracing::debug!("achtergronddiscovery: {error}");
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(300)) => {},
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }

    // --- EV-regellus (config.ev.control_interval_s, min. 2 s) --------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut controller = crate::ev::EvController::new();
            loop {
                let started = std::time::Instant::now();
                let (enabled, safe_mode, interval) = {
                    let core = state.core.read().await;
                    (
                        core.config.ev.enabled,
                        core.safe_mode,
                        core.config.ev.control_interval_s.max(2.0),
                    )
                };
                if enabled && !safe_mode {
                    controller.tick(&state).await;
                }
                let elapsed = started.elapsed().as_secs_f64();
                let wait = (interval - elapsed).max(0.5);
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs_f64(wait)) => {},
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }

    // --- Handmatige batterijmodus (5s): laden/ontladen op maximaal vermogen ---
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = shutdown_rx.recv() => break,
                }
                let (config, mode, safe_mode, battery, dlb_active) = {
                    let core = state.core.read().await;
                    (
                        core.config.clone(),
                        core.manual_battery_mode.clone(),
                        core.safe_mode,
                        core.house.battery.clone(),
                        core.safety_status.dlb_active,
                    )
                };
                if mode == "auto" || safe_mode || config.optimizer.dry_run || !config.battery.enabled {
                    continue;
                }
                if dlb_active {
                    continue;
                }
                let Some(battery) = battery else { continue };
                if !battery.online {
                    continue;
                }
                let temp_blocks_charge = battery
                    .temperature_c
                    .map(|temperature| {
                        temperature <= config.battery.temp_charge_block_low_c
                            || temperature >= config.battery.temp_charge_block_high_c
                    })
                    .unwrap_or(false);
                if mode == "charge" && temp_blocks_charge {
                    let mut core = state.core.write().await;
                    core.manual_battery_mode = "auto".to_string();
                    core.warnings.push(
                        "Handmatig laden gestopt: accutemperatuur buiten veilig laadbereik."
                            .to_string(),
                    );
                    if core.warnings.len() > 50 {
                        core.warnings.remove(0);
                    }
                    continue;
                }
                let soc = battery.soc_pct;
                let stop_reason = if mode == "charge" && soc >= config.battery.max_soc_pct - 0.5 {
                    Some("Handmatig laden gestopt: max. SOC bereikt.")
                } else if mode == "discharge"
                    && soc <= config.battery.reserve_soc_pct.max(config.battery.min_soc_pct) + 0.5
                {
                    Some("Handmatig ontladen gestopt: reserve-SOC bereikt.")
                } else {
                    None
                };
                if let Some(reason) = stop_reason {
                    let mut core = state.core.write().await;
                    core.manual_battery_mode = "auto".to_string();
                    core.warnings.push(reason.to_string());
                    if core.warnings.len() > 50 {
                        core.warnings.remove(0);
                    }
                    continue;
                }
                let target = if mode == "charge" {
                    config.battery.max_charge_w
                } else {
                    -config.battery.max_discharge_w
                };
                let now = Utc::now();
                let mut payload = serde_json::Map::new();
                payload.insert("allow_grid_charge".into(), json!(mode == "charge"));
                let command = ControlCommand {
                    asset_id: config.battery.asset_id.clone(),
                    action: CommandAction::SetPower,
                    value: Some(hems_core::domain::round_to(target, 1)),
                    mode: "setpoint".into(),
                    payload,
                    source: ControlSource::User,
                    reason: if mode == "charge" {
                        "Handmatig laden".into()
                    } else {
                        "Handmatig ontladen".into()
                    },
                    valid_until: Some(now + chrono::Duration::seconds(15)),
                    created_at: now,
                    command_id: String::new(),
                };
                let _ = dispatch_command(&state, &command).await;
            }
        });
    }

    // --- Taken -------------------------------------------------------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                let (config, house, plan, prices, safety) = {
                    let core = state.core.read().await;
                    (
                        core.config.clone(),
                        core.house.clone(),
                        core.plan.clone(),
                        core.prices.clone(),
                        core.safety_status.clone(),
                    )
                };
                let now = Utc::now();
                let (tick, overrides_status, planner_status) = {
                    let mut engine = state.tasks.lock().await;
                    let tick =
                        engine.tick(&config, &house, plan.as_ref(), prices.as_ref(), &safety, now);
                    let status = engine.status(&config);
                    (
                        tick,
                        status["overrides"].clone(),
                        status["planner"].clone(),
                    )
                };
                // Port van `_apply_tasks_tick`: bij dry-run worden taken wel
                // geëvalueerd, maar niets toegepast (ook geen meldingen).
                if !config.optimizer.dry_run {
                    for event in &tick.step.events {
                        if let Err(err) =
                            crate::tasks_runtime::apply_task_event(&state, event).await
                        {
                            crate::tasks_runtime::record_task_error(
                                &state,
                                &event.task_id,
                                &event.task_name,
                                &err,
                            )
                            .await;
                        }
                    }
                    if tick.overrides_changed {
                        let _ = state
                            .store
                            .audit("tasks", "overrides", Some(&overrides_status));
                        if plan.is_some() {
                            // Laat de planuitvoering direct opnieuw toepassen.
                            state.plan_notify.notify_one();
                        }
                    }
                    if config.optimizer.strategy == StrategyName::Off {
                        let warnings = crate::tasks_runtime::apply_task_overrides_without_plan(
                            &state,
                            &tick.step.overrides,
                            config.tasks.interval_s,
                            Utc::now(),
                        )
                        .await;
                        crate::tasks_runtime::add_warnings(&state, warnings).await;
                    }
                    if tick.planner_changed {
                        let _ = state
                            .store
                            .audit("tasks", "planner", Some(&planner_status));
                        state.planner_notify.notify_one();
                    }
                    // Ook tijdens een veiligheidsnoodfase mogen taken stekkers
                    // en de warmtepomp schakelen.
                    let warnings = crate::tasks_runtime::apply_plug_holds(
                        &state,
                        &config,
                        &house,
                        &tick.step.overrides,
                        Utc::now(),
                    )
                    .await;
                    crate::tasks_runtime::add_warnings(&state, warnings).await;
                }
                let interval = config.tasks.interval_s.max(1.0);
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs_f64(interval)) => {},
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }

    // --- Rendementkalibratie (kort na start, daarna dagelijks) --------------
    //
    // De kalibratie leert laad-/ontlaadhelling en accu-interne round-trip uit
    // de historische batterijmonsters en werkt de rendementsvelden bij. De
    // eerste run volgt kort na de start, zodat een update niet pas na 24 uur
    // effect heeft.
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(20)) => {},
                _ = shutdown_rx.recv() => return,
            }
            loop {
                let enabled = {
                    let core = state.core.read().await;
                    core.config.battery.efficiency_calibration_enabled
                };
                if enabled {
                    if let Err(error) =
                        crate::battery_efficiency::run_calibration(&state, "auto").await
                    {
                        tracing::warn!("batterijrendement kalibreren mislukt: {error}");
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)) => {},
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }
}

/// Start (of herstart) de MQTT-exporter met de gegeven configuratie.
pub async fn start_mqtt(state: &Arc<AppState>, mqtt_config: hems_core::config::MqttConfig, version: String) {
    // Oude exporter stoppen. Bewaar de laatst bekende publicatie/fout, net
    // zoals Python's status die na een herstart of uitschakelen laat staan.
    let (previous_publish, previous_error) = {
        let mut exporter = state.mqtt_exporter.lock().await;
        let mut previous_publish = None;
        let mut previous_error = String::new();
        if let Some(old) = exporter.as_mut() {
            previous_publish = old.last_publish();
            previous_error = old.last_error();
            old.stop();
        }
        *exporter = None;
        (previous_publish, previous_error)
    };
    let broker = if mqtt_config.host.is_empty() {
        String::new()
    } else {
        format!("{}:{}", mqtt_config.host, mqtt_config.port)
    };
    if !mqtt_config.enabled {
        let mut status = state.mqtt_status.write().await;
        status.enabled = false;
        status.connected = false;
        status.broker = broker;
        status.last_publish = previous_publish;
        status.last_error = previous_error;
        return;
    }
    if mqtt_config.host.is_empty() {
        let mut status = state.mqtt_status.write().await;
        status.enabled = true;
        status.connected = false;
        status.broker = String::new();
        status.last_publish = previous_publish;
        status.last_error = "MQTT-host is niet ingesteld".to_string();
        tracing::warn!("{}", status.last_error);
        return;
    }
    let store = state.store.clone();
    let cache = state.mqtt_cache.clone();
    let (ev_asset_id, ev_asset_name, tz) = {
        let core = state.core.read().await;
        let ev_asset_id = core.config.ev.asset_id.clone();
        let ev_asset_name = core
            .config
            .asset(&ev_asset_id)
            .map(|asset| asset.name.trim().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "EV-laadpaal".to_string());
        let tz = tz_or(&core.config.site.timezone);
        (ev_asset_id, ev_asset_name, tz)
    };
    let payload_fn: Arc<dyn Fn() -> Value + Send + Sync> = Arc::new(move || {
        let mut payload = json!({
            "power_w": 0.0,
            "charging": false,
            "connected": false,
            "soc_pct": null,
            "status": "geen laadpaal",
        });
        if let Ok(cache) = cache.read() {
            if let Some(object) = cache.as_object() {
                for (key, value) in object {
                    payload[key] = value.clone();
                }
            }
        }
        let now = Utc::now();
        let total = store.ev_energy_total_kwh().unwrap_or(0.0);
        payload["energy_total_kwh"] = json!(total);
        let (today_start, _) =
            hems_core::timeutil::local_day_bounds(now.with_timezone(&tz).date_naive(), tz);
        let today_ev: f64 = store
            .energy_intervals(today_start, now)
            .unwrap_or_default()
            .iter()
            .filter_map(|interval| interval.get("ev_kwh").and_then(|value| value.as_f64()))
            .sum();
        payload["energy_today_kwh"] = json!(today_ev);
        // Python gebruikt de meest recente sessie (ook een afgeronde), niet
        // alleen een lopende sessie; zonder sessie zijn de waarden 0.0.
        let session = store
            .recent_ev_sessions(1)
            .ok()
            .and_then(|mut sessions| sessions.pop());
        payload["session_energy_kwh"] =
            json!(session.as_ref().map(|session| session.energy_kwh).unwrap_or(0.0));
        payload["session_cost_eur"] =
            json!(session.as_ref().map(|session| session.cost.total_eur).unwrap_or(0.0));
        payload
    });
    let mut exporter = crate::mqtt::MqttExporter::new(
        mqtt_config.clone(),
        payload_fn,
        &ev_asset_id,
        &ev_asset_name,
        &version,
    );
    match exporter.start() {
        Ok(()) => {
            tracing::info!(
                "MQTT-export gestart naar {broker} (tls={})",
                mqtt_config.tls
            );
            let mut status = state.mqtt_status.write().await;
            status.enabled = true;
            status.connected = false;
            status.broker = broker;
            status.last_publish = previous_publish;
            status.last_error = String::new();
            drop(status);
            *state.mqtt_exporter.lock().await = Some(exporter);
        }
        Err(error) => {
            let mut status = state.mqtt_status.write().await;
            status.enabled = true;
            status.connected = false;
            status.broker = broker;
            status.last_publish = previous_publish;
            status.last_error = error.clone();
            tracing::warn!("MQTT-export kon niet starten: {error}");
        }
    }
}

/// Port van `_safe_defaults_for_restart`: veilige stand bij een nette
/// herstart, update of adapter-reload. In `fast`-modus wordt een lopende
/// EV-sessie op minimumstroom gehouden in plaats van gestopt.
pub async fn safe_defaults_for_restart(
    state: &Arc<AppState>,
    config: &HemsConfig,
) -> Vec<CommandResult> {
    let ev = state.core.read().await.house.ev.clone();
    let (include_ev, ev_current) = if config.ev.mode == "fast" {
        let charging = ev
            .as_ref()
            .map(|ev| ev.connected && ev.charging && ev.current_a > 0.1)
            .unwrap_or(false);
        if charging {
            (true, Some(config.ev.min_current_a))
        } else {
            (false, None)
        }
    } else {
        (true, None)
    };
    state
        .adapters
        .read()
        .await
        .safe_defaults(config, include_ev, ev_current)
        .await
}

/// Vervang alle adapters door de configuratie van `new_config` (live reload).
pub async fn reload_adapters(state: &Arc<AppState>, new_config: &HemsConfig) -> Vec<String> {
    // Python `_safe_defaults_for_restart` vóór de reload: laat schrijfbare
    // assets niet op een oud setpoint achter.
    let results = safe_defaults_for_restart(state, new_config).await;
    for result in &results {
        if !result.applied {
            tracing::warn!(
                "veilige stand vóór adapterreload {}: {}",
                result.asset_id,
                result.message
            );
        }
    }
    let mut manager = AdapterManager::build(new_config);
    let safe_mode = state.core.read().await.safe_mode;
    manager.set_safe_mode(safe_mode);
    // Python bouwt de nieuwe set, stopt de oude en start daarna de nieuwe.
    // Zo vervangen nieuwe verbindingen niet eerst de oude.
    let errors = {
        let mut adapters = state.adapters.write().await;
        adapters.stop_all().await;
        *adapters = manager;
        adapters.start_all().await
    };
    state
        .deadman
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .touch(Some(Utc::now()));
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use hems_core::domain::HouseState;
    use hems_ledger::allocation::IntervalFlows;
    use hems_ledger::Database;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn mem_store() -> LedgerStore {
        LedgerStore::new(Arc::new(Database::open("sqlite:///:memory:").unwrap()))
    }

    fn save_interval(store: &LedgerStore, start: DateTime<Utc>, baseload_kwh: f64, solar_kwh: f64) {
        let flows = IntervalFlows {
            start,
            end: start + chrono::Duration::minutes(15),
            grid_import_kwh: 0.0,
            grid_export_kwh: 0.0,
            solar_kwh,
            battery_charge_kwh: 0.0,
            battery_discharge_kwh: 0.0,
            ev_kwh: 0.0,
            heat_pump_kwh: 0.0,
            baseload_kwh,
            cost_eur: 0.0,
            loads: BTreeMap::new(),
            import_price_eur_kwh: 0.0,
            export_price_eur_kwh: 0.0,
        };
        store
            .save_energy_interval(&flows, &json!({}), None, &[])
            .unwrap();
    }

    fn utc_config() -> HemsConfig {
        let mut config = HemsConfig::default();
        config.site.timezone = "UTC".to_string();
        config
    }

    fn model_with_profiles(baseload_w: f64, pv_w: f64, coverage: f64) -> HomeModel {
        HomeModel {
            version: 1,
            trained_at: Utc.with_ymd_and_hms(2027, 1, 5, 0, 0, 0).unwrap(),
            sample_days: 7,
            sample_intervals: 672,
            coverage: 1.0,
            confidence: 1.0,
            mae_w: None,
            status: "ready".to_string(),
            baseload_profile_w: vec![baseload_w; hems_core::home_model::PROFILE_BINS],
            pv_profile_w: vec![pv_w; hems_core::home_model::PROFILE_BINS],
            pv_coverage: coverage,
            pv_mae_w: None,
            pv_peak_w: pv_w,
            ev_session_count: 0,
            ev_energy_kwh_median: None,
            ev_arrival_hour_median: None,
            ev_departure_hour_median: None,
            ev_confidence: 0.0,
            notes: Vec::new(),
        }
    }

    #[test]
    fn persisted_pv_uses_yesterdays_shape_per_quarter() {
        let store = mem_store();
        let config = utc_config();
        let yesterday = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
        save_interval(&store, yesterday, 0.5, 2.0);
        let today = Utc.with_ymd_and_hms(2027, 1, 2, 12, 0, 0).unwrap();
        let slots: Vec<TimeSlot> = (0..2)
            .map(|index| {
                TimeSlot::new(
                    today + chrono::Duration::minutes(15 * index),
                    today + chrono::Duration::minutes(15 * (index + 1)),
                )
                .unwrap()
            })
            .collect();
        let pv = persisted_pv_w(Some(&store), &config, &slots);
        assert_eq!(pv.len(), 2);
        // 2,0 kWh in een kwartier = 8000 W; 12:15 heeft geen data.
        assert!((pv[0] - 8000.0).abs() < 1e-9);
        assert_eq!(pv[1], 0.0);
        assert_eq!(persisted_pv_w(None, &config, &slots), vec![0.0, 0.0]);
    }

    #[test]
    fn historical_baseload_falls_back_to_two_week_average() {
        let store = mem_store();
        let config = utc_config();
        let now = Utc.with_ymd_and_hms(2027, 1, 5, 12, 0, 0).unwrap();
        save_interval(&store, now - chrono::Duration::days(1), 1.0, 0.0);
        let slots: Vec<TimeSlot> = (0..2)
            .map(|index| {
                TimeSlot::new(
                    now + chrono::Duration::minutes(15 * index),
                    now + chrono::Duration::minutes(15 * (index + 1)),
                )
                .unwrap()
            })
            .collect();
        let baseload = historical_baseload_w(Some(&store), &config, None, &slots, now);
        assert!((baseload[0] - 4000.0).abs() < 1e-9);
        // 12:15 is niet gemeten → vast huishoudprofiel.
        let expected = default_profile_w(12, 15, false);
        assert!((baseload[1] - expected).abs() < 1e-9);
    }

    #[test]
    fn planner_uses_learned_profiles_and_measured_first_slot() {
        let mut config = utc_config();
        config.optimizer.use_learned_pv_profile = true;
        let now = Utc.with_ymd_and_hms(2027, 1, 5, 12, 0, 0).unwrap();
        let model = model_with_profiles(500.0, 3000.0, 0.9);
        let mut house = HouseState::default();
        house.now = now;
        house.pv_power_w = 1234.0;
        house.baseload_w = 250.0;
        let input = build_optimization_input(
            &config,
            &house,
            None,
            None,
            None,
            Some(&model),
            now,
        );
        assert_eq!(input.slots.len(), 96);
        assert_eq!(input.pv_w.len(), 96);
        assert_eq!(input.baseload_w.len(), 96);
        assert_eq!(input.pv_w[0], 1234.0);
        assert_eq!(input.baseload_w[0], 250.0);
        for index in 1..input.slots.len() {
            assert_eq!(input.pv_w[index], 3000.0);
            assert_eq!(input.baseload_w[index], 500.0);
        }

        // Zonder de leerprofiel-vlag en zonder persistence-data: 0 W.
        let mut config_no_learn = config.clone();
        config_no_learn.optimizer.use_learned_pv_profile = false;
        let input = build_optimization_input(
            &config_no_learn,
            &house,
            None,
            None,
            None,
            Some(&model),
            now,
        );
        assert_eq!(input.pv_w[0], 1234.0);
        assert_eq!(input.pv_w[1], 0.0);
        assert_eq!(input.baseload_w[1], 500.0);

        // Te lage PV-dekking → niet als geleerd profiel gebruiken.
        let low_coverage = model_with_profiles(500.0, 3000.0, 0.4);
        let input = build_optimization_input(
            &config,
            &house,
            None,
            None,
            None,
            Some(&low_coverage),
            now,
        );
        assert_eq!(input.pv_w[1], 0.0);
    }

    #[test]
    fn measured_zero_baseload_keeps_profile_value() {
        let mut config = utc_config();
        config.optimizer.use_learned_pv_profile = true;
        let now = Utc.with_ymd_and_hms(2027, 1, 5, 12, 0, 0).unwrap();
        let model = model_with_profiles(500.0, 3000.0, 0.9);
        let house = HouseState::default();
        let input = build_optimization_input(
            &config,
            &house,
            None,
            None,
            None,
            Some(&model),
            now,
        );
        assert_eq!(input.baseload_w[0], 500.0);
        assert_eq!(input.pv_w[0], 0.0);
    }

    #[test]
    fn ensure_home_model_trains_and_persists_when_missing() {
        let store = mem_store();
        let config = utc_config();
        let now = Utc.with_ymd_and_hms(2027, 1, 5, 12, 0, 0).unwrap();
        assert!(hems_ledger::home_model::load_home_model(&store).is_none());
        let model = ensure_home_model(&store, &config, now).expect("getraind model");
        assert_eq!(model.status, "insufficient");
        assert_eq!(model.sample_intervals, 0);
        let stored = hems_ledger::home_model::load_home_model(&store).expect("opgeslagen model");
        assert_eq!(stored.trained_at, now);
        // Binnen 24 uur niet opnieuw trainen: hetzelfde tijdstempel blijft.
        let again = ensure_home_model(&store, &config, now + chrono::Duration::hours(1)).unwrap();
        assert_eq!(again.trained_at, now);
    }

    #[test]
    fn planner_intents_are_applied_to_optimization_params() {
        let mut config = utc_config();
        config.battery.allow_grid_charge = true;
        config.battery.grid_charge_tax_ack = true;
        config.battery.max_charge_price_eur_kwh = 0.25;
        let house = HouseState::default();
        let now = Utc.with_ymd_and_hms(2027, 1, 5, 12, 0, 0).unwrap();

        let mut intents = PlannerIntents::default();
        intents.battery_grid_charge = Some(false);
        intents.battery_max_charge_price_eur_kwh = Some(0.15);
        intents.battery_reserve_pct = Some(70.0);
        intents.battery_reserve_until = Some(Utc.with_ymd_and_hms(2027, 1, 5, 18, 0, 0).unwrap());
        intents.ev_battery_support = Some(false);
        let input = build_optimization_input_with_planner(
            &config,
            &house,
            None,
            None,
            None,
            None,
            now,
            Some(&intents),
        );
        assert!(!input.params.battery_allow_grid_charge);
        assert_eq!(input.params.battery_max_charge_price_eur_kwh, 0.15);
        assert_eq!(input.params.battery_reserve_until_pct, 70.0);
        assert_eq!(
            input.params.battery_reserve_until,
            Some(Utc.with_ymd_and_hms(2027, 1, 5, 18, 0, 0).unwrap())
        );
        assert!(!input.params.ev_allow_battery_support);

        // Een hogere taakprijs verlaagt de configuratieprijs niet.
        let mut higher = PlannerIntents::default();
        higher.battery_max_charge_price_eur_kwh = Some(0.40);
        let input = build_optimization_input_with_planner(
            &config,
            &house,
            None,
            None,
            None,
            None,
            now,
            Some(&higher),
        );
        assert_eq!(input.params.battery_max_charge_price_eur_kwh, 0.25);
        assert!(input.params.battery_allow_grid_charge);
        assert!(input.params.ev_allow_battery_support);
        assert_eq!(input.params.battery_reserve_until_pct, 0.0);

        // Zonder taakprijs en met configuratieprijs 0 geldt de taakprijs.
        config.battery.max_charge_price_eur_kwh = 0.0;
        let input = build_optimization_input_with_planner(
            &config,
            &house,
            None,
            None,
            None,
            None,
            now,
            Some(&higher),
        );
        assert_eq!(input.params.battery_max_charge_price_eur_kwh, 0.40);

        // Zonder planner-intents blijft de configuratie leidend.
        let input = build_optimization_input(&config, &house, None, None, None, None, now);
        assert!(input.params.battery_allow_grid_charge);
        assert_eq!(input.params.battery_max_charge_price_eur_kwh, 0.0);
        assert!(input.params.ev_allow_battery_support);
    }

    #[test]
    fn planner_ev_params_follow_house_ev_and_active_profile() {
        let mut config = utc_config();
        config.assets = vec![serde_json::from_value(json!({
            "id": "ev_charger",
            "name": "EV",
            "kind": "ev_charger",
            "adapter": "simulator",
            "capabilities": ["measure_power", "set_current"]
        }))
        .unwrap()];
        let now = Utc.with_ymd_and_hms(2027, 1, 5, 12, 0, 0).unwrap();
        let mut house = HouseState::default();

        // Zonder EV-toestand plant de planner geen EV (net als Python).
        let input = build_optimization_input(&config, &house, None, None, None, None, now);
        assert!(!input.params.ev_enabled);
        assert_eq!(input.params.ev_target_soc_pct, 80.0);
        assert_eq!(input.params.ev_minimum_soc_pct, 0.0);
        assert_eq!(input.params.ev_battery_capacity_kwh, 60.0);

        // Een aangesloten EV in slimme modus met SET_CURRENT levert de
        // werkelijke EV-toestand aan de planner, inclusief het effectieve
        // voertuigprofiel (doel 90%, minimum 10%, 75 kWh, zachte deadline).
        let ev: hems_core::domain::EvState = serde_json::from_value(json!({
            "asset_id": "ev_charger",
            "connected": true,
            "soc_pct": 50.0,
            "target_soc_pct": 90.0,
            "minimum_soc_pct": 10.0,
            "battery_capacity_kwh": 75.0,
            "departure": "2027-01-06T06:30:00Z",
            "deadline_hard": false
        }))
        .unwrap();
        house.ev = Some(ev);
        let input = build_optimization_input(&config, &house, None, None, None, None, now);
        assert!(input.params.ev_enabled);
        assert_eq!(input.params.ev_target_soc_pct, 90.0);
        assert_eq!(input.params.ev_minimum_soc_pct, 10.0);
        assert_eq!(input.params.ev_battery_capacity_kwh, 75.0);
        assert!(!input.params.ev_deadline_hard);
        assert_eq!(
            input.params.ev_departure,
            Some(Utc.with_ymd_and_hms(2027, 1, 6, 6, 30, 0).unwrap())
        );

        // Snelle modus: de EV-controller laadt direct; de planner plant geen EV.
        config.ev.mode = "fast".to_string();
        let input = build_optimization_input(&config, &house, None, None, None, None, now);
        assert!(!input.params.ev_enabled);
        config.ev.mode = "smart".to_string();

        // Losgekoppeld of zonder SET_CURRENT: ook niet plannen.
        house.ev.as_mut().unwrap().connected = false;
        let input = build_optimization_input(&config, &house, None, None, None, None, now);
        assert!(!input.params.ev_enabled);
        house.ev.as_mut().unwrap().connected = true;
        config.assets[0]
            .capabilities
            .retain(|capability| *capability != Capability::SetCurrent);
        let input = build_optimization_input(&config, &house, None, None, None, None, now);
        assert!(!input.params.ev_enabled);
        config.assets[0].capabilities.push(Capability::SetCurrent);

        // Zonder EV-toestand valt de planner terug op het effectieve profiel.
        let profile = config.ev.vehicles.first_mut().unwrap();
        profile.target_soc_pct = 85.0;
        profile.minimum_soc_pct = 15.0;
        profile.capacity_kwh = 70.0;
        profile.deadline_hard = false;
        house.ev = None;
        let input = build_optimization_input(&config, &house, None, None, None, None, now);
        assert!(!input.params.ev_enabled);
        assert_eq!(input.params.ev_target_soc_pct, 85.0);
        assert_eq!(input.params.ev_minimum_soc_pct, 15.0);
        assert_eq!(input.params.ev_battery_capacity_kwh, 70.0);
        assert!(!input.params.ev_deadline_hard);
        assert_eq!(input.params.ev_departure, None);
    }

    #[test]
    fn local_ct_is_only_passed_when_adapter_supports_self_consumption() {
        let mut config = utc_config();
        config.assets = vec![serde_json::from_value(json!({
            "id": "battery",
            "name": "Accu",
            "kind": "battery",
            "adapter": "deye",
            "capabilities": ["read_soc", "set_power", "measure_power"]
        }))
        .unwrap()];
        config.adapters = vec![serde_json::from_value(json!({
            "id": "deye",
            "type": "deye",
            "enabled": true
        }))
        .unwrap()];
        config.battery.asset_id = "battery".to_string();
        config.battery.local_self_consumption = true;
        let now = Utc.with_ymd_and_hms(2027, 1, 5, 12, 0, 0).unwrap();
        let mut house = HouseState::default();
        house.battery = Some(
            serde_json::from_value(json!({
                "asset_id": "battery",
                "online": true,
                "soc_pct": 50.0,
                "capacity_kwh": 10.0,
                "max_charge_w": 5000.0,
                "max_discharge_w": 5000.0
            }))
            .unwrap(),
        );

        let input = build_optimization_input(&config, &house, None, None, None, None, now);
        assert!(
            input.params.battery_local_ct,
            "Deye met lokale self-consumption moet CT-toestemming krijgen"
        );

        config.battery.local_self_consumption = false;
        let input = build_optimization_input(&config, &house, None, None, None, None, now);
        assert!(!input.params.battery_local_ct);
        config.battery.local_self_consumption = true;

        // Marstek en simulator kennen geen self_consumption-modus.
        for adapter_type in ["marstek", "simulator"] {
            config.adapters[0].adapter_type = adapter_type.to_string();
            let input =
                build_optimization_input(&config, &house, None, None, None, None, now);
            assert!(
                !input.params.battery_local_ct,
                "{adapter_type} mag geen CT-toestemming krijgen"
            );
        }
    }

    #[test]
    fn ev_guard_helpers_exclude_the_car_from_the_house_limit() {
        let mut house = HouseState::default();
        house.baseload_w = 300.0;
        house.pv_power_w = 100.0;
        house.thermal = Some(
            serde_json::from_value(json!({
                "asset_id": "heat_pump",
                "power_w": 800.0,
                "on": true
            }))
            .unwrap(),
        );
        house.ev = Some(
            serde_json::from_value(json!({
                "asset_id": "ev_charger",
                "connected": true,
                "charging": true,
                "power_w": 3000.0,
                "mode": "fast"
            }))
            .unwrap(),
        );
        assert!(ev_can_charge(&house));
        assert!(ev_is_charging(&house));
        assert!((house_only_deficit_w(&house) - 1000.0).abs() < 1e-9);

        house.ev.as_mut().unwrap().mode = "off".to_string();
        assert!(!ev_can_charge(&house));
        assert!(!ev_is_charging(&house));
        assert!((house_only_deficit_w(&house) - 1000.0).abs() < 1e-9);

        house.ev = None;
        assert!(!ev_can_charge(&house));
        assert!(!ev_is_charging(&house));
        assert!((house_only_deficit_w(&house) - 1000.0).abs() < 1e-9);

        let mut intents = PlannerIntents::default();
        assert!(!ev_support_blocked(Some(&intents)));
        intents.ev_battery_support = Some(true);
        assert!(!ev_support_blocked(Some(&intents)));
        intents.ev_battery_support = Some(false);
        assert!(ev_support_blocked(Some(&intents)));
        assert!(!ev_support_blocked(None));
    }

    #[test]
    fn ev_battery_guard_blocks_ct_only_while_ev_is_charging() {
        // Actieve taak + ladende EV: geen CT, maar een huis-only setpoint.
        let (value, mode, reason, applied) = ev_battery_guard(
            0.0,
            "self_consumption",
            "plan: lokaal eigen verbruik",
            StrategyName::SelfConsumption,
            true,
            true,
            true,
            800.0,
            5000.0,
            false,
        );
        assert!(applied);
        assert_eq!(mode, "setpoint");
        assert_eq!(value, -800.0);
        assert!(reason.contains("taak"));

        // Auto alleen aangesloten (laadt niet): de CT-loop mag het huis voeden.
        let (value, mode, _, applied) = ev_battery_guard(
            0.0,
            "self_consumption",
            "plan: lokaal eigen verbruik",
            StrategyName::SelfConsumption,
            true,
            true,
            false,
            800.0,
            5000.0,
            false,
        );
        assert!(!applied, "CT moet actief blijven als de EV niet laadt");
        assert_eq!(mode, "self_consumption");
        assert_eq!(value, 0.0);

        // Geen huisvraag terwijl de EV laadt: dan hold in plaats van een leeg setpoint.
        let (value, mode, _, _) = ev_battery_guard(
            0.0,
            "self_consumption",
            "plan: lokaal eigen verbruik",
            StrategyName::SelfConsumption,
            true,
            true,
            true,
            0.0,
            5000.0,
            false,
        );
        assert_eq!(mode, "hold");
        assert_eq!(value, 0.0);

        // Zonder taak blijft CT in zelfconsumptie gewoon actief, ook bij laden.
        let (value, mode, _, applied) = ev_battery_guard(
            0.0,
            "self_consumption",
            "plan: lokaal eigen verbruik",
            StrategyName::SelfConsumption,
            false,
            true,
            true,
            800.0,
            5000.0,
            false,
        );
        assert!(!applied);
        assert_eq!(mode, "self_consumption");
        assert_eq!(value, 0.0);

        // Taak actief, maar EV is losgekoppeld: CT mag blijven.
        let (_, mode, _, applied) = ev_battery_guard(
            0.0,
            "self_consumption",
            "plan: lokaal eigen verbruik",
            StrategyName::CostMinimization,
            true,
            false,
            false,
            800.0,
            5000.0,
            false,
        );
        assert!(!applied);
        assert_eq!(mode, "self_consumption");

        // Kostenoptimalisatie: onverwachte EV-laadstroom zet CT uit.
        let (value, mode, reason, applied) = ev_battery_guard(
            0.0,
            "self_consumption",
            "plan: lokaal eigen verbruik",
            StrategyName::CostMinimization,
            false,
            true,
            true,
            500.0,
            5000.0,
            false,
        );
        assert!(applied);
        assert_eq!(mode, "setpoint");
        assert_eq!(value, -500.0);
        assert!(reason.contains("EV laadt"));

        // Zonder daadwerkelijke EV-laadstroom blijft CT in kostenoptimalisatie.
        let (_, mode, _, applied) = ev_battery_guard(
            0.0,
            "self_consumption",
            "plan: lokaal eigen verbruik",
            StrategyName::CostMinimization,
            false,
            true,
            false,
            500.0,
            5000.0,
            false,
        );
        assert!(!applied);
        assert_eq!(mode, "self_consumption");

        // Ook met actieve EV-taak blijft CT in kostenoptimalisatie actief
        // zolang de auto alleen aangesloten is en niet laadt.
        let (_, mode, _, applied) = ev_battery_guard(
            0.0,
            "self_consumption",
            "plan: lokaal eigen verbruik",
            StrategyName::CostMinimization,
            true,
            true,
            false,
            1330.0,
            5000.0,
            false,
        );
        assert!(!applied);
        assert_eq!(mode, "self_consumption");

        // Als de auto dan toch gaat laden, moet het huis-only setpoint het
        // werkelijke huisverbruik dekken (inclusief warmtepomp), niet alleen
        // het lagere geplande CT-vermogen.
        let (value, mode, reason, applied) = ev_battery_guard(
            0.0,
            "self_consumption",
            "plan: lokaal eigen verbruik",
            StrategyName::CostMinimization,
            true,
            true,
            true,
            1330.0,
            5000.0,
            false,
        );
        assert!(applied);
        assert_eq!(mode, "setpoint");
        assert_eq!(value, -1330.0);
        assert!(reason.contains("alleen huis"));

        // Bestaand setpoint van 4 kW wordt bij een actieve EV-taak begrensd
        // tot het huisverbruik.
        let (value, mode, reason, applied) = ev_battery_guard(
            -4000.0,
            "setpoint",
            "plan: accu-setpoint",
            StrategyName::CostMinimization,
            true,
            true,
            true,
            922.0,
            5000.0,
            false,
        );
        assert!(applied);
        assert_eq!(mode, "setpoint");
        assert_eq!(value, -922.0);
        assert!(reason.contains("taak"));

        // Een leeg setpoint (plan 0 W) levert normaal geen commando op; bij
        // een actieve EV-taak moet het expliciet hold worden, anders kan een
        // lokaal regelen Deye de accu alsnog laten ontladen.
        let (value, mode, reason, applied) = ev_battery_guard(
            0.0,
            "setpoint",
            "plan: accu-setpoint",
            StrategyName::CostMinimization,
            true,
            true,
            false,
            922.0,
            5000.0,
            false,
        );
        assert!(applied);
        assert_eq!(mode, "hold");
        assert_eq!(value, 0.0);
        assert!(reason.contains("taak"));

        let (value, mode, _, applied) = ev_battery_guard(
            -4000.0,
            "setpoint",
            "plan: accu-setpoint",
            StrategyName::CostMinimization,
            true,
            true,
            true,
            0.0,
            5000.0,
            false,
        );
        assert!(applied);
        assert_eq!(mode, "hold");
        assert_eq!(value, 0.0);

        // Handmatige EV-boost en losgekoppelde EV blijven ongemoeid.
        let (value, mode, _, applied) = ev_battery_guard(
            -3000.0,
            "setpoint",
            "EV handmatige boost: accu ondersteunt",
            StrategyName::CostMinimization,
            false,
            true,
            true,
            500.0,
            5000.0,
            true,
        );
        assert!(!applied);
        assert_eq!(mode, "setpoint");
        assert_eq!(value, -3000.0);

        let (value, mode, _, applied) = ev_battery_guard(
            -4000.0,
            "setpoint",
            "plan: accu-setpoint",
            StrategyName::CostMinimization,
            true,
            false,
            false,
            922.0,
            5000.0,
            false,
        );
        assert!(!applied);
        assert_eq!(mode, "setpoint");
        assert_eq!(value, -4000.0);
    }

    #[test]
    fn planner_guards_and_battery_export_guard_match_python() {
        let mut config = HemsConfig::default();
        config.setup_completed = false;
        assert_eq!(
            planner_guard_error(&config),
            Some("Setup nog niet voltooid; doorloop de prijsbron-wizard.")
        );
        config.setup_completed = true;
        config.assets.clear();
        assert_eq!(
            planner_guard_error(&config),
            Some("Geen apparaten geconfigureerd; voeg je P1-meter toe.")
        );

        config.battery.allow_export = true;
        config.battery.allow_grid_charge = true;
        config.battery.grid_charge_tax_ack = true;
        config.tariffs.tax_correction = "none".to_string();
        assert!(battery_export_guard(&config));
        config.tariffs.tax_correction = "supplier".to_string();
        assert!(!battery_export_guard(&config));
        config.battery.allow_grid_charge = false;
        config.tariffs.tax_correction = "none".to_string();
        assert!(!battery_export_guard(&config));
    }
}
