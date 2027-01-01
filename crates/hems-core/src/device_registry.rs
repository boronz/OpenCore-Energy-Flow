//! Rol- en commandoregister voor alle geconfigureerde apparaten.
//!
//! Rust-port van `hems/core/device_registry.py`. Dit is de eerste laag bovenop
//! de bestaande `AssetConfig`: de planner blijft op config-ids werken, maar de
//! rest van het systeem kan apparaten op rol en contract aanspreken.

use crate::config::HemsConfig;
use crate::domain::{AssetConfig, AssetKind, Capability, CommandAction};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Port van `ROLE_BY_KIND`.
pub fn role_for_kind(kind: AssetKind) -> &'static str {
    match kind {
        AssetKind::GridMeter => "grid_meter",
        AssetKind::Battery => "battery",
        AssetKind::EvCharger => "ev_charger",
        AssetKind::PvInverter => "pv_inverter",
        AssetKind::HeatPump => "heat_pump",
        AssetKind::SmartPlug => "smart_load",
        AssetKind::Baseload | AssetKind::Weather => "other",
    }
}

fn capability_action(capability: Capability) -> Option<CommandAction> {
    match capability {
        Capability::SetPower => Some(CommandAction::SetPower),
        Capability::SetCurrent => Some(CommandAction::SetCurrent),
        Capability::SetOnOff => Some(CommandAction::SetOnOff),
        Capability::SetChargingProfile => Some(CommandAction::SetChargingProfile),
        Capability::SetSocTarget => Some(CommandAction::SetSocTarget),
        Capability::SetPhaseMode => Some(CommandAction::SetPhaseMode),
        Capability::Curtail => Some(CommandAction::Curtail),
        Capability::SgReady => Some(CommandAction::SgReady),
        Capability::MeasurePower
        | Capability::MeasureEnergy
        | Capability::MeasurePhases
        | Capability::ReadSoc
        | Capability::ReadTemperature
        | Capability::Rfid
        | Capability::MidMeter => None,
    }
}

fn action_capability(action: CommandAction) -> Option<Capability> {
    match action {
        CommandAction::SetPower => Some(Capability::SetPower),
        CommandAction::SetCurrent => Some(Capability::SetCurrent),
        CommandAction::SetOnOff => Some(Capability::SetOnOff),
        CommandAction::SetChargingProfile => Some(Capability::SetChargingProfile),
        CommandAction::SetSocTarget => Some(Capability::SetSocTarget),
        CommandAction::SetPhaseMode => Some(Capability::SetPhaseMode),
        CommandAction::Curtail => Some(Capability::Curtail),
        CommandAction::SgReady => Some(Capability::SgReady),
        CommandAction::Noop => None,
    }
}

fn action_from_str(value: &str) -> Option<CommandAction> {
    match value {
        "set_power" => Some(CommandAction::SetPower),
        "set_current" => Some(CommandAction::SetCurrent),
        "set_on_off" => Some(CommandAction::SetOnOff),
        "set_charging_profile" => Some(CommandAction::SetChargingProfile),
        "set_soc_target" => Some(CommandAction::SetSocTarget),
        "set_phase_mode" => Some(CommandAction::SetPhaseMode),
        "curtail" => Some(CommandAction::Curtail),
        "sg_ready" => Some(CommandAction::SgReady),
        _ => None,
    }
}

/// Port van `_battery_modes`: accumodi die een adaptertype kent.
pub fn battery_control_modes(adapter_type: &str) -> Vec<String> {
    match adapter_type {
        "deye" => vec![
            "setpoint".to_string(),
            "hold".to_string(),
            "self_consumption".to_string(),
        ],
        "solis" => vec!["setpoint".to_string(), "self_consumption".to_string()],
        "marstek" => vec!["setpoint".to_string(), "hold".to_string()],
        _ => vec!["setpoint".to_string()],
    }
}

/// Port van `ActionContract`.
#[derive(Debug, Clone)]
pub struct ActionContract {
    pub action: CommandAction,
    pub modes: Vec<String>,
    pub readback: bool,
    pub notes: String,
}

impl ActionContract {
    pub fn as_dict(&self) -> Value {
        json!({
            "action": self.action.as_str(),
            "modes": self.modes,
            "readback": self.readback,
            "notes": self.notes,
        })
    }
}

/// Port van `DeviceDescriptor`.
#[derive(Debug, Clone)]
pub struct DeviceDescriptor {
    pub asset_id: String,
    pub name: String,
    pub kind: AssetKind,
    pub role: String,
    pub adapter: String,
    pub adapter_type: String,
    pub primary: bool,
    pub writable: bool,
    pub phase: Option<i64>,
    pub priority: i64,
    pub capabilities: Vec<Capability>,
    pub contracts: Vec<ActionContract>,
}

impl DeviceDescriptor {
    pub fn as_dict(&self) -> Value {
        json!({
            "asset_id": self.asset_id,
            "name": self.name,
            "kind": self.kind.as_str(),
            "role": self.role,
            "adapter": self.adapter,
            "adapter_type": self.adapter_type,
            "primary": self.primary,
            "writable": self.writable,
            "phase": self.phase,
            "priority": self.priority,
            "capabilities": self.capabilities.iter().map(|cap| cap.as_str()).collect::<Vec<_>>(),
            "contracts": self.contracts.iter().map(ActionContract::as_dict).collect::<Vec<_>>(),
        })
    }
}

/// Port van `DeviceRegistry`.
pub struct DeviceRegistry {
    descriptors: Vec<DeviceDescriptor>,
}

impl DeviceRegistry {
    /// Bouw het register uit de configuratie en de plugin-manifesten (met
    /// optionele expliciete `commands`-contracten per plugin).
    pub fn new(config: &HemsConfig, manifests: &[Value]) -> Self {
        let adapter_types: HashMap<&str, &str> = config
            .adapters
            .iter()
            .map(|adapter| (adapter.id.as_str(), adapter.adapter_type.as_str()))
            .collect();
        let manifest_map: HashMap<&str, &Value> = manifests
            .iter()
            .filter_map(|manifest| {
                manifest
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| (id, manifest))
            })
            .collect();
        let descriptors = config
            .assets
            .iter()
            .map(|asset| {
                let adapter_type = adapter_types
                    .get(asset.adapter.as_str())
                    .copied()
                    .unwrap_or("");
                let contracts =
                    contracts_for(asset, adapter_type, manifest_map.get(adapter_type).copied());
                DeviceDescriptor {
                    asset_id: asset.id.clone(),
                    name: asset.name.clone(),
                    kind: asset.kind,
                    role: role_for_kind(asset.kind).to_string(),
                    adapter: asset.adapter.clone(),
                    adapter_type: adapter_type.to_string(),
                    primary: is_primary(config, asset),
                    writable: !contracts.is_empty(),
                    phase: asset.phase,
                    priority: asset.priority,
                    capabilities: asset.capabilities.clone(),
                    contracts,
                }
            })
            .collect();
        Self { descriptors }
    }

    pub fn all(&self) -> &[DeviceDescriptor] {
        &self.descriptors
    }

    pub fn get(&self, asset_id: &str) -> Option<&DeviceDescriptor> {
        self.descriptors
            .iter()
            .find(|descriptor| descriptor.asset_id == asset_id)
    }

    pub fn as_list(&self) -> Vec<Value> {
        self.descriptors
            .iter()
            .map(DeviceDescriptor::as_dict)
            .collect()
    }
}

fn is_primary(config: &HemsConfig, asset: &AssetConfig) -> bool {
    match asset.kind {
        AssetKind::Battery => asset.id == config.battery.asset_id,
        AssetKind::EvCharger => asset.id == config.ev.asset_id,
        AssetKind::HeatPump => asset.id == config.heat_pump.asset_id,
        _ => false,
    }
}

fn contracts_for(
    asset: &AssetConfig,
    adapter_type: &str,
    manifest: Option<&Value>,
) -> Vec<ActionContract> {
    if let Some(commands) = manifest
        .and_then(|manifest| manifest.get("commands"))
        .and_then(Value::as_array)
        .filter(|commands| !commands.is_empty())
    {
        let mut explicit: Vec<ActionContract> = Vec::new();
        for command in commands {
            let Some(action) = command
                .get("action")
                .and_then(Value::as_str)
                .and_then(action_from_str)
            else {
                continue;
            };
            if let Some(capability) = action_capability(action) {
                if !asset.capabilities.contains(&capability) {
                    continue;
                }
            }
            explicit.push(ActionContract {
                action,
                modes: command
                    .get("modes")
                    .and_then(Value::as_array)
                    .map(|modes| {
                        modes
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
                readback: command
                    .get("readback")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                notes: command
                    .get("notes")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
        if !explicit.is_empty() {
            return explicit;
        }
    }
    let mut contracts: Vec<ActionContract> = Vec::new();
    for capability in &asset.capabilities {
        let Some(action) = capability_action(*capability) else {
            continue;
        };
        let mut modes: Vec<String> = Vec::new();
        let mut readback = false;
        if action == CommandAction::SetPower && asset.kind == AssetKind::Battery {
            modes = battery_control_modes(adapter_type);
            readback = true;
        } else if action == CommandAction::SetCurrent {
            readback = asset.capabilities.contains(&Capability::MeasurePhases);
        } else if action == CommandAction::Curtail {
            readback = asset.capabilities.contains(&Capability::MeasurePower);
        }
        contracts.push(ActionContract {
            action,
            modes,
            readback,
            notes: String::new(),
        });
    }
    // SET_ON_OFF is soms een dead-man/SG-Ready-pad zonder aparte capability.
    if asset.capabilities.contains(&Capability::SgReady)
        && !contracts
            .iter()
            .any(|contract| contract.action == CommandAction::SgReady)
    {
        contracts.push(ActionContract {
            action: CommandAction::SgReady,
            modes: Vec::new(),
            readback: false,
            notes: String::new(),
        });
    }
    contracts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config() -> HemsConfig {
        let mut config = HemsConfig::default();
        config.adapters = serde_json::from_value(json!([
            {"id": "hw", "type": "homewizard_p1", "enabled": true, "options": {}},
            {"id": "deye", "type": "deye", "enabled": true, "options": {}},
            {"id": "raedian", "type": "raedian", "enabled": true, "options": {}},
            {"id": "sim", "type": "simulator", "enabled": true, "options": {}}
        ]))
        .unwrap();
        config.assets = serde_json::from_value(json!([
            {"id": "grid", "name": "Netmeter", "kind": "grid_meter", "adapter": "hw", "capabilities": ["measure_power", "measure_energy", "measure_phases"]},
            {"id": "battery", "name": "Accu", "kind": "battery", "adapter": "deye", "capabilities": ["read_soc", "set_power", "measure_power"], "priority": 60},
            {"id": "ev", "name": "Laadpaal", "kind": "ev_charger", "adapter": "raedian", "capabilities": ["set_current", "set_on_off", "set_phase_mode", "measure_power", "measure_phases"]},
            {"id": "heat_pump", "name": "Warmtepomp", "kind": "heat_pump", "adapter": "sim", "capabilities": ["set_on_off", "measure_power"]},
            {"id": "pv", "name": "Zonnepanelen", "kind": "pv_inverter", "adapter": "sim", "capabilities": ["measure_power", "curtail"]},
            {"id": "plug", "name": "Stekker", "kind": "smart_plug", "adapter": "sim", "capabilities": ["set_on_off"]}
        ]))
        .unwrap();
        config.battery.asset_id = "battery".to_string();
        config.ev.asset_id = "ev".to_string();
        config.heat_pump.asset_id = "heat_pump".to_string();
        config
    }

    fn manifests() -> Vec<Value> {
        vec![
            json!({"id": "deye", "commands": [
                {"action": "set_power", "modes": ["setpoint", "hold", "self_consumption"], "readback": true, "notes": ""}
            ]}),
            json!({"id": "raedian", "commands": [
                {"action": "set_current", "modes": [], "readback": true, "notes": ""},
                {"action": "set_on_off", "modes": [], "readback": false, "notes": ""},
                {"action": "set_phase_mode", "modes": ["1", "3"], "readback": false, "notes": ""}
            ]}),
            json!({"id": "sim"}),
            json!({"id": "homewizard_p1"}),
        ]
    }

    #[test]
    fn registry_derives_roles_primary_and_contracts() {
        let registry = DeviceRegistry::new(&config(), &manifests());
        assert_eq!(registry.all().len(), 6);
        assert_eq!(registry.as_list().len(), 6);
        let battery = registry.get("battery").expect("battery");
        assert_eq!(battery.role, "battery");
        assert!(battery.primary);
        assert!(battery.writable);
        assert_eq!(battery.adapter_type, "deye");
        assert_eq!(battery.priority, 60);
        assert_eq!(battery.contracts.len(), 1);
        assert_eq!(battery.contracts[0].action, CommandAction::SetPower);
        assert_eq!(
            battery.contracts[0].modes,
            vec!["setpoint", "hold", "self_consumption"]
        );
        assert!(battery.contracts[0].readback);
        assert!(battery.contracts[0].notes.is_empty());

        let ev = registry.get("ev").expect("ev");
        assert_eq!(ev.role, "ev_charger");
        assert!(ev.primary);
        let actions: Vec<&str> = ev.contracts.iter().map(|c| c.action.as_str()).collect();
        assert_eq!(actions, vec!["set_current", "set_on_off", "set_phase_mode"]);
        assert!(ev.contracts[0].readback);
        assert_eq!(ev.contracts[2].modes, vec!["1", "3"]);

        let grid = registry.get("grid").expect("grid");
        assert_eq!(grid.role, "grid_meter");
        assert!(!grid.primary);
        assert!(!grid.writable);
        assert!(grid.contracts.is_empty());

        let hp = registry.get("heat_pump").expect("heat_pump");
        assert!(hp.primary);
        assert_eq!(hp.contracts.len(), 1);
        assert_eq!(hp.contracts[0].action, CommandAction::SetOnOff);
        assert!(!hp.contracts[0].readback);

        let pv = registry.get("pv").expect("pv");
        assert!(!pv.primary);
        assert_eq!(pv.contracts.len(), 1);
        assert_eq!(pv.contracts[0].action, CommandAction::Curtail);
        assert!(pv.contracts[0].readback);

        let plug = registry.get("plug").expect("plug");
        assert_eq!(plug.role, "smart_load");
        assert_eq!(plug.contracts[0].action, CommandAction::SetOnOff);

        let descriptor = ev.as_dict();
        assert_eq!(descriptor["asset_id"], json!("ev"));
        assert_eq!(descriptor["kind"], json!("ev_charger"));
        assert_eq!(descriptor["role"], json!("ev_charger"));
        assert_eq!(descriptor["primary"], json!(true));
        assert_eq!(
            descriptor["capabilities"],
            json!([
                "set_current",
                "set_on_off",
                "set_phase_mode",
                "measure_power",
                "measure_phases"
            ])
        );
    }

    #[test]
    fn fallback_contracts_use_capabilities_and_battery_modes() {
        let config = config();
        // Zonder manifesten valt de accu terug op de capability-tabel.
        let registry = DeviceRegistry::new(&config, &[]);
        let battery = registry.get("battery").expect("battery");
        assert_eq!(battery.adapter_type, "deye");
        assert_eq!(battery.contracts.len(), 1);
        assert_eq!(
            battery.contracts[0].modes,
            vec!["setpoint", "hold", "self_consumption"]
        );
        assert!(battery.contracts[0].readback);
        let ev = registry.get("ev").expect("ev");
        // De expliciete manifest-contracten vervallen; de volgorde is nu de
        // capability-volgorde van het asset.
        let actions: Vec<&str> = ev.contracts.iter().map(|c| c.action.as_str()).collect();
        assert_eq!(actions, vec!["set_current", "set_on_off", "set_phase_mode"]);
        assert!(ev.contracts[0].readback);
        assert!(!ev.contracts[1].readback);

        let mut marstek = config.clone();
        marstek.assets[1].adapter = "marstek".to_string();
        marstek.adapters.push(
            serde_json::from_value(json!({"id": "marstek", "type": "marstek", "enabled": true}))
                .unwrap(),
        );
        let registry = DeviceRegistry::new(&marstek, &[]);
        assert_eq!(
            registry.get("battery").unwrap().contracts[0].modes,
            vec!["setpoint", "hold"]
        );
        assert_eq!(
            battery_control_modes("solis"),
            vec!["setpoint", "self_consumption"]
        );
        assert_eq!(battery_control_modes("onbekend"), vec!["setpoint"]);
    }
}
