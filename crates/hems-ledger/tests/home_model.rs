//! Gedragstests voor training, opslag en rollback van het thuismodel —
//! port van `hems/core/home_model.py`.

use chrono::{DateTime, Duration, TimeZone, Utc};
use hems_ledger::allocation::IntervalFlows;
use hems_ledger::home_model::{
    load_home_model, rollback_home_model, save_home_model, train_home_model, CURRENT_KEY,
};
use hems_ledger::{Database, LedgerStore};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

fn store() -> LedgerStore {
    LedgerStore::new(Arc::new(Database::open("sqlite:///:memory:").unwrap()))
}

fn add_interval(store: &LedgerStore, start: DateTime<Utc>, baseload_kwh: f64, solar_kwh: f64) {
    let flows = IntervalFlows {
        start,
        end: start + Duration::minutes(15),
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

fn seed_days(store: &LedgerStore, days: i64) {
    let day0 = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
    for day in 0..days {
        for quarter in 0..96 {
            let start = day0 + Duration::days(day) + Duration::minutes(15 * quarter);
            add_interval(store, start, 0.25, 0.5);
        }
    }
}

#[test]
fn training_with_seven_days_gives_ready_model() {
    let store = store();
    seed_days(&store, 7);
    let finish = Utc.with_ymd_and_hms(2027, 1, 8, 0, 0, 0).unwrap();
    let model = train_home_model(&store, chrono_tz::UTC, Some(finish), 28).unwrap();
    assert_eq!(model.version, 1);
    assert_eq!(model.trained_at, finish);
    assert_eq!(model.sample_days, 7);
    assert_eq!(model.sample_intervals, 672);
    assert_eq!(model.status, "ready");
    // Vijf trainingsdagen (vr..di) dekken zowel weekdag- als weekendbins.
    assert!((model.coverage - 1.0).abs() < 1e-9);
    assert!((model.confidence - 0.5).abs() < 1e-9);
    // 0,25 kWh per kwartier → 1000 W baseload; 0,5 kWh zon → 2000 W.
    assert!((model.baseload_profile_w[0] - 1000.0).abs() < 1e-9);
    assert!((model.baseload_profile_w[191] - 1000.0).abs() < 1e-9);
    assert!((model.pv_profile_w[0] - 2000.0).abs() < 1e-9);
    assert!((model.pv_peak_w - 2000.0).abs() < 1e-9);
    assert_eq!(model.mae_w, Some(0.0));
    assert_eq!(model.pv_mae_w, Some(0.0));
    assert!((model.pv_coverage - 1.0).abs() < 1e-9);
    assert_eq!(model.ev_session_count, 0);
    assert_eq!(model.ev_energy_kwh_median, None);
    assert_eq!(model.ev_arrival_hour_median, None);
    assert_eq!(model.ev_departure_hour_median, None);
    assert_eq!(model.ev_confidence, 0.0);
    assert_eq!(
        model.notes,
        vec![
            "672 kwartierintervallen uit 7 dagen.".to_string(),
            "0 van 192 baseloadbins gebruiken het vaste profiel.".to_string(),
            "PV-profieldekking: 100%.".to_string(),
            "EV-sessies: 0.".to_string(),
        ]
    );
}

#[test]
fn training_with_one_or_two_days_is_insufficient_or_preliminary() {
    let store = store();
    seed_days(&store, 1);
    let finish = Utc.with_ymd_and_hms(2027, 1, 2, 0, 0, 0).unwrap();
    let model = train_home_model(&store, chrono_tz::UTC, Some(finish), 28).unwrap();
    assert_eq!(model.sample_days, 1);
    assert_eq!(model.status, "insufficient");
    assert_eq!(model.confidence, 0.0);
    // Ongebruikte bins vallen terug op het vaste huishoudprofiel.
    let fallback = hems_core::home_model::fallback_profile();
    let first_weekend_bin = 96usize;
    assert_eq!(model.baseload_profile_w[first_weekend_bin], fallback[first_weekend_bin]);
    assert_eq!(model.pv_profile_w[first_weekend_bin], 0.0);
    // 80% van 96 events = 76 trainingsbins; 116 bins vallen terug.
    assert!(model.notes[1].starts_with("116 van 192 baseloadbins"));
    assert!(model.notes[2].starts_with("PV-profieldekking: 40%"));

    let store = self::store();
    seed_days(&store, 2);
    let finish = Utc.with_ymd_and_hms(2027, 1, 3, 0, 0, 0).unwrap();
    let model = train_home_model(&store, chrono_tz::UTC, Some(finish), 28).unwrap();
    assert_eq!(model.sample_days, 2);
    assert_eq!(model.status, "preliminary");
    assert!((model.coverage - 0.7969).abs() < 1e-9);
    assert!((model.confidence - 0.1138).abs() < 1e-9);
}

#[test]
fn save_load_and_rollback_rotate_versions() {
    let store = store();
    seed_days(&store, 3);
    let finish = Utc.with_ymd_and_hms(2027, 1, 4, 0, 0, 0).unwrap();
    let model1 = train_home_model(&store, chrono_tz::UTC, Some(finish), 28).unwrap();
    assert!(load_home_model(&store).is_none());
    save_home_model(&store, &model1).unwrap();
    let loaded = load_home_model(&store).unwrap();
    assert_eq!(loaded.sample_days, model1.sample_days);
    assert!((loaded.baseload_profile_w[0] - 1000.0).abs() < 1e-9);
    // Geen vorige versie → geen rollback.
    assert!(rollback_home_model(&store).unwrap().is_none());

    let mut model2 = model1.clone();
    model2.sample_days = 99;
    save_home_model(&store, &model2).unwrap();
    assert_eq!(load_home_model(&store).unwrap().sample_days, 99);

    let rolled = rollback_home_model(&store).unwrap().expect("vorige versie");
    assert_eq!(rolled.sample_days, model1.sample_days);
    assert_eq!(load_home_model(&store).unwrap().sample_days, model1.sample_days);

    // De teruggedraaide versie (99) staat nu als vorige klaar.
    let rolled_again = rollback_home_model(&store).unwrap().expect("vorige versie");
    assert_eq!(rolled_again.sample_days, 99);
    assert_eq!(load_home_model(&store).unwrap().sample_days, 99);
}

#[test]
fn invalid_stored_model_is_ignored() {
    let store = store();
    store.set_setting(CURRENT_KEY, "niet-json").unwrap();
    assert!(load_home_model(&store).is_none());
    // Verkeerd aantal profielwaarden → ongeldig (pydantic-validatiepariteit).
    let invalid = json!({
        "trained_at": "2027-01-01T00:00:00Z",
        "baseload_profile_w": [1.0],
        "pv_profile_w": vec![0.0; 192],
    });
    store
        .set_setting(CURRENT_KEY, &serde_json::to_string(&invalid).unwrap())
        .unwrap();
    assert!(load_home_model(&store).is_none());
}
