//! Evaluatie en omzetting van taken naar besturing.
//!
//! Rust-port van `hems/core/tasks/evaluator.py`. Deterministisch en zonder
//! I/O: de runtime levert een `TaskContext`, krijgt een `TaskStep` terug en
//! past die toe.
//!
//! * Een beleidstaak wordt elke ronde opnieuw geëvalueerd; vervalt de
//!   voorwaarde, dan vervalt de actie automatisch.
//! * Grenzen (stroom, prijs, vermogen) stapelen: de strengste wint.
//! * Tegenstrijdige standen worden door prioriteit beslist; de verliezer staat
//!   als "overruled" in de trace.
//! * Ontbrekende data blokkeert een actie; er wordt nooit op een aanname
//!   ingegrepen.

use crate::tasks::cards::{get_card, parse_task_time};
use crate::tasks::context::TaskContext;
use crate::tasks::evaluate::{
    changed_edge, evaluate_condition, falling_edge, python_string, rising_edge, trigger_signal,
    value_number,
};
use crate::tasks::models::{Port, Task, TaskCard, TaskKind, TaskNode};
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Laadmoment-actief blijft minimaal deze tijd actief nadat de meting wegvalt.
pub const CHARGING_RELEASE_GRACE_S: f64 = 120.0;

#[derive(Debug, Clone)]
pub struct TaskLimits {
    pub ev_min_current_a: f64,
    pub ev_max_current_a: f64,
    pub battery_max_charge_w: f64,
    pub battery_max_discharge_w: f64,
}

impl Default for TaskLimits {
    fn default() -> Self {
        Self {
            ev_min_current_a: 6.0,
            ev_max_current_a: 16.0,
            battery_max_charge_w: 5000.0,
            battery_max_discharge_w: 5000.0,
        }
    }
}

/// Aangehouden besturing die de engine moet respecteren.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TaskOverrides {
    pub ev_max_current_a: Option<f64>,
    pub ev_pause: bool,
    pub battery_mode: Option<String>,
    pub battery_power_w: Option<f64>,
    pub battery_block_discharge: bool,
    pub hp_on: Option<bool>,
    pub plug_holds: BTreeMap<String, bool>,
    #[serde(skip)]
    pub sources: BTreeMap<String, Vec<String>>,
}

impl TaskOverrides {
    pub fn active(&self) -> bool {
        self.ev_max_current_a.is_some()
            || self.ev_pause
            || self.battery_mode.is_some()
            || self.battery_block_discharge
            || self.hp_on.is_some()
            || !self.plug_holds.is_empty()
    }
}

/// Randvoorwaarden voor de volgende planner-solve.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PlannerIntents {
    pub ev_battery_support: Option<bool>,
    pub battery_grid_charge: Option<bool>,
    pub battery_max_charge_price_eur_kwh: Option<f64>,
    pub battery_reserve_pct: Option<f64>,
    pub battery_reserve_until: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub sources: BTreeMap<String, Vec<String>>,
}

impl PlannerIntents {
    pub fn active(&self) -> bool {
        self.ev_battery_support.is_some()
            || self.battery_grid_charge.is_some()
            || self.battery_max_charge_price_eur_kwh.is_some()
            || self.battery_reserve_pct.is_some()
    }
}

/// Eenmalige actie die de runtime direct uitvoert.
#[derive(Debug, Clone)]
pub struct TaskEvent {
    pub task_id: String,
    pub task_name: String,
    pub card: TaskCard,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TaskTrace {
    pub task_id: String,
    pub name: String,
    pub kind: TaskKind,
    pub matched: Option<bool>,
    pub trigger: String,
    pub fired: bool,
    pub failed: Vec<String>,
    pub applied: Vec<String>,
    pub overruled: Vec<String>,
    pub path: Vec<Value>,
    pub reached_action: bool,
    pub unknown: bool,
    pub error: String,
}

#[derive(Debug, Clone, Default)]
pub struct TaskStep {
    pub overrides: TaskOverrides,
    pub planner: PlannerIntents,
    pub events: Vec<TaskEvent>,
    pub traces: Vec<TaskTrace>,
    pub warnings: Vec<String>,
    pub at: Option<DateTime<Utc>>,
}

impl TaskStep {
    pub fn trace(&self, task_id: &str) -> Option<&TaskTrace> {
        self.traces.iter().find(|trace| trace.task_id == task_id)
    }
}

#[derive(Debug, Clone, Default)]
struct TriggerState {
    initialized: bool,
    signal: Value,
    last_interval: Option<i64>,
    fired_on: Option<NaiveDate>,
}

/// Houdt de minimale toestand bij die nodig is voor randen en dwell.
#[derive(Debug, Default)]
pub struct TaskStateStore {
    triggers: HashMap<(String, String), TriggerState>,
    condition_since: HashMap<(String, String), DateTime<Utc>>,
    condition_latched: HashSet<(String, String)>,
    condition_release_since: HashMap<(String, String), DateTime<Utc>>,
    last_run: HashMap<String, DateTime<Utc>>,
}

fn fmt_g(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn text_arg(args: &Map<String, Value>, key: &str) -> String {
    match args.get(key) {
        Some(Value::Null) | None => String::new(),
        Some(value) => python_string(value),
    }
}

fn num_arg(args: &Map<String, Value>, key: &str) -> Option<f64> {
    value_number(args.get(key))
}

fn source(sources: &BTreeMap<String, Vec<String>>, key: &str) -> String {
    sources
        .get(key)
        .and_then(|names| names.first())
        .cloned()
        .unwrap_or_else(|| "een andere taak".to_string())
}

/// Korte Nederlandse omschrijving van een actie voor de trace.
pub fn describe_action(card_type: &str, args: &Map<String, Value>) -> String {
    match card_type {
        "ev_set_current" => format!("EV-stroom ≤ {} A", fmt_g(num_arg(args, "a").unwrap_or(0.0))),
        "ev_pause" => "EV pauzeren".to_string(),
        "battery_hold" => "accu op 0 W".to_string(),
        "battery_set_power" => format!("accu naar {} W", fmt_g(num_arg(args, "w").unwrap_or(0.0))),
        "battery_no_discharge" => "accu mag niet ontladen".to_string(),
        "hp_set_on" => format!("warmtepomp {}", text_arg(args, "on")),
        "ev_battery_support" => {
            if text_arg(args, "allowed") == "yes" {
                "accu mag auto ondersteunen".to_string()
            } else {
                "accu mag auto niet ondersteunen".to_string()
            }
        }
        "battery_grid_charge" => {
            if text_arg(args, "allowed") == "yes" {
                "netladen accu toe".to_string()
            } else {
                "netladen accu uit".to_string()
            }
        }
        "battery_max_charge_price" => format!(
            "max. acculaadprijs {} ct/kWh",
            fmt_g(num_arg(args, "ct").unwrap_or(0.0))
        ),
        "battery_reserve_until" => format!(
            "accu ≥ {}% tot {}",
            fmt_g(num_arg(args, "pct").unwrap_or(0.0)),
            text_arg(args, "time")
        ),
        "notify" => "melding sturen".to_string(),
        "plug_set_on" => format!("stekker {}", text_arg(args, "on")),
        "plug_hold" => format!("apparaat {} houden", text_arg(args, "on")),
        "asset_set_power" => format!("apparaat naar {} W", fmt_g(num_arg(args, "w").unwrap_or(0.0))),
        other => other.to_string(),
    }
}

/// Korte Nederlandse omschrijving van een voorwaarde voor de trace.
pub fn describe_condition(card_type: &str, args: &Map<String, Value>, negate: bool) -> String {
    let label = get_card(card_type)
        .map(|spec| spec.label.clone())
        .unwrap_or_else(|| card_type.to_string());
    let detail = match card_type {
        "price_is_above" | "price_is_below" => {
            format!("{} ct", fmt_g(num_arg(args, "ct").unwrap_or(0.0)))
        }
        "battery_soc_above" | "battery_soc_below" | "ev_soc_above" | "ev_soc_below" => {
            format!("{}%", fmt_g(num_arg(args, "pct").unwrap_or(0.0)))
        }
        "time_window" => format!(
            "{}-{}",
            text_arg(args, "start"),
            text_arg(args, "end")
        ),
        "charging_active" => {
            let mode = text_arg(args, "mode");
            match mode.as_str() {
                "ev" => "EV".to_string(),
                "battery" => "accu".to_string(),
                "either" => "EV of accu".to_string(),
                "both" => "EV én accu".to_string(),
                _ => mode,
            }
        }
        _ => String::new(),
    };
    let text = if detail.is_empty() {
        label.to_lowercase()
    } else {
        format!("{} ({detail})", label.to_lowercase())
    };
    if negate {
        format!("niet ({text})")
    } else {
        text
    }
}

fn trigger_text(card: &TaskNode) -> String {
    get_card(&card.card_type)
        .map(|spec| spec.label.to_lowercase())
        .unwrap_or_else(|| card.card_type.clone())
}

impl TaskStateStore {
    pub fn reset(&mut self) {
        self.triggers.clear();
        self.condition_since.clear();
        self.condition_latched.clear();
        self.condition_release_since.clear();
        self.last_run.clear();
    }

    pub fn forget(&mut self, task_id: &str) {
        self.triggers.retain(|(id, _), _| id != task_id);
        self.condition_since.retain(|(id, _), _| id != task_id);
        self.condition_latched.retain(|(id, _)| id != task_id);
        self.condition_release_since.retain(|(id, _), _| id != task_id);
        self.last_run.remove(task_id);
    }

    pub fn last_trigger_state(&self, task_id: &str, card_id: &str) -> Value {
        self.triggers
            .get(&(task_id.to_string(), card_id.to_string()))
            .map(|state| state.signal.clone())
            .unwrap_or(Value::Null)
    }

    pub fn step(
        &mut self,
        tasks: &[Task],
        ctx: &TaskContext,
        limits: &TaskLimits,
        tz: Tz,
    ) -> TaskStep {
        let mut step = TaskStep {
            at: Some(ctx.now),
            ..Default::default()
        };
        let mut ordered: Vec<&Task> = tasks.iter().filter(|task| task.enabled).collect();
        ordered.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
        for task in ordered {
            match self.run_task(task, ctx, limits, tz, &mut step) {
                Ok(()) => {}
                Err(err) => {
                    step.traces.push(TaskTrace {
                        task_id: task.id.clone(),
                        name: task.name.clone(),
                        kind: task.kind,
                        error: format!("Fout: {err}"),
                        ..Default::default()
                    });
                    step.warnings
                        .push(format!("Taak '{}' kon niet worden geëvalueerd: {err}", task.name));
                }
            }
        }
        step.traces.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        step
    }

    fn run_task(
        &mut self,
        task: &Task,
        ctx: &TaskContext,
        limits: &TaskLimits,
        _tz: Tz,
        step: &mut TaskStep,
    ) -> anyhow::Result<()> {
        let mut trace = TaskTrace {
            task_id: task.id.clone(),
            name: task.name.clone(),
            kind: task.kind,
            ..Default::default()
        };
        if task.kind == TaskKind::Event {
            let Some(trigger) = task.trigger_node() else {
                trace.error = "geen 'Als'-kaart".to_string();
                step.traces.push(trace);
                return Ok(());
            };
            let (fired, trigger_label) = self.trigger(task, trigger, ctx)?;
            trace.trigger = trigger_label;
            trace.fired = fired;
            if !fired {
                step.traces.push(trace);
                return Ok(());
            }
            if let Some(last) = self.last_run.get(&task.id) {
                if ((ctx.now - *last).num_milliseconds() as f64) / 1000.0 < task.cooldown_s {
                    trace.fired = false;
                    trace.failed.push("cooldown actief".to_string());
                    step.traces.push(trace);
                    return Ok(());
                }
            }
            self.walk(task, trigger, ctx, limits, &mut trace, step)?;
            trace.matched = Some(true);
            if !trace.reached_action {
                trace.matched = if trace.unknown { None } else { Some(false) };
            }
            if trace.reached_action {
                self.last_run.insert(task.id.clone(), ctx.now);
            }
            step.traces.push(trace);
            return Ok(());
        }
        for root in task.roots() {
            self.walk(task, root, ctx, limits, &mut trace, step)?;
        }
        trace.matched = Some(true);
        if !trace.reached_action {
            trace.matched = if trace.unknown { None } else { Some(false) };
        }
        step.traces.push(trace);
        Ok(())
    }

    fn walk(
        &mut self,
        task: &Task,
        start: &TaskNode,
        ctx: &TaskContext,
        limits: &TaskLimits,
        trace: &mut TaskTrace,
        step: &mut TaskStep,
    ) -> anyhow::Result<()> {
        let mut node: Option<&TaskNode> = Some(start);
        let mut visited: HashSet<String> = HashSet::new();
        while let Some(current) = node {
            if visited.contains(&current.id) {
                break;
            }
            visited.insert(current.id.clone());
            let spec = get_card(&current.card_type);
            let role = spec.map(|spec| spec.kind.as_str()).unwrap_or("unknown");
            let label = spec
                .map(|spec| spec.label.clone())
                .unwrap_or_else(|| current.card_type.clone());
            match role {
                "trigger" => {
                    trace.path.push(json!({
                        "node_id": current.id,
                        "type": current.card_type,
                        "label": label,
                        "role": "trigger",
                    }));
                    node = task.outgoing(&current.id, Port::Next);
                }
                "condition" => {
                    let result = self.evaluate_condition_state(task, current, ctx);
                    let port = match result {
                        Some(true) => Port::True,
                        Some(false) => Port::False,
                        None => Port::Error,
                    };
                    let description =
                        describe_condition(&current.card_type, &current.args, current.negate);
                    trace.path.push(json!({
                        "node_id": current.id,
                        "type": current.card_type,
                        "label": description,
                        "role": "condition",
                        "result": result,
                        "port": port.as_str(),
                    }));
                    let target = task.outgoing(&current.id, port);
                    if result.is_none() {
                        trace.unknown = true;
                    }
                    if target.is_none() {
                        if result == Some(false) {
                            trace.failed.push(format!("niet waar: {description}"));
                        } else if result.is_none() {
                            trace.failed.push(format!("onbekend: {description}"));
                        }
                    }
                    node = target;
                }
                "action" => {
                    trace.reached_action = true;
                    trace.path.push(json!({
                        "node_id": current.id,
                        "type": current.card_type,
                        "label": label,
                        "role": "action",
                    }));
                    if task.kind == TaskKind::Event {
                        if spec.and_then(|spec| spec.effect.as_deref()) == Some("event") {
                            step.events.push(TaskEvent {
                                task_id: task.id.clone(),
                                task_name: task.name.clone(),
                                card: current.as_card(),
                            });
                            trace
                                .applied
                                .push(describe_action(&current.card_type, &current.args));
                        } else {
                            trace.failed.push(format!(
                                "actie '{}' hoort niet in een gebeurtenistaak",
                                current.card_type
                            ));
                        }
                    } else {
                        match spec.and_then(|spec| spec.effect.as_deref()) {
                            Some("sustained") => {
                                Self::apply_sustained(
                                    task,
                                    current,
                                    trace,
                                    &mut step.overrides,
                                    limits,
                                );
                            }
                            Some("planner") => {
                                Self::apply_planner(
                                    task,
                                    current,
                                    trace,
                                    &mut step.planner,
                                    ctx,
                                );
                            }
                            _ => trace.failed.push(format!(
                                "actie '{}' hoort niet in een beleidstaak",
                                current.card_type
                            )),
                        }
                    }
                    node = task.outgoing(&current.id, Port::Next);
                }
                _ => {
                    trace
                        .failed
                        .push(format!("onbekende kaart '{}'", current.card_type));
                    node = None;
                }
            }
        }
        Ok(())
    }

    fn evaluate_condition_state(
        &mut self,
        task: &Task,
        node: &TaskNode,
        ctx: &TaskContext,
    ) -> Option<bool> {
        let mut raw = evaluate_condition(&node.as_card(), ctx);
        if node.negate && raw.is_some() {
            raw = raw.map(|value| !value);
        }
        let key = (task.id.clone(), node.id.clone());
        let dwell = node.for_s.unwrap_or(0.0).max(0.0);
        let grace = if node.card_type == "charging_active" {
            CHARGING_RELEASE_GRACE_S
        } else {
            0.0
        };
        if raw == Some(true) {
            self.condition_release_since.remove(&key);
            let since = *self.condition_since.entry(key.clone()).or_insert(ctx.now);
            let elapsed = (((ctx.now - since).num_milliseconds() as f64) / 1000.0).max(0.0);
            if elapsed + 1e-6 >= dwell {
                self.condition_latched.insert(key);
                return Some(true);
            }
            return Some(false);
        }
        if grace > 0.0 && self.condition_latched.contains(&key) {
            let release_since = *self.condition_release_since.entry(key.clone()).or_insert(ctx.now);
            if (((ctx.now - release_since).num_milliseconds() as f64) / 1000.0) + 1e-6 < grace {
                return Some(true);
            }
            self.condition_latched.remove(&key);
            self.condition_release_since.remove(&key);
            self.condition_since.remove(&key);
            return raw;
        }
        self.condition_since.remove(&key);
        self.condition_release_since.remove(&key);
        raw
    }

    fn trigger(
        &mut self,
        task: &Task,
        node: &TaskNode,
        ctx: &TaskContext,
    ) -> anyhow::Result<(bool, String)> {
        let key = (task.id.clone(), node.id.clone());
        if node.card_type == "schedule_daily" {
            let state = self.triggers.entry(key).or_default();
            return Ok(Self::schedule_daily(node, ctx, state));
        }
        if node.card_type == "schedule_interval" {
            let state = self.triggers.entry(key).or_default();
            return Ok(Self::schedule_interval(node, ctx, state));
        }
        let state = self.triggers.entry(key).or_default();
        let current = trigger_signal(&node.as_card(), ctx);
        let previous = state.signal.clone();
        let mut fired = false;
        if state.initialized {
            fired = match node.card_type.as_str() {
                "ev_disconnected" | "ev_charging_stopped" => falling_edge(&previous, &current),
                "new_plan" | "price_level_changed" => {
                    let mut edge = changed_edge(&previous, &current);
                    if node.card_type == "price_level_changed" {
                        let target = text_arg(&node.args, "level");
                        edge = edge
                            && (target == "any" || current.as_str() == Some(target.as_str()));
                    }
                    edge
                }
                _ => rising_edge(&previous, &current),
            };
        }
        state.signal = current;
        state.initialized = true;
        Ok((fired, trigger_text(node)))
    }

    fn schedule_daily(
        node: &TaskNode,
        ctx: &TaskContext,
        state: &mut TriggerState,
    ) -> (bool, String) {
        let time_text = text_arg(&node.args, "time");
        let Ok((hour, minute)) = parse_task_time(&time_text) else {
            return (false, "ongeldige tijd".to_string());
        };
        let local = ctx.local;
        let today = local.date_naive();
        let target = today
            .and_hms_opt(hour, minute, 0)
            .and_then(|naive| local.timezone().from_local_datetime(&naive).single())
            .unwrap_or(local);
        if state.fired_on.is_none() {
            state.fired_on = Some(if local >= target {
                today
            } else {
                today - Duration::days(1)
            });
        }
        if local >= target && state.fired_on < Some(today) {
            state.fired_on = Some(today);
            return (true, format!("elke dag om {time_text}"));
        }
        (false, format!("elke dag om {time_text}"))
    }

    fn schedule_interval(
        node: &TaskNode,
        ctx: &TaskContext,
        state: &mut TriggerState,
    ) -> (bool, String) {
        let raw = num_arg(&node.args, "minutes")
            .filter(|value| *value != 0.0)
            .unwrap_or(15.0) as i64;
        let minutes = raw.max(1);
        let interval = minutes * 60;
        let slot = ctx.now.timestamp().div_euclid(interval);
        let text = format!("elke {minutes} minuten");
        match state.last_interval {
            None => {
                state.last_interval = Some(slot);
                (false, text)
            }
            Some(previous) if previous != slot => {
                state.last_interval = Some(slot);
                (true, text)
            }
            Some(_) => (false, text),
        }
    }

    fn apply_sustained(
        task: &Task,
        card: &TaskNode,
        trace: &mut TaskTrace,
        overrides: &mut TaskOverrides,
        limits: &TaskLimits,
    ) {
        let kind = card.card_type.as_str();
        let args = &card.args;
        match kind {
            "ev_set_current" => {
                let Some(mut value) = num_arg(args, "a") else {
                    trace.failed.push("EV-stroom ontbreekt".to_string());
                    return;
                };
                value = value.max(0.0).min(limits.ev_max_current_a.max(0.0));
                if value > 0.0 && value < limits.ev_min_current_a {
                    value = limits.ev_min_current_a;
                }
                if overrides
                    .ev_max_current_a
                    .map(|current| value < current)
                    .unwrap_or(true)
                {
                    overrides.ev_max_current_a = Some(value);
                }
                overrides
                    .sources
                    .entry("ev_max_current_a".to_string())
                    .or_default()
                    .push(task.name.clone());
                trace.applied.push(describe_action(kind, args));
            }
            "ev_pause" => {
                overrides.ev_pause = true;
                overrides
                    .sources
                    .entry("ev_pause".to_string())
                    .or_default()
                    .push(task.name.clone());
                trace.applied.push(describe_action(kind, args));
            }
            "battery_hold" => {
                if overrides.battery_mode.is_none() {
                    overrides.battery_mode = Some("hold".to_string());
                    overrides.battery_power_w = Some(0.0);
                    overrides
                        .sources
                        .entry("battery_mode".to_string())
                        .or_default()
                        .push(task.name.clone());
                    trace.applied.push(describe_action(kind, args));
                } else {
                    trace.overruled.push(format!(
                        "accu-stand al door {}",
                        source(&overrides.sources, "battery_mode")
                    ));
                }
            }
            "battery_set_power" => {
                let Some(value) = num_arg(args, "w") else {
                    trace.failed.push("accuvermogen ontbreekt".to_string());
                    return;
                };
                let value = value.clamp(
                    -limits.battery_max_discharge_w.abs(),
                    limits.battery_max_charge_w.abs(),
                );
                if overrides.battery_mode.is_none() {
                    overrides.battery_mode = Some("setpoint".to_string());
                    overrides.battery_power_w = Some(value);
                    overrides
                        .sources
                        .entry("battery_mode".to_string())
                        .or_default()
                        .push(task.name.clone());
                    trace.applied.push(describe_action(kind, args));
                } else {
                    trace.overruled.push(format!(
                        "accu-stand al door {}",
                        source(&overrides.sources, "battery_mode")
                    ));
                }
            }
            "battery_no_discharge" => {
                overrides.battery_block_discharge = true;
                overrides
                    .sources
                    .entry("battery_block_discharge".to_string())
                    .or_default()
                    .push(task.name.clone());
                trace.applied.push(describe_action(kind, args));
            }
            "hp_set_on" => {
                let value = text_arg(args, "on") == "on";
                if overrides.hp_on.is_none() {
                    overrides.hp_on = Some(value);
                    overrides
                        .sources
                        .entry("hp_on".to_string())
                        .or_default()
                        .push(task.name.clone());
                    trace.applied.push(describe_action(kind, args));
                } else {
                    trace.overruled.push(format!(
                        "warmtepompstand al door {}",
                        source(&overrides.sources, "hp_on")
                    ));
                }
            }
            "plug_hold" => {
                let asset = text_arg(args, "asset");
                if asset.is_empty() {
                    trace.failed.push("apparaat ontbreekt".to_string());
                    return;
                }
                let value = text_arg(args, "on") == "on";
                let key = format!("plug:{asset}");
                if !overrides.plug_holds.contains_key(&asset) {
                    overrides.plug_holds.insert(asset, value);
                    overrides
                        .sources
                        .entry(key.clone())
                        .or_default()
                        .push(task.name.clone());
                    trace.applied.push(describe_action(kind, args));
                } else {
                    trace.overruled.push(format!(
                        "stand al door {}",
                        source(&overrides.sources, &key)
                    ));
                }
            }
            _ => trace
                .failed
                .push(format!("onbekende aangehouden actie '{kind}'")),
        }
    }

    fn apply_planner(
        task: &Task,
        card: &TaskNode,
        trace: &mut TaskTrace,
        planner: &mut PlannerIntents,
        ctx: &TaskContext,
    ) {
        let kind = card.card_type.as_str();
        let args = &card.args;
        match kind {
            "ev_battery_support" => {
                let allowed = text_arg(args, "allowed") == "yes";
                planner.ev_battery_support = Some(
                    planner
                        .ev_battery_support
                        .map(|existing| existing && allowed)
                        .unwrap_or(allowed),
                );
                planner
                    .sources
                    .entry("ev_battery_support".to_string())
                    .or_default()
                    .push(task.name.clone());
                trace.applied.push(describe_action(kind, args));
            }
            "battery_grid_charge" => {
                let allowed = text_arg(args, "allowed") == "yes";
                planner.battery_grid_charge = Some(
                    planner
                        .battery_grid_charge
                        .map(|existing| existing && allowed)
                        .unwrap_or(allowed),
                );
                planner
                    .sources
                    .entry("battery_grid_charge".to_string())
                    .or_default()
                    .push(task.name.clone());
                trace.applied.push(describe_action(kind, args));
            }
            "battery_max_charge_price" => {
                let Some(value) = num_arg(args, "ct") else {
                    trace.failed.push("laadprijs ontbreekt".to_string());
                    return;
                };
                let value = value.max(0.0) / 100.0;
                if planner.battery_max_charge_price_eur_kwh.is_none() {
                    planner.battery_max_charge_price_eur_kwh = Some(value);
                    planner
                        .sources
                        .entry("battery_max_charge_price".to_string())
                        .or_default()
                        .push(task.name.clone());
                    trace.applied.push(describe_action(kind, args));
                } else {
                    trace.overruled.push(format!(
                        "laadprijs al door {}",
                        source(&planner.sources, "battery_max_charge_price")
                    ));
                }
            }
            "battery_reserve_until" => {
                let Some(pct) = num_arg(args, "pct") else {
                    trace.failed.push("reserve ontbreekt".to_string());
                    return;
                };
                let Ok((hour, minute)) = parse_task_time(&text_arg(args, "time")) else {
                    trace.failed.push("ongeldige tijd".to_string());
                    return;
                };
                let local = ctx.local;
                let today = local.date_naive();
                let target = today
                    .and_hms_opt(hour, minute, 0)
                    .and_then(|naive| local.timezone().from_local_datetime(&naive).single())
                    .map(|value| {
                        if value <= local {
                            value + Duration::days(1)
                        } else {
                            value
                        }
                    })
                    .unwrap_or(local + Duration::days(1));
                if planner.battery_reserve_pct.is_none() {
                    planner.battery_reserve_pct = Some(pct.clamp(0.0, 100.0));
                    planner.battery_reserve_until = Some(target.with_timezone(&Utc));
                    planner
                        .sources
                        .entry("battery_reserve".to_string())
                        .or_default()
                        .push(task.name.clone());
                    trace.applied.push(describe_action(kind, args));
                } else {
                    trace.overruled.push(format!(
                        "reserve al door {}",
                        source(&planner.sources, "battery_reserve")
                    ));
                }
            }
            _ => trace
                .failed
                .push(format!("onbekende planneractie '{kind}'")),
        }
    }
}

fn iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false)
}

/// Leg uit welke route een taak nu zou lopen, zonder iets toe te passen.
pub fn explain_task(task: &Task, ctx: &TaskContext) -> Value {
    let mut nodes: Vec<Value> = Vec::new();
    let mut actions: Vec<String> = Vec::new();
    let mut trigger_info: Option<Value> = None;

    fn walk(
        task: &Task,
        start: &TaskNode,
        ctx: &TaskContext,
        nodes: &mut Vec<Value>,
        actions: &mut Vec<String>,
        trigger_info: &mut Option<Value>,
    ) {
        let mut node: Option<&TaskNode> = Some(start);
        let mut visited: HashSet<String> = HashSet::new();
        while let Some(current) = node {
            if visited.contains(&current.id) {
                break;
            }
            visited.insert(current.id.clone());
            let spec = get_card(&current.card_type);
            let role = spec.map(|spec| spec.kind.as_str()).unwrap_or("unknown");
            let label = spec
                .map(|spec| spec.label.clone())
                .unwrap_or_else(|| current.card_type.clone());
            match role {
                "trigger" => {
                    let signal = trigger_signal(&current.as_card(), ctx);
                    *trigger_info = Some(json!({
                        "card_id": current.id,
                        "type": current.card_type,
                        "label": trigger_text(current),
                        "signal": signal,
                    }));
                    nodes.push(json!({
                        "node_id": current.id,
                        "type": current.card_type,
                        "label": label,
                        "role": "trigger",
                    }));
                    node = task.outgoing(&current.id, Port::Next);
                }
                "condition" => {
                    let mut raw = evaluate_condition(&current.as_card(), ctx);
                    if current.negate && raw.is_some() {
                        raw = raw.map(|value| !value);
                    }
                    let port = match raw {
                        Some(true) => Port::True,
                        Some(false) => Port::False,
                        None => Port::Error,
                    };
                    nodes.push(json!({
                        "node_id": current.id,
                        "type": current.card_type,
                        "label": describe_condition(&current.card_type, &current.args, current.negate),
                        "role": "condition",
                        "result": raw,
                        "port": port.as_str(),
                        "for_s": current.for_s,
                    }));
                    node = task.outgoing(&current.id, port);
                }
                "action" => {
                    actions.push(describe_action(&current.card_type, &current.args));
                    nodes.push(json!({
                        "node_id": current.id,
                        "type": current.card_type,
                        "label": label,
                        "role": "action",
                    }));
                    node = task.outgoing(&current.id, Port::Next);
                }
                _ => {
                    nodes.push(json!({
                        "node_id": current.id,
                        "type": current.card_type,
                        "label": label,
                        "role": "unknown",
                    }));
                    node = None;
                }
            }
        }
    }

    if task.kind == TaskKind::Event {
        if let Some(trigger) = task.trigger_node() {
            walk(task, trigger, ctx, &mut nodes, &mut actions, &mut trigger_info);
        }
    } else {
        for root in task.roots() {
            walk(task, root, ctx, &mut nodes, &mut actions, &mut trigger_info);
        }
    }
    let matched: Option<bool> = if !actions.is_empty() {
        Some(true)
    } else if nodes.iter().any(|node| {
        node.get("role").and_then(Value::as_str) == Some("condition")
            && node.get("result").map(Value::is_null).unwrap_or(false)
    }) {
        None
    } else {
        Some(false)
    };
    let conditions: Vec<Value> = nodes
        .iter()
        .filter(|node| node.get("role").and_then(Value::as_str) == Some("condition"))
        .cloned()
        .collect();
    json!({
        "task_id": task.id,
        "name": task.name,
        "kind": task.kind.as_str(),
        "matched": matched,
        "nodes": nodes,
        "conditions": conditions,
        "trigger": trigger_info.unwrap_or(Value::Null),
        "actions": actions,
        "at": iso(ctx.now),
    })
}
