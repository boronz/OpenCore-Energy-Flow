//! Herkomst-toerekening per apparaat.
//!
//! Rust-port van `hems/core/ledger/allocation.py`. De som van alle
//! toegerekende kilowatturen sluit aan op het gemeten kwartierverbruik. Zon
//! en batterij worden eerst aan actieve lasten toegewezen; het restant komt
//! van het net. De keuze tussen proportioneel en prioriteit is expliciet en
//! wordt per interval in het detail bewaard.
//!
//! Waardering: netstroom tegen de actuele inkoopprijs, zon tegen de
//! ingestelde marginale kostprijs en accu-energie tegen de vermeden kosten.

use chrono::{DateTime, Utc};
use hems_core::domain::{round_to, AllocationRule, LedgerInterval};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct IntervalFlows {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub grid_import_kwh: f64,
    pub grid_export_kwh: f64,
    pub solar_kwh: f64,
    pub battery_charge_kwh: f64,
    pub battery_discharge_kwh: f64,
    pub ev_kwh: f64,
    pub heat_pump_kwh: f64,
    pub baseload_kwh: f64,
    pub cost_eur: f64,
    pub loads: BTreeMap<String, f64>,
    pub import_price_eur_kwh: f64,
    pub export_price_eur_kwh: f64,
}

fn as_float(value: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

/// Verdeel net-, zon- en batterij-energie over de actieve lasten.
///
/// Retourneert (intervalsamenvatting, toerekeningen). De toerekeningen
/// bevatten uitsluitend verbruik; batterijladen en export staan in de
/// intervalsamenvatting.
pub fn allocate(
    flows: &IntervalFlows,
    rule: AllocationRule,
    pv_cost_eur_kwh: f64,
    priorities: &BTreeMap<String, i64>,
) -> (Value, Vec<LedgerInterval>) {
    let loads: BTreeMap<String, f64> = flows
        .loads
        .iter()
        .filter_map(|(id, kwh)| {
            let value = as_float(*kwh);
            if value > 1e-9 {
                Some((id.clone(), value))
            } else {
                None
            }
        })
        .collect();
    let total_load: f64 = loads.values().sum();
    if total_load <= 1e-9 {
        let summary = json!({
            "grid_import_kwh": flows.grid_import_kwh,
            "grid_export_kwh": flows.grid_export_kwh,
            "solar_kwh": flows.solar_kwh,
            "battery_charge_kwh": flows.battery_charge_kwh,
            "battery_discharge_kwh": flows.battery_discharge_kwh,
            "baseload_kwh": 0.0,
            "total_load_kwh": 0.0,
            "reconciliation_kwh": flows.grid_import_kwh - flows.grid_export_kwh,
        });
        return (summary, Vec::new());
    }

    let mut ordered: Vec<String> = loads.keys().cloned().collect();
    ordered.sort_by(|a, b| {
        let pa = priorities.get(a).copied().unwrap_or(50);
        let pb = priorities.get(b).copied().unwrap_or(50);
        pa.cmp(&pb).then_with(|| a.cmp(b))
    });

    let solar_available = flows.solar_kwh.max(0.0);
    let battery_available = flows.battery_discharge_kwh.max(0.0);

    let mut solar_alloc: BTreeMap<String, f64> = loads.keys().map(|k| (k.clone(), 0.0)).collect();
    let mut battery_alloc: BTreeMap<String, f64> = loads.keys().map(|k| (k.clone(), 0.0)).collect();
    let mut grid_alloc: BTreeMap<String, f64> = loads.keys().map(|k| (k.clone(), 0.0)).collect();

    if rule == AllocationRule::Priority {
        let mut remaining = solar_available;
        for asset_id in &ordered {
            let take = remaining.min(*loads.get(asset_id).unwrap());
            solar_alloc.insert(asset_id.clone(), take);
            remaining -= take;
        }
        let mut remaining_battery = battery_available;
        for asset_id in &ordered {
            let free = loads.get(asset_id).unwrap() - solar_alloc.get(asset_id).unwrap();
            let take = remaining_battery.min(free);
            battery_alloc.insert(asset_id.clone(), take);
            remaining_battery -= take;
        }
    } else {
        let solar_ratio = (solar_available / total_load).min(1.0);
        for (asset_id, kwh) in &loads {
            solar_alloc.insert(asset_id.clone(), kwh * solar_ratio);
        }
        let remaining_load: BTreeMap<String, f64> = loads
            .keys()
            .map(|id| (id.clone(), loads[id] - solar_alloc[id]))
            .collect();
        let remaining_total: f64 = remaining_load.values().sum();
        let battery_ratio = if remaining_total > 0.0 {
            (battery_available / remaining_total).min(1.0)
        } else {
            0.0
        };
        for (asset_id, kwh) in &remaining_load {
            battery_alloc.insert(asset_id.clone(), kwh * battery_ratio);
        }
    }

    for (asset_id, kwh) in &loads {
        grid_alloc.insert(
            asset_id.clone(),
            (*kwh - solar_alloc[asset_id] - battery_alloc[asset_id]).max(0.0),
        );
    }

    // Het gemeten netverbruik dat naar de accu ging is een systeempost.
    let grid_to_battery =
        (flows.battery_charge_kwh - (flows.solar_kwh - total_load).max(0.0)).max(0.0);
    let allocated_grid: f64 = grid_alloc.values().sum();
    let expected_grid = (flows.grid_import_kwh - grid_to_battery).max(0.0);
    let reconciliation = expected_grid - allocated_grid;

    let mut allocations: Vec<LedgerInterval> = Vec::new();
    for asset_id in &ordered {
        let solar_kwh = round_to(*solar_alloc.get(asset_id).unwrap(), 6);
        let battery_kwh = round_to(*battery_alloc.get(asset_id).unwrap(), 6);
        let grid_kwh = round_to(*grid_alloc.get(asset_id).unwrap(), 6);
        let total_kwh = round_to(solar_kwh + battery_kwh + grid_kwh, 6);
        let cost = grid_kwh * flows.import_price_eur_kwh
            + solar_kwh * pv_cost_eur_kwh
            + battery_kwh * flows.import_price_eur_kwh;
        let mut detail = Map::new();
        detail.insert("rule".to_string(), json!(rule_as_str(rule)));
        detail.insert("solar_available_kwh".to_string(), json!(round_to(solar_available, 6)));
        detail.insert("battery_available_kwh".to_string(), json!(round_to(battery_available, 6)));
        detail.insert("grid_allocated_kwh".to_string(), json!(round_to(allocated_grid, 6)));
        detail.insert("grid_to_battery_kwh".to_string(), json!(round_to(grid_to_battery, 6)));
        allocations.push(LedgerInterval {
            interval_start: flows.start,
            interval_end: flows.end,
            asset_id: asset_id.clone(),
            grid_kwh,
            solar_kwh,
            battery_kwh,
            total_kwh,
            import_price_eur_kwh: flows.import_price_eur_kwh,
            export_price_eur_kwh: flows.export_price_eur_kwh,
            cost_eur: round_to(cost, 6),
            detail,
        });
    }

    let summary = json!({
        "grid_import_kwh": round_to(flows.grid_import_kwh, 6),
        "grid_export_kwh": round_to(flows.grid_export_kwh, 6),
        "solar_kwh": round_to(flows.solar_kwh, 6),
        "battery_charge_kwh": round_to(flows.battery_charge_kwh, 6),
        "battery_discharge_kwh": round_to(flows.battery_discharge_kwh, 6),
        "baseload_kwh": round_to(flows.loads.get("baseload").copied().unwrap_or(0.0), 6),
        "total_load_kwh": round_to(total_load, 6),
        "grid_to_battery_kwh": round_to(grid_to_battery, 6),
        "reconciliation_kwh": round_to(reconciliation, 6),
    });
    (summary, allocations)
}

fn rule_as_str(rule: AllocationRule) -> &'static str {
    match rule {
        AllocationRule::Proportional => "proportional",
        AllocationRule::Priority => "priority",
    }
}