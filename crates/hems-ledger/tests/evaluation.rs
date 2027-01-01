//! Gedragstests voor de store-afhankelijke plan-evaluatie —
//! port van `evaluate_latest_plan` en `evaluate_recent_execution`.

use chrono::{Duration, TimeZone, Utc};
use hems_core::domain::Plan;
use hems_ledger::allocation::IntervalFlows;
use hems_ledger::evaluation::{evaluate_latest_plan, evaluate_recent_execution};
use hems_ledger::{Database, LedgerStore};
use serde_json::{json, Value};

fn store() -> LedgerStore {
    LedgerStore::new(Arc::new(Database::open("sqlite:///:memory:").unwrap()))
}
use std::sync::Arc;

fn plan() -> Plan {
    serde_json::from_value(json!({
        "plan_id": "p-eval",
        "created_at": "2027-01-01T11:50:00Z",
        "horizon_start": "2027-01-01T12:00:00Z",
        "horizon_end": "2027-01-01T12:30:00Z",
        "slots": [
            {
                "start": "2027-01-01T12:00:00Z", "end": "2027-01-01T12:15:00Z",
                "grid_import_w": 3000.0, "grid_export_w": 1000.0,
                "battery_charge_w": 500.0, "battery_discharge_w": 0.0,
                "ev_power_w": 3000.0, "hp_power_w": 1000.0,
                "cost_eur": 0.15, "reason": "price"
            },
            {
                "start": "2027-01-01T12:15:00Z", "end": "2027-01-01T12:30:00Z",
                "grid_import_w": 1500.0, "grid_export_w": 0.0,
                "battery_charge_w": 0.0, "battery_discharge_w": 0.0,
                "ev_power_w": 0.0, "hp_power_w": 0.0,
                "cost_eur": 0.05, "reason": "self_consumption"
            }
        ]
    }))
    .unwrap()
}

fn add_interval(
    store: &LedgerStore,
    start: chrono::DateTime<Utc>,
    import: f64,
    export: f64,
    charge: f64,
    ev: f64,
    heat_pump: f64,
    cost: f64,
) {
    let flows = IntervalFlows {
        start,
        end: start + Duration::minutes(15),
        grid_import_kwh: import,
        grid_export_kwh: export,
        solar_kwh: 0.0,
        battery_charge_kwh: charge,
        battery_discharge_kwh: 0.0,
        ev_kwh: ev,
        heat_pump_kwh: heat_pump,
        baseload_kwh: 0.0,
        cost_eur: cost,
        loads: Default::default(),
        import_price_eur_kwh: 0.0,
        export_price_eur_kwh: 0.0,
    };
    store
        .save_energy_interval(&flows, &json!({}), None, &[])
        .unwrap();
}

#[test]
fn evaluate_latest_plan_compares_with_ledger_intervals() {
    let store = store();
    let t0 = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    add_interval(&store, t0, 0.75, 0.1, 0.1, 0.5, 0.25, 0.12);
    assert!(evaluate_latest_plan(&store).unwrap().is_none());

    store.save_plan(&plan()).unwrap();
    let evaluation = evaluate_latest_plan(&store).unwrap().unwrap();
    assert_eq!(evaluation.plan_id, "p-eval");
    assert_eq!(evaluation.total_slots, 2);
    assert_eq!(evaluation.evaluated_slots, 1);
    assert!((evaluation.coverage_pct - 50.0).abs() < 1e-9);
    assert!((evaluation.planned_import_kwh - 0.75).abs() < 1e-9);
    assert!((evaluation.actual_import_kwh - 0.75).abs() < 1e-9);
    assert!((evaluation.planned_export_kwh - 0.25).abs() < 1e-9);
    assert!((evaluation.actual_export_kwh - 0.1).abs() < 1e-9);
    assert!((evaluation.planned_cost_eur - 0.15).abs() < 1e-9);
    assert!((evaluation.actual_cost_eur - 0.12).abs() < 1e-9);
    assert!((evaluation.cost_delta_eur + 0.03).abs() < 1e-9);
    assert!((evaluation.import_mae_kwh - 0.0).abs() < 1e-9);
    assert!((evaluation.export_mae_kwh - 0.15).abs() < 1e-9);
    assert!(evaluation.notes.len() == 3);
}

#[test]
fn evaluate_recent_execution_finds_plan_that_covered_each_quarter() {
    let store = store();
    let t0 = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    // Eerste kwartier: netto 2000 W gepland, 2000 W werkelijk.
    add_interval(&store, t0, 0.6, 0.1, 0.1, 0.5, 0.25, 0.12);
    // Tweede kwartier: netto 1500 W gepland, 1800 W werkelijk.
    add_interval(
        &store,
        t0 + Duration::minutes(15),
        0.45,
        0.0,
        0.0,
        0.0,
        0.0,
        0.08,
    );
    store.save_plan(&plan()).unwrap();

    // 12:20 → laatste afgeronde kwartier eindigt 12:15; alleen 12:00-12:15.
    let now1 = Utc.with_ymd_and_hms(2027, 1, 1, 12, 20, 0).unwrap();
    let rows = evaluate_recent_execution(&store, 1, Some(now1)).unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["start"], json!("2027-01-01T12:00:00+00:00"));
    assert_eq!(row["end"], json!("2027-01-01T12:15:00+00:00"));
    assert_eq!(row["planned_w"], json!(2000.0));
    assert_eq!(row["actual_w"], json!(2000.0));
    assert_eq!(row["delta_w"], json!(0.0));
    assert_eq!(row["planned_cost_eur"], json!(0.15));
    assert_eq!(row["actual_cost_eur"], json!(0.12));
    assert_eq!(row["planned_reason"], json!("price"));
    assert_eq!(row["planned_battery_w"], json!(500.0));
    assert_eq!(row["actual_battery_w"], json!(400.0));
    assert_eq!(row["planned_ev_w"], json!(3000.0));
    assert_eq!(row["actual_ev_w"], json!(2000.0));
    assert_eq!(row["planned_hp_w"], json!(1000.0));
    assert_eq!(row["actual_hp_w"], json!(1000.0));

    // 12:35 → twee afgeronde kwartieren; nieuwste eerst.
    let now2 = Utc.with_ymd_and_hms(2027, 1, 1, 12, 35, 0).unwrap();
    let rows = evaluate_recent_execution(&store, 2, Some(now2)).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["start"], json!("2027-01-01T12:15:00+00:00"));
    assert_eq!(rows[0]["planned_w"], json!(1500.0));
    assert_eq!(rows[0]["actual_w"], json!(1800.0));
    assert_eq!(rows[0]["delta_w"], json!(300.0));
    assert_eq!(rows[0]["planned_reason"], json!("self_consumption"));
    assert_eq!(rows[1]["start"], json!("2027-01-01T12:00:00+00:00"));
}

#[test]
fn recent_execution_without_plan_or_interval_is_empty() {
    let store = store();
    let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 20, 0).unwrap();
    assert!(evaluate_recent_execution(&store, 4, Some(now))
        .unwrap()
        .is_empty());
    // Plan wel aanwezig, maar (nog) geen afgesloten intervallen.
    store.save_plan(&plan()).unwrap();
    assert!(evaluate_recent_execution(&store, 4, Some(now))
        .unwrap()
        .is_empty());
}
