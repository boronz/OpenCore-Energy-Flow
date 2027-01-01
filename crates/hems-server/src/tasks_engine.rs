//! Runtime voor gebruikersTaken: port van `hems/runtime/tasks_engine.py`.
//!
//! De engine bouwt de context, evaluateert de taken en houdt status, sporen
//! en meldingen bij. Het toepassen van de resulterende overrides/planner-
//! intents en hardware-commando's op de rest van de runtime volgt in de
//! volgende fase.

use crate::state::AppState;
use chrono::{DateTime, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    HouseState, Plan, PriceSeries, SafetyStatus, StrategyName,
};
use hems_core::tasks::{
    build_context, get_card, is_available, task_capabilities, validate_task, Task,
    TaskCapabilities, TaskContext, TaskLimits, TaskStateStore, TaskStep, TaskTrace,
};
use hems_core::timeutil::tz_or;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};

/// Port van `_task_errors`: catalogusvalidatie plus beschikbaarheid van de
/// benodigde installatieonderdelen.
pub fn task_errors(task: &Task, config: &HemsConfig, capabilities: &TaskCapabilities) -> Vec<String> {
    let mut errors = validate_task(task, &config.assets);
    let mut missing: Vec<&str> = Vec::new();
    for node in &task.nodes {
        let Some(spec) = get_card(&node.card_type) else {
            continue;
        };
        if !is_available(spec, capabilities) {
            missing.push(spec.label.as_str());
        }
    }
    if !missing.is_empty() {
        missing.sort();
        missing.dedup();
        errors.push(format!(
            "deze installatie mist de benodigde onderdelen voor: {}",
            missing.join(", ")
        ));
    }
    errors
}

pub fn capabilities(config: &HemsConfig) -> TaskCapabilities {
    task_capabilities(
        &config.assets,
        config.ev.enabled,
        config.battery.enabled,
        config.heat_pump.enabled,
        false,
    )
}

/// Port van `_public_task`: taak-JSON plus `valid` en `errors`.
pub fn public_task(task: &Task, config: &HemsConfig, capabilities: &TaskCapabilities) -> Value {
    let errors = task_errors(task, config, capabilities);
    let mut payload = serde_json::to_value(task).unwrap_or(Value::Null);
    if let Some(object) = payload.as_object_mut() {
        object.insert("valid".to_string(), json!(errors.is_empty()));
        object.insert("errors".to_string(), json!(errors));
    }
    payload
}

fn semantic_task(value: &Value) -> Value {
    let mut clone = value.clone();
    if let Some(nodes) = clone.get_mut("nodes").and_then(Value::as_array_mut) {
        for node in nodes {
            if let Some(object) = node.as_object_mut() {
                object.remove("x");
                object.remove("y");
            }
        }
    }
    clone
}

fn fingerprint(items: &[Value]) -> String {
    let semantic: Vec<Value> = items.iter().map(semantic_task).collect();
    let text = serde_json::to_string(&semantic).unwrap_or_default();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Port van `TasksEngine`.
pub struct TasksEngine {
    pub state: TaskStateStore,
    pub step: TaskStep,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub notifications: VecDeque<Value>,
    pub tasks: Vec<Task>,
    fingerprint: String,
    last_overrides: Option<String>,
    last_planner: Option<String>,
    disabled_prev: bool,
    failures: HashMap<String, i64>,
    blocked: HashSet<String>,
}

impl Default for TasksEngine {
    fn default() -> Self {
        Self {
            state: TaskStateStore::default(),
            step: TaskStep::default(),
            errors: Vec::new(),
            warnings: Vec::new(),
            notifications: VecDeque::new(),
            tasks: Vec::new(),
            fingerprint: String::new(),
            last_overrides: None,
            last_planner: None,
            disabled_prev: true,
            failures: HashMap::new(),
            blocked: HashSet::new(),
        }
    }
}

pub struct TasksTick {
    pub step: TaskStep,
    pub overrides_changed: bool,
    pub planner_changed: bool,
    pub was_disabled: bool,
}

impl TasksEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reload(&mut self, config: &HemsConfig) {
        let items = config.tasks.items.clone();
        self.errors = Vec::new();
        self.warnings = Vec::new();
        let print = fingerprint(&items);
        if print != self.fingerprint {
            self.state.reset();
            self.fingerprint = print;
            self.last_overrides = None;
            self.last_planner = None;
            self.failures.clear();
            self.blocked.clear();
        }
        let max_tasks = config.tasks.max_tasks.max(1) as usize;
        if items.len() > max_tasks {
            self.errors.push(format!(
                "Maximaal {max_tasks} taken toegestaan; {} taken zijn niet geladen.",
                items.len() - max_tasks
            ));
        }
        let caps = capabilities(config);
        let mut valid: Vec<Task> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let task = match Task::parse(item.clone()) {
                Ok(task) => task,
                Err(err) => {
                    self.errors.push(format!("Taak {}: {err}", index + 1));
                    continue;
                }
            };
            if index >= max_tasks {
                continue;
            }
            let mut problems = task_errors(&task, config, &caps);
            if !problems.is_empty() {
                self.errors
                    .push(format!("Taak '{}': {}", task.name, problems.join("; ")));
                continue;
            }
            // De catalogusbeschikbaarheid is al in task_errors verwerkt.
            problems.clear();
            valid.push(task);
        }
        self.tasks = valid;
    }

    /// Port van `TasksEngine.tick`.
    pub fn tick(
        &mut self,
        config: &HemsConfig,
        house: &HouseState,
        plan: Option<&Plan>,
        prices: Option<&PriceSeries>,
        safety: &SafetyStatus,
        now: DateTime<Utc>,
    ) -> TasksTick {
        if !config.features.tasks {
            let was_disabled = !self.disabled_prev;
            self.disabled_prev = true;
            self.step = TaskStep::default();
            self.last_overrides = None;
            self.last_planner = None;
            return TasksTick {
                step: TaskStep::default(),
                overrides_changed: was_disabled,
                planner_changed: false,
                was_disabled: true,
            };
        }
        self.disabled_prev = false;
        if self.tasks.is_empty() && self.errors.is_empty() {
            self.reload(config);
        }
        let tz = tz_or(&config.site.timezone);
        let context = build_context(
            now,
            tz,
            house,
            plan,
            prices,
            safety,
            &config.ev.mode,
            config.grid.fuse_a,
            config.grid.phases,
        );
        let planner_off = config.optimizer.strategy == StrategyName::Off;
        let active: Vec<Task> = self
            .tasks
            .iter()
            .filter(|task| {
                !self.blocked.contains(&task.id) && (!planner_off || task.run_without_planner)
            })
            .cloned()
            .collect();
        let limits = Self::limits(config, house);
        let step = self.state.step(&active, &context, &limits, tz);
        let overrides_signature = serde_json::to_string(&step.overrides).unwrap_or_default();
        let planner_signature = serde_json::to_string(&step.planner).unwrap_or_default();
        let overrides_changed = self.last_overrides.as_deref() != Some(overrides_signature.as_str());
        let planner_changed = self.last_planner.as_deref() != Some(planner_signature.as_str());
        self.last_overrides = Some(overrides_signature);
        self.last_planner = Some(planner_signature);
        for warning in &step.warnings {
            if !self.warnings.contains(warning) {
                self.warnings.push(warning.clone());
            }
        }
        let len = self.warnings.len();
        if len > 20 {
            self.warnings = self.warnings.split_off(len - 20);
        }
        self.step = step.clone();
        TasksTick {
            step,
            overrides_changed,
            planner_changed,
            was_disabled: false,
        }
    }

    fn limits(config: &HemsConfig, house: &HouseState) -> TaskLimits {
        let battery = house.battery.as_ref();
        TaskLimits {
            ev_min_current_a: config.ev.min_current_a.max(0.0),
            ev_max_current_a: config.ev.max_current_a.max(0.0),
            battery_max_charge_w: battery
                .map(|b| b.max_charge_w)
                .unwrap_or(config.battery.max_charge_w)
                .max(0.0),
            battery_max_discharge_w: battery
                .map(|b| b.max_discharge_w)
                .unwrap_or(config.battery.max_discharge_w)
                .max(0.0),
        }
    }

    pub fn record_failure(&mut self, task_id: &str, message: &str) {
        let count = self.failures.get(task_id).copied().unwrap_or(0) + 1;
        self.failures.insert(task_id.to_string(), count);
        if count >= 5 && !self.blocked.contains(task_id) {
            self.blocked.insert(task_id.to_string());
            let name = self
                .task(task_id)
                .map(|task| task.name.clone())
                .unwrap_or_else(|| task_id.to_string());
            self.warnings.push(format!(
                "Taak '{name}' is gestopt na vijf mislukte opdrachten: {message}"
            ));
        }
    }

    pub fn record_success(&mut self, task_id: &str) {
        self.failures.remove(task_id);
    }

    /// Voeg een melding toe (maximaal 50, nieuwste eerst) en geef hem terug.
    pub fn notify(&mut self, task_id: &str, task_name: &str, message: &str, level: &str) -> Value {
        let payload = json!({
            "task_id": task_id,
            "task": task_name,
            "message": message,
            "level": level,
            "at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false),
        });
        if self.notifications.len() >= 50 {
            self.notifications.pop_back();
        }
        self.notifications.push_front(payload.clone());
        payload
    }

    pub fn trace(&self, task_id: &str) -> Option<&TaskTrace> {
        self.step.trace(task_id)
    }

    pub fn task(&self, task_id: &str) -> Option<&Task> {
        self.tasks.iter().find(|task| task.id == task_id)
    }

    /// Port van `TasksEngine.status`.
    pub fn status(&self, config: &HemsConfig) -> Value {
        let active: Vec<Value> = self
            .step
            .traces
            .iter()
            .filter(|trace| {
                trace.matched == Some(true) && trace.kind == hems_core::tasks::TaskKind::Policy
            })
            .map(|trace| json!({"task_id": trace.task_id, "name": trace.name}))
            .collect();
        let overrides = &self.step.overrides;
        let planner = &self.step.planner;
        let mut blocked: Vec<&String> = self.blocked.iter().collect();
        blocked.sort();
        let notifications: Vec<Value> = self.notifications.iter().take(20).cloned().collect();
        json!({
            "enabled": config.features.tasks,
            "interval_s": config.tasks.interval_s.max(1.0),
            "count": config.tasks.items.len(),
            "valid_count": self.tasks.len(),
            "active": active,
            "overrides": {
                "ev_max_current_a": overrides.ev_max_current_a,
                "ev_pause": overrides.ev_pause,
                "battery_mode": overrides.battery_mode,
                "battery_power_w": overrides.battery_power_w,
                "battery_block_discharge": overrides.battery_block_discharge,
                "hp_on": overrides.hp_on,
                "plug_holds": overrides.plug_holds,
            },
            "planner": {
                "ev_battery_support": planner.ev_battery_support,
                "battery_grid_charge": planner.battery_grid_charge,
                "battery_max_charge_price_eur_kwh": planner.battery_max_charge_price_eur_kwh,
                "battery_reserve_pct": planner.battery_reserve_pct,
                "battery_reserve_until": planner.battery_reserve_until.map(|value| value.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false)),
            },
            "errors": self.errors,
            "warnings": self.warnings,
            "blocked": blocked,
            "traces": self.step.traces,
            "notifications": notifications,
            "at": self.step.at.map(|value| value.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false)),
        })
    }

    /// Beperk de `unused`-waarschuwing voor de teller die in de volgende fase
    /// (foutopvang bij hardware-events) gebruikt wordt.
    #[allow(dead_code)]
    pub fn failure_count(&self, task_id: &str) -> i64 {
        self.failures.get(task_id).copied().unwrap_or(0)
    }
}

/// Bouw de context voor `/api/tasks/test` en de takenlus.
pub async fn build_task_context(state: &AppState, now: DateTime<Utc>) -> TaskContext {
    let (config, house, plan, prices, safety) = {
        let core = state.core.read().await;
        (
            core.config.clone(),
            core.house.clone(),
            core.plan.clone(),
            core.prices.clone(),
            core.safety_status.clone(),
        )
    };
    let tz = tz_or(&config.site.timezone);
    build_context(
        now,
        tz,
        &house,
        plan.as_ref(),
        prices.as_ref(),
        &safety,
        &config.ev.mode,
        config.grid.fuse_a,
        config.grid.phases,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_task() -> HemsConfig {
        let mut config = HemsConfig::default();
        config.assets = serde_json::from_value(json!([
            {"id": "ev", "name": "EV", "kind": "ev_charger", "adapter": "sim", "enabled": true, "capabilities": []},
            {"id": "battery", "name": "Accu", "kind": "battery", "adapter": "sim", "enabled": true, "capabilities": ["set_power"]}
        ]))
        .unwrap();
        config.battery.enabled = true;
        config.ev.enabled = true;
        config.tasks.items = vec![json!({
            "id": "test_battery",
            "name": "Test accu vasthouden",
            "kind": "policy",
            "enabled": true,
            "priority": 50,
            "nodes": [
                {"id": "c1", "type": "grid_dlb_active", "args": {}, "negate": true},
                {"id": "a1", "type": "battery_hold", "args": {}}
            ],
            "edges": [{"source": "c1", "port": "true", "target": "a1"}]
        })];
        config
    }

    #[test]
    fn reload_tick_and_status_evaluate_policy_tasks() {
        let config = config_with_task();
        let mut engine = TasksEngine::new();
        engine.reload(&config);
        assert!(engine.errors.is_empty(), "{:?}", engine.errors);
        assert_eq!(engine.tasks.len(), 1);
        let house = HouseState::default();
        let safety: SafetyStatus = serde_json::from_value(json!({})).unwrap();
        let now = DateTime::parse_from_rfc3339("2027-01-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let tick = engine.tick(&config, &house, None, None, &safety, now);
        assert!(tick.overrides_changed);
        assert_eq!(tick.step.overrides.battery_mode.as_deref(), Some("hold"));
        assert_eq!(tick.step.overrides.battery_power_w, Some(0.0));
        let trace = tick.step.trace("test_battery").expect("trace");
        assert_eq!(trace.matched, Some(true));
        assert_eq!(trace.applied, vec!["accu op 0 W".to_string()]);
        let status = engine.status(&config);
        assert_eq!(status["valid_count"], json!(1));
        assert_eq!(status["overrides"]["battery_mode"], json!("hold"));
        assert_eq!(status["active"][0]["task_id"], json!("test_battery"));
        // Tweede tick met dezelfde stand: geen wijziging meer.
        let tick2 = engine.tick(&config, &house, None, None, &safety, now);
        assert!(!tick2.overrides_changed);
        assert!(!tick2.planner_changed);
    }

    #[test]
    fn disabled_tasks_do_not_evaluate_and_reset_step() {
        let mut config = config_with_task();
        config.features.tasks = false;
        let mut engine = TasksEngine::new();
        engine.reload(&config);
        let house = HouseState::default();
        let safety: SafetyStatus = serde_json::from_value(json!({})).unwrap();
        let now = Utc::now();
        let tick = engine.tick(&config, &house, None, None, &safety, now);
        assert!(tick.was_disabled);
        assert!(tick.step.traces.is_empty());
        assert!(tick.step.overrides.battery_mode.is_none());
        let status = engine.status(&config);
        assert_eq!(status["enabled"], json!(false));
    }

    #[test]
    fn notifications_are_newest_first_and_capped() {
        let mut engine = TasksEngine::new();
        for index in 0..55 {
            engine.notify("t", "Taak", &format!("melding {index}"), "info");
        }
        assert_eq!(engine.notifications.len(), 50);
        assert_eq!(engine.notifications.front().unwrap()["message"], json!("melding 54"));
        assert_eq!(engine.notifications.back().unwrap()["message"], json!("melding 5"));
    }

    #[test]
    fn invalid_task_is_reported_and_not_loaded() {
        let mut config = config_with_task();
        config.tasks.items[0]["nodes"][1]["type"] = json!("onbekend_kaarttype");
        // Extra geldige actie zodat de graafstructuur zelf klopt en de
        // onbekende kaart door de catalogusvalidatie wordt gemeld.
        config.tasks.items[0]["nodes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": "a2", "type": "ev_pause", "args": {}}));
        let mut engine = TasksEngine::new();
        engine.reload(&config);
        assert_eq!(engine.tasks.len(), 0);
        assert!(!engine.errors.is_empty());
        assert!(engine.errors[0].contains("onbekend kaarttype"), "{:?}", engine.errors);
    }
}
