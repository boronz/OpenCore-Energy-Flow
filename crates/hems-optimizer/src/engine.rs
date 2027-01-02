//! Orkestratie van de optimizer: MILP met heuristische fallback.
//!
//! De engine is de enige plek die beleid kiest (MILP of heuristiek), fouten
//! afvangt en het uiteindelijke [`Plan`] bouwt. Aanroepers krijgen nooit een
//! solver-exceptie te zien; bij problemen volgt een veilig plan met
//! waarschuwingen.

use crate::battery_policy::{annotate_battery_modes, apply_self_consumption_forecast};
use crate::heuristic::heuristic_plan;
use crate::milp::solve_milp;
use crate::strategies::{get_strategy, DispatchResult};
use hems_core::domain::{
    OptimizationInput, OptimizerStatus, Plan, PlanReason, PlanSlot, StrategyName,
};
use std::time::Instant;

/// Rond af op zes decimalen en vermijd negatief nul.
fn q(value: f64) -> f64 {
    let rounded = hems_core::domain::round_to(value, 6);
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn nonneg(value: f64) -> f64 {
    value.max(0.0)
}

fn fuse_limits(data: &OptimizationInput) -> (f64, f64) {
    let params = &data.params;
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

/// Kies een begrijpelijke reden voor de sturing in dit slot.
fn slot_reason(
    index: usize,
    data: &OptimizationInput,
    result: &DispatchResult,
    strategy: StrategyName,
) -> PlanReason {
    let import_w = nonneg(result.grid_import_w[index]);
    let export_w = nonneg(result.grid_export_w[index]);
    let charge_w = nonneg(result.battery_charge_w[index]);
    let discharge_w = nonneg(result.battery_discharge_w[index]);
    let ev_w = nonneg(result.ev_power_w[index]);
    let hp_w = nonneg(result.hp_power_w[index]);
    let curtail_w = nonneg(result.curtail_w[index]);
    let pv_w = data.pv_w.get(index).copied().unwrap_or(0.0);
    let baseload_w = data.baseload_w.get(index).copied().unwrap_or(0.0);

    if curtail_w > 1e-6 && export_w <= 1e-6 {
        return PlanReason::Curtail;
    }
    if charge_w > 1e-6 {
        if import_w > 1e-6 && pv_w <= baseload_w + 1e-6 {
            return PlanReason::GridCharge;
        }
        return PlanReason::SelfConsumption;
    }
    if discharge_w > 1e-6 {
        return PlanReason::Price;
    }
    if ev_w > 1e-6 {
        if strategy == StrategyName::SelfConsumption && pv_w > 0.0 {
            return PlanReason::SelfConsumption;
        }
        return PlanReason::Price;
    }
    if hp_w > 1e-6 {
        return PlanReason::Price;
    }
    if export_w > 1e-6 {
        if strategy == StrategyName::SelfConsumption {
            return PlanReason::SelfConsumption;
        }
        return PlanReason::Price;
    }
    let soc = result.soc_pct.as_ref().map(|v| v[index]);
    if let (Some(soc), Some(_battery)) = (soc, data.battery.as_ref()) {
        if soc <= data.params.battery_reserve_soc_pct + 0.05 {
            return PlanReason::Reserve;
        }
    }
    PlanReason::Idle
}

/// Zet een dispatch om naar het exacte domeinmodel [`Plan`].
fn build_plan(data: &OptimizationInput, result: &DispatchResult, solve_ms: f64) -> Plan {
    let params = &data.params;
    let strategy = params.strategy;
    let (max_import, max_export) = fuse_limits(data);
    let voltage = params.ev_voltage_v.max(1.0);
    let phases = params.ev_phases.max(1) as f64;
    let degradation = params.battery_degradation_eur_kwh.max(0.0);
    let mut plan_slots: Vec<PlanSlot> = Vec::new();
    for (index, (slot, price)) in data.slots.iter().zip(data.prices.iter()).enumerate() {
        let dt_h = slot.duration_h;
        let grid_import = q(nonneg(result.grid_import_w[index]).min(max_import));
        let grid_export = q(nonneg(result.grid_export_w[index]).min(max_export));
        let battery_charge = q(nonneg(result.battery_charge_w[index]));
        let battery_discharge = q(nonneg(result.battery_discharge_w[index]));
        let ev_power = q(nonneg(result.ev_power_w[index]));
        let hp_power = q(nonneg(result.hp_power_w[index]));
        let pv_at = data.pv_w.get(index).copied().unwrap_or(0.0);
        let curtail = q(nonneg(result.curtail_w[index]).min(pv_at.max(0.0)));
        let cost_eur = q(
            dt_h
                * (grid_import / 1000.0 * price.import_eur_kwh
                    - grid_export / 1000.0 * price.export_eur_kwh
                    + degradation * battery_discharge / 1000.0),
        );
        let soc_pct = result.soc_pct.as_ref().map(|v| q(nonneg(v[index])));
        let ev_soc_pct = result.ev_soc_pct.as_ref().map(|v| q(nonneg(v[index])));
        let mut ev_current = 0.0;
        if ev_power > 0.0 {
            ev_current = q(ev_power / (voltage * phases));
        }
        plan_slots.push(PlanSlot {
            start: slot.start,
            end: slot.end,
            grid_import_w: grid_import,
            grid_export_w: grid_export,
            battery_charge_w: battery_charge,
            battery_discharge_w: battery_discharge,
            battery_mode: "setpoint".to_string(),
            battery_reason: String::new(),
            ev_power_w: ev_power,
            ev_current_a: ev_current,
            ev_connected: result.ev_connected[index],
            hp_power_w: hp_power,
            hp_on: result.hp_on[index],
            curtail_w: curtail,
            soc_pct,
            ev_soc_pct,
            baseload_w: q(nonneg(data.baseload_w.get(index).copied().unwrap_or(0.0))),
            pv_w: q(nonneg(pv_at)),
            price_import_eur_kwh: q(price.import_eur_kwh),
            price_export_eur_kwh: q(price.export_eur_kwh),
            cost_eur,
            reason: slot_reason(index, data, result, strategy),
        });
    }
    let objective_eur = q(plan_slots.iter().map(|s| s.cost_eur).sum());
    let mut plan = Plan {
        plan_id: uuid::Uuid::now_v7().simple().to_string(),
        created_at: chrono::Utc::now(),
        strategy,
        horizon_start: data.slots[0].start,
        horizon_end: data.slots[data.slots.len() - 1].end,
        slots: plan_slots,
        objective_eur,
        solver: result.solver.clone(),
        solve_ms: q(solve_ms),
        feasible: result.feasible,
        warnings: dedup(&result.warnings),
    };
    annotate_battery_modes(&mut plan, data);
    // In zelfconsumptie regelt de omvormer de accu lokaal (CT-loop). De
    // optimizer zet daarom de setpoint-ontlading op nul; deze voorspelling
    // vult de CT-slots met het verwachte laad-/ontlaadgedrag en de bijbehorende
    // SOC-reeks, zodat het plan een realistische inschatting toont.
    apply_self_consumption_forecast(&mut plan, data);
    plan
}

fn dedup(values: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    values.iter().filter(|v| seen.insert((*v).clone())).cloned().collect()
}

fn empty_plan(data: &OptimizationInput, message: &str) -> Plan {
    let now = data.now;
    Plan {
        plan_id: uuid::Uuid::now_v7().simple().to_string(),
        created_at: chrono::Utc::now(),
        strategy: data.params.strategy,
        horizon_start: now,
        horizon_end: now,
        slots: Vec::new(),
        objective_eur: 0.0,
        solver: "none".to_string(),
        solve_ms: 0.0,
        feasible: false,
        warnings: vec![message.to_string()],
    }
}

/// Defensief leeg plan voor de modus `off`.
fn planner_off_plan(data: &OptimizationInput) -> Plan {
    empty_plan(data, "Planner staat uit; er is geen plan berekend.")
}

/// Laatste veilige redmiddel: geen flexibiliteit, import begrensd.
fn emergency_result(data: &OptimizationInput, message: &str) -> DispatchResult {
    let count = data.slots.len();
    let (max_import, _max_export) = fuse_limits(data);
    let grid_import: Vec<f64> = (0..count)
        .map(|i| nonneg(data.baseload_w.get(i).copied().unwrap_or(0.0)).min(max_import))
        .collect();
    let soc = data.battery.as_ref().map(|_| vec![data.battery.as_ref().unwrap().soc_pct.clamp(0.0, 100.0); count]);
    let ev_soc = data
        .ev
        .as_ref()
        .map(|_| vec![data.ev.as_ref().unwrap().soc_pct.unwrap_or(0.0).clamp(0.0, 100.0); count]);
    DispatchResult {
        grid_import_w: grid_import,
        grid_export_w: vec![0.0; count],
        battery_charge_w: vec![0.0; count],
        battery_discharge_w: vec![0.0; count],
        ev_power_w: vec![0.0; count],
        hp_power_w: vec![0.0; count],
        curtail_w: vec![0.0; count],
        ev_connected: vec![false; count],
        hp_on: vec![false; count],
        soc_pct: soc,
        ev_soc_pct: ev_soc,
        feasible: false,
        solver: "emergency-fallback".to_string(),
        warnings: vec![message.to_string()],
    }
}

/// Kies en voer de optimizer uit; nooit een fout naar de aanroeper.
pub struct OptimizerEngine;

impl OptimizerEngine {
    fn dispatch(&self, data: &OptimizationInput, strategy: StrategyName) -> DispatchResult {
        if !data.params.use_milp {
            return heuristic_plan(
                data,
                strategy,
                Some("MILP uitgeschakeld (use_milp=False); deterministische heuristiek gebruikt."),
                None,
            );
        }
        match solve_milp(data, strategy) {
            Ok(result) => result,
            Err(first_error) => {
                // Een hard laaddoel (dynamisch of kalibratie) kan in
                // zelfconsumptie onhaalbaar blijken doordat de CT-loop de accu
                // ondertussen ontlaadt of doordat PV/laadruimte ontbreekt.
                // Probeer het dan één keer met een zacht doel; zo blijft de
                // MILP bruikbaar en vermijden we een onnodige terugval op de
                // heuristiek.
                if data.params.battery_target_hard && data.params.battery_target_kwh > 0.0 {
                    let mut relaxed = data.clone();
                    relaxed.params.battery_target_hard = false;
                    if let Ok(mut result) = solve_milp(&relaxed, strategy) {
                        result.warnings.push(format!(
                            "Hard laaddoel onhaalbaar ({first_error}); doel versoepeld en opnieuw opgelost."
                        ));
                        return result;
                    }
                }
                let reason = format!(
                    "MILP niet bruikbaar ({first_error}); heuristische fallback met veilig plan."
                );
                heuristic_plan(data, strategy, Some(&reason), None)
            }
        }
    }

    /// Optimaliseer één horizon en geef altijd een [`Plan`] terug.
    pub fn optimize(&self, data: &OptimizationInput) -> Plan {
        let started = Instant::now();
        if data.slots.is_empty() {
            return empty_plan(data, "Lege horizon: geen slots om te optimaliseren.");
        }
        let Some(strategy) = get_strategy(data.params.strategy) else {
            return planner_off_plan(data);
        };
        let result = self.dispatch(data, strategy);
        let solve_ms = started.elapsed().as_secs_f64() * 1000.0;
        build_plan(data, &result, solve_ms)
    }

    /// Bouw een compacte statusregel voor de runtime/API.
    pub fn status(&self, plan: &Plan, interval_s: i64, dry_run: bool) -> OptimizerStatus {
        let now = chrono::Utc::now();
        OptimizerStatus {
            last_run: Some(now),
            next_run: Some(now + chrono::Duration::seconds(interval_s.max(0))),
            last_solve_ms: plan.solve_ms,
            solver: plan.solver.clone(),
            feasible: plan.feasible,
            objective_eur: plan.objective_eur,
            strategy: plan.strategy,
            error: if plan.feasible {
                String::new()
            } else {
                plan.warnings
                    .iter()
                    .take(2)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            },
            dry_run,
        }
    }
}

/// Modulefunctie met een nieuwe engine; de verwachte publieke ingang.
pub fn optimize(data: &OptimizationInput) -> Plan {
    OptimizerEngine.optimize(data)
}

/// Asynchrone variant die het rekenwerk in een blocking task uitvoert.
pub async fn optimize_async(data: OptimizationInput) -> Plan {
    let backup = data.clone();
    match tokio::task::spawn_blocking(move || OptimizerEngine.optimize(&data)).await {
        Ok(plan) => plan,
        Err(_) => empty_plan_fallback(backup),
    }
}

fn empty_plan_fallback(data: OptimizationInput) -> Plan {
    empty_plan(&data, "Optimizer-taak is mislukt; leeg plan geleverd.")
}

#[cfg(test)]
mod status_tests {
    use super::*;

    fn plan(feasible: bool, warnings: Vec<&str>) -> Plan {
        let now = chrono::Utc::now();
        Plan {
            plan_id: "test".to_string(),
            created_at: now,
            strategy: StrategyName::CostMinimization,
            horizon_start: now,
            horizon_end: now,
            slots: Vec::new(),
            objective_eur: 1.25,
            solver: "milp".to_string(),
            solve_ms: 12.5,
            feasible,
            warnings: warnings.into_iter().map(str::to_string).collect(),
        }
    }

    #[test]
    fn status_matches_python_runtime_fields() {
        let status = OptimizerEngine.status(&plan(true, vec!["melding"]), 900, false);
        assert_eq!(status.solver, "milp");
        assert_eq!(status.last_solve_ms, 12.5);
        assert_eq!(status.objective_eur, 1.25);
        assert_eq!(status.strategy, StrategyName::CostMinimization);
        assert_eq!(status.error, "");
        assert!(!status.dry_run);
        assert_eq!(
            status.next_run.unwrap() - status.last_run.unwrap(),
            chrono::Duration::seconds(900)
        );
    }

    #[test]
    fn infeasible_status_only_mentions_first_two_warnings() {
        let status = OptimizerEngine.status(
            &plan(false, vec!["eerste", "tweede", "derde"]),
            60,
            true,
        );
        assert_eq!(status.error, "eerste; tweede");
        assert!(status.dry_run);
        assert!(!status.feasible);
    }
}
