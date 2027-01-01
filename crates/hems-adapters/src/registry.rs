//! Plugin-registry: bouwt adapters uit de configuratie.
//!
//! Rust-equivalent van `hems/plugins/registry.py`. Elke adapter staat in
//! `plugins/<type>.rs`; een onbekend type wordt gelogd en overgeslagen.

use crate::base::Adapter;
use hems_core::config::HemsConfig;
use hems_core::domain::AssetConfig;
use hems_core::timeutil::tz_or;
use std::sync::Arc;

pub fn assets_for(config: &HemsConfig, adapter_id: &str) -> Vec<AssetConfig> {
    config
        .assets
        .iter()
        .filter(|a| a.adapter == adapter_id && a.enabled)
        .cloned()
        .collect()
}

/// Beschikbare plugintypen (voor de UI/meta).
pub fn known_plugin_types() -> Vec<&'static str> {
    vec![
        "homewizard_p1",
        "simulator",
        "raedian",
        "deye",
        "sg_ready",
        "modbus",
        "zigbee2mqtt",
        "weheat",
        "homeassistant",
        "ha_bridge",
        "ha_entity",
    ]
}

pub fn build_adapters(config: &HemsConfig) -> Vec<Arc<dyn Adapter>> {
    let tz = tz_or(&config.site.timezone);
    let mut adapters: Vec<Arc<dyn Adapter>> = Vec::new();
    for adapter_config in &config.adapters {
        if !adapter_config.enabled {
            continue;
        }
        let assets = assets_for(config, &adapter_config.id);
        let adapter: Option<Arc<dyn Adapter>> = match adapter_config.adapter_type.as_str() {
            "homewizard_p1" => Some(Arc::new(crate::plugins::homewizard_p1::build(
                adapter_config,
                assets,
                tz,
            ))),
            "simulator" => Some(Arc::new(crate::plugins::simulator::build(
                adapter_config,
                assets,
                tz,
            ))),
            "raedian" => Some(Arc::new(crate::plugins::raedian::build(
                adapter_config,
                assets,
                tz,
            ))),
            "deye" => Some(Arc::new(crate::plugins::deye::build(
                adapter_config,
                assets,
                tz,
            ))),
            "sg_ready" => Some(Arc::new(crate::plugins::sg_ready::build(
                adapter_config,
                assets,
                tz,
            ))),
            "modbus" => Some(Arc::new(crate::plugins::modbus::build(
                adapter_config,
                assets,
                tz,
            ))),
            "zigbee2mqtt" => Some(Arc::new(crate::plugins::zigbee2mqtt::build(
                adapter_config,
                assets,
                tz,
            ))),
            "homeassistant" | "weheat" | "ha_bridge" | "ha_entity" => {
                Some(Arc::new(crate::plugins::homeassistant::build(
                    adapter_config,
                    assets,
                    tz,
                )))
            }
            other => {
                tracing::warn!(
                    "Onbekend plugintype {other:?} voor adapter {} (fase 2 volgt)",
                    adapter_config.id
                );
                None
            }
        };
        if let Some(adapter) = adapter {
            adapters.push(adapter);
        }
    }
    adapters
}
