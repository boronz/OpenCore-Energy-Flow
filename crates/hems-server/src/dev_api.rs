//! Alleen-lezen ontwikkel-API voor data-inspectie (port van `hems/api/dev.py`).
//!
//! De router is alleen bereikbaar als `dev_api` aan staat én een
//! beheerderstoken is ingesteld; alle endpoints vereisen dat token. Geheimen
//! en de postcode worden geredigeerd.

use crate::api::{bad_request, is_admin, iso, server_error, AppStateArc};
use crate::state::{runtime_mode, AppState};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Duration, Utc};
use hems_core::domain::{Plan, StrategyName};
use hems_core::timeutil::parse_datetime;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn dev_gate(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if !state.dev_api || state.auth_token.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Not Found"})),
        )
            .into_response());
    }
    if !is_admin(headers, &state.auth_token) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "detail": "Dev-API vereist beheerdersrechten",
                "auth_required": true
            })),
        )
            .into_response());
    }
    Ok(())
}

/// Lees de geregistreerde `.route(...)`-paden uit de routerbron. Zo blijft de
/// OpenAPI-specificatie automatisch in de pas met de Axum-router.
fn discovered_routes() -> BTreeMap<String, Vec<&'static str>> {
    const MAIN_RS: &str = include_str!("main.rs");
    let mut routes: BTreeMap<String, Vec<&'static str>> = BTreeMap::new();
    let mut rest = MAIN_RS;
    while let Some(position) = rest.find(".route(") {
        let after = &rest[position + 7..];
        let trimmed = after.trim_start();
        if !trimmed.starts_with('"') {
            rest = after;
            continue;
        }
        let Some(quote_end) = trimmed[1..].find('"').map(|index| index + 1) else {
            break;
        };
        let path = trimmed[1..quote_end].to_string();
        let tail = &trimmed[quote_end + 1..];
        let chunk_end = tail
            .find(".route(")
            .or_else(|| tail.find(".route_service("))
            .or_else(|| tail.find(".fallback_service("))
            .unwrap_or(tail.len());
        let chunk = &tail[..chunk_end];
        let entry = routes.entry(path).or_default();
        for (needle, method) in [
            ("get(", "get"),
            ("post(", "post"),
            ("put(", "put"),
            ("delete(", "delete"),
            ("patch(", "patch"),
        ] {
            if chunk.contains(needle) && !entry.contains(&method) {
                entry.push(method);
            }
        }
        rest = &tail[chunk_end..];
    }
    for path in ["/", "/favicon.svg", "/manifest.webmanifest"] {
        let entry = routes.entry(path.to_string()).or_default();
        if !entry.contains(&"get") {
            entry.push("get");
        }
    }
    routes
}

/// `GET /api/dev/openapi.json`: compacte OpenAPI 3-specificatie van de
/// draaiende router. Python laat FastAPI het volledige schema genereren; deze
/// versie leidt de paden af uit de Axum-router en vult per methode een
/// generieke response in.
pub async fn openapi(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let version = { state.core.read().await.version.clone() };
    let mut paths = serde_json::Map::new();
    for (path, methods) in discovered_routes() {
        let mut item = serde_json::Map::new();
        for method in methods {
            let mut operation = json!({
                "summary": format!("{} {}", method.to_uppercase(), path),
                "tags": ["api"],
                "responses": {
                    "200": {"description": "Succesvol antwoord"},
                    "403": {"description": "Beheerdersrechten vereist"}
                }
            });
            if path.starts_with("/api/dev/") {
                operation["security"] = json!([{"bearerAuth": []}]);
            }
            item.insert(method.to_string(), operation);
        }
        paths.insert(path, Value::Object(item));
    }
    Json(json!({
        "openapi": "3.1.0",
        "info": {
            "title": "KD Energy Control",
            "version": version,
            "description": "OpenCore Energy Flow API"
        },
        "components": {
            "securitySchemes": {
                "bearerAuth": {"type": "http", "scheme": "bearer"}
            }
        },
        "paths": paths,
    }))
    .into_response()
}

/// Port van `dev.py::redact`: leegt tokens, wachtwoorden, secrets, API-sleutels
/// en de postcode, recursief in objecten en lijsten.
fn redact(value: &Value) -> Value {
    const SECRET_PARTS: [&str; 5] = ["token", "password", "secret", "api_key", "apikey"];
    match value {
        Value::Object(map) => {
            let mut cleaned = serde_json::Map::new();
            for (key, item) in map {
                let lowered = key.to_lowercase();
                if lowered == "postcode"
                    || SECRET_PARTS.iter().any(|part| lowered.contains(part))
                {
                    cleaned.insert(key.clone(), Value::String(String::new()));
                } else {
                    cleaned.insert(key.clone(), redact(item));
                }
            }
            Value::Object(cleaned)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        other => other.clone(),
    }
}

fn plan_payload(plan: Option<&Plan>) -> Value {
    match plan {
        Some(plan) => json!({"available": true, "plan": plan}),
        None => json!({"available": false, "plan": null}),
    }
}

fn parse_period(
    start: Option<&str>,
    end: Option<&str>,
    days: i64,
) -> Result<(DateTime<Utc>, DateTime<Utc>), Response> {
    let finish = match end {
        Some(value) => parse_datetime(value).map_err(|error| bad_request(error.to_string()))?,
        None => Utc::now(),
    };
    let begin = match start {
        Some(value) => parse_datetime(value).map_err(|error| bad_request(error.to_string()))?,
        None => finish - Duration::days(days),
    };
    if begin >= finish {
        return Err(bad_request("start moet voor end liggen"));
    }
    Ok((begin, finish))
}

async fn latest_plan(state: &AppStateArc, strategy: StrategyName) -> Option<Plan> {
    if strategy == StrategyName::Off {
        return None;
    }
    let plan = state.core.read().await.plan.clone();
    if plan.is_some() {
        return plan;
    }
    state.store.latest_plan().ok().flatten()
}

#[derive(Deserialize)]
pub struct SnapshotQuery {
    #[serde(default)]
    pub days: Option<i64>,
    #[serde(default)]
    pub include_plan: Option<bool>,
    #[serde(default)]
    pub include_config: Option<bool>,
    #[serde(default)]
    pub include_ledger: Option<bool>,
}

pub async fn snapshot(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Query(query): Query<SnapshotQuery>,
) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let days = query.days.unwrap_or(1).clamp(1, 30);
    let include_plan = query.include_plan.unwrap_or(true);
    let include_config = query.include_config.unwrap_or(true);
    let include_ledger = query.include_ledger.unwrap_or(true);
    let now = Utc::now();
    let (
        config,
        mode,
        safe_mode,
        setup_required,
        strategy,
        warnings,
        adapters,
        safety,
        watchdog,
        house,
        optimizer,
        current_plan,
        version,
    ) = {
        let core = state.core.read().await;
        (
            core.config.clone(),
            runtime_mode(&core.config),
            core.safe_mode,
            !core.config.setup_completed,
            core.config.optimizer.strategy,
            core.warnings.clone(),
            core.adapters.clone(),
            serde_json::to_value(&core.safety_status).unwrap_or(Value::Null),
            serde_json::to_value(&core.watchdog).unwrap_or(Value::Null),
            serde_json::to_value(&core.house).unwrap_or(Value::Null),
            serde_json::to_value(&core.optimizer_status).unwrap_or(Value::Null),
            core.plan.clone(),
            core.version.clone(),
        )
    };
    let plan = if include_plan {
        let plan = if strategy != StrategyName::Off && current_plan.is_none() {
            state.store.latest_plan().ok().flatten()
        } else {
            current_plan
        };
        plan_payload(plan.as_ref())
    } else {
        Value::Null
    };
    let config_value = if include_config {
        redact(&config.to_json().unwrap_or(Value::Null))
    } else {
        Value::Null
    };
    let ledger = if include_ledger {
        let start = now - Duration::days(days);
        let summary = match state.store.summary(start, now, 0.0) {
            Ok(summary) => serde_json::to_value(summary).unwrap_or(Value::Null),
            Err(error) => return server_error(error.to_string()),
        };
        let daily = match state.store.daily_costs(start, now, &config.site.timezone) {
            Ok(rows) => Value::Array(rows.into_iter().map(Value::Object).collect()),
            Err(error) => return server_error(error.to_string()),
        };
        json!({
            "period": {"start": iso(start), "end": iso(now)},
            "summary": summary,
            "daily": daily,
        })
    } else {
        Value::Null
    };
    let home_model = hems_ledger::home_model::load_home_model(&state.store);
    let battery_target = state
        .battery_target
        .lock()
        .ok()
        .and_then(|controller| controller.info_for_status(now));
    let vehicle_soc = state.vehicle_soc.state().as_dict();
    let battery_control = state
        .battery_control
        .read()
        .ok()
        .and_then(|value| value.clone());
    Json(json!({
        "generated_at": iso(now),
        "version": version,
        "dev_api": true,
        "runtime": {
            "mode": mode,
            "safe_mode": safe_mode,
            "setup_required": setup_required,
            "strategy": strategy,
            "warnings": warnings,
            "adapters": adapters,
            "safety": safety,
            "watchdog": watchdog,
            "house": house,
            "battery_target": battery_target,
            "vehicle_soc": vehicle_soc,
            "battery_control": battery_control,
        },
        "optimizer": optimizer,
        "home_model": home_model,
        "plan": plan,
        "config": config_value,
        "ledger": ledger,
    }))
    .into_response()
}

pub async fn plan(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let strategy = state.core.read().await.config.optimizer.strategy;
    Json(plan_payload(latest_plan(&state, strategy).await.as_ref())).into_response()
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    #[serde(default)]
    pub limit: Option<i64>,
}

pub async fn plan_history(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Query(query): Query<HistoryQuery>,
) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    match state.store.plan_history(limit) {
        Ok(plans) => Json(json!({"plans": plans})).into_response(),
        Err(error) => server_error(error.to_string()),
    }
}

pub async fn forecast(State(state): State<AppStateArc>, headers: HeaderMap) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let Json(payload) = crate::api::forecast_status(State(state.clone())).await;
    Json(payload).into_response()
}

pub async fn evaluation(State(state): State<AppStateArc>, headers: HeaderMap) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    crate::api::plan_evaluation(State(state.clone())).await
}

#[derive(Deserialize)]
pub struct PeriodQuery {
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub days: Option<i64>,
}

pub async fn ledger(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Query(query): Query<PeriodQuery>,
) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let days = query.days.unwrap_or(1).clamp(1, 90);
    let (begin, finish) = match parse_period(query.start.as_deref(), query.end.as_deref(), days) {
        Ok(period) => period,
        Err(response) => return response,
    };
    let intervals = match state.store.energy_intervals(begin, finish) {
        Ok(rows) => rows.into_iter().map(Value::Object).collect::<Vec<_>>(),
        Err(error) => return server_error(error.to_string()),
    };
    let allocations = match state.store.allocations_between(begin, finish, None) {
        Ok(rows) => rows.into_iter().map(Value::Object).collect::<Vec<_>>(),
        Err(error) => return server_error(error.to_string()),
    };
    Json(json!({
        "start": iso(begin),
        "end": iso(finish),
        "intervals": intervals,
        "allocations": allocations,
    }))
    .into_response()
}

pub async fn prices(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Query(query): Query<PeriodQuery>,
) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let days = query.days.unwrap_or(1).clamp(1, 30);
    let (begin, finish) = match parse_period(query.start.as_deref(), query.end.as_deref(), days) {
        Ok(period) => period,
        Err(response) => return response,
    };
    match state.store.price_series(begin, finish) {
        Ok(series) => Json(serde_json::to_value(series).unwrap_or(Value::Null)).into_response(),
        Err(error) => server_error(error.to_string()),
    }
}

#[derive(Deserialize)]
pub struct SamplesQuery {
    #[serde(default)]
    pub asset_id: Option<String>,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub days: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
}

pub async fn samples(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Query(query): Query<SamplesQuery>,
) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let days = query.days.unwrap_or(1).clamp(1, 30);
    let limit = query.limit.unwrap_or(5000).clamp(1, 50_000) as usize;
    let (begin, finish) = match parse_period(query.start.as_deref(), query.end.as_deref(), days) {
        Ok(period) => period,
        Err(response) => return response,
    };
    let rows = match state
        .store
        .asset_samples_between(begin, finish, query.asset_id.as_deref())
    {
        Ok(rows) => rows,
        Err(error) => return server_error(error.to_string()),
    };
    let count = rows.len();
    let samples: Vec<Value> = rows
        .into_iter()
        .skip(count.saturating_sub(limit))
        .map(Value::Object)
        .collect();
    Json(json!({
        "start": iso(begin),
        "end": iso(finish),
        "asset_id": query.asset_id,
        "count": count,
        "samples": samples,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct EvSessionsQuery {
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub days: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
}

pub async fn ev_sessions(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Query(query): Query<EvSessionsQuery>,
) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 1000) as usize;
    let sessions = if query.start.is_some() || query.end.is_some() {
        let days = query.days.unwrap_or(30).clamp(1, 365);
        let (begin, finish) =
            match parse_period(query.start.as_deref(), query.end.as_deref(), days) {
                Ok(period) => period,
                Err(response) => return response,
            };
        match state.store.ev_sessions_between(begin, finish) {
            Ok(sessions) => {
                let count = sessions.len();
                sessions
                    .into_iter()
                    .skip(count.saturating_sub(limit))
                    .collect::<Vec<_>>()
            }
            Err(error) => return server_error(error.to_string()),
        }
    } else {
        match state.store.recent_ev_sessions(limit as i64) {
            Ok(sessions) => sessions,
            Err(error) => return server_error(error.to_string()),
        }
    };
    match serde_json::to_value(sessions) {
        Ok(sessions) => Json(json!({"sessions": sessions})).into_response(),
        Err(error) => server_error(error.to_string()),
    }
}

pub async fn config(State(state): State<AppStateArc>, headers: HeaderMap) -> Response {
    if let Err(response) = dev_gate(&state, &headers) {
        return response;
    }
    let core = state.core.read().await;
    let value = core.config.to_json().unwrap_or(Value::Null);
    Json(json!({"config": redact(&value)})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_removes_secrets_and_postcode_recursively() {
        let value = json!({
            "site": {"postcode": "1234AB", "name": "Thuis"},
            "home_assistant": {"url": "http://ha", "token": "geheim"},
            "mqtt": {"password": "pw", "username": "user"},
            "ere": {"api_token": "tok", "apikey": "key", "active": true},
            "nested": [{"client_secret": "s", "keep": 1}],
            "normal": "blijft"
        });
        let cleaned = redact(&value);
        assert_eq!(cleaned["site"]["postcode"], json!(""));
        assert_eq!(cleaned["site"]["name"], json!("Thuis"));
        assert_eq!(cleaned["home_assistant"]["token"], json!(""));
        assert_eq!(cleaned["home_assistant"]["url"], json!("http://ha"));
        assert_eq!(cleaned["mqtt"]["password"], json!(""));
        assert_eq!(cleaned["mqtt"]["username"], json!("user"));
        assert_eq!(cleaned["ere"]["api_token"], json!(""));
        assert_eq!(cleaned["ere"]["apikey"], json!(""));
        assert_eq!(cleaned["ere"]["active"], json!(true));
        assert_eq!(cleaned["nested"][0]["client_secret"], json!(""));
        assert_eq!(cleaned["nested"][0]["keep"], json!(1));
        assert_eq!(cleaned["normal"], json!("blijft"));
    }

    #[test]
    fn period_validation_rejects_reversed_range() {
        let error = parse_period(
            Some("2027-01-02T00:00:00Z"),
            Some("2027-01-01T00:00:00Z"),
            1,
        )
        .expect_err("omgekeerde periode");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        let (begin, end) = parse_period(
            Some("2027-01-01T00:00:00Z"),
            Some("2027-01-02T00:00:00Z"),
            1,
        )
        .unwrap();
        assert_eq!(end - begin, Duration::days(1));
    }

    #[test]
    fn plan_payload_marks_missing_plan() {
        assert_eq!(
            plan_payload(None),
            json!({"available": false, "plan": null})
        );
    }
}
