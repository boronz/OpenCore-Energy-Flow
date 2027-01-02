//! Deterministische heuristische planner als fallback voor het MILP.
//!
//! De heuristiek is bewust eenvoudig en altijd bruikbaar:
//! 1. PV gaat eerst naar de vaste lasten (baseload + warmtepomp).
//! 2. PV-overschot laadt de accu tot het maximum.
//! 3. Daarna wordt een EV-laadsessie uit het resterende overschot bediend.
//! 4. De accu laadt in goedkope slots en ontlaadt in dure slots.
//! 5. De EV laadt in de goedkoopste slots vóór vertrek.
//! 6. De warmtepomp preheat in goedkope slots en houdt de temperatuur binnen
//!    de band met een eenvoudig RC-model.
//! 7. Een strikte zekeringbewaking achteraf voorkomt elke overschrijding.
//!
//! De planner gebruikt geen randomgetallen en is dus reproduceerbaar.

use crate::strategies::{strategy_profile, DispatchResult, StrategyProfile};
use hems_core::domain::{OptimizationInput, TimeSlot};

pub const THERMAL_CAPACITY_WH_PER_K: f64 = 4000.0;
pub const THERMAL_TAU_H: f64 = 96.0;
pub const DEFAULT_OUTDOOR_C: f64 = 8.0;
pub const EPS: f64 = 1e-9;

fn clamp(value: f64, low: f64, high: f64) -> f64 {
    value.max(low).min(high)
}

fn as_float_array(values: &[f64], count: usize) -> Vec<f64> {
    if values.is_empty() {
        return vec![0.0; count];
    }
    values
        .iter()
        .take(count)
        .map(|v| if v.is_finite() { v.max(0.0) } else { 0.0 })
        .collect()
}

fn limits(params: &hems_core::domain::OptimizationParams) -> (f64, f64) {
    let phases = params.grid_phases.max(1) as f64;
    let voltage = params.grid_voltage_v.max(1.0);
    let fuse_a = (params.grid_fuse_a - params.grid_safety_margin_a).max(0.0);
    let fuse_w = fuse_a * phases * voltage;
    let mut max_import = fuse_w;
    if let Some(v) = params.max_grid_import_w {
        max_import = max_import.min(v.max(0.0));
    }
    let mut max_export = fuse_w;
    if let Some(v) = params.max_grid_export_w {
        max_export = max_export.min(v.max(0.0));
    }
    (max_import, max_export)
}

/// Bepaal laadbare slots, deadline-index en horizonfractie.
fn eligible_ev_slots(
    slots: &[TimeSlot],
    departure: Option<chrono::DateTime<chrono::Utc>>,
) -> (Vec<bool>, i64, f64) {
    let count = slots.len();
    let Some(departure) = departure else {
        return (vec![true; count], count as i64 - 1, 1.0);
    };
    let horizon_start = slots[0].start;
    let horizon_end = slots.last().unwrap().end;
    if departure >= horizon_end {
        let total_s = (departure - horizon_start).num_seconds() as f64;
        let horizon_s = (horizon_end - horizon_start).num_seconds() as f64;
        let fraction = if total_s <= 0.0 { 1.0 } else { clamp(horizon_s / total_s, 0.0, 1.0) };
        return (vec![true; count], count as i64 - 1, fraction);
    }
    let eligible: Vec<bool> = slots.iter().map(|s| s.end <= departure).collect();
    let deadline = eligible.iter().rposition(|v| *v).map(|i| i as i64).unwrap_or(-1);
    (eligible, deadline, 1.0)
}

struct EvPlan {
    power_w: Vec<f64>,
    connected: Vec<bool>,
    active: bool,
    initial_soc_kwh: f64,
    capacity_kwh: f64,
    efficiency: f64,
    required_stored_kwh: f64,
    min_power_w: f64,
    max_power_w: f64,
    warnings: Vec<String>,
}

fn plan_ev(
    data: &OptimizationInput,
    _profile: &StrategyProfile,
    prices: &[f64],
) -> EvPlan {
    let params = &data.params;
    let count = data.slots.len();
    let zeros = vec![0.0; count];
    let disconnected = vec![false; count];
    let ev = match &data.ev {
        Some(ev) if params.ev_enabled && ev.connected => ev,
        _ => {
            return EvPlan {
                power_w: zeros,
                connected: disconnected,
                active: false,
                initial_soc_kwh: 0.0,
                capacity_kwh: 0.0,
                efficiency: 1.0,
                required_stored_kwh: 0.0,
                min_power_w: 0.0,
                max_power_w: 0.0,
                warnings: Vec::new(),
            }
        }
    };

    let mut capacity = params.ev_battery_capacity_kwh;
    if capacity <= 0.0 {
        capacity = ev.battery_capacity_kwh.max(0.1);
    }
    capacity = capacity.max(0.1);
    let efficiency = clamp(params.ev_charge_efficiency, 0.05, 1.0);
    let soc_start_pct = clamp(ev.soc_pct.unwrap_or(0.0), 0.0, 100.0);
    let target_pct = clamp(params.ev_target_soc_pct, 0.0, 100.0);
    let max_power = (params.ev_max_current_a * params.ev_voltage_v * params.ev_phases.max(1) as f64).max(0.0);
    let mut min_power = (params.ev_min_current_a * params.ev_voltage_v * params.ev_phases.max(1) as f64).max(0.0);
    if max_power <= 0.0 {
        return EvPlan {
            power_w: zeros,
            connected: disconnected,
            active: false,
            initial_soc_kwh: soc_start_pct / 100.0 * capacity,
            capacity_kwh: capacity,
            efficiency,
            required_stored_kwh: 0.0,
            min_power_w: 0.0,
            max_power_w: 0.0,
            warnings: Vec::new(),
        };
    }
    min_power = min_power.min(max_power);
    let (eligible, _deadline, fraction) = eligible_ev_slots(&data.slots, ev.departure);
    let needed_stored = ((target_pct - soc_start_pct) / 100.0 * capacity).max(0.0);
    let required_stored = needed_stored * fraction;
    let required_grid = required_stored / efficiency;
    let mut power = zeros.clone();
    let mut remaining = required_grid;
    if remaining > EPS {
        let mut order: Vec<usize> = (0..count).filter(|i| eligible[*i]).collect();
        order.sort_by(|a, b| {
            prices[*a]
                .partial_cmp(&prices[*b])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.cmp(b))
        });
        for index in order {
            if remaining <= EPS {
                break;
            }
            let dt_h = data.slots[index].duration_h;
            if dt_h <= EPS {
                continue;
            }
            let mut proposed = max_power.min(remaining / dt_h * 1000.0);
            if proposed < min_power {
                proposed = min_power;
            }
            proposed = proposed.min(max_power);
            power[index] = proposed;
            remaining -= proposed * dt_h / 1000.0;
        }
    }

    let mut warnings = Vec::new();
    if required_stored > EPS && !eligible.iter().any(|v| *v) {
        warnings.push("EV-vertrek ligt vóór de horizon; laden binnen deze horizon is onmogelijk.".to_string());
    }
    EvPlan {
        power_w: power,
        connected: eligible,
        active: true,
        initial_soc_kwh: soc_start_pct / 100.0 * capacity,
        capacity_kwh: capacity,
        efficiency,
        required_stored_kwh: required_stored,
        min_power_w: min_power,
        max_power_w: max_power,
        warnings,
    }
}

/// Pas minimum aan/uit-tijden toe op een deterministische binaire reeks.
fn enforce_min_run_off(on: &[bool], min_run: i64, min_off: i64) -> Vec<bool> {
    let count = on.len();
    let mut result = on.to_vec();
    if count == 0 {
        return result;
    }
    let min_run = min_run.max(1) as usize;
    let min_off = min_off.max(1) as usize;
    for _ in 0..8 {
        let mut changed = false;
        let mut index = 0;
        while index < count {
            if !result[index] {
                index += 1;
                continue;
            }
            let mut end = index;
            while end + 1 < count && result[end + 1] {
                end += 1;
            }
            let length = end - index + 1;
            if length < min_run && index > 0 && end < count - 1 {
                for slot in &mut result[index..=end] {
                    *slot = false;
                }
                changed = true;
            }
            index = end + 1;
        }
        index = 0;
        while index < count {
            if result[index] {
                index += 1;
                continue;
            }
            let mut end = index;
            while end + 1 < count && !result[end + 1] {
                end += 1;
            }
            let length = end - index + 1;
            if length < min_off && index > 0 && end < count - 1 {
                for slot in &mut result[index..=end] {
                    *slot = true;
                }
                changed = true;
            }
            index = end + 1;
        }
        if !changed {
            break;
        }
    }
    result
}

fn quantile(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let pos = q * (sorted.len() - 1) as f64;
    let lower = pos.floor() as usize;
    let upper = pos.ceil() as usize;
    if lower == upper {
        sorted[lower]
    } else {
        sorted[lower] + (sorted[upper] - sorted[lower]) * (pos - lower as f64)
    }
}

fn schedule_heat_pump(
    data: &OptimizationInput,
    profile: &StrategyProfile,
    prices: &[f64],
) -> (Vec<f64>, Vec<bool>, Vec<String>) {
    let params = &data.params;
    let count = data.slots.len();
    let zeros = vec![0.0; count];
    let off = vec![false; count];
    let mut warnings = Vec::new();
    let thermal = match &data.thermal {
        Some(t) if params.heat_pump_enabled => t,
        Some(_) => {
            warnings.push("Warmtepomp ingeschakeld maar thermische toestand ontbreekt; pomp uit.".to_string());
            return (zeros, off, warnings);
        }
        None => {
            if params.heat_pump_enabled {
                warnings.push("Warmtepomp ingeschakeld maar thermische toestand ontbreekt; pomp uit.".to_string());
            }
            return (zeros, off, warnings);
        }
    };
    let mut max_power = params.heat_pump_max_w.max(0.0);
    let min_power = params.heat_pump_min_w.max(0.0);
    max_power = max_power.max(min_power);
    if max_power <= 0.0 {
        return (zeros, off, warnings);
    }

    let setpoint = thermal.setpoint_c;
    let band = profile.comfort_band_c.max(0.1);
    let lower = setpoint - band;
    let upper = setpoint + band;
    let outdoor = thermal.outdoor_temp_c.unwrap_or(DEFAULT_OUTDOOR_C);
    let mut temperature = thermal.indoor_temp_c.unwrap_or(setpoint);
    let cheap_threshold = quantile(prices, 0.35) + EPS;

    let mut on = vec![false; count];
    for index in 0..count {
        let dt_h = data.slots[index].duration_h;
        let temperature_off = temperature + dt_h / THERMAL_TAU_H * (outdoor - temperature);
        let comfort_risk = temperature_off < setpoint - 0.35 * band;
        let preheat = prices[index] <= cheap_threshold && temperature < setpoint + 0.2 * band;
        on[index] = comfort_risk || preheat;
        if on[index] {
            temperature = temperature
                + dt_h / THERMAL_TAU_H * (outdoor - temperature)
                + dt_h * max_power / THERMAL_CAPACITY_WH_PER_K;
        } else {
            temperature = temperature_off;
        }
    }

    let on = enforce_min_run_off(&on, params.heat_pump_min_run_slots, params.heat_pump_min_off_slots);
    let power: Vec<f64> = on.iter().map(|&o| if o { max_power } else { 0.0 }).collect();

    // Temperatuur na de definitieve schakelingen; alleen rapporteren.
    let mut temperature = thermal.indoor_temp_c.unwrap_or(setpoint);
    let mut violations = 0;
    for index in 0..count {
        let dt_h = data.slots[index].duration_h;
        temperature = temperature
            + dt_h / THERMAL_TAU_H * (outdoor - temperature)
            + dt_h * power[index] / THERMAL_CAPACITY_WH_PER_K;
        if temperature < lower - 1e-6 || temperature > upper + 1e-6 {
            violations += 1;
        }
    }
    if violations > 0 {
        warnings.push(format!(
            "Warmtepomp kan de temperatuurband niet in alle {violations} slots handhaven."
        ));
    }
    let _ = (lower, upper);
    (power, on, warnings)
}

/// Maak een veilig, deterministisch plan zonder MILP.
pub fn heuristic_plan(
    data: &OptimizationInput,
    strategy: hems_core::domain::StrategyName,
    reason: Option<&str>,
    warnings: Option<&[String]>,
) -> DispatchResult {
    let params = &data.params;
    let profile = strategy_profile(strategy, params);
    let count = data.slots.len();
    if count == 0 {
        let mut notes: Vec<String> = warnings.map(|w| w.to_vec()).unwrap_or_default();
        if let Some(reason) = reason {
            notes.push(reason.to_string());
        }
        return DispatchResult::empty(0, "heuristic-fallback", notes);
    }

    let mut notes: Vec<String> = warnings.map(|w| w.to_vec()).unwrap_or_default();
    if let Some(reason) = reason {
        notes.push(reason.to_string());
    }

    let dt_h: Vec<f64> = data.slots.iter().map(|s| s.duration_h).collect();
    let pv_w = as_float_array(&data.pv_w, count);
    let baseload_w = as_float_array(&data.baseload_w, count);
    let import_price: Vec<f64> = data
        .prices
        .iter()
        .map(|p| if p.import_eur_kwh.is_finite() { p.import_eur_kwh } else { 0.0 })
        .collect();
    let export_price: Vec<f64> = data
        .prices
        .iter()
        .map(|p| if p.export_eur_kwh.is_finite() { p.export_eur_kwh } else { 0.0 })
        .collect();
    let (max_import, max_export) = limits(params);
    let low_price = quantile(&import_price, 0.30);
    let high_price = quantile(&import_price, 0.70);

    // --- EV en warmtepomp vooraf plannen -------------------------------
    let ev_plan = plan_ev(data, &profile, &import_price);
    notes.extend(ev_plan.warnings.clone());
    let (mut hp_power_value, mut hp_on_value, hp_warnings) = schedule_heat_pump(data, &profile, &import_price);
    notes.extend(hp_warnings);
    let mut ev_power_value = ev_plan.power_w.clone();

    // Zekeringbewaking vóór de simulatie.
    let mut hp_limited = false;
    for index in 0..count {
        if baseload_w[index] + hp_power_value[index] > max_import + EPS {
            hp_power_value[index] = 0.0;
            hp_on_value[index] = false;
            hp_limited = true;
        }
    }
    if hp_limited {
        notes.push("Warmtepomp uitgeschakeld in slots waar baseload + pomp de zekering zou overschrijden.".to_string());
    }
    for index in 0..count {
        let headroom = (max_import - baseload_w[index] - hp_power_value[index]).max(0.0);
        if ev_power_value[index] > headroom + EPS {
            ev_power_value[index] = headroom;
            if ev_power_value[index] > 0.0 && ev_power_value[index] < ev_plan.min_power_w {
                ev_power_value[index] = 0.0;
            }
        }
    }

    // --- accu-instellingen --------------------------------------------
    let battery = data.battery.as_ref();
    let use_battery = battery.is_some() && params.battery_enabled;
    let grid_charge_allowed = params.battery_allow_grid_charge && params.battery_grid_charge_tax_ack;
    let mut soc_pct_value: Option<Vec<f64>> = None;
    let mut battery_charge_value = vec![0.0; count];
    let mut battery_discharge_value = vec![0.0; count];
    let mut soc_kwh = 0.0;
    let mut eta_charge = 1.0;
    let mut eta_discharge = 1.0;
    let mut capacity = 0.0;
    let mut max_charge = 0.0;
    let mut max_discharge = 0.0;
    let mut soc_min_kwh = 0.0;
    let mut soc_max_kwh = 0.0;
    let mut floor_kwh = 0.0;
    let mut reserve_floor_kwh = 0.0;
    let mut reserve_until: Option<chrono::DateTime<chrono::Utc>> = None;
    let start_pct;
    if let Some(battery) = battery {
        start_pct = clamp(battery.soc_pct, 0.0, 100.0);
        capacity = battery.capacity_kwh.max(0.1);
        let soc_min_pct = clamp(params.battery_min_soc_pct, 0.0, 100.0);
        let soc_max_pct = clamp(params.battery_max_soc_pct, soc_min_pct, 100.0);
        let reserve_pct = clamp(params.battery_reserve_soc_pct, soc_min_pct, soc_max_pct);
        let floor_pct = clamp(reserve_pct, soc_min_pct, soc_max_pct);
        soc_min_kwh = floor_pct / 100.0 * capacity;
        soc_max_kwh = soc_max_pct / 100.0 * capacity;
        floor_kwh = floor_pct / 100.0 * capacity;
        soc_kwh = clamp(start_pct, soc_min_pct, soc_max_pct) / 100.0 * capacity;
        if params.battery_reserve_until_pct > 0.0 {
            if let Some(until) = params.battery_reserve_until {
                reserve_until = Some(until);
                let reserve_pct = clamp(
                    params.battery_reserve_until_pct.min(start_pct),
                    soc_min_pct,
                    soc_max_pct,
                );
                reserve_floor_kwh = floor_kwh.max(reserve_pct / 100.0 * capacity);
            }
        }
        if use_battery {
            let efficiency = clamp(battery.efficiency, 0.05, 1.0);
            let round_trip_eta = efficiency.sqrt();
            eta_charge = clamp(battery.charge_efficiency.unwrap_or(round_trip_eta), 0.05, 1.0);
            eta_discharge = clamp(battery.discharge_efficiency.unwrap_or(round_trip_eta), 0.05, 1.0);
            max_charge = battery.max_charge_w.max(0.0);
            max_discharge = battery.max_discharge_w.max(0.0);
        }
        soc_pct_value = Some(vec![soc_kwh / capacity * 100.0; count]);
    } else {
        start_pct = 0.0;
    }

    // --- simulatie per slot -------------------------------------------
    let mut grid_import_value = vec![0.0; count];
    let mut grid_export_value = vec![0.0; count];
    let mut curtail_value = vec![0.0; count];
    let mut feasible = true;
    let mut fuse_note_added = false;
    let mut forced_export_note_added = false;

    for index in 0..count {
        let dt_slot = dt_h[index];
        if dt_slot <= EPS {
            continue;
        }
        let fixed_load = baseload_w[index] + hp_power_value[index];
        let pv_slot = pv_w[index];

        // 1. PV eerst naar de vaste lasten.
        let pv_to_fixed = pv_slot.min(fixed_load);
        let deficit = (fixed_load - pv_slot).max(0.0);
        let mut surplus = pv_slot - pv_to_fixed;

        // 2. PV-overschot naar de accu.
        let mut charge_pv = 0.0;
        if use_battery && surplus > EPS && max_charge > 0.0 && soc_kwh < soc_max_kwh - EPS {
            let room_kwh = (soc_max_kwh - soc_kwh).max(0.0);
            let max_by_room = room_kwh / (eta_charge * dt_slot / 1000.0);
            charge_pv = surplus.min(max_charge).min(max_by_room);
            surplus -= charge_pv;
        }

        // 3. Daarna de EV uit het resterende PV-overschot en anders uit het net.
        let ev_request = ev_power_value[index];
        let ev_from_pv = ev_request.min(surplus);
        surplus -= ev_from_pv;
        let ev_from_grid = ev_request - ev_from_pv;
        let mut need = deficit + ev_from_grid;

        // 4. Accu ontladen in dure slots.
        let mut discharge = 0.0;
        let mut effective_floor = floor_kwh;
        if let Some(until) = reserve_until {
            if data.slots[index].start < until {
                effective_floor = effective_floor.max(reserve_floor_kwh);
            }
        }
        if use_battery
            && max_discharge > 0.0
            && !profile.battery_no_discharge
            && import_price[index] >= high_price - EPS
            && soc_kwh > effective_floor + EPS
            && need > EPS
        {
            let deliverable_kwh = ((soc_kwh - effective_floor).max(0.0)) * eta_discharge;
            let max_by_energy = deliverable_kwh / (dt_slot / 1000.0);
            discharge = need.min(max_discharge).min(max_by_energy);
            let ev_can_charge = data
                .ev
                .as_ref()
                .map(|ev| ev.connected && ev.mode != "off")
                .unwrap_or(false);
            if !params.ev_allow_battery_support && ev_can_charge {
                // Geen accu naar de auto: de accu dekt alleen het huis
                // (baseload + warmtepomp), ook buiten geplande EV-blokken.
                discharge = discharge.min(deficit);
            }
            need -= discharge;
        }

        // 5. Accu laden uit het net in goedkope slots (alleen met expliciete ack).
        let mut charge_grid = 0.0;
        if use_battery
            && max_charge > 0.0
            && grid_charge_allowed
            && import_price[index] <= low_price + EPS
            && surplus <= EPS
            && discharge <= EPS
            && soc_kwh < soc_max_kwh - EPS
        {
            let room_kwh = (soc_max_kwh - soc_kwh).max(0.0);
            let max_by_room = room_kwh / (eta_charge * dt_slot / 1000.0);
            let headroom = (max_import - need).max(0.0);
            charge_grid = max_charge.min(max_by_room).min(headroom);
            need += charge_grid;
        }

        // 6. Zekeringbewaking en export/curtailment.
        if need > max_import + EPS {
            let cut = charge_grid.min(need - max_import);
            charge_grid -= cut;
            need -= cut;
        }
        if need > max_import + EPS {
            feasible = false;
            if !fuse_note_added {
                notes.push("Vaste last overschrijdt de zekering; import is begrensd en niet alle vraag is gedekt.".to_string());
                fuse_note_added = true;
            }
        }
        grid_import_value[index] = need.min(max_import);

        let mut export = surplus;
        if export > EPS {
            let effective_export_price = export_price[index] - profile.export_penalty_eur_kwh;
            if !params.allow_export {
                if !params.allow_curtailment {
                    notes.push("Export uitgeschakeld en curtailment niet toegestaan; PV-overschot geforceerd afgeregeld.".to_string());
                    forced_export_note_added = true;
                }
                curtail_value[index] += export;
                export = 0.0;
            } else if params.allow_curtailment && effective_export_price <= 0.0 {
                curtail_value[index] += export;
                export = 0.0;
            }
        }
        if export > max_export + EPS {
            let excess = export - max_export;
            if params.allow_curtailment {
                curtail_value[index] += excess;
                export = max_export;
            } else {
                feasible = false;
                if !forced_export_note_added {
                    notes.push("Export overschrijdt de exportslimiet zonder curtailment; limiet is hard afgedwongen.".to_string());
                    forced_export_note_added = true;
                }
                export = max_export;
            }
        }
        grid_export_value[index] = export;

        // 7. Accu-energie bijwerken.
        let charge_total = charge_pv + charge_grid;
        battery_charge_value[index] = charge_total;
        battery_discharge_value[index] = discharge;
        if use_battery {
            soc_kwh += eta_charge * charge_total * dt_slot / 1000.0 - discharge * dt_slot / 1000.0 / eta_discharge;
            soc_kwh = clamp(soc_kwh, soc_min_kwh, soc_max_kwh);
        }
        if let Some(soc_pct_value) = &mut soc_pct_value {
            soc_pct_value[index] = soc_kwh / capacity * 100.0;
        }
    }

    // --- EV-SoC en haalbaarheid ---------------------------------------
    let mut ev_soc_value: Option<Vec<f64>> = None;
    if ev_plan.active {
        let mut ev_soc_kwh = ev_plan.initial_soc_kwh;
        let mut values = vec![0.0; count];
        for index in 0..count {
            ev_soc_kwh += ev_plan.efficiency * ev_power_value[index] * dt_h[index] / 1000.0;
            ev_soc_kwh = clamp(ev_soc_kwh, 0.0, ev_plan.capacity_kwh);
            values[index] = ev_soc_kwh / ev_plan.capacity_kwh * 100.0;
        }
        let delivered_stored = ev_soc_kwh - ev_plan.initial_soc_kwh;
        if profile.ev_deadline_hard
            && ev_plan.required_stored_kwh > EPS
            && delivered_stored + 1e-5 < ev_plan.required_stored_kwh
        {
            feasible = false;
            notes.push("EV-doel is niet haalbaar binnen de deadline; maximaal veilig laadplan geleverd.".to_string());
        } else if ev_plan.required_stored_kwh > EPS && delivered_stored + 1e-5 < ev_plan.required_stored_kwh {
            notes.push("EV-doel is niet volledig gehaald; zacht doel.".to_string());
        }
        ev_soc_value = Some(values);
    } else if let Some(ev) = &data.ev {
        ev_soc_value = Some(vec![clamp(ev.soc_pct.unwrap_or(0.0), 0.0, 100.0); count]);
    }

    // Dedupliceer notes zoals Python `dict.fromkeys`.
    let mut seen = std::collections::HashSet::new();
    notes.retain(|n| seen.insert(n.clone()));

    let ev_connected: Vec<bool> = (0..count)
        .map(|i| ev_plan.connected[i] && ev_plan.active)
        .collect();

    DispatchResult {
        grid_import_w: grid_import_value,
        grid_export_w: grid_export_value,
        battery_charge_w: battery_charge_value,
        battery_discharge_w: battery_discharge_value,
        ev_power_w: ev_power_value,
        hp_power_w: hp_power_value,
        curtail_w: curtail_value,
        ev_connected,
        hp_on: hp_on_value,
        soc_pct: soc_pct_value,
        ev_soc_pct: ev_soc_value,
        feasible,
        solver: "heuristic-fallback".to_string(),
        warnings: notes,
    }
}
