//! Plugin-manifesten en standaard-apparaten voor de setupwizard.
//!
//! Alleen plugins die daadwerkelijk in [`crate::registry::build_adapters`]
//! zijn geïmplementeerd worden hier aangeboden. Zo kan de wizard nooit een
//! adapter voorstellen die de runtime vervolgens stil laat vallen.

use hems_core::domain::{AssetConfig, AssetLimits, AssetKind, Capability};
use serde_json::{json, Map, Value};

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

fn raedian_manifest() -> Value {
    json!({
        "id": "raedian",
        "name": "RAEDIAN NEO/NEX laadpaal",
        "vendor": "RAEDIAN",
        "version": "1.0.0",
        "description": "RAEDIAN NEO/NEX AC-laadpaal via Modbus TCP of RTU-over-TCP (evcc-compatibel).",
        "kinds": ["ev_charger"],
        "categories": ["ev_charger"],
        "models": [
            {"id": "raedian-neo", "name": "RAEDIAN NEO", "model": "NEO AC Wallbox"},
            {"id": "raedian-nex", "name": "RAEDIAN NEX", "model": "NEX AC Wallbox"}
        ],
        "transports": [
            {"id": "tcpip", "label": "Modbus TCP (netwerk)", "default_port": 502},
            {"id": "rtu_tcp", "label": "Modbus RTU over TCP (RS485-gateway)", "default_port": 502}
        ],
        "capabilities": [
            "measure_power", "measure_energy", "measure_phases",
            "set_current", "set_on_off", "set_phase_mode"
        ],
        "commands": [
            {"action": "set_current", "modes": [], "readback": true, "notes": ""},
            {"action": "set_on_off", "modes": [], "readback": false, "notes": ""},
            {"action": "set_phase_mode", "modes": ["1", "3"], "readback": false, "notes": ""}
        ],
        "discovery": false,
        "setup": {},
        "docs_url": "https://docs.evcc.io/en/nightly/chargers/raedian-neo-ac-wallbox/",
        "built_in": true
    })
}

fn deye_manifest() -> Value {
    json!({
        "id": "deye",
        "name": "Deye hybride omvormers",
        "vendor": "Deye",
        "version": "1.0.0",
        "description": "Deye 3-fase LV/HV hybride omvormers via Solarman V5 of Modbus TCP. Leest identiteit en telemetrie; batterijbesturing via Remote Mode is opt-in.",
        "kinds": ["pv_inverter", "battery", "grid_meter"],
        "categories": ["hybrid_inverter"],
        "models": [
            {"id": "auto", "name": "Automatisch (Deye 3-fase LV/HV)", "model": "Deye 3-fase", "verified": true, "read_only": false, "description": "Leest device type, rated power, MPPT/fases en kiest het juiste familieprofiel."},
            {"id": "deye_3ph_lv", "name": "Deye 3-fase laagspanning (LV)", "model": "Deye 3-fase LV", "verified": true, "read_only": false, "description": "SUN-*-SG04LP3- en SG05LP3-familie (device type 0x0500)."},
            {"id": "deye_3ph_hv", "name": "Deye 3-fase hoogspanning (HV)", "model": "Deye 3-fase HV", "verified": false, "read_only": false, "description": "Device type 0x0600/0x0601. Experimenteel: nog niet op HV-hardware gevalideerd."}
        ],
        "transports": [
            {"id": "modbus_tcp", "label": "Modbus TCP (RS485-gateway, aanbevolen)", "default_port": 502},
            {"id": "solarman_v5", "label": "Solarman V5-dongle", "default_port": 8899}
        ],
        "capabilities": ["measure_power", "read_soc", "read_temperature", "set_power"],
        "commands": [
            {
                "action": "set_power",
                "modes": ["setpoint", "hold", "self_consumption"],
                "readback": true,
                "notes": ""
            }
        ],
        "discovery": false,
        "setup": {},
        "docs_url": "https://github.com/boronz/KD-Energy-Control/blob/main/docs/PLUGINS.md",
        "built_in": true
    })
}

/// Manifesten van alle geïmplementeerde plugins.
fn sg_ready_manifest() -> Value {
    json!({
        "id": "sg_ready",
        "name": "SG-Ready Heat Pump",
        "vendor": "Generic",
        "version": "1.0.0",
        "description": "SG-Ready-koppeling via twee relais (4 standen): blokkeren, normaal, boost en nood.",
        "kinds": ["heat_pump"],
        "categories": ["heat_pump"],
        "models": [],
        "transports": [],
        "capabilities": ["set_on_off", "sg_ready", "read_temperature"],
        "commands": [
            {"action": "set_on_off", "modes": [], "readback": false, "notes": ""},
            {"action": "sg_ready", "modes": ["1", "2", "3", "4"], "readback": false, "notes": ""}
        ],
        "discovery": false,
        "setup": {
            "mode": "discover",
            "skip_model": true,
            "fields": [
                {
                    "key": "url",
                    "type": "text",
                    "label": "Home Assistant-URL",
                    "required": true,
                    "placeholder": "http://homeassistant.local:8123",
                    "help": "De SG-Ready-adapter schakelt twee relais via Home Assistant. Gebruik https://… voor een reverse proxy."
                },
                {
                    "key": "token",
                    "type": "password",
                    "label": "Langlevend toegangstoken",
                    "required": true,
                    "help": "Profiel → Beveiliging → Langlevende toegangstokens → Token aanmaken."
                },
                {
                    "key": "relay_1",
                    "type": "text",
                    "label": "Entiteit relais 1",
                    "required": true,
                    "placeholder": "switch.sg_ready_1",
                    "help": "Schakelaar-entiteit van het eerste potential-vrije relais."
                },
                {
                    "key": "relay_2",
                    "type": "text",
                    "label": "Entiteit relais 2",
                    "required": true,
                    "placeholder": "switch.sg_ready_2",
                    "help": "Schakelaar-entiteit van het tweede potential-vrije relais."
                }
            ],
            "action": {"id": "discover", "label": "Relais controleren"},
            "selection": {"source": "devices", "key": "device_id", "label": "SG-Ready-relais"}
        },
        "option_schema": {
            "url": {"type": "string", "required": true},
            "token": {"type": "string", "secret": true},
            "entities": {"type": "object", "description": "relay_1 en relay_2 (entiteit-ID's)"},
            "services": {"type": "object", "description": "Optionele service-mapping per relais"},
            "mode_relays": {"type": "object", "description": "Optionele waarheidstabel per stand"}
        },
        "built_in": true
    })
}

fn modbus_manifest() -> Value {
    json!({
        "id": "modbus",
        "name": "Modbus Battery/Inverter",
        "vendor": "Generic",
        "version": "1.0.0",
        "description": "Modbus TCP voor batterijen en PV-omvormers (SunSpec of generiek) met configureerbare lees- en schrijfregisters.",
        "kinds": ["battery", "pv_inverter"],
        "categories": ["battery", "pv_inverter"],
        "models": [],
        "transports": [
            {"id": "tcp", "label": "Modbus TCP", "default_port": 502}
        ],
        "capabilities": ["measure_power", "measure_energy", "read_soc", "set_power", "curtail"],
        "commands": [
            {"action": "set_power", "modes": ["setpoint"], "readback": true, "notes": ""},
            {"action": "curtail", "modes": [], "readback": false, "notes": ""}
        ],
        "discovery": false,
        "setup": {
            "fields": [
                {"key": "host", "type": "text", "label": "Host", "required": true, "placeholder": "192.168.1.50"},
                {"key": "port", "type": "number", "label": "Poort", "default": 502},
                {"key": "unit_id", "type": "number", "label": "Unit ID", "default": 1},
                {"key": "register_map", "type": "text", "label": "Registermap", "default": "generic", "help": "generic of sunspec"},
                {"key": "read_points", "type": "text", "label": "Leesregisters (JSON)", "help": "Lijst met {name, address, data_type, scale, kind, asset_id}-objecten"},
                {"key": "write_points", "type": "text", "label": "Schrijfregisters (JSON)", "help": "Lijst met {name, address, data_type, scale, kind, asset_id}-objecten"},
                {"key": "asset_kind", "type": "text", "label": "Apparaattype", "default": "battery", "help": "battery of pv_inverter"}
            ]
        },
        "option_schema": {
            "host": {"type": "string", "required": true},
            "port": {"type": "integer", "default": 502},
            "unit_id": {"type": "integer", "default": 1},
            "register_map": {"type": "string", "enum": ["generic", "sunspec"]},
            "read_points": {"type": "array"},
            "write_points": {"type": "array"},
            "sunspec": {"type": "object"},
            "write_throttle_s": {"type": "number", "default": 30},
            "write_hysteresis": {"type": "number", "default": 25},
            "max_writes_per_hour": {"type": "integer", "default": 120}
        },
        "built_in": true
    })
}

fn zigbee2mqtt_manifest() -> Value {
    json!({
        "id": "zigbee2mqtt",
        "name": "Zigbee2MQTT",
        "vendor": "Zigbee2MQTT",
        "version": "1.0.0",
        "description": "Slimme stekkers, schakelaars en energiemeters via Zigbee2MQTT. Leest state/power/energy en kan schakelaars aan- en uitzetten.",
        "kinds": ["smart_plug"],
        "categories": ["smart_plug"],
        "models": [
            {"id": "zigbee2mqtt", "label": "Zigbee2MQTT-apparaat"}
        ],
        "transports": [
            {"id": "mqtt", "label": "MQTT-broker", "default_port": 1883}
        ],
        "capabilities": ["measure_power", "measure_energy", "set_on_off"],
        "commands": [
            {"action": "set_on_off", "modes": [], "readback": false, "notes": ""}
        ],
        "discovery": false,
        "setup": {"skip_model": true},
        "docs_url": "https://github.com/boronz/KD-Energy-Control/blob/main/docs/PLUGINS.md",
        "option_schema": {
            "host": {"type": "string", "label": "MQTT-host", "required": true},
            "port": {"type": "integer", "label": "MQTT-poort", "default": 1883},
            "username": {"type": "string", "label": "MQTT-gebruiker"},
            "password": {"type": "string", "label": "MQTT-wachtwoord", "secret": true},
            "tls": {"type": "boolean", "label": "TLS", "default": false},
            "tls_insecure": {"type": "boolean", "label": "TLS niet valideren", "default": false},
            "base_topic": {"type": "string", "label": "Zigbee2MQTT-basis-topic", "default": "zigbee2mqtt"},
            "friendly_name": {"type": "string", "label": "Zigbee2MQTT friendly name", "required": true},
            "role": {"type": "string", "label": "Rol", "enum": ["plug", "switch", "meter"], "default": "plug"},
            "state_field": {"type": "string", "label": "State-veld", "default": "state"},
            "power_field": {"type": "string", "label": "Vermogensveld", "default": "power"},
            "energy_field": {"type": "string", "label": "Energieveld", "default": "energy"},
            "voltage_field": {"type": "string", "label": "Spanningsveld", "default": "voltage"},
            "current_field": {"type": "string", "label": "Stroomveld", "default": "current"},
            "stale_after_s": {"type": "number", "label": "Verouderd na (s)", "default": 300}
        },
        "built_in": true
    })
}

fn weheat_manifest() -> Value {
    json!({
        "id": "weheat",
        "name": "Weheat",
        "vendor": "Weheat (via Home Assistant)",
        "version": "1.0.0",
        "description": "Weheat Blackbird, Sparrow en Flint via de officiële Home Assistant-integratie. Alleen lezen: vermogen, COP, temperaturen en energie.",
        "kinds": ["heat_pump"],
        "categories": ["heat_pump"],
        "models": [],
        "capabilities": ["measure_power", "measure_energy", "read_temperature"],
        "discovery": false,
        "setup": {
            "mode": "discover",
            "skip_model": true,
            "fields": [
                {
                    "key": "url",
                    "type": "text",
                    "label": "Home Assistant-URL",
                    "required": true,
                    "placeholder": "http://homeassistant.local:8123",
                    "help": "Weheat werkt alleen via Home Assistant. Zonder poort probeert de app 8123 en 80. Gebruik https://… voor een reverse proxy."
                },
                {
                    "key": "token",
                    "type": "password",
                    "label": "Langlevend toegangstoken",
                    "required": true,
                    "help": "Profiel → Beveiliging → Langlevende toegangstokens → Token aanmaken."
                }
            ],
            "action": {"id": "discover", "label": "Weheat-apparaten ophalen"},
            "selection": {"source": "devices", "key": "device_id", "label": "Kies je warmtepomp"}
        },
        "option_schema": {
            "url": {"type": "string", "required": true},
            "token": {"type": "string", "secret": true},
            "entities": {"type": "object", "description": "Automatisch gevulde entiteitsmapping"}
        },
        "docs_url": "https://github.com/boronz/KD-Energy-Control/blob/main/docs/PLUGINS.md",
        "built_in": true
    })
}

fn homeassistant_manifest() -> Value {
    json!({
        "id": "homeassistant",
        "name": "Home Assistant (universeel)",
        "vendor": "Home Assistant",
        "version": "0.1.0",
        "description": "Eén HA-verbinding voor meerdere assets. Elke asset heeft een eigen entitymapping; fase 2 van de HA-consolidatie.",
        "kinds": ["smart_plug", "grid_meter", "ev_charger", "heat_pump"],
        "categories": ["smart_plug", "grid_meter", "ev_charger", "heat_pump"],
        "models": [
            {"id": "homeassistant", "label": "Home Assistant-apparaat"}
        ],
        "transports": [
            {"id": "ha", "label": "Home Assistant REST", "default_port": 8123}
        ],
        "capabilities": ["measure_power", "measure_energy", "read_soc", "set_on_off"],
        "discovery": false,
        "setup": {
            "skip_model": true,
            "mode": "discover",
            "fields": [
                {"key": "url", "type": "text", "label": "Home Assistant-URL", "required": true},
                {"key": "token", "type": "password", "label": "Langlevend token", "required": true}
            ],
            "action": {"id": "discover", "label": "Apparaten ophalen"},
            "selection": {"source": "devices", "key": "device_id", "label": "Kies het apparaat"}
        },
        "built_in": true
    })
}

fn ha_bridge_manifest() -> Value {
    json!({
        "id": "ha_bridge",
        "name": "Home Assistant Bridge",
        "vendor": "Home Assistant",
        "version": "1.0.0",
        "description": "Leest integraties en entiteiten uit Home Assistant. Kies bijvoorbeeld Weheat en de warmtepompvelden worden automatisch herkend.",
        "kinds": ["grid_meter", "pv_inverter", "battery", "ev_charger", "heat_pump", "smart_plug"],
        "categories": [],
        "models": [],
        "capabilities": ["measure_power", "measure_energy", "read_soc", "read_temperature"],
        "discovery": false,
        "setup": {
            "mode": "discover",
            "skip_model": true,
            "fields": [
                {
                    "key": "url",
                    "type": "text",
                    "label": "Home Assistant-URL",
                    "required": true,
                    "placeholder": "http://homeassistant.local:8123",
                    "help": "Zonder poort probeert de bridge 8123 en 80. Gebruik https://… voor een reverse proxy."
                },
                {
                    "key": "token",
                    "type": "password",
                    "label": "Langlevend toegangstoken",
                    "required": true,
                    "help": "Profiel → Beveiliging → Langlevende toegangstokens → Token aanmaken."
                }
            ],
            "action": {"id": "discover", "label": "Integraties ophalen"},
            "selection": {"source": "devices", "key": "device_id", "label": "Kies de integratie"}
        },
        "option_schema": {
            "url": {"type": "string", "required": true},
            "token": {"type": "string", "secret": true},
            "entities": {"type": "object", "description": "Automatisch gevulde entiteitsmapping"}
        },
        "docs_url": "https://github.com/boronz/KD-Energy-Control/blob/main/docs/PLUGINS.md",
        "built_in": true
    })
}

fn ha_entity_manifest() -> Value {
    json!({
        "id": "ha_entity",
        "name": "Home Assistant entiteit",
        "vendor": "Home Assistant",
        "version": "1.0.0",
        "description": "Kies een Home Assistant-apparaat en map zelf het vermogen, de energiemeting en de schakelaar. Werkt met Zigbee2MQTT, Shelly, Tasmota en andere HA-integraties.",
        "kinds": ["smart_plug"],
        "categories": [],
        "models": [
            {"id": "ha_entity", "label": "Home Assistant-apparaat"}
        ],
        "transports": [
            {"id": "ha", "label": "Home Assistant REST", "default_port": 8123}
        ],
        "capabilities": ["measure_power", "measure_energy", "set_on_off"],
        "discovery": false,
        "setup": {
            "skip_model": true,
            "mode": "discover",
            "fields": [
                {"key": "url", "type": "text", "label": "Home Assistant-URL", "required": true, "placeholder": "http://homeassistant.local:8123"},
                {"key": "token", "type": "password", "label": "Langlevend toegangstoken", "required": true}
            ],
            "action": {"id": "discover", "label": "Apparaten ophalen"},
            "selection": {"source": "devices", "key": "device_id", "label": "Kies het apparaat"}
        },
        "option_schema": {
            "url": {"type": "string", "required": true},
            "token": {"type": "string", "secret": true},
            "entities": {"type": "object", "description": "Stekker-entiteitsmapping"}
        },
        "built_in": true
    })
}

pub fn plugin_manifests() -> Vec<Value> {
    vec![
        homewizard_manifest(),
        simulator_manifest(),
        raedian_manifest(),
        deye_manifest(),
        sg_ready_manifest(),
        modbus_manifest(),
        zigbee2mqtt_manifest(),
        weheat_manifest(),
        homeassistant_manifest(),
        ha_bridge_manifest(),
        ha_entity_manifest(),
    ]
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

fn raedian_assets() -> Vec<AssetConfig> {
    vec![define_asset(
        "ev_charger",
        "RAEDIAN laadpaal",
        AssetKind::EvCharger,
        vec![
            Capability::MeasurePower,
            Capability::MeasureEnergy,
            Capability::MeasurePhases,
            Capability::SetCurrent,
            Capability::SetOnOff,
            Capability::SetPhaseMode,
        ],
        AssetLimits {
            phases: 3,
            min_current_a: Some(6.0),
            max_current_a: Some(16.0),
            max_power_w: Some(11040.0),
            voltage_v: 230.0,
            ..Default::default()
        },
        "RAEDIAN",
        "NEO/NEX AC Wallbox",
    )]
}

fn deye_assets() -> Vec<AssetConfig> {
    vec![
        define_asset(
            "pv",
            "Deye PV",
            AssetKind::PvInverter,
            vec![Capability::MeasurePower],
            AssetLimits {
                phases: 3,
                voltage_v: 230.0,
                ..Default::default()
            },
            "Deye",
            "",
        ),
        define_asset(
            "battery",
            "Deye batterij",
            AssetKind::Battery,
            vec![
                Capability::MeasurePower,
                Capability::ReadSoc,
                Capability::ReadTemperature,
            ],
            AssetLimits {
                capacity_kwh: Some(10.0),
                max_charge_w: Some(5000.0),
                max_discharge_w: Some(5000.0),
                min_soc_pct: 10.0,
                max_soc_pct: 100.0,
                phases: 1,
                voltage_v: 230.0,
                ..Default::default()
            },
            "Deye",
            "",
        ),
    ]
}

/// Standaard-assets die de wizard voorstelt voordat de adapter bestaat
/// (`adapter` is nog leeg; de server vult die bij het opslaan).
fn sg_ready_assets() -> Vec<AssetConfig> {
    vec![serde_json::from_value(json!({
        "id": "heat_pump",
        "name": "SG-Ready warmtepomp",
        "kind": "heat_pump",
        "adapter": "",
        "capabilities": ["set_on_off", "sg_ready", "read_temperature"],
        "limits": {"phases": 1, "voltage_v": 230.0, "efficiency": 1.0},
        "priority": 50,
        "brand": "",
        "model": ""
    }))
    .expect("SG-Ready-asset is geldig")]
}

fn modbus_assets() -> Vec<AssetConfig> {
    vec![serde_json::from_value(json!({
        "id": "battery",
        "name": "Modbus-accu",
        "kind": "battery",
        "adapter": "",
        "capabilities": ["measure_power", "measure_energy", "read_soc", "set_power"],
        "limits": {"max_charge_w": 5000.0, "max_discharge_w": 5000.0},
        "priority": 50,
        "brand": "",
        "model": ""
    }))
    .expect("Modbus-asset is geldig")]
}

fn zigbee2mqtt_assets() -> Vec<AssetConfig> {
    vec![serde_json::from_value(json!({
        "id": "plug",
        "name": "Zigbee2MQTT stekker",
        "kind": "smart_plug",
        "adapter": "",
        "capabilities": ["measure_power", "measure_energy", "set_on_off"],
        "limits": {"phases": 1, "max_current_a": 16.0, "max_power_w": 3680.0, "voltage_v": 230.0},
        "priority": 50,
        "brand": "Zigbee2MQTT",
        "model": "",
        "options": {
            "friendly_name": "",
            "state_field": "state",
            "power_field": "power",
            "energy_field": "energy",
            "voltage_field": "voltage",
            "current_field": "current"
        }
    }))
    .expect("Zigbee2MQTT-asset is geldig")]
}

fn weheat_assets(metadata: &Map<String, Value>) -> Vec<AssetConfig> {
    let text = |key: &str| -> Option<String> {
        metadata
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let name = text("device_name").unwrap_or_else(|| "Weheat warmtepomp".to_string());
    let brand = text("manufacturer").unwrap_or_else(|| "Weheat".to_string());
    let model = text("model").unwrap_or_default();
    let entities = metadata.get("entities").cloned().unwrap_or_else(|| json!({}));
    let services = metadata.get("services").cloned().unwrap_or_else(|| json!({}));
    vec![serde_json::from_value(json!({
        "id": "heat_pump",
        "name": name,
        "kind": "heat_pump",
        "adapter": "",
        "capabilities": ["measure_power", "measure_energy", "read_temperature"],
        "limits": {"phases": 1},
        "brand": brand,
        "model": model,
        "options": {"entities": entities, "services": services}
    }))
    .expect("Weheat-asset is geldig")]
}

fn homeassistant_capabilities(kind: AssetKind) -> Vec<Capability> {
    match kind {
        AssetKind::SmartPlug => vec![
            Capability::MeasurePower,
            Capability::MeasureEnergy,
            Capability::SetOnOff,
        ],
        AssetKind::GridMeter => vec![Capability::MeasurePower, Capability::MeasureEnergy],
        AssetKind::EvCharger => vec![
            Capability::MeasurePower,
            Capability::ReadSoc,
            Capability::SetOnOff,
        ],
        AssetKind::HeatPump => vec![
            Capability::MeasurePower,
            Capability::MeasureEnergy,
            Capability::ReadTemperature,
        ],
        _ => Vec::new(),
    }
}

fn homeassistant_assets(metadata: &Map<String, Value>) -> Vec<AssetConfig> {
    let kind = crate::ha_mapping::kind_for(
        metadata.get("asset_kind").and_then(Value::as_str),
        &[],
    );
    let name = metadata
        .get("device_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Home Assistant")
        .to_string();
    let entities = metadata.get("entities").cloned().unwrap_or_else(|| json!({}));
    let services = metadata.get("services").cloned().unwrap_or_else(|| json!({}));
    // Python gaf elk HA-asset fase 1, ook een netmeter. Een HA-netmeter is in
    // de praktijk een P1-meter voor het hele huis (3-fase); gebruik dat als
    // veilige standaard.
    let phases = if kind == AssetKind::GridMeter { 3 } else { 1 };
    vec![serde_json::from_value(json!({
        "id": "ha_1",
        "name": name,
        "kind": kind,
        "adapter": "",
        "capabilities": homeassistant_capabilities(kind),
        "limits": {"phases": phases, "max_power_w": 3680.0},
        "brand": "Home Assistant",
        "model": "",
        "options": {"entities": entities, "services": services}
    }))
    .expect("Home Assistant-asset is geldig")]
}

fn ha_bridge_assets(metadata: &Map<String, Value>) -> Vec<AssetConfig> {
    let text = |key: &str| -> Option<String> {
        metadata
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let name = text("device_name").unwrap_or_else(|| "Home Assistant warmtepomp".to_string());
    let brand = text("manufacturer").unwrap_or_default();
    let model = text("model").unwrap_or_default();
    let entities = metadata.get("entities").cloned().unwrap_or_else(|| json!({}));
    let services = metadata.get("services").cloned().unwrap_or_else(|| json!({}));
    vec![serde_json::from_value(json!({
        "id": "heat_pump",
        "name": name,
        "kind": "heat_pump",
        "adapter": "",
        "capabilities": ["measure_power", "measure_energy", "read_temperature"],
        "limits": {"phases": 1},
        "brand": brand,
        "model": model,
        "options": {"entities": entities, "services": services}
    }))
    .expect("HA-bridge-asset is geldig")]
}

fn ha_entity_assets(metadata: &Map<String, Value>) -> Vec<AssetConfig> {
    let text = |key: &str| -> Option<String> {
        metadata
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let name = text("device_name").unwrap_or_else(|| "Home Assistant stekker".to_string());
    let brand = text("manufacturer").unwrap_or_else(|| "Home Assistant".to_string());
    let model = text("model").unwrap_or_default();
    let entities = metadata.get("entities").cloned().unwrap_or_else(|| json!({}));
    let services = metadata.get("services").cloned().unwrap_or_else(|| json!({}));
    vec![serde_json::from_value(json!({
        "id": "plug",
        "name": name,
        "kind": "smart_plug",
        "adapter": "",
        "capabilities": ["measure_power", "measure_energy", "set_on_off"],
        "limits": {"phases": 1, "max_current_a": 16.0, "max_power_w": 3680.0},
        "brand": brand,
        "model": model,
        "options": {"entities": entities, "services": services}
    }))
    .expect("HA-entiteitasset is geldig")]
}

/// Assets voor een plugin, met de metadata uit de setup (friendly name,
/// apparaatnaam, mapping) waar de plugin die gebruikt.
pub fn assets_for_plugin(plugin_id: &str, metadata: &Map<String, Value>) -> Vec<AssetConfig> {
    match plugin_id {
        "weheat" => weheat_assets(metadata),
        "homeassistant" => homeassistant_assets(metadata),
        "ha_bridge" => ha_bridge_assets(metadata),
        "ha_entity" => ha_entity_assets(metadata),
        _ => default_assets(plugin_id),
    }
}

pub fn default_assets(plugin_id: &str) -> Vec<AssetConfig> {
    match plugin_id {
        "homewizard_p1" => vec![p1_grid_asset()],
        "simulator" => simulator_assets(),
        "raedian" => raedian_assets(),
        "deye" => deye_assets(),
        "sg_ready" => sg_ready_assets(),
        "modbus" => modbus_assets(),
        "zigbee2mqtt" => zigbee2mqtt_assets(),
        "weheat" => weheat_assets(&Map::new()),
        "homeassistant" => homeassistant_assets(&Map::new()),
        "ha_bridge" => ha_bridge_assets(&Map::new()),
        "ha_entity" => ha_entity_assets(&Map::new()),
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
        assert!(ids.contains(&"smart_plug"));
    }

    #[test]
    fn battery_button_query_includes_homewizard_and_simulator() {
        let payload = plugins_payload(Some("battery,hybrid_inverter"));
        let plugins = payload["plugins"].as_array().unwrap();
        let ids: Vec<&str> = plugins.iter().filter_map(|p| p["id"].as_str()).collect();
        assert!(ids.contains(&"simulator"));
        assert!(ids.contains(&"deye"));
        let payload = plugins_payload(Some("grid_meter"));
        let plugins = payload["plugins"].as_array().unwrap();
        let ids: Vec<&str> = plugins.iter().filter_map(|p| p["id"].as_str()).collect();
        assert!(ids.contains(&"homewizard_p1"));
        assert!(ids.contains(&"simulator"));
        assert!(ids.contains(&"deye"));
        let payload = plugins_payload(Some("ev_charger"));
        let plugins = payload["plugins"].as_array().unwrap();
        let ids: Vec<&str> = plugins.iter().filter_map(|p| p["id"].as_str()).collect();
        assert!(ids.contains(&"raedian"));
        assert!(ids.contains(&"simulator"));
    }

    #[test]
    fn unknown_plugin_has_no_manifest_and_no_assets() {
        assert!(plugin_for("dsmr_p1").is_none());
        assert!(default_assets("dsmr_p1").is_empty());
        assert_eq!(default_assets("homewizard_p1").len(), 1);
        assert_eq!(default_assets("simulator").len(), 5);
        assert_eq!(default_assets("raedian").len(), 1);
        assert_eq!(default_assets("deye").len(), 2);
        assert_eq!(default_assets("sg_ready").len(), 1);
        assert_eq!(default_assets("modbus").len(), 1);
        assert_eq!(default_assets("zigbee2mqtt").len(), 1);
        assert_eq!(default_assets("weheat").len(), 1);
        assert_eq!(default_assets("homeassistant").len(), 1);
        assert_eq!(default_assets("ha_bridge").len(), 1);
        assert_eq!(default_assets("ha_entity").len(), 1);
    }

    #[test]
    fn manifests_expose_explicit_command_contracts() {
        let manifests = plugin_manifests();
        let manifest = |id: &str| {
            manifests
                .iter()
                .find(|item| item["id"] == id)
                .cloned()
                .unwrap_or(Value::Null)
        };
        let raedian = manifest("raedian");
        let commands = raedian["commands"].as_array().expect("raedian commands");
        assert_eq!(commands.len(), 3);
        assert_eq!(commands[0]["action"], "set_current");
        assert_eq!(commands[0]["readback"], true);
        assert_eq!(commands[1]["action"], "set_on_off");
        assert_eq!(commands[2]["action"], "set_phase_mode");
        assert_eq!(commands[2]["modes"], json!(["1", "3"]));

        let deye = manifest("deye");
        let commands = deye["commands"].as_array().expect("deye commands");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0]["action"], "set_power");
        assert_eq!(
            commands[0]["modes"],
            json!(["setpoint", "hold", "self_consumption"])
        );
        assert_eq!(commands[0]["readback"], true);

        let sg_ready = manifest("sg_ready");
        let commands = sg_ready["commands"].as_array().expect("sg_ready commands");
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["action"], "set_on_off");
        assert_eq!(commands[1]["action"], "sg_ready");
        // De Python-manifest noemde per abuis de standen 0..3; de adapter
        // accepteert alleen 1..4 (blokkeren/normaal/boost/nood).
        assert_eq!(commands[1]["modes"], json!(["1", "2", "3", "4"]));
        assert_eq!(default_assets("sg_ready")[0].kind, AssetKind::HeatPump);

        let modbus = manifest("modbus");
        let commands = modbus["commands"].as_array().expect("modbus commands");
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["action"], "set_power");
        assert_eq!(commands[0]["modes"], json!(["setpoint"]));
        assert_eq!(commands[0]["readback"], true);
        assert_eq!(commands[1]["action"], "curtail");
        assert_eq!(default_assets("modbus")[0].kind, AssetKind::Battery);

        let zigbee = manifest("zigbee2mqtt");
        assert_eq!(zigbee["setup"]["skip_model"], true);
        assert_eq!(zigbee["categories"], json!(["smart_plug"]));
        assert_eq!(zigbee["kinds"], json!(["smart_plug"]));
        let commands = zigbee["commands"].as_array().expect("zigbee commands");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0]["action"], "set_on_off");
        assert_eq!(commands[0]["modes"], json!([]));
        let plug = &default_assets("zigbee2mqtt")[0];
        assert_eq!(plug.kind, AssetKind::SmartPlug);
        assert_eq!(plug.id, "plug");
        assert!(plug.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(plug.limits.phases, 1);
        assert_eq!(plug.brand, "Zigbee2MQTT");

        // Simulator en HomeWizard hebben geen expliciete contracten; die
        // worden uit de capabilities afgeleid.
        assert!(manifest("simulator").get("commands").is_none());
        assert!(manifest("homewizard_p1").get("commands").is_none());
    }

    #[test]
    fn weheat_and_homeassistant_manifests_and_assets() {
        let manifests = plugin_manifests();
        let manifest = |id: &str| {
            manifests
                .iter()
                .find(|item| item["id"] == id)
                .cloned()
                .unwrap_or(Value::Null)
        };
        let weheat = manifest("weheat");
        assert_eq!(weheat["setup"]["mode"], json!("discover"));
        assert_eq!(weheat["setup"]["skip_model"], json!(true));
        assert_eq!(weheat["categories"], json!(["heat_pump"]));
        assert_eq!(
            weheat["capabilities"],
            json!(["measure_power", "measure_energy", "read_temperature"])
        );
        assert!(weheat.get("commands").is_none());
        let fields = weheat["setup"]["fields"].as_array().unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0]["key"], json!("url"));
        assert_eq!(fields[1]["key"], json!("token"));

        let homeassistant = manifest("homeassistant");
        assert_eq!(homeassistant["setup"]["mode"], json!("discover"));
        assert_eq!(homeassistant["setup"]["skip_model"], json!(true));
        assert_eq!(
            homeassistant["kinds"],
            json!(["smart_plug", "grid_meter", "ev_charger", "heat_pump"])
        );
        let categories = categories_payload();
        let ids: Vec<&str> = categories["categories"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|category| category["id"].as_str())
            .collect();
        assert!(ids.contains(&"heat_pump"));
        assert!(ids.contains(&"smart_plug"));
        let payload = plugins_payload(Some("heat_pump"));
        let plugins = payload["plugins"].as_array().unwrap();
        let ids: Vec<&str> = plugins.iter().filter_map(|p| p["id"].as_str()).collect();
        assert!(ids.contains(&"weheat"));
        assert!(ids.contains(&"homeassistant"));

        // Weheat-asset volgt de ontdekte apparaatmetadata.
        let metadata: Map<String, Value> = serde_json::from_value(json!({
            "device_name": "Warmtepomp",
            "manufacturer": "Weheat",
            "model": "Blackbird",
            "integration": "weheat",
            "entities": {"hp_power_in": "sensor.weheat_power", "hp_cop": "sensor.weheat_cop"},
            "services": {}
        }))
        .unwrap();
        let assets = assets_for_plugin("weheat", &metadata);
        assert_eq!(assets.len(), 1);
        let pump = &assets[0];
        assert_eq!(pump.id, "heat_pump");
        assert_eq!(pump.name, "Warmtepomp");
        assert_eq!(pump.kind, AssetKind::HeatPump);
        assert_eq!(pump.brand, "Weheat");
        assert_eq!(pump.model, "Blackbird");
        assert_eq!(pump.limits.phases, 1);
        assert!(pump.capabilities.contains(&Capability::MeasurePower));
        assert!(pump.capabilities.contains(&Capability::ReadTemperature));
        assert!(!pump.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(
            pump.options["entities"]["hp_power_in"],
            json!("sensor.weheat_power")
        );

        // Zonder metadata: standaardnamen.
        let defaults = assets_for_plugin("weheat", &Map::new());
        assert_eq!(defaults[0].name, "Weheat warmtepomp");
        assert_eq!(defaults[0].brand, "Weheat");

        // Universele HA-assets per rol/type.
        let plug_metadata: Map<String, Value> = serde_json::from_value(json!({
            "asset_kind": "smart_plug",
            "device_name": "Wasmachine plug",
            "manufacturer": "Shelly",
            "model": "Plus Plug S",
            "entities": {"plug_power": "sensor.shelly_power"},
            "services": {"plug_turn_on": {"domain": "switch", "service": "turn_on", "entity_id": "switch.shelly_relay"}}
        }))
        .unwrap();
        let assets = assets_for_plugin("homeassistant", &plug_metadata);
        assert_eq!(assets.len(), 1);
        let plug = &assets[0];
        assert_eq!(plug.id, "ha_1");
        assert_eq!(plug.name, "Wasmachine plug");
        assert_eq!(plug.kind, AssetKind::SmartPlug);
        assert_eq!(plug.brand, "Home Assistant");
        assert_eq!(plug.limits.phases, 1);
        assert!(plug.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(plug.options["entities"]["plug_power"], json!("sensor.shelly_power"));
        assert_eq!(
            plug.options["services"]["plug_turn_on"]["entity_id"],
            json!("switch.shelly_relay")
        );

        for (asset_kind, expected_kind, switchable) in [
            ("grid_meter", AssetKind::GridMeter, false),
            ("ev_charger", AssetKind::EvCharger, true),
            ("heat_pump", AssetKind::HeatPump, false),
        ] {
            let metadata: Map<String, Value> = serde_json::from_value(json!({
                "asset_kind": asset_kind,
                "device_name": "Apparaat",
                "entities": {}
            }))
            .unwrap();
            let assets = assets_for_plugin("homeassistant", &metadata);
            assert_eq!(assets[0].kind, expected_kind);
            assert_eq!(
                assets[0].limits.phases,
                if expected_kind == AssetKind::GridMeter { 3 } else { 1 },
                "{asset_kind}"
            );
            assert_eq!(
                assets[0].capabilities.contains(&Capability::SetOnOff),
                switchable,
                "{asset_kind}"
            );
        }
        // Onbekend/leeg assettype valt terug op slimme stekker.
        let fallback = assets_for_plugin("homeassistant", &Map::new());
        assert_eq!(fallback[0].kind, AssetKind::SmartPlug);
        assert_eq!(fallback[0].name, "Home Assistant");
    }

    #[test]
    fn legacy_ha_bridge_and_ha_entity_manifests_and_assets() {
        let manifests = plugin_manifests();
        let manifest = |id: &str| {
            manifests
                .iter()
                .find(|item| item["id"] == id)
                .cloned()
                .unwrap_or(Value::Null)
        };
        let bridge = manifest("ha_bridge");
        assert_eq!(bridge["name"], json!("Home Assistant Bridge"));
        assert_eq!(bridge["setup"]["mode"], json!("discover"));
        // Kleine UX-fix: Python liet hier een lege modelstap zien.
        assert_eq!(bridge["setup"]["skip_model"], json!(true));
        assert_eq!(bridge["categories"], json!([]));
        assert_eq!(
            bridge["kinds"],
            json!(["grid_meter", "pv_inverter", "battery", "ev_charger", "heat_pump", "smart_plug"])
        );
        assert_eq!(bridge["setup"]["selection"]["label"], json!("Kies de integratie"));

        let entity = manifest("ha_entity");
        assert_eq!(entity["name"], json!("Home Assistant entiteit"));
        assert_eq!(entity["setup"]["mode"], json!("discover"));
        assert_eq!(entity["setup"]["skip_model"], json!(true));
        assert_eq!(entity["kinds"], json!(["smart_plug"]));
        assert_eq!(entity["categories"], json!([]));
        assert_eq!(entity["transports"][0]["default_port"], json!(8123));
        assert_eq!(
            entity["setup"]["selection"]["label"],
            json!("Kies het apparaat")
        );

        // Beide legacy-plugins verschijnen via hun kinds in de wizard.
        let heat = plugins_payload(Some("heat_pump"));
        let ids: Vec<&str> = heat["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|plugin| plugin["id"].as_str())
            .collect();
        assert!(ids.contains(&"ha_bridge"));
        let plugs = plugins_payload(Some("smart_plug"));
        let ids: Vec<&str> = plugs["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|plugin| plugin["id"].as_str())
            .collect();
        assert!(ids.contains(&"ha_bridge"));
        assert!(ids.contains(&"ha_entity"));

        // ha_bridge-asset volgt de ontdekte metadata; entities gaan mee zodat
        // de universele adapter ze direct kan lezen.
        let metadata: Map<String, Value> = serde_json::from_value(json!({
            "device_name": "Warmtepomp",
            "manufacturer": "Weheat",
            "model": "Blackbird",
            "integration": "weheat",
            "entities": {"hp_power_in": "sensor.weheat_power", "hp_cop": "sensor.weheat_cop"}
        }))
        .unwrap();
        let assets = assets_for_plugin("ha_bridge", &metadata);
        assert_eq!(assets.len(), 1);
        let pump = &assets[0];
        assert_eq!(pump.id, "heat_pump");
        assert_eq!(pump.name, "Warmtepomp");
        assert_eq!(pump.kind, AssetKind::HeatPump);
        assert_eq!(pump.brand, "Weheat");
        assert_eq!(pump.model, "Blackbird");
        assert_eq!(pump.limits.phases, 1);
        assert_eq!(
            pump.capabilities,
            vec![
                Capability::MeasurePower,
                Capability::MeasureEnergy,
                Capability::ReadTemperature
            ]
        );
        assert_eq!(
            pump.options["entities"]["hp_power_in"],
            json!("sensor.weheat_power")
        );
        let defaults = assets_for_plugin("ha_bridge", &Map::new());
        assert_eq!(defaults[0].name, "Home Assistant warmtepomp");
        assert_eq!(defaults[0].brand, "");

        // ha_entity-asset is een slimme stekker met dezelfde naam- en
        // mappingmetadata als Python.
        let metadata: Map<String, Value> = serde_json::from_value(json!({
            "device_name": "Wasmachine",
            "manufacturer": "Shelly",
            "model": "Plus Plug S",
            "entities": {
                "plug_power": "sensor.shelly_power",
                "plug_energy": "sensor.shelly_energy",
                "plug_switch": "switch.shelly_relay"
            },
            "services": {"plug_turn_on": {"domain": "switch", "service": "turn_on", "entity_id": "switch.shelly_relay"}}
        }))
        .unwrap();
        let assets = assets_for_plugin("ha_entity", &metadata);
        assert_eq!(assets.len(), 1);
        let plug = &assets[0];
        assert_eq!(plug.id, "plug");
        assert_eq!(plug.name, "Wasmachine");
        assert_eq!(plug.kind, AssetKind::SmartPlug);
        assert_eq!(plug.brand, "Shelly");
        assert_eq!(plug.model, "Plus Plug S");
        assert_eq!(plug.limits.phases, 1);
        assert_eq!(plug.limits.max_current_a, Some(16.0));
        assert_eq!(plug.limits.max_power_w, Some(3680.0));
        assert!(plug.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(
            plug.options["entities"]["plug_power"],
            json!("sensor.shelly_power")
        );
        assert_eq!(
            plug.options["services"]["plug_turn_on"]["entity_id"],
            json!("switch.shelly_relay")
        );
        let defaults = assets_for_plugin("ha_entity", &Map::new());
        assert_eq!(defaults[0].name, "Home Assistant stekker");
        assert_eq!(defaults[0].brand, "Home Assistant");
    }
}
