//! Perfect-optimization backtest op historische grootboekdata.
//!
//! Rust-port van `hems/core/backtest.py`. De benchmark herspeelt een periode
//! met de werkelijke PV-productie, baseload en kwartierprijzen; EV en
//! warmtepomp worden als vaste last meegenomen en de accu wordt met volledige
//! voorkennis optimaal ingezet. Daarnaast simuleert de module de nulmeting
//! ("geen slimme sturing": de accu volgt de omvormer) en de
//! zelfconsumptiemodus (omvormer + goedkoop netladen).

use chrono::{DateTime, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    round_to, BacktestResult, BatteryState, OptimizationInput, OptimizationParams, PriceSlot,
    PriceSource, StrategyName, TimeSlot,
};
use hems_core::limits::planning_limit_a;
use hems_core::pricing::TariffEngine;
use hems_core::timeutil::{ensure_utc, floor_to, parse_datetime};
use hems_ledger::LedgerStore;
use serde_json::{json, Map, Value};

/// De planner-modi die in de vergelijking worden doorgerekend.
pub const PLANNER_BACKTEST_MODES: [StrategyName; 2] = [
    StrategyName::CostMinimization,
    StrategyName::SelfConsumption,
];

/// Sleutel van de nulmeting "geen slimme sturing".
pub const NO_SMART_CONTROL: &str = "no_smart_control";

fn map_f64(row: &Map<String, Value>, key: &str) -> f64 {
    row.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn map_str(row: &Map<String, Value>, key: &str) -> String {
    row.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Port van `_comparison_label`.
pub fn comparison_label(key: &str) -> String {
    if key == NO_SMART_CONTROL {
        return "Geen slimme sturing".to_string();
    }
    match key {
        "cost_minimization" => "Kostenminimalisatie".to_string(),
        "self_consumption" => "Zelfconsumptie".to_string(),
        "off" => "Uit".to_string(),
        other => other.to_string(),
    }
}

/// Port van `run_backtest`: benchmark met volledige voorkennis.
pub fn run_backtest(
    store: &LedgerStore,
    config: &HemsConfig,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> BacktestResult {
    let start = floor_to(ensure_utc(start), 15);
    let end = floor_to(ensure_utc(end), 15);
    let rows = store.energy_intervals(start, end).unwrap_or_default();
    if rows.is_empty() {
        return BacktestResult {
            period_start: start,
            period_end: end,
            actual_cost_eur: 0.0,
            optimized_cost_eur: 0.0,
            savings_eur: 0.0,
            savings_pct: 0.0,
            actual_import_kwh: 0.0,
            optimized_import_kwh: 0.0,
            actual_export_kwh: 0.0,
            optimized_export_kwh: 0.0,
            slots: 0,
            solver: String::new(),
            notes: vec!["Geen afgesloten kwartierintervallen in deze periode.".to_string()],
        };
    }
    let mut slots: Vec<TimeSlot> = Vec::new();
    let mut prices: Vec<PriceSlot> = Vec::new();
    let mut pv_w: Vec<f64> = Vec::new();
    let mut fixed_load_w: Vec<f64> = Vec::new();
    let mut actual_cost = 0.0;
    let engine = TariffEngine::new(config);
    for row in &rows {
        let Ok(slot_start) = parse_datetime(&map_str(row, "interval_start")) else {
            continue;
        };
        let Ok(slot_end) = parse_datetime(&map_str(row, "interval_end")) else {
            continue;
        };
        let midpoint = slot_start + (slot_end - slot_start) / 2;
        let price = match store.price_at(midpoint).unwrap_or(None) {
            Some(price) => price,
            None => engine.price_for(
                slot_start,
                slot_end,
                (config.tariffs.fixed_import_eur_kwh / 1.21).max(0.0),
                PriceSource::Manual,
                None,
                None,
                None,
            ),
        };
        let Ok(time_slot) = TimeSlot::new(slot_start, slot_end) else {
            continue;
        };
        slots.push(time_slot);
        prices.push(price);
        pv_w.push((map_f64(row, "solar_kwh") * 4.0 * 1000.0).max(0.0));
        fixed_load_w.push(
            ((map_f64(row, "baseload_kwh")
                + map_f64(row, "ev_kwh")
                + map_f64(row, "heat_pump_kwh"))
                * 4.0
                * 1000.0)
                .max(0.0),
        );
        actual_cost += map_f64(row, "cost_eur");
    }

    // Met de planner uit is er geen strategie om te benchmarken; kosten
    // minimaliseren is dan de eerlijke bovengrens.
    let mut strategy = config.optimizer.strategy;
    if strategy == StrategyName::Off {
        strategy = StrategyName::CostMinimization;
    }
    let params = OptimizationParams {
        strategy,
        battery_enabled: config.battery.enabled,
        battery_degradation_eur_kwh: config.battery.degradation_cost_eur_kwh,
        ev_enabled: false,
        heat_pump_enabled: false,
        grid_fuse_a: config.grid.fuse_a,
        grid_phases: config.grid.phases,
        grid_voltage_v: config.grid.voltage_v,
        grid_safety_margin_a: (config.grid.fuse_a - planning_limit_a(config)).max(0.0),
        battery_terminal_value_eur_kwh: config.battery.terminal_value_eur_kwh,
        time_limit_s: config.optimizer.time_limit_s.max(10.0),
        use_milp: config.optimizer.use_milp,
        ..Default::default()
    };
    let battery: BatteryState = serde_json::from_value(json!({
        "soc_pct": 50.0,
        "capacity_kwh": config.battery.capacity_kwh,
        "max_charge_w": config.battery.max_charge_w,
        "max_discharge_w": config.battery.max_discharge_w,
        "efficiency": config.battery.efficiency,
        "charge_efficiency": config.battery.charge_efficiency,
        "discharge_efficiency": config.battery.discharge_efficiency,
        "reserve_soc_pct": config.battery.reserve_soc_pct,
    }))
    .unwrap_or_default();
    let data = OptimizationInput::new(
        Utc::now(),
        slots.clone(),
        prices,
        pv_w,
        fixed_load_w,
        Some(battery),
        None,
        None,
        params,
    );
    let (optimized, solver, notes);
    match data {
        Ok(data) => {
            let plan = hems_optimizer::optimize(&data);
            optimized = plan.objective_eur;
            solver = plan.solver.clone();
            let mut built_notes = vec![
                "Benchmark met volledige voorkennis; EV en warmtepomp zijn als vaste last meegenomen.".to_string(),
                format!(
                    "Batterij start op 50% SoC en heeft {:.1} kWh capaciteit.",
                    config.battery.capacity_kwh
                ),
            ];
            if !plan.feasible {
                built_notes.extend(plan.warnings.iter().take(3).cloned());
            }
            notes = built_notes;
            let savings = actual_cost - optimized;
            return finish_result(
                start,
                end,
                &rows,
                &slots,
                Some(&plan),
                actual_cost,
                optimized,
                savings,
                solver,
                notes,
            );
        }
        Err(err) => {
            // Python heeft in het foutpad een latente fout (het gebruikt een
            // ongedefinieerd `plan`); hier valt de benchmark netjes terug op de
            // werkelijke kosten.
            optimized = actual_cost;
            solver = "mislukt".to_string();
            notes = vec![format!("Optimalisatie mislukt: {err}")];
        }
    }
    finish_result(
        start,
        end,
        &rows,
        &slots,
        None,
        actual_cost,
        optimized,
        actual_cost - optimized,
        solver,
        notes,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_result(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    rows: &[Map<String, Value>],
    slots: &[TimeSlot],
    plan: Option<&hems_core::domain::Plan>,
    actual_cost: f64,
    optimized: f64,
    savings: f64,
    solver: String,
    notes: Vec<String>,
) -> BacktestResult {
    let actual_import: f64 = rows.iter().map(|row| map_f64(row, "grid_import_kwh")).sum();
    let actual_export: f64 = rows.iter().map(|row| map_f64(row, "grid_export_kwh")).sum();
    let optimized_import = plan
        .map(|plan| plan.slots.iter().map(|slot| slot.grid_import_w).sum::<f64>() * 0.25 / 1000.0)
        .unwrap_or(0.0);
    let optimized_export = plan
        .map(|plan| plan.slots.iter().map(|slot| slot.grid_export_w).sum::<f64>() * 0.25 / 1000.0)
        .unwrap_or(0.0);
    BacktestResult {
        period_start: start,
        period_end: end,
        actual_cost_eur: round_to(actual_cost, 6),
        optimized_cost_eur: round_to(optimized, 6),
        savings_eur: round_to(savings, 6),
        savings_pct: round_to(
            if actual_cost != 0.0 {
                savings / actual_cost * 100.0
            } else {
                0.0
            },
            2,
        ),
        actual_import_kwh: round_to(actual_import, 6),
        optimized_import_kwh: round_to(optimized_import, 6),
        actual_export_kwh: round_to(actual_export, 6),
        optimized_export_kwh: round_to(optimized_export, 6),
        slots: slots.len() as i64,
        solver,
        notes,
    }
}

#[derive(Debug, Clone, Copy)]
struct BatterySimulation {
    capacity_kwh: f64,
    eta_charge: f64,
    eta_discharge: f64,
    max_charge_kw: f64,
    max_discharge_kw: f64,
    soc_min_pct: f64,
    soc_max_pct: f64,
    reserve_pct: f64,
}

/// Port van `_battery_simulation`: lees de accugrenzen uit de configuratie.
fn battery_simulation(config: &HemsConfig) -> BatterySimulation {
    let battery = &config.battery;
    let efficiency = battery.efficiency.clamp(0.05, 1.0);
    let round_trip = efficiency.sqrt();
    let soc_min = battery.min_soc_pct.max(0.0);
    BatterySimulation {
        capacity_kwh: battery.capacity_kwh.max(0.1),
        eta_charge: battery
            .charge_efficiency
            .unwrap_or(round_trip)
            .clamp(0.05, 1.0),
        eta_discharge: battery
            .discharge_efficiency
            .unwrap_or(round_trip)
            .clamp(0.05, 1.0),
        max_charge_kw: battery.max_charge_w.max(0.0) / 1000.0,
        max_discharge_kw: battery.max_discharge_w.max(0.0) / 1000.0,
        soc_min_pct: soc_min,
        soc_max_pct: battery.max_soc_pct.max(soc_min).min(100.0),
        reserve_pct: battery.reserve_soc_pct.max(soc_min).min(100.0),
    }
}

struct SimulationResult {
    cost_eur: f64,
    import_kwh: f64,
    export_kwh: f64,
    actual_cost_eur: f64,
    actual_import_kwh: f64,
    actual_export_kwh: f64,
}

fn charge_surplus(sim: &BatterySimulation, soc: f64, surplus: f64, dt: f64, soc_max_kwh: f64) -> (f64, f64) {
    if surplus > 0.0 && soc < soc_max_kwh {
        let charged = surplus
            .min(sim.max_charge_kw * dt)
            .min((soc_max_kwh - soc) / sim.eta_charge);
        return (soc + charged * sim.eta_charge, surplus - charged);
    }
    (soc, surplus)
}

fn discharge_deficit(
    sim: &BatterySimulation,
    soc: f64,
    deficit: f64,
    dt: f64,
    soc_floor_kwh: f64,
) -> (f64, f64) {
    if deficit > 0.0 && soc > soc_floor_kwh {
        let stored = (deficit / sim.eta_discharge)
            .min(sim.max_discharge_kw * dt)
            .min(soc - soc_floor_kwh);
        return (soc - stored, deficit - stored * sim.eta_discharge);
    }
    (soc, deficit)
}

/// Port van `_simulate_inverter`: deterministische accu-simulatie van de
/// omvormer-zelfconsumptie (plus optioneel goedkoop netladen door de HEMS).
fn simulate_inverter(
    rows: &[Map<String, Value>],
    sim: &BatterySimulation,
    grid_charge_price_eur_kwh: Option<f64>,
) -> SimulationResult {
    let capacity_kwh = sim.capacity_kwh;
    let round_trip = sim.eta_charge * sim.eta_discharge;
    let soc_floor_kwh = sim.reserve_pct / 100.0 * capacity_kwh;
    let soc_max_kwh = sim.soc_max_pct / 100.0 * capacity_kwh;
    let count = rows.len();
    let mut solar = vec![0.0; count];
    let mut load = vec![0.0; count];
    let mut import_price = vec![0.0; count];
    let mut export_price = vec![0.0; count];
    let mut dt_h = vec![0.0; count];
    for (index, row) in rows.iter().enumerate() {
        solar[index] = map_f64(row, "solar_kwh").max(0.0);
        load[index] = (map_f64(row, "baseload_kwh")
            + map_f64(row, "ev_kwh")
            + map_f64(row, "heat_pump_kwh"))
            .max(0.0);
        import_price[index] = map_f64(row, "import_price_eur_kwh");
        export_price[index] = map_f64(row, "export_price_eur_kwh");
        let slot_start = parse_datetime(&map_str(row, "interval_start"));
        let slot_end = parse_datetime(&map_str(row, "interval_end"));
        if let (Ok(start), Ok(end)) = (slot_start, slot_end) {
            dt_h[index] = ((end - start).num_milliseconds() as f64 / 3_600_000.0).max(0.0);
        }
    }
    let start_soc = sim.soc_min_pct.max(sim.soc_max_pct.min(50.0)) / 100.0 * capacity_kwh;

    // Pass 1: omvormer-zelfconsumptie zonder netladen (de nulmeting).
    let mut soc = start_soc;
    let mut unmet = vec![0.0; count];
    for index in 0..count {
        let direct = solar[index].min(load[index]);
        let surplus = solar[index] - direct;
        let deficit = load[index] - direct;
        let (next_soc, surplus) = charge_surplus(sim, soc, surplus, dt_h[index], soc_max_kwh);
        soc = next_soc;
        let (next_soc, deficit) =
            discharge_deficit(sim, soc, deficit, dt_h[index], soc_floor_kwh);
        soc = next_soc;
        unmet[index] = deficit;
    }

    // Pass 2: netladen door de HEMS bovenop de nulmeting; totalen.
    let mut remaining = if grid_charge_price_eur_kwh.is_some() {
        Some(unmet)
    } else {
        None
    };
    let mut soc = start_soc;
    let mut import_kwh = 0.0;
    let mut export_kwh = 0.0;
    let mut cost = 0.0;
    for index in 0..count {
        let direct = solar[index].min(load[index]);
        let surplus = solar[index] - direct;
        let deficit = load[index] - direct;
        let (next_soc, surplus) = charge_surplus(sim, soc, surplus, dt_h[index], soc_max_kwh);
        soc = next_soc;
        let (next_soc, deficit) =
            discharge_deficit(sim, soc, deficit, dt_h[index], soc_floor_kwh);
        soc = next_soc;

        let mut grid_charge = 0.0;
        if let (Some(remaining), Some(price_limit)) = (remaining.as_mut(), grid_charge_price_eur_kwh) {
            if import_price[index] <= price_limit + 1e-9 && soc < soc_max_kwh {
                let eligible: Vec<usize> = (index + 1..count)
                    .filter(|&j| {
                        remaining[j] > 1e-9
                            && import_price[j] * round_trip > import_price[index] + 1e-9
                    })
                    .collect();
                if !eligible.is_empty() {
                    let need = eligible
                        .iter()
                        .map(|&j| remaining[j])
                        .sum::<f64>()
                        / round_trip;
                    let charge = need
                        .min(sim.max_charge_kw * dt_h[index])
                        .min((soc_max_kwh - soc) / sim.eta_charge);
                    if charge > 1e-9 {
                        soc += charge * sim.eta_charge;
                        grid_charge = charge;
                        let mut to_cover = charge * round_trip;
                        for j in eligible {
                            let take = remaining[j].min(to_cover);
                            remaining[j] -= take;
                            to_cover -= take;
                            if to_cover <= 1e-9 {
                                break;
                            }
                        }
                    }
                }
            }
        }
        import_kwh += deficit + grid_charge;
        export_kwh += surplus;
        cost += (deficit + grid_charge) * import_price[index] - surplus * export_price[index];
    }
    SimulationResult {
        cost_eur: cost,
        import_kwh,
        export_kwh,
        actual_cost_eur: rows.iter().map(|row| map_f64(row, "cost_eur")).sum(),
        actual_import_kwh: rows.iter().map(|row| map_f64(row, "grid_import_kwh")).sum(),
        actual_export_kwh: rows.iter().map(|row| map_f64(row, "grid_export_kwh")).sum(),
    }
}

/// Port van `_grid_charge_price`.
fn grid_charge_price(config: &HemsConfig) -> Option<f64> {
    if !config.battery.allow_grid_charge || !config.battery.grid_charge_tax_ack {
        return None;
    }
    let price = config.battery.max_charge_price_eur_kwh.max(0.0);
    if price > 0.0 {
        Some(price)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn backtest_result_from_simulation(
    store: &LedgerStore,
    config: &HemsConfig,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    solver: &str,
    grid_charge_price_eur_kwh: Option<f64>,
    notes: Vec<String>,
) -> BacktestResult {
    let start = floor_to(ensure_utc(start), 15);
    let end = floor_to(ensure_utc(end), 15);
    let rows = store.energy_intervals(start, end).unwrap_or_default();
    if rows.is_empty() {
        return BacktestResult {
            period_start: start,
            period_end: end,
            actual_cost_eur: 0.0,
            optimized_cost_eur: 0.0,
            savings_eur: 0.0,
            savings_pct: 0.0,
            actual_import_kwh: 0.0,
            optimized_import_kwh: 0.0,
            actual_export_kwh: 0.0,
            optimized_export_kwh: 0.0,
            slots: 0,
            solver: solver.to_string(),
            notes: vec!["Geen afgesloten kwartierintervallen in deze periode.".to_string()],
        };
    }
    let sim = simulate_inverter(&rows, &battery_simulation(config), grid_charge_price_eur_kwh);
    let savings = sim.actual_cost_eur - sim.cost_eur;
    BacktestResult {
        period_start: start,
        period_end: end,
        actual_cost_eur: round_to(sim.actual_cost_eur, 6),
        optimized_cost_eur: round_to(sim.cost_eur, 6),
        savings_eur: round_to(savings, 6),
        savings_pct: round_to(
            if sim.actual_cost_eur != 0.0 {
                savings / sim.actual_cost_eur * 100.0
            } else {
                0.0
            },
            2,
        ),
        actual_import_kwh: round_to(sim.actual_import_kwh, 6),
        optimized_import_kwh: round_to(sim.import_kwh, 6),
        actual_export_kwh: round_to(sim.actual_export_kwh, 6),
        optimized_export_kwh: round_to(sim.export_kwh, 6),
        slots: rows.len() as i64,
        solver: solver.to_string(),
        notes,
    }
}

/// Port van `run_no_smart_control`: dezelfde periode zonder HEMS-sturing
/// (de accu volgt de omvormer).
pub fn run_no_smart_control(
    store: &LedgerStore,
    config: &HemsConfig,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> BacktestResult {
    backtest_result_from_simulation(
        store,
        config,
        start,
        end,
        NO_SMART_CONTROL,
        None,
        vec![
            "Nulmeting: de accu volgt de omvormer (local-CT) zonder planning.".to_string(),
            "De accu start op 50 % van de capaciteit; de werkelijke begin-SoC is onbekend.".to_string(),
        ],
    )
}

/// Port van `run_self_consumption`: omvormer-zelfconsumptie plus goedkoop
/// netladen door de HEMS.
pub fn run_self_consumption(
    store: &LedgerStore,
    config: &HemsConfig,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> BacktestResult {
    backtest_result_from_simulation(
        store,
        config,
        start,
        end,
        StrategyName::SelfConsumption.as_str(),
        grid_charge_price(config),
        vec![
            "Zelfconsumptie: de omvormer regelt eigen verbruik; de HEMS laadt goedkoop bij.".to_string(),
            "De accu start op 50 % van de capaciteit; de werkelijke begin-SoC is onbekend.".to_string(),
        ],
    )
}

/// Port van `compare_presets`: draai dezelfde historie door kostenminimalisatie,
/// zelfconsumptie en de nulmeting; besparing is ten opzichte van de nulmeting.
pub fn compare_presets(
    store: &LedgerStore,
    config: &HemsConfig,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Vec<(String, BacktestResult)> {
    let mut candidate = config.clone();
    candidate.optimizer.strategy = StrategyName::CostMinimization;
    let mut results = vec![
        (
            StrategyName::CostMinimization.as_str().to_string(),
            run_backtest(store, &candidate, start, end),
        ),
        (
            StrategyName::SelfConsumption.as_str().to_string(),
            run_self_consumption(store, config, start, end),
        ),
        (
            NO_SMART_CONTROL.to_string(),
            run_no_smart_control(store, config, start, end),
        ),
    ];
    let baseline = results
        .iter()
        .find(|(key, _)| key == NO_SMART_CONTROL)
        .map(|(_, result)| result.optimized_cost_eur)
        .unwrap_or(0.0);
    for (_, result) in &mut results {
        let savings = baseline - result.optimized_cost_eur;
        result.savings_eur = round_to(savings, 6);
        result.savings_pct = round_to(
            if baseline != 0.0 {
                savings / baseline * 100.0
            } else {
                0.0
            },
            2,
        );
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use hems_core::domain::PriceSeries;
    use hems_ledger::allocation::IntervalFlows;
    use hems_ledger::Database;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn rows(values: Value) -> Vec<Map<String, Value>> {
        values
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_object().unwrap().clone())
            .collect()
    }

    fn sim() -> BatterySimulation {
        BatterySimulation {
            capacity_kwh: 10.0,
            eta_charge: 1.0,
            eta_discharge: 1.0,
            max_charge_kw: 5.0,
            max_discharge_kw: 5.0,
            soc_min_pct: 0.0,
            soc_max_pct: 100.0,
            reserve_pct: 0.0,
        }
    }

    fn base_config() -> HemsConfig {
        let mut config = HemsConfig::default();
        config.battery.enabled = true;
        config.battery.capacity_kwh = 10.0;
        config.battery.max_charge_w = 5000.0;
        config.battery.max_discharge_w = 5000.0;
        config.battery.efficiency = 1.0;
        config.battery.min_soc_pct = 0.0;
        config.battery.max_soc_pct = 100.0;
        config.battery.reserve_soc_pct = 0.0;
        config.battery.allow_grid_charge = false;
        config.optimizer.use_milp = false;
        config
    }

    fn save_rows(store: &LedgerStore) {
        let t0 = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
        let data = [
            // Kwartier 1: 2 kWh PV-overschot, geen last, geen net-import.
            (t0, 0.0, 2.0, 0.0, 2.0, 0.0, 0.0, 0.05),
            // Kwartier 2: 2 kWh last, geen PV, 2 kWh net-import.
            (t0 + Duration::minutes(15), 2.0, 0.0, 0.0, 0.0, 0.0, 2.0, 0.60),
        ];
        for (start, baseload, solar, ev, export, heat_pump, import, cost) in data {
            let flows = IntervalFlows {
                start,
                end: start + Duration::minutes(15),
                grid_import_kwh: import,
                grid_export_kwh: export,
                solar_kwh: solar,
                battery_charge_kwh: 0.0,
                battery_discharge_kwh: 0.0,
                ev_kwh: ev,
                heat_pump_kwh: heat_pump,
                baseload_kwh: baseload,
                cost_eur: cost,
                loads: BTreeMap::new(),
                import_price_eur_kwh: if import > 0.0 { 0.40 } else { 0.20 },
                export_price_eur_kwh: 0.05,
            };
            store
                .save_energy_interval(&flows, &json!({}), None, &[])
                .unwrap();
        }
        let prices = [
            (t0, 0.20),
            (t0 + Duration::minutes(15), 0.40),
        ];
        for (start, import_price) in prices {
            let slot = PriceSlot {
                start,
                end: start + Duration::minutes(15),
                import_eur_kwh: import_price,
                export_eur_kwh: 0.05,
                market_eur_kwh: Some(import_price),
                components: Default::default(),
                source: PriceSource::Manual,
                confidence: 1.0,
            };
            store
                .save_prices(&PriceSeries::new(vec![slot], PriceSource::Manual).unwrap())
                .unwrap();
        }
    }

    fn mem_store() -> LedgerStore {
        LedgerStore::new(Arc::new(Database::open("sqlite:///:memory:").unwrap()))
    }

    #[test]
    fn inverter_simulation_without_grid_charge() {
        let rows = rows(json!([
            {"interval_start": "2027-01-01T12:00:00Z", "interval_end": "2027-01-01T12:15:00Z",
             "solar_kwh": 2.0, "baseload_kwh": 0.0, "ev_kwh": 0.0, "heat_pump_kwh": 0.0,
             "import_price_eur_kwh": 0.30, "export_price_eur_kwh": 0.10,
             "grid_import_kwh": 0.0, "grid_export_kwh": 2.0, "cost_eur": 0.05},
            {"interval_start": "2027-01-01T12:15:00Z", "interval_end": "2027-01-01T12:30:00Z",
             "solar_kwh": 0.0, "baseload_kwh": 2.0, "ev_kwh": 0.0, "heat_pump_kwh": 0.0,
             "import_price_eur_kwh": 0.40, "export_price_eur_kwh": 0.10,
             "grid_import_kwh": 2.0, "grid_export_kwh": 0.0, "cost_eur": 0.60}
        ]));
        let result = simulate_inverter(&rows, &sim(), None);
        // Accu start 5 kWh; eerste kwartier 1,25 kWh laden (5 kW * 0,25 h),
        // 0,75 kWh overschot exporteren. Tweede kwartier 1,25 kWh ontladen en
        // 0,75 kWh importeren tegen 0,40.
        assert!((result.cost_eur - 0.225).abs() < 1e-9);
        assert!((result.import_kwh - 0.75).abs() < 1e-9);
        assert!((result.export_kwh - 0.75).abs() < 1e-9);
        assert!((result.actual_cost_eur - 0.65).abs() < 1e-9);
        assert!((result.actual_import_kwh - 2.0).abs() < 1e-9);
        assert!((result.actual_export_kwh - 2.0).abs() < 1e-9);
    }

    #[test]
    fn inverter_simulation_with_cheap_grid_charge() {
        let rows = rows(json!([
            {"interval_start": "2027-01-01T12:00:00Z", "interval_end": "2027-01-01T12:15:00Z",
             "solar_kwh": 0.0, "baseload_kwh": 0.0, "ev_kwh": 0.0, "heat_pump_kwh": 0.0,
             "import_price_eur_kwh": 0.20, "export_price_eur_kwh": 0.05,
             "grid_import_kwh": 0.0, "grid_export_kwh": 0.0, "cost_eur": 0.0},
            {"interval_start": "2027-01-01T12:15:00Z", "interval_end": "2027-01-01T12:30:00Z",
             "solar_kwh": 0.0, "baseload_kwh": 2.0, "ev_kwh": 0.0, "heat_pump_kwh": 0.0,
             "import_price_eur_kwh": 0.40, "export_price_eur_kwh": 0.05,
             "grid_import_kwh": 2.0, "grid_export_kwh": 0.0, "cost_eur": 0.80}
        ]));
        let result = simulate_inverter(&rows, &sim(), Some(0.25));
        // Goedkoop kwartier laadt 0,75 kWh extra; duur kwartier ontlaadt 1,25 kWh.
        assert!((result.import_kwh - 1.5).abs() < 1e-9);
        assert!((result.export_kwh - 0.0).abs() < 1e-9);
        assert!((result.cost_eur - 0.45).abs() < 1e-9);
    }

    #[test]
    fn battery_simulation_reads_config_bounds() {
        let mut config = base_config();
        config.battery.capacity_kwh = 0.05;
        config.battery.efficiency = 0.81;
        config.battery.charge_efficiency = None;
        config.battery.discharge_efficiency = Some(0.5);
        config.battery.max_charge_w = 3600.0;
        config.battery.min_soc_pct = 10.0;
        config.battery.max_soc_pct = 95.0;
        config.battery.reserve_soc_pct = 20.0;
        let sim = battery_simulation(&config);
        assert!((sim.capacity_kwh - 0.1).abs() < 1e-9);
        assert!((sim.eta_charge - 0.9).abs() < 1e-9);
        assert!((sim.eta_discharge - 0.5).abs() < 1e-9);
        assert!((sim.max_charge_kw - 3.6).abs() < 1e-9);
        assert_eq!(sim.soc_min_pct, 10.0);
        assert_eq!(sim.soc_max_pct, 95.0);
        assert_eq!(sim.reserve_pct, 20.0);
    }

    #[test]
    fn backtest_and_presets_on_ledger_data() {
        let store = mem_store();
        let config = base_config();
        let t0 = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
        let t1 = t0 + Duration::minutes(30);
        save_rows(&store);

        let result = run_backtest(&store, &config, t0, t1);
        assert_eq!(result.slots, 2);
        assert_eq!(result.period_start, t0);
        assert_eq!(result.period_end, t1);
        assert!((result.actual_cost_eur - 0.65).abs() < 1e-9);
        assert!((result.actual_import_kwh - 2.0).abs() < 1e-9);
        assert!((result.actual_export_kwh - 2.0).abs() < 1e-9);
        assert!(!result.solver.is_empty());
        assert!(result.notes.len() >= 2);
        assert!(result.notes[0].contains("volledige voorkennis"));

        let empty = run_backtest(&mem_store(), &config, t0, t1);
        assert_eq!(empty.slots, 0);
        assert_eq!(
            empty.notes,
            vec!["Geen afgesloten kwartierintervallen in deze periode.".to_string()]
        );

        let no_smart = run_no_smart_control(&store, &config, t0, t1);
        assert_eq!(no_smart.solver, NO_SMART_CONTROL);
        assert_eq!(no_smart.slots, 2);
        assert!((no_smart.actual_cost_eur - 0.65).abs() < 1e-9);
        let self_use = run_self_consumption(&store, &config, t0, t1);
        assert_eq!(self_use.solver, "self_consumption");
        assert_eq!(self_use.slots, 2);

        let presets = compare_presets(&store, &config, t0, t1);
        let keys: Vec<&str> = presets.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, vec!["cost_minimization", "self_consumption", "no_smart_control"]);
        let baseline = presets[2].1.optimized_cost_eur;
        for (_, result) in &presets {
            assert!((result.savings_eur - round_to(baseline - result.optimized_cost_eur, 6)).abs() < 1e-9);
        }
        assert_eq!(comparison_label("no_smart_control"), "Geen slimme sturing");
        assert_eq!(comparison_label("cost_minimization"), "Kostenminimalisatie");
        assert_eq!(comparison_label("self_consumption"), "Zelfconsumptie");
    }

    #[test]
    fn grid_charge_price_requires_flag_and_ack() {
        let mut config = base_config();
        config.battery.max_charge_price_eur_kwh = 0.15;
        assert_eq!(grid_charge_price(&config), None);
        config.battery.allow_grid_charge = true;
        assert_eq!(grid_charge_price(&config), None);
        config.battery.grid_charge_tax_ack = true;
        assert_eq!(grid_charge_price(&config), Some(0.15));
        config.battery.max_charge_price_eur_kwh = 0.0;
        assert_eq!(grid_charge_price(&config), None);
    }
}
