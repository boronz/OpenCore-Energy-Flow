//! REST- en WebSocket-API.
//!
//! De JSON-vorm volgt de Python-modellen (`model_dump(mode="json")`), zodat
//! de webinterface en Home Assistant onveranderd blijven werken.

use crate::mqtt::test_connection;
use crate::state::AppState;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use hems_core::config::{self, HemsConfig};
use hems_core::pricing::catalog;
use hems_core::timeutil::{floor_to, parse_datetime, QUARTER_MINUTES};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub type AppStateArc = Arc<AppState>;

fn iso(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
}

/// Auth-middleware-achtige controle: met `HEMS_AUTH_TOKEN` zijn schrijfacties
/// alleen voor de beheerder.
fn authorized(headers: &HeaderMap, token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    let candidate = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer ").map(str::to_string))
        .or_else(|| {
            headers
                .get("x-auth-token")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        });
    candidate.map(|c| c == token).unwrap_or(false)
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"detail": "authenticatie vereist"})),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub async fn health(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    let uptime = (Utc::now() - state.started_at).num_milliseconds() as f64 / 1000.0;
    Json(json!({
        "status": "ok",
        "version": core.version,
        "uptime_s": uptime,
        "database": true,
        "optimizer": true,
        "adapters": core.adapters,
    }))
}

pub async fn status(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    Json(state.status_payload(&core))
}

#[derive(Deserialize)]
pub struct RangeQuery {
    pub start: Option<String>,
    pub end: Option<String>,
}

fn parse_range(query: &RangeQuery, default_end_hours: i64) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    let start = match &query.start {
        Some(s) => parse_datetime(s)?,
        None => floor_to(Utc::now(), QUARTER_MINUTES),
    };
    let end = match &query.end {
        Some(s) => parse_datetime(s)?,
        None => start + chrono::Duration::hours(default_end_hours),
    };
    Ok((start, end))
}

pub async fn get_config(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    match core.config.to_json() {
        Ok(value) => Json(value),
        Err(_) => Json(json!({"error": "config serialiseren mislukt"})),
    }
}

pub async fn put_config(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let token = config_token(&state);
    if !authorized(&headers, &token) {
        return unauthorized();
    }
    let result = HemsConfig::from_value(body);
    let new_config = match result {
        Ok(config) => config,
        Err(err) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": err.to_string()})),
            )
                .into_response()
        }
    };
    if let Err(err) = config::save_config(&new_config, Some(&state.config_path)) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("opslaan mislukt: {err}")})),
        )
            .into_response();
    }
    let (mqtt_changed, version) = {
        let core = state.core.read().await;
        (core.config.mqtt != new_config.mqtt, core.version.clone())
    };
    {
        let mut core = state.core.write().await;
        core.config = new_config.clone();
    }
    // Adapters live herbouwen volgens de nieuwe configuratie.
    let adapter_errors = crate::runtime::reload_adapters(&state, &new_config).await;
    for err in &adapter_errors {
        tracing::warn!("adapter-reload: {err}");
    }
    // MQTT-export herstarten indien de MQTT-configuratie wijzigde.
    if mqtt_changed {
        crate::runtime::start_mqtt(&state, new_config.mqtt.clone(), version).await;
    }
    Json(new_config.to_json().unwrap_or(Value::Null)).into_response()
}

fn config_token(_state: &AppState) -> String {
    // Het token staat in de omgevingsinstellingen (HEMS_AUTH_TOKEN);
    // Settings::default leest diezelfde omgevingsvariabele.
    std::env::var("HEMS_AUTH_TOKEN").unwrap_or_default()
}

pub async fn get_prices(
    State(state): State<AppStateArc>,
    Query(query): Query<RangeQuery>,
) -> Response {
    let (start, end) = match parse_range(&query, 24) {
        Ok(range) => range,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": err.to_string()})),
            )
                .into_response()
        }
    };
    let core = state.core.read().await;
    // Eerst uit de cache, anders vers ophalen.
    let cached = core.prices.as_ref().and_then(|series| {
        let slots: Vec<_> = series.between(start, end);
        if slots.is_empty() {
            None
        } else {
            Some(hems_core::domain::PriceSeries {
                slots: slots.into_iter().cloned().collect(),
                source: series.source,
                generated_at: series.generated_at,
                currency: series.currency.clone(),
                warnings: series.warnings.clone(),
            })
        }
    });
    match cached {
        Some(series) => Json(series).into_response(),
        None => {
            let service = hems_core::pricing::PriceService::new(&core.config);
            drop(core);
            match service.get_prices(start, end).await {
                Ok(series) => {
                    let mut core = state.core.write().await;
                    core.prices = Some(series.clone());
                    Json(series).into_response()
                }
                Err(err) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"detail": err.to_string()})),
                )
                    .into_response(),
            }
        }
    }
}

pub async fn get_plan(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    match &core.plan {
        Some(plan) => match serde_json::to_value(plan) {
            Ok(value) => Json(value),
            Err(err) => {
                // NaN/inf in een veld zou hier kunnen stranden; meld het
                // expliciet in de logs in plaats van stil null te geven.
                tracing::warn!("plan serialiseren mislukt: {err}");
                Json(Value::Null)
            }
        },
        None => Json(Value::Null),
    }
}

pub async fn run_plan(State(state): State<AppStateArc>, headers: HeaderMap) -> Response {
    let token = config_token(&state);
    if !authorized(&headers, &token) {
        return unauthorized();
    }
    let (config, prices, house) = {
        let core = state.core.read().await;
        (core.config.clone(), core.prices.clone(), core.house.clone())
    };
    let input = crate::runtime::build_optimization_input(&config, &house, prices.as_ref(), Utc::now());
    let plan = hems_optimizer::optimize_async(input).await;
    if let Err(err) = state.store.save_plan(&plan) {
        tracing::warn!("plan opslaan mislukt: {err}");
    }
    let mut core = state.core.write().await;
    core.optimizer_status = hems_optimizer::OptimizerEngine.status(&plan);
    core.plan = Some(plan.clone());
    Json(serde_json::to_value(plan).unwrap_or(Value::Null)).into_response()
}

pub async fn ledger_summary(
    State(state): State<AppStateArc>,
    Query(query): Query<RangeQuery>,
) -> Response {
    let (start, end) = match parse_range(&query, 24) {
        Ok(range) => range,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": err.to_string()})),
            )
                .into_response()
        }
    };
    let core = state.core.read().await;
    let standing = hems_core::pricing::TariffEngine::new(&core.config).standing_charges_year(None);
    match state.store.summary(start, end, 0.0) {
        Ok(summary) => Json(serde_json::to_value(summary).unwrap_or(Value::Null)).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": err.to_string()})),
        )
            .into_response(),
    }
}

pub async fn ledger_day(
    State(state): State<AppStateArc>,
    Query(query): Query<RangeQuery>,
) -> Response {
    let (start, end) = match parse_range(&query, 24 * 30) {
        Ok(range) => range,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": err.to_string()})),
            )
                .into_response()
        }
    };
    let core = state.core.read().await;
    match state.store.daily_costs(start, end, &core.config.site.timezone) {
        Ok(days) => Json(json!(days)).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": err.to_string()})),
        )
            .into_response(),
    }
}

pub async fn ledger_intervals(
    State(state): State<AppStateArc>,
    Query(query): Query<RangeQuery>,
) -> Response {
    let (start, end) = match parse_range(&query, 24) {
        Ok(range) => range,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": err.to_string()})),
            )
                .into_response()
        }
    };
    match state.store.energy_intervals(start, end) {
        Ok(rows) => Json(json!(rows)).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": err.to_string()})),
        )
            .into_response(),
    }
}

pub async fn devices(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    Json(json!({
        "assets": core.config.assets,
        "states": core.house.assets,
        "adapters": core.config.adapters,
        "adapter_health": core.adapters,
    }))
}

pub async fn meta(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    Json(json!({
        "version": core.version,
        "providers": catalog::provider_payload(),
        "verified_on": catalog::VERIFIED_ON,
        "grid_operators": config::GRID_OPERATORS,
    }))
}

pub async fn mqtt_status(State(state): State<AppStateArc>) -> Json<Value> {
    let mqtt = state.mqtt_status.read().await;
    Json(json!({
        "enabled": mqtt.enabled,
        "connected": mqtt.connected,
        "broker": mqtt.broker,
        "last_publish": mqtt.last_publish.map(iso),
        "last_error": mqtt.last_error,
    }))
}

pub async fn mqtt_test(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    let result = test_connection(&core.config.mqtt);
    Json(result)
}

pub async fn safety_safe(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Response {
    let token = config_token(&state);
    if !authorized(&headers, &token) {
        return unauthorized();
    }
    let safe_mode;
    {
        let mut core = state.core.write().await;
        core.safe_mode = !core.safe_mode;
        safe_mode = core.safe_mode;
    }
    // Safe mode blokkeert schrijfacties in de adapter-manager.
    state.adapters.read().await.set_safe_mode(safe_mode);
    Json(json!({"safe_mode": safe_mode})).into_response()
}

/// WebSocket `/ws/status`: duwt de statusperiodiek naar de client.
pub async fn ws_status(
    ws: WebSocketUpgrade,
    State(state): State<AppStateArc>,
) -> Response {
    ws.on_upgrade(move |socket| ws_loop(socket, state))
}

async fn ws_loop(socket: WebSocket, state: AppStateArc) {
    let (mut sender, mut receiver) = socket.split();
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = interval.tick() => {
                let core = state.core.read().await;
                let payload = state.status_payload(&core);
                let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
                if sender.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Text(text))) if text == "ping" => {
                        if sender.send(Message::Text("pong".into())).await.is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}
