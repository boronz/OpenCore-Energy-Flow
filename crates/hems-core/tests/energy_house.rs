//! Gedragstests voor het Energiehuis-overzicht — port van
//! `hems/core/energy_house.py`.

use chrono::{TimeZone, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{AssetState, HouseState};
use hems_core::energy_house::{appliance_layout, build_energy_house};
use serde_json::{json, Map, Value};

fn rows(value: Value) -> Vec<Map<String, Value>> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_object().unwrap().clone())
        .collect()
}

fn config() -> HemsConfig {
    let mut config = HemsConfig::default();
    config.assets = serde_json::from_value(json!([
        {"id": "pv", "name": "PV", "kind": "pv_inverter", "adapter": "sim", "enabled": true},
        {"id": "grid", "name": "Netmeter", "kind": "grid_meter", "adapter": "sim", "enabled": true},
        {"id": "battery", "name": "Accu", "kind": "battery", "adapter": "sim", "enabled": true},
        {"id": "ev", "name": "EV", "kind": "ev_charger", "adapter": "sim", "enabled": true},
        {"id": "heat_pump", "name": "Warmtepomp", "kind": "heat_pump", "adapter": "sim", "enabled": true},
        {"id": "plug1", "name": "Stekker A", "kind": "smart_plug", "adapter": "sim", "enabled": true},
        {"id": "plug2", "name": "Stekker B", "kind": "smart_plug", "adapter": "sim", "enabled": true}
    ]))
    .unwrap();
    config.battery.enabled = true;
    config.ev.enabled = true;
    config
}

fn house() -> HouseState {
    let mut house = HouseState::default();
    house.now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    house.meter = Some(
        serde_json::from_value(json!({"power_import_w": 1200.0, "power_export_w": 50.0})).unwrap(),
    );
    house.pv_power_w = 2000.0;
    house.baseload_w = 500.0;
    house.battery = Some(
        serde_json::from_value(json!({"soc_pct": 62.5, "power_w": 300.0})).unwrap(),
    );
    house.ev = Some(serde_json::from_value(json!({"power_w": 1400.0})).unwrap());
    house.thermal = Some(serde_json::from_value(json!({"power_w": 900.0})).unwrap());
    house.assets = serde_json::from_value::<Vec<AssetState>>(json!([
        {"asset_id": "plug1", "kind": "smart_plug", "power_w": 0.0, "online": true,
         "extra": {"plug_power_w": 150.0, "switch_on": true}},
        {"asset_id": "plug2", "kind": "smart_plug", "power_w": 0.0, "online": true,
         "extra": {"plug_power_w": null}}
    ]))
    .unwrap();
    house
}

fn intervals() -> Vec<Map<String, Value>> {
    rows(json!([
        {"interval_start": "2026-12-31T23:00:00Z", "interval_end": "2027-01-01T11:00:00Z",
         "grid_import_kwh": 1.0, "grid_export_kwh": 0.2, "solar_kwh": 2.0,
         "battery_charge_kwh": 0.3, "battery_discharge_kwh": 0.4,
         "ev_kwh": 0.6, "heat_pump_kwh": 0.5},
        {"interval_start": "2027-01-01T11:00:00Z", "interval_end": "2027-01-01T11:15:00Z",
         "grid_import_kwh": 0.5, "grid_export_kwh": 0.1, "solar_kwh": 1.0,
         "battery_charge_kwh": 0.0, "battery_discharge_kwh": 0.2,
         "ev_kwh": 0.4, "heat_pump_kwh": 0.3},
        // Lopend/toekomstig interval valt buiten de cutoff en de totalen.
        {"interval_start": "2027-01-01T12:00:00Z", "interval_end": "2027-01-01T13:00:00Z",
         "grid_import_kwh": 99.0, "grid_export_kwh": 99.0, "solar_kwh": 99.0,
         "battery_charge_kwh": 99.0, "battery_discharge_kwh": 99.0,
         "ev_kwh": 99.0, "heat_pump_kwh": 99.0}
    ]))
}

#[test]
fn energy_house_current_flows_and_today_totals() {
    let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let allocations = rows(json!([
        {"asset_id": "plug1", "total_kwh": 0.8},
        {"asset_id": "ev", "total_kwh": 5.0}
    ]));
    let data = build_energy_house(&house(), &config(), &intervals(), &allocations, Some(now));

    assert_eq!(data["as_of"], json!("2027-01-01T12:00:00+00:00"));
    let configured = &data["configured"];
    assert_eq!(configured["solar"], json!(true));
    assert_eq!(configured["grid"], json!(true));
    assert_eq!(configured["battery"], json!(true));
    assert_eq!(configured["ev"], json!(true));
    assert_eq!(configured["heat_pump"], json!(true));
    assert_eq!(configured["appliances"], json!(true));
    assert_eq!(configured["any"], json!(true));

    let current = &data["current"];
    assert!((current["grid_w"].as_f64().unwrap() - 1150.0).abs() < 1e-9);
    assert!((current["grid_import_w"].as_f64().unwrap() - 1200.0).abs() < 1e-9);
    assert!((current["grid_export_w"].as_f64().unwrap() - 50.0).abs() < 1e-9);
    assert!((current["solar_w"].as_f64().unwrap() - 2000.0).abs() < 1e-9);
    assert!((current["battery_w"].as_f64().unwrap() - 300.0).abs() < 1e-9);
    assert!((current["battery_charge_w"].as_f64().unwrap() - 300.0).abs() < 1e-9);
    assert!((current["battery_discharge_w"].as_f64().unwrap()).abs() < 1e-9);
    assert!((current["battery_soc_pct"].as_f64().unwrap() - 62.5).abs() < 1e-9);
    assert!((current["ev_w"].as_f64().unwrap() - 1400.0).abs() < 1e-9);
    assert!((current["heat_pump_w"].as_f64().unwrap() - 900.0).abs() < 1e-9);
    assert!((current["appliance_w"].as_f64().unwrap() - 150.0).abs() < 1e-9);
    assert!((current["home_w"].as_f64().unwrap() - 2800.0).abs() < 1e-9);

    let today = &data["today"];
    assert_eq!(today["until"], json!("2027-01-01T11:15:00+00:00"));
    assert!((today["grid_import_kwh"].as_f64().unwrap() - 1.5).abs() < 1e-9);
    assert!((today["grid_export_kwh"].as_f64().unwrap() - 0.3).abs() < 1e-9);
    assert!((today["solar_kwh"].as_f64().unwrap() - 3.0).abs() < 1e-9);
    assert!((today["battery_charge_kwh"].as_f64().unwrap() - 0.3).abs() < 1e-9);
    assert!((today["battery_discharge_kwh"].as_f64().unwrap() - 0.6).abs() < 1e-9);
    assert!((today["ev_kwh"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    assert!((today["heat_pump_kwh"].as_f64().unwrap() - 0.8).abs() < 1e-9);
    assert!((today["appliance_kwh"].as_f64().unwrap() - 0.8).abs() < 1e-9);
    assert!((today["home_kwh"].as_f64().unwrap() - 4.5).abs() < 1e-9);

    let overige = &data["overige"];
    assert!((overige["power_w"].as_f64().unwrap() - 350.0).abs() < 1e-9);
    assert!((overige["today_kwh"].as_f64().unwrap() - 1.9).abs() < 1e-9);
    assert_eq!(overige["power_available"], json!(true));
    assert_eq!(overige["today_kwh_available"], json!(true));
    assert_eq!(overige["estimated"], json!(true));

    let appliances = data["appliances"].as_array().unwrap();
    assert_eq!(appliances.len(), 2);
    assert_eq!(appliances[0]["id"], json!("plug1"));
    assert_eq!(appliances[0]["kind"], json!("smart_plug"));
    assert!((appliances[0]["power_w"].as_f64().unwrap() - 150.0).abs() < 1e-9);
    assert!((appliances[0]["today_kwh"].as_f64().unwrap() - 0.8).abs() < 1e-9);
    assert_eq!(appliances[0]["power_available"], json!(true));
    assert_eq!(appliances[0]["today_kwh_available"], json!(true));
    assert_eq!(appliances[0]["online"], json!(true));
    assert_eq!(appliances[0]["switch_on"], json!(true));
    // Geen vermogensmeting: null en niet als 0 W meetellen.
    assert_eq!(appliances[1]["power_w"], Value::Null);
    assert_eq!(appliances[1]["today_kwh"], Value::Null);
    assert_eq!(appliances[1]["power_available"], json!(false));
    assert_eq!(appliances[1]["today_kwh_available"], json!(false));
    assert_eq!(appliances[1]["switch_on"], Value::Null);
}

#[test]
fn disabled_features_and_live_thermal_configure_the_picture() {
    let mut config = config();
    config.battery.enabled = false;
    config.ev.enabled = false;
    // Warmtepomp-asset weg, maar de runtime meet er wel één.
    config.assets.retain(|asset| asset.id != "heat_pump");
    let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let data = build_energy_house(&house(), &config, &intervals(), &[], Some(now));
    let configured = &data["configured"];
    assert_eq!(configured["battery"], json!(false));
    assert_eq!(configured["ev"], json!(false));
    assert_eq!(configured["heat_pump"], json!(true));
    assert_eq!(data["current"]["battery_w"], Value::Null);
    assert_eq!(data["current"]["battery_soc_pct"], Value::Null);
    assert_eq!(data["current"]["ev_w"], Value::Null);
    assert!((data["current"]["heat_pump_w"].as_f64().unwrap() - 900.0).abs() < 1e-9);
}

#[test]
fn without_completed_intervals_daytotals_are_unavailable() {
    let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let future = rows(json!([
        {"interval_end": "2027-01-01T13:00:00Z", "grid_import_kwh": 5.0}
    ]));
    let data = build_energy_house(&house(), &config(), &future, &[], Some(now));
    assert_eq!(data["today"]["home_kwh"], json!(0.0));
    assert_eq!(data["today"]["until"], Value::Null);
    assert_eq!(data["overige"]["today_kwh"], Value::Null);
    assert_eq!(data["overige"]["today_kwh_available"], json!(false));
    assert_eq!(data["appliances"][0]["today_kwh"], Value::Null);
    assert_eq!(data["appliances"][0]["today_kwh_available"], json!(false));
}

#[test]
fn appliance_layout_staffel() {
    let cases = [(0, 3, 0, 0), (6, 3, 6, 0), (7, 4, 7, 0), (8, 4, 8, 0), (9, 5, 9, 0), (10, 5, 10, 0), (11, 5, 10, 1)];
    for (count, rows, visible, hidden) in cases {
        let layout = appliance_layout(count);
        assert_eq!(layout["columns"], json!(2));
        assert_eq!(layout["rows"], json!(rows), "count {count}");
        assert_eq!(layout["panel"], json!(rows));
        assert_eq!(layout["visible"], json!(visible), "count {count}");
        assert_eq!(layout["hidden"], json!(hidden), "count {count}");
    }
}
