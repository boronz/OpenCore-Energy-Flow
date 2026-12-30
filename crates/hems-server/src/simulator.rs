//! Compacte simulatie-adapter voor demo/tests.
//!
//! De Python-versie heeft een uitgebreide simulator (`adapters/simulator.py`,
//! ~1000 regels). Deze Rust-versie is een bewuste, eenvoudige implementatie
//! die genoeg realisme levert om de volledige lus (meting → planner →
//! veiligheid → grootboek) draaiend te krijgen: PV-bel op de dag, huisbasis-
//! last, batterij die volgt op het plan, en een EV die 's avonds aansluit.
//! Deterministisch (geen randomgetallen), zoals de Python-simulator.

use chrono::{DateTime, Timelike, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    AssetKind, AssetState, BatteryState, DeviceHealth, EvState, MeasurementQuality, MeterReading,
    ThermalState,
};
use hems_core::timeutil::to_local;

pub struct SimulatorState {
    battery_soc_kwh: f64,
    ev_soc_pct: f64,
    ev_charging: bool,
    last_tick: Option<DateTime<Utc>>,
}

impl SimulatorState {
    pub fn new() -> Self {
        Self {
            battery_soc_kwh: 5.0,
            ev_soc_pct: 30.0,
            ev_charging: false,
            last_tick: None,
        }
    }

    /// Werk de simulatietoestand bij en geef de nieuwe huisstatus terug.
    ///
    /// `plan_power_w` is het geplande batterijvermogen (positief = laden) uit
    /// het actieve plan; `ev_target_w` het geplande EV-laadvermogen.
    pub fn tick(
        &mut self,
        config: &HemsConfig,
        now: DateTime<Utc>,
        plan_battery_w: f64,
        plan_ev_w: f64,
    ) -> HouseSnapshot {
        let dt_s = self
            .last_tick
            .map(|last| (now - last).num_milliseconds().max(0) as f64 / 1000.0)
            .unwrap_or(1.0);
        self.last_tick = Some(now);

        let local = to_local(now, hems_core::timeutil::tz_or(&config.site.timezone));
        let hour = local.hour() as f64 + local.minute() as f64 / 60.0;

        // PV: sinusbel tussen 7:00 en 19:00, piek afgeleid van de asset-limits.
        let pv_asset = config.assets.iter().find(|a| a.kind == AssetKind::PvInverter);
        let pv_peak = pv_asset
            .and_then(|a| a.limits.max_power_w)
            .unwrap_or(4000.0);
        let pv_w = if (7.0..19.0).contains(&hour) {
            let phase = std::f64::consts::PI * (hour - 7.0) / 12.0;
            (pv_peak * phase.sin()).max(0.0)
        } else {
            0.0
        };

        // Huisbasislast: 350 W plus ochtend-/avondbroodjes, met lichte
        // dag-variatie (deterministisch).
        let morning = if (7.0..9.0).contains(&hour) { 600.0 } else { 0.0 };
        let evening = if (17.0..22.0).contains(&hour) { 500.0 } else { 0.0 };
        let wobble = 40.0 * (2.0 * std::f64::consts::PI * hour / 6.0).sin();
        let baseload_w = (350.0 + morning + evening + wobble).max(100.0);

        // EV: aansluiting tussen 17:00 en 07:00 (config-asset of default).
        let ev_connected = (hour >= 17.0 || hour < 7.0);
        let ev_capacity = config.ev.battery_capacity_kwh;
        if ev_connected {
            self.ev_charging = plan_ev_w > 0.0;
        } else {
            self.ev_charging = false;
        }
        let ev_power_w = if self.ev_charging {
            let eta = config.ev.charge_efficiency;
            let stored_kwh = plan_ev_w * eta * dt_s / 3600.0 / 1000.0;
            self.ev_soc_pct = (self.ev_soc_pct + stored_kwh / ev_capacity.max(0.1) * 100.0).min(100.0);
            plan_ev_w
        } else {
            0.0
        };

        // Batterij: volgt het plan (positief = laden), met rendementsbeperking.
        let battery_capacity = config.battery.capacity_kwh.max(0.1);
        let eta = config.battery.efficiency.sqrt();
        let mut battery_power_w = 0.0;
        if config.battery.enabled {
            let planned = plan_battery_w.clamp(
                -config.battery.max_discharge_w,
                config.battery.max_charge_w,
            );
            // Simpel: volg het plan minus het huisoverschot dat de omvormer
            // lokaal al wegstroomt; hier genoeg voor demo-doeleinden.
            battery_power_w = planned;
            let stored_kwh = if battery_power_w > 0.0 {
                battery_power_w * eta * dt_s / 3600.0 / 1000.0
            } else {
                battery_power_w * dt_s / 3600.0 / 1000.0 / eta
            };
            self.battery_soc_kwh = (self.battery_soc_kwh + stored_kwh)
                .clamp(
                    config.battery.min_soc_pct / 100.0 * battery_capacity,
                    config.battery.max_soc_pct / 100.0 * battery_capacity,
                );
        }
        let battery_soc_pct = self.battery_soc_kwh / battery_capacity * 100.0;

        // Netaansluiting: import = last + laden - PV - ontladen.
        let net_w = baseload_w + ev_power_w + battery_power_w.max(0.0) - pv_w + (-battery_power_w).min(0.0);
        let (power_import_w, power_export_w) = if net_w >= 0.0 {
            (net_w, 0.0)
        } else {
            (0.0, -net_w)
        };
        let phases = config.grid.phases.max(1) as f64;
        let voltage = config.grid.voltage_v.max(1.0);
        let current = (power_import_w - power_export_w) / (phases * voltage);
        let per_phase = current / phases;

        let meter = MeterReading {
            ts: now,
            received_ts: Some(now),
            source_ts: Some(now),
            quality: MeasurementQuality::Good,
            sequence: 0,
            power_import_w,
            power_export_w,
            current_l1_a: per_phase,
            current_l2_a: per_phase,
            current_l3_a: per_phase,
            voltage_l1_v: voltage,
            voltage_l2_v: voltage,
            voltage_l3_v: voltage,
            import_energy_kwh: None,
            export_energy_kwh: None,
            gas_m3: None,
            tariff_indicator: None,
            phases: config.grid.phases.max(1),
            source: "simulator".to_string(),
            extra: Default::default(),
        };

        let mut assets = Vec::new();
        if let Some(asset) = pv_asset {
            assets.push(AssetState {
                asset_id: asset.id.clone(),
                kind: AssetKind::PvInverter,
                ts: now,
                received_ts: Some(now),
                source_ts: Some(now),
                quality: MeasurementQuality::Good,
                sequence: 0,
                online: true,
                power_w: -pv_w,
                soc_pct: None,
                energy_kwh: None,
                temperature_c: None,
                current_a: None,
                phases: None,
                phase: None,
                health: DeviceHealth::Online,
                detail: String::new(),
                extra: Default::default(),
            });
        }
        if config.battery.enabled {
            if let Some(asset) = config.assets.iter().find(|a| a.kind == AssetKind::Battery) {
                assets.push(AssetState {
                    asset_id: asset.id.clone(),
                    kind: AssetKind::Battery,
                    ts: now,
                    received_ts: Some(now),
                    source_ts: Some(now),
                    quality: MeasurementQuality::Good,
                    sequence: 0,
                    online: true,
                    power_w: battery_power_w,
                    soc_pct: Some(battery_soc_pct),
                    energy_kwh: None,
                    temperature_c: None,
                    current_a: None,
                    phases: None,
                    phase: asset.phase,
                    health: DeviceHealth::Online,
                    detail: String::new(),
                    extra: Default::default(),
                });
            }
        }
        if config.ev.enabled {
            if let Some(asset) = config.assets.iter().find(|a| a.kind == AssetKind::EvCharger) {
                assets.push(AssetState {
                    asset_id: asset.id.clone(),
                    kind: AssetKind::EvCharger,
                    ts: now,
                    received_ts: Some(now),
                    source_ts: Some(now),
                    quality: MeasurementQuality::Good,
                    sequence: 0,
                    online: true,
                    power_w: ev_power_w,
                    soc_pct: Some(self.ev_soc_pct),
                    energy_kwh: None,
                    temperature_c: None,
                    current_a: Some(ev_power_w / (voltage * config.ev.phases.max(1) as f64)),
                    phases: Some(config.ev.phases),
                    phase: if config.ev.phase > 0 { Some(config.ev.phase) } else { None },
                    health: DeviceHealth::Online,
                    detail: String::new(),
                    extra: Default::default(),
                });
            }
        }

        let battery = config.battery.enabled.then(|| BatteryState {
            asset_id: config.battery.asset_id.clone(),
            soc_pct: battery_soc_pct,
            capacity_kwh: battery_capacity,
            power_w: battery_power_w,
            temperature_c: None,
            online: true,
            reserve_soc_pct: config.battery.reserve_soc_pct,
            max_charge_w: config.battery.max_charge_w,
            max_discharge_w: config.battery.max_discharge_w,
            efficiency: config.battery.efficiency,
            charge_efficiency: config.battery.charge_efficiency,
            discharge_efficiency: config.battery.discharge_efficiency,
            phase: config.assets.iter().find(|a| a.kind == AssetKind::Battery).and_then(|a| a.phase),
            cycles_total: 0.0,
        });

        let ev = config.ev.enabled.then(|| {
            let mut ev_state = EvState {
                asset_id: config.ev.asset_id.clone(),
                connected: ev_connected,
                charging: self.ev_charging,
                soc_pct: Some(self.ev_soc_pct),
                target_soc_pct: config.ev.target_soc_pct,
                minimum_soc_pct: 0.0,
                battery_capacity_kwh: ev_capacity,
                departure: None,
                deadline_hard: config.ev.deadline_hard,
                energy_needed_kwh: None,
                power_w: ev_power_w,
                current_a: ev_power_w / (voltage * config.ev.phases.max(1) as f64),
                phases: config.ev.phases,
                vehicle: config.ev.vehicle.clone(),
                tag: String::new(),
                session_id: None,
                mode: config.ev.mode.clone(),
                status_reason: String::new(),
                phase: if config.ev.phase > 0 { Some(config.ev.phase) } else { None },
                soc_source: config.ev.soc_source.clone(),
                soc_updated_at: Some(now),
                soc_stale: false,
                range_km: None,
                extra: Default::default(),
            };
            ev_state.derive_energy();
            ev_state
        });

        let thermal = config.heat_pump.enabled.then(|| ThermalState {
            asset_id: config.heat_pump.asset_id.clone(),
            buffer_temp_c: None,
            dhw_temp_c: None,
            indoor_temp_c: Some(20.0),
            outdoor_temp_c: Some(8.0),
            setpoint_c: 20.0,
            buffer_setpoint_c: 45.0,
            dhw_setpoint_c: 55.0,
            on: false,
            power_w: 0.0,
            sg_ready_state: 2,
            phase: config.assets.iter().find(|a| a.kind == AssetKind::HeatPump).and_then(|a| a.phase),
        });

        HouseSnapshot {
            meter,
            assets,
            battery,
            ev,
            thermal,
            pv_power_w: pv_w,
            baseload_w,
        }
    }
}

pub struct HouseSnapshot {
    pub meter: MeterReading,
    pub assets: Vec<AssetState>,
    pub battery: Option<BatteryState>,
    pub ev: Option<EvState>,
    pub thermal: Option<ThermalState>,
    pub pv_power_w: f64,
    pub baseload_w: f64,
}