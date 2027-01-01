//! Plan-versus-werkelijkheid evaluatie per kwartier.
//!
//! Rust-port van `hems/core/evaluation.py`. De evaluator vergelijkt de
//! energiehoeveelheden en kosten uit een opgeslagen plan met de afgesloten
//! grootboekintervallen; het is een pure functie op twee databronnen.

use crate::domain::{round_to, Plan};
use crate::timeutil::parse_datetime;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanEvaluationSlot {
    pub start: DateTime<Utc>,
    #[serde(default)]
    pub planned_import_kwh: f64,
    #[serde(default)]
    pub actual_import_kwh: f64,
    #[serde(default)]
    pub planned_export_kwh: f64,
    #[serde(default)]
    pub actual_export_kwh: f64,
    #[serde(default)]
    pub planned_battery_charge_kwh: f64,
    #[serde(default)]
    pub actual_battery_charge_kwh: f64,
    #[serde(default)]
    pub planned_battery_discharge_kwh: f64,
    #[serde(default)]
    pub actual_battery_discharge_kwh: f64,
    #[serde(default)]
    pub planned_cost_eur: f64,
    #[serde(default)]
    pub actual_cost_eur: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanEvaluation {
    pub plan_id: String,
    pub horizon_start: DateTime<Utc>,
    pub horizon_end: DateTime<Utc>,
    #[serde(default)]
    pub total_slots: i64,
    #[serde(default)]
    pub evaluated_slots: i64,
    #[serde(default)]
    pub coverage_pct: f64,
    #[serde(default)]
    pub planned_import_kwh: f64,
    #[serde(default)]
    pub actual_import_kwh: f64,
    #[serde(default)]
    pub planned_export_kwh: f64,
    #[serde(default)]
    pub actual_export_kwh: f64,
    #[serde(default)]
    pub planned_battery_charge_kwh: f64,
    #[serde(default)]
    pub actual_battery_charge_kwh: f64,
    #[serde(default)]
    pub planned_battery_discharge_kwh: f64,
    #[serde(default)]
    pub actual_battery_discharge_kwh: f64,
    #[serde(default)]
    pub planned_cost_eur: f64,
    #[serde(default)]
    pub actual_cost_eur: f64,
    #[serde(default)]
    pub cost_delta_eur: f64,
    #[serde(default)]
    pub import_mae_kwh: f64,
    #[serde(default)]
    pub export_mae_kwh: f64,
    #[serde(default)]
    pub battery_charge_mae_kwh: f64,
    #[serde(default)]
    pub battery_discharge_mae_kwh: f64,
    #[serde(default)]
    pub slots: Vec<PlanEvaluationSlot>,
    #[serde(default)]
    pub notes: Vec<String>,
}

fn kwh(value: Option<&Value>) -> f64 {
    value
        .and_then(Value::as_f64)
        .map(|value| value.max(0.0))
        .unwrap_or(0.0)
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        round_to(values.iter().sum::<f64>() / values.len() as f64, 6)
    }
}

/// Vergelijk een plan met de afgesloten kwartierintervallen.
pub fn evaluate_plan(plan: &Plan, intervals: &[Map<String, Value>]) -> PlanEvaluation {
    let mut actual_by_start: HashMap<DateTime<Utc>, &Map<String, Value>> = HashMap::new();
    for row in intervals {
        let Some(raw) = row.get("interval_start").and_then(Value::as_str) else {
            continue;
        };
        let Ok(start) = parse_datetime(raw) else {
            continue;
        };
        actual_by_start.insert(start, row);
    }

    let mut slot_evaluations: Vec<PlanEvaluationSlot> = Vec::new();
    let mut planned_import = 0.0;
    let mut planned_export = 0.0;
    let mut planned_charge = 0.0;
    let mut planned_discharge = 0.0;
    let mut planned_cost = 0.0;
    let mut actual_import = 0.0;
    let mut actual_export = 0.0;
    let mut actual_charge = 0.0;
    let mut actual_discharge = 0.0;
    let mut actual_cost = 0.0;
    let mut import_errors: Vec<f64> = Vec::new();
    let mut export_errors: Vec<f64> = Vec::new();
    let mut charge_errors: Vec<f64> = Vec::new();
    let mut discharge_errors: Vec<f64> = Vec::new();

    for slot in &plan.slots {
        let Some(actual_row) = actual_by_start.get(&slot.start) else {
            continue;
        };
        let duration_h = (slot.end - slot.start).num_milliseconds() as f64 / 3_600_000.0;
        let planned = |power_w: f64| power_w.max(0.0) * duration_h / 1000.0;
        let p_import = planned(slot.grid_import_w);
        let p_export = planned(slot.grid_export_w);
        let p_charge = planned(slot.battery_charge_w);
        let p_discharge = planned(slot.battery_discharge_w);
        let a_import = kwh(actual_row.get("grid_import_kwh"));
        let a_export = kwh(actual_row.get("grid_export_kwh"));
        let a_charge = kwh(actual_row.get("battery_charge_kwh"));
        let a_discharge = kwh(actual_row.get("battery_discharge_kwh"));
        let a_cost = actual_row
            .get("cost_eur")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);

        planned_import += p_import;
        planned_export += p_export;
        planned_charge += p_charge;
        planned_discharge += p_discharge;
        planned_cost += slot.cost_eur;
        actual_import += a_import;
        actual_export += a_export;
        actual_charge += a_charge;
        actual_discharge += a_discharge;
        actual_cost += a_cost;
        import_errors.push((a_import - p_import).abs());
        export_errors.push((a_export - p_export).abs());
        charge_errors.push((a_charge - p_charge).abs());
        discharge_errors.push((a_discharge - p_discharge).abs());
        slot_evaluations.push(PlanEvaluationSlot {
            start: slot.start,
            planned_import_kwh: round_to(p_import, 6),
            actual_import_kwh: round_to(a_import, 6),
            planned_export_kwh: round_to(p_export, 6),
            actual_export_kwh: round_to(a_export, 6),
            planned_battery_charge_kwh: round_to(p_charge, 6),
            actual_battery_charge_kwh: round_to(a_charge, 6),
            planned_battery_discharge_kwh: round_to(p_discharge, 6),
            actual_battery_discharge_kwh: round_to(a_discharge, 6),
            planned_cost_eur: round_to(slot.cost_eur, 6),
            actual_cost_eur: round_to(a_cost, 6),
        });
    }

    let evaluated = slot_evaluations.len() as i64;
    let total = plan.slots.len() as i64;
    let coverage = if total > 0 {
        evaluated as f64 / total as f64 * 100.0
    } else {
        0.0
    };
    let mut notes = vec![
        format!("{evaluated} van {total} plankwartieren hebben een afgesloten werkelijkheidsinterval."),
        "Kosten zijn de energiekosten op de prijzen van het moment van uitvoering.".to_string(),
    ];
    if evaluated < total {
        notes.push("Ontbrekende kwartieren zijn niet in de foutgemiddelden meegenomen.".to_string());
    }

    PlanEvaluation {
        plan_id: plan.plan_id.clone(),
        horizon_start: plan.horizon_start,
        horizon_end: plan.horizon_end,
        total_slots: total,
        evaluated_slots: evaluated,
        coverage_pct: round_to(coverage, 2),
        planned_import_kwh: round_to(planned_import, 6),
        actual_import_kwh: round_to(actual_import, 6),
        planned_export_kwh: round_to(planned_export, 6),
        actual_export_kwh: round_to(actual_export, 6),
        planned_battery_charge_kwh: round_to(planned_charge, 6),
        actual_battery_charge_kwh: round_to(actual_charge, 6),
        planned_battery_discharge_kwh: round_to(planned_discharge, 6),
        actual_battery_discharge_kwh: round_to(actual_discharge, 6),
        planned_cost_eur: round_to(planned_cost, 6),
        actual_cost_eur: round_to(actual_cost, 6),
        cost_delta_eur: round_to(actual_cost - planned_cost, 6),
        import_mae_kwh: mean(&import_errors),
        export_mae_kwh: mean(&export_errors),
        battery_charge_mae_kwh: mean(&charge_errors),
        battery_discharge_mae_kwh: mean(&discharge_errors),
        slots: slot_evaluations,
        notes,
    }
}
