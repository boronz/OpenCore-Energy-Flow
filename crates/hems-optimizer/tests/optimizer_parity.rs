//! Gedragstests voor de MPC-optimizer — port van `tests/test_optimizer.py`.
//!
//! Alle tests zijn offline en gebruiken uitsluitend synthetische invoer. De
//! helper bouwt een volledige Nederlandse kwartierdag (92 slots op 15 juni
//! 2026, zomertijd) met een PV-bel, baseload en goedkope nacht / dure
//! avondprijzen.

use chrono::{DateTime, Duration, Timelike, TimeZone, Utc};
use hems_core::domain::{
    BatteryState, EvState, OptimizationInput, OptimizationParams, Plan, PriceSlot, StrategyName,
    ThermalState, TimeSlot,
};
use hems_core::timeutil::{local_day_quarters, to_local};
use hems_optimizer::optimize;

fn build_case(
    strategy: StrategyName,
    use_milp: bool,
    battery: bool,
    ev: bool,
    ev_soc: f64,
    ev_target: f64,
    ev_departure_index: usize,
    pv_scale: f64,
    export_price: f64,
    heat_pump: bool,
) -> OptimizationInput {
    let starts = local_day_quarters(
        chrono::NaiveDate::from_ymd_opt(2026, 6, 15).unwrap(),
        hems_core::timeutil::default_tz(),
        15,
    );
    let slots: Vec<TimeSlot> = starts
        .iter()
        .map(|start| TimeSlot::new(*start, *start + Duration::minutes(15)).unwrap())
        .collect();
    let mut prices: Vec<PriceSlot> = Vec::new();
    let mut pv_w: Vec<f64> = Vec::new();
    let mut baseload_w: Vec<f64> = Vec::new();
    for start in starts.iter().copied() {
        let local = to_local(start, hems_core::timeutil::default_tz());
        let hour = local.hour() as f64 + local.minute() as f64 / 60.0;
        let import_price = if hour < 7.0 {
            0.10
        } else if (17.0..22.0).contains(&hour) {
            0.35
        } else {
            0.22
        };
        prices.push(PriceSlot {
            start,
            end: start + Duration::minutes(15),
            import_eur_kwh: import_price,
            export_eur_kwh: export_price,
            market_eur_kwh: None,
            components: Default::default(),
            source: hems_core::domain::PriceSource::Manual,
            saldering: false,
            confidence: 1.0,
        });
        if (7.0..19.0).contains(&hour) {
            pv_w.push((pv_scale * 5000.0 * (std::f64::consts::PI * (hour - 7.0) / 12.0).sin()).max(0.0));
        } else {
            pv_w.push(0.0);
        }
        let extra = if (7.0..9.0).contains(&hour) || (17.0..22.0).contains(&hour) {
            300.0
        } else {
            0.0
        };
        baseload_w.push(300.0 + extra);
    }

    let departure_index = ev_departure_index.min(starts.len() - 1);
    let params = OptimizationParams {
        strategy,
        use_milp,
        heat_pump_enabled: heat_pump,
        heat_pump_max_w: 3000.0,
        heat_pump_min_w: 800.0,
        heat_pump_min_run_slots: 1,
        heat_pump_min_off_slots: 1,
        ..Default::default()
    };
    OptimizationInput::new(
        starts[0],
        slots,
        prices,
        pv_w,
        baseload_w,
        if battery {
            Some(BatteryState {
                soc_pct: 50.0,
                capacity_kwh: 10.0,
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                efficiency: 0.95,
                ..Default::default()
            })
        } else {
            None
        },
        if ev {
            Some(EvState {
                connected: true,
                soc_pct: Some(ev_soc),
                target_soc_pct: ev_target,
                departure: Some(starts[departure_index]),
                battery_capacity_kwh: 60.0,
                ..Default::default()
            })
        } else {
            None
        },
        if heat_pump {
            Some(ThermalState {
                indoor_temp_c: Some(20.0),
                outdoor_temp_c: Some(8.0),
                setpoint_c: 20.0,
                ..Default::default()
            })
        } else {
            None
        },
        params,
    )
    .unwrap()
}

fn fuse_limit(data: &OptimizationInput) -> f64 {
    let params = &data.params;
    (params.grid_fuse_a - params.grid_safety_margin_a).max(0.0)
        * params.grid_phases as f64
        * params.grid_voltage_v
}

/// Controleer de harde contracten van Plan en PlanSlot (port van
/// `_assert_valid_plan`).
fn assert_valid_plan(plan: &Plan, data: &OptimizationInput) {
    assert_eq!(plan.plan_id.len(), 32);
    assert!(u128::from_str_radix(&plan.plan_id, 16).is_ok());
    assert_eq!(plan.horizon_start, data.slots[0].start);
    assert_eq!(plan.horizon_end, data.slots[data.slots.len() - 1].end);
    assert_eq!(plan.strategy, data.params.strategy);
    assert!(plan.solve_ms >= 0.0);
    assert_eq!(plan.slots.len(), data.slots.len());
    // Waarschuwingen uniek.
    let mut unique = plan.warnings.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), plan.warnings.len());

    let fuse = fuse_limit(data);
    let mut max_export = fuse;
    if let Some(v) = data.params.max_grid_export_w {
        max_export = max_export.min(v);
    }
    let min_ev_power =
        data.params.ev_min_current_a * data.params.ev_voltage_v * data.params.ev_phases as f64;
    let degradation = data.params.battery_degradation_eur_kwh.max(0.0);

    for (index, ((slot, price), planned)) in data
        .slots
        .iter()
        .zip(data.prices.iter())
        .zip(plan.slots.iter())
        .enumerate()
    {
        assert_eq!(planned.start, slot.start);
        assert_eq!(planned.end, slot.end);
        let flows = [
            planned.grid_import_w,
            planned.grid_export_w,
            planned.battery_charge_w,
            planned.battery_discharge_w,
            planned.ev_power_w,
            planned.hp_power_w,
            planned.curtail_w,
        ];
        assert!(flows.iter().all(|v| v.is_finite() && *v >= 0.0));
        assert!(planned.grid_import_w <= fuse + 1e-6);
        assert!(planned.grid_export_w <= max_export + 1e-6);
        let pv = data.pv_w.get(index).copied().unwrap_or(0.0);
        assert!(planned.curtail_w <= pv + 1e-6);
        assert!(planned.grid_import_w.min(planned.grid_export_w) <= 1e-6);
        assert!(planned.battery_charge_w.min(planned.battery_discharge_w) <= 1e-6);
        if planned.ev_power_w > 0.0 {
            assert!(planned.ev_power_w >= min_ev_power - 1e-6);
        }
        if planned.ev_current_a > 0.0 {
            assert!(planned.ev_current_a >= data.params.ev_min_current_a - 1e-6);
        }

        let expected_cost = hems_core::domain::round_to(
            slot.duration_h
                * (planned.grid_import_w / 1000.0 * planned.price_import_eur_kwh
                    - planned.grid_export_w / 1000.0 * planned.price_export_eur_kwh
                    + degradation * planned.battery_discharge_w / 1000.0),
            6,
        );
        assert!((planned.cost_eur - expected_cost).abs() < 1e-6);
        assert!((planned.price_import_eur_kwh - price.import_eur_kwh).abs() < 1e-6);
        assert!((planned.price_export_eur_kwh - price.export_eur_kwh).abs() < 1e-6);

        let left = planned.grid_import_w
            - planned.grid_export_w
            + (pv - planned.curtail_w)
            + planned.battery_discharge_w;
        let right = planned.baseload_w + planned.ev_power_w + planned.hp_power_w + planned.battery_charge_w;
        assert!((left - right).abs() < 1e-3, "balans klopt niet in slot {index}: {left} vs {right}");

        if data.battery.is_some() {
            if let Some(soc) = planned.soc_pct {
                assert!(soc >= data.params.battery_min_soc_pct - 1e-6);
                assert!(soc <= data.params.battery_max_soc_pct + 1e-6);
            }
        }
    }

    let objective: f64 = plan.slots.iter().map(|s| s.cost_eur).sum();
    assert!((plan.objective_eur - hems_core::domain::round_to(objective, 6)).abs() < 1e-9);
}

#[test]
fn battery_arbitrage_saves_cost_and_respects_limits() {
    let mut no_battery = build_case(StrategyName::CostMinimization, true, false, false, 0.0, 0.0, 0, 0.0, 0.06, false);
    let mut with_battery = build_case(StrategyName::CostMinimization, true, true, false, 0.0, 0.0, 0, 0.0, 0.06, false);
    with_battery.params.battery_allow_grid_charge = true;
    with_battery.params.battery_grid_charge_tax_ack = true;

    let plan_without = optimize(&no_battery);
    let plan_with = optimize(&with_battery);

    assert_eq!(plan_without.solver, "highs");
    assert_eq!(plan_with.solver, "highs");
    assert!(plan_with.objective_eur < plan_without.objective_eur - 0.05);
    assert_valid_plan(&plan_without, &no_battery);
    assert_valid_plan(&plan_with, &with_battery);

    let soc_values: Vec<f64> = plan_with.slots.iter().filter_map(|s| s.soc_pct).collect();
    assert!(!soc_values.is_empty());
    assert!(soc_values.iter().cloned().fold(f64::INFINITY, f64::min) >= with_battery.params.battery_min_soc_pct - 1e-6);
    assert!(soc_values.iter().cloned().fold(f64::NEG_INFINITY, f64::max) <= with_battery.params.battery_max_soc_pct + 1e-6);
    assert!(plan_with.slots.iter().any(|s| s.battery_charge_w > 0.0));
    assert!(plan_with.slots.iter().any(|s| s.battery_discharge_w > 0.0));
}

#[test]
fn battery_surplus_above_max_soc_is_discharged() {
    let mut data = build_case(StrategyName::CostMinimization, true, true, false, 0.0, 0.0, 0, 0.0, 0.06, false);
    data.battery.as_mut().unwrap().soc_pct = 100.0;
    data.params.battery_max_soc_pct = 90.0;
    data.params.battery_allow_grid_charge = true;
    data.params.battery_grid_charge_tax_ack = true;
    data.params.battery_allow_export = true;

    let plan = optimize(&data);
    assert_eq!(plan.solver, "highs");
    assert!(plan.slots.iter().any(|s| s.battery_discharge_w > 0.0));
    // Het surplus (100% → 90%) wordt direct ontladen in plaats van geklemd.
    let soc_values: Vec<f64> = plan.slots.iter().filter_map(|s| s.soc_pct).collect();
    assert!(soc_values.iter().all(|soc| *soc <= 90.0 + 1e-6));
}

#[test]
fn battery_export_can_be_disabled() {
    let mut data = build_case(StrategyName::CostMinimization, true, true, false, 0.0, 0.0, 0, 0.0, 0.50, false);
    let with_export = optimize(&data);
    assert!(with_export.slots.iter().any(|s| s.grid_export_w > 0.0));

    data.params.battery_allow_export = false;
    let without_export = optimize(&data);
    assert_valid_plan(&without_export, &data);
    assert!(without_export.slots.iter().all(|s| s.grid_export_w == 0.0));
}

#[test]
fn heuristic_fallback_when_milp_disabled() {
    let data = build_case(StrategyName::CostMinimization, false, true, false, 0.0, 0.0, 0, 0.0, 0.06, false);
    let plan = optimize(&data);
    assert_eq!(plan.solver, "heuristic-fallback");
    assert!(plan.warnings.iter().any(|w| w.contains("use_milp=False")));
    assert_valid_plan(&plan, &data);
}

#[test]
fn planner_off_returns_empty_plan() {
    let data = build_case(StrategyName::Off, true, true, false, 0.0, 0.0, 0, 0.0, 0.06, false);
    let plan = optimize(&data);
    assert!(!plan.feasible);
    assert!(plan.slots.is_empty());
    assert!(plan.warnings.iter().any(|w| w.contains("Planner staat uit")));
}

#[test]
fn ev_charges_before_departure() {
    let data = build_case(StrategyName::CostMinimization, true, false, true, 30.0, 80.0, 72, 0.0, 0.06, false);
    let plan = optimize(&data);
    assert_valid_plan(&plan, &data);
    // Bij vertrek (slot 72) moet het EV-doel behaald zijn.
    let last_charged = plan.slots[..72].iter().filter(|s| s.ev_power_w > 0.0).count();
    assert!(last_charged > 0, "EV moet laden vóór vertrek");
    if let Some(final_soc) = plan.slots[71].ev_soc_pct {
        assert!(final_soc >= 79.0, "EV-doel moet bij vertrek gehaald zijn, Soc: {final_soc}");
    }
}

#[test]
fn heat_pump_preheats_in_cheap_slots() {
    let data = build_case(StrategyName::CostMinimization, true, false, false, 0.0, 0.0, 0, 0.0, 0.06, true);
    let plan = optimize(&data);
    assert_valid_plan(&plan, &data);
    // In de goedkope nacht (uren < 7) preheat de pomp; er moet op zijn
    // minstens één slot met warmpompvermogen zijn.
    assert!(plan.slots.iter().any(|s| s.hp_power_w > 0.0));
    // HP-minimum: ingeschakelde slots hebben minimaal min_power.
    for slot in &plan.slots {
        if slot.hp_power_w > 0.0 {
            assert!(slot.hp_power_w >= 800.0 - 1e-6);
        }
    }
}