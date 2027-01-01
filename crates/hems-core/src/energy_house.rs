//! Actuele energiestromen en dagtotalen voor het Energiehuis-overzicht.
//!
//! Rust-port van `hems/core/energy_house.py`. De module is puur en read-only:
//! de API combineert de live `HouseState` met de afgeronde kwartierintervallen
//! en toerekeningen uit het grootboek.

use crate::config::HemsConfig;
use crate::domain::{
    round_to, AssetConfig, AssetKind, AssetState, HouseState,
};
use crate::timeutil::parse_datetime;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

fn enabled_assets<'a>(config: &'a HemsConfig, kinds: &[AssetKind]) -> Vec<&'a AssetConfig> {
    config
        .assets
        .iter()
        .filter(|asset| asset.enabled && kinds.contains(&asset.kind))
        .collect()
}

fn round_opt(value: Option<f64>, digits: u32) -> Option<f64> {
    value.map(|value| round_to(value, digits))
}

/// Port van `_smart_plug_power`: geeft het gemeten stopcontactvermogen en of
/// die meting echt bestaat. De HA-adapter zet `extra["plug_power_w"]` altijd,
/// ook als er geen vermogensentiteit is gekoppeld; `null` betekent expliciet
/// "geen meting".
fn smart_plug_power(state: Option<&AssetState>) -> (Option<f64>, bool) {
    let Some(state) = state else {
        return (None, false);
    };
    if let Some(raw) = state.extra.get("plug_power_w") {
        if raw.is_null() {
            return (None, false);
        }
        return match raw.as_f64() {
            Some(value) => (Some(value.max(0.0)), true),
            None => (None, false),
        };
    }
    // Rust-adapterstatussen hebben altijd een numerieke `power_w`; die telt
    // als meting (Python onderscheidt een ontbrekende `None`).
    (Some(state.power_w.max(0.0)), true)
}

fn switch_on(state: Option<&AssetState>) -> Option<bool> {
    state
        .and_then(|state| state.extra.get("switch_on"))
        .and_then(Value::as_bool)
}

fn number(row: &Map<String, Value>, key: &str) -> f64 {
    row.get(key)
        .and_then(Value::as_f64)
        .map(|value| value.max(0.0))
        .unwrap_or(0.0)
}

fn interval_end(row: &Map<String, Value>) -> Option<DateTime<Utc>> {
    row.get("interval_end")
        .and_then(Value::as_str)
        .and_then(|raw| parse_datetime(raw).ok())
}

/// Port van `appliance_layout`: altijd twee kolommen; 0-6 apparaten → 3
/// rijen, 7-8 → 4 rijen, 9+ → 5 rijen; boven de tien blijven de eerste tien
/// zichtbaar en telt de rest als "meer".
pub fn appliance_layout(count: i64) -> Value {
    let safe_count = count.max(0);
    let rows = if safe_count <= 6 {
        3
    } else if safe_count <= 8 {
        4
    } else {
        5
    };
    let visible = safe_count.min(10);
    json!({
        "columns": 2,
        "rows": rows,
        "panel": rows,
        "visible": visible,
        "hidden": (safe_count - visible).max(0),
    })
}

struct Appliance {
    id: String,
    name: String,
    kind: String,
    power_w: Option<f64>,
    today_kwh: Option<f64>,
    power_available: bool,
    today_kwh_available: bool,
    online: bool,
    switch_on: Option<bool>,
}

fn iso_utc(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::AutoSi, false)
}

/// Port van `build_energy_house`.
pub fn build_energy_house(
    house: &HouseState,
    config: &HemsConfig,
    intervals: &[Map<String, Value>],
    allocations: &[Map<String, Value>],
    as_of: Option<DateTime<Utc>>,
) -> Value {
    let now = as_of.unwrap_or(house.now);
    // Dagtotalen lopen alleen tot en met het laatste afgeronde kwartier. Een
    // lopend of toekomstig interval mag de cutoff en de totalen niet
    // beïnvloeden.
    let intervals: Vec<&Map<String, Value>> = intervals
        .iter()
        .filter(|row| match interval_end(row) {
            None => true,
            Some(end) => end <= now,
        })
        .collect();

    let pv_assets = enabled_assets(config, &[AssetKind::PvInverter]);
    let grid_assets = enabled_assets(config, &[AssetKind::GridMeter]);
    let battery_assets = enabled_assets(config, &[AssetKind::Battery]);
    let ev_assets = enabled_assets(config, &[AssetKind::EvCharger]);
    let heat_pump_assets = enabled_assets(config, &[AssetKind::HeatPump]);
    let plug_assets = enabled_assets(config, &[AssetKind::SmartPlug]);

    let solar_configured = !pv_assets.is_empty();
    let grid_configured = !grid_assets.is_empty();
    let battery_configured = !battery_assets.is_empty() && config.battery.enabled;
    let ev_configured = !ev_assets.is_empty() && config.ev.enabled;
    let heat_pump_configured = !heat_pump_assets.is_empty() || house.thermal.is_some();
    let appliances_configured = !plug_assets.is_empty();
    let any_configured = solar_configured
        || grid_configured
        || battery_configured
        || ev_configured
        || heat_pump_configured
        || appliances_configured;

    // -- actuele meetwaarden -------------------------------------------------
    let meter = if grid_configured {
        house.meter.as_ref()
    } else {
        None
    };
    let grid_w = meter.map(|m| m.net_power_w());
    let grid_import_w = meter.map(|m| m.power_import_w);
    let grid_export_w = meter.map(|m| m.power_export_w);

    let solar_w = if solar_configured {
        Some(house.pv_power_w.max(0.0))
    } else {
        None
    };

    let battery = if battery_configured {
        house.battery.as_ref()
    } else {
        None
    };
    let battery_w = battery.map(|b| b.power_w);
    let battery_soc = battery.map(|b| b.soc_pct);
    let battery_charge_w = battery_w.map(|w| w.max(0.0));
    let battery_discharge_w = battery_w.map(|w| (-w).max(0.0));

    let ev = if ev_configured { house.ev.as_ref() } else { None };
    let ev_w = ev.map(|e| e.power_w);

    let thermal = if heat_pump_configured {
        house.thermal.as_ref()
    } else {
        None
    };
    let heat_pump_w = thermal.map(|t| t.power_w);

    let states_by_id: HashMap<&str, &AssetState> = house
        .assets
        .iter()
        .map(|state| (state.asset_id.as_str(), state))
        .collect();
    let mut appliances: Vec<Appliance> = Vec::new();
    let mut measured_plug_total_w = 0.0;
    let mut any_plug_measurement_missing = false;
    for asset in &plug_assets {
        let state = states_by_id.get(asset.id.as_str()).copied();
        let (power_w, power_available) = smart_plug_power(state);
        if power_available {
            if let Some(power) = power_w {
                measured_plug_total_w += power;
            }
        } else {
            any_plug_measurement_missing = true;
        }
        appliances.push(Appliance {
            id: asset.id.clone(),
            name: asset.name.clone(),
            kind: asset.kind.as_str().to_string(),
            power_w: if power_available { round_opt(power_w, 1) } else { None },
            today_kwh: None,
            power_available,
            today_kwh_available: false,
            online: state.map(|state| state.online).unwrap_or(false),
            switch_on: switch_on(state),
        });
    }

    let appliance_w = if appliances_configured {
        Some(measured_plug_total_w)
    } else {
        None
    };

    let ev_measured_w = ev.map(|e| e.power_w);
    let hp_measured_w = thermal.map(|t| t.power_w);
    let home_available = meter.is_some();
    let home_w = if home_available {
        Some(
            (house.baseload_w
                + ev_measured_w.unwrap_or(0.0)
                + hp_measured_w.unwrap_or(0.0))
            .max(0.0),
        )
    } else {
        None
    };

    let ev_measurement_missing = ev_configured && ev.is_none();
    let hp_measurement_missing = heat_pump_configured && thermal.is_none();
    let current_estimated =
        ev_measurement_missing || hp_measurement_missing || any_plug_measurement_missing;
    let overige_w = home_w.map(|home| {
        (home
            - ev_measured_w.unwrap_or(0.0)
            - hp_measured_w.unwrap_or(0.0)
            - measured_plug_total_w)
            .max(0.0)
    });

    // -- dagtotalen tot en met het laatste afgeronde kwartier ----------------
    let mut grid_import_kwh = 0.0;
    let mut grid_export_kwh = 0.0;
    let mut solar_kwh = 0.0;
    let mut battery_charge_kwh = 0.0;
    let mut battery_discharge_kwh = 0.0;
    let mut ev_kwh = 0.0;
    let mut heat_pump_kwh = 0.0;
    let mut until: Option<DateTime<Utc>> = None;
    for row in &intervals {
        grid_import_kwh += number(row, "grid_import_kwh");
        grid_export_kwh += number(row, "grid_export_kwh");
        solar_kwh += number(row, "solar_kwh");
        battery_charge_kwh += number(row, "battery_charge_kwh");
        battery_discharge_kwh += number(row, "battery_discharge_kwh");
        ev_kwh += number(row, "ev_kwh");
        heat_pump_kwh += number(row, "heat_pump_kwh");
        if let Some(end) = interval_end(row) {
            if until.map(|current| end > current).unwrap_or(true) {
                until = Some(end);
            }
        }
    }
    let home_kwh = (grid_import_kwh + solar_kwh + battery_discharge_kwh
        - grid_export_kwh
        - battery_charge_kwh)
        .max(0.0);
    let day_available = !intervals.is_empty();
    let plug_ids: std::collections::HashSet<&str> =
        plug_assets.iter().map(|asset| asset.id.as_str()).collect();
    let mut allocation_totals: HashMap<String, f64> = HashMap::new();
    for row in allocations {
        let asset_id = row
            .get("asset_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if plug_ids.contains(asset_id) {
            *allocation_totals.entry(asset_id.to_string()).or_insert(0.0) +=
                number(row, "total_kwh");
        }
    }

    let mut appliance_kwh_total = 0.0;
    let mut any_appliance_today_missing = false;
    for appliance in &mut appliances {
        let has_allocation = allocation_totals.contains_key(&appliance.id);
        let day_value_available =
            day_available && (has_allocation || appliance.power_available);
        if day_value_available {
            let today_value = allocation_totals.get(&appliance.id).copied().unwrap_or(0.0);
            appliance.today_kwh = Some(round_to(today_value, 3));
            appliance.today_kwh_available = true;
            appliance_kwh_total += today_value;
        } else {
            appliance.today_kwh = None;
            appliance.today_kwh_available = false;
            if day_available {
                any_appliance_today_missing = true;
            }
        }
    }

    let day_estimated = current_estimated || any_appliance_today_missing;
    let overige_kwh = if day_available {
        Some(
            (home_kwh - ev_kwh - heat_pump_kwh - appliance_kwh_total).max(0.0),
        )
    } else {
        None
    };

    let appliances_value: Vec<Value> = appliances
        .iter()
        .map(|appliance| {
            json!({
                "id": appliance.id,
                "name": appliance.name,
                "kind": appliance.kind,
                "power_w": appliance.power_w,
                "today_kwh": appliance.today_kwh,
                "power_available": appliance.power_available,
                "today_kwh_available": appliance.today_kwh_available,
                "online": appliance.online,
                "switch_on": appliance.switch_on,
            })
        })
        .collect();
    let layout = appliance_layout(plug_assets.len() as i64);
    json!({
        "as_of": iso_utc(now),
        "configured": {
            "solar": solar_configured,
            "grid": grid_configured,
            "battery": battery_configured,
            "ev": ev_configured,
            "heat_pump": heat_pump_configured,
            "appliances": appliances_configured,
            "any": any_configured,
        },
        "current": {
            "grid_w": round_opt(grid_w, 1),
            "grid_import_w": round_opt(grid_import_w, 1),
            "grid_export_w": round_opt(grid_export_w, 1),
            "solar_w": round_opt(solar_w, 1),
            "battery_w": round_opt(battery_w, 1),
            "battery_charge_w": round_opt(battery_charge_w, 1),
            "battery_discharge_w": round_opt(battery_discharge_w, 1),
            "battery_soc_pct": round_opt(battery_soc, 1),
            "ev_w": round_opt(ev_w, 1),
            "heat_pump_w": round_opt(heat_pump_w, 1),
            "appliance_w": round_opt(appliance_w, 1),
            "home_w": round_opt(home_w, 1),
        },
        "today": {
            "until": until.map(iso_utc),
            "grid_import_kwh": round_to(grid_import_kwh, 3),
            "grid_export_kwh": round_to(grid_export_kwh, 3),
            "solar_kwh": round_to(solar_kwh, 3),
            "battery_charge_kwh": round_to(battery_charge_kwh, 3),
            "battery_discharge_kwh": round_to(battery_discharge_kwh, 3),
            "ev_kwh": round_to(ev_kwh, 3),
            "heat_pump_kwh": round_to(heat_pump_kwh, 3),
            "appliance_kwh": round_to(appliance_kwh_total, 3),
            "home_kwh": round_to(home_kwh, 3),
        },
        "overige": {
            "power_w": round_opt(overige_w, 1),
            "today_kwh": round_opt(overige_kwh, 3),
            "power_available": overige_w.is_some(),
            "today_kwh_available": overige_kwh.is_some(),
            "estimated": day_estimated,
        },
        "appliances": appliances_value,
        "layout": layout,
    })
}
