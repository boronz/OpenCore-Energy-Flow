//! Gedragstests voor de kostenrapportage — port van de Python-endpoints
//! `ledger_overview`, `ledger_energy`, `ledger_day` en `battery_history`.

use chrono::{Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use hems_core::domain::LedgerInterval;
use hems_ledger::allocation::IntervalFlows;
use hems_ledger::reporting::{
    battery_history, build_day, build_energy, build_overview, period_bounds, summary_period,
};
use hems_ledger::{Database, LedgerStore};
use rusqlite::params;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

fn store() -> (Arc<Database>, LedgerStore) {
    let db = Arc::new(Database::open("sqlite:///:memory:").unwrap());
    (db.clone(), LedgerStore::new(db))
}

fn names() -> HashMap<String, String> {
    HashMap::from([
        ("wp".to_string(), "Warmtepomp".to_string()),
        ("ev".to_string(), "Laadpaal".to_string()),
    ])
}

#[allow(clippy::too_many_arguments)]
fn flows(
    start: chrono::DateTime<Utc>,
    import: f64,
    export: f64,
    solar: f64,
    battery_charge: f64,
    battery_discharge: f64,
    ev: f64,
    heat_pump: f64,
) -> IntervalFlows {
    let import_price = 0.30;
    let export_price = 0.10;
    IntervalFlows {
        start,
        end: start + Duration::minutes(15),
        grid_import_kwh: import,
        grid_export_kwh: export,
        solar_kwh: solar,
        battery_charge_kwh: battery_charge,
        battery_discharge_kwh: battery_discharge,
        ev_kwh: ev,
        heat_pump_kwh: heat_pump,
        baseload_kwh: 0.0,
        cost_eur: import * import_price - export * export_price,
        loads: BTreeMap::new(),
        import_price_eur_kwh: import_price,
        export_price_eur_kwh: export_price,
    }
}

fn alloc(
    start: chrono::DateTime<Utc>,
    asset: &str,
    total: f64,
    grid: f64,
    solar: f64,
    cost: f64,
) -> LedgerInterval {
    LedgerInterval {
        interval_start: start,
        interval_end: start + Duration::minutes(15),
        asset_id: asset.to_string(),
        grid_kwh: grid,
        solar_kwh: solar,
        battery_kwh: 0.0,
        total_kwh: total,
        import_price_eur_kwh: 0.30,
        export_price_eur_kwh: 0.10,
        cost_eur: cost,
        detail: Default::default(),
    }
}

/// Vier kwartieren in één klokuur met twee apparaten; gedeeld door meerdere
/// tests.
fn seed_hour(db: &Arc<Database>, store: &LedgerStore) -> chrono::DateTime<Utc> {
    let base = Utc.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
    for index in 0..4 {
        let start = base + Duration::minutes(15 * index);
        let interval = flows(start, 0.5, 0.05, 0.25, 0.0, 0.0, 0.2, 0.1);
        let allocations = vec![
            alloc(start, "wp", 1.5, 1.0, 0.15, 0.12),
            alloc(start, "ev", 0.5, 0.25, 0.05, 0.03),
        ];
        store
            .save_energy_interval(&interval, &json!({}), Some(0.25), &allocations)
            .unwrap();
    }
    let _ = db;
    base
}

#[test]
fn overview_aggregates_buckets_totals_and_insights() {
    let (db, store) = store();
    let base = seed_hour(&db, &store);
    let tz: Tz = chrono_tz::UTC;
    let data = build_overview(
        &store,
        base,
        base + Duration::hours(1),
        "day",
        tz,
        3.65,
        &names(),
    )
    .unwrap();

    assert_eq!(data["group"], "day");
    assert_eq!(data["period_start"], json!("2026-12-31T10:00:00+00:00"));
    let series = data["series"].as_array().unwrap();
    assert_eq!(series.len(), 1);
    let bucket = &series[0];
    assert_eq!(bucket["key"], json!("2026-12-31"));
    assert_eq!(bucket["label"], json!("31-12"));
    assert_eq!(bucket["start"], json!("2026-12-31T10:00:00+00:00"));
    assert!((bucket["import_kwh"].as_f64().unwrap() - 2.0).abs() < 1e-9);
    assert!((bucket["export_kwh"].as_f64().unwrap() - 0.2).abs() < 1e-9);
    assert!((bucket["solar_kwh"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    assert!((bucket["import_eur"].as_f64().unwrap() - 0.6).abs() < 1e-9);
    assert!((bucket["export_eur"].as_f64().unwrap() - 0.02).abs() < 1e-9);
    assert!((bucket["net_eur"].as_f64().unwrap() - 0.58).abs() < 1e-9);
    assert!((bucket["standing_eur"].as_f64().unwrap() - 3.65).abs() < 1e-9);
    assert!((bucket["total_eur"].as_f64().unwrap() - 4.23).abs() < 1e-9);

    let totals = &data["totals"];
    assert!((totals["total_eur"].as_f64().unwrap() - 4.23).abs() < 1e-9);
    assert!((totals["energy_eur"].as_f64().unwrap() - 0.58).abs() < 1e-9);
    assert!((totals["standing_eur"].as_f64().unwrap() - 3.65).abs() < 1e-9);
    assert!((totals["system_eur"].as_f64().unwrap() + 0.02).abs() < 1e-9);
    assert!((totals["self_consumption_pct"].as_f64().unwrap() - 80.0).abs() < 1e-9);
    let per_asset = totals["per_asset"].as_array().unwrap();
    assert_eq!(per_asset[0]["asset_id"], json!("wp"));
    assert_eq!(per_asset[0]["name"], json!("Warmtepomp"));
    assert!((per_asset[0]["kwh"].as_f64().unwrap() - 6.0).abs() < 1e-9);
    assert!((per_asset[0]["cost_eur"].as_f64().unwrap() - 0.48).abs() < 1e-9);
    assert_eq!(per_asset[1]["asset_id"], json!("ev"));

    let insights = &data["insights"];
    assert_eq!(insights["most_expensive"]["key"], json!("2026-12-31"));
    assert_eq!(insights["cheapest"]["key"], json!("2026-12-31"));
    assert_eq!(insights["biggest_asset"]["name"], json!("Warmtepomp"));

    let quality = &data["data_quality"];
    assert_eq!(quality["intervals"], json!(4));
    assert_eq!(quality["expected_intervals"], json!(4));
    assert_eq!(quality["complete"], json!(true));
}

#[test]
fn overview_groups_per_hour_with_time_label() {
    let (db, store) = store();
    let base = seed_hour(&db, &store);
    let data = build_overview(
        &store,
        base,
        base + Duration::hours(1),
        "hour",
        chrono_tz::UTC,
        0.0,
        &names(),
    )
    .unwrap();
    let series = data["series"].as_array().unwrap();
    assert_eq!(series.len(), 1);
    assert_eq!(series[0]["key"], json!("2026-12-31T10"));
    assert_eq!(series[0]["label"], json!("10:00"));
    assert_eq!(series[0]["standing_eur"], json!(0.0));
}

#[test]
fn energy_buckets_series_devices_and_soc() {
    let (db, store) = store();
    let base = seed_hour(&db, &store);
    // Twee SoC-metingen, elk in een eigen kwartierbucket.
    let samples = [
        (base + Duration::minutes(5), 50.0),
        (base + Duration::minutes(20), 55.0),
    ];
    for (ts_value, soc) in samples {
        db.execute(
            "INSERT INTO asset_samples(ts, asset_id, kind, power_w, soc_pct, online, extra_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                ts_value.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                "bat",
                "battery",
                100.0,
                soc,
                1,
                "{}"
            ],
        )
        .unwrap();
    }
    let data = build_energy(&store, base, base + Duration::hours(1), "bat", &names()).unwrap();
    assert_eq!(data["bucket_s"], json!(900));
    let series = data["series"].as_array().unwrap();
    assert_eq!(series.len(), 4);
    let first = &series[0];
    assert_eq!(first["start"], json!("2026-12-31T10:00:00+00:00"));
    assert!((first["grid_import_w"].as_f64().unwrap() - 2000.0).abs() < 1e-9);
    assert!((first["grid_export_w"].as_f64().unwrap() - 200.0).abs() < 1e-9);
    assert!((first["grid_w"].as_f64().unwrap() - 1800.0).abs() < 1e-9);
    assert!((first["solar_w"].as_f64().unwrap() - 1000.0).abs() < 1e-9);
    assert!((first["ev_w"].as_f64().unwrap() - 800.0).abs() < 1e-9);
    assert!((first["heat_pump_w"].as_f64().unwrap() - 400.0).abs() < 1e-9);
    assert!((first["price_import_eur_kwh"].as_f64().unwrap() - 0.30).abs() < 1e-9);
    assert!((first["soc_pct"].as_f64().unwrap() - 50.0).abs() < 1e-9);
    // Tweede bucket heeft de tweede SoC-meting; daarna blijft hij gelden.
    assert!((series[1]["soc_pct"].as_f64().unwrap() - 55.0).abs() < 1e-9);
    assert!((series[2]["soc_pct"].as_f64().unwrap() - 55.0).abs() < 1e-9);

    let devices = data["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0]["asset_id"], json!("wp"));
    assert_eq!(devices[0]["name"], json!("Warmtepomp"));
    assert!((devices[0]["kwh"].as_f64().unwrap() - 6.0).abs() < 1e-9);
    assert_eq!(devices[0]["series"].as_array().unwrap().len(), 4);
    assert!((devices[0]["series"][0]["power_w"].as_f64().unwrap() - 6000.0).abs() < 1e-9);
    assert_eq!(devices[1]["asset_id"], json!("ev"));
    assert_eq!(devices[1]["name"], json!("Laadpaal"));
    assert!((devices[1]["series"][0]["power_w"].as_f64().unwrap() - 2000.0).abs() < 1e-9);
}

#[test]
fn day_detail_returns_totals_top_intervals_and_per_asset() {
    let (db, store) = store();
    let base = seed_hour(&db, &store);
    let data = build_day(
        &store,
        NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        chrono_tz::UTC,
        1.0,
        &names(),
    )
    .unwrap();
    assert_eq!(data["day"], json!("2026-12-31"));
    let totals = &data["totals"];
    assert!((totals["total_eur"].as_f64().unwrap() - 1.58).abs() < 1e-9);
    assert!((totals["standing_charges_eur"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    let intervals = data["intervals"].as_array().unwrap();
    assert_eq!(intervals.len(), 4);
    assert!((intervals[0]["import_eur"].as_f64().unwrap() - 0.15).abs() < 1e-9);
    assert!((intervals[0]["export_eur"].as_f64().unwrap() - 0.005).abs() < 1e-9);
    let per_asset = data["per_asset"].as_array().unwrap();
    assert_eq!(per_asset[0]["name"], json!("Warmtepomp"));
    assert!((per_asset[0]["kwh"].as_f64().unwrap() - 6.0).abs() < 1e-9);
    assert!((per_asset[0]["cost_eur"].as_f64().unwrap() - 0.48).abs() < 1e-9);
    assert!((per_asset[0]["grid_kwh"].as_f64().unwrap() - 4.0).abs() < 1e-9);
    assert!((per_asset[0]["solar_kwh"].as_f64().unwrap() - 0.6).abs() < 1e-9);
    assert!((per_asset[1]["cost_eur"].as_f64().unwrap() - 0.12).abs() < 1e-9);
    let _ = base;
}

#[test]
fn battery_history_downsamples_to_600_points_and_keeps_last() {
    let (db, store) = store();
    let base = Utc.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
    for index in 0..1200i64 {
        let ts_value = base + Duration::seconds(index);
        db.execute(
            "INSERT INTO asset_samples(ts, asset_id, kind, power_w, soc_pct, online, extra_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                ts_value.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                "bat",
                "battery",
                100.0,
                index as f64 * 0.05,
                1,
                "{}"
            ],
        )
        .unwrap();
    }
    let data =
        battery_history(&store, base, base + Duration::seconds(1200), "bat").unwrap();
    assert_eq!(data["asset_id"], json!("bat"));
    let samples = data["samples"].as_array().unwrap();
    // stride 2 → 600 punten plus het laatste punt (index 1199 is oneven).
    assert_eq!(samples.len(), 601);
    assert!((samples[0]["soc_pct"].as_f64().unwrap() - 0.0).abs() < 1e-9);
    assert!((samples[1]["soc_pct"].as_f64().unwrap() - 0.10).abs() < 1e-9);
    assert!((samples.last().unwrap()["soc_pct"].as_f64().unwrap() - 59.95).abs() < 1e-9);
}

#[test]
fn period_bounds_handles_month_day_range_and_dst() {
    let tz: Tz = chrono_tz::Europe::Amsterdam;
    let (start, end) = period_bounds("2026-06", tz).unwrap();
    assert_eq!(start, Utc.with_ymd_and_hms(2026, 5, 31, 22, 0, 0).unwrap());
    assert_eq!(end, Utc.with_ymd_and_hms(2026, 6, 30, 22, 0, 0).unwrap());

    let (start, end) = period_bounds("2026-06-01", tz).unwrap();
    assert_eq!(start, Utc.with_ymd_and_hms(2026, 5, 31, 22, 0, 0).unwrap());
    assert_eq!(end, Utc.with_ymd_and_hms(2026, 6, 1, 22, 0, 0).unwrap());

    let (start, end) = period_bounds("2026-06-01..2026-06-02", tz).unwrap();
    assert_eq!(start, Utc.with_ymd_and_hms(2026, 5, 31, 22, 0, 0).unwrap());
    assert_eq!(end, Utc.with_ymd_and_hms(2026, 6, 2, 22, 0, 0).unwrap());

    // Wintertijd is UTC+1.
    let (start, end) = period_bounds("2026-01", tz).unwrap();
    assert_eq!(start, Utc.with_ymd_and_hms(2025, 12, 31, 23, 0, 0).unwrap());
    assert_eq!(end, Utc.with_ymd_and_hms(2026, 1, 31, 23, 0, 0).unwrap());

    assert!(period_bounds("2026-13", tz).is_err());
    assert!(period_bounds("onzin", tz).is_err());
}

#[test]
fn summary_period_supports_relative_periods() {
    let tz: Tz = chrono_tz::Europe::Amsterdam;
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    let (start, end) = summary_period(Some("today"), tz, now).unwrap();
    assert_eq!(start, Utc.with_ymd_and_hms(2026, 5, 31, 22, 0, 0).unwrap());
    assert_eq!(end, Utc.with_ymd_and_hms(2026, 6, 1, 22, 0, 0).unwrap());

    let (start, end) = summary_period(Some("yesterday"), tz, now).unwrap();
    assert_eq!(start, Utc.with_ymd_and_hms(2026, 5, 30, 22, 0, 0).unwrap());
    assert_eq!(end, Utc.with_ymd_and_hms(2026, 5, 31, 22, 0, 0).unwrap());

    let (start, end) = summary_period(Some("month"), tz, now).unwrap();
    assert_eq!(start, Utc.with_ymd_and_hms(2026, 5, 31, 22, 0, 0).unwrap());
    assert_eq!(end, Utc.with_ymd_and_hms(2026, 6, 30, 22, 0, 0).unwrap());

    let (start, end) = summary_period(Some("30d"), tz, now).unwrap();
    assert_eq!(end, now);
    assert_eq!(start, Utc.with_ymd_and_hms(2026, 5, 2, 12, 0, 0).unwrap());

    assert!(summary_period(Some("onzin"), tz, now).is_err());
}
