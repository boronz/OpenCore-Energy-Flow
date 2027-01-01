//! Automatische mapping van Home Assistant-entiteiten.
//!
//! Rust-port van `hems/plugins/ha_bridge/mapping.py` en de mappinghulpjes uit
//! `hems/plugins/homeassistant/plugin.py` en `hems/plugins/ha_entity/plugin.py`:
//! warmtepompvelden op basis van Weheat-`translation_key`s en naamwoorden, en
//! eenvoudige vermogen/energie/schakelaar-mapping voor stekkers, meters, EV's
//! en warmtepompen.

use hems_core::domain::AssetKind;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// Weheat `translation_key` → bronsleutel voor de adapter (volgorde is belangrijk).
pub const TRANSLATION_KEYS: [(&str, &str); 21] = [
    ("hp_power_in", "power_input"),
    ("hp_power_out", "power_output"),
    ("hp_cop", "cop"),
    ("hp_water_in", "water_inlet_temperature"),
    ("hp_water_out", "water_outlet_temperature"),
    ("hp_water_house_in", "ch_inlet_temperature"),
    ("hp_air_in", "outside_temperature"),
    ("hp_air_out", "air_outlet_temperature"),
    ("hp_room", "thermostat_room_temperature"),
    ("hp_room_target", "thermostat_room_temperature_setpoint"),
    ("hp_thermostat_setpoint", "thermostat_water_setpoint"),
    ("hp_dhw_top", "dhw_top_temperature"),
    ("hp_dhw_bottom", "dhw_bottom_temperature"),
    ("hp_dhw_target", "dhw_target_temperature"),
    ("hp_rpm", "compressor_rpm"),
    ("hp_compressor", "compressor_percentage"),
    ("hp_ch_flow", "central_heating_flow_volume"),
    ("hp_dhw_flow", "dhw_flow_volume"),
    ("hp_state", "heat_pump_state"),
    ("hp_energy_electric", "electricity_used"),
    ("hp_energy_heat", "energy_output"),
];

/// Terugval wanneer `translation_key` ontbreekt (oudere HA-versie of andere integratie).
pub const NAME_KEYWORDS: [(&str, &[&str]); 21] = [
    (
        "hp_power_in",
        &["power_input", "input_power", "elektrisch_vermogen"],
    ),
    (
        "hp_power_out",
        &["power_output", "output_power", "warmtevermogen"],
    ),
    ("hp_cop", &["cop", "coefficient_of_performance"]),
    ("hp_water_in", &["water_inlet", "water_in", "retour"]),
    ("hp_water_out", &["water_outlet", "water_out", "aanvoer"]),
    (
        "hp_water_house_in",
        &["ch_inlet", "central_heating_inlet", "huis_in"],
    ),
    (
        "hp_air_in",
        &["outside_temperature", "outside_temp", "buiten"],
    ),
    ("hp_air_out", &["air_outlet", "air_out"]),
    ("hp_room", &["room_temperature", "kamer_temperatuur"]),
    (
        "hp_room_target",
        &["room_temperature_setpoint", "room_target", "kamer_setpoint"],
    ),
    (
        "hp_thermostat_setpoint",
        &["thermostat_water_setpoint", "water_setpoint", "cv_setpoint"],
    ),
    ("hp_dhw_top", &["dhw_top", "tapwater_boven"]),
    ("hp_dhw_bottom", &["dhw_bottom", "tapwater_onder"]),
    ("hp_dhw_target", &["dhw_target", "tapwater_setpoint"]),
    ("hp_rpm", &["compressor_rpm", "rpm"]),
    (
        "hp_compressor",
        &["compressor_percentage", "compressor_pct"],
    ),
    (
        "hp_ch_flow",
        &["central_heating_flow", "ch_flow", "cv_flow"],
    ),
    ("hp_dhw_flow", &["dhw_flow", "tapwater_flow"]),
    ("hp_state", &["heat_pump_state", "warmtepomp_status"]),
    (
        "hp_energy_electric",
        &["electricity_used", "elektriciteit_gebruikt"],
    ),
    ("hp_energy_heat", &["energy_output", "warmte_geproduceerd"]),
];

/// Sleutels die alleen op een exacte vertaalsleutel mogen matchen.
pub const EXACT_ONLY: [&str; 3] = ["hp_energy_electric", "hp_energy_heat", "hp_cop"];

fn normalize(value: &str) -> String {
    value.trim().to_lowercase().replace(['-', ' '], "_")
}

fn text(entity: &Value, key: &str) -> String {
    entity
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn entity_id(entity: &Value) -> String {
    entity
        .get("entity_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Map entiteiten op warmtepompsleutels; retourneer (mapping, niet-gemapt).
pub fn map_heat_pump(entities: &[Value]) -> (Map<String, Value>, Vec<Value>) {
    let mut mapping = Map::new();
    let mut used: HashSet<String> = HashSet::new();
    let mut by_translation: HashMap<String, &Value> = HashMap::new();
    for entity in entities {
        if let Some(key) = entity
            .get("translation_key")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
        {
            by_translation.insert(key.to_string(), entity);
        }
    }
    for (key, translation) in TRANSLATION_KEYS {
        if let Some(entity) = by_translation.get(translation) {
            let id = entity_id(entity);
            if !id.is_empty() && used.insert(id.clone()) {
                mapping.insert(key.to_string(), json!(id));
            }
        }
    }
    for (key, keywords) in NAME_KEYWORDS {
        if mapping.contains_key(key) {
            continue;
        }
        for entity in entities {
            let id = entity_id(entity);
            if id.is_empty() || used.contains(&id) {
                continue;
            }
            let slug_part = id.split('.').next_back().unwrap_or("");
            let slug = normalize(slug_part);
            let name = normalize(&text(entity, "name"));
            let haystack = format!("{slug} {name}");
            let matched = keywords
                .iter()
                .map(|keyword| normalize(keyword))
                .any(|word| {
                    if EXACT_ONLY.contains(&key) {
                        // Alleen een exacte slug of suffix, zodat
                        // "electricity_used_heating" niet als totaal telt.
                        slug == word || slug.ends_with(&format!("_{word}"))
                    } else {
                        haystack.contains(&word)
                    }
                });
            if matched {
                mapping.insert(key.to_string(), json!(id));
                used.insert(id);
                break;
            }
        }
    }
    let unmapped = entities
        .iter()
        .filter(|entity| !used.contains(&entity_id(entity)))
        .cloned()
        .collect();
    (mapping, unmapped)
}

fn state_number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn round(value: f64, decimals: i32) -> f64 {
    let factor = 10_f64.powi(decimals);
    (value * factor).round() / factor
}

/// Kleine numerieke samenvatting voor de preview in de wizard.
pub fn summary_values(entities: &[Value], mapping: &Map<String, Value>) -> Map<String, Value> {
    let by_entity: HashMap<String, &Value> = entities
        .iter()
        .filter_map(|entity| {
            let id = entity_id(entity);
            if id.is_empty() {
                None
            } else {
                Some((id, entity))
            }
        })
        .collect();
    let number = |key: &str| -> Option<f64> {
        let entity_id = mapping.get(key)?.as_str()?;
        let entity = by_entity.get(entity_id)?;
        state_number(entity.get("state"))
    };
    let mut values = Map::new();
    let power_in = number("hp_power_in");
    let power_out = number("hp_power_out");
    let cop = number("hp_cop");
    if let Some(value) = power_in {
        values.insert("Elektrisch vermogen (W)".into(), json!(round(value, 1)));
    }
    if let Some(value) = power_out {
        values.insert("Warmtevermogen (W)".into(), json!(round(value, 1)));
    }
    if let Some(value) = cop {
        values.insert("COP".into(), json!(round(value, 2)));
    }
    if let Some(value) = number("hp_water_out") {
        values.insert("Aanvoer (°C)".into(), json!(round(value, 1)));
    }
    if let Some(value) = number("hp_air_in") {
        values.insert("Buiten (°C)".into(), json!(round(value, 1)));
    }
    values
}

// ---------------------------------------------------------------------------
// Universele mapping (Home Assistant-plugin en HA-entiteit)
// ---------------------------------------------------------------------------

pub const POWER_HINTS: [&str; 4] = ["power", "vermogen", "watt", "stroom"];
pub const ENERGY_HINTS: [&str; 4] = ["energy", "energie", "kwh", "verbruik"];
pub const IMPORT_HINTS: [&str; 4] = ["import", "inkoop", "consumed", "verbruik"];
pub const EXPORT_HINTS: [&str; 4] = ["export", "teruglever", "returned", "delivered"];
pub const SOC_HINTS: [&str; 4] = ["soc", "battery", "accu", "laadniveau"];
pub const SWITCH_DOMAINS: [&str; 4] = ["switch", "light", "input_boolean", "fan"];

pub fn parse_kind(value: &str) -> Option<AssetKind> {
    match value {
        "grid_meter" => Some(AssetKind::GridMeter),
        "pv_inverter" => Some(AssetKind::PvInverter),
        "battery" => Some(AssetKind::Battery),
        "ev_charger" => Some(AssetKind::EvCharger),
        "heat_pump" => Some(AssetKind::HeatPump),
        "smart_plug" => Some(AssetKind::SmartPlug),
        _ => None,
    }
}

/// Assettype voor de universele HA-plugin; onbekend of leeg wordt slimme stekker.
pub fn kind_for(value: Option<&str>, _entities: &[Value]) -> AssetKind {
    value.and_then(parse_kind).unwrap_or(AssetKind::SmartPlug)
}

fn unit(entity: &Value) -> String {
    entity
        .get("unit")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

fn device_class(entity: &Value) -> &str {
    entity
        .get("device_class")
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub fn is_power(entity: &Value) -> bool {
    device_class(entity) == "power" || matches!(unit(entity).as_str(), "w" | "kw")
}

pub fn is_energy(entity: &Value) -> bool {
    device_class(entity) == "energy" || matches!(unit(entity).as_str(), "wh" | "kwh")
}

pub fn is_soc(entity: &Value) -> bool {
    device_class(entity) == "battery" || unit(entity) == "%"
}

/// Kies een meting op eenheid/device_class en Nederlandse of Engelse naam.
pub fn pick_measurement<F>(
    entities: &[Value],
    predicate: F,
    hints: &[&str],
    fallback: bool,
) -> String
where
    F: Fn(&Value) -> bool,
{
    let candidates: Vec<&Value> = entities.iter().filter(|entity| predicate(entity)).collect();
    if candidates.is_empty() {
        return String::new();
    }
    for hint in hints {
        for entity in &candidates {
            let label = format!("{} {}", text(entity, "name"), entity_id(entity)).to_lowercase();
            if label.contains(hint) {
                return entity_id(entity);
            }
        }
    }
    if !fallback {
        return String::new();
    }
    entity_id(candidates[0])
}

/// Eerste schakelaar-entiteit (switch/light/input_boolean/fan).
pub fn pick_switch(entities: &[Value]) -> String {
    for entity in entities {
        let id = entity_id(entity);
        let domain = id.split('.').next().unwrap_or("");
        if SWITCH_DOMAINS.contains(&domain) {
            return id;
        }
    }
    String::new()
}

/// Voorgestelde mapping voor de universele HA-plugin per assettype.
pub fn mapping_for(kind: AssetKind, entities: &[Value]) -> Map<String, Value> {
    let power = pick_measurement(entities, is_power, &POWER_HINTS, true);
    let energy = pick_measurement(entities, is_energy, &ENERGY_HINTS, true);
    let switch = pick_switch(entities);
    let mut mapping = Map::new();
    match kind {
        AssetKind::SmartPlug => {
            mapping.insert("plug_power".into(), json!(power));
            mapping.insert("plug_energy".into(), json!(energy));
            mapping.insert("plug_switch".into(), json!(switch));
        }
        AssetKind::EvCharger => {
            mapping.insert("ev_power".into(), json!(power));
            mapping.insert(
                "ev_soc".into(),
                json!(pick_measurement(entities, is_soc, &SOC_HINTS, true)),
            );
            mapping.insert("ev_connected".into(), json!(switch));
            mapping.insert("ev_switch".into(), json!(switch));
        }
        AssetKind::GridMeter => {
            let import = pick_measurement(entities, is_energy, &IMPORT_HINTS, true);
            mapping.insert("power".into(), json!(power));
            mapping.insert(
                "import_energy".into(),
                json!(if import.is_empty() { energy } else { import }),
            );
            mapping.insert(
                "export_energy".into(),
                json!(pick_measurement(entities, is_energy, &EXPORT_HINTS, false)),
            );
        }
        _ => {}
    }
    mapping
}

/// Voorgestelde mapping voor de HA-entiteitplugin (alleen slimme stekker).
pub fn suggest_mapping(entities: &[Value]) -> Map<String, Value> {
    let power = pick_measurement(
        entities,
        is_power,
        &["power", "vermogen", "watt", "current_power"],
        true,
    );
    let energy = pick_measurement(entities, is_energy, &ENERGY_HINTS, true);
    let mut switch = String::new();
    for hint in ["switch", "relay", "stekker", "plug"] {
        for entity in entities {
            if SWITCH_DOMAINS.contains(&entity_id(entity).split('.').next().unwrap_or("")) {
                let label =
                    format!("{} {}", text(entity, "name"), entity_id(entity)).to_lowercase();
                if label.contains(hint) {
                    switch = entity_id(entity);
                    break;
                }
            }
        }
        if !switch.is_empty() {
            break;
        }
    }
    if switch.is_empty() {
        switch = pick_switch(entities);
    }
    let mut mapping = Map::new();
    mapping.insert("plug_power".into(), json!(power));
    mapping.insert("plug_energy".into(), json!(energy));
    mapping.insert("plug_switch".into(), json!(switch));
    mapping
}

/// Schakelservices voor een stekker (plug_turn_on/plug_turn_off).
pub fn services_for(mapping: &Map<String, Value>) -> Map<String, Value> {
    let mut services = Map::new();
    let Some(switch) = mapping
        .get("plug_switch")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return services;
    };
    let domain = switch.split('.').next().unwrap_or("");
    services.insert(
        "plug_turn_on".into(),
        json!({"domain": domain, "service": "turn_on", "entity_id": switch}),
    );
    services.insert(
        "plug_turn_off".into(),
        json!({"domain": domain, "service": "turn_off", "entity_id": switch}),
    );
    services
}

/// Filter een JSON-object tot een mapping van niet-lege strings.
pub fn string_mapping(value: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(object) = value.and_then(Value::as_object) {
        for (key, item) in object {
            if let Some(text) = item.as_str() {
                if !text.trim().is_empty() {
                    out.insert(key.clone(), json!(text));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entity(id: &str, name: &str, translation: Option<&str>) -> Value {
        json!({
            "entity_id": id,
            "name": name,
            "translation_key": translation,
            "state": "1",
            "unit": "",
            "device_class": ""
        })
    }

    #[test]
    fn heat_pump_mapping_prefers_translation_keys() {
        let entities = vec![
            entity(
                "sensor.power_input",
                "Elektrisch vermogen",
                Some("power_input"),
            ),
            entity(
                "sensor.power_output",
                "Warmtevermogen",
                Some("power_output"),
            ),
            entity("sensor.cop", "COP", Some("cop")),
            entity(
                "sensor.water_out",
                "Aanvoer",
                Some("water_outlet_temperature"),
            ),
            entity("sensor.outside", "Buiten", Some("outside_temperature")),
            entity(
                "sensor.electricity_used",
                "Verbruik",
                Some("electricity_used"),
            ),
            entity("sensor.energy_output", "Warmte", Some("energy_output")),
            entity("sensor.state", "Status", Some("heat_pump_state")),
            entity("sensor.extra", "Overig", None),
        ];
        let (mapping, unmapped) = map_heat_pump(&entities);
        assert_eq!(mapping["hp_power_in"], json!("sensor.power_input"));
        assert_eq!(mapping["hp_power_out"], json!("sensor.power_output"));
        assert_eq!(mapping["hp_cop"], json!("sensor.cop"));
        assert_eq!(mapping["hp_water_out"], json!("sensor.water_out"));
        assert_eq!(mapping["hp_air_in"], json!("sensor.outside"));
        assert_eq!(
            mapping["hp_energy_electric"],
            json!("sensor.electricity_used")
        );
        assert_eq!(mapping["hp_energy_heat"], json!("sensor.energy_output"));
        assert_eq!(mapping["hp_state"], json!("sensor.state"));
        assert_eq!(unmapped.len(), 1);
        assert_eq!(unmapped[0]["entity_id"], json!("sensor.extra"));
    }

    #[test]
    fn heat_pump_mapping_falls_back_to_names_but_keeps_exact_only() {
        let entities = vec![
            entity("sensor.input_power", "Elektrisch vermogen", None),
            entity("sensor.power_output", "Warmtevermogen", None),
            entity("sensor.cop", "COP", None),
            entity(
                "sensor.electricity_used_heating",
                "Verbruik verwarming",
                None,
            ),
            entity("sensor.electricity_used", "Verbruik totaal", None),
            entity("sensor.water_outlet", "Aanvoer", None),
            entity("sensor.room_temperature", "Kamer", None),
            entity("sensor.water_outlet_temperature", "Aanvoer 2", None),
        ];
        let (mapping, _) = map_heat_pump(&entities);
        assert_eq!(mapping["hp_power_in"], json!("sensor.input_power"));
        assert_eq!(mapping["hp_power_out"], json!("sensor.power_output"));
        assert_eq!(mapping["hp_cop"], json!("sensor.cop"));
        // "electricity_used_heating" is geen totaal; de exacte match wint.
        assert_eq!(
            mapping["hp_energy_electric"],
            json!("sensor.electricity_used")
        );
        // Aanvoer matcht op water_out, de eerste passende entiteit.
        assert_eq!(mapping["hp_water_out"], json!("sensor.water_outlet"));
        assert_eq!(mapping["hp_room"], json!("sensor.room_temperature"));
    }

    #[test]
    fn summary_values_rounds_like_python() {
        let entities = vec![
            json!({"entity_id": "sensor.p", "name": "P", "state": "812.54", "translation_key": "power_input"}),
            json!({"entity_id": "sensor.q", "name": "Q", "state": "3200.0", "translation_key": "power_output"}),
            json!({"entity_id": "sensor.c", "name": "C", "state": "3.9375", "translation_key": "cop"}),
            json!({"entity_id": "sensor.w", "name": "W", "state": "34.56", "translation_key": "water_outlet_temperature"}),
            json!({"entity_id": "sensor.o", "name": "O", "state": "-2.34", "translation_key": "outside_temperature"}),
        ];
        let (mapping, _) = map_heat_pump(&entities);
        let values = summary_values(&entities, &mapping);
        assert_eq!(values["Elektrisch vermogen (W)"], json!(812.5));
        assert_eq!(values["Warmtevermogen (W)"], json!(3200.0));
        assert_eq!(values["COP"], json!(3.94));
        assert_eq!(values["Aanvoer (°C)"], json!(34.6));
        assert_eq!(values["Buiten (°C)"], json!(-2.3));
    }

    #[test]
    fn generic_mapping_uses_units_and_hints() {
        let entities = vec![
            json!({"entity_id": "sensor.quooker_vermogen", "name": "Quooker vermogen", "unit": "W", "device_class": "power"}),
            json!({"entity_id": "sensor.quooker_energie", "name": "Quooker energie", "unit": "kWh", "device_class": "energy"}),
            json!({"entity_id": "switch.quooker", "name": "Quooker", "unit": ""}),
        ];
        let mapping = mapping_for(AssetKind::SmartPlug, &entities);
        assert_eq!(mapping["plug_power"], json!("sensor.quooker_vermogen"));
        assert_eq!(mapping["plug_energy"], json!("sensor.quooker_energie"));
        assert_eq!(mapping["plug_switch"], json!("switch.quooker"));
        let services = services_for(&mapping);
        assert_eq!(services["plug_turn_on"]["domain"], json!("switch"));
        assert_eq!(services["plug_turn_on"]["service"], json!("turn_on"));
        assert_eq!(services["plug_turn_off"]["service"], json!("turn_off"));

        let grid = mapping_for(
            AssetKind::GridMeter,
            &[
                json!({"entity_id": "sensor.p1_power", "name": "P1 power", "unit": "W"}),
                json!({"entity_id": "sensor.p1_import", "name": "P1 import", "unit": "kWh"}),
                json!({"entity_id": "sensor.p1_export", "name": "P1 export", "unit": "kWh"}),
            ],
        );
        assert_eq!(grid["power"], json!("sensor.p1_power"));
        assert_eq!(grid["import_energy"], json!("sensor.p1_import"));
        assert_eq!(grid["export_energy"], json!("sensor.p1_export"));
    }

    #[test]
    fn string_mapping_drops_empty_values_and_unknown_kind_is_smart_plug() {
        let mapping = string_mapping(Some(
            &json!({"plug_power": "sensor.p", "plug_energy": "", "x": 5}),
        ));
        assert_eq!(mapping.len(), 1);
        assert_eq!(mapping["plug_power"], json!("sensor.p"));
        assert_eq!(kind_for(Some("onbekend"), &[]), AssetKind::SmartPlug);
        assert_eq!(kind_for(Some("heat_pump"), &[]), AssetKind::HeatPump);
    }
}
