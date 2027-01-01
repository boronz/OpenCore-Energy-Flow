//! HTTP-routes voor gebruikersTaken (port van `hems/api/tasks_routes.py`).

use crate::state::AppState;
use crate::tasks_engine::{build_task_context, capabilities, public_task, task_errors};
use axum::{
    extract::{Path, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use hems_core::tasks::{
    catalog_payload, explain_task, export_filename, tasks_from_yaml, tasks_to_yaml,
    template_payload, Task,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub type AppStateArc = Arc<AppState>;

fn json_error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({"detail": detail.into()}))).into_response()
}

async fn reload_engine(state: &AppStateArc) {
    let config = state.core.read().await.config.clone();
    state.tasks.lock().await.reload(&config);
}

pub async fn list_tasks(State(state): State<AppStateArc>) -> Response {
    let config = state.core.read().await.config.clone();
    let caps = capabilities(&config);
    let status = {
        let mut engine = state.tasks.lock().await;
        if engine.tasks.is_empty() && engine.errors.is_empty() {
            engine.reload(&config);
        }
        engine.status(&config)
    };
    let tasks: Vec<Value> = config
        .tasks
        .items
        .iter()
        .map(|item| match Task::parse(item.clone()) {
            Ok(task) => public_task(&task, &config, &caps),
            Err(err) => {
                let mut payload = item.clone();
                if let Some(object) = payload.as_object_mut() {
                    object.insert("valid".to_string(), json!(false));
                    object.insert("errors".to_string(), json!([err.to_string()]));
                }
                payload
            }
        })
        .collect();
    Json(json!({
        "enabled": config.features.tasks,
        "interval_s": config.tasks.interval_s,
        "max_tasks": config.tasks.max_tasks,
        "tasks": tasks,
        "status": status,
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

pub async fn task_notifications(State(state): State<AppStateArc>) -> Json<Value> {
    let engine = state.tasks.lock().await;
    Json(json!(engine.notifications.iter().cloned().collect::<Vec<Value>>()))
}

pub async fn clear_task_notifications(State(state): State<AppStateArc>) -> Json<Value> {
    state.tasks.lock().await.notifications.clear();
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
            reload_engine(&state).await;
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

fn default_import_mode() -> String {
    "add".to_string()
}

#[derive(Deserialize)]
pub struct TaskImportRequest {
    pub yaml: String,
    #[serde(default = "default_import_mode")]
    pub mode: String,
    #[serde(default)]
    pub dry_run: bool,
}

fn parse_body_task(body: &TaskTestRequest) -> Result<Task, Response> {
    Task::parse(body.task.clone())
        .map_err(|err| json_error(StatusCode::UNPROCESSABLE_ENTITY, err.to_string()))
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
    let context = build_task_context(&state, Utc::now()).await;
    let explanation = if errors.is_empty() {
        Some(explain_task(&task, &context))
    } else {
        None
    };
    let at = context
        .now
        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false);
    Json(json!({
        "valid": errors.is_empty(),
        "errors": errors,
        "explanation": explanation,
        "at": at,
    }))
    .into_response()
}

/// Port van `export_tasks_yaml`: lever de taken als YAML-bijlage.
pub async fn export_tasks_yaml(State(state): State<AppStateArc>) -> Response {
    let config = state.core.read().await.config.clone();
    let mut tasks = Vec::new();
    for item in &config.tasks.items {
        match Task::parse(item.clone()) {
            Ok(task) => tasks.push(task),
            Err(err) => tracing::warn!("taak bij YAML-export overgeslagen: {err}"),
        }
    }
    let body = tasks_to_yaml(&tasks);
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/yaml"),
    );
    if let Ok(value) =
        HeaderValue::from_str(&format!("attachment; filename=\"{}\"", export_filename()))
    {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

/// Port van `import_tasks_yaml`: voeg taken toe of vervang de bestaande set.
pub async fn import_tasks_yaml(
    State(state): State<AppStateArc>,
    Json(body): Json<TaskImportRequest>,
) -> Response {
    if body.mode != "add" && body.mode != "replace" {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "mode moet 'add' of 'replace' zijn",
        );
    }
    let config = state.core.read().await.config.clone();
    let caps = capabilities(&config);
    let tasks = match tasks_from_yaml(&body.yaml) {
        Ok(tasks) => tasks,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let mut errors: Vec<String> = Vec::new();
    for task in &tasks {
        let problems = task_errors(task, &config, &caps);
        if !problems.is_empty() {
            errors.push(format!("{}: {}", task.name, problems.join("; ")));
        }
    }
    if !errors.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, errors.join("; "));
    }
    let existing = config.tasks.items.clone();
    let new_items: Vec<Value> = if body.mode == "replace" {
        tasks
            .iter()
            .map(|task| serde_json::to_value(task).unwrap_or(Value::Null))
            .collect()
    } else {
        let duplicates: Vec<String> = tasks
            .iter()
            .filter(|task| {
                existing
                    .iter()
                    .any(|item| item.get("id").and_then(Value::as_str) == Some(task.id.as_str()))
            })
            .map(|task| task.id.clone())
            .collect();
        if !duplicates.is_empty() {
            return json_error(
                StatusCode::CONFLICT,
                format!("Taak-id bestaat al: {}", duplicates.join(", ")),
            );
        }
        let mut combined = existing;
        combined.extend(
            tasks
                .iter()
                .map(|task| serde_json::to_value(task).unwrap_or(Value::Null)),
        );
        combined
    };
    if new_items.len() as i64 > config.tasks.max_tasks {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Maximaal {} taken toegestaan", config.tasks.max_tasks),
        );
    }
    let public: Vec<Value> = tasks
        .iter()
        .map(|task| public_task(task, &config, &caps))
        .collect();
    if body.dry_run {
        return Json(json!({
            "ok": true,
            "dry_run": true,
            "mode": body.mode,
            "count": tasks.len(),
            "tasks": public,
        }))
        .into_response();
    }
    let mut updated = config.clone();
    updated.tasks.items = new_items;
    match crate::setup::persist_and_reload(&state, updated).await {
        Ok(_) => {
            reload_engine(&state).await;
            let ids: Vec<&str> = tasks.iter().map(|task| task.id.as_str()).collect();
            let _ = state.store.audit(
                "tasks",
                "imported",
                Some(&json!({"mode": body.mode, "count": tasks.len(), "ids": ids})),
            );
            Json(json!({
                "ok": true,
                "mode": body.mode,
                "count": tasks.len(),
                "tasks": public,
            }))
            .into_response()
        }
        Err(response) => response,
    }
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
    let trace = {
        let engine = state.tasks.lock().await;
        engine
            .trace(&task_id)
            .map(|trace| serde_json::to_value(trace).unwrap_or(Value::Null))
            .unwrap_or(Value::Null)
    };
    Json(json!({"task": entry, "trace": trace})).into_response()
}

pub async fn task_trace(
    State(state): State<AppStateArc>,
    Path(task_id): Path<String>,
) -> Response {
    let trace = {
        let engine = state.tasks.lock().await;
        engine
            .trace(&task_id)
            .map(|trace| serde_json::to_value(trace).unwrap_or(Value::Null))
    };
    match trace {
        Some(value) => Json(value).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "Nog geen evaluatie voor deze taak"),
    }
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
    config
        .tasks
        .items
        .push(serde_json::to_value(&task).unwrap_or(Value::Null));
    match crate::setup::persist_and_reload(&state, config).await {
        Ok(_) => {
            reload_engine(&state).await;
            let _ = state.store.audit(
                "tasks",
                "created",
                Some(&json!({"task_id": task.id, "name": task.name})),
            );
            (
                StatusCode::CREATED,
                Json(json!({"ok": true, "task": public})),
            )
                .into_response()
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
            reload_engine(&state).await;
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
            reload_engine(&state).await;
            let _ = state
                .store
                .audit("tasks", "deleted", Some(&json!({"task_id": task_id})));
            Json(json!({"ok": true, "deleted": task_id})).into_response()
        }
        Err(response) => response,
    }
}
