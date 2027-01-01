//! YAML-import en -export voor taken (port van `hems/core/tasks/yaml_io.py`).
//!
//! YAML is een uitwisselformaat, geen tweede bron van waarheid: de app leest
//! het in, valideert het met hetzelfde taakmodel als de API en schrijft daarna
//! weer JSON in de configuratie.
//!
//! Er is bewust geen externe YAML-crate gebruikt (de offline omgeving kan geen
//! nieuwe dependencies ophalen). Deze module bevat daarom een compacte
//! YAML-subset: blok- en flowmappings, blok- en flowlijsten, enkel- en
//! dubbelgequote teksten, commentaar, block scalars (`|`, `>`), indentloze
//! lijsten (zoals PyYAML die schrijft), getallen, booleanen en `null`.
//! Ankers, aliassen, tags en meerdere documenten worden niet ondersteund.

use crate::tasks::models::Task;
use anyhow::{anyhow, bail, Result};
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

pub const YAML_VERSION: i64 = 1;
pub const MAX_YAML_BYTES: usize = 1_000_000;
pub const MAX_TASKS: usize = 200;

/// Bestandsnaam van een geëxporteerd takenbestand (port van `export_filename`).
pub fn export_filename() -> &'static str {
    "kd-energy-taken.yaml"
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

fn rounded_number(value: f64) -> Value {
    let rounded = (value * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 1e-9 {
        Value::Number(Number::from(rounded.round() as i64))
    } else {
        Number::from_f64(rounded)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

fn float_number(value: f64) -> Value {
    if !value.is_finite() {
        return Value::Null;
    }
    Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

#[derive(Clone)]
enum YamlNode {
    Scalar(Value),
    Map(Vec<(String, YamlNode)>),
    Seq(Vec<YamlNode>),
}

fn value_to_node(value: &Value) -> YamlNode {
    match value {
        Value::Object(map) => YamlNode::Map(
            map.iter()
                .map(|(key, value)| (key.clone(), value_to_node(value)))
                .collect(),
        ),
        Value::Array(items) => YamlNode::Seq(items.iter().map(value_to_node).collect()),
        other => YamlNode::Scalar(other.clone()),
    }
}

/// Port van `_number`: rond af op één decimaal en schrijf hele getallen zonder
/// decimalen.
fn task_number(value: f64) -> YamlNode {
    YamlNode::Scalar(rounded_number(value))
}

/// Port van `task_to_dict`, inclusief de verbetering dat
/// `run_without_planner` niet meer stil verdwijnt bij export (in Python
/// ontbrak dit veld in `task_to_dict`).
fn task_to_node(task: &Task) -> YamlNode {
    let mut entries: Vec<(String, YamlNode)> = Vec::new();
    entries.push((
        "id".into(),
        YamlNode::Scalar(Value::String(task.id.clone())),
    ));
    entries.push((
        "name".into(),
        YamlNode::Scalar(Value::String(task.name.clone())),
    ));
    if !task.description.is_empty() {
        entries.push((
            "description".into(),
            YamlNode::Scalar(Value::String(task.description.clone())),
        ));
    }
    entries.push((
        "kind".into(),
        YamlNode::Scalar(Value::String(task.kind.as_str().to_string())),
    ));
    entries.push((
        "enabled".into(),
        YamlNode::Scalar(Value::Bool(task.enabled)),
    ));
    entries.push((
        "priority".into(),
        YamlNode::Scalar(Value::Number(Number::from(task.priority))),
    ));
    if task.run_without_planner {
        entries.push((
            "run_without_planner".into(),
            YamlNode::Scalar(Value::Bool(true)),
        ));
    }
    if task.cooldown_s != 0.0 {
        entries.push((
            "cooldown_s".into(),
            YamlNode::Scalar(float_number(task.cooldown_s)),
        ));
    }
    let nodes: Vec<YamlNode> = task
        .nodes
        .iter()
        .map(|node| {
            let mut item: Vec<(String, YamlNode)> = Vec::new();
            item.push((
                "id".into(),
                YamlNode::Scalar(Value::String(node.id.clone())),
            ));
            item.push((
                "type".into(),
                YamlNode::Scalar(Value::String(node.card_type.clone())),
            ));
            item.push(("x".into(), task_number(node.x)));
            item.push(("y".into(), task_number(node.y)));
            if !node.args.is_empty() {
                item.push((
                    "args".into(),
                    value_to_node(&Value::Object(node.args.clone())),
                ));
            }
            if let Some(for_s) = node.for_s {
                item.push(("for_s".into(), task_number(for_s)));
            }
            if node.negate {
                item.push(("negate".into(), YamlNode::Scalar(Value::Bool(true))));
            }
            YamlNode::Map(item)
        })
        .collect();
    entries.push(("nodes".into(), YamlNode::Seq(nodes)));
    let edges: Vec<YamlNode> = task
        .edges
        .iter()
        .map(|edge| {
            YamlNode::Map(vec![
                (
                    "source".into(),
                    YamlNode::Scalar(Value::String(edge.source.clone())),
                ),
                (
                    "port".into(),
                    YamlNode::Scalar(Value::String(edge.port.as_str().to_string())),
                ),
                (
                    "target".into(),
                    YamlNode::Scalar(Value::String(edge.target.clone())),
                ),
            ])
        })
        .collect();
    entries.push(("edges".into(), YamlNode::Seq(edges)));
    YamlNode::Map(entries)
}

/// Serialiseer taken naar YAML met dezelfde korte gebruikshandleiding als
/// Python.
pub fn tasks_to_yaml(tasks: &[Task]) -> String {
    let root = YamlNode::Map(vec![
        (
            "version".into(),
            YamlNode::Scalar(Value::Number(Number::from(YAML_VERSION))),
        ),
        (
            "tasks".into(),
            YamlNode::Seq(tasks.iter().map(task_to_node).collect()),
        ),
    ]);
    let mut out = String::from(
        "# KD Energy Control — taken\n\
         # Importeer dit bestand via Taken → Importeren.\n\
         # Poorten zijn 'true', 'false' of 'error'; laat ze desnoods weg.\n",
    );
    emit_map(&root, 0, &mut out);
    out
}

pub fn task_to_yaml(task: &Task) -> String {
    tasks_to_yaml(std::slice::from_ref(task))
}

fn scalar_yaml(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => {
            if *flag {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Value::Number(number) => number.to_string(),
        Value::String(text) => quote_string(text),
        _ => unreachable!("collecties worden als blok geschreven"),
    }
}

fn single_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Schrijf een tekst als YAML-scalar. Eenvoudige veilige teksten blijven
/// onbewerkt; gereserveerde woorden, getallen en teksten met bijzondere
/// tekens worden gequote (net als PyYAML).
fn quote_string(text: &str) -> String {
    if text.is_empty() {
        return "''".to_string();
    }
    if text
        .chars()
        .any(|ch| ch == '\n' || ch == '\r' || ch == '\t' || ch.is_control())
    {
        return serde_json::to_string(text).unwrap_or_else(|_| single_quote(text));
    }
    let lower = text.to_ascii_lowercase();
    let reserved = matches!(
        lower.as_str(),
        "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off"
    );
    let starts_special = text.starts_with([
        '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@',
        '`', ' ',
    ]);
    let needs_quote = reserved
        || starts_special
        || text.ends_with(' ')
        || text.ends_with(':')
        || text.contains(": ")
        || text.contains(" #")
        || text.contains(':')
        || parse_number(text).is_some();
    if needs_quote {
        single_quote(text)
    } else {
        text.to_string()
    }
}

fn emit_map(node: &YamlNode, indent: usize, out: &mut String) {
    let YamlNode::Map(entries) = node else {
        return;
    };
    let spaces = " ".repeat(indent);
    for (key, value) in entries {
        let label = format!("{spaces}{}:", quote_string(key));
        emit_value(label, value, indent, out);
    }
}

fn emit_value(label: String, value: &YamlNode, indent: usize, out: &mut String) {
    match value {
        YamlNode::Scalar(scalar) => {
            out.push_str(&label);
            out.push(' ');
            out.push_str(&scalar_yaml(scalar));
            out.push('\n');
        }
        YamlNode::Map(map) if map.is_empty() => {
            out.push_str(&label);
            out.push_str(" {}\n");
        }
        YamlNode::Map(map) => {
            out.push_str(&label);
            out.push('\n');
            emit_map(&YamlNode::Map(map.clone()), indent + 2, out);
        }
        YamlNode::Seq(items) if items.is_empty() => {
            out.push_str(&label);
            out.push_str(" []\n");
        }
        YamlNode::Seq(items) => {
            out.push_str(&label);
            out.push('\n');
            emit_seq(items, indent, out);
        }
    }
}

fn emit_seq(items: &[YamlNode], indent: usize, out: &mut String) {
    let spaces = " ".repeat(indent);
    for item in items {
        match item {
            YamlNode::Scalar(scalar) => {
                out.push_str(&format!("{spaces}- {}\n", scalar_yaml(scalar)));
            }
            YamlNode::Map(map) if map.is_empty() => {
                out.push_str(&format!("{spaces}- {{}}\n"));
            }
            YamlNode::Map(map) => {
                for (index, (key, value)) in map.iter().enumerate() {
                    let prefix = if index == 0 {
                        format!("{spaces}- ")
                    } else {
                        " ".repeat(indent + 2)
                    };
                    let label = format!("{prefix}{}:", quote_string(key));
                    emit_value(label, value, indent + 2, out);
                }
            }
            YamlNode::Seq(inner) if inner.is_empty() => {
                out.push_str(&format!("{spaces}- []\n"));
            }
            YamlNode::Seq(inner) => {
                out.push_str(&format!("{spaces}-\n"));
                emit_seq(inner, indent + 2, out);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

/// Lees en valideer taken uit YAML (port van `tasks_from_yaml`).
pub fn tasks_from_yaml(text: &str) -> Result<Vec<Task>> {
    if text.trim().is_empty() {
        bail!("Het YAML-bestand is leeg.");
    }
    if text.len() > MAX_YAML_BYTES {
        bail!("Het YAML-bestand is te groot (maximaal 1 MB).");
    }
    let mut parser = Parser::new(text);
    let data = parser.parse_document()?;
    if data.is_null() {
        bail!("Het YAML-bestand is leeg.");
    }
    let raw_tasks: Value = match &data {
        Value::Object(map) if map.contains_key("tasks") => {
            let version = map
                .get("version")
                .cloned()
                .unwrap_or_else(|| Value::Number(Number::from(YAML_VERSION)));
            let version_number = version_number(&version)
                .ok_or_else(|| anyhow!("Onbekende YAML-versie: {}.", python_repr(&version)))?;
            if version_number != YAML_VERSION {
                bail!(
                    "YAML-versie {version_number} wordt niet ondersteund; gebruik versie {YAML_VERSION}."
                );
            }
            map.get("tasks").cloned().unwrap_or(Value::Null)
        }
        Value::Object(map) if map.contains_key("id") => Value::Array(vec![data.clone()]),
        Value::Array(_) => data.clone(),
        _ => bail!("Verwacht een lijst met taken onder 'tasks'."),
    };
    let Value::Array(raw_tasks) = raw_tasks else {
        bail!("Geen taken gevonden in het YAML-bestand.");
    };
    if raw_tasks.is_empty() {
        bail!("Geen taken gevonden in het YAML-bestand.");
    }
    if raw_tasks.len() > MAX_TASKS {
        bail!("Maximaal {MAX_TASKS} taken per import.");
    }
    let mut tasks: Vec<Task> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, raw) in raw_tasks.into_iter().enumerate() {
        let number = index + 1;
        let Value::Object(_) = &raw else {
            bail!("Taak {number} is geen mapping.");
        };
        let label = raw
            .get("id")
            .map(python_text)
            .filter(|text| !text.is_empty())
            .map(|text| format!(" ({text})"))
            .unwrap_or_default();
        let mut task = match Task::parse(normalize_task_value(raw)) {
            Ok(task) => task,
            Err(err) => {
                bail!(
                    "Taak {number}{label} is ongeldig: {}",
                    describe_task_error(&err)
                );
            }
        };
        if !seen.insert(task.id.clone()) {
            bail!("Dubbele taak-id '{}' in het YAML-bestand.", task.id);
        }
        if task.nodes.iter().all(|node| node.x == 0.0 && node.y == 0.0) {
            task = layout_task(task);
        }
        tasks.push(task);
    }
    Ok(tasks)
}

fn version_number(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64)),
        Value::Bool(flag) => Some(if *flag { 1 } else { 0 }),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Port van Python `str(value)` voor foutmeldingen.
fn python_text(value: &Value) -> String {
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

/// Port van Python `repr(value)` voor foutmeldingen.
fn python_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{}'", text.replace('\'', "\\'")),
        other => python_text(other),
    }
}

fn describe_task_error(err: &anyhow::Error) -> String {
    let text = err.to_string();
    let base = text.split(" at line ").next().unwrap_or(&text);
    for (field, label) in [
        ("id", "id ontbreekt"),
        ("name", "naam ontbreekt"),
        ("kind", "soort ontbreekt"),
        ("source", "bron ontbreekt"),
        ("port", "poort ontbreekt"),
        ("target", "doel ontbreekt"),
    ] {
        if base == format!("missing field `{field}`") {
            return label.to_string();
        }
    }
    base.to_string()
}

/// Port van `_port_from_yaml`: YAML leest `true`/`false` als boolean; die
/// worden hier naar de poortnamen omgezet voordat het taakmodel ze leest.
fn normalize_task_value(mut value: Value) -> Value {
    if let Some(edges) = value.get_mut("edges").and_then(Value::as_array_mut) {
        for edge in edges {
            let Some(object) = edge.as_object_mut() else {
                continue;
            };
            let Some(port) = object.get_mut("port") else {
                continue;
            };
            match port {
                Value::Bool(flag) => {
                    *port = Value::String(if *flag { "true" } else { "false" }.to_string())
                }
                Value::String(text) => *port = Value::String(text.trim().to_lowercase()),
                _ => {}
            }
        }
    }
    value
}

/// Port van `_layout`: geef taken zonder posities een eenvoudige gelaagde
/// layout op basis van de bereikbaarheid vanaf de wortels.
fn layout_task(mut task: Task) -> Task {
    let incoming: HashSet<String> = task.edges.iter().map(|edge| edge.target.clone()).collect();
    let mut roots: Vec<usize> = task
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| !incoming.contains(&node.id))
        .map(|(index, _)| index)
        .collect();
    roots.sort_by(|left, right| task.nodes[*left].id.cmp(&task.nodes[*right].id));
    if roots.is_empty() {
        return task;
    }
    let mut adjacency: HashMap<String, Vec<String>> = HashMap::new();
    for edge in &task.edges {
        adjacency
            .entry(edge.source.clone())
            .or_default()
            .push(edge.target.clone());
    }
    let mut depth: HashMap<String, usize> = HashMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for index in &roots {
        let id = task.nodes[*index].id.clone();
        depth.insert(id.clone(), 0);
        queue.push_back(id);
    }
    let guard_limit = task.nodes.len() * task.nodes.len() + 10;
    let mut guard = 0usize;
    while let Some(node_id) = queue.pop_front() {
        if guard >= guard_limit {
            break;
        }
        guard += 1;
        let current = depth.get(&node_id).copied().unwrap_or(0);
        if let Some(targets) = adjacency.get(&node_id) {
            for target in targets {
                let candidate = current + 1;
                if depth
                    .get(target)
                    .map(|known| candidate > *known)
                    .unwrap_or(true)
                {
                    depth.insert(target.clone(), candidate);
                    queue.push_back(target.clone());
                }
            }
        }
    }
    let mut by_depth: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (index, node) in task.nodes.iter().enumerate() {
        let level = depth.get(&node.id).copied().unwrap_or(0);
        by_depth.entry(level).or_default().push(index);
    }
    for (level, indices) in by_depth {
        for (position, index) in indices.into_iter().enumerate() {
            let node = &mut task.nodes[index];
            node.x = 340.0 + level as f64 * 300.0;
            node.y = 120.0 + position as f64 * 150.0;
        }
    }
    task
}

// ---------------------------------------------------------------------------
// YAML-subsetparser
// ---------------------------------------------------------------------------

fn yaml_error(line: usize, message: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("YAML kon niet worden gelezen op regel {line}: {message}")
}

#[derive(Clone)]
struct SigLine {
    index: usize,
    indent: usize,
    text: String,
    number: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Chomp {
    Clip,
    Strip,
    Keep,
}

struct BlockStyle {
    folded: bool,
    chomp: Chomp,
    indent: Option<usize>,
}

struct Parser<'a> {
    lines: Vec<&'a str>,
    pos: usize,
    seen_content: bool,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            lines: text.lines().collect(),
            pos: 0,
            seen_content: false,
        }
    }

    /// Eerstvolgende regel met inhoud (commentaar en lege regels overgeslagen).
    fn peek(&mut self) -> Result<Option<SigLine>> {
        let mut index = self.pos;
        while index < self.lines.len() {
            let raw = self.lines[index];
            let indent = raw
                .chars()
                .take_while(|ch| *ch == ' ' || *ch == '\t')
                .count();
            let prefix = &raw[..indent];
            if prefix.contains('\t') {
                return Err(yaml_error(
                    index + 1,
                    "tabs zijn niet toegestaan in de inspringing",
                ));
            }
            let stripped = strip_comment(&raw[indent..]);
            let text = stripped.trim_end();
            if text.is_empty() {
                index += 1;
                continue;
            }
            if text.trim() == "---" {
                if self.seen_content {
                    return Err(yaml_error(
                        index + 1,
                        "meerdere YAML-documenten worden niet ondersteund",
                    ));
                }
                index += 1;
                continue;
            }
            if text.trim() == "..." {
                return Ok(None);
            }
            self.seen_content = true;
            return Ok(Some(SigLine {
                index,
                indent,
                text: text.to_string(),
                number: index + 1,
            }));
        }
        Ok(None)
    }

    fn consume(&mut self, line: &SigLine) {
        self.pos = line.index + 1;
    }

    fn parse_document(&mut self) -> Result<Value> {
        let Some(first) = self.peek()? else {
            return Ok(Value::Null);
        };
        let value = self.parse_block(first.indent)?;
        if let Some(extra) = self.peek()? {
            return Err(yaml_error(extra.number, "onverwachte inhoud"));
        }
        Ok(value)
    }

    fn parse_block(&mut self, indent: usize) -> Result<Value> {
        let Some(line) = self.peek()? else {
            return Ok(Value::Null);
        };
        if line.indent < indent {
            return Ok(Value::Null);
        }
        if line.indent > indent {
            return Err(yaml_error(line.number, "onverwachte inspringing"));
        }
        if is_seq_item(&line.text) {
            return self.parse_sequence(indent);
        }
        if !line.text.starts_with('{')
            && !line.text.starts_with('[')
            && split_key(&line.text).is_some()
        {
            return self.parse_mapping(indent, None);
        }
        self.consume(&line);
        self.parse_inline_value(&line.text, indent, line.number)
    }

    fn parse_mapping(
        &mut self,
        indent: usize,
        first: Option<(String, String, usize)>,
    ) -> Result<Value> {
        let mut map = Map::new();
        let mut pending = first;
        loop {
            let (key, rest, number) = if let Some(entry) = pending.take() {
                entry
            } else {
                let Some(line) = self.peek()? else {
                    break;
                };
                if line.indent < indent {
                    break;
                }
                if line.indent > indent {
                    return Err(yaml_error(line.number, "onverwachte inspringing"));
                }
                if is_seq_item(&line.text)
                    || line.text.starts_with('{')
                    || line.text.starts_with('[')
                {
                    break;
                }
                let Some((key, rest)) = split_key(&line.text) else {
                    break;
                };
                self.consume(&line);
                (key, rest, line.number)
            };
            let value = self.parse_value_after_colon(&rest, indent, number)?;
            map.insert(key, value);
        }
        Ok(Value::Object(map))
    }

    fn parse_value_after_colon(
        &mut self,
        rest: &str,
        parent_indent: usize,
        line_number: usize,
    ) -> Result<Value> {
        let rest = rest.trim();
        if rest.is_empty() {
            let Some(next) = self.peek()? else {
                return Ok(Value::Null);
            };
            if next.indent > parent_indent {
                return self.parse_block(next.indent);
            }
            if next.indent == parent_indent && is_seq_item(&next.text) {
                return self.parse_sequence(parent_indent);
            }
            return Ok(Value::Null);
        }
        if let Some(style) = block_scalar_style(rest) {
            return self
                .parse_block_scalar(parent_indent, &style)
                .map(Value::String);
        }
        self.parse_inline_value(rest, parent_indent, line_number)
    }

    fn parse_sequence(&mut self, indent: usize) -> Result<Value> {
        let mut items: Vec<Value> = Vec::new();
        loop {
            let Some(line) = self.peek()? else {
                break;
            };
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(yaml_error(line.number, "onverwachte inspringing"));
            }
            let Some(after) = seq_item_rest(&line.text) else {
                break;
            };
            let leading = after.len() - after.trim_start_matches([' ', '\t']).len();
            let rest = after.trim_start_matches([' ', '\t']).to_string();
            let content_indent = indent + 1 + leading;
            self.consume(&line);
            if rest.is_empty() {
                let value = match self.peek()? {
                    Some(next) if next.indent > indent => self.parse_block(next.indent)?,
                    Some(next) if next.indent == indent && is_seq_item(&next.text) => {
                        self.parse_sequence(indent)?
                    }
                    _ => Value::Null,
                };
                items.push(value);
                continue;
            }
            if let Some(style) = block_scalar_style(&rest) {
                let text = self.parse_block_scalar(indent, &style)?;
                items.push(Value::String(text));
                continue;
            }
            if rest == "-" || rest.starts_with("- ") || rest.starts_with("-\t") {
                return Err(yaml_error(
                    line.number,
                    "geneste lijsten in blokstijl worden niet ondersteund; gebruik [ ... ]",
                ));
            }
            if !rest.starts_with('{') && !rest.starts_with('[') {
                if let Some((key, value_rest)) = split_key(&rest) {
                    let value =
                        self.parse_mapping(content_indent, Some((key, value_rest, line.number)))?;
                    items.push(value);
                    continue;
                }
            }
            let value = self.parse_inline_value(&rest, indent, line.number)?;
            items.push(value);
        }
        Ok(Value::Array(items))
    }

    fn parse_inline_value(
        &mut self,
        rest: &str,
        parent_indent: usize,
        line_number: usize,
    ) -> Result<Value> {
        let rest = rest.trim();
        if rest.is_empty() {
            return Ok(Value::Null);
        }
        if rest.starts_with('[') || rest.starts_with('{') {
            return FlowParser::new(rest)
                .parse_all()
                .map_err(|message| yaml_error(line_number, message));
        }
        if rest.starts_with('\'') || rest.starts_with('"') {
            return self.parse_quoted_scalar(rest, line_number);
        }
        // Doorlopende regel van een lange plain scalar (PyYAML wrapt bij 100
        // tekens): vouw vervolgregels met een spatie.
        let mut parts: Vec<String> = vec![rest.to_string()];
        loop {
            let Some(next) = self.peek()? else {
                break;
            };
            if next.indent <= parent_indent {
                break;
            }
            if is_seq_item(&next.text)
                || next.text.starts_with('{')
                || next.text.starts_with('[')
                || next.text.starts_with('\'')
                || next.text.starts_with('"')
                || split_key(&next.text).is_some()
            {
                break;
            }
            parts.push(next.text.clone());
            self.consume(&next);
        }
        Ok(parse_plain_scalar(&parts.join(" ")))
    }

    fn parse_quoted_scalar(&mut self, first: &str, line_number: usize) -> Result<Value> {
        let quote = first.chars().next().unwrap_or('"');
        let mut text = first.to_string();
        loop {
            match decode_quoted_prefix(&text, quote) {
                Ok(Some((value, consumed))) => {
                    let rest = text[consumed..].trim();
                    if !rest.is_empty() {
                        return Err(yaml_error(line_number, "onverwachte tekst na tekstwaarde"));
                    }
                    return Ok(Value::String(value));
                }
                Ok(None) => {}
                Err(message) => return Err(yaml_error(line_number, message)),
            }
            let Some(next) = self.peek()? else {
                return Err(yaml_error(
                    line_number,
                    "teksttekenreeks is niet afgesloten",
                ));
            };
            self.consume(&next);
            text.push(' ');
            text.push_str(&next.text);
        }
    }

    fn parse_block_scalar(&mut self, parent_indent: usize, style: &BlockStyle) -> Result<String> {
        let mut content: Vec<String> = Vec::new();
        let mut content_indent = style.indent.map(|extra| parent_indent + extra);
        while self.pos < self.lines.len() {
            let raw = self.lines[self.pos];
            if raw.trim().is_empty() {
                content.push(String::new());
                self.pos += 1;
                continue;
            }
            let indent = raw.chars().take_while(|ch| *ch == ' ').count();
            if indent <= parent_indent {
                break;
            }
            if content_indent.is_none() {
                content_indent = Some(indent);
            }
            let width = content_indent.unwrap_or(indent);
            if indent < width {
                break;
            }
            content.push(raw[width..].trim_end_matches('\r').to_string());
            self.pos += 1;
        }
        let mut text = if style.folded {
            fold_lines(&content)
        } else {
            content.join("\n")
        };
        match style.chomp {
            Chomp::Strip => {
                while text.ends_with('\n') {
                    text.pop();
                }
            }
            Chomp::Clip => {
                if !text.chars().all(|ch| ch == '\n') {
                    while text.ends_with('\n') {
                        text.pop();
                    }
                    text.push('\n');
                } else {
                    text.clear();
                }
            }
            Chomp::Keep => {
                if !content.is_empty() && !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
            }
        }
        Ok(text)
    }
}

fn fold_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            let previous = &lines[index - 1];
            if line.is_empty() {
                out.push('\n');
            } else if previous.is_empty() {
                // De nieuwe regel van de lege regel hierboven volstaat.
            } else if line.starts_with(' ') || previous.starts_with(' ') {
                out.push('\n');
            } else {
                out.push(' ');
            }
        }
        out.push_str(line);
    }
    out
}

fn is_seq_item(text: &str) -> bool {
    text == "-" || text.starts_with("- ") || text.starts_with("-\t")
}

fn seq_item_rest(text: &str) -> Option<&str> {
    if text == "-" {
        return Some("");
    }
    if text.starts_with("- ") || text.starts_with("-\t") {
        return Some(&text[1..]);
    }
    None
}

fn block_scalar_style(rest: &str) -> Option<BlockStyle> {
    let mut chars = rest.chars();
    let first = chars.next()?;
    if first != '|' && first != '>' {
        return None;
    }
    let mut chomp = Chomp::Clip;
    let mut indent: Option<usize> = None;
    for ch in chars {
        match ch {
            '-' if chomp == Chomp::Clip => chomp = Chomp::Strip,
            '+' if chomp == Chomp::Clip => chomp = Chomp::Keep,
            digit if digit.is_ascii_digit() && digit != '0' && indent.is_none() => {
                indent = Some(digit.to_digit(10).unwrap_or(1) as usize);
            }
            _ => return None,
        }
    }
    Some(BlockStyle {
        folded: first == '>',
        chomp,
        indent,
    })
}

/// Verwijder een commentaar (`#` na witruimte) buiten quotes.
fn strip_comment(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    let mut single = false;
    let mut double = false;
    while let Some(ch) = chars.next() {
        if single {
            out.push(ch);
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    out.push(chars.next().unwrap_or('\''));
                } else {
                    single = false;
                }
            }
        } else if double {
            out.push(ch);
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if ch == '"' {
                double = false;
            }
        } else {
            match ch {
                '\'' => {
                    single = true;
                    out.push(ch);
                }
                '"' => {
                    double = true;
                    out.push(ch);
                }
                '#' => {
                    let previous_whitespace = out
                        .chars()
                        .next_back()
                        .map(|last| last == ' ' || last == '\t')
                        .unwrap_or(true);
                    if previous_whitespace {
                        break;
                    }
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
    }
    out.trim_end().to_string()
}

/// Splits `sleutel: waarde` op de eerste dubbele punt buiten quotes die door
/// witruimte of regeleinde wordt gevolgd.
fn split_key(text: &str) -> Option<(String, String)> {
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let (byte_index, ch) = chars[index];
        if single {
            if ch == '\'' {
                if chars.get(index + 1).map(|(_, next)| *next) == Some('\'') {
                    index += 1;
                } else {
                    single = false;
                }
            }
            index += 1;
            continue;
        }
        if double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                double = false;
            }
            index += 1;
            continue;
        }
        match ch {
            '\'' => single = true,
            '"' => double = true,
            ':' => {
                let rest = &text[byte_index + 1..];
                if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                    let raw_key = text[..byte_index].trim();
                    if raw_key.is_empty() {
                        return None;
                    }
                    let key = if raw_key.len() >= 2
                        && ((raw_key.starts_with('\'') && raw_key.ends_with('\''))
                            || (raw_key.starts_with('"') && raw_key.ends_with('"')))
                    {
                        let quote = raw_key.chars().next().unwrap();
                        match decode_quoted_prefix(raw_key, quote) {
                            Ok(Some((value, consumed))) if consumed == raw_key.len() => value,
                            _ => raw_key.to_string(),
                        }
                    } else {
                        raw_key.to_string()
                    };
                    return Some((key, rest.trim_start().to_string()));
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Decodeert een gequote tekst aan het begin van `text`. Geeft de tekst en het
/// aantal bytes tot en met de afsluitende quote terug.
fn decode_quoted_prefix(
    text: &str,
    quote: char,
) -> std::result::Result<Option<(String, usize)>, String> {
    let mut index = 1usize;
    let mut out = String::new();
    while index < text.len() {
        let ch = text[index..].chars().next().unwrap();
        let length = ch.len_utf8();
        if quote == '\'' {
            if ch == '\'' {
                if text[index + 1..].starts_with('\'') {
                    out.push('\'');
                    index += 2;
                    continue;
                }
                return Ok(Some((out, index + 1)));
            }
            out.push(ch);
            index += length;
        } else if ch == '"' {
            return Ok(Some((out, index + 1)));
        } else if ch == '\\' {
            index += 1;
            if index >= text.len() {
                return Err("teksttekenreeks eindigt na een backslash".to_string());
            }
            let escape = text[index..].chars().next().unwrap();
            index += escape.len_utf8();
            match escape {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '0' => out.push('\0'),
                'a' => out.push('\u{7}'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'v' => out.push('\u{b}'),
                'e' => out.push('\u{1b}'),
                ' ' => out.push(' '),
                '"' => out.push('"'),
                '/' => out.push('/'),
                '\\' => out.push('\\'),
                'N' => out.push('\u{85}'),
                '_' => out.push('\u{a0}'),
                'L' => out.push('\u{2028}'),
                'P' => out.push('\u{2029}'),
                'x' | 'u' | 'U' => {
                    let count = match escape {
                        'x' => 2,
                        'u' => 4,
                        _ => 8,
                    };
                    if index + count > text.len() {
                        return Err("onvolledige unicode-escape".to_string());
                    }
                    let hex = &text[index..index + count];
                    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                        return Err("ongeldige unicode-escape".to_string());
                    }
                    let code =
                        u32::from_str_radix(hex, 16).map_err(|_| "ongeldige unicode-escape")?;
                    let character =
                        char::from_u32(code).ok_or_else(|| "ongeldig unicode-teken".to_string())?;
                    out.push(character);
                    index += count;
                }
                other => return Err(format!("ongeldige escape '\\{other}'")),
            }
        } else {
            out.push(ch);
            index += length;
        }
    }
    Ok(None)
}

/// Parse een YAML-scalar (plain, enkel- of dubbelgequote) op één regel.
fn parse_plain_scalar(text: &str) -> Value {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "~" || trimmed.eq_ignore_ascii_case("null") {
        return Value::Null;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => return Value::Bool(true),
        "false" | "no" | "off" => return Value::Bool(false),
        _ => {}
    }
    if let Some(number) = parse_number(trimmed) {
        return number;
    }
    Value::String(trimmed.to_string())
}

fn parse_number(text: &str) -> Option<Value> {
    let cleaned = text.replace('_', "");
    if cleaned.is_empty() {
        return None;
    }
    if let Ok(integer) = cleaned.parse::<i64>() {
        return Some(Value::Number(Number::from(integer)));
    }
    if cleaned.contains('.') || cleaned.contains('e') || cleaned.contains('E') {
        if let Ok(float) = cleaned.parse::<f64>() {
            if float.is_finite() {
                return Number::from_f64(float).map(Value::Number);
            }
        }
    }
    None
}

struct FlowParser<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> FlowParser<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, pos: 0 }
    }

    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_all(mut self) -> std::result::Result<Value, String> {
        let value = self.parse_value()?;
        self.skip_ws();
        if self.pos < self.text.len() {
            return Err(format!(
                "onverwachte tekst na waarde: '{}'",
                self.text[self.pos..].trim()
            ));
        }
        Ok(value)
    }

    fn parse_value(&mut self) -> std::result::Result<Value, String> {
        self.skip_ws();
        match self.peek() {
            None => Ok(Value::Null),
            Some('[') => self.parse_sequence(),
            Some('{') => self.parse_mapping(),
            Some('\'') => self.parse_quoted('\'').map(Value::String),
            Some('"') => self.parse_quoted('"').map(Value::String),
            Some(_) => {
                let start = self.pos;
                while let Some(ch) = self.peek() {
                    if matches!(ch, ',' | ']' | '}') {
                        break;
                    }
                    self.pos += ch.len_utf8();
                }
                Ok(parse_plain_scalar(&self.text[start..self.pos]))
            }
        }
    }

    fn parse_sequence(&mut self) -> std::result::Result<Value, String> {
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => return Err("lijst mist ']'".to_string()),
                Some(']') => {
                    self.pos += 1;
                    break;
                }
                Some(_) => {}
            }
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(',') => self.pos += 1,
                Some(']') => {
                    self.pos += 1;
                    break;
                }
                Some(ch) => return Err(format!("verwacht ',' of ']', vond '{ch}'")),
                None => return Err("lijst mist ']'".to_string()),
            }
        }
        Ok(Value::Array(items))
    }

    fn parse_mapping(&mut self) -> std::result::Result<Value, String> {
        self.pos += 1;
        let mut map = Map::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => return Err("mapping mist '}'".to_string()),
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                Some(_) => {}
            }
            let key = self.parse_key()?;
            self.skip_ws();
            if self.peek() != Some(':') {
                return Err("verwacht ':' in mapping".to_string());
            }
            self.pos += 1;
            self.skip_ws();
            let value = if matches!(self.peek(), Some(',') | Some('}')) {
                Value::Null
            } else {
                self.parse_value()?
            };
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(',') => self.pos += 1,
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                Some(ch) => return Err(format!("verwacht ',' of '}}', vond '{ch}'")),
                None => return Err("mapping mist '}'".to_string()),
            }
        }
        Ok(Value::Object(map))
    }

    fn parse_key(&mut self) -> std::result::Result<String, String> {
        self.skip_ws();
        match self.peek() {
            Some('\'') => self.parse_quoted('\''),
            Some('"') => self.parse_quoted('"'),
            Some(_) => {
                let start = self.pos;
                while let Some(ch) = self.peek() {
                    if ch == ':' {
                        break;
                    }
                    self.pos += ch.len_utf8();
                }
                let key = self.text[start..self.pos].trim().to_string();
                if key.is_empty() {
                    Err("sleutel ontbreekt".to_string())
                } else {
                    Ok(key)
                }
            }
            None => Err("sleutel ontbreekt".to_string()),
        }
    }

    fn parse_quoted(&mut self, quote: char) -> std::result::Result<String, String> {
        let start = self.pos;
        match decode_quoted_prefix(&self.text[start..], quote)? {
            Some((value, consumed)) => {
                self.pos = start + consumed;
                Ok(value)
            }
            None => Err("teksttekenreeks is niet afgesloten".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::Task;
    use serde_json::json;

    fn sample_task() -> Task {
        Task::parse(json!({
            "id": "sample",
            "name": "Voorbeeldtaak",
            "description": "Houdt de accu vast: bij dure stroom ('s avonds).",
            "kind": "policy",
            "enabled": true,
            "run_without_planner": true,
            "priority": 60,
            "cooldown_s": 30.0,
            "nodes": [
                {"id": "c1", "type": "time_window", "args": {"start": "22:00", "end": "06:00", "days": ["mon", "tue", "sat"]}, "for_s": 300.0, "negate": true, "x": 340.0, "y": 120.0},
                {"id": "a1", "type": "ev_set_current", "args": {"a": 8}, "x": 640.0, "y": 120.0}
            ],
            "edges": [{"source": "c1", "port": "true", "target": "a1"}]
        }))
        .unwrap()
    }

    #[test]
    fn round_trip_preserves_tasks_and_run_without_planner() {
        let task = sample_task();
        let text = task_to_yaml(&task);
        assert!(text.starts_with("# KD Energy Control — taken\n"));
        assert!(text.contains("version: 1\n"));
        assert!(text.contains("run_without_planner: true\n"));
        assert!(text.contains("port: 'true'\n"));
        assert!(text.contains("description: 'Houdt de accu vast: bij dure stroom (''s avonds).'\n"));
        let parsed = tasks_from_yaml(&text).unwrap();
        assert_eq!(parsed.len(), 1);
        let before = serde_json::to_value(&task).unwrap();
        let after = serde_json::to_value(&parsed[0]).unwrap();
        assert_eq!(before, after);
        let problems = crate::tasks::validate_task(&parsed[0], &[]);
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn round_trip_preserves_multiline_text_and_negate() {
        let mut task = sample_task();
        task.description = "Regel een\nRegel twee".to_string();
        task.nodes[0].for_s = Some(12.5);
        task.nodes[0].args.insert("bool".into(), json!(true));
        task.nodes[0].args.insert("getal".into(), json!(0.15));
        let text = task_to_yaml(&task);
        assert!(text.contains("description: \"Regel een\\nRegel twee\"\n"));
        let parsed = tasks_from_yaml(&text).unwrap();
        assert_eq!(
            serde_json::to_value(&task).unwrap(),
            serde_json::to_value(&parsed[0]).unwrap()
        );
        assert!(parsed[0].nodes[0].negate);
        assert_eq!(parsed[0].nodes[0].args["bool"], json!(true));
        assert_eq!(parsed[0].nodes[0].args["getal"], json!(0.15));
    }

    #[test]
    fn reads_wrapped_plain_and_quoted_scalars() {
        let text = "id: wrap\nname: Wrap\nkind: policy\ndescription: Dit is een lange omschrijving die door PyYAML over\n  meerdere regels wordt gewrapt.\nnodes:\n- id: a1\n  type: ev_pause\n  args:\n    message: 'Een lange tekst die ook over\n      twee regels loopt met ''quotes''.'\n";
        let tasks = tasks_from_yaml(text).unwrap();
        assert_eq!(
            tasks[0].description,
            "Dit is een lange omschrijving die door PyYAML over meerdere regels wordt gewrapt."
        );
        assert_eq!(
            tasks[0].nodes[0].args["message"],
            json!("Een lange tekst die ook over twee regels loopt met 'quotes'.")
        );
    }

    #[test]
    fn reads_python_style_handwritten_yaml() {
        let text = r#"# handgeschreven
version: 1
tasks:
- id: Hand_Taak
  name: "Handmatige taak"
  description: 'Langere omschrijving met ''quotes'' en een dubbele punt: ja.'
  kind: policy
  enabled: yes
  priority: 50
  nodes:
  - id: c1
    type: time_window
    x: 340
    y: 120
    args:
      start: "22:00"
      end: "06:00"
      days: [mon, tue, wed]
  - id: a1
    type: ev_set_current
    x: 640
    y: 120
    args: {a: 8}
  edges:
  - source: c1
    port: true
    target: a1
- id: melding
  name: Melding
  kind: event
  nodes:
  - id: t1
    type: schedule_daily
    args: {time: '06:30'}
  - id: a1
    type: notify
    args:
      message: |
        Regel 1
        Regel 2
      level: info
  edges:
  - {source: t1, port: next, target: a1}
"#;
        let tasks = tasks_from_yaml(text).unwrap();
        assert_eq!(tasks.len(), 2);
        let first = &tasks[0];
        assert_eq!(first.id, "hand_taak");
        assert_eq!(first.name, "Handmatige taak");
        assert!(first.enabled);
        assert_eq!(first.nodes[0].args["days"], json!(["mon", "tue", "wed"]));
        assert_eq!(first.nodes[0].args["start"], json!("22:00"));
        assert_eq!(first.nodes[1].args["a"], json!(8));
        assert_eq!(first.edges[0].port.as_str(), "true");
        // Geen posities opgegeven bij de tweede taak: automatische layout.
        let second = &tasks[1];
        assert_eq!(second.nodes[0].x, 340.0);
        assert_eq!(second.nodes[1].x, 640.0);
        assert_eq!(second.nodes[0].y, 120.0);
        assert_eq!(second.nodes[1].y, 120.0);
        assert_eq!(second.nodes[1].args["message"], json!("Regel 1\nRegel 2\n"));
        for task in &tasks {
            let problems = crate::tasks::validate_task(task, &[]);
            assert!(problems.is_empty(), "{}: {problems:?}", task.id);
        }
    }

    #[test]
    fn accepts_single_task_and_top_level_list() {
        let single = tasks_from_yaml(
            "id: enkel\nname: Enkel\nkind: policy\nnodes:\n- id: a1\n  type: battery_hold\n",
        )
        .unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].id, "enkel");
        let list = tasks_from_yaml(
            "- id: lijst\n  name: Lijst\n  kind: policy\n  nodes:\n  - id: a1\n    type: ev_pause\n",
        )
        .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "lijst");
    }

    #[test]
    fn import_errors_are_dutch_and_specific() {
        let cases = [
            ("", "Het YAML-bestand is leeg."),
            ("   \n# alleen commentaar\n", "Het YAML-bestand is leeg."),
            ("version: 2\ntasks: []\n", "YAML-versie 2 wordt niet ondersteund; gebruik versie 1."),
            ("version: abc\ntasks: []\n", "Onbekende YAML-versie: 'abc'."),
            ("tasks: []\n", "Geen taken gevonden in het YAML-bestand."),
            ("tasks: iets\n", "Geen taken gevonden in het YAML-bestand."),
            ("foo: bar\n", "Verwacht een lijst met taken onder 'tasks'."),
            (
                "tasks:\n- id: a\n  name: A\n  kind: policy\n  nodes:\n  - id: a1\n    type: ev_pause\n- id: a\n  name: B\n  kind: policy\n  nodes:\n  - id: a1\n    type: ev_pause\n",
                "Dubbele taak-id 'a' in het YAML-bestand.",
            ),
            ("tasks:\n- 42\n", "Taak 1 is geen mapping."),
            ("tasks:\n- id: a\n  name: ''\n  nodes: []\n", "Taak 1 (a) is ongeldig:"),
            (
                "tasks:\n- id: a\n  name: A\n  nodes:\n  - id: c1\n    type: time_window\n    args:\n      start: \"22:00\"\n      end: \"06:00\"\n",
                "Taak 1 (a) is ongeldig:",
            ),
            ("tasks:\n- id: a\n\tname: A\n", "tabs zijn niet toegestaan in de inspringing"),
            ("tasks:\n- id: a\n  name: [x\n", "YAML kon niet worden gelezen op regel"),
        ];
        for (text, expected) in cases {
            let error = tasks_from_yaml(text).unwrap_err().to_string();
            assert!(error.contains(expected), "tekst={text:?} fout={error}");
        }
    }

    #[test]
    fn max_tasks_and_size_limits() {
        let mut body = String::from("tasks:\n");
        for index in 0..=MAX_TASKS {
            body.push_str(&format!(
                "- id: t{index}\n  name: Taak {index}\n  kind: policy\n  nodes:\n  - id: a1\n    type: ev_pause\n"
            ));
        }
        let error = tasks_from_yaml(&body).unwrap_err().to_string();
        assert!(error.contains("Maximaal 200 taken per import."), "{error}");
        let huge = format!("tasks: []\n# {}", "x".repeat(MAX_YAML_BYTES));
        let error = tasks_from_yaml(&huge).unwrap_err().to_string();
        assert!(error.contains("te groot"), "{error}");
    }

    #[test]
    fn block_scalars_and_folded_text() {
        let text = "id: blok\nname: Blok\nkind: policy\ncooldown_s: 2.5\ndescription: >-\n  Eerste regel\n  tweede regel\n\n  nieuwe alinea\nnodes:\n- id: a1\n  type: notify\n  args:\n    message: |-\n      regel een\n      regel twee\n";
        // notify is een event-actie, maar tasks_from_yaml valideert alleen het
        // taakmodel; de kaartcatalogus controleert de API daarna.
        let tasks = tasks_from_yaml(text).unwrap();
        assert_eq!(
            tasks[0].description,
            "Eerste regel tweede regel\nnieuwe alinea"
        );
        assert_eq!(
            tasks[0].nodes[0].args["message"],
            json!("regel een\nregel twee")
        );
        assert_eq!(tasks[0].cooldown_s, 2.5);
    }
}
