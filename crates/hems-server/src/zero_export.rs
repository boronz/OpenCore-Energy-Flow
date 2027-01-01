//! Generieke zero-exportregeling voor batterijen zonder eigen CT-lus.
//!
//! Port van `hems/runtime/battery_zero_export.py`, plus de hulpfuncties uit
//! `engine.py` voor de per-fase regeling.

use hems_core::config::HemsConfig;
use hems_core::domain::MeterReading;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub struct ZeroExportDecision {
    pub power_w: f64,
    pub reason: String,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ZeroExportInput {
    pub enabled: bool,
    pub net_power_w: f64,
    pub plan_power_w: f64,
    pub soc_pct: f64,
    pub reserve_pct: f64,
    pub min_soc_pct: f64,
    pub max_soc_pct: f64,
    pub max_charge_w: f64,
    pub max_discharge_w: f64,
    pub deadband_w: f64,
    pub gain: f64,
    pub export_planned: bool,
    pub charge_planned: bool,
}

#[derive(Debug, Default)]
pub struct BatteryZeroExportPolicy {
    last_power: f64,
}

impl BatteryZeroExportPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.last_power = 0.0;
    }

    /// Port van `BatteryZeroExportPolicy.decide`; geeft `None` als er geen
    /// nieuwe opdracht nodig is.
    pub fn decide(&mut self, input: ZeroExportInput) -> Option<ZeroExportDecision> {
        if !input.enabled || input.export_planned || input.charge_planned {
            self.last_power = 0.0;
            return None;
        }
        let error = input.net_power_w;
        if error.abs() <= input.deadband_w.max(0.0) {
            return None;
        }
        let gain = input.gain.clamp(0.1, 1.5);
        let mut target = input.plan_power_w - error * gain;
        target = target.clamp(
            -input.max_discharge_w.max(0.0),
            input.max_charge_w.max(0.0),
        );
        if target < 0.0
            && input.soc_pct <= input.min_soc_pct.max(input.reserve_pct) + 0.5
        {
            target = 0.0;
        }
        if target > 0.0 && input.soc_pct >= input.max_soc_pct - 0.5 {
            target = 0.0;
        }
        let target = hems_core::domain::round_to(target, 1);
        if (target - self.last_power).abs() < 25.0 {
            return None;
        }
        self.last_power = target;
        if target < 0.0 {
            return Some(ZeroExportDecision {
                power_w: target,
                reason: format!("net {error:.0} W; ontladen bijsturen"),
            });
        }
        if target > 0.0 {
            return Some(ZeroExportDecision {
                power_w: target,
                reason: format!("net {error:.0} W; laden bijsturen"),
            });
        }
        Some(ZeroExportDecision {
            power_w: 0.0,
            reason: "zero-export: binnen SOC-grens".to_string(),
        })
    }
}

/// Port van `_zero_export_applicable`.
pub fn applicable(config: &HemsConfig) -> bool {
    let cfg = &config.battery;
    if !cfg.zero_export_enabled || !cfg.enabled || cfg.grid_control != "hems" {
        return false;
    }
    if let Some(asset) = config.asset(&cfg.asset_id) {
        if let Some(adapter) = config
            .adapters
            .iter()
            .find(|adapter| adapter.id == asset.adapter)
        {
            if adapter.adapter_type == "deye" && cfg.local_self_consumption {
                return false;
            }
        }
    }
    true
}

fn number(value: &serde_json::Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
}

/// Port van `_meter_phase_power`: gebruik `power_lN_w` uit de meting, anders
/// stroom maal spanning met het teken van het netvermogen.
pub fn meter_phase_power(meter: &MeterReading) -> BTreeMap<i64, f64> {
    let mut values = BTreeMap::new();
    for phase in 1..=3 {
        if let Some(raw) = meter.extra.get(&format!("power_l{phase}_w")) {
            if let Some(value) = number(raw) {
                values.insert(phase, value);
            }
        }
    }
    if !values.is_empty() {
        return values;
    }
    let total = meter.net_power_w();
    let sign = if total >= 0.0 { 1.0 } else { -1.0 };
    let currents = [meter.current_l1_a, meter.current_l2_a, meter.current_l3_a];
    let voltages = [meter.voltage_l1_v, meter.voltage_l2_v, meter.voltage_l3_v];
    let count = meter.phases.clamp(1, 3) as usize;
    for index in 0..count {
        values.insert(
            (index + 1) as i64,
            sign * currents[index].abs() * voltages[index].max(1.0),
        );
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input() -> ZeroExportInput {
        ZeroExportInput {
            enabled: true,
            net_power_w: 0.0,
            plan_power_w: 0.0,
            soc_pct: 50.0,
            reserve_pct: 10.0,
            min_soc_pct: 5.0,
            max_soc_pct: 90.0,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            deadband_w: 40.0,
            gain: 0.8,
            export_planned: false,
            charge_planned: false,
        }
    }

    #[test]
    fn policy_ignores_deadband_and_planned_export() {
        let mut policy = BatteryZeroExportPolicy::new();
        assert!(policy.decide(base_input()).is_none());
        let mut input = base_input();
        input.net_power_w = 500.0;
        input.export_planned = true;
        assert!(policy.decide(input).is_none());
        input.export_planned = false;
        input.charge_planned = true;
        assert!(policy.decide(input).is_none());
    }

    #[test]
    fn policy_corrects_export_and_limits_by_soc() {
        let mut policy = BatteryZeroExportPolicy::new();
        let mut input = base_input();
        input.net_power_w = 1000.0;
        let decision = policy.decide(input).expect("ontlaadbeslissing");
        assert_eq!(decision.power_w, -800.0);
        assert!(decision.reason.contains("ontladen"));
        // Zelfde doel binnen 25 W: geen herhaling.
        assert!(policy.decide(input).is_none());
        // Onder de reserve-SOC wordt niet verder ontladen.
        input.soc_pct = 10.0;
        input.net_power_w = 300.0;
        let decision = policy.decide(input).expect("0 W-beslissing");
        assert_eq!(decision.power_w, 0.0);
    }

    #[test]
    fn phase_power_prefers_meter_extra_and_falls_back_to_currents() {
        let mut meter = MeterReading {
            phases: 3,
            power_import_w: 600.0,
            current_l1_a: 1.0,
            current_l2_a: 2.0,
            current_l3_a: 3.0,
            voltage_l1_v: 230.0,
            voltage_l2_v: 230.0,
            voltage_l3_v: 230.0,
            ..Default::default()
        };
        let fallback = meter_phase_power(&meter);
        assert_eq!(fallback.get(&1), Some(&230.0));
        assert_eq!(fallback.get(&2), Some(&460.0));
        assert_eq!(fallback.get(&3), Some(&690.0));
        meter.extra.insert("power_l1_w".to_string(), serde_json::json!(-100.0));
        meter.extra.insert("power_l2_w".to_string(), serde_json::json!(50.0));
        let explicit = meter_phase_power(&meter);
        assert_eq!(explicit.get(&1), Some(&-100.0));
        assert_eq!(explicit.get(&2), Some(&50.0));
        assert!(!explicit.contains_key(&3));
    }
}
