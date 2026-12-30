//! Runtime-lussen: prijzen, planner, veiligheid, grootboek en simulatie.
//!
//! Rust-port van de orkestratie in `hems/runtime/engine.py` en
//! `hems/runtime/manager.py` (kerngedeelte).

use crate::simulator::{SimulatorState, HouseSnapshot};
use crate::state::{AppState, CoreState};
use chrono::{DateTime, Utc};
use std::time::Duration;
use hems_core::config::HemsConfig;
use hems_core::domain::{
    HouseState, OptimizationInput, OptimizationParams, Plan, PriceSeries, PriceSource,
    StrategyName, TimeSlot,
};
use hems_core::pricing::PriceService;
use hems_core::timeutil::{floor_to, quarter_floor, slot_grid, QUARTER_MINUTES};
use hems_ledger::recorder::LedgerRecorder;
use hems_optimizer::optimize;
use hems_safety::{CommandGate, DeadmanSwitch, SafetyController};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Bouw de MPC-invoer voor de komende 24 uur uit de huidige toestand.
pub fn build_optimization_input(
    config: &HemsConfig,
    house: &HouseState,
    prices: Option<&PriceSeries>,
    now: DateTime<Utc>,
) -> OptimizationInput {
    let start = floor_to(now, QUARTER_MINUTES);
    let end = start + chrono::Duration::hours(24);
    let starts = slot_grid(start, end, QUARTER_MINUTES);
    let slots: Vec<TimeSlot> = starts
        .iter()
        .filter_map(|s| TimeSlot::new(*s, *s + chrono::Duration::minutes(15)).ok())
        .collect();

    // Prijzen per slot: uit de serie, anders statische terugval.
    let fallback_import = config.tariffs.fixed_import_eur_kwh;
    let fallback_export = config.tariffs.fixed_export_eur_kwh;
    let price_slots: Vec<hems_core::domain::PriceSlot> = slots
        .iter()
        .map(|slot| {
            let found = prices.and_then(|series| series.at(slot.start));
            hems_core::domain::PriceSlot {
                start: slot.start,
                end: slot.end,
                import_eur_kwh: found.map(|p| p.import_eur_kwh).unwrap_or(fallback_import),
                export_eur_kwh: found.map(|p| p.export_eur_kwh).unwrap_or(fallback_export),
                market_eur_kwh: found.and_then(|p| p.market_eur_kwh),
                components: found.map(|p| p.components.clone()).unwrap_or_default(),
                source: found.map(|p| p.source).unwrap_or(PriceSource::Fallback),
                saldering: found.map(|p| p.saldering).unwrap_or(false),
                confidence: found.map(|p| p.confidence).unwrap_or(1.0),
            }
        })
        .collect();

    // PV en baseload: zonder forecastlaag (fase 2) gebruikt de planner de
    // actuele meting, plat getrokken over de horizon.
    let pv_now = house.pv_power_w.max(0.0);
    let baseload_now = house.baseload_w.max(0.0);
    let pv_w: Vec<f64> = slots.iter().map(|_| pv_now).collect();
    let baseload_w: Vec<f64> = slots.iter().map(|_| baseload_now).collect();

    let params = OptimizationParams {
        strategy: config.optimizer.strategy,
        use_milp: config.optimizer.use_milp,
        time_limit_s: config.optimizer.time_limit_s,
        mip_gap: config.optimizer.mip_gap,
        prefer_full_power: config.optimizer.prefer_full_power,
        full_power_penalty_eur_kwh: config.optimizer.full_power_penalty_eur_kwh,
        soft_constraint_penalty_eur_kwh: config.optimizer.soft_constraint_penalty_eur_kwh,
        allow_curtailment: config.optimizer.allow_curtailment,
        self_consumption_weight_eur_kwh: config.optimizer.self_consumption_weight_eur_kwh,
        battery_enabled: config.battery.enabled,
        battery_min_soc_pct: config.battery.min_soc_pct,
        battery_max_soc_pct: config.battery.max_soc_pct,
        battery_reserve_soc_pct: config.battery.reserve_soc_pct,
        battery_degradation_eur_kwh: config.battery.degradation_cost_eur_kwh,
        battery_terminal_value_eur_kwh: config.battery.terminal_value_eur_kwh,
        battery_allow_export: config.battery.allow_export,
        battery_allow_grid_charge: config.battery.allow_grid_charge,
        battery_grid_charge_tax_ack: config.battery.grid_charge_tax_ack,
        battery_max_charge_price_eur_kwh: config.battery.max_charge_price_eur_kwh,
        ev_enabled: config.ev.enabled,
        ev_min_current_a: config.ev.min_current_a,
        ev_max_current_a: config.ev.max_current_a,
        ev_phases: config.ev.phases,
        ev_voltage_v: config.ev.voltage_v,
        ev_target_soc_pct: config.ev.target_soc_pct,
        ev_minimum_soc_pct: 0.0,
        ev_deadline_hard: config.ev.deadline_hard,
        ev_allow_battery_support: true,
        ev_battery_capacity_kwh: config.ev.battery_capacity_kwh,
        ev_charge_efficiency: config.ev.charge_efficiency,
        heat_pump_enabled: config.heat_pump.enabled && hems_core::config::heat_pump_is_controllable(config),
        heat_pump_max_w: config.heat_pump.max_power_w,
        heat_pump_min_w: config.heat_pump.min_power_w,
        heat_pump_min_run_slots: config.heat_pump.min_run_slots,
        heat_pump_min_off_slots: config.heat_pump.min_off_slots,
        grid_fuse_a: config.grid.fuse_a,
        grid_phases: config.grid.phases,
        grid_voltage_v: config.grid.voltage_v,
        grid_safety_margin_a: config.grid.safety_margin_a,
        max_grid_import_w: config.grid.max_import_w,
        max_grid_export_w: config.grid.max_export_w,
        comfort_band_c: config.heat_pump.comfort_band_c,
        ..Default::default()
    };

    OptimizationInput::new(
        now,
        slots,
        price_slots,
        pv_w,
        baseload_w,
        house.battery.clone(),
        house.ev.clone(),
        house.thermal.clone(),
        params,
    )
    .unwrap_or_else(|_| {
        // Uiterste robustheid:lege horizon met default params.
        OptimizationInput::new(
            now,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
            OptimizationParams::default(),
        )
        .unwrap()
    })
}

/// Extract het geplande batterij- en EV-vermogen uit het actieve plan voor
/// het huidige kwartier (stuurt de simulatie).
fn plan_powers_for_now(plan: Option<&Plan>, now: DateTime<Utc>) -> (f64, f64) {
    let Some(plan) = plan else {
        return (0.0, 0.0);
    };
    let quarter = quarter_floor(now);
    for slot in &plan.slots {
        if slot.start == quarter {
            return (slot.battery_charge_w - slot.battery_discharge_w, slot.ev_power_w);
        }
        if slot.start > quarter {
            break;
        }
    }
    (0.0, 0.0)
}

pub fn spawn_runtime(state: Arc<AppState>) {
    // --- Prijzen ---------------------------------------------------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(900));
            loop {
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = shutdown_rx.recv() => break,
                }
                let (config, store) = {
                    let core = state.core.read().await;
                    (core.config.clone(), state.store.clone())
                };
                let service = PriceService::new(&config);
                let start = floor_to(Utc::now(), QUARTER_MINUTES);
                let end = start + chrono::Duration::hours(48);
                match service.get_prices(start, end).await {
                    Ok(series) => {
                        if let Err(err) = store.save_prices(&series) {
                            tracing::warn!("prijzen opslaan mislukt: {err}");
                        }
                        let mut core = state.core.write().await;
                        core.prices = Some(series);
                    }
                    Err(err) => {
                        tracing::warn!("prijzen ophalen mislukt: {err}");
                        let mut core = state.core.write().await;
                        core.warnings.push(format!("prijzenbron: {err}"));
                    }
                }
            }
        });
    }

    // --- Planner -----------------------------------------------------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let initial_delay = {
                let core = state.core.read().await;
                core.config.optimizer.interval_s.max(60)
            };
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(initial_delay as u64));
            // Eerste run direct.
            interval.reset();
            loop {
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = shutdown_rx.recv() => break,
                }
                let (config, prices, house, store) = {
                    let core = state.core.read().await;
                    (
                        core.config.clone(),
                        core.prices.clone(),
                        core.house.clone(),
                        state.store.clone(),
                    )
                };
                if config.optimizer.strategy == StrategyName::Off {
                    continue;
                }
                let input = build_optimization_input(&config, &house, prices.as_ref(), Utc::now());
                let plan = optimize(&input);
                if let Err(err) = store.save_plan(&plan) {
                    tracing::warn!("plan opslaan mislukt: {err}");
                }
                let mut core = state.core.write().await;
                let optimizer_status = hems_optimizer::OptimizerEngine.status(&plan);
                core.optimizer_status = optimizer_status;
                core.plan = Some(plan);
            }
        });
    }

    // --- Veiligheid (1s) ----------------------------------------------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let (interval_s, deadman_timeout, write_throttle, watchdog_enabled) = {
                let core = state.core.read().await;
                (
                    core.config.safety.interval_s,
                    core.config.safety.deadman_timeout_s,
                    core.config.safety.write_throttle_s,
                    core.config.safety.watchdog_enabled,
                )
            };
            let mut controller = SafetyController::new({
                let core = state.core.read().await;
                core.config.clone()
            });
            let mut gate = CommandGate::new(write_throttle, 0.1, 120);
            let mut deadman = DeadmanSwitch::new(deadman_timeout, watchdog_enabled);
            let mut interval = tokio::time::interval(std::time::Duration::from_secs_f64(interval_s));
            loop {
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = shutdown_rx.recv() => break,
                }
                let now = Utc::now();
                deadman.touch(Some(now));
                let (config, meter, ev, plan, states) = {
                    let core = state.core.read().await;
                    (
                        core.config.clone(),
                        core.house.meter.clone(),
                        core.house.ev.clone(),
                        core.plan.clone(),
                        core.house.assets.clone(),
                    )
                };
                let (status, commands) = controller.evaluate(
                    meter.as_ref(),
                    ev.as_ref(),
                    plan.as_ref(),
                    Some(&states),
                    Some(now),
                );
                // Commando's toepassen: zonder hardware-adapters (fase 2) wordt
                // alleen gelogd en geaudit.
                for command in &commands {
                    if gate.allow(
                        &command.asset_id,
                        command.action.as_str(),
                        command.value.unwrap_or(0.0),
                        now,
                        false,
                    ) {
                        tracing::info!(
                            "veiligheidscommando (nog niet toegepast, adapters volgen): {} {} = {:?}",
                            command.asset_id,
                            command.action.as_str(),
                            command.value
                        );
                    }
                }
                let (deadman_triggered, watchdog) = deadman.check(Some(now));
                let mut core = state.core.write().await;
                core.safety_status = status;
                core.watchdog = watchdog;
                core.safety_status.deadman_triggered = deadman_triggered;
            }
        });
    }

    // --- Grootboek: meetmomenten vastleggen en intervallen sluiten -----------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let mut record_interval = tokio::time::interval(std::time::Duration::from_secs(60));
            let mut sample_interval = tokio::time::interval(std::time::Duration::from_secs(15));
            loop {
                tokio::select! {
                    _ = sample_interval.tick() => {
                        let core = state.core.read().await;
                        let states: Vec<hems_core::domain::AssetState> = core.house.assets.clone();
                        let meter = core.house.meter.clone();
                        drop(core);
                        let result: anyhow::Result<()> = async {
                            let store = state.store.clone();
                            store_recorder_snapshot(&store, meter.as_ref(), &states).await
                        }.await;
                        if let Err(err) = result {
                            tracing::debug!("snapshot vastleggen: {err}");
                        }
                    }
                    _ = record_interval.tick() => {
                        let result: anyhow::Result<usize> = async {
                            let store = state.store.clone();
                            let core = state.core.read().await;
                            let mut recorder = LedgerRecorder::new(store, core.config.clone());
                            recorder.finalize(Some(Utc::now()))
                        }.await;
                        match result {
                            Ok(written) if written > 0 => {
                                tracing::info!("{written} kwartierinterval(len) afgesloten");
                            }
                            Ok(_) => {}
                            Err(err) => tracing::warn!("intervallen afsluiten: {err}"),
                        }
                    }
                    _ = shutdown_rx.recv() => break,
                }
            }
        });
    }

    // --- Simulatie (alleen als de simulator-adapter actief is) ----------------
    {
        let state = state.clone();
        let mut shutdown_rx = state.shutdown.subscribe();
        tokio::spawn(async move {
            let simulator_enabled = {
                let core = state.core.read().await;
                core.config
                    .adapters
                    .iter()
                    .any(|a| a.adapter_type == "simulator" && a.enabled)
            };
            if !simulator_enabled {
                return;
            }
            let mut sim = SimulatorState::new();
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = shutdown_rx.recv() => break,
                }
                let now = Utc::now();
                let (plan_battery_w, plan_ev_w) = {
                    let core = state.core.read().await;
                    plan_powers_for_now(core.plan.as_ref(), now)
                };
                let config = {
                    let core = state.core.read().await;
                    core.config.clone()
                };
                let snapshot: HouseSnapshot = sim.tick(&config, now, plan_battery_w, plan_ev_w);
                // Vastleggen in het grootboek.
                {
                    let store = state.store.clone();
                    let _ = store.add_meter_reading(&snapshot.meter);
                    let _ = store.add_asset_states(&snapshot.assets);
                }
                let mut core = state.core.write().await;
                core.house.meter = Some(snapshot.meter);
                core.house.assets = snapshot.assets;
                core.house.battery = snapshot.battery;
                core.house.ev = snapshot.ev;
                core.house.thermal = snapshot.thermal;
                core.house.pv_power_w = snapshot.pv_power_w;
                core.house.baseload_w = snapshot.baseload_w;
                core.house.now = now;
            }
        });
    }
}

async fn store_recorder_snapshot(
    store: &Arc<hems_ledger::LedgerStore>,
    meter: Option<&hems_core::domain::MeterReading>,
    states: &[hems_core::domain::AssetState],
) -> anyhow::Result<()> {
    if let Some(meter) = meter {
        store.add_meter_reading(meter)?;
    }
    if !states.is_empty() {
        store.add_asset_states(states)?;
    }
    Ok(())
}


