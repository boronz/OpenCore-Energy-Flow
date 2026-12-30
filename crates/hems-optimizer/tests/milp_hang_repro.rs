//! Reproductietest: dezelfde invoer als de smoke-test (96 kwartieren, vlakke
//! terugvalprijzen, batterij + aangesloten EV met vertrek binnen de horizon).
//! Loopt per variatie in een thread met join-timeout zodat een hangende solve
//! zichtbaar is, en bissect de trigger.

use chrono::{DateTime, Duration, TimeZone, Utc};
use hems_core::domain::{
    BatteryState, EvState, OptimizationInput, OptimizationParams, PriceSlot, StrategyName,
    TimeSlot,
};
use std::sync::mpsc;

fn build_input(
    now: DateTime<Utc>,
    with_battery: bool,
    with_ev: bool,
    with_departure: bool,
    gradient_prices: bool,
) -> OptimizationInput {
    let start = now;
    let mut slots = Vec::new();
    let mut prices = Vec::new();
    let mut t = start;
    for i in 0..96 {
        let end = t + Duration::minutes(15);
        slots.push(TimeSlot::new(t, end).unwrap());
        let hour = (i as f64) * 0.25;
        let import_price = if gradient_prices {
            if hour < 7.0 {
                0.10
            } else if (17.0..22.0).contains(&hour) {
                0.35
            } else {
                0.22
            }
        } else {
            0.30
        };
        let export_price = if gradient_prices { 0.06 } else { 0.05 };
        prices.push(PriceSlot {
            start: t,
            end,
            import_eur_kwh: import_price,
            export_eur_kwh: export_price,
            market_eur_kwh: None,
            components: Default::default(),
            source: hems_core::domain::PriceSource::Fallback,
            saldering: false,
            confidence: 1.0,
        });
        t = end;
    }
    let pv_w: Vec<f64> = slots.iter().map(|_| 2800.0).collect();
    let baseload_w: Vec<f64> = slots.iter().map(|_| 500.0).collect();

    let params = OptimizationParams {
        strategy: StrategyName::CostMinimization,
        use_milp: true,
        time_limit_s: 8.0,
        mip_gap: 0.005,
        battery_enabled: with_battery,
        battery_min_soc_pct: 5.0,
        battery_max_soc_pct: 100.0,
        battery_reserve_soc_pct: 10.0,
        battery_allow_grid_charge: false,
        ev_enabled: with_ev,
        ev_min_current_a: 6.0,
        ev_max_current_a: 16.0,
        ev_phases: 3,
        ev_voltage_v: 230.0,
        ev_target_soc_pct: 80.0,
        ev_battery_capacity_kwh: 60.0,
        ev_charge_efficiency: 0.92,
        ..Default::default()
    };

    OptimizationInput::new(
        now,
        slots,
        prices,
        pv_w,
        baseload_w,
        if with_battery {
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
        if with_ev {
            Some(EvState {
                connected: true,
                soc_pct: Some(30.0),
                target_soc_pct: 80.0,
                battery_capacity_kwh: 60.0,
                departure: if with_departure {
                    Some(Utc.with_ymd_and_hms(2026, 12, 31, 6, 30, 0).unwrap())
                } else {
                    None
                },
                ..Default::default()
            })
        } else {
            None
        },
        None,
        params,
    )
    .unwrap()
}

type SolveReport = (String, bool, usize, f64);

fn run_variant(name: &str, input: OptimizationInput, timeout_s: u64) -> bool {
    let (tx, rx): (mpsc::Sender<SolveReport>, mpsc::Receiver<SolveReport>) = mpsc::channel();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let plan = hems_optimizer::optimize(&input);
        let _ = tx.send((
            plan.solver.clone(),
            plan.feasible,
            plan.slots.len(),
            started.elapsed().as_secs_f64(),
        ));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(timeout_s)) {
        Ok((solver, feasible, slots, elapsed)) => {
            println!("{name}: KLAAR in {elapsed:.2}s (solver={solver}, feasible={feasible}, slots={slots})");
            true
        }
        Err(_) => {
            println!("{name}: HANGT (> {timeout_s}s)");
            false
        }
    }
}

#[test]
fn bisect_milp_hang() {
    let now = Utc.with_ymd_and_hms(2026, 12, 30, 14, 0, 0).unwrap();

    // A: alleen batterij, vlakke prijzen
    run_variant("A batterij-only-vlak", build_input(now, true, false, false, false), 25);
    // B: alleen EV + vertrek, vlakke prijzen
    run_variant("B ev-only-vertrek-vlak", build_input(now, false, true, true, false), 25);
    // C: EV + vertrek, gradiëntprijzen (dicht bij parity-test 6)
    run_variant("C ev-vertrek-gradiaat", build_input(now, false, true, true, true), 25);
    // D: batterij + EV zonder vertrek, vlakke prijzen
    run_variant("D batt+ev-zonder-vertrek-vlak", build_input(now, true, true, false, false), 25);
    // E: batterij + EV + vertrek, vlakke prijzen (de smoke-input)
    run_variant("E batt+ev+vertrek-vlak", build_input(now, true, true, true, false), 25);
    // F: batterij + EV + vertrek, gradiëntprijzen
    run_variant("F batt+ev+vertrek-gradiaat", build_input(now, true, true, true, true), 25);
}