//! Opslaggebonden plan-evaluatie: port van de store-afhankelijke functies uit
//! `hems/core/evaluation.py` (`evaluate_latest_plan`, `evaluate_recent_execution`).

use crate::store::LedgerStore;
use chrono::{DateTime, Duration, Timelike, Utc};
use hems_core::domain::round_to;
use hems_core::evaluation::{evaluate_plan, PlanEvaluation};
use serde_json::{json, Map, Value};

fn map_f64(row: &Map<String, Value>, key: &str) -> f64 {
    row.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn iso_utc(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false)
}

/// Evalueer het laatst opgeslagen plan tegen het grootboek.
pub fn evaluate_latest_plan(store: &LedgerStore) -> anyhow::Result<Option<PlanEvaluation>> {
    let Some(plan) = store.latest_plan()? else {
        return Ok(None);
    };
    let intervals = store.energy_intervals(plan.horizon_start, plan.horizon_end)?;
    Ok(Some(evaluate_plan(&plan, &intervals)))
}

/// Vergelijk de laatste kwartieren met het plan dat toen van kracht was.
///
/// Per afgesloten kwartier zoekt de functie het nieuwste opgeslagen plan dat
/// vóór dat kwartier is gemaakt en het kwartier dekt.
pub fn evaluate_recent_execution(
    store: &LedgerStore,
    count: i64,
    now: Option<DateTime<Utc>>,
) -> anyhow::Result<Vec<Value>> {
    let moment = now.unwrap_or_else(Utc::now);
    let quarter_minute = (moment.minute() / 15) * 15;
    let end = moment
        .with_second(0)
        .and_then(|value| value.with_nanosecond(0))
        .and_then(|value| value.with_minute(quarter_minute))
        .unwrap_or(moment);
    let mut rows = Vec::new();
    for index in 0..count.max(1) {
        let start = end - Duration::minutes(15 * (index + 1));
        let interval_end = start + Duration::minutes(15);
        let Some(plan_slot) = store.plan_slot_at(start)? else {
            continue;
        };
        let intervals = store.energy_intervals(start, interval_end)?;
        let Some(actual) = intervals.first() else {
            continue;
        };
        let duration_h =
            ((interval_end - start).num_milliseconds() as f64 / 3_600_000.0).max(0.01);
        let planned_w = map_f64(&plan_slot, "grid_import_w") - map_f64(&plan_slot, "grid_export_w");
        let actual_w = (map_f64(actual, "grid_import_kwh") - map_f64(actual, "grid_export_kwh"))
            / duration_h
            * 1000.0;
        let planned_battery_w =
            map_f64(&plan_slot, "battery_charge_w") - map_f64(&plan_slot, "battery_discharge_w");
        let actual_battery_w = (map_f64(actual, "battery_charge_kwh")
            - map_f64(actual, "battery_discharge_kwh"))
            / duration_h
            * 1000.0;
        let planned_ev_w = map_f64(&plan_slot, "ev_power_w");
        let actual_ev_w = map_f64(actual, "ev_kwh") / duration_h * 1000.0;
        let planned_hp_w = map_f64(&plan_slot, "hp_power_w");
        let actual_hp_w = map_f64(actual, "heat_pump_kwh") / duration_h * 1000.0;
        rows.push(json!({
            "start": iso_utc(start),
            "end": iso_utc(interval_end),
            "planned_w": round_to(planned_w, 1),
            "actual_w": round_to(actual_w, 1),
            "delta_w": round_to(actual_w - planned_w, 1),
            "planned_cost_eur": round_to(map_f64(&plan_slot, "cost_eur"), 4),
            "actual_cost_eur": round_to(map_f64(actual, "cost_eur"), 4),
            "planned_reason": plan_slot.get("reason").and_then(Value::as_str).unwrap_or("").to_string(),
            "planned_battery_w": round_to(planned_battery_w, 1),
            "actual_battery_w": round_to(actual_battery_w, 1),
            "planned_ev_w": round_to(planned_ev_w, 1),
            "actual_ev_w": round_to(actual_ev_w, 1),
            "planned_hp_w": round_to(planned_hp_w, 1),
            "actual_hp_w": round_to(actual_hp_w, 1),
        }));
    }
    Ok(rows)
}
