//! Plugin-manifesten en standaard-apparaten voor de setupwizard.
//!
//! Alleen plugins die daadwerkelijk in [`crate::registry::build_adapters`]
//! zijn geïmplementeerd worden hier aangeboden. Zo kan de wizard nooit een
//! adapter voorstellen die de runtime vervolgens stil laat vallen.

use hems_core::domain::{AssetConfig, AssetLimits, AssetKind, Capability};
use serde_json::{json, Value};

/// Categorieën in de volgorde van de wizard.
pub const DEVICE_CATEGORIES: [(&str, &str); 7] = [
    ("grid_meter", "Netmeter"),
    ("pv_inverter", "PV-omvormer"),
    ("hybrid_inverter", "Hybride omvormer"),
    ("battery", "Batterij"),
    ("ev_charger", "EV-lader"),
    ("heat_pump", "Warmtepomp"),
    ("smart_plug", "Slimme stekker"),
];

fn homewizard_manifest() -> Value {
    json!({
        "id": "homewizard_p1",
        "name": "HomeWizard P1 Meter",
        "vendor": "HomeWizard",
        "version": "1.0.0",
        "description": "Wi-Fi P1-meter via de lokale HomeWizard API v1 (HTTP) of v2 (HTTPS + token).",
        "kinds": ["grid_meter"],
        "categories": ["grid_meter"],
        "models": [
            {"id": "homewizard-p1", "name": "HomeWizard P1 Meter", "model": "HWE-P1", "read_only": true}
        ],
        "transports": [
            {"id": "v2", "label": "API v2 (HTTPS + token)", "default_port": 443},
            {"id": "v1", "label": "API v1 (lokaal, geen token)", "default_port": 80}
        ],
        "capabilities": ["measure_power", "measure_energy", "measure_phases"],
        "discovery": false,
        "setup": {},
        "docs_url": "https://api-documentation.homewizard.com/docs/v2/measurement/",
        "built_in": true
    })
}

fn simulator_manifest() -> Value {
    json!({
        "id": "simulator",
        "name": "Simulator",
        "vendor": "KD Energy Control",
        "version": "1.0.0",
        "description": "Virtuele woning met netmeter, PV, accu, EV-laadpaal en warmtepomp voor demo en tests.",
        "kinds": ["grid_meter", "pv_inverter", "battery", "ev_charger", "heat_pump"],
        "categories": ["grid_meter", "pv_inverter", "battery", "ev_charger", "heat_pump"],
        "models": [
            {"id": "simulator", "name": "Simulator (virtuele woning)"}
        ],
        "transports": [],
        "capabilities": [
            "measure_power", "measure_energy", "measure_phases", "read_soc",
            "set_power", "set_current", "set_on_off", "curtail", "sg_ready"
        ],
        "discovery": false,
        "setup": {},
        "option_schema": {},
        "built_in": true
    })
}

/// Manifesten van alle geïmplementeerde plugins.
pub fn plugin_manifests() -> Vec<Value> {
    vec![homewizard_manifest(), simulator_manifest()]
}

fn string_list(manifest: &Value, key: &str) -> Vec<String> {
    manifest
        .get(key)
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Matcht een plugin op categorie(ën); zowel `categories` als `kinds` tellen,
/// zodat de simulator (die meerdere apparaattypen kan leveren) bij al die
/// categorieën verschijnt.
fn plugin_matches_category(manifest: &Value, category: &str) -> bool {
    string_list(manifest, "categories")
        .iter()
        .chain(string_list(manifest, "kinds").iter())
        .any(|item| item.eq_ignore_ascii_case(category))
}

pub fn plugin_for(plugin_id: &str) -> Option<Value> {
    plugin_manifests()
        .into_iter()
        .find(|manifest| manifest.get("id").and_then(|v| v.as_str()) == Some(plugin_id))
}

/// `/api/setup/plugins?category=...` — met een kommagescheiden categorielijst
/// (de knoppen in de UI sturen bijv. `battery,hybrid_inverter`).
pub fn plugins_payload(category_filter: Option<&str>) -> Value {
    let wanted: Vec<String> = category_filter
        .unwrap_or("")
        .split(',')
        .map(|part| part.trim().to_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    let plugins: Vec<Value> = plugin_manifests()
        .into_iter()
        .filter(|manifest| {
            wanted.is_empty() || wanted.iter().any(|category| plugin_matches_category(manifest, category))
        })
        .collect();
    json!({ "plugins": plugins })
}

/// `/api/setup/categories` — alleen categorieën waarvoor minstens één
/// geïmplementeerde plugin bestaat.
pub fn categories_payload() -> Value {
    let manifests = plugin_manifests();
    let categories: Vec<Value> = DEVICE_CATEGORIES
        .iter()
        .filter_map(|(id, label)| {
            let count = manifests
                .iter()
                .filter(|manifest| plugin_matches_category(manifest, id))
                .count();
            if count == 0 {
                None
            } else {
                Some(json!({"id": id, "label": label, "plugins": count}))
            }
        })
        .collect();
    json!({ "categories": categories })
}

fn define_asset(
    id: &str,
    name: &str,
    kind: AssetKind,
    capabilities: Vec<Capability>,
    limits: AssetLimits,
    brand: &str,
    model: &str,
) -> AssetConfig {
    AssetConfig {
        id: id.to_string(),
        name: name.to_string(),
        kind,
        adapter: String::new(),
        enabled: true,
        capabilities,
        limits,
        priority: 50,
        options: Default::default(),
        brand: brand.to_string(),
        model: model.to_string(),
        phase: None,
    }
}

fn p1_grid_asset() -> AssetConfig {
    define_asset(
        "grid",
        "HomeWizard P1",
        AssetKind::GridMeter,
        vec![
            Capability::MeasurePower,
            Capability::MeasureEnergy,
            Capability::MeasurePhases,
        ],
        AssetLimits {
            phases: 3,
            max_current_a: Some(25.0),
            voltage_v: 230.0,
            ..Default::default()
        },
        "HomeWizard",
        "P1 Meter",
    )
}

fn simulator_assets() -> Vec<AssetConfig> {
    vec![
        define_asset(
            "grid",
            "Netmeter (simulator)",
            AssetKind::GridMeter,
            vec![
                Capability::MeasurePower,
                Capability::MeasureEnergy,
                Capability::MeasurePhases,
            ],
            AssetLimits {
                phases: 3,
                max_current_a: Some(25.0),
                voltage_v: 230.0,
                ..Default::default()
            },
            "KD Energy Control",
            "Simulator",
        ),
        define_asset(
            "pv",
            "PV-installatie (simulator)",
            AssetKind::PvInverter,
            vec![
                Capability::MeasurePower,
                Capability::MeasureEnergy,
                Capability::Curtail,
            ],
            AssetLimits {
                phases: 3,
                max_power_w: Some(4000.0),
                voltage_v: 230.0,
                ..Default::default()
            },
            "KD Energy Control",
            "Simulator",
        ),
        define_asset(
            "battery",
            "Thuisbatterij (simulator)",
            AssetKind::Battery,
            vec![
                Capability::ReadSoc,
                Capability::SetPower,
                Capability::MeasurePower,
            ],
            AssetLimits {
                phases: 3,
                capacity_kwh: Some(10.0),
                max_charge_w: Some(5000.0),
                max_discharge_w: Some(5000.0),
                voltage_v: 230.0,
                ..Default::default()
            },
            "KD Energy Control",
            "Simulator",
        ),
        define_asset(
            "ev",
            "EV-laadpaal (simulator)",
            AssetKind::EvCharger,
            vec![
                Capability::SetCurrent,
                Capability::SetOnOff,
                Capability::MeasurePower,
            ],
            AssetLimits {
                phases: 3,
                max_current_a: Some(16.0),
                voltage_v: 230.0,
                ..Default::default()
            },
            "KD Energy Control",
            "Simulator",
        ),
        define_asset(
            "heat_pump",
            "Warmtepomp (simulator)",
            AssetKind::HeatPump,
            vec![
                Capability::SetOnOff,
                Capability::MeasurePower,
                Capability::SgReady,
            ],
            AssetLimits {
                phases: 3,
                max_power_w: Some(3000.0),
                min_power_w: Some(0.0),
                voltage_v: 230.0,
                ..Default::default()
            },
            "KD Energy Control",
            "Simulator",
        ),
    ]
}

/// Standaard-assets die de wizard voorstelt voordat de adapter bestaat
/// (`adapter` is nog leeg; de server vult die bij het opslaan).
pub fn default_assets(plugin_id: &str) -> Vec<AssetConfig> {
    match plugin_id {
        "homewizard_p1" => vec![p1_grid_asset()],
        "simulator" => simulator_assets(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_only_contain_implemented_plugins() {
        let payload = categories_payload();
        let categories = payload["categories"].as_array().unwrap();
        let ids: Vec<&str> = categories
            .iter()
            .filter_map(|c| c["id"].as_str())
            .collect();
        assert!(ids.contains(&"grid_meter"));
        assert!(ids.contains(&"battery"));
        assert!(ids.contains(&"ev_charger"));
        assert!(ids.contains(&"heat_pump"));
        assert!(!ids.contains(&"smart_plug"));
    }

    #[test]
    fn battery_button_query_includes_homewizard_and_simulator() {
        let payload = plugins_payload(Some("battery,hybrid_inverter"));
        let plugins = payload["plugins"].as_array().unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0]["id"], "simulator");
        let payload = plugins_payload(Some("grid_meter"));
        let plugins = payload["plugins"].as_array().unwrap();
        let ids: Vec<&str> = plugins.iter().filter_map(|p| p["id"].as_str()).collect();
        assert!(ids.contains(&"homewizard_p1"));
        assert!(ids.contains(&"simulator"));
    }

    #[test]
    fn unknown_plugin_has_no_manifest_and_no_assets() {
        assert!(plugin_for("deye").is_none());
        assert!(default_assets("deye").is_empty());
        assert_eq!(default_assets("homewizard_p1").len(), 1);
        assert_eq!(default_assets("simulator").len(), 5);
    }
}
