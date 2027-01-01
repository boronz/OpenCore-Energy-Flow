//! HTTP-routes voor gebruikersTaken (port van `hems/api/tasks_routes.py`).
//!
//! De routes zijn bewust dun: validatie, opslag en uitleg zitten in
//! `hems_core::tasks` en (volgende fase) de runtime. Schrijfacties worden
//! door de beveiligingsmiddleware al tot beheerders beperkt.

use crate::state::AppState;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use hems_core::config::HemsConfig;
use hems_core::tasks::{
    catalog_payload, get_card, is_available, task_capabilities, template_payload, validate_task,
    Task, TaskCapabilities,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub type AppStateArc = Arc<AppState>;

fn json_error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({"detail": detail.into()}))).into_response()
}

fn capabilities(config: &HemsConfig) -> TaskCapabilities {
    task_capabilities(
        &config.assets,
        config.ev.enabled,
        config.battery.enabled,
        config.heat_pump.enabled,
        false,
    )
}

/// Port van `_task_errors`: catalogusvalidatie plus beschikbaarheid van de
/// benodigde installatieonderdelen.
fn task_errors(task: &Task, config: &HemsConfig, capabilities: &TaskCapabilities) -> Vec<String> {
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

/// Port van `_public_task`: taak-JSON plus `valid` en `errors`.
fn public_task(task: &Task, config: &HemsConfig, capabilities: &TaskCapabilities) -> Value {
    let errors = task_errors(task, config, capabilities);
    let mut payload = serde_json::to_value(task).unwrap_or(Value::Null);
    if let Some(object) = payload.as_object_mut() {
        object.insert("valid".to_string(), json!(errors.is_empty()));
        object.insert("errors".to_string(), json!(errors));
    }
    payload
}

/// Valideer de taken uit de configuratie en bereken de samenvatting die
/// `TasksEngine.reload()` in Python bijhoudt.
fn engine_state(config: &HemsConfig) -> (Vec<Value>, usize, Vec<String>) {
    let caps = capabilities(config);
    let max_tasks = config.tasks.max_tasks.max(1) as usize;
    let items = &config.tasks.items;
    let mut errors: Vec<String> = Vec::new();
    if items.len() > max_tasks {
        errors.push(format!(
            "Maximaal {max_tasks} taken toegestaan; {} taken zijn niet geladen.",
            items.len() - max_tasks
        ));
    }
    let mut public = Vec::new();
    let mut valid_count = 0usize;
    for (index, item) in items.iter().enumerate() {
        match Task::parse(item.clone()) {
            Ok(task) => {
                if index < max_tasks {
                    let problems = task_errors(&task, config, &caps);
                    if problems.is_empty() {
                        valid_count += 1;
                    } else {
                        errors.push(format!("Taak '{}': {}", task.name, problems.join("; ")));
                    }
                }
                public.push(public_task(&task, config, &caps));
            }
            Err(err) => {
                errors.push(format!("Taak {}: {err}", index + 1));
                let mut payload = item.clone();
                if let Some(object) = payload.as_object_mut() {
                    object.insert("valid".to_string(), json!(false));
                    object.insert("errors".to_string(), json!([err.to_string()]));
                }
                public.push(payload);
            }
        }
    }
    (public, valid_count, errors)
}

/// Port van `TasksEngine.status()`: zonder evaluator (volgende fase) zijn er
/// nog geen sporen, meldingen of aangehouden standen.
fn engine_status(config: &HemsConfig, valid_count: usize, errors: &[String]) -> Value {
    json!({
        "enabled": config.features.tasks,
        "interval_s": config.tasks.interval_s.max(1.0),
        "count": config.tasks.items.len(),
        "valid_count": valid_count,
        "active": [],
        "overrides": {
            "ev_max_current_a": null,
            "ev_pause": false,
            "battery_mode": null,
            "battery_power_w": null,
            "battery_block_discharge": false,
            "hp_on": null,
            "plug_holds": {},
        },
        "planner": {
            "ev_battery_support": null,
            "battery_grid_charge": null,
            "battery_max_charge_price_eur_kwh": null,
            "battery_reserve_pct": null,
            "battery_reserve_until": null,
        },
        "errors": errors,
        "warnings": [],
        "blocked": [],
        "traces": [],
        "notifications": [],
        "at": null,
    })
}

pub async fn list_tasks(State(state): State<AppStateArc>) -> Response {
    let config = state.core.read().await.config.clone();
    let (tasks, valid_count, errors) = engine_state(&config);
    Json(json!({
        "enabled": config.features.tasks,
        "interval_s": config.tasks.interval_s,
        "max_tasks": config.tasks.max_tasks,
        "tasks": tasks,
        "status": engine_status(&config, valid_count, &errors),
        "templates": template_payload(),
    }))
    .into_response()
}

pub async fn task_catalog(State(state): State<AppStateArc>) -> Response {
    let config = state.core.read().await.config.clone();
    let caps = capabilities(&config);
    let assets: Vec<Value> = config
        .assets
        .iter()
        .filter(|asset| asset.enabled)
        .map(|asset| {
            json!({
                "id": asset.id,
                "name": asset.name,
                "kind": asset.kind.as_str(),
                "capabilities": asset.capabilities.iter().map(|cap| cap.as_str()).collect::<Vec<_>>(),
            })
        })
        .collect();
    Json(json!({
        "cards": catalog_payload(&caps, &config.assets),
        "assets": assets,
        "capabilities": caps,
    }))
    .into_response()
}

pub async fn task_templates() -> Json<Value> {
    Json(json!(template_payload()))
}

pub async fn task_notifications() -> Json<Value> {
    Json(json!([]))
}

pub async fn clear_task_notifications() -> Json<Value> {
    Json(json!({"ok": true}))
}

#[derive(Deserialize)]
pub struct TaskEnabledRequest {
    pub enabled: bool,
}

pub async fn set_tasks_enabled(
    State(state): State<AppStateArc>,
    Json(body): Json<TaskEnabledRequest>,
) -> Response {
    let mut config = state.core.read().await.config.clone();
    config.features.tasks = body.enabled;
    match crate::setup::persist_and_reload(&state, config).await {
        Ok(_) => {
            let _ = state.store.audit(
                "tasks",
                "enabled",
                Some(&json!({"enabled": body.enabled})),
            );
            Json(json!({"ok": true, "enabled": body.enabled})).into_response()
        }
        Err(response) => response,
    }
}

#[derive(Deserialize)]
pub struct TaskTestRequest {
    pub task: Value,
}

fn parse_body_task(body: &TaskTestRequest) -> Result<Task, Response> {
    Task::parse(body.task.clone()).map_err(|err| json_error(StatusCode::UNPROCESSABLE_ENTITY, err.to_string()))
}

pub async fn validate_task_route(
    State(state): State<AppStateArc>,
    Json(body): Json<TaskTestRequest>,
) -> Response {
    let task = match parse_body_task(&body) {
        Ok(task) => task,
        Err(response) => return response,
    };
    let config = state.core.read().await.config.clone();
    let caps = capabilities(&config);
    let errors = task_errors(&task, &config, &caps);
    Json(json!({"valid": errors.is_empty(), "errors": errors})).into_response()
}

pub async fn test_task(
    State(state): State<AppStateArc>,
    Json(body): Json<TaskTestRequest>,
) -> Response {
    let task = match parse_body_task(&body) {
        Ok(task) => task,
        Err(response) => return response,
    };
    let config = state.core.read().await.config.clone();
    let caps = capabilities(&config);
    let errors = task_errors(&task, &config, &caps);
    Json(json!({
        "valid": errors.is_empty(),
        "errors": errors,
        "explanation": Value::Null,
        "at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false),
    }))
    .into_response()
}

pub async fn get_task(
    State(state): State<AppStateArc>,
    Path(task_id): Path<String>,
) -> Response {
    let config = state.core.read().await.config.clone();
    let caps = capabilities(&config);
    let found = config
        .tasks
        .items
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(task_id.as_str()))
        .cloned();
    let Some(raw) = found else {
        return json_error(StatusCode::NOT_FOUND, "Taak niet gevonden");
    };
    let entry = match Task::parse(raw) {
        Ok(task) => public_task(&task, &config, &caps),
        Err(err) => json!({"valid": false, "errors": [err.to_string()]}),
    };
    Json(json!({"task": entry, "trace": Value::Null})).into_response()
}

pub async fn task_trace(
    State(state): State<AppStateArc>,
    Path(task_id): Path<String>,
) -> Response {
    let exists = {
        let core = state.core.read().await;
        core.config
            .tasks
            .items
            .iter()
            .any(|item| item.get("id").and_then(Value::as_str) == Some(task_id.as_str()))
    };
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "Taak niet gevonden");
    }
    json_error(StatusCode::NOT_FOUND, "Nog geen evaluatie voor deze taak")
}

pub async fn create_task(
    State(state): State<AppStateArc>,
    Json(body): Json<Value>,
) -> Response {
    let task = match Task::parse(body) {
        Ok(task) => task,
        Err(err) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, err.to_string()),
    };
    let mut config = state.core.read().await.config.clone();
    let exists = config
        .tasks
        .items
        .iter()
        .any(|item| item.get("id").and_then(Value::as_str) == Some(task.id.as_str()));
    if exists {
        return json_error(
            StatusCode::CONFLICT,
            format!("Taak-id '{}' bestaat al", task.id),
        );
    }
    if config.tasks.items.len() as i64 >= config.tasks.max_tasks {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Maximaal {} taken toegestaan", config.tasks.max_tasks),
        );
    }
    let caps = capabilities(&config);
    let errors = task_errors(&task, &config, &caps);
    if !errors.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, errors.join("; "));
    }
    let public = public_task(&task, &config, &caps);
    let value = serde_json::to_value(&task).unwrap_or(Value::Null);
    config.tasks.items.push(value);
    match crate::setup::persist_and_reload(&state, config).await {
        Ok(_) => {
            let _ = state.store.audit(
                "tasks",
                "created",
                Some(&json!({"task_id": task.id, "name": task.name})),
            );
            Json(json!({"ok": true, "task": public})).into_response()
        }
        Err(response) => response,
    }
}

pub async fn update_task(
    State(state): State<AppStateArc>,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let task = match Task::parse(body) {
        Ok(task) => task,
        Err(err) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, err.to_string()),
    };
    if task.id != task_id {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Taak-id in de URL en de body verschillen",
        );
    }
    let mut config = state.core.read().await.config.clone();
    let index = config
        .tasks
        .items
        .iter()
        .position(|item| item.get("id").and_then(Value::as_str) == Some(task_id.as_str()));
    let Some(index) = index else {
        return json_error(StatusCode::NOT_FOUND, "Taak niet gevonden");
    };
    let caps = capabilities(&config);
    let errors = task_errors(&task, &config, &caps);
    if !errors.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, errors.join("; "));
    }
    let public = public_task(&task, &config, &caps);
    config.tasks.items[index] = serde_json::to_value(&task).unwrap_or(Value::Null);
    match crate::setup::persist_and_reload(&state, config).await {
        Ok(_) => {
            let _ = state.store.audit(
                "tasks",
                "updated",
                Some(&json!({"task_id": task.id, "name": task.name})),
            );
            Json(json!({"ok": true, "task": public})).into_response()
        }
        Err(response) => response,
    }
}

pub async fn delete_task(
    State(state): State<AppStateArc>,
    Path(task_id): Path<String>,
) -> Response {
    let mut config = state.core.read().await.config.clone();
    let before = config.tasks.items.len();
    config
        .tasks
        .items
        .retain(|item| item.get("id").and_then(Value::as_str) != Some(task_id.as_str()));
    if config.tasks.items.len() == before {
        return json_error(StatusCode::NOT_FOUND, "Taak niet gevonden");
    }
    match crate::setup::persist_and_reload(&state, config).await {
        Ok(_) => {
            let _ = state
                .store
                .audit("tasks", "deleted", Some(&json!({"task_id": task_id})));
            Json(json!({"ok": true, "deleted": task_id})).into_response()
        }
        Err(response) => response,
    }
}
