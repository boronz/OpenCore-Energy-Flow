//! Gedragstests voor de plan-evaluatie — port van `hems/core/evaluation.py`.

use chrono::{Duration, TimeZone, Utc};
use hems_core::domain::Plan;
use hems_core::evaluation::evaluate_plan;
use serde_json::{json, Map, Value};

fn rows(value: Value) -> Vec<Map<String, Value>> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_object().unwrap().clone())
        .collect()
}

fn plan() -> Plan {
    let t0 = Utc.with_ymd_and_hms(2027, 1, 1, 10, 0, 0).unwrap();
    let t1 = t0 + Duration::minutes(15);
    let t2 = t1 + Duration::minutes(15);
    serde_json::from_value(json!({
        "plan_id": "p1",
        "horizon_start": t0,
        "horizon_end": t2,
        "slots": [
            {
                "start": t0, "end": t1,
                "grid_import_w": 2000.0, "grid_export_w": 400.0,
                "battery_charge_w": 1200.0, "battery_discharge_w": 0.0,
                "cost_eur": 0.12, "reason": "price"
            },
            {
                "start": t1, "end": t2,
                "grid_import_w": 1000.0, "grid_export_w": 0.0,
                "battery_charge_w": 0.0, "battery_discharge_w": 400.0,
                "cost_eur": 0.05, "reason": "price"
            }
        ]
    }))
    .unwrap()
}

#[test]
fn evaluate_plan_compares_planned_and_actual_per_quarter() {
    let t0 = Utc.with_ymd_and_hms(2027, 1, 1, 10, 0, 0).unwrap();
    // Twee intervallen voor hetzelfde kwartier: de laatste wint (zoals de
    // dict-toewijzing in Python).
    let intervals = rows(json!([
        {"interval_start": t0, "grid_import_kwh": 0.50, "grid_export_kwh": 0.08,
         "battery_charge_kwh": 0.28, "battery_discharge_kwh": 0.02, "cost_eur": 0.11},
        {"interval_start": t0, "grid_import_kwh": 0.55, "grid_export_kwh": 0.08,
         "battery_charge_kwh": 0.28, "battery_discharge_kwh": 0.02, "cost_eur": 0.14},
        {"interval_start": "onzin", "grid_import_kwh": 99.0}
    ]));
    let evaluation = evaluate_plan(&plan(), &intervals);

    assert_eq!(evaluation.plan_id, "p1");
    assert_eq!(evaluation.total_slots, 2);
    assert_eq!(evaluation.evaluated_slots, 1);
    assert!((evaluation.coverage_pct - 50.0).abs() < 1e-9);
    // Plan: 2,0 kW * 0,25 h = 0,5 kWh; 0,4 kW * 0,25 h = 0,1 kWh; 1,2 kW → 0,3 kWh.
    assert!((evaluation.planned_import_kwh - 0.5).abs() < 1e-9);
    assert!((evaluation.actual_import_kwh - 0.55).abs() < 1e-9);
    assert!((evaluation.planned_export_kwh - 0.1).abs() < 1e-9);
    assert!((evaluation.actual_export_kwh - 0.08).abs() < 1e-9);
    assert!((evaluation.planned_battery_charge_kwh - 0.3).abs() < 1e-9);
    assert!((evaluation.actual_battery_charge_kwh - 0.28).abs() < 1e-9);
    assert!((evaluation.planned_battery_discharge_kwh - 0.0).abs() < 1e-9);
    assert!((evaluation.actual_battery_discharge_kwh - 0.02).abs() < 1e-9);
    assert!((evaluation.planned_cost_eur - 0.12).abs() < 1e-9);
    assert!((evaluation.actual_cost_eur - 0.14).abs() < 1e-9);
    assert!((evaluation.cost_delta_eur - 0.02).abs() < 1e-9);
    assert!((evaluation.import_mae_kwh - 0.05).abs() < 1e-9);
    assert!((evaluation.export_mae_kwh - 0.02).abs() < 1e-9);
    assert!((evaluation.battery_charge_mae_kwh - 0.02).abs() < 1e-9);
    assert!((evaluation.battery_discharge_mae_kwh - 0.02).abs() < 1e-9);

    assert_eq!(evaluation.slots.len(), 1);
    let slot = &evaluation.slots[0];
    assert_eq!(slot.start, t0);
    assert!((slot.planned_import_kwh - 0.5).abs() < 1e-9);
    assert!((slot.actual_import_kwh - 0.55).abs() < 1e-9);
    assert!((slot.planned_battery_charge_kwh - 0.3).abs() < 1e-9);
    assert!((slot.actual_battery_charge_kwh - 0.28).abs() < 1e-9);
    assert!((slot.actual_cost_eur - 0.14).abs() < 1e-9);

    assert_eq!(evaluation.notes.len(), 3);
    assert_eq!(
        evaluation.notes[0],
        "1 van 2 plankwartieren hebben een afgesloten werkelijkheidsinterval."
    );
    assert_eq!(
        evaluation.notes[2],
        "Ontbrekende kwartieren zijn niet in de foutgemiddelden meegenomen."
    );
}

#[test]
fn evaluate_plan_with_full_coverage_has_two_notes() {
    let t0 = Utc.with_ymd_and_hms(2027, 1, 1, 10, 0, 0).unwrap();
    let t1 = t0 + Duration::minutes(15);
    let t2 = t1 + Duration::minutes(15);
    let intervals = rows(json!([
        {"interval_start": t0, "grid_import_kwh": 0.5, "grid_export_kwh": 0.1,
         "battery_charge_kwh": 0.3, "battery_discharge_kwh": 0.0, "cost_eur": 0.12},
        {"interval_start": t1, "grid_import_kwh": 0.25, "grid_export_kwh": 0.0,
         "battery_charge_kwh": 0.0, "battery_discharge_kwh": 0.1, "cost_eur": 0.05}
    ]));
    let evaluation = evaluate_plan(&plan(), &intervals);
    assert_eq!(evaluation.evaluated_slots, 2);
    assert!((evaluation.coverage_pct - 100.0).abs() < 1e-9);
    assert_eq!(evaluation.notes.len(), 2);
    assert!((evaluation.import_mae_kwh - 0.0).abs() < 1e-9);
    assert!((evaluation.export_mae_kwh - 0.0).abs() < 1e-9);
    assert!((evaluation.battery_charge_mae_kwh - 0.0).abs() < 1e-9);
    assert!((evaluation.battery_discharge_mae_kwh - 0.0).abs() < 1e-9);
    assert!((evaluation.actual_cost_eur - 0.17).abs() < 1e-9);
    assert!((evaluation.planned_cost_eur - 0.17).abs() < 1e-9);
}
