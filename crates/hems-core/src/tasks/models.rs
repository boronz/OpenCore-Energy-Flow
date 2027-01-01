//! Modellen voor door de gebruiker samengestelde taken.
//!
//! Rust-port van `hems/core/tasks/models.py`: een taak is een kleine
//! declaratieve regel die de gebruiker in de webinterface samenstelt uit
//! kaarten (`policy` = doorlopend beleid, `event` = eenmalige gebeurtenis).
//! De modellen zijn puur data; validatie en migratie van het oude
//! kolommenmodel (triggers/conditions/actions) zitten in `Task::parse`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    #[default]
    Policy,
    Event,
}

impl TaskKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskKind::Policy => "policy",
            TaskKind::Event => "event",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CardKind {
    Trigger,
    Condition,
    Action,
}

impl CardKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            CardKind::Trigger => "trigger",
            CardKind::Condition => "condition",
            CardKind::Action => "action",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CardEffect {
    Event,
    Sustained,
    Planner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Port {
    Next,
    True,
    False,
    Error,
}

impl Port {
    pub fn as_str(&self) -> &'static str {
        match self {
            Port::Next => "next",
            Port::True => "true",
            Port::False => "false",
            Port::Error => "error",
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_priority() -> i64 {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskCard {
    pub id: String,
    #[serde(rename = "type")]
    pub card_type: String,
    #[serde(default)]
    pub args: Map<String, Value>,
    #[serde(default)]
    pub for_s: Option<f64>,
    #[serde(default)]
    pub negate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskNode {
    pub id: String,
    #[serde(rename = "type")]
    pub card_type: String,
    #[serde(default)]
    pub args: Map<String, Value>,
    #[serde(default)]
    pub for_s: Option<f64>,
    #[serde(default)]
    pub negate: bool,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
}

impl TaskNode {
    pub fn as_card(&self) -> TaskCard {
        TaskCard {
            id: self.id.clone(),
            card_type: self.card_type.clone(),
            args: self.args.clone(),
            for_s: self.for_s,
            negate: self.negate,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskEdge {
    pub source: String,
    pub port: Port,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub kind: TaskKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub run_without_planner: bool,
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default)]
    pub nodes: Vec<TaskNode>,
    #[serde(default)]
    pub edges: Vec<TaskEdge>,
    #[serde(default)]
    pub cooldown_s: f64,
}

fn card_id_valid(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    value.len() <= 40
        && value
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

/// Port van `_card_dict` + `_linear_graph`: zet het oude kolommenmodel om
/// naar een lineaire graaf.
fn linear_graph(
    triggers: Vec<Value>,
    conditions: Vec<Value>,
    actions: Vec<Value>,
) -> (Vec<Value>, Vec<Value>) {
    let mut chain: Vec<(String, Map<String, Value>, &'static str)> = Vec::new();
    if let Some(first) = triggers.first() {
        if let Some(map) = first.as_object() {
            chain.push(("trigger".to_string(), map.clone(), "next"));
        }
    }
    for card in conditions.iter().filter_map(Value::as_object) {
        chain.push(("condition".to_string(), card.clone(), "true"));
    }
    for card in actions.iter().filter_map(Value::as_object) {
        chain.push(("action".to_string(), card.clone(), "next"));
    }
    let mut nodes: Vec<Value> = Vec::new();
    let mut edges: Vec<Value> = Vec::new();
    for (index, (_kind, card, _port)) in chain.iter().enumerate() {
        let mut node = card.clone();
        node.insert("x".to_string(), Value::from(340.0 + index as f64 * 280.0));
        node.insert("y".to_string(), Value::from(120.0));
        nodes.push(Value::Object(node));
    }
    for index in 0..chain.len().saturating_sub(1) {
        let (_, source_card, port) = &chain[index];
        let target_card = &chain[index + 1].1;
        edges.push(serde_json::json!({
            "source": source_card.get("id").and_then(Value::as_str).unwrap_or(""),
            "port": *port,
            "target": target_card.get("id").and_then(Value::as_str).unwrap_or(""),
        }));
    }
    (nodes, edges)
}

fn migrate_columns(data: Value) -> anyhow::Result<Value> {
    let Some(map) = data.as_object() else {
        return Ok(data);
    };
    if map.contains_key("nodes") {
        let mut cleaned = map.clone();
        for key in ["triggers", "conditions", "actions"] {
            cleaned.remove(key);
        }
        return Ok(Value::Object(cleaned));
    }
    if !map.contains_key("triggers")
        && !map.contains_key("conditions")
        && !map.contains_key("actions")
    {
        return Ok(data);
    }
    let list_of = |key: &str| -> Vec<Value> {
        map.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let triggers = list_of("triggers");
    if triggers.len() > 1 {
        anyhow::bail!("een gebeurtenistaak heeft precies één 'Als'-kaart nodig");
    }
    let conditions = list_of("conditions");
    let actions = list_of("actions");
    let (nodes, edges) = linear_graph(triggers, conditions, actions);
    let mut migrated = map.clone();
    migrated.remove("triggers");
    migrated.remove("conditions");
    migrated.remove("actions");
    migrated.insert("nodes".to_string(), Value::Array(nodes));
    migrated.insert("edges".to_string(), Value::Array(edges));
    Ok(Value::Object(migrated))
}

impl Task {
    /// Valideer en normaliseer een taak (port van pydantic `model_validate`).
    pub fn parse(value: Value) -> anyhow::Result<Self> {
        let migrated = migrate_columns(value)?;
        let mut task: Task = serde_json::from_value(migrated)?;

        // TaskCard/TaskNode-validatoren.
        for node in &mut task.nodes {
            node.id = node.id.trim().to_string();
            if !card_id_valid(&node.id) {
                anyhow::bail!(
                    "kaart-id moet beginnen met een letter of cijfer en alleen a-z, 0-9, _ en - bevatten"
                );
            }
            node.card_type = node.card_type.trim().to_string();
            if node.card_type.is_empty() {
                anyhow::bail!("kaarttype ontbreekt");
            }
            if let Some(for_s) = node.for_s {
                if !(0.0..=86400.0).contains(&for_s) {
                    anyhow::bail!("for_s moet tussen 0 en 86400 seconden liggen");
                }
            }
            node.x = node.x.clamp(0.0, 14000.0);
            node.y = node.y.clamp(0.0, 4000.0);
        }

        // Task-velden.
        let cleaned_id = task.id.trim().to_lowercase();
        if cleaned_id.is_empty()
            || cleaned_id.len() > 40
            || !cleaned_id
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
        {
            anyhow::bail!("taak-id moet 1-40 tekens bevatten: a-z, 0-9, _ of -");
        }
        task.id = cleaned_id;
        let name = task.name.trim().to_string();
        if name.is_empty() {
            anyhow::bail!("naam mag niet leeg zijn");
        }
        if name.chars().count() > 80 {
            anyhow::bail!("naam mag maximaal 80 tekens bevatten");
        }
        task.name = name;
        let description = task.description.trim().to_string();
        if description.chars().count() > 300 {
            anyhow::bail!("omschrijving mag maximaal 300 tekens bevatten");
        }
        task.description = description;
        if !(0..=100).contains(&task.priority) {
            anyhow::bail!("prioriteit moet tussen 0 en 100 liggen");
        }
        if !(0.0..=3600.0).contains(&task.cooldown_s) {
            anyhow::bail!("cooldown moet tussen 0 en 3600 seconden liggen");
        }

        // Structuurvalidatie (`_structure`).
        if task.nodes.is_empty() {
            anyhow::bail!("een taak heeft minimaal één kaart nodig");
        }
        if task.nodes.len() > 40 {
            anyhow::bail!("een taak mag maximaal 40 kaarten hebben");
        }
        let ids: Vec<&str> = task.nodes.iter().map(|node| node.id.as_str()).collect();
        for (index, id) in ids.iter().enumerate() {
            if ids[..index].contains(id) {
                anyhow::bail!("kaart-id's moeten uniek zijn binnen een taak");
            }
        }
        let mut incoming: std::collections::HashMap<&str, i64> = ids
            .iter()
            .map(|id| (*id, 0))
            .collect();
        let mut outgoing: std::collections::HashMap<(&str, Port), i64> =
            std::collections::HashMap::new();
        for edge in &task.edges {
            if !ids.contains(&edge.source.as_str()) || !ids.contains(&edge.target.as_str()) {
                anyhow::bail!("verbinding verwijst naar een onbekende kaart");
            }
            if edge.source == edge.target {
                anyhow::bail!("een kaart kan niet naar zichzelf verwijzen");
            }
            *incoming.entry(edge.target.as_str()).or_insert(0) += 1;
            *outgoing
                .entry((edge.source.as_str(), edge.port))
                .or_insert(0) += 1;
        }
        if incoming.values().any(|count| *count > 1) {
            anyhow::bail!("een kaart kan maar één inkomende verbinding hebben");
        }
        if outgoing.values().any(|count| *count > 1) {
            anyhow::bail!("een uitgang kan maar naar één kaart wijzen");
        }

        let roles: Vec<&'static str> = task
            .nodes
            .iter()
            .map(|node| crate::tasks::cards::node_role(&node.card_type))
            .collect();
        let triggers: Vec<&TaskNode> = task
            .nodes
            .iter()
            .zip(roles.iter())
            .filter(|(_, role)| **role == "trigger")
            .map(|(node, _)| node)
            .collect();
        let action_count = roles.iter().filter(|role| **role == "action").count();
        if action_count == 0 {
            anyhow::bail!("een taak heeft minimaal één actie nodig");
        }
        if action_count > 20 {
            anyhow::bail!("een taak mag maximaal 20 acties hebben");
        }
        if task.kind == TaskKind::Event {
            if triggers.len() != 1 {
                anyhow::bail!("een gebeurtenistaak heeft precies één 'Als'-kaart nodig");
            }
            if incoming.get(triggers[0].id.as_str()).copied().unwrap_or(0) != 0 {
                anyhow::bail!("de 'Als'-kaart kan geen inkomende verbinding hebben");
            }
            let extra_roots: Vec<&str> = task
                .nodes
                .iter()
                .filter(|node| {
                    incoming.get(node.id.as_str()).copied().unwrap_or(0) == 0
                        && node.id != triggers[0].id
                })
                .map(|node| node.id.as_str())
                .collect();
            if !extra_roots.is_empty() {
                anyhow::bail!(
                    "een gebeurtenistaak mag alleen vanaf de 'Als'-kaart starten; losse kaarten: {}",
                    extra_roots.join(", ")
                );
            }
        } else if !triggers.is_empty() {
            anyhow::bail!("een beleidstaak gebruikt geen 'Als'-kaart; gebruik voorwaarden");
        }
        for (node, role) in task.nodes.iter().zip(roles.iter()) {
            if *role != "condition" && node.negate {
                anyhow::bail!("alleen voorwaarden kunnen omgekeerd worden");
            }
            if *role != "condition" && node.for_s.is_some() {
                anyhow::bail!("alleen voorwaarden ondersteunen een minimale duur");
            }
        }
        // Bereikbaarheid vanaf de startpunten.
        let roots: Vec<&str> = task
            .nodes
            .iter()
            .filter(|node| incoming.get(node.id.as_str()).copied().unwrap_or(0) == 0)
            .map(|node| node.id.as_str())
            .collect();
        let mut reachable: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut stack: Vec<&str> = roots.clone();
        while let Some(node_id) = stack.pop() {
            if !reachable.insert(node_id) {
                continue;
            }
            for edge in &task.edges {
                if edge.source == node_id {
                    stack.push(edge.target.as_str());
                }
            }
        }
        let missing: Vec<&str> = task
            .nodes
            .iter()
            .filter(|node| !reachable.contains(node.id.as_str()))
            .map(|node| node.id.as_str())
            .collect();
        if !missing.is_empty() {
            anyhow::bail!(
                "kaarten niet bereikbaar vanaf de start: {}",
                missing.join(", ")
            );
        }
        Ok(task)
    }

    pub fn card(&self, card_id: &str) -> Option<&TaskNode> {
        self.nodes.iter().find(|node| node.id == card_id)
    }

    pub fn node(&self, node_id: &str) -> Option<&TaskNode> {
        self.card(node_id)
    }

    /// Port van `Task.roots`: kaarten zonder inkomende verbinding, gesorteerd
    /// op positie en id.
    pub fn roots(&self) -> Vec<&TaskNode> {
        let targets: std::collections::HashSet<&str> = self
            .edges
            .iter()
            .map(|edge| edge.target.as_str())
            .collect();
        let mut roots: Vec<&TaskNode> = self
            .nodes
            .iter()
            .filter(|node| !targets.contains(node.id.as_str()))
            .collect();
        roots.sort_by(|a, b| {
            a.x.partial_cmp(&b.x)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal))
                .then(a.id.cmp(&b.id))
        });
        roots
    }

    pub fn outgoing(&self, node_id: &str, port: Port) -> Option<&TaskNode> {
        let edge = self
            .edges
            .iter()
            .find(|edge| edge.source == node_id && edge.port == port)?;
        self.card(&edge.target)
    }

    pub fn trigger_node(&self) -> Option<&TaskNode> {
        self.nodes
            .iter()
            .find(|node| crate::tasks::cards::node_role(&node.card_type) == "trigger")
    }
}
