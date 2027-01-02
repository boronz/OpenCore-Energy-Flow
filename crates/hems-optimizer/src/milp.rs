//! Lineair MILP voor één MPC-horizon.
//!
//! Rust-port van `hems/core/optimizer/milp.py`. De doelfunctie en alle
//! randvoorwaarden zijn lineair; er wordt geen gemengd-integer kwadratisch
//! probleem aangeboden. Hulptemperaturen en zachte EV-tekorten zijn gewone
//! lineaire hulpvariabelen.
//!
//! Aannames (ongewijzigd t.o.v. Python):
//! * Vermogens zijn watt, energie kWh en tijdstippen UTC.
//! * De warmtepomp regelt alleen ruimteverwarming.
//! * De thermische constante (4000 Wh/K) en tijdconstante (96 h) zijn bewust
//!   eenvoudig en conservatief.

use crate::strategies::{strategy_profile, DispatchResult};
use good_lp::{
    variable, Constraint, Expression, ProblemVariables, Solution, SolverModel, WithMipGap,
    WithTimeLimit, highs,
};
use hems_core::domain::{OptimizationInput, TimeSlot};

pub const THERMAL_CAPACITY_WH_PER_K: f64 = 4000.0;
pub const THERMAL_TAU_H: f64 = 96.0;
pub const DEFAULT_OUTDOOR_C: f64 = 8.0;
pub const EPS: f64 = 1e-9;
/// Tie-break in de doelfunctie: binnen een vlak prijsplateau zijn veel
/// oplossingen even duur. Dit gewicht (ver onder elk betekenisvol
/// prijsverschil) breekt alleen gelijkspel: de accu laadt zo vroeg mogelijk
/// en ontlaadt zo laat mogelijk binnen gelijke prijzen.
pub const TIE_BREAK_EUR_KWH: f64 = 1e-5;

// Constraint-helpers: good_lp definieert leq/geq/eq op `Expression`, niet op
// `Variable`. Deze helpers maken de oversetting triviaal.
fn le(lhs: impl Into<Expression>, rhs: impl Into<Expression>) -> Constraint {
    lhs.into().leq(rhs.into())
}

fn ge(lhs: impl Into<Expression>, rhs: impl Into<Expression>) -> Constraint {
    lhs.into().geq(rhs.into())
}

fn eq(lhs: impl Into<Expression>, rhs: impl Into<Expression>) -> Constraint {
    lhs.into().eq(rhs.into())
}

struct Limits {
    max_import_w: f64,
    max_export_w: f64,
    fuse_w: f64,
}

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

fn finite(value: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

fn limits(params: &hems_core::domain::OptimizationParams) -> Limits {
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
    Limits {
        max_import_w: max_import,
        max_export_w: max_export,
        fuse_w,
    }
}

/// Verdeel een vermogen over fasen; onbekend/3-fase wordt gelijkmatig verdeeld.
fn phase_allocations(
    power: Expression,
    phase: Option<i64>,
    phases: i64,
    grid_phases: i64,
) -> Vec<Expression> {
    if grid_phases <= 1 {
        return vec![power];
    }
    if let Some(phase) = phase {
        if phases == 1 && (1..=grid_phases).contains(&phase) {
            return (0..grid_phases)
                .map(|index| {
                    if index == phase - 1 {
                        power.clone()
                    } else {
                        Expression::from(0.0)
                    }
                })
                .collect();
        }
    }
    vec![power / grid_phases as f64; grid_phases as usize]
}

fn battery_terminal_pct(params: &hems_core::domain::OptimizationParams) -> f64 {
    let min_pct = clamp(params.battery_min_soc_pct, 0.0, 100.0);
    let max_pct = clamp(params.battery_max_soc_pct, min_pct, 100.0);
    let reserve = clamp(params.battery_reserve_soc_pct, min_pct, max_pct);
    clamp(reserve, min_pct, max_pct)
}

/// Bepaal laadbare slots, deadline-index en horizonfractie.
///
/// Valt het vertrek buiten de horizon, dan wordt de benodigde energie naar
/// rato van de beschikbare horizontijd bepaald.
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
        let fraction = if total_s <= 0.0 {
            1.0
        } else {
            clamp(horizon_s / total_s, 0.0, 1.0)
        };
        return (vec![true; count], count as i64 - 1, fraction);
    }
    let eligible: Vec<bool> = slots.iter().map(|s| s.end <= departure).collect();
    let deadline = eligible.iter().rposition(|v| *v).map(|i| i as i64).unwrap_or(-1);
    (eligible, deadline, 1.0)
}

fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 0 {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    } else {
        sorted[mid]
    }
}

fn extract<S: Solution + ?Sized>(
    solution: &S,
    vars: &[good_lp::Variable],
) -> Result<Vec<f64>, crate::MilpFailure> {
    let mut values: Vec<f64> = vars.iter().map(|v| solution.value(*v)).collect();
    if !values.iter().all(|v| v.is_finite()) {
        return Err(crate::MilpFailure(
            "solver gaf niet-eindige variabelewaarden".into(),
        ));
    }
    for v in &mut values {
        if v.abs() < 1e-7 {
            *v = 0.0;
        }
        *v = v.max(0.0);
    }
    Ok(values)
}

fn soc_from_values(
    values: &[f64],
    capacity_kwh: f64,
    count: usize,
) -> Result<Vec<f64>, crate::MilpFailure> {
    if values.len() != count + 1 {
        return Err(crate::MilpFailure(
            "solver gaf een onverwachte SoC-vector".into(),
        ));
    }
    Ok(values[1..]
        .iter()
        .map(|v| clamp(v / capacity_kwh * 100.0, 0.0, 100.0))
        .collect())
}

/// Bouw en los het lineaire MILP op; gooi [`crate::MilpFailure`] bij falen.
pub fn solve_milp(
    data: &OptimizationInput,
    strategy: hems_core::domain::StrategyName,
) -> Result<DispatchResult, crate::MilpFailure> {
    let params = &data.params;
    let mut profile = strategy_profile(strategy, params);
    let count = data.slots.len();
    if count == 0 {
        return Ok(DispatchResult::empty(
            0,
            "highs",
            vec!["Lege horizon: geen slots om te optimaliseren.".to_string()],
        ));
    }

    let dt_h: Vec<f64> = data.slots.iter().map(|s| s.duration_h).collect();
    let pv_w = as_float_array(&data.pv_w, count);
    let baseload_w = as_float_array(&data.baseload_w, count);
    let import_price: Vec<f64> = data.prices.iter().map(|p| finite(p.import_eur_kwh)).collect();
    let export_price: Vec<f64> = data.prices.iter().map(|p| finite(p.export_eur_kwh)).collect();
    let limits = limits(params);
    let mut warnings: Vec<String> = Vec::new();

    let mut pb = ProblemVariables::new();
    let grid_import: Vec<_> = (0..count).map(|_| pb.add(variable().min(0.0))).collect();
    let grid_export: Vec<_> = (0..count).map(|_| pb.add(variable().min(0.0))).collect();
    let battery_charge: Vec<_> = (0..count).map(|_| pb.add(variable().min(0.0))).collect();
    let battery_discharge: Vec<_> = (0..count).map(|_| pb.add(variable().min(0.0))).collect();
    let ev_power: Vec<_> = (0..count).map(|_| pb.add(variable().min(0.0))).collect();
    let hp_power: Vec<_> = (0..count).map(|_| pb.add(variable().min(0.0))).collect();
    let curtail: Vec<_> = (0..count).map(|_| pb.add(variable().min(0.0))).collect();
    let grid_importing: Vec<_> = (0..count).map(|_| pb.add(variable().binary())).collect();
    let battery_charging_mode: Vec<_> = (0..count).map(|_| pb.add(variable().binary())).collect();
    let ev_on: Vec<_> = (0..count).map(|_| pb.add(variable().binary())).collect();
    let hp_on: Vec<_> = (0..count).map(|_| pb.add(variable().binary())).collect();
    let mut ev_full_power_w = 0.0;

    let mut constraints: Vec<Constraint> = Vec::new();

    // --- net en vermogensbalans ----------------------------------------
    let big_m = limits.max_import_w.max(limits.max_export_w).max(1.0);
    for i in 0..count {
        constraints.push(le(grid_import[i], limits.max_import_w));
        constraints.push(le(grid_export[i], limits.max_export_w));
        constraints.push(le(grid_import[i], big_m * grid_importing[i]));
        constraints.push(le(grid_export[i], big_m * (Expression::from(1.0) - grid_importing[i])));
        constraints.push(le(grid_export[i], pv_w[i] + battery_discharge[i]));
        constraints.push(le(curtail[i], pv_w[i]));
    }
    if !params.allow_export {
        for i in 0..count {
            constraints.push(eq(grid_export[i], 0.0));
        }
    } else if !params.battery_allow_export || profile.battery_no_export {
        // Alleen PV-overschot mag naar het net; de accu dekt uitsluitend
        // eigen verbruik.
        for i in 0..count {
            constraints.push(le(grid_export[i], pv_w[i]));
        }
    }
    if !params.allow_curtailment {
        for i in 0..count {
            constraints.push(eq(curtail[i], 0.0));
        }
    }
    for i in 0..count {
        let lhs = (grid_import[i] - grid_export[i])
            + (pv_w[i] - curtail[i])
            + battery_discharge[i];
        let rhs = baseload_w[i] + ev_power[i] + hp_power[i] + battery_charge[i];
        constraints.push(eq(lhs, rhs));
    }

    // --- accu -----------------------------------------------------------
    let battery = data.battery.clone();
    let use_battery =
        battery.is_some() && params.battery_enabled && battery.as_ref().unwrap().online;
    let mut soc_values: Option<Vec<good_lp::Variable>> = None;
    let mut terminal_floor_kwh = 0.0;
    let mut eta_discharge = 1.0;
    let mut soc_min_kwh = 0.0;
    let mut soc_max_kwh = 0.0;
    let mut min_pct = 0.0;
    let mut max_pct = 0.0;
    let mut capacity = 0.1f64;
    let mut grace_slots = 0usize;

    if let Some(battery) = battery.as_ref().filter(|_| use_battery) {
        capacity = battery.capacity_kwh.max(0.1);
        let efficiency = clamp(battery.efficiency, 0.05, 1.0);
        let round_trip_eta = efficiency.sqrt();
        let eta_charge = clamp(battery.charge_efficiency.unwrap_or(round_trip_eta), 0.05, 1.0);
        eta_discharge = clamp(battery.discharge_efficiency.unwrap_or(round_trip_eta), 0.05, 1.0);
        let max_charge = battery.max_charge_w.max(0.0);
        let max_discharge = battery.max_discharge_w.max(0.0);
        min_pct = clamp(params.battery_min_soc_pct, 0.0, 100.0);
        max_pct = clamp(params.battery_max_soc_pct, min_pct, 100.0);
        let terminal_pct = battery_terminal_pct(params);
        soc_min_kwh = min_pct / 100.0 * capacity;
        soc_max_kwh = max_pct / 100.0 * capacity;
        terminal_floor_kwh = terminal_pct / 100.0 * capacity;

        let soc_vars: Vec<_> = (0..=count).map(|_| pb.add(variable().min(0.0))).collect();

        // Een startsoc boven max_pct wordt niet geklemd: de planner ontlaadt
        // het surplus binnen een paar slots weer naar max_pct.
        let raw_start_pct = clamp(battery.soc_pct, min_pct, 100.0);
        let surplus_kwh = ((raw_start_pct - max_pct) / 100.0 * capacity).max(0.0);
        let soc_start_kwh;
        if surplus_kwh > 0.0 && max_discharge > 0.0 {
            soc_start_kwh = raw_start_pct / 100.0 * capacity;
            let discharge_per_slot_kwh =
                (max_discharge * dt_h[0] / 1000.0 * eta_discharge).max(0.01);
            grace_slots = (surplus_kwh / discharge_per_slot_kwh).ceil() as usize;
            grace_slots = grace_slots.min(count);
        } else {
            soc_start_kwh = clamp(raw_start_pct, min_pct, max_pct) / 100.0 * capacity;
            grace_slots = 0;
        }

        for i in 0..=count {
            constraints.push(ge(soc_vars[i], soc_min_kwh));
        }
        constraints.push(eq(soc_vars[0], soc_start_kwh));
        constraints.push(ge(soc_vars[count], terminal_floor_kwh));
        for i in 0..count {
            constraints.push(le(battery_charge[i], max_charge * battery_charging_mode[i]));
            constraints.push(le(
                battery_discharge[i],
                max_discharge * (Expression::from(1.0) - battery_charging_mode[i]),
            ));
            let lhs = soc_vars[i + 1].clone();
            let rhs = soc_vars[i].clone()
                + (eta_charge * battery_charge[i] - battery_discharge[i] / eta_discharge)
                    * dt_h[i]
                    / 1000.0;
            constraints.push(eq(lhs, rhs));
        }
        if grace_slots > 0 {
            for i in grace_slots..=count {
                constraints.push(le(soc_vars[i], soc_max_kwh));
            }
        } else {
            for i in 0..=count {
                constraints.push(le(soc_vars[i], soc_max_kwh));
            }
        }
        if profile.battery_no_discharge {
            // Eigen verbruik wordt door de omvormer zelf geregeld.
            for i in 0..count {
                constraints.push(eq(battery_discharge[i], 0.0));
            }
        }
        let reserve_until_pct = clamp(params.battery_reserve_until_pct, 0.0, 100.0);
        if reserve_until_pct > 0.0 {
            if let Some(until) = params.battery_reserve_until {
                let floor_kwh = reserve_until_pct.min(raw_start_pct) / 100.0 * capacity;
                for (reserve_index, slot) in data.slots.iter().enumerate() {
                    if slot.start >= until {
                        break;
                    }
                    constraints.push(ge(soc_vars[reserve_index + 1], floor_kwh));
                }
            }
        }
        let grid_charge_allowed = params.battery_allow_grid_charge && params.battery_grid_charge_tax_ack;
        if !grid_charge_allowed {
            // Geen netladen: laden mag alleen uit PV-overschot komen.
            for i in 0..count {
                constraints.push(le(battery_charge[i], pv_w[i]));
            }
        } else {
            let caps: Vec<f64> = [
                params.battery_max_charge_price_eur_kwh,
                params.battery_target_max_price_eur_kwh,
            ]
            .into_iter()
            .filter(|v| *v > 0.0)
            .collect();
            if !caps.is_empty() {
                let cap = caps.into_iter().fold(f64::INFINITY, f64::min);
                for i in 0..count {
                    let allowed = if import_price[i] <= cap + 1e-9 { 1.0 } else { 0.0 };
                    constraints.push(le(battery_charge[i], pv_w[i] + max_charge * allowed));
                }
            }
        }
        soc_values = Some(soc_vars);
    } else {
        for i in 0..count {
            constraints.push(eq(battery_charge[i], 0.0));
            constraints.push(eq(battery_discharge[i], 0.0));
        }
    }

    let degradation_cost = params.battery_degradation_eur_kwh.max(0.0);
    let mut terminal_value_eur_kwh = 0.0;
    if soc_values.is_some() {
        terminal_value_eur_kwh = match params.battery_terminal_value_eur_kwh {
            None => {
                let start = import_price.len().saturating_sub(4);
                let recent = &import_price[start..];
                (median(recent) * eta_discharge - degradation_cost).max(0.0)
            }
            Some(v) => v.max(0.0),
        };
    }

    // --- EV -------------------------------------------------------------
    let ev = data.ev.clone();
    let mut use_ev = ev.is_some() && params.ev_enabled && ev.as_ref().map(|e| e.connected).unwrap_or(false);
    let mut ev_soc_vars: Option<Vec<good_lp::Variable>> = None;
    let mut ev_soc_pct_values: Option<Vec<f64>> = None;
    let mut ev_connected_values = vec![false; count];
    let mut ev_deficit_var: Option<good_lp::Variable> = None;
    let mut ev_soft_penalty = 0.0;

    if let Some(ev) = ev.as_ref().filter(|_| use_ev) {
        let mut capacity_ev = params.ev_battery_capacity_kwh;
        if capacity_ev <= 0.0 {
            capacity_ev = ev.battery_capacity_kwh.max(0.1);
        }
        capacity_ev = capacity_ev.max(0.1);
        let eta_ev = clamp(params.ev_charge_efficiency, 0.05, 1.0);
        let soc_start_pct = clamp(ev.soc_pct.unwrap_or(0.0), 0.0, 100.0);
        let target_pct = clamp(params.ev_target_soc_pct, 0.0, 100.0);
        let max_power =
            (params.ev_max_current_a * params.ev_voltage_v * params.ev_phases.max(1) as f64).max(0.0);
        let mut min_power =
            (params.ev_min_current_a * params.ev_voltage_v * params.ev_phases.max(1) as f64).max(0.0);
        if max_power <= 0.0 {
            use_ev = false;
        } else {
            min_power = min_power.min(max_power);
            ev_full_power_w = max_power;
            let (eligible, deadline, fraction) = eligible_ev_slots(&data.slots, ev.departure);
            ev_connected_values = eligible.clone();
            for i in 0..count {
                if !eligible[i] {
                    constraints.push(eq(ev_power[i], 0.0));
                    constraints.push(eq(ev_on[i], 0.0));
                }
            }
            for i in 0..count {
                constraints.push(le(ev_power[i], max_power * ev_on[i]));
                constraints.push(ge(ev_power[i], min_power * ev_on[i]));
            }
            let minimum_pct = if ev.soc_pct.is_some() {
                clamp(params.ev_minimum_soc_pct, 0.0, 100.0)
            } else {
                0.0
            };
            let minimum_stored = ((minimum_pct - soc_start_pct) / 100.0 * capacity_ev).max(0.0);
            if minimum_stored > 1e-6 && max_power > 0.0 {
                // Tibber/externe slimladers laden bij aansluiten onder de
                // minimum-SoC direct op vol vermogen, ongeacht de prijs.
                let mut remaining_minimum = minimum_stored;
                for i in 0..count {
                    if !eligible[i] {
                        continue;
                    }
                    let slot_energy = max_power * eta_ev * dt_h[i] / 1000.0;
                    if slot_energy <= 0.0 {
                        continue;
                    }
                    constraints.push(eq(ev_power[i], max_power));
                    constraints.push(eq(ev_on[i], 1.0));
                    remaining_minimum -= slot_energy;
                    if remaining_minimum <= 1e-9 {
                        break;
                    }
                }
                warnings.push(format!(
                    "EV onder minimum-SoC: direct laden tot {minimum_pct:.0}% meegenomen in de planning."
                ));
            }
            let soc_start_kwh_ev = soc_start_pct / 100.0 * capacity_ev;
            let needed_stored = ((target_pct - soc_start_pct) / 100.0 * capacity_ev).max(0.0);
            let required_stored = needed_stored * fraction;
            let ev_soc: Vec<_> = (0..=count).map(|_| pb.add(variable().min(0.0))).collect();
            for i in 0..=count {
                constraints.push(le(ev_soc[i], capacity_ev));
            }
            constraints.push(eq(ev_soc[0], soc_start_kwh_ev));
            for i in 0..count {
                let lhs = ev_soc[i + 1].clone();
                let rhs = ev_soc[i].clone() + eta_ev * ev_power[i] * dt_h[i] / 1000.0;
                constraints.push(eq(lhs, rhs));
            }

            let delivered: Expression = if deadline >= 0 {
                ev_soc[(deadline + 1) as usize].clone() - soc_start_kwh_ev
            } else {
                Expression::from(0.0)
            };
            let max_deliverable_stored: f64 = (0..count)
                .filter(|i| eligible[*i])
                .map(|i| max_power * eta_ev * dt_h[i] / 1000.0)
                .sum();
            if profile.ev_deadline_hard && required_stored > max_deliverable_stored + 1e-6 {
                // Een onhaalbare harde EV-deadline mag de hele MILP niet
                // infeasible maken: zacht doel + melding.
                profile.ev_deadline_hard = false;
                warnings.push(format!(
                    "EV-doel niet haalbaar binnen de deadline: maximaal {max_deliverable_stored:.1} kWh beschikbaar, {required_stored:.1} kWh nodig; zacht doel gebruikt."
                ));
            }
            if profile.ev_deadline_hard {
                constraints.push(ge(delivered, required_stored));
            } else {
                let deficit = pb.add(variable().min(0.0));
                constraints.push(ge(deficit, required_stored - delivered));
                ev_deficit_var = Some(deficit);
                ev_soft_penalty = profile.ev_soft_penalty_eur_kwh;
            }
            ev_soc_vars = Some(ev_soc);
        }
    }
    if !use_ev {
        for i in 0..count {
            constraints.push(eq(ev_power[i], 0.0));
            constraints.push(eq(ev_on[i], 0.0));
        }
        if let Some(ev) = &ev {
            ev_soc_pct_values = Some(vec![clamp(ev.soc_pct.unwrap_or(0.0), 0.0, 100.0); count]);
        }
    }

    let ev_can_charge = ev
        .as_ref()
        .map(|state| state.connected && state.mode != "off")
        .unwrap_or(false);
    if use_battery && !params.ev_allow_battery_support && ev_can_charge {
        // Geen accu naar de auto: zolang de auto kan laden mag de accu
        // maximaal het huis (baseload + warmtepomp) voeden. Dit geldt ook
        // buiten geplande EV-laadblokken (bijv. fast/pv/manual laden), want
        // een CT-loop of setpoint kan anders alsnog de EV voeden.
        for i in 0..count {
            let lhs = battery_discharge[i].clone();
            let rhs = baseload_w[i] + hp_power[i];
            constraints.push(le(lhs, rhs));
        }
    }

    // --- warmtepomp en thermisch RC-model -------------------------------
    let thermal = data.thermal.clone();
    let mut use_hp = params.heat_pump_enabled && thermal.is_some();
    let mut low_slack_vars: Vec<good_lp::Variable> = Vec::new();
    let mut high_slack_vars: Vec<good_lp::Variable> = Vec::new();
    let mut thermal_penalty = 0.0;
    if params.heat_pump_enabled && thermal.is_none() {
        warnings.push("Warmtepomp ingeschakeld maar thermische toestand ontbreekt; pomp uit.".to_string());
    }
    if let Some(thermal) = thermal.as_ref().filter(|_| use_hp) {
        let min_hp = params.heat_pump_min_w.max(0.0);
        let max_hp = params.heat_pump_max_w.max(min_hp);
        if max_hp <= 0.0 {
            use_hp = false;
        } else {
            for i in 0..count {
                constraints.push(le(hp_power[i], max_hp * hp_on[i]));
                constraints.push(ge(hp_power[i], min_hp * hp_on[i]));
            }
            // Minimum aan/uit-tijden met alleen de binaire variabele.
            let min_run = params.heat_pump_min_run_slots.max(0) as usize;
            let min_off = params.heat_pump_min_off_slots.max(0) as usize;
            for slot in 0..count {
                for offset in 1..min_run {
                    if slot + offset < count {
                        let start_expr: Expression = if slot == 0 {
                            if thermal.on {
                                Expression::from(0.0)
                            } else {
                                Expression::from(hp_on[0].clone())
                            }
                        } else {
                            Expression::from(hp_on[slot].clone()) - Expression::from(hp_on[slot - 1].clone())
                        };
                        constraints.push(le(start_expr, hp_on[slot + offset]));
                    }
                }
                for offset in 1..min_off {
                    if slot + offset < count {
                        let shut_expr: Expression = if slot == 0 {
                            if thermal.on {
                                Expression::from(1.0) - Expression::from(hp_on[0].clone())
                            } else {
                                Expression::from(0.0)
                            }
                        } else {
                            Expression::from(hp_on[slot - 1].clone()) - Expression::from(hp_on[slot].clone())
                        };
                        constraints.push(le(shut_expr, Expression::from(1.0) - hp_on[slot + offset]));
                    }
                }
            }
            let indoor_start = thermal.indoor_temp_c.unwrap_or(thermal.setpoint_c);
            let outdoor = thermal.outdoor_temp_c.unwrap_or(DEFAULT_OUTDOOR_C);
            let band = profile.comfort_band_c.max(0.1);
            let setpoint = thermal.setpoint_c;
            let lower = setpoint - band;
            let upper = setpoint + band;
            let temperature: Vec<_> = (0..=count).map(|_| pb.add(variable())).collect();
            constraints.push(eq(temperature[0], indoor_start));
            for i in 0..count {
                let lhs = temperature[i + 1].clone();
                let rhs = temperature[i].clone()
                    + dt_h[i] / THERMAL_TAU_H * (outdoor - temperature[i].clone())
                    + dt_h[i] * hp_power[i] / THERMAL_CAPACITY_WH_PER_K;
                constraints.push(eq(lhs, rhs));
            }
            let low_slack: Vec<_> = (0..count).map(|_| pb.add(variable().min(0.0))).collect();
            let high_slack: Vec<_> = (0..count).map(|_| pb.add(variable().min(0.0))).collect();
            for i in 0..count {
                constraints.push(ge(low_slack[i].clone(), lower - temperature[i + 1].clone()));
                constraints.push(ge(high_slack[i].clone(), temperature[i + 1].clone() - upper));
            }
            low_slack_vars = low_slack;
            high_slack_vars = high_slack;
            thermal_penalty = profile.thermal_soft_penalty_eur_k_dt;
        }
    }
    if !use_hp {
        for i in 0..count {
            constraints.push(eq(hp_power[i], 0.0));
            constraints.push(eq(hp_on[i], 0.0));
        }
    }

    // --- per-fase zekeringbewaking --------------------------------------
    if params.grid_phases > 1 {
        let phase_fuse_w =
            ((params.grid_fuse_a - params.grid_safety_margin_a) * params.grid_voltage_v).max(0.0);
        let phase_import_limit = phase_fuse_w.min(limits.max_import_w);
        let phase_export_limit = phase_fuse_w.min(limits.max_export_w);
        let phases = params.grid_phases as usize;
        let mut phase_ok = true;
        if use_ev {
            if let Some(ev) = &ev {
                let ev_phases = ev.phases.max(1);
                if ev_phases == 1 && ev.phase.is_none() {
                    phase_ok = false;
                    warnings.push("Per-fase optimalisatie overgeslagen: fase van enkelfase-EV onbekend.".to_string());
                }
            }
        }
        if phase_ok {
            let battery_phase = if use_battery {
                data.battery.as_ref().and_then(|b| b.phase)
            } else {
                None
            };
            let hp_phase = if use_hp {
                data.thermal.as_ref().and_then(|t| t.phase)
            } else {
                None
            };
            for i in 0..count {
                let ev_alloc: Vec<Expression> = if use_ev {
                    if let Some(ev) = &ev {
                        phase_allocations(
                            ev_power[i].clone().into(),
                            ev.phase,
                            ev.phases.max(1),
                            params.grid_phases,
                        )
                    } else {
                        vec![Expression::from(0.0); phases]
                    }
                } else {
                    vec![Expression::from(0.0); phases]
                };
                let battery_alloc: Vec<Expression> = phase_allocations(
                    battery_charge[i].clone().into(),
                    battery_phase,
                    if battery_phase.is_some() { 1 } else { params.grid_phases },
                    params.grid_phases,
                );
                let discharge_alloc: Vec<Expression> = phase_allocations(
                    battery_discharge[i].clone().into(),
                    battery_phase,
                    if battery_phase.is_some() { 1 } else { params.grid_phases },
                    params.grid_phases,
                );
                let hp_alloc: Vec<Expression> = if use_hp {
                    phase_allocations(
                        hp_power[i].clone().into(),
                        hp_phase,
                        if hp_phase.is_some() { 1 } else { params.grid_phases },
                        params.grid_phases,
                    )
                } else {
                    vec![Expression::from(0.0); phases]
                };
                for index in 0..phases {
                    let phase_pv = (pv_w[i] - curtail[i]) / params.grid_phases as f64;
                    let phase_base = baseload_w[i] / params.grid_phases as f64;
                    let phase_net = phase_base
                        + ev_alloc[index].clone()
                        + hp_alloc[index].clone()
                        + battery_alloc[index].clone()
                        - phase_pv
                        - discharge_alloc[index].clone();
                    constraints.push(le(phase_net.clone(), phase_import_limit));
                    constraints.push(ge(phase_net, -phase_export_limit));
                }
            }
        }
    }

    // --- accu-doel (kalibratie/taak) ------------------------------------
    let mut target_slack: Option<good_lp::Variable> = None;
    let mut target_index: Option<usize> = None;
    let mut post_target_slack: Option<Vec<good_lp::Variable>> = None;
    if let Some(soc_vars) = &soc_values {
        if use_battery && params.battery_target_kwh > 0.0 && params.battery_target_index.is_some() {
            let idx = params.battery_target_index.unwrap().clamp(0, count as i64) as usize;
            target_index = Some(idx);
            if params.battery_target_hard {
                constraints.push(ge(soc_vars[idx], params.battery_target_kwh));
            } else {
                let slack = pb.add(variable().min(0.0));
                constraints.push(ge(soc_vars[idx].clone() + slack, params.battery_target_kwh));
                target_slack = Some(slack);
            }
        }
        if let Some(idx) = target_index {
            if let Some(post_max_pct) = params.battery_post_target_max_soc_pct {
                let post_max_pct = clamp(post_max_pct, min_pct, max_pct);
                let post_max_kwh = post_max_pct / 100.0 * capacity;
                if post_max_kwh < soc_max_kwh - 1e-9 {
                    let grace = params.battery_post_target_grace_slots.max(0) as usize;
                    let cap_point = (idx + grace.max(1)).min(count);
                    if cap_point <= count {
                        let slack: Vec<_> =
                            (cap_point..=count).map(|_| pb.add(variable().min(0.0))).collect();
                        for (offset, s) in slack.iter().enumerate() {
                            constraints.push(le(
                                soc_vars[cap_point + offset].clone(),
                                post_max_kwh + s.clone(),
                            ));
                        }
                        post_target_slack = Some(slack);
                    }
                }
            }
        }
    }

    // --- doelfunctie (volledig lineair) --------------------------------
    let kwh_factor: Vec<f64> = dt_h.iter().map(|v| v / 1000.0).collect();
    let mut objective: Expression = Expression::from(0.0);
    for i in 0..count {
        objective = objective + kwh_factor[i] * import_price[i] * grid_import[i];
        objective = objective - kwh_factor[i] * export_price[i] * grid_export[i];
        objective = objective + kwh_factor[i] * profile.export_penalty_eur_kwh * grid_export[i];
        objective = objective + kwh_factor[i] * degradation_cost * battery_discharge[i];
    }
    if let Some(soc_vars) = &soc_values {
        if terminal_value_eur_kwh > 0.0 {
            objective = objective - terminal_value_eur_kwh * (soc_vars[count].clone() - terminal_floor_kwh);
        }
    }
    if let Some(slack) = &target_slack {
        objective = objective + params.battery_target_penalty_eur_kwh * slack.clone();
    }
    if let Some(slacks) = &post_target_slack {
        // post_target_slack is in kWh (niet in W), dus geen kwh_factor.
        for s in slacks {
            objective = objective + params.soft_constraint_penalty_eur_kwh * s.clone();
        }
    }
    let full_power_penalty = if params.prefer_full_power {
        params.full_power_penalty_eur_kwh.max(0.0)
    } else {
        0.0
    };
    if full_power_penalty > 0.0 && use_ev && ev_full_power_w > 0.0 {
        // Alleen de EV kent een volledige-blokvoorkeur.
        for i in 0..count {
            let ev_partial_w = ev_full_power_w * ev_on[i] - ev_power[i];
            objective = objective + full_power_penalty * kwh_factor[i] * ev_partial_w;
        }
    }
    if use_battery {
        for i in 0..count {
            objective = objective + TIE_BREAK_EUR_KWH * kwh_factor[i] * (i as f64) * battery_charge[i];
            objective = objective - TIE_BREAK_EUR_KWH * kwh_factor[i] * (i as f64) * battery_discharge[i];
        }
    }
    if let Some(deficit) = &ev_deficit_var {
        objective = objective + ev_soft_penalty * deficit.clone();
    }
    if !low_slack_vars.is_empty() {
        for i in 0..count {
            objective = objective
                + thermal_penalty * dt_h[i] * (low_slack_vars[i].clone() + high_slack_vars[i].clone());
        }
    }

    // --- oplossen --------------------------------------------------------
    // HiGHS-noemen de MIP-gap `mip_rel_gap`; good_lp's WithMipGap/WithTimeLimit
    // stellen deze in op solvers die ze ondersteunen.
    let time_limit = params.time_limit_s.max(0.1);
    let mip_gap = clamp(params.mip_gap, 0.0, 1.0);
    let mut model = pb.minimise(objective).using(highs);
    for constraint in constraints {
        model = model.with(constraint);
    }
    let model = model
        .with_time_limit(time_limit)
        .with_mip_gap(mip_gap as f32)
        .map_err(|e| crate::MilpFailure(format!("MIP-gap instellen mislukt: {e}")))?;

    let solution = match model.solve() {
        Ok(solution) => solution,
        Err(err) => return Err(crate::MilpFailure(format!("MILP-status {err}"))),
    };

    // --- oplossing extraheren ------------------------------------------
    let mut grid_import_value = extract(&solution, &grid_import)?;
    let mut grid_export_value = extract(&solution, &grid_export)?;
    let mut battery_charge_value = extract(&solution, &battery_charge)?;
    let mut battery_discharge_value = extract(&solution, &battery_discharge)?;
    let mut ev_power_value = extract(&solution, &ev_power)?;
    let mut hp_power_value = extract(&solution, &hp_power)?;
    let curtail_value = extract(&solution, &curtail)?;
    let hp_on_bools: Vec<bool> = hp_on.iter().map(|v| solution.value(*v) > 0.5).collect();
    let hp_on_value: Vec<bool> = hp_on_bools
        .iter()
        .zip(hp_power_value.iter())
        .map(|(&b, &p)| b && p > 1e-6)
        .collect();

    // Numerieke marge: nooit gelijktijdig importeren/exporteren of laden/ontladen.
    for i in 0..count {
        let both_grid = grid_import_value[i].min(grid_export_value[i]);
        grid_import_value[i] = (grid_import_value[i] - both_grid).max(0.0);
        grid_export_value[i] = (grid_export_value[i] - both_grid).max(0.0);
        let both_battery = battery_charge_value[i].min(battery_discharge_value[i]);
        battery_charge_value[i] = (battery_charge_value[i] - both_battery).max(0.0);
        battery_discharge_value[i] = (battery_discharge_value[i] - both_battery).max(0.0);
        if ev_power_value[i] < 1e-3 {
            ev_power_value[i] = 0.0;
        }
        if hp_power_value[i] < 1e-3 {
            hp_power_value[i] = 0.0;
        }
    }

    let mut soc_pct = None;
    if let (Some(soc_vars), Some(battery)) = (&soc_values, battery.as_ref()) {
        let values: Vec<f64> = soc_vars.iter().map(|v| solution.value(*v)).collect();
        soc_pct = Some(soc_from_values(&values, battery.capacity_kwh.max(0.1), count)?);
    } else if let Some(battery) = battery.as_ref() {
        soc_pct = Some(vec![clamp(battery.soc_pct, 0.0, 100.0); count]);
    }

    if use_ev {
        if let (Some(ev_soc), Some(ev)) = (&ev_soc_vars, ev.as_ref()) {
            let capacity_ev = if params.ev_battery_capacity_kwh > 0.0 {
                params.ev_battery_capacity_kwh
            } else {
                ev.battery_capacity_kwh.max(0.1)
            };
            let values: Vec<f64> = ev_soc.iter().map(|v| solution.value(*v)).collect();
            ev_soc_pct_values = Some(soc_from_values(&values, capacity_ev.max(0.1), count)?);
        }
    }
    if ev_soc_pct_values.is_none() {
        if let Some(ev) = ev.as_ref() {
            ev_soc_pct_values = Some(vec![clamp(ev.soc_pct.unwrap_or(0.0), 0.0, 100.0); count]);
        }
    }

    if let Some(deficit) = ev_deficit_var {
        let deficit_value = solution.value(deficit);
        if deficit_value > 1e-6 {
            warnings.push("EV-doel niet volledig gehaald binnen de deadline (zacht doel).".to_string());
        }
    }

    Ok(DispatchResult {
        grid_import_w: grid_import_value,
        grid_export_w: grid_export_value,
        battery_charge_w: battery_charge_value,
        battery_discharge_w: battery_discharge_value,
        ev_power_w: ev_power_value,
        hp_power_w: hp_power_value,
        curtail_w: curtail_value,
        ev_connected: ev_connected_values,
        hp_on: hp_on_value,
        soc_pct,
        ev_soc_pct: ev_soc_pct_values,
        feasible: true,
        solver: "highs".to_string(),
        warnings,
    })
}
