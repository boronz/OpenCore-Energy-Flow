//! Gedragstests voor EV-kostprijs, laadvergoeding en declaraties — port van
//! `hems/core/ledger/ev.py` en `compensation.py`.

use chrono::{DateTime, Duration, TimeZone, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    EvSession, LedgerInterval, PriceSeries, PriceSlot, PriceSource, SessionStatus,
};
use hems_ledger::allocation::IntervalFlows;
use hems_ledger::compensation::{average_rate, per_kwh};
use hems_ledger::ev_costs::EvCostService;
use hems_ledger::{Database, LedgerStore};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

fn config_with_asset(capabilities: &[&str], adapter: &str) -> HemsConfig {
    let mut config = HemsConfig::default();
    config.compensation.enabled = true;
    config.compensation.mode = "fixed".to_string();
    config.compensation.rate_eur_kwh = 0.25;
    config.compensation.require_mid_meter = true;
    config.ledger.fixed_cost_per_kwh = 0.02;
    config.ledger.pv_marginal_cost_eur_kwh = 0.05;
    config.assets = serde_json::from_value(json!([{
        "id": "ev",
        "name": "Laadpaal",
        "kind": "ev_charger",
        "adapter": adapter,
        "enabled": true,
        "capabilities": capabilities,
    }]))
    .unwrap();
    config
}

fn setup() -> (Arc<Database>, LedgerStore) {
    let db = Arc::new(Database::open("sqlite:///:memory:").unwrap());
    (db.clone(), LedgerStore::new(db))
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 18, 0, 0).unwrap()
}

/// Eén kwartier met 0,5 kWh net en 0,5 kWh zon, volledig aan de EV
/// toegerekend; de sessie zelf noteert 0,8 kWh (schaal 0,8).
fn seed_interval(store: &LedgerStore) {
    let start = t0();
    let flows = IntervalFlows {
        start,
        end: start + Duration::minutes(15),
        grid_import_kwh: 0.5,
        grid_export_kwh: 0.0,
        solar_kwh: 0.5,
        battery_charge_kwh: 0.0,
        battery_discharge_kwh: 0.0,
        ev_kwh: 0.8,
        heat_pump_kwh: 0.0,
        baseload_kwh: 0.0,
        cost_eur: 0.15,
        loads: BTreeMap::from([("ev".to_string(), 0.8)]),
        import_price_eur_kwh: 0.30,
        export_price_eur_kwh: 0.10,
    };
    let allocations = vec![LedgerInterval {
        interval_start: start,
        interval_end: start + Duration::minutes(15),
        asset_id: "ev".to_string(),
        grid_kwh: 0.5,
        solar_kwh: 0.5,
        battery_kwh: 0.0,
        total_kwh: 1.0,
        import_price_eur_kwh: 0.30,
        export_price_eur_kwh: 0.10,
        cost_eur: 0.15,
        detail: Default::default(),
    }];
    store
        .save_energy_interval(&flows, &json!({}), Some(0.25), &allocations)
        .unwrap();
}

/// Eén kwartier waarin de EV volledig (1,0 kWh) uit de accu laadt tegen een
/// opgegeven gemiddelde accu-inkoopprijs per kWh accu-inhoud.
fn seed_battery_interval(store: &LedgerStore, purchase_eur_kwh: f64) {
    let start = t0();
    let flows = IntervalFlows {
        start,
        end: start + Duration::minutes(15),
        grid_import_kwh: 0.0,
        grid_export_kwh: 0.0,
        solar_kwh: 0.0,
        battery_charge_kwh: 0.0,
        battery_discharge_kwh: 1.0,
        ev_kwh: 1.0,
        heat_pump_kwh: 0.0,
        baseload_kwh: 0.0,
        cost_eur: 0.0,
        loads: BTreeMap::from([("ev".to_string(), 1.0)]),
        import_price_eur_kwh: 0.30,
        export_price_eur_kwh: 0.10,
    };
    let allocations = vec![LedgerInterval {
        interval_start: start,
        interval_end: start + Duration::minutes(15),
        asset_id: "ev".to_string(),
        grid_kwh: 0.0,
        solar_kwh: 0.0,
        battery_kwh: 1.0,
        total_kwh: 1.0,
        import_price_eur_kwh: 0.30,
        export_price_eur_kwh: 0.10,
        cost_eur: 0.30,
        detail: Default::default(),
    }];
    store
        .save_energy_interval(&flows, &json!({}), Some(purchase_eur_kwh), &allocations)
        .unwrap();
}

fn session(id: &str, energy_kwh: f64, meter_source: &str) -> EvSession {
    EvSession {
        session_id: id.to_string(),
        asset_id: "ev".to_string(),
        tag: String::new(),
        vehicle: String::new(),
        started_at: t0(),
        ended_at: Some(t0() + Duration::minutes(15)),
        start_meter_kwh: None,
        end_meter_kwh: None,
        energy_kwh,
        status: SessionStatus::Active,
        cost: Default::default(),
        compensation_eur: 0.0,
        notes: String::new(),
        meter_source: meter_source.to_string(),
    }
}

#[test]
fn finalize_session_computes_integral_cost_and_fixed_compensation() {
    let (_db, store) = setup();
    let config = config_with_asset(&["mid_meter", "set_current"], "raedian");
    seed_interval(&store);
    store.upsert_ev_session(&session("s1", 0.8, "mid")).unwrap();

    let result = EvCostService::new(&store, &config)
        .finalize_session("s1")
        .unwrap()
        .expect("sessie s1");
    assert_eq!(result.status, SessionStatus::Completed);
    let cost = &result.cost;
    assert!((cost.energy_kwh - 0.8).abs() < 1e-9);
    assert!((cost.grid_kwh - 0.4).abs() < 1e-9);
    assert!((cost.solar_kwh - 0.4).abs() < 1e-9);
    assert!((cost.battery_kwh - 0.0).abs() < 1e-9);
    // (0,5*0,30 + 0,5*0,05) * 0,8 = 0,14
    assert!((cost.energy_cost_eur - 0.14).abs() < 1e-9);
    assert!((cost.fixed_cost_eur - 0.016).abs() < 1e-9);
    assert!((cost.total_eur - 0.156).abs() < 1e-9);
    // 0,8 kWh * vast tarief 0,25
    assert!((cost.compensation_eur - 0.2).abs() < 1e-9);
    assert!((cost.net_eur - 0.0).abs() < 1e-9);
    assert!((cost.profit_eur - 0.044).abs() < 1e-9);
    assert!((cost.effective_price_eur_kwh - 0.195).abs() < 1e-9);
    assert_eq!(cost.detail["mid_meter"], json!(1.0));
    assert!((cost.detail["allocated_kwh"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    assert!((cost.detail["fixed_cost_per_kwh"].as_f64().unwrap() - 0.02).abs() < 1e-9);
    assert_eq!(cost.detail["compensation"]["mode"], json!("fixed"));
    assert!((cost.detail["compensation"]["rate_eur_kwh"].as_f64().unwrap() - 0.25).abs() < 1e-9);
    assert!((result.compensation_eur - 0.2).abs() < 1e-9);

    // Opgeslagen sessie is bijgewerkt.
    let stored = store.get_ev_session("s1").unwrap().unwrap();
    assert_eq!(stored.status, SessionStatus::Completed);
    assert!((stored.cost.total_eur - 0.156).abs() < 1e-9);

    // Vergoeding staat als credit in het grootboek.
    let now = Utc::now();
    let credits = store
        .compensation_credits_between(now - Duration::days(1), now + Duration::days(1))
        .unwrap();
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0]["credit_id"], json!("comp-s1"));
    assert!((credits[0]["amount_eur"].as_f64().unwrap() - 0.2).abs() < 1e-9);
    assert_eq!(credits[0]["status"], json!("registered"));
}

#[test]
fn finalize_uses_allocated_energy_when_session_energy_is_zero() {
    let (_db, store) = setup();
    let config = config_with_asset(&["mid_meter"], "raedian");
    seed_interval(&store);
    store.upsert_ev_session(&session("s0", 0.0, "mid")).unwrap();
    let result = EvCostService::new(&store, &config)
        .finalize_session("s0")
        .unwrap()
        .unwrap();
    let cost = &result.cost;
    assert!((cost.energy_kwh - 1.0).abs() < 1e-9);
    assert!((cost.energy_cost_eur - 0.175).abs() < 1e-9);
    assert!((cost.fixed_cost_eur - 0.02).abs() < 1e-9);
    assert!((cost.total_eur - 0.195).abs() < 1e-9);
    assert!((cost.compensation_eur - 0.25).abs() < 1e-9);
    assert!((cost.net_eur - 0.0).abs() < 1e-9);
    assert!((cost.profit_eur - 0.055).abs() < 1e-9);
}

#[test]
fn finalize_without_mid_meter_withholds_compensation_and_adds_note() {
    let (_db, store) = setup();
    let config = config_with_asset(&[], "smappee");
    seed_interval(&store);
    let mut s = session("s2", 0.8, "p1");
    s.notes = "bestaand".to_string();
    store.upsert_ev_session(&s).unwrap();
    let result = EvCostService::new(&store, &config)
        .finalize_session("s2")
        .unwrap()
        .unwrap();
    let cost = &result.cost;
    assert_eq!(cost.detail["mid_meter"], json!(0.0));
    assert!((cost.compensation_eur - 0.0).abs() < 1e-9);
    assert!((cost.net_eur - cost.total_eur).abs() < 1e-9);
    assert!((cost.profit_eur + cost.total_eur).abs() < 1e-9);
    assert_eq!(
        result.notes,
        "bestaand Geen MID-meter vastgesteld; laadvergoeding niet toegekend."
    );
    let now = Utc::now();
    let credits = store
        .compensation_credits_between(now - Duration::days(1), now + Duration::days(1))
        .unwrap();
    assert!(credits.is_empty());
}

#[test]
fn raedian_adapter_defaults_to_mid_unless_explicitly_disabled() {
    let (_db, store) = setup();
    seed_interval(&store);
    let mut config = config_with_asset(&[], "raedian");
    config.adapters = serde_json::from_value(json!([{
        "id": "raedian",
        "type": "raedian",
        "enabled": true,
        "options": {}
    }]))
    .unwrap();
    store.upsert_ev_session(&session("s3", 0.8, "raedian_meter")).unwrap();
    let result = EvCostService::new(&store, &config)
        .finalize_session("s3")
        .unwrap()
        .unwrap();
    assert_eq!(result.cost.detail["mid_meter"], json!(1.0));
    assert!(result.compensation_eur > 0.0);

    // Expliciet uitgeschakelde MID-optie: geen vergoeding.
    config.adapters[0]
        .options
        .insert("mid_meter".to_string(), json!("false"));
    store.upsert_ev_session(&session("s4", 0.8, "raedian_meter")).unwrap();
    let result = EvCostService::new(&store, &config)
        .finalize_session("s4")
        .unwrap()
        .unwrap();
    assert_eq!(result.cost.detail["mid_meter"], json!(0.0));
    assert_eq!(result.compensation_eur, 0.0);
}

#[test]
fn finalize_dynamic_compensation_uses_market_prices() {
    let (_db, store) = setup();
    let mut config = config_with_asset(&["mid_meter"], "raedian");
    config.compensation.mode = "dynamic".to_string();
    config.compensation.rate_eur_kwh = 0.0;
    config.compensation.dynamic_surcharge_eur_kwh = 0.05;
    config.compensation.dynamic_surcharge_pct = 10.0;
    config.compensation.backup_rate_eur_kwh = 0.5;
    config.compensation.dynamic_interval = "hour".to_string();
    seed_interval(&store);
    let slot = PriceSlot {
        start: t0(),
        end: t0() + Duration::minutes(15),
        import_eur_kwh: 0.30,
        export_eur_kwh: 0.10,
        market_eur_kwh: Some(0.20),
        components: Default::default(),
        source: PriceSource::Manual,
        confidence: 1.0,
    };
    let series = PriceSeries::new(vec![slot], PriceSource::Manual).unwrap();
    store.save_prices(&series).unwrap();
    store.upsert_ev_session(&session("sd", 1.0, "mid")).unwrap();
    let result = EvCostService::new(&store, &config)
        .finalize_session("sd")
        .unwrap()
        .unwrap();
    // (0,20 + 0,05) * 1,10 = 0,275 per kWh
    assert!((result.cost.compensation_eur - 0.275).abs() < 1e-9);
    assert!((result.cost.detail["compensation"]["rate_eur_kwh"].as_f64().unwrap() - 0.275).abs() < 1e-9);
}

#[test]
fn compensation_per_kwh_rules() {
    // Vast tarief, nooit negatief.
    assert_eq!(per_kwh("fixed", Some(0.9), 0.25, 0.05, 10.0, 0.5), 0.25);
    assert_eq!(per_kwh("fixed", None, -0.25, 0.05, 10.0, 0.5), 0.0);
    // Dynamisch: (markt + toeslag) * (1 + pct), marktdeel nooit negatief.
    assert!((per_kwh("dynamic", Some(0.20), 0.0, 0.05, 10.0, 0.5) - 0.275).abs() < 1e-12);
    assert!((per_kwh("dynamic", Some(-0.10), 0.0, 0.05, 10.0, 0.5) - 0.055).abs() < 1e-12);
    // Ontbrekende of nul marktprijs → back-uptarief.
    assert_eq!(per_kwh("dynamic", None, 0.0, 0.05, 10.0, 0.5), 0.5);
    assert_eq!(per_kwh("dynamic", Some(0.0), 0.0, 0.05, 10.0, 0.5), 0.5);
    assert_eq!(per_kwh("dynamic", None, 0.0, 0.05, 10.0, -0.5), 0.0);
}

#[test]
fn compensation_average_rate_hour_vs_quarter() {
    let slot1 = PriceSlot {
        start: t0(),
        end: t0() + Duration::minutes(15),
        import_eur_kwh: 0.30,
        export_eur_kwh: 0.10,
        market_eur_kwh: None,
        components: Default::default(),
        source: PriceSource::Manual,
        confidence: 1.0,
    };
    let slot2 = PriceSlot {
        start: t0() + Duration::minutes(15),
        end: t0() + Duration::minutes(30),
        import_eur_kwh: 0.30,
        export_eur_kwh: 0.10,
        market_eur_kwh: Some(0.20),
        components: Default::default(),
        source: PriceSource::Manual,
        confidence: 1.0,
    };
    // Uurgroepering: alleen de beprijsde marktprijs telt, daarna één tarief
    // voor het hele uur.
    let hourly = average_rate(
        &[slot1.clone(), slot2.clone()],
        "dynamic",
        0.0,
        0.05,
        10.0,
        0.5,
        "hour",
    )
    .unwrap();
    assert!((hourly - 0.275).abs() < 1e-12);
    // Kwartiergroepering: het onbeprijsde kwartier valt terug op back-up.
    let quarterly = average_rate(&[slot1, slot2], "dynamic", 0.0, 0.05, 10.0, 0.5, "quarter")
        .unwrap();
    assert!((quarterly - 0.3875).abs() < 1e-12);
    // Vast tarief in average_rate.
    assert_eq!(average_rate(&[], "fixed", 0.25, 0.0, 0.0, 0.0, "hour"), None);
}

#[test]
fn stale_legacy_profit_and_net_are_normalized_on_read() {
    let (_db, store) = setup();

    // Historische sessie met vergoeding en kostprijs, maar winst 0.
    let mut legacy = session("legacy", 8.266, "mid");
    legacy.status = SessionStatus::Completed;
    legacy.compensation_eur = 3.470145;
    legacy.cost.total_eur = 2.602528;
    legacy.cost.compensation_eur = 3.470145;
    legacy.cost.profit_eur = 0.0;
    legacy.cost.net_eur = 0.0;
    store.upsert_ev_session(&legacy).unwrap();

    let stored = store.get_ev_session("legacy").unwrap().unwrap();
    assert!(
        (stored.cost.profit_eur - 0.867617).abs() < 1e-9,
        "{:?}",
        stored.cost
    );
    assert!(stored.cost.net_eur.abs() < 1e-9);
    let recent = store.recent_ev_sessions(10).unwrap();
    assert!((recent[0].cost.profit_eur - 0.867617).abs() < 1e-9);

    // Sessie waarbij de vergoeding lager is dan de kostprijs: de winst is
    // negatief en het netto bedrag is het restant dat de gebruiker betaalt.
    let mut loss = session("loss", 1.0, "mid");
    loss.status = SessionStatus::Completed;
    loss.compensation_eur = 0.10;
    loss.cost.total_eur = 0.25;
    loss.cost.profit_eur = 0.0;
    loss.cost.net_eur = 0.0;
    store.upsert_ev_session(&loss).unwrap();
    let stored = store.get_ev_session("loss").unwrap().unwrap();
    assert!((stored.cost.profit_eur + 0.15).abs() < 1e-9, "{:?}", stored.cost);
    assert!((stored.cost.net_eur - 0.15).abs() < 1e-9, "{:?}", stored.cost);
}

#[test]
fn battery_energy_cost_includes_charge_and_discharge_efficiency() {
    let (_db, store) = setup();
    let mut config = config_with_asset(&["mid_meter", "set_current"], "raedian");
    config.ledger.fixed_cost_per_kwh = 0.0;
    config.battery.charge_efficiency = Some(0.90);
    config.battery.discharge_efficiency = Some(0.80);
    seed_battery_interval(&store, 0.15);
    // De sessiemeter noteert 0,8 kWh; de toerekening is 1,0 kWh. De
    // batterijkosten moeten met dezelfde schaal worden omgerekend.
    store.upsert_ev_session(&session("sb", 0.8, "mid")).unwrap();

    let result = EvCostService::new(&store, &config)
        .finalize_session("sb")
        .unwrap()
        .expect("sessie sb");
    // 0,8 * 0,15 / (0,90 * 0,80) = 0,166667... voor de sessie.
    let expected = 0.8 * 0.15 / (0.90 * 0.80);
    assert!((result.cost.battery_kwh - 0.8).abs() < 1e-9);
    assert!(
        (result.cost.energy_cost_eur - expected).abs() < 1e-6,
        "{:?}",
        result.cost
    );
    assert!((result.cost.total_eur - expected).abs() < 1e-6);
    assert!((result.cost.compensation_eur - 0.20).abs() < 1e-9);
    assert!((result.cost.profit_eur - (0.20 - expected)).abs() < 1e-6);

    let battery = result.cost.detail.get("battery").expect("accu-detail");
    assert!((battery["purchase_eur_kwh"].as_f64().unwrap() - 0.15).abs() < 1e-9);
    assert!((battery["energy_cost_eur"].as_f64().unwrap() - expected).abs() < 1e-6);
    assert!((battery["charge_efficiency"].as_f64().unwrap() - 0.90).abs() < 1e-9);
    assert!((battery["discharge_efficiency"].as_f64().unwrap() - 0.80).abs() < 1e-9);
    assert!((battery["round_trip_efficiency"].as_f64().unwrap() - 0.72).abs() < 1e-9);
}

#[test]
fn battery_energy_cost_falls_back_to_legacy_round_trip() {
    let (_db, store) = setup();
    let mut config = config_with_asset(&["mid_meter", "set_current"], "raedian");
    config.ledger.fixed_cost_per_kwh = 0.0;
    config.battery.charge_efficiency = None;
    config.battery.discharge_efficiency = None;
    config.battery.efficiency = 0.81;
    seed_battery_interval(&store, 0.15);
    store.upsert_ev_session(&session("sb-legacy", 1.0, "mid")).unwrap();

    let result = EvCostService::new(&store, &config)
        .finalize_session("sb-legacy")
        .unwrap()
        .expect("sessie sb-legacy");
    // Legacy round-trip 0,81 wordt als sqrt verdeeld over laden en ontladen.
    let expected = 0.15 / 0.81;
    assert!(
        (result.cost.energy_cost_eur - expected).abs() < 1e-6,
        "{:?}",
        result.cost
    );
    let battery = result.cost.detail.get("battery").expect("accu-detail");
    assert!((battery["round_trip_efficiency"].as_f64().unwrap() - 0.81).abs() < 1e-9);
}
