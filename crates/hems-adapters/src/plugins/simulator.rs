//! Compacte simulatie-adapter voor demo/tests.
//!
//! Rust-port van de Python-simulator (`hems/adapters/simulator.py`, ~1000
//! regels), bewust versimpeld: PV-bel op de dag, huisbasislast, batterij die
//! het aangeleverde setpoint volgt, en een EV die 's avonds aansluit. De
//! adapter is **command-gestuurd**: de runtime stuurt plan- en
//! veiligheidssetpoints via `apply()`, zoals de Python-engine doet.
//! Deterministisch (geen randomgetallen).

use crate::base::{Adapter, AdapterCore, AdapterSnapshot, make_state};
use async_trait::async_trait;
use chrono::{DateTime, Timelike, Utc};
use hems_core::config::AdapterConfig;
use hems_core::domain::{
    AssetConfig, AssetKind, AssetState, CommandAction, CommandResult, ControlCommand, DeviceHealth,
    MeterReading,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Default)]
struct SimState {
    battery_soc_kwh: f64,
    ev_soc_pct: f64,
    battery_setpoint_w: f64,
    ev_current_setpoint_a: f64,
    hp_on: bool,
    hp_setpoint_w: f64,
    /// PV-curtailment zoals de Python-simulator: fractie of absoluut watt.
    pv_curtail_fraction: f64,
    pv_limit_w: Option<f64>,
    /// Schakelaarstand en vermogen per slimme stekker (standaard aan).
    plug_on: BTreeMap<String, bool>,
    plug_power_w: BTreeMap<String, f64>,
    last_tick: Option<DateTime<Utc>>,
}

pub struct SimulatorAdapter {
    core: Arc<AdapterCore>,
    state: tokio::sync::Mutex<SimState>,
    started: std::sync::atomic::AtomicBool,
}

impl SimulatorAdapter {
    fn battery_capacity_kwh(&self) -> f64 {
        self.core
            .first_asset_of_kind(AssetKind::Battery)
            .and_then(|a| a.limits.capacity_kwh)
            .unwrap_or(10.0)
            .max(0.1)
    }

    fn ev_capacity_kwh(&self) -> f64 {
        self.core
            .first_asset_of_kind(AssetKind::EvCharger)
            .and_then(|a| a.options.get("battery_capacity_kwh"))
            .and_then(|v| v.as_f64())
            .unwrap_or(60.0)
            .max(0.1)
    }

    fn ev_phases(&self) -> i64 {
        self.core
            .first_asset_of_kind(AssetKind::EvCharger)
            .map(|a| a.limits.phases.max(1))
            .unwrap_or(3)
    }

    fn voltage(&self) -> f64 {
        self.core
            .first_asset_of_kind(AssetKind::GridMeter)
            .map(|a| a.limits.voltage_v.max(1.0))
            .unwrap_or(230.0)
    }
}

#[async_trait]
impl Adapter for SimulatorAdapter {
    fn adapter_type(&self) -> &'static str {
        "simulator"
    }

    fn core(&self) -> &AdapterCore {
        &self.core
    }

    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        self.started.store(true, std::sync::atomic::Ordering::Relaxed);
        self.core.set_health(DeviceHealth::Online, "simulator actief");
        Ok(())
    }

    async fn stop(self: Arc<Self>) -> anyhow::Result<()> {
        self.started.store(false, std::sync::atomic::Ordering::Relaxed);
        self.core.set_health(DeviceHealth::Offline, "gestopt");
        Ok(())
    }

    async fn read(&self) -> AdapterSnapshot {
        let now = Utc::now();
        let mut st = self.state.lock().await;
        let dt_s = st
            .last_tick
            .map(|last| (now - last).num_milliseconds().max(0) as f64 / 1000.0)
            .unwrap_or(1.0);
        st.last_tick = Some(now);

        let tz = hems_core::timeutil::default_tz();
        let local = now.with_timezone(&tz);
        let hour = local.hour() as f64 + local.minute() as f64 / 60.0;

        // PV: sinusbel tussen 7:00 en 19:00.
        let pv_peak = self
            .core
            .first_asset_of_kind(AssetKind::PvInverter)
            .and_then(|a| a.limits.max_power_w)
            .unwrap_or(4000.0);
        let mut pv_w = if (7.0..19.0).contains(&hour) {
            let phase = std::f64::consts::PI * (hour - 7.0) / 12.0;
            (pv_peak * phase.sin()).max(0.0)
        } else {
            0.0
        };
        pv_w = (pv_w * st.pv_curtail_fraction.clamp(0.0, 1.0)).max(0.0);
        if let Some(limit) = st.pv_limit_w {
            pv_w = pv_w.min(limit.max(0.0));
        }

        // Huisbasislast.
        let morning = if (7.0..9.0).contains(&hour) { 600.0 } else { 0.0 };
        let evening = if (17.0..22.0).contains(&hour) { 500.0 } else { 0.0 };
        let wobble = 40.0 * (2.0 * std::f64::consts::PI * hour / 6.0).sin();
        let baseload_w = (350.0 + morning + evening + wobble).max(100.0);

        // EV: aansluiting tussen 17:00 en 07:00; laadt op setpoint.
        let ev_connected = hour >= 17.0 || hour < 7.0;
        let voltage = self.voltage();
        let ev_phases = self.ev_phases() as f64;
        let ev_max_current = self
            .core
            .first_asset_of_kind(AssetKind::EvCharger)
            .and_then(|a| a.limits.max_current_a)
            .unwrap_or(16.0);
        let ev_current = if ev_connected {
            st.ev_current_setpoint_a.clamp(0.0, ev_max_current)
        } else {
            0.0
        };
        let ev_power_w = ev_current * voltage * ev_phases;
        let ev_eta = 0.92;
        if ev_power_w > 0.0 {
            let stored_kwh = ev_power_w * ev_eta * dt_s / 3600.0 / 1000.0;
            let capacity = self.ev_capacity_kwh();
            st.ev_soc_pct = (st.ev_soc_pct + stored_kwh / capacity * 100.0).min(100.0);
        }

        // Batterij: volgt het setpoint.
        let battery_capacity = self.battery_capacity_kwh();
        let eta = 0.95f64.sqrt();
        let max_charge = self
            .core
            .first_asset_of_kind(AssetKind::Battery)
            .and_then(|a| a.limits.max_charge_w)
            .unwrap_or(5000.0);
        let max_discharge = self
            .core
            .first_asset_of_kind(AssetKind::Battery)
            .and_then(|a| a.limits.max_discharge_w)
            .unwrap_or(5000.0);
        let battery_power_w = st.battery_setpoint_w.clamp(-max_discharge, max_charge);
        let stored_kwh = if battery_power_w > 0.0 {
            battery_power_w * eta * dt_s / 3600.0 / 1000.0
        } else {
            battery_power_w * dt_s / 3600.0 / 1000.0 / eta
        };
        st.battery_soc_kwh = (st.battery_soc_kwh + stored_kwh)
            .clamp(0.05 * battery_capacity, 1.0 * battery_capacity);
        let battery_soc_pct = st.battery_soc_kwh / battery_capacity * 100.0;

        // Warmtepomp.
        let hp_max = self
            .core
            .first_asset_of_kind(AssetKind::HeatPump)
            .and_then(|a| a.limits.max_power_w)
            .unwrap_or(3000.0);
        let hp_power_w = if st.hp_on {
            if st.hp_setpoint_w > 0.0 {
                st.hp_setpoint_w.min(hp_max)
            } else {
                hp_max
            }
        } else {
            0.0
        };

        // Netaansluiting.
        let net_w = baseload_w
            + ev_power_w
            + battery_power_w.max(0.0)
            + hp_power_w
            - pv_w
            + (-battery_power_w).min(0.0);
        let (power_import_w, power_export_w) = if net_w >= 0.0 {
            (net_w, 0.0)
        } else {
            (0.0, -net_w)
        };
        let phases = 3;
        let per_phase = (power_import_w - power_export_w) / (phases as f64 * voltage);

        let meter = MeterReading {
            ts: now,
            received_ts: Some(now),
            source_ts: Some(now),
            quality: hems_core::domain::MeasurementQuality::Good,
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
            phases,
            source: "simulator".to_string(),
            extra: Map::new(),
        };

        let mut states: Vec<AssetState> = Vec::new();
        if let Some(asset) = self.core.first_asset_of_kind(AssetKind::PvInverter) {
            states.push(make_state(
                &self.core, asset, -pv_w, None, None, None, None, None, None, None,
                "Simulator-PV", json!({}),
            ));
        }
        if let Some(asset) = self.core.first_asset_of_kind(AssetKind::Battery) {
            states.push(make_state(
                &self.core,
                asset,
                battery_power_w,
                Some(battery_soc_pct),
                None,
                None,
                None,
                None,
                asset.phase,
                None,
                "Simulator-batterij",
                json!({"capacity_kwh": battery_capacity}),
            ));
        }
        if let Some(asset) = self.core.first_asset_of_kind(AssetKind::EvCharger) {
            states.push(make_state(
                &self.core,
                asset,
                ev_power_w,
                Some(st.ev_soc_pct),
                None,
                None,
                Some(ev_current),
                Some(self.ev_phases()),
                if asset.phase.unwrap_or(0) > 0 { asset.phase } else { None },
                None,
                "Simulator-EV",
                json!({
                    "connected": ev_connected,
                    "charging": ev_power_w > 0.0,
                    "battery_capacity_kwh": self.ev_capacity_kwh(),
                }),
            ));
        }
        if let Some(asset) = self.core.first_asset_of_kind(AssetKind::HeatPump) {
            states.push(make_state(
                &self.core,
                asset,
                hp_power_w,
                None,
                None,
                None,
                None,
                None,
                asset.phase,
                None,
                "Simulator-warmtepomp",
                json!({"on": st.hp_on}),
            ));
        }
        // Slimme stekkers: schakelaarstand en vermogen, zodat taak-events en
        // het vasthouden van stekkerstanden in demo echt werken.
        for asset in self.core.assets_of_kind(AssetKind::SmartPlug) {
            let on = *st.plug_on.get(&asset.id).unwrap_or(&true);
            let power = if on {
                *st.plug_power_w.get(&asset.id).unwrap_or(&0.0)
            } else {
                0.0
            };
            states.push(make_state(
                &self.core,
                asset,
                power,
                None,
                None,
                None,
                None,
                None,
                asset.phase,
                None,
                "Simulator-stekker",
                json!({"switch_on": on}),
            ));
        }

        AdapterSnapshot {
            states,
            meter: Some(meter),
            warnings: Vec::new(),
        }
    }

    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        let Some(asset) = self.core.asset(&command.asset_id) else {
            return self.core.result(command, false, false, "onbekend asset in simulator");
        };
        if self.core.safe_mode() {
            return self.core.result(command, false, false, "safe mode: simulator negeert commando");
        }
        let value = command.value.unwrap_or(0.0);
        let mut st = self.state.lock().await;
        match (asset.kind, command.action) {
            (AssetKind::Battery, CommandAction::SetPower) => {
                st.battery_setpoint_w = if command.mode == "hold" { 0.0 } else { value };
            }
            (AssetKind::EvCharger, CommandAction::SetCurrent) => {
                st.ev_current_setpoint_a = value.max(0.0);
            }
            (AssetKind::EvCharger, CommandAction::SetOnOff) => {
                // Aansluiten/loskoppelen gaat in de simulator op tijdstip.
            }
            (AssetKind::HeatPump, CommandAction::SetOnOff) => {
                st.hp_on = value > 0.0;
            }
            (AssetKind::HeatPump, CommandAction::SgReady) => {
                // SG-Ready stand 2 = normaal (mogen); 0/1 = blokkeren.
                st.hp_on = (value - 2.0).abs() < 0.5;
            }
            (AssetKind::HeatPump, CommandAction::SetPower) => {
                st.hp_setpoint_w = value.max(0.0);
            }
            (AssetKind::PvInverter, CommandAction::Curtail) => {
                let message;
                if let Some(fraction) = command.payload.get("fraction").and_then(Value::as_f64) {
                    st.pv_curtail_fraction = fraction.clamp(0.0, 1.0);
                    st.pv_limit_w = None;
                    message = format!(
                        "PV beperkt tot {:.0}%",
                        st.pv_curtail_fraction * 100.0
                    );
                } else {
                    let numeric = value.max(0.0);
                    if numeric > 0.0
                        && numeric <= 1.0
                        && !command.payload.contains_key("limit_w")
                    {
                        st.pv_curtail_fraction = numeric;
                        st.pv_limit_w = None;
                        message = format!("PV beperkt tot {:.0}%", numeric * 100.0);
                    } else {
                        st.pv_limit_w = Some(numeric);
                        message = format!("PV-uitvoer begrensd op {numeric:.0} W");
                    }
                }
                return self.core.result(command, true, true, &message);
            }
            (AssetKind::SmartPlug, CommandAction::SetOnOff) => {
                st.plug_on.insert(asset.id.clone(), value > 0.0);
            }
            (AssetKind::SmartPlug, CommandAction::SetPower) => {
                st.plug_power_w.insert(asset.id.clone(), value.max(0.0));
            }
            _ => {
                return self.core.result(
                    command,
                    false,
                    false,
                    &format!("simulator kan {} {} niet", asset.kind, command.action.as_str()),
                );
            }
        }
        self.core.result(command, true, true, "simulatiesetpoint toegepast")
    }
}

pub fn build(
    adapter_config: &AdapterConfig,
    assets: Vec<AssetConfig>,
    _tz: chrono_tz::Tz,
) -> SimulatorAdapter {
    let core = Arc::new(AdapterCore::new(&adapter_config.id, &adapter_config.options, assets));
    SimulatorAdapter {
        core,
        state: tokio::sync::Mutex::new(SimState {
            battery_soc_kwh: 5.0,
            ev_soc_pct: 30.0,
            pv_curtail_fraction: 1.0,
            ..Default::default()
        }),
        started: std::sync::atomic::AtomicBool::new(false),
    }
}
