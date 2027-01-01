//! Afleiding van de huisstatus uit adaptersnapshots.
//!
//! Rust-port van `hems/runtime/battery_group.py` (aggregatie/verdeling) en
//! het afgeleide deel van `runtime/engine.py::_build_house` (EV- en
//! warmtepompsstatus, meteruitbreiding).

use chrono::{DateTime, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    AssetKind, AssetState, BatteryState, Capability, EvState, MeterReading, ThermalState,
    VehicleSocState,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const MIN_ALLOCATION_W: f64 = 5.0;

/// Eén fysieke batterij binnen de groep.
#[derive(Debug, Clone)]
pub struct BatteryUnit {
    pub asset: hems_core::domain::AssetConfig,
    pub state: Option<AssetState>,
}

impl BatteryUnit {
    pub fn phase(&self) -> Option<i64> {
        if self.asset.phase.is_some() {
            return self.asset.phase;
        }
        self.state.as_ref().and_then(|s| s.phase)
    }

    pub fn online(&self) -> bool {
        self.state.as_ref().map(|s| s.online).unwrap_or(false)
    }

    pub fn soc_pct(&self) -> f64 {
        self.state
            .as_ref()
            .and_then(|s| s.soc_pct)
            .map(|v| v.clamp(0.0, 100.0))
            .unwrap_or(50.0)
    }

    pub fn capacity_kwh(&self) -> f64 {
        let mut value = self.asset.limits.capacity_kwh.unwrap_or(0.0);
        if value <= 0.0 {
            if let Some(state) = &self.state {
                value = state
                    .extra
                    .get("capacity_kwh")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
            }
        }
        value.max(0.0)
    }

    pub fn max_charge_w(&self) -> f64 {
        self.asset.limits.max_charge_w.unwrap_or(0.0).max(0.0)
    }

    pub fn max_discharge_w(&self) -> f64 {
        self.asset.limits.max_discharge_w.unwrap_or(0.0).max(0.0)
    }

    pub fn supports_control(&self) -> bool {
        self.asset.capabilities.contains(&Capability::SetPower)
    }
}

/// Batterij-assets die samen de groep vormen.
pub fn group_assets(config: &HemsConfig) -> Vec<hems_core::domain::AssetConfig> {
    let battery_assets: Vec<_> = config
        .assets
        .iter()
        .filter(|a| a.kind == AssetKind::Battery && a.enabled)
        .cloned()
        .collect();
    let selected_ids: Vec<&String> = config.battery.asset_ids.iter().filter(|id| !id.is_empty()).collect();
    if !selected_ids.is_empty() {
        let selected: Vec<_> = battery_assets
            .iter()
            .filter(|a| selected_ids.contains(&&a.id))
            .cloned()
            .collect();
        if !selected.is_empty() {
            return selected;
        }
    }
    battery_assets
}

pub fn battery_units(config: &HemsConfig, states: &[AssetState]) -> Vec<BatteryUnit> {
    let by_id: BTreeMap<&str, &AssetState> = states
        .iter()
        .filter(|s| s.kind == AssetKind::Battery)
        .map(|s| (s.asset_id.as_str(), s))
        .collect();
    group_assets(config)
        .iter()
        .map(|asset| BatteryUnit {
            asset: asset.clone(),
            state: by_id.get(asset.id.as_str()).copied().cloned(),
        })
        .collect()
}

/// Bouw één BatteryState uit alle units van de groep.
pub fn aggregate_battery_state(config: &HemsConfig, states: &[AssetState]) -> Option<BatteryState> {
    if !config.battery.enabled {
        return None;
    }
    let units = battery_units(config, states);
    if units.is_empty() {
        // Geen assets geconfigureerd: val terug op de oude route.
        let state = states
            .iter()
            .find(|s| s.asset_id == config.battery.asset_id)
            .or_else(|| states.iter().find(|s| s.kind == AssetKind::Battery))?;
        let asset = config.asset(&state.asset_id);
        return Some(BatteryState {
            asset_id: state.asset_id.clone(),
            soc_pct: state.soc_pct.unwrap_or(50.0),
            capacity_kwh: config.battery.capacity_kwh,
            power_w: state.power_w,
            temperature_c: state.temperature_c,
            online: state.online,
            reserve_soc_pct: config.battery.reserve_soc_pct,
            max_charge_w: config.battery.max_charge_w,
            max_discharge_w: config.battery.max_discharge_w,
            efficiency: config.battery.efficiency,
            charge_efficiency: config.battery.charge_efficiency,
            discharge_efficiency: config.battery.discharge_efficiency,
            phase: asset.and_then(|a| a.phase),
            cycles_total: state
                .extra
                .get("cycles_total")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0),
        });
    }

    let online_units: Vec<&BatteryUnit> = units.iter().filter(|u| u.online()).collect();
    // Alleen online units tellen mee voor de planner.
    let effective_units: Vec<&BatteryUnit> = if online_units.is_empty() {
        units.iter().collect()
    } else {
        online_units.clone()
    };
    let mut total_capacity: f64 = effective_units.iter().map(|u| u.capacity_kwh()).sum();
    if total_capacity <= 0.0 {
        total_capacity = config.battery.capacity_kwh.max(0.1);
    }

    let mut weighted_soc = 0.0;
    let mut weight_total = 0.0;
    for unit in &effective_units {
        let mut weight = unit.capacity_kwh();
        if weight <= 0.0 {
            weight = 1.0;
        }
        weighted_soc += unit.soc_pct() * weight;
        weight_total += weight;
    }
    let soc_pct = if weight_total > 0.0 {
        weighted_soc / weight_total
    } else {
        50.0
    };
    let mut max_charge: f64 = online_units.iter().map(|u| u.max_charge_w()).sum();
    let mut max_discharge: f64 = online_units.iter().map(|u| u.max_discharge_w()).sum();
    if online_units.is_empty() {
        if max_charge <= 0.0 {
            max_charge = config.battery.max_charge_w;
        }
        if max_discharge <= 0.0 {
            max_discharge = config.battery.max_discharge_w;
        }
    }
    if max_charge <= 0.0 {
        max_charge = config.battery.max_charge_w;
    }
    if max_discharge <= 0.0 {
        max_discharge = config.battery.max_discharge_w;
    }

    let temperatures: Vec<f64> = units
        .iter()
        .filter_map(|u| u.state.as_ref().and_then(|s| s.temperature_c))
        .collect();
    let cycles: f64 = units
        .iter()
        .filter_map(|u| u.state.as_ref())
        .filter_map(|s| s.extra.get("cycles_total").and_then(|v| v.as_f64()))
        .sum();
    let unit_phases: Vec<i64> = {
        let mut v: Vec<i64> = online_units
            .iter()
            .filter_map(|u| u.phase())
            .collect();
        v.sort();
        v.dedup();
        v
    };
    let battery_phase = if unit_phases.len() == 1 { Some(unit_phases[0]) } else { None };

    Some(BatteryState {
        asset_id: config.battery.asset_id.clone(),
        soc_pct: soc_pct.clamp(0.0, 100.0),
        capacity_kwh: total_capacity,
        power_w: units
            .iter()
            .filter_map(|u| u.state.as_ref())
            .map(|s| s.power_w)
            .sum(),
        temperature_c: if temperatures.is_empty() {
            None
        } else {
            Some(temperatures.iter().sum::<f64>() / temperatures.len() as f64)
        },
        online: !online_units.is_empty(),
        reserve_soc_pct: config.battery.reserve_soc_pct,
        max_charge_w: max_charge,
        max_discharge_w: max_discharge,
        efficiency: config.battery.efficiency,
        charge_efficiency: config.battery.charge_efficiency,
        discharge_efficiency: config.battery.discharge_efficiency,
        phase: battery_phase,
        cycles_total: cycles,
    })
}

/// Maximaal batterijvermogen per fase, inclusief veiligheidsmarge.
pub fn phase_power_limits(config: &HemsConfig) -> BTreeMap<i64, f64> {
    let voltage = config.grid.voltage_v.max(1.0);
    let limit_a = hems_core::limits::effective_grid_limit_a(config);
    BTreeMap::from([(1, limit_a * voltage), (2, limit_a * voltage), (3, limit_a * voltage)])
}

fn headroom_fraction(unit: &BatteryUnit, charging: bool, config: &HemsConfig) -> f64 {
    let min_soc = config.battery.min_soc_pct.clamp(0.0, 100.0);
    let max_soc = min_soc.max(config.battery.max_soc_pct.clamp(0.0, 100.0));
    let reserve = min_soc.max(config.battery.reserve_soc_pct.clamp(min_soc, max_soc));
    let span = (max_soc - min_soc).max(1.0);
    let room = if charging {
        max_soc - unit.soc_pct()
    } else {
        unit.soc_pct() - min_soc.max(reserve)
    };
    // Pas bij de laatste 10 procentpunt van de SOC-ruimte hoeft het vermogen
    // te taperen.
    let taper = span.clamp(1.0, 10.0);
    (room / taper).clamp(0.0, 1.0)
}

/// Verdeel een geaggregeerd setpoint over de units (water-filling met
/// SOC-ruimte, vermogensgrenzen en faseplafond).
pub fn split_power(
    config: &HemsConfig,
    units: &[BatteryUnit],
    total_w: f64,
    phase_limits: Option<&BTreeMap<i64, f64>>,
) -> BTreeMap<String, f64> {
    let usable: Vec<&BatteryUnit> = units
        .iter()
        .filter(|u| u.online() && u.supports_control())
        .collect();
    if usable.is_empty() || total_w.abs() < MIN_ALLOCATION_W {
        return BTreeMap::new();
    }

    let charging = total_w > 0.0;
    let mut capacities: BTreeMap<String, f64> = BTreeMap::new();
    for unit in &usable {
        let headroom = headroom_fraction(unit, charging, config);
        let base = if charging { unit.max_charge_w() } else { unit.max_discharge_w() };
        capacities.insert(unit.asset.id.clone(), (base * headroom).max(0.0));
    }
    if capacities.values().sum::<f64>() < MIN_ALLOCATION_W {
        return BTreeMap::new();
    }

    let mut remaining = total_w.abs();
    let mut allocation: BTreeMap<String, f64> = capacities.keys().map(|k| (k.clone(), 0.0)).collect();
    let mut pending: BTreeMap<String, f64> = capacities
        .iter()
        .filter(|(_, cap)| **cap > 0.0)
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    // Water-filling: vul proportioneel en clip units die hun maximum raken.
    while !pending.is_empty() && remaining >= MIN_ALLOCATION_W {
        let weight: f64 = pending.values().sum();
        if weight <= 0.0 {
            break;
        }
        let shares: BTreeMap<String, f64> = pending
            .iter()
            .map(|(id, cap)| (id.clone(), remaining * cap / weight))
            .collect();
        let capped: Vec<String> = shares
            .iter()
            .filter(|(id, share)| **share >= pending.get(id.as_str()).copied().unwrap_or(0.0) - 1e-6)
            .map(|(id, _)| id.clone())
            .collect();
        if capped.is_empty() {
            for (id, share) in shares {
                allocation.insert(id, share);
            }
            remaining = 0.0;
            break;
        }
        for id in capped {
            let value = pending.remove(&id).unwrap_or(0.0);
            allocation.insert(id.clone(), value);
            remaining = (remaining - value).max(0.0);
        }
    }

    // Faseplafond: nooit meer vermogen op één fase dan de aansluiting aankan.
    let limits = phase_limits.cloned().unwrap_or_else(|| phase_power_limits(config));
    let mut by_phase: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for unit in &usable {
        if let Some(phase) = unit.phase() {
            if (1..=3).contains(&phase) {
                by_phase.entry(phase).or_default().push(unit.asset.id.clone());
            }
        }
    }
    for (phase, asset_ids) in by_phase {
        if let Some(limit) = limits.get(&phase).filter(|l| **l > 0.0) {
            let total: f64 = asset_ids.iter().map(|id| allocation.get(id).copied().unwrap_or(0.0)).sum();
            if total > *limit {
                let scale = limit / total;
                for id in asset_ids {
                    if let Some(value) = allocation.get_mut(&id) {
                        *value *= scale;
                    }
                }
            }
        }
    }

    let sign = if charging { 1.0 } else { -1.0 };
    let mut result = BTreeMap::new();
    for (id, value) in allocation {
        let value = hems_core::domain::round_to(sign * value, 1);
        if value.abs() >= MIN_ALLOCATION_W {
            result.insert(id, value);
        }
    }
    result
}

/// Bouw een meterstand als een adapter alleen een grid-AssetState levert.
pub fn meter_from_grid_state(state: &AssetState, phases: i64) -> MeterReading {
    let net = state.power_w;
    let current = state.current_a.unwrap_or_else(|| {
        if phases > 0 {
            (net.abs() / (phases as f64 * 230.0))
        } else {
            0.0
        }
    });
    let extra = &state.extra;
    let extra_f64 = |key: &str, default: f64| {
        extra.get(key).and_then(|v| v.as_f64()).unwrap_or(default)
    };
    MeterReading {
        ts: state.ts,
        received_ts: None,
        source_ts: None,
        quality: state.quality,
        sequence: state.sequence,
        power_import_w: net.max(0.0),
        power_export_w: (-net).max(0.0),
        current_l1_a: extra_f64("current_l1_a", current),
        current_l2_a: extra_f64("current_l2_a", if phases > 1 { current } else { 0.0 }),
        current_l3_a: extra_f64("current_l3_a", if phases > 2 { current } else { 0.0 }),
        voltage_l1_v: extra_f64("voltage_l1_v", 230.0),
        voltage_l2_v: extra_f64("voltage_l2_v", 230.0),
        voltage_l3_v: extra_f64("voltage_l3_v", 230.0),
        import_energy_kwh: extra.get("import_energy_kwh").and_then(|v| v.as_f64()),
        export_energy_kwh: extra.get("export_energy_kwh").and_then(|v| v.as_f64()),
        gas_m3: extra.get("gas_m3").and_then(|v| v.as_f64()),
        tariff_indicator: extra.get("tariff_indicator").and_then(|v| v.as_i64()),
        phases,
        source: extra
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("adapter")
            .to_string(),
        extra: extra.clone(),
    }
}

pub fn grid_state(states: &[AssetState]) -> Option<&AssetState> {
    states.iter().find(|s| s.kind == AssetKind::GridMeter)
}

fn optional_float(value: Option<&Value>) -> Option<f64> {
    value.and_then(|v| v.as_f64())
}

fn float_or(value: Option<&Value>, default: f64) -> f64 {
    value.and_then(|v| v.as_f64()).unwrap_or(default)
}

/// Leidt de EV-status af uit de asset-state van de laadpaal.
///
/// De laadpaal-SoC is de basis; als `ev.soc_source` op `home_assistant` staat,
/// wordt de laatst opgehaalde HA-waarde toegepast zolang die vers genoeg is
/// (port van `engine.py::_ev_state`).
pub fn ev_state(
    config: &HemsConfig,
    states: &[AssetState],
    now: DateTime<Utc>,
    tz: chrono_tz::Tz,
    vehicle_soc: Option<&VehicleSocState>,
) -> Option<EvState> {
    if !config.ev.enabled {
        return None;
    }
    let state = states.iter().find(|s| s.asset_id == config.ev.asset_id)?;
    let extra = &state.extra;
    let connected = extra
        .get("connected")
        .and_then(|v| v.as_bool())
        .unwrap_or(state.online);
    let profile = config.ev.active_profile()?;
    let mut departure = profile.departure_for(now, tz);
    if let Some(raw) = extra.get("departure").and_then(|v| v.as_str()) {
        if let Ok(parsed) = hems_core::timeutil::parse_datetime(raw) {
            departure = Some(parsed);
        }
    }
    let mut soc = state.soc_pct.or_else(|| optional_float(extra.get("soc_pct")));
    let mut target_soc = float_or(extra.get("target_soc_pct"), profile.target_soc_pct);
    let mut range_km = optional_float(extra.get("range_km"));
    let mut soc_source = "charger".to_string();
    let mut soc_updated_at = Some(state.ts);
    let mut soc_stale = soc.is_none();
    if config.ev.soc_source == "home_assistant" {
        if let Some(external) = vehicle_soc {
            if external.soc_pct.is_some() && !external.stale {
                // Verse HA-waarde: SoC, bron en optioneel doel/bereik overnemen.
                soc = external.soc_pct;
                soc_source = "home_assistant".to_string();
                soc_updated_at = external.updated_at;
                soc_stale = false;
                if let Some(target) = external.target_soc_pct {
                    target_soc = target;
                }
                if let Some(range) = external.range_km {
                    range_km = Some(range);
                }
            } else if soc.is_none() && external.soc_pct.is_some() {
                // Geen laadpaal-SoC: toon de verouderde HA-waarde wel, maar
                // zonder doel of bereik over te nemen en uitdrukkelijk stale.
                soc = external.soc_pct;
                soc_source = "home_assistant".to_string();
                soc_updated_at = external.updated_at;
                soc_stale = true;
            }
        }
    }
    let measured_phases = match state.phases {
        Some(p) if (1..=3).contains(&p) => Some(p),
        _ => extra.get("phases").and_then(|v| v.as_i64()).filter(|p| (1..=3).contains(p)),
    };
    let phases = measured_phases.unwrap_or(config.ev.phases).clamp(1, 3);
    let configured_phase = config.ev.phase;
    let ev_phase = if phases == 1 {
        // Geconfigureerde fase heeft voorrang (0 = onbekend), dan de
        // asset-fase, dan de fase uit de adaptermeting.
        Some(if configured_phase != 0 {
            configured_phase
        } else {
            config
                .asset(&config.ev.asset_id)
                .and_then(|a| a.phase)
                .or(state.phase)
                .unwrap_or(configured_phase)
        })
    } else {
        None
    };
    let mut ev = EvState {
        asset_id: state.asset_id.clone(),
        connected,
        charging: extra
            .get("charging")
            .and_then(|v| v.as_bool())
            .unwrap_or(state.power_w > 0.0),
        soc_pct: soc,
        target_soc_pct: target_soc,
        minimum_soc_pct: profile.minimum_soc_pct,
        battery_capacity_kwh: profile.capacity_kwh,
        departure,
        deadline_hard: profile.deadline_hard,
        energy_needed_kwh: None,
        power_w: state.power_w,
        current_a: state.current_a.unwrap_or(0.0),
        phases,
        phase: ev_phase,
        vehicle: extra
            .get("vehicle")
            .and_then(|v| v.as_str())
            .unwrap_or(config.ev.vehicle.as_str())
            .to_string(),
        tag: extra
            .get("tag")
            .and_then(|v| v.as_str())
            .unwrap_or(config.ev.tag.as_str())
            .to_string(),
        session_id: extra
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        mode: config.ev.mode.clone(),
        status_reason: String::new(),
        soc_source,
        soc_updated_at,
        soc_stale,
        range_km,
        extra: {
            let mut extra = extra.clone();
            extra.insert("phases_measured".into(), json!(measured_phases.is_some()));
            extra
        },
    };
    ev.derive_energy();
    Some(ev)
}

/// Leidt de warmtepompstatus af (meten staat los van besturen).
pub fn thermal_state(
    config: &HemsConfig,
    states: &[AssetState],
) -> Option<ThermalState> {
    let state = states
        .iter()
        .find(|s| s.asset_id == config.heat_pump.asset_id)
        .or_else(|| states.iter().find(|s| s.kind == AssetKind::HeatPump))?;
    let extra = &state.extra;
    Some(ThermalState {
        asset_id: state.asset_id.clone(),
        buffer_temp_c: optional_float(extra.get("buffer_temp_c")),
        dhw_temp_c: optional_float(extra.get("dhw_temp_c")),
        indoor_temp_c: optional_float(extra.get("indoor_temp_c")),
        outdoor_temp_c: optional_float(extra.get("outdoor_temp_c")),
        setpoint_c: float_or(extra.get("setpoint_c"), 20.0),
        buffer_setpoint_c: float_or(extra.get("buffer_setpoint_c"), 45.0),
        dhw_setpoint_c: float_or(extra.get("dhw_setpoint_c"), 55.0),
        on: extra
            .get("on")
            .and_then(|v| v.as_bool())
            .unwrap_or(state.power_w > 0.0),
        power_w: state.power_w,
        sg_ready_state: float_or(extra.get("sg_ready_state"), 2.0) as i64,
        phase: config.asset(&config.heat_pump.asset_id).and_then(|a| a.phase),
    })
}

/// Bouw de volledige huisstatus uit een geaggregeerde snapshot
/// (port van `engine.py::_build_house`).
pub fn build_house(
    config: &HemsConfig,
    states: Vec<AssetState>,
    meter: Option<MeterReading>,
    tz: chrono_tz::Tz,
    vehicle_soc: Option<&VehicleSocState>,
) -> hems_core::domain::HouseState {
    let now = Utc::now();
    let mut meter = meter;
    if meter.is_none() {
        if let Some(grid) = grid_state(&states) {
            meter = Some(meter_from_grid_state(grid, config.grid.phases));
        }
    }
    let pv_w: f64 = states
        .iter()
        .filter(|s| s.kind == AssetKind::PvInverter)
        .map(|s| s.power_w.abs())
        .sum();
    let battery_state = aggregate_battery_state(config, &states);
    let ev = ev_state(config, &states, now, tz, vehicle_soc);
    let thermal = thermal_state(config, &states);
    let ev_power = ev.as_ref().map(|e| e.power_w).unwrap_or(0.0);
    let hp_power = thermal.as_ref().map(|t| t.power_w).unwrap_or(0.0);
    let battery_charge = battery_state.as_ref().map(|b| b.power_w.max(0.0)).unwrap_or(0.0);
    let battery_discharge = battery_state.as_ref().map(|b| (-b.power_w).max(0.0)).unwrap_or(0.0);
    let net = meter.as_ref().map(|m| m.net_power_w()).unwrap_or(0.0);
    let baseload = (net + pv_w + battery_discharge - battery_charge - ev_power - hp_power).max(0.0);
    hems_core::domain::HouseState {
        now,
        meter,
        assets: states,
        battery: battery_state,
        ev,
        thermal,
        pv_power_w: hems_core::domain::round_to(pv_w, 1),
        baseload_w: hems_core::domain::round_to(baseload, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> HemsConfig {
        let mut config = HemsConfig::default();
        config.ev.enabled = true;
        config.ev.soc_source = "home_assistant".to_string();
        config.ev.soc_max_age_s = 1800.0;
        config
    }

    fn ev_asset(soc: Option<f64>) -> AssetState {
        serde_json::from_value(json!({
            "asset_id": "ev_charger",
            "kind": "ev_charger",
            "soc_pct": soc,
        }))
        .unwrap()
    }

    fn external(soc: f64, stale: bool) -> VehicleSocState {
        VehicleSocState {
            soc_pct: Some(soc),
            range_km: Some(173.0),
            target_soc_pct: Some(90.0),
            source: "home_assistant".to_string(),
            updated_at: Some(Utc::now()),
            stale,
            error: String::new(),
        }
    }

    fn config_with_active_profile() -> HemsConfig {
        let mut config = config();
        let profile = config.ev.vehicles.first_mut().unwrap();
        profile.soc_source = "home_assistant".to_string();
        profile.soc_entity = "sensor.auto_battery_level".to_string();
        profile.target_soc_pct = 80.0;
        profile.capacity_kwh = 60.0;
        config
    }

    fn tz() -> chrono_tz::Tz {
        "Europe/Amsterdam".parse().unwrap()
    }

    #[test]
    fn fresh_ha_soc_overrides_charger_value() {
        let now = Utc::now();
        let mut config = config_with_active_profile();
        config.ev.soc_source = "home_assistant".to_string();
        let state = ev_asset(Some(40.0));
        let ha = external(62.0, false);
        let ev = ev_state(&config, &[state], now, tz(), Some(&ha)).unwrap();
        assert_eq!(ev.soc_pct, Some(62.0));
        assert_eq!(ev.soc_source, "home_assistant");
        assert!(!ev.soc_stale);
        assert_eq!(ev.target_soc_pct, 90.0);
        assert_eq!(ev.range_km, Some(173.0));
        assert_eq!(ev.soc_updated_at, ha.updated_at);
        assert_eq!(ev.energy_needed_kwh, Some(16.8));
    }

    #[test]
    fn stale_ha_soc_without_charger_soc_is_shown_but_not_trusted() {
        let now = Utc::now();
        let config = config_with_active_profile();
        let state = ev_asset(None);
        let ha = external(55.0, true);
        let ev = ev_state(&config, &[state], now, tz(), Some(&ha)).unwrap();
        assert_eq!(ev.soc_pct, Some(55.0));
        assert_eq!(ev.soc_source, "home_assistant");
        assert!(ev.soc_stale);
        // Een verouderde waarde overschrijft het laadlimiet en bereik niet.
        assert_eq!(ev.target_soc_pct, 80.0);
        assert_eq!(ev.range_km, None);
    }

    #[test]
    fn charger_soc_wins_over_stale_ha_value() {
        let now = Utc::now();
        let config = config_with_active_profile();
        let state = ev_asset(Some(40.0));
        let ha = external(55.0, true);
        let ev = ev_state(&config, &[state], now, tz(), Some(&ha)).unwrap();
        assert_eq!(ev.soc_pct, Some(40.0));
        assert_eq!(ev.soc_source, "charger");
        assert!(!ev.soc_stale);
        assert_eq!(ev.target_soc_pct, 80.0);
    }

    #[test]
    fn ha_soc_is_ignored_when_charger_is_configured_as_source() {
        let now = Utc::now();
        let mut config = config_with_active_profile();
        config.ev.soc_source = "charger".to_string();
        let state = ev_asset(Some(40.0));
        let ha = external(62.0, false);
        let ev = ev_state(&config, &[state], now, tz(), Some(&ha)).unwrap();
        assert_eq!(ev.soc_pct, Some(40.0));
        assert_eq!(ev.soc_source, "charger");
        assert_eq!(ev.range_km, None);
    }
}
