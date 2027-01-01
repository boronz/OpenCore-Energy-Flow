//! Gedragstests voor de adapter-laag: meterselectie, huisafleiding,
//! batterijgroep en de simulatie-adapter.

use chrono::{DateTime, Duration, TimeZone, Utc};
use hems_adapters::house;
use hems_adapters::manager::select_meter;
use hems_adapters::plugins::simulator;
use hems_adapters::Adapter;
use hems_core::config::{AdapterConfig, HemsConfig};
use hems_core::domain::{
    AssetConfig, AssetKind, AssetLimits, AssetState, Capability, CommandAction, ControlCommand,
    ControlSource, DeviceHealth, MeterReading,
};
use serde_json::{json, Map, Value};

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, sec: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, sec).unwrap()
}

fn meter_with_source(ts: DateTime<Utc>, l1: f64, import_w: f64, export_w: f64, source: &str) -> MeterReading {
    MeterReading {
        ts,
        received_ts: Some(ts),
        current_l1_a: l1,
        power_import_w: import_w,
        power_export_w: export_w,
        source: source.to_string(),
        ..Default::default()
    }
}

fn meter(ts: DateTime<Utc>, l1: f64, import_w: f64, export_w: f64) -> MeterReading {
    meter_with_source(ts, l1, import_w, export_w, "unknown")
}

fn asset_state(asset_id: &str, kind: AssetKind, power_w: f64) -> AssetState {
    AssetState {
        asset_id: asset_id.to_string(),
        kind,
        ts: Utc::now(),
        received_ts: None,
        source_ts: None,
        quality: hems_core::domain::MeasurementQuality::Good,
        sequence: 0,
        online: true,
        power_w,
        soc_pct: None,
        energy_kwh: None,
        temperature_c: None,
        current_a: None,
        phases: None,
        phase: None,
        health: DeviceHealth::Online,
        detail: String::new(),
        extra: Map::new(),
    }
}

// ---------------------------------------------------------------------------
// Meterselectie
// ---------------------------------------------------------------------------

#[test]
fn meter_selection_prefers_higher_priority_fresh_meter() {
    let now = utc(2026, 6, 1, 12, 0, 0);
    let p1 = meter_with_source(now, 10.0, 2000.0, 0.0, "homewizard_p1");
    let ct = meter_with_source(now, 10.0, 2100.0, 0.0, "deye_ct");
    let candidates = vec![(100, "deye".to_string(), ct), (110, "p1".to_string(), p1)];
    let (selected, warnings) = select_meter(&candidates, now);
    assert!(selected.is_some());
    assert_eq!(selected.unwrap().source, "homewizard_p1");
    assert!(warnings.is_empty());
}

#[test]
fn meter_selection_falls_back_when_primary_stale() {
    let now = utc(2026, 6, 1, 12, 0, 0);
    let stale_ts = now - Duration::seconds(30);
    let p1 = meter_with_source(stale_ts, 10.0, 2000.0, 0.0, "homewizard_p1");
    let ct = meter_with_source(now, 10.0, 2100.0, 0.0, "deye_ct");
    let candidates = vec![(100, "deye".to_string(), ct), (110, "p1".to_string(), p1)];
    let (selected, warnings) = select_meter(&candidates, now);
    assert!(selected.is_some());
    assert_eq!(selected.unwrap().source, "deye_ct");
    assert!(warnings.iter().any(|w| w.contains("verouderd")));
}

#[test]
fn meter_selection_uses_conservative_higher_current() {
    let now = utc(2026, 6, 1, 12, 0, 0);
    let p1 = meter(now, 10.0, 2000.0, 0.0);
    let mut ct = meter(now, 14.0, 2100.0, 0.0);
    ct.source = "deye_ct".to_string();
    let candidates = vec![(100, "deye".to_string(), ct), (110, "p1".to_string(), p1)];
    let (selected, warnings) = select_meter(&candidates, now);
    let selected = selected.unwrap();
    assert_eq!(selected.source, "deye_ct");
    assert!(warnings.iter().any(|w| w.contains("conservatieve")));
}

// ---------------------------------------------------------------------------
// Huisafleiding
// ---------------------------------------------------------------------------

fn sim_config() -> HemsConfig {
    let mut config = HemsConfig::default();
    config.assets = vec![
        AssetConfig {
            id: "grid".to_string(),
            name: "Meter".to_string(),
            kind: AssetKind::GridMeter,
            adapter: "sim".to_string(),
            enabled: true,
            capabilities: vec![Capability::MeasurePower, Capability::MeasurePhases],
            limits: AssetLimits { phases: 3, max_current_a: Some(25.0), ..Default::default() },
            priority: 50,
            options: Map::new(),
            brand: String::new(),
            model: String::new(),
            phase: None,
        },
        AssetConfig {
            id: "pv".to_string(),
            name: "PV".to_string(),
            kind: AssetKind::PvInverter,
            adapter: "sim".to_string(),
            enabled: true,
            capabilities: vec![Capability::MeasurePower],
            limits: AssetLimits { phases: 3, max_power_w: Some(5000.0), ..Default::default() },
            priority: 50,
            options: Map::new(),
            brand: String::new(),
            model: String::new(),
            phase: None,
        },
        AssetConfig {
            id: "battery".to_string(),
            name: "Accu".to_string(),
            kind: AssetKind::Battery,
            adapter: "sim".to_string(),
            enabled: true,
            capabilities: vec![Capability::MeasurePower, Capability::ReadSoc, Capability::SetPower],
            limits: AssetLimits {
                phases: 3,
                capacity_kwh: Some(10.0),
                max_charge_w: Some(5000.0),
                max_discharge_w: Some(5000.0),
                ..Default::default()
            },
            priority: 50,
            options: Map::new(),
            brand: String::new(),
            model: String::new(),
            phase: None,
        },
        AssetConfig {
            id: "ev_charger".to_string(),
            name: "EV".to_string(),
            kind: AssetKind::EvCharger,
            adapter: "sim".to_string(),
            enabled: true,
            capabilities: vec![Capability::MeasurePower, Capability::SetCurrent],
            limits: AssetLimits {
                phases: 3,
                min_current_a: Some(6.0),
                max_current_a: Some(16.0),
                ..Default::default()
            },
            priority: 50,
            options: Map::new(),
            brand: String::new(),
            model: String::new(),
            phase: None,
        },
    ];
    config.battery.enabled = true;
    config.ev.enabled = true;
    config
}

#[test]
fn build_house_derives_pv_battery_ev_and_baseload() {
    let config = sim_config();
    let tz = hems_core::timeutil::default_tz();
    let mut states = vec![
        asset_state("pv", AssetKind::PvInverter, -4000.0),
        asset_state("battery", AssetKind::Battery, 2000.0),
        asset_state("ev_charger", AssetKind::EvCharger, 5000.0),
    ];
    states[1].soc_pct = Some(50.0);
    states[2].extra.insert("connected".to_string(), json!(true));
    states[2].current_a = Some(7.2);
    let m = meter(Utc::now(), 9.0, 6000.0, 0.0);
    let house_state = house::build_house(&config, states, Some(m), tz, None);

    assert!((house_state.pv_power_w - 4000.0).abs() < 0.1);
    // baseload = net + pv + discharge - charge - ev - hp = 6000+4000-2000-5000 = 3000
    assert!((house_state.baseload_w - 3000.0).abs() < 0.1);
    let battery = house_state.battery.as_ref().unwrap();
    assert!((battery.soc_pct - 50.0).abs() < 0.1);
    assert!((battery.capacity_kwh - 10.0).abs() < 0.1);
    let ev = house_state.ev.as_ref().unwrap();
    assert!(ev.connected);
    assert!((ev.power_w - 5000.0).abs() < 0.1);
    assert!(house_state.thermal.is_none());
}

#[test]
fn build_house_falls_back_to_grid_state_for_meter() {
    let config = sim_config();
    let tz = hems_core::timeutil::default_tz();
    let mut grid = asset_state("grid", AssetKind::GridMeter, 1500.0);
    grid.current_a = Some(6.5);
    let house_state = house::build_house(&config, vec![grid], None, tz, None);
    let m = house_state.meter.as_ref().unwrap();
    assert!((m.power_import_w - 1500.0).abs() < 0.1);
    assert!((m.current_l1_a - 6.5).abs() < 0.1);
}

// ---------------------------------------------------------------------------
// Batterijgroep
// ---------------------------------------------------------------------------

#[test]
fn aggregate_battery_state_weights_by_capacity() {
    let mut config = sim_config();
    config.assets.push(AssetConfig {
        id: "battery2".to_string(),
        name: "Accu 2".to_string(),
        kind: AssetKind::Battery,
        adapter: "sim".to_string(),
        enabled: true,
        capabilities: vec![Capability::MeasurePower, Capability::ReadSoc, Capability::SetPower],
        limits: AssetLimits {
            phases: 1,
            capacity_kwh: Some(30.0),
            max_charge_w: Some(5000.0),
            max_discharge_w: Some(5000.0),
            ..Default::default()
        },
        priority: 50,
        options: Map::new(),
        brand: String::new(),
        model: String::new(),
        phase: Some(2),
    });
    let mut s1 = asset_state("battery", AssetKind::Battery, 1000.0);
    s1.soc_pct = Some(50.0);
    let mut s2 = asset_state("battery2", AssetKind::Battery, -500.0);
    s2.soc_pct = Some(80.0);
    let aggregate = house::aggregate_battery_state(&config, &[s1, s2]).unwrap();
    // Gewogen SoC: (50*10 + 80*30) / 40 = 72,5
    assert!((aggregate.soc_pct - 72.5).abs() < 0.01);
    assert!((aggregate.capacity_kwh - 40.0).abs() < 0.01);
    assert!((aggregate.power_w - 500.0).abs() < 0.01);
    // Alleen battery2 heeft een fase-indicatie (2), dus de groep-fase is 2.
    assert_eq!(aggregate.phase, Some(2));
}

#[test]
fn split_power_distributes_proportionally() {
    let config = sim_config();
    let units = house::battery_units(&config, &[]);
    assert_eq!(units.len(), 1);
    let mut state = asset_state("battery", AssetKind::Battery, 0.0);
    state.soc_pct = Some(50.0);
    let units = house::battery_units(&config, &[state]);
    let targets = house::split_power(&config, &units, 4000.0, None);
    assert_eq!(targets.len(), 1);
    let allocated = targets.get("battery").copied().unwrap();
    assert!((allocated - 4000.0).abs() < 1.0);
    // Ontladen: negatief
    let targets = house::split_power(&config, &units, -3000.0, None);
    let allocated = targets.get("battery").copied().unwrap();
    assert!((allocated + 3000.0).abs() < 1.0);
}

// ---------------------------------------------------------------------------
// Simulatie-adapter (command-gestuurd)
// ---------------------------------------------------------------------------

fn simulator_adapter() -> simulator::SimulatorAdapter {
    let config = sim_config();
    let adapter_config = AdapterConfig {
        id: "sim".to_string(),
        adapter_type: "simulator".to_string(),
        enabled: true,
        options: Map::new(),
    };
    let assets: Vec<AssetConfig> = config.assets.clone();
    simulator::build(&adapter_config, assets, hems_core::timeutil::default_tz())
}

#[tokio::test]
async fn simulator_follows_battery_setpoint() {
    let adapter = std::sync::Arc::new(simulator_adapter());
    // `start` verbruikt de Arc; klonen zodat de adapter bruikbaar blijft.
    adapter.clone().start().await.unwrap();
    // Eerste read om de tick-state te vullen.
    let _ = adapter.read().await;

    let command = ControlCommand {
        asset_id: "battery".to_string(),
        action: CommandAction::SetPower,
        value: Some(2500.0),
        mode: "setpoint".to_string(),
        payload: Default::default(),
        source: ControlSource::Optimizer,
        reason: "test".to_string(),
        valid_until: None,
        created_at: Utc::now(),
        command_id: String::new(),
    };
    let result = adapter.apply(&command).await;
    assert!(result.ok);
    assert!(result.applied);

    let snapshot = adapter.read().await;
    let battery = snapshot.states.iter().find(|s| s.asset_id == "battery").unwrap();
    assert!((battery.power_w - 2500.0).abs() < 1.0);
    assert!(snapshot.meter.is_some());
    let meter = snapshot.meter.unwrap();
    assert!(meter.power_import_w >= 0.0 || meter.power_export_w >= 0.0);
}

#[tokio::test]
async fn simulator_blocks_writes_in_safe_mode() {
    let adapter = std::sync::Arc::new(simulator_adapter());
    adapter.set_safe_mode(true);
    let command = ControlCommand {
        asset_id: "battery".to_string(),
        action: CommandAction::SetPower,
        value: Some(2500.0),
        mode: "setpoint".to_string(),
        payload: Default::default(),
        source: ControlSource::Safety,
        reason: "test".to_string(),
        valid_until: None,
        created_at: Utc::now(),
        command_id: String::new(),
    };
    let result = adapter.apply(&command).await;
    assert!(!result.ok);
}

#[tokio::test]
async fn simulator_rejects_unknown_asset() {
    let adapter = std::sync::Arc::new(simulator_adapter());
    let command = ControlCommand {
        asset_id: "onbekend".to_string(),
        action: CommandAction::SetPower,
        value: Some(100.0),
        mode: "setpoint".to_string(),
        payload: Default::default(),
        source: ControlSource::Optimizer,
        reason: "test".to_string(),
        valid_until: None,
        created_at: Utc::now(),
        command_id: String::new(),
    };
    let result = adapter.apply(&command).await;
    assert!(!result.ok);
}

#[tokio::test]
async fn simulator_accepts_pv_curtail() {
    let adapter = std::sync::Arc::new(simulator_adapter());
    adapter.clone().start().await.unwrap();
    let _ = adapter.read().await;

    let command = ControlCommand {
        asset_id: "pv".to_string(),
        action: CommandAction::Curtail,
        value: Some(0.0),
        mode: "setpoint".to_string(),
        payload: Default::default(),
        source: ControlSource::Optimizer,
        reason: "test".to_string(),
        valid_until: None,
        created_at: Utc::now(),
        command_id: String::new(),
    };
    let result = adapter.apply(&command).await;
    assert!(result.ok, "{}", result.message);
    assert!(result.applied, "{}", result.message);
    assert_eq!(result.message, "PV-uitvoer begrensd op 0 W");
}
