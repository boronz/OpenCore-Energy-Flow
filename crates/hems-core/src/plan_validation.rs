//! Validatie van een optimizerplan tegen de device- en veiligheidscontracten.
//!
//! Port van `hems/core/plan_validation.py`.

use crate::config::HemsConfig;
use crate::device_registry::DeviceRegistry;
use crate::domain::{AssetKind, CommandAction, Plan};

fn battery_limits(config: &HemsConfig) -> (f64, f64) {
    let assets: Vec<_> = config
        .assets
        .iter()
        .filter(|asset| asset.kind == AssetKind::Battery && asset.enabled)
        .collect();
    if assets.is_empty() {
        return (config.battery.max_charge_w, config.battery.max_discharge_w);
    }
    let max_charge = assets
        .iter()
        .map(|asset| {
            asset
                .limits
                .max_charge_w
                .unwrap_or(config.battery.max_charge_w)
        })
        .sum();
    let max_discharge = assets
        .iter()
        .map(|asset| {
            asset
                .limits
                .max_discharge_w
                .unwrap_or(config.battery.max_discharge_w)
        })
        .sum();
    (max_charge, max_discharge)
}

/// Controleer een plan op onmogelijke of onveilige waarden.
pub fn validate_plan(
    plan: &Plan,
    config: &HemsConfig,
    battery_max_soc_pct: Option<f64>,
    registry: Option<&DeviceRegistry>,
) -> Vec<String> {
    let mut issues: Vec<String> = Vec::new();
    let (max_charge, max_discharge) = battery_limits(config);
    let effective_max_soc = battery_max_soc_pct.unwrap_or(config.battery.max_soc_pct);
    let ev_assets = config
        .assets
        .iter()
        .filter(|asset| asset.kind == AssetKind::EvCharger && asset.enabled)
        .count();
    let hp_assets: Vec<_> = config
        .assets
        .iter()
        .filter(|asset| asset.kind == AssetKind::HeatPump && asset.enabled)
        .collect();
    let max_hp = if hp_assets.is_empty() {
        config.heat_pump.max_power_w
    } else {
        hp_assets
            .iter()
            .map(|asset| {
                asset
                    .limits
                    .max_power_w
                    .unwrap_or(config.heat_pump.max_power_w)
            })
            .sum()
    };
    if !config
        .assets
        .iter()
        .any(|asset| asset.kind == AssetKind::Battery && asset.enabled)
    {
        // Geen batterij: geen contractcheck nodig.
    } else {
        let fallback;
        let registry = match registry {
            Some(registry) => registry,
            None => {
                fallback = DeviceRegistry::new(config, &[]);
                &fallback
            }
        };
        if let Some(descriptor) = registry
            .all()
            .iter()
            .find(|descriptor| descriptor.role == "battery")
        {
            if !descriptor.contracts.is_empty()
                && !descriptor
                    .contracts
                    .iter()
                    .any(|contract| contract.action == CommandAction::SetPower)
            {
                issues.push("Plan bevat batterijsturing zonder SET_POWER-contract.".to_string());
            }
        }
    }
    for slot in &plan.slots {
        let label = slot.start.format("%H:%M").to_string();
        if slot.battery_charge_w < -0.01 || slot.battery_discharge_w < -0.01 {
            issues.push(format!("{label}: negatieve batterijwaarde in plan."));
        }
        if slot.battery_charge_w > 0.01 && slot.battery_discharge_w > 0.01 {
            issues.push(format!("{label}: batterij laadt en ontlaadt tegelijk."));
        }
        if slot.battery_charge_w > max_charge + 0.5 {
            issues.push(format!(
                "{label}: batterijlaadvermogen {:.0} W boven contract {:.0} W.",
                slot.battery_charge_w, max_charge
            ));
        }
        if slot.battery_discharge_w > max_discharge + 0.5 {
            issues.push(format!(
                "{label}: batterijontlaadvermogen {:.0} W boven contract {:.0} W.",
                slot.battery_discharge_w, max_discharge
            ));
        }
        if let Some(soc) = slot.soc_pct {
            if config.battery.enabled {
                if soc < config.battery.min_soc_pct - 0.5 {
                    issues.push(format!("{label}: SoC {soc:.1}% onder minimum."));
                }
                if soc > effective_max_soc + 0.5 {
                    issues.push(format!("{label}: SoC {soc:.1}% boven maximum."));
                }
            }
        }
        if slot.ev_current_a < -0.01 {
            issues.push(format!("{label}: negatieve EV-stroom in plan."));
        }
        if slot.ev_current_a > 0.01 && ev_assets > 0 {
            if slot.ev_current_a < config.ev.min_current_a - 0.05 {
                issues.push(format!(
                    "{label}: EV-stroom {:.1} A onder minimum {:.1} A.",
                    slot.ev_current_a, config.ev.min_current_a
                ));
            }
            if slot.ev_current_a > config.ev.max_current_a + 0.05 {
                issues.push(format!(
                    "{label}: EV-stroom {:.1} A boven maximum {:.1} A.",
                    slot.ev_current_a, config.ev.max_current_a
                ));
            }
        }
        if slot.hp_power_w > max_hp + 1.0 {
            issues.push(format!(
                "{label}: warmtepomp {:.0} W boven contract {:.0} W.",
                slot.hp_power_w, max_hp
            ));
        }
        if slot.hp_on && slot.hp_power_w <= 0.01 {
            issues.push(format!("{label}: warmtepomp staat aan zonder vermogen."));
        }
        if slot.grid_import_w < -0.01 || slot.grid_export_w < -0.01 {
            issues.push(format!("{label}: negatieve netwaarde in plan."));
        }
        if let Some(maximum) = config.grid.max_import_w {
            if slot.grid_import_w > maximum + 1.0 {
                issues.push(format!(
                    "{label}: netimport boven geconfigureerd maximum."
                ));
            }
        }
        if let Some(maximum) = config.grid.max_export_w {
            if slot.grid_export_w > maximum + 1.0 {
                issues.push(format!("{label}: netexport boven geconfigureerd maximum."));
            }
        }
    }
    let mut unique = Vec::new();
    for issue in issues {
        if !unique.contains(&issue) {
            unique.push(issue);
        }
    }
    unique.truncate(20);
    unique
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{PlanSlot, StrategyName};

    #[test]
    fn catches_simultaneous_and_out_of_bounds_slots() {
        let config = HemsConfig::default();
        let mut slot: PlanSlot = serde_json::from_value(serde_json::json!({
            "start": chrono::Utc::now().to_rfc3339(),
            "end": (chrono::Utc::now() + chrono::Duration::minutes(15)).to_rfc3339(),
        }))
        .unwrap();
        slot.battery_charge_w = 9000.0;
        slot.battery_discharge_w = 100.0;
        let plan = Plan {
            plan_id: "test".to_string(),
            created_at: chrono::Utc::now(),
            strategy: StrategyName::CostMinimization,
            horizon_start: chrono::Utc::now(),
            horizon_end: chrono::Utc::now(),
            slots: vec![slot],
            objective_eur: 0.0,
            solver: "test".to_string(),
            solve_ms: 0.0,
            feasible: true,
            warnings: Vec::new(),
        };
        let issues = validate_plan(&plan, &config, None, None);
        assert!(issues.iter().any(|item| item.contains("tegelijk")));
        assert!(issues.iter().any(|item| item.contains("boven contract")));
    }

    #[test]
    fn checks_battery_set_power_contract() {
        let mut config = HemsConfig::default();
        config.battery.enabled = true;
        config.assets = vec![serde_json::from_value(serde_json::json!({
            "id": "battery",
            "name": "Accu",
            "kind": "battery",
            "adapter": "sim",
            "enabled": true,
            "capabilities": ["set_current"]
        }))
        .unwrap()];
        let registry = DeviceRegistry::new(&config, &[]);
        let plan = Plan {
            plan_id: "test".to_string(),
            created_at: chrono::Utc::now(),
            strategy: StrategyName::CostMinimization,
            horizon_start: chrono::Utc::now(),
            horizon_end: chrono::Utc::now(),
            slots: Vec::new(),
            objective_eur: 0.0,
            solver: "test".to_string(),
            solve_ms: 0.0,
            feasible: true,
            warnings: Vec::new(),
        };
        let issues = validate_plan(&plan, &config, None, Some(&registry));
        assert!(issues
            .iter()
            .any(|item| item.contains("zonder SET_POWER-contract")));
    }
}
