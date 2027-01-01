//! Kaartcatalogus voor taken.
//!
//! Rust-port van `hems/core/tasks/cards.py`. De catalogus is de enige plek
//! waar taalkaarten worden gedefinieerd; de data (labels, argumenten,
//! opties, beschikbaarheid) staat in `cards.json` en is 1-op-1 geëxtraheerd
//! uit de Python-versie.

use crate::domain::{AssetConfig, AssetKind};
use crate::tasks::models::{CardKind, Port, Task, TaskCard, TaskKind};
use chrono::{DateTime, Duration, NaiveDate, TimeZone};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;

const CARDS_JSON: &str = include_str!("cards.json");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardOption {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardArg {
    pub name: String,
    pub label: String,
    #[serde(rename = "type")]
    pub arg_type: String,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub default: Value,
    #[serde(default)]
    pub options: Vec<CardOption>,
    #[serde(default = "default_true")]
    pub required: bool,
    #[serde(default)]
    pub help: String,
    #[serde(default)]
    pub asset_kinds: Vec<String>,
    #[serde(default)]
    pub capability: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardSpec {
    #[serde(rename = "type")]
    pub card_type: String,
    pub kind: CardKind,
    #[serde(default)]
    pub effect: Option<String>,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub args: Vec<CardArg>,
    #[serde(default)]
    pub task_kinds: Vec<TaskKind>,
    #[serde(default)]
    pub requires_asset: Option<AssetKind>,
    #[serde(default)]
    pub requires_capability: Option<String>,
    #[serde(default)]
    pub supports_for: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskCapabilities {
    pub ev: bool,
    pub battery: bool,
    pub heat_pump: bool,
    pub plan: bool,
    pub prices: bool,
    pub heat_pump_control: bool,
}

impl Default for TaskCapabilities {
    fn default() -> Self {
        Self {
            ev: false,
            battery: false,
            heat_pump: false,
            plan: true,
            prices: true,
            heat_pump_control: false,
        }
    }
}

/// Port van `task_capabilities` (evaluator.py): welke onderdelen van de
/// installatie beschikbaar zijn voor taken.
pub fn task_capabilities(
    assets: &[AssetConfig],
    ev: bool,
    battery: bool,
    heat_pump: bool,
    heat_pump_control: bool,
) -> TaskCapabilities {
    let has = |kind: AssetKind| assets.iter().any(|asset| asset.enabled && asset.kind == kind);
    TaskCapabilities {
        ev: ev || has(AssetKind::EvCharger),
        battery: battery || has(AssetKind::Battery),
        heat_pump: heat_pump || has(AssetKind::HeatPump),
        plan: true,
        prices: true,
        heat_pump_control: heat_pump_control
            || assets.iter().any(|asset| {
                asset.enabled
                    && asset.kind == AssetKind::HeatPump
                    && asset
                        .capabilities
                        .iter()
                        .any(|cap| cap.as_str() == "set_on_off")
            }),
    }
}

pub fn catalog() -> &'static Vec<CardSpec> {
    static CATALOG: OnceLock<Vec<CardSpec>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(CARDS_JSON).expect("kaartcatalogus is geldige JSON")
    })
}

pub fn get_card(card_type: &str) -> Option<&'static CardSpec> {
    catalog()
        .iter()
        .find(|spec| spec.card_type == card_type)
}

/// Port van `_node_role`: rol van een kaart, afgeleid van het kaarttype.
pub fn node_role(card_type: &str) -> &'static str {
    match get_card(card_type).map(|spec| spec.kind) {
        Some(CardKind::Trigger) => "trigger",
        Some(CardKind::Condition) => "condition",
        Some(CardKind::Action) => "action",
        None => "unknown",
    }
}

/// Port van `is_available`: is deze kaart zinvol voor de installatie?
pub fn is_available(spec: &CardSpec, capabilities: &TaskCapabilities) -> bool {
    if spec.card_type == "hp_set_on" {
        return capabilities.heat_pump_control;
    }
    match spec.requires_asset {
        None => true,
        Some(AssetKind::EvCharger) => capabilities.ev,
        Some(AssetKind::Battery) => capabilities.battery,
        Some(AssetKind::HeatPump) => capabilities.heat_pump,
        Some(_) => true,
    }
}

/// Port van `catalog_payload`: serialiseer de catalogus voor de UI, inclusief
/// beschikbaarheid en passende apparaten.
pub fn catalog_payload(
    capabilities: &TaskCapabilities,
    assets: &[AssetConfig],
) -> Vec<Value> {
    let mut payload: Vec<Value> = catalog()
        .iter()
        .map(|spec| {
            let mut item = serde_json::to_value(spec).unwrap_or(Value::Null);
            if let Some(object) = item.as_object_mut() {
                object.insert("available".to_string(), json!(is_available(spec, capabilities)));
                let matching: Vec<Value> = assets
                    .iter()
                    .filter(|asset| match spec.requires_asset {
                        None => true,
                        Some(required) => asset.kind == required,
                    })
                    .map(|asset| {
                        json!({
                            "id": asset.id,
                            "name": asset.name,
                            "kind": asset.kind.as_str(),
                        })
                    })
                    .collect();
                object.insert("assets".to_string(), Value::Array(matching));
            }
            item
        })
        .collect();
    payload.sort_by(|a, b| {
        let kind_a = a["kind"].as_str().unwrap_or("");
        let kind_b = b["kind"].as_str().unwrap_or("");
        kind_a.cmp(kind_b).then_with(|| {
            a["label"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["label"].as_str().unwrap_or("").to_lowercase())
        })
    });
    payload
}

fn fmt_g(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn check_asset(arg: &CardArg, asset_id: &str, assets: &[AssetConfig]) -> Option<String> {
    let Some(asset) = assets.iter().find(|asset| asset.id == asset_id) else {
        return Some(format!("onbekend apparaat '{asset_id}'"));
    };
    if !arg.asset_kinds.is_empty()
        && !arg
            .asset_kinds
            .iter()
            .any(|kind| kind == asset.kind.as_str())
    {
        return Some(format!(
            "{asset_id} is geen geschikt apparaat (nodig: {})",
            arg.asset_kinds.join(", ")
        ));
    }
    if let Some(capability) = &arg.capability {
        if !asset
            .capabilities
            .iter()
            .any(|cap| cap.as_str() == capability.as_str())
        {
            return Some(format!("{asset_id} ondersteunt {capability} niet"));
        }
    }
    None
}

fn value_as_python_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => {
            if *flag {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

fn validate_value(
    label: &str,
    arg: &CardArg,
    value: &Value,
    assets: &[AssetConfig],
) -> Vec<String> {
    let prefix = format!("{label}: {}", arg.label);
    match arg.arg_type.as_str() {
        "number" | "integer" => {
            let Some(number) = value.as_f64() else {
                return vec![format!("{prefix} moet een getal zijn")];
            };
            if value.is_boolean() {
                return vec![format!("{prefix} moet een getal zijn")];
            }
            if arg.arg_type == "integer" && number != number.trunc() {
                return vec![format!("{prefix} moet een heel getal zijn")];
            }
            if let Some(min) = arg.min {
                if number < min {
                    return vec![format!("{prefix} moet minimaal {} zijn", fmt_g(min))];
                }
            }
            if let Some(max) = arg.max {
                if number > max {
                    return vec![format!("{prefix} mag maximaal {} zijn", fmt_g(max))];
                }
            }
            Vec::new()
        }
        "boolean" => {
            if value.is_boolean() {
                Vec::new()
            } else {
                vec![format!("{prefix} moet ja/nee zijn")]
            }
        }
        "enum" => {
            let candidate = value_as_python_string(value);
            if arg.options.iter().any(|option| option.value == candidate) {
                Vec::new()
            } else {
                vec![format!("{prefix} heeft een ongeldige waarde")]
            }
        }
        "asset" => {
            let Some(asset_id) = value.as_str() else {
                return vec![format!("{prefix} moet een apparaat-id zijn")];
            };
            match check_asset(arg, asset_id, assets) {
                Some(error) => vec![format!("{prefix}: {error}")],
                None => Vec::new(),
            }
        }
        "time" => {
            let valid = value
                .as_str()
                .map(|text| parse_task_time(text).is_ok())
                .unwrap_or(false);
            if valid {
                Vec::new()
            } else {
                vec![format!("{prefix} moet een tijd zijn als HH:MM")]
            }
        }
        "weekdays" => {
            let Some(days) = value.as_array() else {
                return vec![format!("{prefix} moet minimaal één dag bevatten")];
            };
            if days.is_empty() {
                return vec![format!("{prefix} moet minimaal één dag bevatten")];
            }
            const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
            for day in days {
                let name = day.as_str().unwrap_or("");
                if !WEEKDAYS.contains(&name) {
                    // Python noemt hier alleen de kaartnaam (zonder arg-label).
                    return vec![format!("{label}: ongeldige dag '{name}'")];
                }
            }
            Vec::new()
        }
        "text" => {
            let Some(text) = value.as_str() else {
                return vec![format!("{prefix} moet tekst zijn")];
            };
            if text.chars().count() > 200 {
                return vec![format!("{prefix} mag maximaal 200 tekens bevatten")];
            }
            if arg.required && text.trim().is_empty() {
                return vec![format!("{prefix} mag niet leeg zijn")];
            }
            Vec::new()
        }
        other => vec![format!("{label}: onbekend veldtype {other}")],
    }
}

/// Port van `validate_card`: valideer één kaart tegen de catalogus en de
/// geconfigureerde apparaten.
pub fn validate_card(
    card: &TaskCard,
    spec: &CardSpec,
    assets: &[AssetConfig],
    task_kind: TaskKind,
) -> Vec<String> {
    let mut errors = Vec::new();
    let type_repr = format!("'{}'", spec.card_type);
    if !spec.task_kinds.contains(&task_kind) {
        errors.push(format!(
            "kaart {type_repr} is niet beschikbaar in een {}-taak",
            task_kind.as_str()
        ));
    }
    if spec.kind != CardKind::Condition && card.for_s.is_some() {
        errors.push(format!("kaart {type_repr} ondersteunt geen minimale duur"));
    }
    if card.negate && spec.kind != CardKind::Condition {
        errors.push(format!("kaart {type_repr} kan niet omgekeerd worden"));
    }
    let known: Vec<&str> = spec.args.iter().map(|arg| arg.name.as_str()).collect();
    let mut unknown: Vec<&str> = card
        .args
        .keys()
        .map(|key| key.as_str())
        .filter(|key| !known.contains(key))
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        errors.push(format!(
            "onbekende instelling(en) voor {type_repr}: {}",
            unknown.join(", ")
        ));
    }
    for arg in &spec.args {
        match card.args.get(&arg.name) {
            None => {
                if arg.required && arg.default.is_null() {
                    errors.push(format!("{}: {} ontbreekt", spec.label, arg.label));
                }
            }
            Some(value) => errors.extend(validate_value(&spec.label, arg, value, assets)),
        }
    }
    errors
}

fn allowed_ports(kind: CardKind) -> &'static [Port] {
    match kind {
        CardKind::Condition => &[Port::True, Port::False, Port::Error],
        _ => &[Port::Next],
    }
}

/// Port van `validate_task`: valideer een volledige taak; geeft Nederlandse
/// foutmeldingen terug.
pub fn validate_task(task: &Task, assets: &[AssetConfig]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for node in &task.nodes {
        if seen.contains(&node.id.as_str()) {
            errors.push(format!("dubbel kaart-id '{}'", node.id));
        }
        seen.push(&node.id);
        let Some(spec) = get_card(&node.card_type) else {
            errors.push(format!("onbekend kaarttype '{}'", node.card_type));
            continue;
        };
        errors.extend(validate_card(&node.as_card(), spec, assets, task.kind));
    }

    let trigger = task.trigger_node();
    for node in &task.nodes {
        let Some(spec) = get_card(&node.card_type) else {
            continue;
        };
        if spec.kind == CardKind::Trigger
            && Some(node.id.as_str()) != trigger.map(|item| item.id.as_str())
        {
            errors.push(
                "een 'Als'-kaart kan alleen als start van een gebeurtenis worden gebruikt"
                    .to_string(),
            );
        }
        for edge in task.edges.iter().filter(|edge| edge.source == node.id) {
            if !allowed_ports(spec.kind).contains(&edge.port) {
                if spec.kind == CardKind::Action {
                    errors.push(format!("kaart '{}' hoort bij Dan", node.card_type));
                } else if spec.kind == CardKind::Condition {
                    errors.push(format!("kaart '{}' hoort bij En", node.card_type));
                } else {
                    errors.push(format!("kaart '{}' hoort bij Als", node.card_type));
                }
            }
        }
    }

    if task.kind == TaskKind::Event {
        match trigger {
            None => errors.push("een gebeurtenistaak heeft een 'Als'-kaart nodig".to_string()),
            Some(trigger) => {
                if let Some(spec) = get_card(&trigger.card_type) {
                    if spec.kind != CardKind::Trigger {
                        errors.push(
                            "de startkaart van een gebeurtenis moet een 'Als'-kaart zijn"
                                .to_string(),
                        );
                    }
                }
            }
        }
    } else if trigger.is_some() {
        errors.push("een beleidstaak gebruikt geen 'Als'-kaart".to_string());
    }
    errors
}

/// Port van `parse_task_time`: `HH:MM` → (uur, minuut).
pub fn parse_task_time(value: &str) -> anyhow::Result<(u32, u32)> {
    let bytes = value.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        anyhow::bail!("ongeldige tijd '{value}'");
    }
    let hour: u32 = value[0..2]
        .parse()
        .map_err(|_| anyhow::anyhow!("ongeldige tijd '{value}'"))?;
    let minute: u32 = value[3..5]
        .parse()
        .map_err(|_| anyhow::anyhow!("ongeldige tijd '{value}'"))?;
    if hour > 23 || minute > 59 {
        anyhow::bail!("ongeldige tijd '{value}'");
    }
    Ok((hour, minute))
}

/// Volgend lokaal moment voor HH:MM, vandaag of morgen.
pub fn next_occurrence(local_now: DateTime<Tz>, value: &str) -> anyhow::Result<DateTime<Tz>> {
    let (hour, minute) = parse_task_time(value)?;
    let tz = local_now.timezone();
    let today = local_now.date_naive();
    let make = |date: NaiveDate| -> DateTime<Tz> {
        let naive = date
            .and_hms_opt(hour, minute, 0)
            .expect("geldige lokale tijd");
        tz.from_local_datetime(&naive)
            .single()
            .or_else(|| tz.from_local_datetime(&naive).earliest())
            .expect("geldige lokale tijd")
    };
    let candidate = make(today);
    if candidate <= local_now {
        Ok(make(today + Duration::days(1)))
    } else {
        Ok(candidate)
    }
}
