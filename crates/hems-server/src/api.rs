//! REST- en WebSocket-API.
//!
//! De JSON-vorm volgt de Python-modellen (`model_dump(mode="json")`), zodat
//! de webinterface en Home Assistant onveranderd blijven werken.

use crate::mqtt::test_connection;
use crate::state::AppState;
use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Path as AxumPath, Query, Request, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use hems_core::config::{self, HemsConfig, MqttConfig};
use hems_core::device_registry::DeviceRegistry;
use hems_core::limits::meter_health;
use hems_core::pricing::catalog;
use hems_core::timeutil::{floor_to, parse_datetime, QUARTER_MINUTES};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub type AppStateArc = Arc<AppState>;

pub(crate) fn iso(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
}

/// Naam van de beheerders-sessiecookie (identiek aan de Python-versie).
const AUTH_COOKIE: &str = "hems_auth";

/// Haal het client-token uit: Bearer-header, expliciete `x-hems-token`-header
/// of sessiecookie — in dezelfde volgorde als Python `_client_token`.
fn client_token(headers: &HeaderMap) -> String {
    if let Some(value) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(rest) = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
        {
            return rest.trim().to_string();
        }
    }
    if let Some(value) = headers.get("x-hems-token").and_then(|v| v.to_str().ok()) {
        if !value.is_empty() {
            return value.to_string();
        }
    }
    cookie_value(headers, AUTH_COOKIE).unwrap_or_default()
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookies = headers.get("cookie")?.to_str().ok()?;
    let prefix = format!("{name}=");
    for pair in cookies.split(';') {
        if let Some(rest) = pair.trim().strip_prefix(prefix.as_str()) {
            return Some(rest.to_string());
        }
    }
    None
}

/// Constant-time vergelijking, zoals Python's `hmac.compare_digest`.
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Beheerder = geen token ingesteld (legacy/open) of het juiste
/// token/cookie. Port van Python `_is_admin`.
pub(crate) fn is_admin(headers: &HeaderMap, token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    ct_eq(&client_token(headers), token)
}

fn header_has_value(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .map(|value| !value.as_bytes().is_empty())
        .unwrap_or(false)
}

/// Verzoek via de HA-ingress (vertrouwd) — port van Python
/// `_is_trusted_ingress`. Een lege headerwaarde telt niet als ingress.
fn is_trusted_ingress(headers: &HeaderMap, trust: bool) -> bool {
    trust
        && (header_has_value(headers, "x-ingress-path")
            || header_has_value(headers, "x-hass-source"))
}

/// Herken de gepubliceerde directe poort aan de Host-header (Python
/// `_is_direct_port_request`).
fn is_direct_port_host(host: &str) -> bool {
    host.rsplit_once(':')
        .map(|(_, port)| port == "8098")
        .unwrap_or(false)
}

fn is_loopback_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(address) => address == Ipv4Addr::LOCALHOST,
        IpAddr::V6(address) => address == Ipv6Addr::LOCALHOST,
    }
}

/// Alleen de HA Supervisor/ingress-netwerken mogen direct doorlopen (Python
/// `_is_supervisor_peer`).
fn is_supervisor_peer(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(address) => {
            let octets = address.octets();
            octets[0] == 172 && octets[1] == 30 && matches!(octets[2], 32 | 33)
        }
        IpAddr::V6(_) => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectApiAccess {
    Allow,
    BlockDirectPort,
    BlockNoIngress,
}

/// Port van Python's `direct_api_guard`-middleware.
///
/// De bewaking is alleen actief in HA-App-modus (`options_file` ingesteld).
/// `direct_api` opent de poort alleen samen met een ingesteld beheerderstoken;
/// zonder token blijft de directe poort geblokkeerd. De Docker-healthcheck
/// (`/api/health`) en verkeer vanaf loopback of de supervisor-netwerken blijft
/// altijd toegestaan.
///
/// **Beveiligingsfix ten opzichte van Python**: Python vertrouwt
/// `x-ingress-path`/`x-hass-source` van elke client. Daardoor kon een directe
/// client deze headers toevoegen en de blokkade omzeilen. Rust honoreert die
/// headers alleen als er geen peer-adres bekend is (bijv. in een testopstelling
/// zonder ConnectInfo); in de draaiende server komen ingress-verzoeken van
/// loopback of de supervisor-netwerken en worden die al via het peer-adres
/// toegestaan.
fn direct_api_access(
    guard_active: bool,
    direct_api: bool,
    auth_token: &str,
    path: &str,
    host_header: Option<&str>,
    peer: Option<IpAddr>,
    headers: &HeaderMap,
    trust_ingress: bool,
) -> DirectApiAccess {
    if !guard_active {
        return DirectApiAccess::Allow;
    }
    if direct_api && !auth_token.is_empty() {
        return DirectApiAccess::Allow;
    }
    if path == "/api/health" {
        return DirectApiAccess::Allow;
    }
    if is_direct_port_host(host_header.unwrap_or("")) {
        return DirectApiAccess::BlockDirectPort;
    }
    if let Some(peer) = peer {
        let peer = peer.to_canonical();
        if is_loopback_peer(peer) || is_supervisor_peer(peer) {
            return DirectApiAccess::Allow;
        }
        // Geen HA-ingressnetwerk: ingressheaders zijn hier niet te vertrouwen.
        return DirectApiAccess::BlockNoIngress;
    }
    if is_trusted_ingress(headers, trust_ingress) {
        DirectApiAccess::Allow
    } else {
        DirectApiAccess::BlockNoIngress
    }
}

/// Blokkeer de gepubliceerde directe API-poort tenzij expliciet ingeschakeld
/// (port van Python's `direct_api_guard`). De HA-ingress blijft bruikbaar.
pub async fn direct_api_gate(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let access = direct_api_access(
        state.direct_api_guard,
        state.direct_api,
        &state.auth_token,
        request.uri().path(),
        host,
        peer,
        request.headers(),
        state.trust_ingress,
    );
    match access {
        DirectApiAccess::Allow => next.run(request).await,
        DirectApiAccess::BlockDirectPort => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "detail": "Directe API staat uit. Gebruik de Home Assistant-ingress of zet direct_api aan in de add-onconfiguratie."
            })),
        )
            .into_response(),
        DirectApiAccess::BlockNoIngress => (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Geen HA-ingress en geen toegestane directe API."})),
        )
            .into_response(),
    }
}

/// Auth-controle voor handlers: alleen beheerders mogen schrijfacties.
fn authorized(headers: &HeaderMap, token: &str) -> bool {
    is_admin(headers, token)
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"detail": "authenticatie vereist"})),
    )
        .into_response()
}

/// Spiegelt de Python-middleware `security_and_auth`: publieke paden zijn
/// open; elke niet-GET/HEAD/OPTIONS-request vereist beheerdersrechten.
pub async fn auth_gate(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path();
    let public = path == "/"
        || path.starts_with("/static")
        || path.starts_with("/api/auth/")
        || path == "/api/health"
        || path == "/favicon.svg"
        || path == "/manifest.webmanifest";
    let method = request.method().clone();
    let is_write = !matches!(
        method,
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    );
    if !public && is_write && !is_admin(&request.headers(), &state.auth_token) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Alleen beheerders mogen wijzigingen aanbrengen", "auth_required": true})),
        )
            .into_response();
    }
    next.run(request).await
}

/// Beveiligingsheaders uit de Python-middleware: `nosniff`, `same-origin`
/// en geen caching van API-antwoorden of statische assets.
pub async fn security_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path().to_string();
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if !headers.contains_key("x-content-type-options") {
        headers.insert(
            "x-content-type-options",
            HeaderValue::from_static("nosniff"),
        );
    }
    if !headers.contains_key("referrer-policy") {
        headers.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    }
    let cache = if path.starts_with("/api/") {
        Some("no-store")
    } else if path.starts_with("/static/") {
        Some("no-cache, must-revalidate")
    } else {
        None
    };
    if let Some(value) = cache {
        if !headers.contains_key("cache-control") {
            headers.insert("cache-control", HeaderValue::from_static(value));
        }
    }
    response
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub async fn health(State(state): State<AppStateArc>) -> Json<Value> {
    // Database en adapterwaarschuwingen buiten de core-lock lezen: de
    // adapterlus neemt eerst de adapters-lock en dan de core-lock.
    let database_ok = state.store.ping();
    let adapter_warnings = state.adapters.read().await.warnings();
    let core = state.core.read().await;
    let warnings = crate::state::runtime_warnings(
        &core.config,
        core.house.battery.as_ref(),
        &core.warnings,
        &adapter_warnings,
        &core.snapshot_warnings,
    );
    let uptime_s = (Utc::now() - state.started_at).num_milliseconds() as f64 / 1000.0;
    let uptime = (uptime_s * 10.0).round() / 10.0;
    let setup_required = !core.config.setup_completed;
    let optimizer = !setup_required
        && !core.config.assets.is_empty()
        && core.optimizer_status.feasible;
    let status = if database_ok && warnings.is_empty() {
        "ok"
    } else {
        "degraded"
    };
    let mode = crate::state::runtime_mode(&core.config);
    let version = core.version.clone();
    let safe_mode = core.safe_mode;
    let adapters = core.adapters.clone();
    Json(json!({
        "status": status,
        "version": version,
        "uptime_s": uptime,
        "database": database_ok,
        "optimizer": optimizer,
        "adapters": adapters,
        "auth_required": !state.auth_token.is_empty(),
        "safe_mode": safe_mode,
        "dev_api": state.dev_api && !state.auth_token.is_empty(),
        "mode": mode,
    }))
}

// ---------------------------------------------------------------------------
// Authenticatie (port van de Python `/api/auth/*`-endpoints)
// ---------------------------------------------------------------------------

pub async fn auth_status(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Json<Value> {
    let admin = is_admin(&headers, &state.auth_token);
    Json(json!({
        "auth_required": !state.auth_token.is_empty(),
        "authenticated": admin,
        "admin": admin,
        "role": if admin { "admin" } else { "viewer" },
        "ingress": is_trusted_ingress(&headers, state.trust_ingress),
    }))
}

#[derive(Deserialize)]
pub struct LoginRequest {
    token: String,
}

pub async fn auth_login(
    State(state): State<AppStateArc>,
    Json(body): Json<LoginRequest>,
) -> Response {
    if state.auth_token.is_empty() {
        return Json(json!({"ok": true, "auth_required": false})).into_response();
    }
    if !ct_eq(&body.token, &state.auth_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Onjuiste toegangscode"})),
        )
            .into_response();
    }
    let cookie = format!(
        "{AUTH_COOKIE}={}; HttpOnly; SameSite=Strict; Max-Age=2592000; Path=/",
        body.token
    );
    let mut response = (StatusCode::OK, Json(json!({"ok": true, "role": "admin"}))).into_response();
    if let Ok(value) = cookie.parse() {
        response.headers_mut().insert("set-cookie", value);
    }
    response
}

pub async fn auth_logout() -> Response {
    let cookie = format!("{AUTH_COOKIE}=; HttpOnly; SameSite=Strict; Max-Age=0; Path=/");
    let mut response = (StatusCode::OK, Json(json!({"ok": true}))).into_response();
    if let Ok(value) = cookie.parse() {
        response.headers_mut().insert("set-cookie", value);
    }
    response
}

pub async fn status(State(state): State<AppStateArc>) -> Json<Value> {
    let adapter_warnings = state.adapters.read().await.warnings();
    let config = state.core.read().await.config.clone();
    let tasks = state.tasks.lock().await.status(&config);
    let core = state.core.read().await;
    Json(state.status_payload_with_tasks(&core, tasks, &adapter_warnings))
}

#[derive(Deserialize)]
pub struct RangeQuery {
    pub start: Option<String>,
    pub end: Option<String>,
    #[serde(default)]
    pub hours: Option<i64>,
    #[serde(default)]
    pub period: Option<String>,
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

pub async fn get_config(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Json<Value> {
    let core = state.core.read().await;
    let mut public = public_config_value(&core.config);
    if !is_admin(&headers, &config_token(&state)) {
        public = redact_config(&public);
    }
    // De webinterface verwacht `{config, restart_required, mode}` (net als
    // de Python-API). Het ERE-token wordt nooit teruggegeven; wel of het
    // ingesteld is (`api_token_set`).
    Json(json!({
        "config": public,
        "restart_required": false,
        "mode": crate::state::runtime_mode(&core.config),
    }))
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
    let mut new_config = match result {
        Ok(config) => config,
        Err(err) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": err.to_string()})),
            )
                .into_response()
        }
    };
    // De UI krijgt het ERE-token nooit te zien en stuurt het dus leeg terug;
    // behoud het bestaande token zoals Python `put_config`.
    if new_config.ere.api_token.is_empty() {
        new_config.ere.api_token = state.core.read().await.config.ere.api_token.clone();
    }
    if let Err(err) = config::save_config(&new_config, Some(&state.config_path)) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("opslaan mislukt: {err}")})),
        )
            .into_response();
    }
    let (mqtt_changed, timezone_changed, version, reload_adapters) = {
        let core = state.core.read().await;
        (
            core.config.mqtt != new_config.mqtt,
            core.config.site.timezone != new_config.site.timezone,
            core.version.clone(),
            crate::setup::needs_adapter_reload(&core.config, &new_config),
        )
    };
    {
        let mut core = state.core.write().await;
        core.config = new_config.clone();
    }
    state
        .config_generation
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Adapters live herbouwen volgens de nieuwe configuratie.
    let adapter_errors = if reload_adapters {
        crate::runtime::reload_adapters(&state, &new_config).await
    } else {
        Vec::new()
    };
    for err in &adapter_errors {
        tracing::warn!("adapter-reload: {err}");
    }
    // MQTT-export herstarten indien de MQTT-configuratie wijzigde.
    // De MQTT-payload gebruikt de lokale dag voor `energy_today_kwh`; bij een
    // gewijzigde tijdzone dus ook de export herstarten.
    if mqtt_changed || timezone_changed {
        crate::runtime::start_mqtt(&state, new_config.mqtt.clone(), version).await;
    }
    // Laat de planner direct reageren op een gewijzigde strategie of
    // configuratie (port van `_apply_planner_mode_change`).
    state.planner_notify.notify_one();
    // ERE-token/URL's of aan/uit kunnen gewijzigd zijn; laat de volgende
    // /api/ere-aanvraag opnieuw ophalen.
    crate::ere::clear_cache().await;
    Json(json!({
        "ok": true,
        "restart_required": false,
        "config": public_config_value(&new_config),
    }))
    .into_response()
}

fn config_token(state: &AppState) -> String {
    // Het token komt uit de HA App-opties (`admin_password`), via AppState;
    // anders de omgevingsvariabele HEMS_AUTH_TOKEN.
    if !state.auth_token.is_empty() {
        state.auth_token.clone()
    } else {
        std::env::var("HEMS_AUTH_TOKEN").unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Systeemstatus + back-ups (port van de Python-endpoints die de Beheer-UI
// gebruikt: `/api/system/diagnostics`, `/api/control-plane*`,
// `/api/system/backup*`, `/api/system/restore`)
// ---------------------------------------------------------------------------

const BACKUP_FORMAT: &str = "kd-energy-control-full-backup";
/// Maximale grootte van de geüploade back-up (zip): 1 GiB. De Home Assistant
/// add-on streamt uploads via ingress (`ingress_stream: true`), zodat grotere
/// back-ups niet meer door de 16 MiB-standaardlimiet van de Supervisor worden
/// geweigerd.
pub const BACKUP_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Maximale uitgepakte grootte per bestand in de back-up (vooral `hems.db`).
/// De database zit gecomprimeerd in de zip; 8 GiB geeft ruime marge voor groei
/// (een zip van 500 MB kan tot ongeveer 5 GB database uitpakken) zonder
/// zip-bommen onbeperkt toe te staan.
pub const BACKUP_MAX_ENTRY_BYTES: u64 = 8 * 1024 * 1024 * 1024;

pub async fn system_diagnostics(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    let now = Utc::now();
    let uptime = (now - state.started_at).num_milliseconds() as f64 / 1000.0;
    Json(json!({
        "version": core.version,
        "uptime_s": (uptime * 10.0).round() / 10.0,
        "mode": crate::state::runtime_mode(&core.config),
        "safe_mode": core.safe_mode,
        "database": true,
        "optimizer": serde_json::to_value(&core.optimizer_status).unwrap_or(Value::Null),
        "adapters": core.adapter_health,
        "warnings": core.warnings,
        "battery_efficiency_calibration": crate::battery_efficiency::read_status(&state.data_dir),
        "data_health": {"meter": meter_health(core.house.meter.as_ref(), Some(now))},
        "control_plane": state.control_plane.status(),
        "features": serde_json::to_value(&core.config.features).unwrap_or(Value::Null),
    }))
}

pub async fn control_plane(State(state): State<AppStateArc>) -> Json<Value> {
    Json(state.control_plane.status())
}

#[derive(Deserialize)]
pub struct AuditQuery {
    #[serde(default = "default_audit_limit")]
    pub limit: i64,
}

fn default_audit_limit() -> i64 {
    50
}

pub async fn control_plane_audit(
    State(state): State<AppStateArc>,
    Query(query): Query<AuditQuery>,
) -> Response {
    let limit = query.limit.clamp(1, 500);
    match state.store.recent_audit(Some("control_plane"), limit) {
        Ok(events) => Json(json!({"events": events})).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": err.to_string()})),
        )
            .into_response(),
    }
}

/// Recursive redactie zoals Python `_redact_config`: elke key met
/// token/password/secret/api_key in de naam wordt geleegd.
fn redact_config(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut cleaned = serde_json::Map::new();
            for (key, item) in map {
                let lowered = key.to_lowercase();
                if ["token", "password", "secret", "api_key"]
                    .iter()
                    .any(|part| lowered.contains(part))
                {
                    cleaned.insert(key.clone(), Value::String(String::new()));
                } else {
                    cleaned.insert(key.clone(), redact_config(item));
                }
            }
            Value::Object(cleaned)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_config).collect()),
        other => other.clone(),
    }
}

fn admin_only(headers: &HeaderMap, state: &AppState, detail: &str) -> Option<Response> {
    if authorized(headers, &config_token(state)) {
        None
    } else {
        Some((
            StatusCode::FORBIDDEN,
            Json(json!({"detail": detail})),
        )
            .into_response())
    }
}

pub async fn system_backup(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = admin_only(&headers, &state, "Backup vereist beheerdersrechten") {
        return response;
    }
    let core = state.core.read().await;
    // Pariteit met Python `_public_config`: ere.api_token_set + geleegd token.
    let public = public_config_value(&core.config);
    let payload = json!({
        "created_at": iso(Utc::now()),
        "version": core.version,
        "config": redact_config(&public),
        "manifest": {
            "format": "kd-energy-control-config-backup",
            "schema": core.config.version,
            "files": ["config.json"],
        },
    });
    let filename = format!(
        "kd-energy-control-backup-{}.json",
        Utc::now().format("%Y%m%d-%H%M%S")
    );
    (
        [(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )],
        Json(payload),
    )
        .into_response()
}

pub async fn system_backup_full(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = admin_only(
        &headers,
        &state,
        "Volledige back-up vereist beheerdersrechten",
    ) {
        return response;
    }
    let stamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let data_dir = state
        .config_path
        .parent()
        .unwrap_or_else(|| Path::new("/data"))
        .to_path_buf();
    let (config_value, schema_version) = {
        let core = state.core.read().await;
        (
            core.config.to_json().unwrap_or(Value::Null),
            core.config.version,
        )
    };
    let store = state.store.clone();
    let build_dir = data_dir.clone();
    let build_stamp = stamp.clone();
    let built = tokio::task::spawn_blocking(move || {
        build_full_backup(
            &store,
            &build_dir,
            &build_stamp,
            &config_value,
            schema_version,
        )
    })
    .await;
    let zip_path = match built {
        Ok(Ok(path)) => path,
        Ok(Err(err)) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": err})),
            )
                .into_response()
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": format!("back-up maken mislukt: {err}")})),
            )
                .into_response()
        }
    };
    let size = match std::fs::metadata(&zip_path) {
        Ok(metadata) => metadata.len(),
        Err(err) => {
            let _ = std::fs::remove_file(&zip_path);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": format!("back-up lezen mislukt: {err}")})),
            )
                .into_response();
        }
    };
    let file = match tokio::fs::File::open(&zip_path).await {
        Ok(file) => file,
        Err(err) => {
            let _ = std::fs::remove_file(&zip_path);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": format!("back-up openen mislukt: {err}")})),
            )
                .into_response();
        }
    };
    // De tijdelijke zip wordt verwijderd zodra de response-stream klaar is of
    // de client voortijdig afhaakt (guard in de stream-state).
    let guard = BackupFileGuard { path: zip_path };
    let stream = futures::stream::unfold((guard, file), |(guard, mut file)| async move {
        let mut buffer = vec![0u8; 64 * 1024];
        match tokio::io::AsyncReadExt::read(&mut file, &mut buffer).await {
            Ok(0) => {
                drop(file);
                drop(guard);
                None
            }
            Ok(read) => {
                buffer.truncate(read);
                Some((
                    Ok::<_, std::io::Error>(Bytes::from(buffer)),
                    (guard, file),
                ))
            }
            Err(error) => Some((Err(error), (guard, file))),
        }
    });
    let mut response = axum::body::Body::from_stream(stream).into_response();
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!(
        "attachment; filename=\"kd-energy-control-full-{stamp}.zip\""
    )) {
        response_headers.insert(header::CONTENT_DISPOSITION, value);
    }
    if let Ok(value) = HeaderValue::from_str(&size.to_string()) {
        response_headers.insert(header::CONTENT_LENGTH, value);
    }
    response
}

/// Verwijdert de tijdelijke back-upzip zodra de stream klaar is of afbreekt.
struct BackupFileGuard {
    path: PathBuf,
}

impl Drop for BackupFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Zip met manifest.json + config.json + hems.db, zoals Python
/// `create_full_backup`: consistente SQLite-kopie via VACUUM INTO. De zip wordt
/// naar een tijdelijk bestand geschreven en de database wordt erin gestreamd,
/// zodat een grote database niet volledig in het geheugen hoeft.
fn build_full_backup(
    store: &hems_ledger::LedgerStore,
    data_dir: &Path,
    stamp: &str,
    config_value: &Value,
    schema_version: i64,
) -> Result<PathBuf, String> {
    let backup_dir = data_dir.join("backups");
    std::fs::create_dir_all(&backup_dir).map_err(|e| format!("back-upmap: {e}"))?;
    let tmp_db = backup_dir.join(format!(".tmp-backup-{stamp}.db"));
    let zip_path = backup_dir.join(format!(
        "kd-energy-control-full-{stamp}-{}.zip",
        uuid::Uuid::new_v4().simple()
    ));
    let result: Result<PathBuf, String> = (|| {
        store
            .db()
            .backup_to(&tmp_db)
            .map_err(|e| e.0.clone())?;
        let manifest = json!({
            "format": BACKUP_FORMAT,
            "created_at": iso(Utc::now()),
            "version": schema_version,
            "files": ["config.json", "hems.db"],
        });
        let zip_file =
            std::fs::File::create(&zip_path).map_err(|e| format!("back-up schrijven: {e}"))?;
        let mut writer = zip::ZipWriter::new(zip_file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let config_bytes = serde_json::to_vec_pretty(config_value).map_err(|e| e.to_string())?;
        writer
            .start_file("manifest.json", options)
            .map_err(|e| e.to_string())?;
        std::io::Write::write_all(&mut writer, manifest.to_string().as_bytes())
            .map_err(|e| e.to_string())?;
        writer
            .start_file("config.json", options)
            .map_err(|e| e.to_string())?;
        std::io::Write::write_all(&mut writer, &config_bytes).map_err(|e| e.to_string())?;
        writer
            .start_file("hems.db", options)
            .map_err(|e| e.to_string())?;
        let mut db_file =
            std::fs::File::open(&tmp_db).map_err(|e| format!("lezen back-up-database: {e}"))?;
        std::io::copy(&mut db_file, &mut writer)
            .map_err(|e| format!("back-up-database schrijven: {e}"))?;
        writer.finish().map_err(|e| e.to_string())?;
        Ok(zip_path.clone())
    })();
    let _ = std::fs::remove_file(&tmp_db);
    if result.is_err() {
        let _ = std::fs::remove_file(&zip_path);
    }
    result
}

pub async fn system_restore(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if let Some(response) = admin_only(&headers, &state, "Restore vereist beheerdersrechten") {
        return response;
    }
    let data_dir = state
        .config_path
        .parent()
        .unwrap_or_else(|| Path::new("/data"))
        .to_path_buf();
    let upload_path = data_dir.join(format!(
        ".restore-upload-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    if let Err(err) = receive_restore_upload(request, &upload_path).await {
        let _ = tokio::fs::remove_file(&upload_path).await;
        return (StatusCode::BAD_REQUEST, Json(json!({"detail": err}))).into_response();
    }
    let stage_dir = data_dir.clone();
    let stage_upload = upload_path.clone();
    let staged = tokio::task::spawn_blocking(move || {
        stage_restore_from_file(&stage_dir, &stage_upload)
    })
    .await;
    let _ = tokio::fs::remove_file(&upload_path).await;
    match staged {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(err)) => (StatusCode::BAD_REQUEST, Json(json!({"detail": err}))).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("restore verwerken mislukt: {err}")})),
        )
            .into_response(),
    }
}

/// Streamt de request-body van een restore-upload naar een tijdelijk bestand
/// en bewaakt de maximale uploadgrootte. Zo hoeft een grote back-up niet
/// volledig in het geheugen te staan.
async fn receive_restore_upload(request: Request, upload_path: &Path) -> Result<u64, String> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(upload_path)
        .await
        .map_err(|e| format!("schrijven upload: {e}"))?;
    let mut stream = request.into_body().into_data_stream();
    let mut total: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("upload onderbroken: {e}"))?;
        total += chunk.len() as u64;
        if total > BACKUP_MAX_BYTES {
            return Err("back-up is te groot".into());
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("schrijven upload: {e}"))?;
    }
    file.flush()
        .await
        .map_err(|e| format!("schrijven upload: {e}"))?;
    Ok(total)
}

/// Port van Python `stage_restore`: zip valideren, uitpakken in
/// restore-staging en een marker wegschrijven voor de volgende start.
///
/// Deze variant leest de zip van schijf en streamt elk bestand naar de
/// staging-map, zodat een grote `hems.db` niet in het geheugen wordt geladen.
fn stage_restore_from_file(data_dir: &Path, upload_path: &Path) -> Result<Value, String> {
    let metadata = std::fs::metadata(upload_path).map_err(|e| format!("lezen upload: {e}"))?;
    if metadata.len() > BACKUP_MAX_BYTES {
        return Err("back-up is te groot".into());
    }
    let mut head = [0u8; 2];
    std::fs::File::open(upload_path)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut head))
        .map_err(|e| format!("lezen upload: {e}"))?;
    if head != *b"PK" {
        return Err("bestand is geen zip-back-up".into());
    }
    let staging = data_dir.join("restore-staging");
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(|e| format!("oude staging: {e}"))?;
    }
    std::fs::create_dir_all(&staging).map_err(|e| format!("staging-map: {e}"))?;
    let result: Result<Value, String> = (|| {
        let upload_file =
            std::fs::File::open(upload_path).map_err(|e| format!("openen upload: {e}"))?;
        let mut archive = zip::ZipArchive::new(upload_file).map_err(|e| e.to_string())?;
        for idx in 0..archive.len() {
            let mut entry = archive.by_index(idx).map_err(|e| e.to_string())?;
            let name = entry.name().to_string();
            // Sommige zip-programma's voegen expliciete mapentries toe; die
            // zijn onschadelijk en bevatten geen data.
            if name.ends_with('/') {
                continue;
            }
            if !matches!(name.as_str(), "manifest.json" | "config.json" | "hems.db") {
                return Err(format!("onverwacht bestand in back-up: {name:?}"));
            }
            if entry.size() > BACKUP_MAX_ENTRY_BYTES {
                return Err("back-upbestand is te groot".into());
            }
            let mut output = std::fs::File::create(staging.join(&name))
                .map_err(|e| format!("schrijven {name}: {e}"))?;
            let mut limited = std::io::Read::take(&mut entry, BACKUP_MAX_ENTRY_BYTES + 1);
            let written = std::io::copy(&mut limited, &mut output)
                .map_err(|e| format!("uitpakken {name}: {e}"))?;
            if written > BACKUP_MAX_ENTRY_BYTES {
                return Err("back-upbestand is te groot".into());
            }
        }
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(staging.join("manifest.json")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        if manifest.get("format").and_then(Value::as_str) != Some(BACKUP_FORMAT) {
            return Err("onbekend back-upformaat".into());
        }
        let config: Value = serde_json::from_slice(
            &std::fs::read(staging.join("config.json")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        if !config.is_object() {
            return Err("ongeldige configuratie in back-up".into());
        }
        // Valideer en migreer de Python-configuratie nu al, zodat een
        // incompatibele back-up direct met een duidelijke melding wordt
        // geweigerd in plaats van na de herstart stil op standaardwaarden te
        // vallen.
        hems_core::config::HemsConfig::from_value(config.clone())
            .map_err(|err| format!("configuratie in back-up is ongeldig: {err}"))?;
        let mut head = [0u8; 16];
        std::fs::File::open(staging.join("hems.db"))
            .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut head))
            .map_err(|e| format!("lezen back-up-database: {e}"))?;
        if head != *b"SQLite format 3\0" {
            return Err("database in back-up is geen SQLite-bestand".into());
        }
        let marker = json!({
            "created_at": iso(Utc::now()),
            "staging": staging,
            "manifest": manifest,
        });
        std::fs::write(data_dir.join("restore-pending.json"), marker.to_string())
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "ok": true,
            "restart_required": true,
            "created_at": marker["created_at"],
        }))
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
        // Een eerdere, geldige staging is hierboven al verwijderd; laat een
        // oude marker dan niet achter. Anders probeert de volgende start een
        // restore toe te passen waarvan de staging niet meer bestaat.
        let _ = std::fs::remove_file(data_dir.join("restore-pending.json"));
    }
    result
}

/// In-memory variant voor tests: schrijft de upload naar een tijdelijk bestand
/// en gebruikt daarna dezelfde bestandsgebaseerde staging als de HTTP-route.
#[cfg(test)]
fn stage_restore(data_dir: &Path, raw: &[u8]) -> Result<Value, String> {
    if raw.len() as u64 > BACKUP_MAX_BYTES {
        return Err("back-up is te groot".into());
    }
    if !raw.starts_with(b"PK") {
        return Err("bestand is geen zip-back-up".into());
    }
    let upload_path = data_dir.join(format!(
        ".restore-upload-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&upload_path, raw).map_err(|e| format!("schrijven upload: {e}"))?;
    let result = stage_restore_from_file(data_dir, &upload_path);
    let _ = std::fs::remove_file(&upload_path);
    result
}

pub async fn get_prices(
    State(state): State<AppStateArc>,
    Query(query): Query<RangeQuery>,
) -> Response {
    let hours = query.hours.unwrap_or(48).clamp(1, 168);
    let (start, end) = if query.start.is_some() || query.end.is_some() {
        match parse_range(&query, hours) {
            Ok(range) => range,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"detail": err.to_string()})),
                )
                    .into_response()
            }
        }
    } else {
        let start = floor_to(Utc::now(), QUARTER_MINUTES) - chrono::Duration::minutes(15);
        (start, start + chrono::Duration::hours(hours))
    };
    let wrap = |series: hems_core::domain::PriceSeries| {
        let current = series.at(Utc::now()).cloned();
        let negative_slots = series.negative_slots();
        json!({
            "series": series,
            "current": current,
            "negative_slots": negative_slots,
        })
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
        Some(series) => Json(wrap(series)).into_response(),
        None => {
            let service = hems_core::pricing::PriceService::new(&core.config);
            drop(core);
            match service.get_prices(start, end).await {
                Ok(series) => {
                    let mut core = state.core.write().await;
                    core.prices = Some(series.clone());
                    Json(wrap(series)).into_response()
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
    let plan = match &core.plan {
        Some(plan) => match serde_json::to_value(plan) {
            Ok(value) => value,
            Err(err) => {
                // NaN/inf in een veld zou hier kunnen stranden; meld het
                // expliciet in de logs in plaats van stil null te geven.
                tracing::warn!("plan serialiseren mislukt: {err}");
                Value::Null
            }
        },
        None => Value::Null,
    };
    let optimizer = serde_json::to_value(&core.optimizer_status).unwrap_or(Value::Null);
    Json(json!({"plan": plan, "optimizer": optimizer}))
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
    if config.optimizer.strategy == hems_core::domain::StrategyName::Off {
        let optimizer = {
            let core = state.core.read().await;
            serde_json::to_value(&core.optimizer_status).unwrap_or(Value::Null)
        };
        return Json(json!({
            "ok": false,
            "plan": Value::Null,
            "optimizer": optimizer,
            "message": "Planner staat uit.",
        }))
        .into_response();
    }
    if let Some(error) = crate::runtime::planner_guard_error(&config) {
        let now = Utc::now();
        let mut core = state.core.write().await;
        core.optimizer_status = hems_core::domain::OptimizerStatus {
            last_run: Some(now),
            next_run: Some(now + chrono::Duration::seconds(config.optimizer.interval_s)),
            last_solve_ms: 0.0,
            solver: String::new(),
            feasible: false,
            objective_eur: 0.0,
            strategy: config.optimizer.strategy,
            error: error.to_string(),
            dry_run: config.optimizer.dry_run,
        };
        let optimizer = serde_json::to_value(&core.optimizer_status).unwrap_or(Value::Null);
        drop(core);
        return Json(json!({
            "ok": false,
            "plan": Value::Null,
            "optimizer": optimizer,
            "message": "Geen plan berekend.",
        }))
        .into_response();
    }
    let now = Utc::now();
    let forecast = crate::runtime::refresh_forecast(&state, &config, &house, now).await;
    let home_model = crate::runtime::ensure_home_model(&state.store, &config, now);
    let planner = state.tasks.lock().await.step.planner.clone();
    let mut input = crate::runtime::build_optimization_input_with_planner(
        &config,
        &house,
        prices.as_ref(),
        forecast.as_ref(),
        Some(state.store.as_ref()),
        home_model.as_ref(),
        now,
        Some(&planner),
    );
    let tz = hems_core::timeutil::tz_or(&config.site.timezone);
    {
        let mut controller = state
            .battery_target
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        controller.apply(
            &config,
            Some(state.store.as_ref()),
            &house,
            &mut input,
            now,
            tz,
        );
    }
    let mut plan = hems_optimizer::optimize_async(input.clone()).await;
    {
        let controller = state
            .battery_target
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        controller.warn_target_shortfall(&mut plan, &input);
    }
    let manifests = hems_adapters::setup::plugin_manifests();
    let registry = hems_core::device_registry::DeviceRegistry::new(&config, &manifests);
    for issue in hems_core::plan_validation::validate_plan(
        &plan,
        &config,
        None,
        Some(&registry),
    ) {
        if !plan.warnings.contains(&issue) {
            plan.warnings.push(issue);
        }
    }
    let optimizer_status = hems_optimizer::OptimizerEngine.status(
        &plan,
        config.optimizer.interval_s,
        config.optimizer.dry_run,
    );
    if let Err(err) = state.store.save_plan(&plan) {
        tracing::warn!("plan opslaan mislukt: {err}");
    }
    let export_guard = crate::runtime::battery_export_guard(&config);
    let battery_warning = "Batterij niet in plan: besturing (SET_POWER) is niet beschikbaar of de batterij is offline.";
    let battery_missing = config.battery.enabled && !input.params.battery_enabled;
    if export_guard {
        let message = "Batterij-export uitgeschakeld: er is geen belastingcorrectie voor netstroom in de batterij geconfigureerd.";
        if !plan.warnings.iter().any(|item| item == message) {
            plan.warnings.push(message.to_string());
        }
    }
    if battery_missing && !plan.warnings.iter().any(|item| item == battery_warning) {
        plan.warnings.push(battery_warning.to_string());
    }
    let mut core = state.core.write().await;
    core.optimizer_status = optimizer_status;
    if export_guard {
        let message = "Batterij-export uitgeschakeld: er is geen belastingcorrectie voor netstroom in de batterij geconfigureerd.";
        if !core.warnings.iter().any(|item| item == message) {
            core.warnings.push(message.to_string());
        }
    }
    if battery_missing {
        if !core.warnings.iter().any(|item| item == battery_warning) {
            core.warnings.push(battery_warning.to_string());
        }
    } else {
        core.warnings.retain(|item| item != battery_warning);
    }
    if core.warnings.len() > 50 {
        let excess = core.warnings.len() - 50;
        core.warnings.drain(0..excess);
    }
    core.plan = Some(plan.clone());
    drop(core);
    state
        .deadman
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .touch(Some(Utc::now()));
    state.plan_notify.notify_one();
    let core = state.core.read().await;
    let optimizer = serde_json::to_value(&core.optimizer_status).unwrap_or(Value::Null);
    let plan_value = serde_json::to_value(&plan).unwrap_or(Value::Null);
    Json(json!({
        "ok": true,
        "plan": plan_value,
        "optimizer": optimizer,
        "message": "",
    }))
    .into_response()
}

pub async fn plan_evaluation(State(state): State<AppStateArc>) -> Response {
    match hems_ledger::evaluation::evaluate_latest_plan(&state.store) {
        Ok(evaluation) => Json(json!({
            "available": evaluation.is_some(),
            "evaluation": evaluation,
        }))
        .into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

#[derive(Deserialize)]
pub struct PlanExecutionQuery {
    #[serde(default)]
    pub slots: Option<i64>,
}

pub async fn plan_execution(
    State(state): State<AppStateArc>,
    Query(query): Query<PlanExecutionQuery>,
) -> Response {
    let slots = query.slots.unwrap_or(4);
    if !(1..=12).contains(&slots) {
        return bad_request("slots moet tussen 1 en 12 liggen");
    }
    match hems_ledger::evaluation::evaluate_recent_execution(&state.store, slots, None) {
        Ok(rows) => Json(json!({"slots": rows})).into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

pub async fn model_health(State(state): State<AppStateArc>) -> Response {
    let evaluation = match hems_ledger::evaluation::evaluate_latest_plan(&state.store) {
        Ok(evaluation) => evaluation,
        Err(err) => return server_error(err.to_string()),
    };
    let model = hems_ledger::home_model::load_home_model(&state.store);
    let previous_available = state
        .store
        .get_setting(hems_ledger::home_model::PREVIOUS_KEY)
        .map(|value| value.is_some())
        .unwrap_or(false);
    Json(json!({
        "available": model.is_some(),
        "model": model,
        "previous_available": previous_available,
        "evaluation": evaluation,
    }))
    .into_response()
}

pub async fn model_rollback(State(state): State<AppStateArc>) -> Response {
    match hems_ledger::home_model::rollback_home_model(&state.store) {
        Ok(Some(model)) => {
            let trained_at = model
                .trained_at
                .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false);
            let _ = state.store.audit(
                "ui",
                "home_model_rollback",
                Some(&json!({"trained_at": trained_at})),
            );
            Json(json!({"ok": true, "model": model})).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Geen vorige modelversie beschikbaar"})),
        )
            .into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

#[derive(Deserialize)]
pub struct BacktestQuery {
    #[serde(default)]
    pub days: Option<i64>,
}

pub async fn backtest(
    State(state): State<AppStateArc>,
    Query(query): Query<BacktestQuery>,
) -> Response {
    let days = query.days.unwrap_or(7);
    if !(1..=90).contains(&days) {
        return bad_request("days moet tussen 1 en 90 liggen");
    }
    let end = Utc::now();
    let start = end - chrono::Duration::days(days);
    let config = state.core.read().await.config.clone();
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || {
        crate::backtest::run_backtest(&store, &config, start, end)
    })
    .await
    {
        Ok(result) => Json(serde_json::to_value(result).unwrap_or(Value::Null)).into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

#[derive(Deserialize)]
pub struct PresetsQuery {
    #[serde(default)]
    pub days: Option<i64>,
}

pub async fn plan_presets(
    State(state): State<AppStateArc>,
    Query(query): Query<PresetsQuery>,
) -> Response {
    let days = query.days.unwrap_or(1);
    if !(1..=14).contains(&days) {
        return bad_request("days moet tussen 1 en 14 liggen");
    }
    let end = Utc::now();
    let start = end - chrono::Duration::days(days);
    let config = state.core.read().await.config.clone();
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || {
        crate::backtest::compare_presets(&store, &config, start, end)
    })
    .await
    {
        Ok(results) => {
            let baseline = results
                .iter()
                .find(|(key, _)| key == crate::backtest::NO_SMART_CONTROL)
                .map(|(_, result)| result.optimized_cost_eur)
                .unwrap_or(0.0);
            let actual_cost = results
                .first()
                .map(|(_, result)| result.actual_cost_eur)
                .unwrap_or(0.0);
            let entries: Vec<Value> = results
                .iter()
                .map(|(key, result)| {
                    let mut value = serde_json::to_value(result).unwrap_or(Value::Null);
                    if let Some(object) = value.as_object_mut() {
                        object.insert("key".to_string(), json!(key));
                        object.insert(
                            "label".to_string(),
                            json!(crate::backtest::comparison_label(key)),
                        );
                    }
                    value
                })
                .collect();
            Json(json!({
                "period": {
                    "start": start.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false),
                    "end": end.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false),
                },
                "actual_cost_eur": actual_cost,
                "baseline_cost_eur": baseline,
                "results": entries,
            }))
            .into_response()
        }
        Err(err) => server_error(err.to_string()),
    }
}

pub async fn forecast_status(State(state): State<AppStateArc>) -> Json<Value> {
    let config = state.core.read().await.config.clone();
    let service = state.forecast.lock().await;
    let mut payload = service.status(&config);
    let points: Vec<Value> = service
        .current()
        .map(|series| {
            series
                .points
                .iter()
                .map(|point| {
                    json!({
                        "start": point.start.to_rfc3339(),
                        "end": point.end.to_rfc3339(),
                        "pv_w": hems_core::domain::round_to(point.pv_w, 3),
                        "temperature_c": point.temperature_c,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    payload["points"] = json!(points);
    Json(payload)
}

#[derive(Deserialize)]
pub struct PlanHistoryQuery {
    #[serde(default = "default_plan_history_limit")]
    pub limit: i64,
}

fn default_plan_history_limit() -> i64 {
    20
}

pub async fn plan_history(
    State(state): State<AppStateArc>,
    Query(query): Query<PlanHistoryQuery>,
) -> Response {
    let limit = query.limit.clamp(1, 100);
    match state.store.plan_history(limit) {
        Ok(plans) => Json(json!({"plans": plans})).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": err.to_string()})),
        )
            .into_response(),
    }
}

pub(crate) fn bad_request(detail: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"detail": detail.into()})),
    )
        .into_response()
}

pub(crate) fn server_error(detail: impl Into<String>) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": detail.into()})),
    )
        .into_response()
}

/// Vaste kosten over een periode (port van `_standing_charges`).
fn standing_charges(config: &HemsConfig, start: DateTime<Utc>, end: DateTime<Utc>) -> f64 {
    let days = ((end - start).num_seconds() as f64 / 86400.0).max(0.0);
    let yearly = hems_core::pricing::TariffEngine::new(config).standing_charges_year(None);
    yearly * days / 365.0
}

fn asset_names(config: &HemsConfig) -> HashMap<String, String> {
    config
        .assets
        .iter()
        .map(|asset| (asset.id.clone(), asset.name.clone()))
        .collect()
}

pub(crate) fn config_tz(config: &HemsConfig) -> chrono_tz::Tz {
    hems_core::timeutil::tz_or(&config.site.timezone)
}

#[derive(Deserialize)]
pub struct SummaryQuery {
    #[serde(default)]
    pub period: Option<String>,
}

#[derive(Deserialize)]
pub struct RangeStartEndQuery {
    pub start: String,
    pub end: String,
}

fn parse_start_end(query: &RangeStartEndQuery) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
    let start = parse_datetime(&query.start).map_err(|err| err.to_string())?;
    let end = parse_datetime(&query.end).map_err(|err| err.to_string())?;
    Ok((start, end))
}

pub async fn ledger_summary(
    State(state): State<AppStateArc>,
    Query(query): Query<SummaryQuery>,
) -> Response {
    let core = state.core.read().await;
    let tz = config_tz(&core.config);
    let (start, end) =
        match hems_ledger::reporting::summary_period(query.period.as_deref(), tz, Utc::now()) {
            Ok(range) => range,
            Err(err) => return bad_request(err.to_string()),
        };
    let standing = standing_charges(&core.config, start, end);
    let summary = match state.store.summary(start, end, standing) {
        Ok(summary) => summary,
        Err(err) => return server_error(err.to_string()),
    };
    let names = asset_names(&core.config);
    let mut data = serde_json::to_value(&summary).unwrap_or_else(|_| json!({}));
    if let Some(object) = data.as_object_mut() {
        let per_asset_names: serde_json::Map<String, Value> = summary
            .per_asset
            .keys()
            .map(|asset_id| {
                (
                    asset_id.clone(),
                    json!(names
                        .get(asset_id)
                        .cloned()
                        .unwrap_or_else(|| asset_id.clone())),
                )
            })
            .collect();
        object.insert(
            "per_asset_names".to_string(),
            Value::Object(per_asset_names),
        );
        let tariff = hems_core::pricing::TariffEngine::new(&core.config).capacity_tariff(None);
        object.insert(
            "capacity_tariff".to_string(),
            tariff
                .and_then(|value| serde_json::to_value(value).ok())
                .unwrap_or(Value::Null),
        );
    }
    Json(data).into_response()
}

#[derive(Deserialize)]
pub struct OverviewQuery {
    pub start: String,
    pub end: String,
    #[serde(default = "default_group")]
    pub group: String,
    #[serde(default = "default_true")]
    pub compare: bool,
}

fn default_group() -> String {
    "day".to_string()
}

fn default_true() -> bool {
    true
}

pub async fn ledger_overview(
    State(state): State<AppStateArc>,
    Query(query): Query<OverviewQuery>,
) -> Response {
    let (start, end) = match parse_start_end(&RangeStartEndQuery {
        start: query.start.clone(),
        end: query.end.clone(),
    }) {
        Ok(range) => range,
        Err(detail) => return bad_request(detail),
    };
    if end <= start {
        return bad_request("Einde moet na het begin liggen");
    }
    if end - start > chrono::Duration::days(366) {
        return bad_request("Periode is maximaal één jaar");
    }
    let core = state.core.read().await;
    let tz = config_tz(&core.config);
    let names = asset_names(&core.config);
    let standing = standing_charges(&core.config, start, end);
    let mut data = match hems_ledger::reporting::build_overview(
        &state.store,
        start,
        end,
        &query.group,
        tz,
        standing,
        &names,
    ) {
        Ok(value) => value,
        Err(err) => return bad_request(err.to_string()),
    };
    if query.compare {
        let duration = end - start;
        let previous_start = start - duration;
        let previous_end = start;
        let previous_standing = standing_charges(&core.config, previous_start, previous_end);
        match hems_ledger::reporting::build_overview(
            &state.store,
            previous_start,
            previous_end,
            &query.group,
            tz,
            previous_standing,
            &names,
        ) {
            Ok(previous) => {
                let current_total = data["totals"]["total_eur"].as_f64().unwrap_or(0.0);
                let previous_total = previous["totals"]["total_eur"].as_f64().unwrap_or(0.0);
                let delta_total = current_total - previous_total;
                let pct = if previous_total != 0.0 {
                    json!(hems_core::domain::round_to(
                        delta_total / previous_total * 100.0,
                        1
                    ))
                } else {
                    Value::Null
                };
                if let Some(object) = data.as_object_mut() {
                    object.insert("previous".to_string(), previous["totals"].clone());
                    object.insert("previous_series".to_string(), previous["series"].clone());
                    object.insert(
                        "delta".to_string(),
                        json!({
                            "total_eur": hems_core::domain::round_to(delta_total, 3),
                            "pct": pct,
                        }),
                    );
                }
            }
            Err(err) => return server_error(err.to_string()),
        }
    }
    Json(data).into_response()
}

pub async fn ledger_energy(
    State(state): State<AppStateArc>,
    Query(query): Query<RangeStartEndQuery>,
) -> Response {
    let (start, end) = match parse_start_end(&query) {
        Ok(range) => range,
        Err(detail) => return bad_request(detail),
    };
    if end <= start {
        return bad_request("Einde moet na het begin liggen");
    }
    if end - start > chrono::Duration::days(366) {
        return bad_request("Periode is maximaal één jaar");
    }
    let core = state.core.read().await;
    let names = asset_names(&core.config);
    match hems_ledger::reporting::build_energy(
        &state.store,
        start,
        end,
        &core.config.battery.asset_id,
        &names,
    ) {
        Ok(value) => Json(value).into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

#[derive(Deserialize)]
pub struct DayQuery {
    pub day: String,
}

pub async fn ledger_day(
    State(state): State<AppStateArc>,
    Query(query): Query<DayQuery>,
) -> Response {
    let day = match chrono::NaiveDate::parse_from_str(query.day.trim(), "%Y-%m-%d") {
        Ok(day) => day,
        Err(_) => return bad_request("Ongeldige datum"),
    };
    let core = state.core.read().await;
    let tz = config_tz(&core.config);
    let (start, end) = hems_core::timeutil::local_day_bounds(day, tz);
    let standing = standing_charges(&core.config, start, end);
    match hems_ledger::reporting::build_day(
        &state.store,
        day,
        tz,
        standing,
        &asset_names(&core.config),
    ) {
        Ok(value) => Json(value).into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

#[derive(Deserialize)]
pub struct BatteryHistoryQuery {
    pub start: String,
    pub end: String,
    #[serde(default)]
    pub asset_id: Option<String>,
}

pub async fn battery_history(
    State(state): State<AppStateArc>,
    Query(query): Query<BatteryHistoryQuery>,
) -> Response {
    let (start, end) = match parse_start_end(&RangeStartEndQuery {
        start: query.start.clone(),
        end: query.end.clone(),
    }) {
        Ok(range) => range,
        Err(detail) => return bad_request(detail),
    };
    let core = state.core.read().await;
    let target = query
        .asset_id
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| core.config.battery.asset_id.clone());
    match hems_ledger::reporting::battery_history(&state.store, start, end, &target) {
        Ok(value) => Json(value).into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

pub async fn ledger_intervals(
    State(state): State<AppStateArc>,
    Query(query): Query<RangeStartEndQuery>,
) -> Response {
    let (start, end) = match parse_start_end(&query) {
        Ok(range) => range,
        Err(detail) => return bad_request(detail),
    };
    let intervals = match state.store.energy_intervals(start, end) {
        Ok(rows) => rows
            .into_iter()
            .map(|mut row| {
                row.remove("detail_json");
                Value::Object(row)
            })
            .collect::<Vec<_>>(),
        Err(err) => return server_error(err.to_string()),
    };
    let allocations = match state.store.allocations_between(start, end, None) {
        Ok(rows) => rows,
        Err(err) => return server_error(err.to_string()),
    };
    Json(json!({"intervals": intervals, "allocations": allocations})).into_response()
}

#[derive(Deserialize)]
pub struct DailyQuery {
    #[serde(default)]
    pub days: Option<i64>,
}

pub async fn ledger_daily(
    State(state): State<AppStateArc>,
    Query(query): Query<DailyQuery>,
) -> Response {
    let days = query.days.unwrap_or(30);
    if !(1..=365).contains(&days) {
        return bad_request("days moet tussen 1 en 365 liggen");
    }
    let core = state.core.read().await;
    let end = Utc::now() + chrono::Duration::hours(1);
    let start = end - chrono::Duration::days(days);
    match state
        .store
        .daily_costs(start, end, &core.config.site.timezone)
    {
        Ok(days) => Json(json!({"days": days})).into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

#[derive(Deserialize)]
pub struct LimitQuery {
    #[serde(default)]
    pub limit: Option<i64>,
}

pub async fn ev_sessions(
    State(state): State<AppStateArc>,
    Query(query): Query<LimitQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return bad_request("limit moet tussen 1 en 200 liggen");
    }
    match state.store.recent_ev_sessions(limit) {
        Ok(sessions) => Json(json!({"sessions": sessions})).into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

pub async fn ev_session(
    State(state): State<AppStateArc>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    match state.store.get_ev_session(&session_id) {
        Ok(Some(session)) => {
            let meter_values = match state.store.ev_meter_values(&session_id) {
                Ok(values) => values,
                Err(err) => return server_error(err.to_string()),
            };
            Json(json!({"session": session, "meter_values": meter_values})).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Sessie niet gevonden"})),
        )
            .into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

pub async fn finalize_ev_session(
    State(state): State<AppStateArc>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    let config = state.core.read().await.config.clone();
    match hems_ledger::ev_costs::EvCostService::new(&state.store, &config)
        .finalize_session(&session_id)
    {
        Ok(Some(session)) => Json(json!({"ok": true, "session": session})).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Sessie niet gevonden"})),
        )
            .into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

#[derive(Deserialize)]
pub struct EnabledBody {
    pub enabled: bool,
}

/// Port van `_public_config`: configuratie voor de UI, zonder het ERE-token.
fn public_config_value(config: &HemsConfig) -> Value {
    let mut value = config.to_json().unwrap_or(Value::Null);
    if let Some(ere) = value.get_mut("ere").and_then(Value::as_object_mut) {
        // Het ERE-token staat wel in `config.json`, maar wordt nooit via de
        // publieke API teruggegeven; de UI ziet alleen `api_token_set`.
        ere.insert(
            "api_token_set".to_string(),
            json!(!config.ere.api_token.is_empty()),
        );
        ere.insert("api_token".to_string(), json!(""));
    }
    value
}

pub async fn compensation_enabled(
    State(state): State<AppStateArc>,
    Json(body): Json<EnabledBody>,
) -> Response {
    let mut config = state.core.read().await.config.clone();
    config.compensation.enabled = body.enabled;
    match crate::setup::persist_and_reload(&state, config.clone()).await {
        Ok(_) => {
            let _ = state.store.audit(
                "ui",
                "compensation_enabled_changed",
                Some(&json!({"enabled": body.enabled})),
            );
            Json(json!({
                "ok": true,
                "enabled": body.enabled,
                "config": public_config_value(&config),
            }))
            .into_response()
        }
        Err(response) => response,
    }
}

pub async fn compensation_remove(State(state): State<AppStateArc>) -> Response {
    let mut config = state.core.read().await.config.clone();
    config.compensation.enabled = false;
    config.compensation.mode = "fixed".to_string();
    config.compensation.rate_eur_kwh = 0.0;
    config.compensation.dynamic_surcharge_eur_kwh = 0.0;
    config.compensation.dynamic_surcharge_pct = 0.0;
    config.compensation.backup_rate_eur_kwh = 0.0;
    match crate::setup::persist_and_reload(&state, config.clone()).await {
        Ok(_) => {
            let _ = state
                .store
                .audit("ui", "compensation_removed", Some(&json!({})));
            Json(json!({
                "ok": true,
                "config": public_config_value(&config),
            }))
            .into_response()
        }
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(default)]
pub struct CompensationPreviewRequest {
    pub mode: String,
    pub rate_eur_kwh: f64,
    pub dynamic_surcharge_eur_kwh: f64,
    pub dynamic_surcharge_pct: f64,
    pub dynamic_interval: String,
    pub backup_rate_eur_kwh: f64,
}

impl Default for CompensationPreviewRequest {
    fn default() -> Self {
        Self {
            mode: "fixed".to_string(),
            rate_eur_kwh: 0.0,
            dynamic_surcharge_eur_kwh: 0.0,
            dynamic_surcharge_pct: 0.0,
            dynamic_interval: "hour".to_string(),
            backup_rate_eur_kwh: 0.0,
        }
    }
}

pub async fn compensation_preview(
    State(state): State<AppStateArc>,
    Json(body): Json<CompensationPreviewRequest>,
) -> Response {
    let mode = if body.mode == "dynamic" {
        "dynamic"
    } else {
        "fixed"
    };
    let interval = if body.dynamic_interval == "quarter" {
        "quarter"
    } else {
        "hour"
    };
    let now = Utc::now();
    let (start, end) = if interval == "hour" {
        let start = floor_to(now, 60);
        (start, start + chrono::Duration::hours(1))
    } else {
        match state.store.price_at(now) {
            Ok(Some(current)) => (current.start, current.end),
            _ => {
                let start = floor_to(now, QUARTER_MINUTES);
                (start, start + chrono::Duration::minutes(QUARTER_MINUTES))
            }
        }
    };
    let running_prices = state.core.read().await.prices.clone();
    let mut slots: Vec<hems_core::domain::PriceSlot> = match &running_prices {
        Some(series) if !series.slots.is_empty() => series
            .between(start, end)
            .into_iter()
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    if slots.is_empty() {
        slots = state
            .store
            .price_series(start, end)
            .map(|series| series.slots)
            .unwrap_or_default();
    }
    let (rate, market, using_backup) = if mode == "fixed" {
        (body.rate_eur_kwh.max(0.0), None, false)
    } else {
        let mut total_duration = 0.0;
        let mut weighted = 0.0;
        for slot in &slots {
            if let Some(price) = slot.market_eur_kwh {
                let duration = slot.duration_h();
                total_duration += duration;
                weighted += price * duration;
            }
        }
        let market = if total_duration > 0.0 {
            Some(weighted / total_duration)
        } else {
            None
        };
        let using_backup = market.map(|value| value.abs() < 1e-9).unwrap_or(true);
        let calculated = hems_ledger::compensation::average_rate(
            &slots,
            "dynamic",
            body.rate_eur_kwh,
            body.dynamic_surcharge_eur_kwh,
            body.dynamic_surcharge_pct,
            body.backup_rate_eur_kwh,
            interval,
        );
        (
            calculated.unwrap_or_else(|| body.backup_rate_eur_kwh.max(0.0)),
            market,
            using_backup,
        )
    };
    Json(json!({
        "ok": true,
        "mode": mode,
        "interval": interval,
        "rate_eur_kwh": hems_core::domain::round_to(rate, 6),
        "market_price_eur_kwh": market.map(|value| hems_core::domain::round_to(value, 6)),
        "surcharge_eur_kwh": body.dynamic_surcharge_eur_kwh,
        "surcharge_pct": body.dynamic_surcharge_pct,
        "backup_rate_eur_kwh": body.backup_rate_eur_kwh,
        "using_backup": using_backup,
        "market_start": start.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false),
        "market_end": end.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false),
        "slots": slots.len(),
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct VehicleSelectionRequest {
    pub vehicle_id: String,
}

#[derive(Deserialize)]
pub struct VehicleProfilesRequest {
    #[serde(default)]
    pub vehicles: Vec<Value>,
    #[serde(default)]
    pub active_vehicle: String,
}

pub async fn vehicles_list(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    Json(json!({
        "vehicles": core.config.ev.vehicles,
        "active_vehicle": core.config.ev.active_vehicle,
    }))
}

pub async fn set_ev_vehicle(
    State(state): State<AppStateArc>,
    Json(body): Json<VehicleSelectionRequest>,
) -> Response {
    let mut config = state.core.read().await.config.clone();
    if !config
        .ev
        .vehicles
        .iter()
        .any(|vehicle| vehicle.id == body.vehicle_id)
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Onbekende auto"})),
        )
            .into_response();
    }
    config.ev.active_vehicle = body.vehicle_id.clone();
    match crate::setup::persist_and_reload(&state, config).await {
        Ok(_) => {
            // Een expliciete keuze van de gebruiker wint van de automatische
            // stekkerdetectie (net als Python in `PUT /api/ev/vehicle`).
            if let Ok(mut override_id) = state.active_vehicle_override.write() {
                *override_id = None;
            }
            refresh_vehicle_soc_for_selection(state.clone());
            let _ = state.store.audit(
                "ui",
                "ev_vehicle_changed",
                Some(&json!({"vehicle": body.vehicle_id})),
            );
            Json(json!({"ok": true, "active_vehicle": body.vehicle_id})).into_response()
        }
        Err(response) => response,
    }
}

pub async fn set_vehicles(
    State(state): State<AppStateArc>,
    Json(body): Json<VehicleProfilesRequest>,
) -> Response {
    if body.vehicles.is_empty() {
        return bad_request("Minimaal één auto is verplicht");
    }
    let mut profiles: Vec<hems_core::config::VehicleProfile> = Vec::new();
    for value in &body.vehicles {
        match serde_json::from_value::<hems_core::config::VehicleProfile>(value.clone()) {
            Ok(profile) => profiles.push(profile),
            Err(err) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": format!("ongeldige auto: {err}")})),
                )
                    .into_response()
            }
        }
    }
    let ids: Vec<String> = profiles.iter().map(|profile| profile.id.clone()).collect();
    let active_vehicle = if ids.contains(&body.active_vehicle) {
        body.active_vehicle.clone()
    } else {
        profiles[0].id.clone()
    };
    let mut config = state.core.read().await.config.clone();
    config.ev.vehicles = profiles;
    config.ev.active_vehicle = active_vehicle.clone();
    match crate::setup::persist_and_reload(&state, config.clone()).await {
        Ok(_) => {
            // Ook een wijziging via de voertuigwizard is een expliciete keuze;
            // anders zou een oude stekker-override de gekozen auto blijven
            // overschrijven (Python vergat dit hier schoon te maken).
            if let Ok(mut override_id) = state.active_vehicle_override.write() {
                *override_id = None;
            }
            refresh_vehicle_soc_for_selection(state.clone());
            let _ = state.store.audit(
                "ui",
                "vehicles_updated",
                Some(&json!({"count": config.ev.vehicles.len()})),
            );
            Json(json!({
                "ok": true,
                "vehicles": config.ev.vehicles,
                "active_vehicle": active_vehicle,
            }))
            .into_response()
        }
        Err(response) => response,
    }
}

/// Haal na een expliciete voertuigkeuze de auto-SoC van het nieuwe profiel
/// geforceerd op de achtergrond op. Python wachtte hiermee tot de 30s-lus en
/// kon daardoor tot de volgende verversing de SoC van de vorige auto tonen.
fn refresh_vehicle_soc_for_selection(state: AppStateArc) {
    tokio::spawn(async move {
        let config = { state.core.read().await.config.clone() };
        let profile = config.ev.active_profile().cloned();
        state
            .vehicle_soc
            .refresh(&config, profile.as_ref(), true)
            .await;
    });
}

/// `GET /api/vehicles/ha-entities`: beschikbare HA-entiteiten voor de
/// EV-wizard (SoC, bereik, laadlimiet en stekker/laadstatus).
pub async fn vehicle_ha_entities(State(state): State<AppStateArc>) -> Json<Value> {
    let config = state.core.read().await.config.clone();
    Json(crate::vehicle_soc::ha_entities(&config).await)
}

pub async fn energy_house(State(state): State<AppStateArc>) -> Json<Value> {
    let (config, house) = {
        let core = state.core.read().await;
        (core.config.clone(), core.house.clone())
    };
    let now = Utc::now();
    let tz = config_tz(&config);
    let (start, end) = match hems_ledger::reporting::summary_period(Some("today"), tz, now) {
        Ok(range) => range,
        Err(_) => {
            let today = now.with_timezone(&tz).date_naive();
            hems_core::timeutil::local_day_bounds(today, tz)
        }
    };
    let intervals = state.store.energy_intervals(start, end).unwrap_or_default();
    let allocations = state
        .store
        .allocations_between(start, end, None)
        .unwrap_or_default();
    Json(hems_core::energy_house::build_energy_house(
        &house,
        &config,
        &intervals,
        &allocations,
        Some(now),
    ))
}

pub async fn heatpump(State(state): State<AppStateArc>) -> Response {
    let (config, house) = {
        let core = state.core.read().await;
        (core.config.clone(), core.house.clone())
    };
    let asset = config
        .assets
        .iter()
        .find(|asset| asset.kind == hems_core::domain::AssetKind::HeatPump)
        .cloned();
    let (health, warnings) = match &asset {
        Some(asset) => {
            let adapters = state.adapters.read().await;
            (
                adapters.adapter_health(&asset.adapter),
                adapters.adapter_warnings(&asset.adapter),
            )
        }
        None => (None, Vec::new()),
    };
    match crate::heatpump::build_heatpump_payload(
        &state.store,
        &config,
        &house,
        Utc::now(),
        health.as_deref(),
        &warnings,
    ) {
        Ok(value) => Json(value).into_response(),
        Err(err) => server_error(err.to_string()),
    }
}

pub async fn devices(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    let manifests = hems_adapters::setup::plugin_manifests();
    let registry = DeviceRegistry::new(&core.config, &manifests);
    let devices: Vec<Value> = core
        .config
        .assets
        .iter()
        .map(|asset| {
            let asset_state = core
                .house
                .assets
                .iter()
                .find(|item| item.asset_id == asset.id);
            let descriptor = registry.get(&asset.id);
            let adapter_health = core
                .adapter_health
                .get(&asset.adapter)
                .cloned()
                .unwrap_or_else(|| "unknown".to_string());
            json!({
                "config": asset,
                "state": asset_state,
                "descriptor": descriptor.map(|item| item.as_dict()),
                "adapter_health": adapter_health,
                "writable": descriptor.map(|item| item.writable).unwrap_or(false),
            })
        })
        .collect();
    Json(json!({
        "devices": devices,
        "registry": registry.as_list(),
        "adapters": core.adapter_health,
    }))
}

pub async fn meta(State(state): State<AppStateArc>) -> Json<Value> {
    let core = state.core.read().await;
    let strategies = json!([
        {"value": "cost_minimization", "label": "Kostenminimalisatie"},
        {"value": "self_consumption", "label": "Zelfconsumptie"},
        {"value": "off", "label": "Uit"},
    ]);
    let tax_tables: serde_json::Map<String, Value> = config::tax_tables()
        .into_iter()
        .filter_map(|(year, table)| {
            serde_json::to_value(table)
                .ok()
                .map(|value| (year.to_string(), value))
        })
        .collect();
    let capacity_tariffs: serde_json::Map<String, Value> = config::capacity_tariffs()
        .into_iter()
        .filter_map(|tariff| {
            let key = format!("{}_{}", tariff.operator, tariff.year);
            serde_json::to_value(tariff)
                .ok()
                .map(|value| (key, value))
        })
        .collect();
    Json(json!({
        "version": core.version,
        "strategies": strategies,
        "contract_types": ["dynamic_quarter", "dynamic_hour", "fixed"],
        "tax_tables": tax_tables,
        "capacity_tariffs": capacity_tariffs,
        "operators": config::GRID_OPERATORS,
        "price_sources": ["epexprijzen", "manual"],
        "epexprijzen_providers": catalog::provider_payload(),
        "epexprijzen_verified": catalog::VERIFIED_ON,
        "demo": crate::state::runtime_demo(&core.config),
        "auth_required": !state.auth_token.is_empty(),
        "restart_required": false,
        "data_dir": state.data_dir.to_string_lossy(),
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

pub async fn mqtt_test(Json(config): Json<MqttConfig>) -> Json<Value> {
    Json(test_connection(&config))
}

pub async fn safety_safe(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Response {
    let token = config_token(&state);
    if !authorized(&headers, &token) {
        return unauthorized();
    }
    // Port van de Python `safe_defaults`-route: stuur alle schrijfbare assets
    // naar een veilige, passieve stand en geef de resultaten terug. Dit is
    // geen schakelaar voor `safe_mode`; de UI gebruikt hiervoor
    // `settings`/`safe_mode`.
    let config = state.core.read().await.config.clone();
    let results = state
        .adapters
        .read()
        .await
        .safe_defaults(&config, true, None)
        .await;
    let _ = state.store.audit("ui", "safe_defaults", None);
    Json(json!({"results": results})).into_response()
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
                let adapter_warnings = state.adapters.read().await.warnings();
                let config = state.core.read().await.config.clone();
                let tasks = state.tasks.lock().await.status(&config);
                let core = state.core.read().await;
                let payload = state.status_payload_with_tasks(&core, tasks, &adapter_warnings);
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

#[cfg(test)]
mod backup_compat_tests {
    use super::*;
    use std::io::Write as _;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "opencore-backup-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn backup_zip(config: &Value) -> Vec<u8> {
        let manifest = json!({
            "format": BACKUP_FORMAT,
            "created_at": "2026-12-10T00:00:00+00:00",
            "version": 1,
            "files": ["config.json", "hems.db"],
        });
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in [
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            ("config.json", serde_json::to_vec(config).unwrap()),
            ("hems.db", b"SQLite format 3\0".to_vec()),
        ] {
            writer.start_file(name, options).unwrap();
            writer.write_all(&bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn stage_restore_accepts_python_backup_and_validates_config() {
        let dir = temp_dir("accept");
        let config = serde_json::to_value(HemsConfig::default()).unwrap();
        let raw = backup_zip(&config);
        let result = stage_restore(&dir, &raw).unwrap();
        assert_eq!(result["ok"], json!(true));
        assert_eq!(result["restart_required"], json!(true));
        assert!(dir.join("restore-pending.json").is_file());
        assert!(dir.join("restore-staging").join("config.json").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_restore_rejects_invalid_config_before_restart() {
        let dir = temp_dir("invalid");
        let config = json!({"grid": {"fuse_a": 0.0}});
        let raw = backup_zip(&config);
        let error = stage_restore(&dir, &raw).unwrap_err();
        assert!(error.contains("configuratie in back-up is ongeldig"), "{error}");
        assert!(!dir.join("restore-pending.json").exists());
        assert!(!dir.join("restore-staging").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_upload_after_staging_removes_stale_marker() {
        let dir = temp_dir("stale");
        let config = serde_json::to_value(HemsConfig::default()).unwrap();
        let raw = backup_zip(&config);
        stage_restore(&dir, &raw).unwrap();
        assert!(dir.join("restore-pending.json").is_file());
        // Een niet-zip-upload raakt de bestaande staging niet aan; de eerder
        // klaargezette back-up blijft dus geldig.
        let error = stage_restore(&dir, b"geen zip").unwrap_err();
        assert!(error.contains("zip"), "{error}");
        assert!(dir.join("restore-pending.json").is_file());
        assert!(dir.join("restore-staging").is_dir());
        // Een zip met een ongeldige configuratie vervangt de staging wél en
        // moet daarna ook de oude marker opruimen.
        let broken = backup_zip(&json!({"grid": {"fuse_a": 0.0}}));
        let error = stage_restore(&dir, &broken).unwrap_err();
        assert!(error.contains("configuratie in back-up is ongeldig"), "{error}");
        assert!(!dir.join("restore-pending.json").exists());
        assert!(!dir.join("restore-staging").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod direct_api_tests {
    use super::*;
    use axum::http::HeaderValue;

    fn ip(value: &str) -> IpAddr {
        value.parse().unwrap()
    }

    fn headers(entries: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in entries {
            map.insert(
                axum::http::HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        map
    }

    #[test]
    fn guard_inactive_allows_direct_port_requests() {
        let access = direct_api_access(
            false,
            false,
            "",
            "/api/status",
            Some("example.local:8098"),
            Some(ip("203.0.113.9")),
            &HeaderMap::new(),
            true,
        );
        assert_eq!(access, DirectApiAccess::Allow);
    }

    #[test]
    fn health_is_always_allowed() {
        let access = direct_api_access(
            true,
            false,
            "geheim",
            "/api/health",
            Some("example.local:8098"),
            Some(ip("203.0.113.9")),
            &HeaderMap::new(),
            true,
        );
        assert_eq!(access, DirectApiAccess::Allow);
    }

    #[test]
    fn direct_port_is_blocked_even_from_loopback_or_with_ingress_headers() {
        let ingress = headers(&[("x-ingress-path", "/api/hassio_ingress/abc")]);
        for host in [
            "example.local:8098",
            "127.0.0.1:8098",
            "[::1]:8098",
        ] {
            let access = direct_api_access(
                true,
                false,
                "geheim",
                "/api/status",
                Some(host),
                Some(ip("127.0.0.1")),
                &ingress,
                true,
            );
            assert_eq!(access, DirectApiAccess::BlockDirectPort, "{host}");
        }
        assert!(is_direct_port_host("example.local:8099") == false);
        assert!(is_direct_port_host("8098") == false);
        assert!(is_direct_port_host("example.local:8098") == true);
    }

    #[test]
    fn loopback_and_supervisor_networks_are_allowed() {
        let normal = HeaderMap::new();
        for peer in [
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "172.30.32.2",
            "172.30.33.9",
            "::ffff:172.30.32.9",
        ] {
            let access = direct_api_access(
                true,
                false,
                "geheim",
                "/api/status",
                Some("homeassistant.local:8099"),
                Some(ip(peer)),
                &normal,
                true,
            );
            assert_eq!(access, DirectApiAccess::Allow, "{peer}");
        }
        for peer in ["172.30.31.9", "172.30.34.9", "192.168.1.50", "203.0.113.9"] {
            let access = direct_api_access(
                true,
                false,
                "geheim",
                "/api/status",
                Some("homeassistant.local:8099"),
                Some(ip(peer)),
                &normal,
                true,
            );
            assert_eq!(access, DirectApiAccess::BlockNoIngress, "{peer}");
        }
    }

    #[test]
    fn ingress_headers_from_untrusted_peers_are_not_honoured() {
        // Beveiligingsfix: Python vertrouwde deze headers van elke client.
        let ingress = headers(&[("x-ingress-path", "/")]);
        let access = direct_api_access(
            true,
            false,
            "geheim",
            "/api/status",
            Some("homeassistant.local:8099"),
            Some(ip("192.168.1.50")),
            &ingress,
            true,
        );
        assert_eq!(access, DirectApiAccess::BlockNoIngress);
    }

    #[test]
    fn without_peer_connect_info_ingress_headers_are_the_fallback() {
        let ingress = headers(&[("x-ingress-path", "/")]);
        assert_eq!(
            direct_api_access(
                true,
                false,
                "geheim",
                "/api/status",
                Some("homeassistant.local:8099"),
                None,
                &ingress,
                true
            ),
            DirectApiAccess::Allow
        );
        assert_eq!(
            direct_api_access(
                true,
                false,
                "geheim",
                "/api/status",
                Some("homeassistant.local:8099"),
                None,
                &HeaderMap::new(),
                true
            ),
            DirectApiAccess::BlockNoIngress
        );
        assert_eq!(
            direct_api_access(
                true,
                false,
                "geheim",
                "/api/status",
                Some("homeassistant.local:8099"),
                None,
                &ingress,
                false
            ),
            DirectApiAccess::BlockNoIngress
        );
    }

    #[test]
    fn direct_api_requires_an_admin_token() {
        // direct_api aan maar geen token: de bewaking blijft actief.
        assert_eq!(
            direct_api_access(
                true,
                true,
                "",
                "/api/status",
                Some("example.local:8098"),
                Some(ip("203.0.113.9")),
                &HeaderMap::new(),
                true
            ),
            DirectApiAccess::BlockDirectPort
        );
        assert_eq!(
            direct_api_access(
                true,
                true,
                "",
                "/api/status",
                Some("homeassistant.local:8099"),
                Some(ip("203.0.113.9")),
                &HeaderMap::new(),
                true
            ),
            DirectApiAccess::BlockNoIngress
        );
        // Met token opent direct_api ook de directe poort voor externe clients.
        assert_eq!(
            direct_api_access(
                true,
                true,
                "geheim",
                "/api/status",
                Some("example.local:8098"),
                Some(ip("203.0.113.9")),
                &HeaderMap::new(),
                true
            ),
            DirectApiAccess::Allow
        );
    }

    #[test]
    fn empty_ingress_headers_do_not_count() {
        let empty = headers(&[("x-ingress-path", ""), ("x-hass-source", "")]);
        assert!(!is_trusted_ingress(&empty, true));
        let source = headers(&[("x-hass-source", "core")]);
        assert!(is_trusted_ingress(&source, true));
        assert!(!is_trusted_ingress(&source, false));
    }
}

#[cfg(test)]
mod public_config_tests {
    use super::*;

    #[test]
    fn public_config_reports_token_state_without_leaking_it() {
        let mut config = HemsConfig::default();
        config.ere.api_token = "joulo-geheim".to_string();
        let value = public_config_value(&config);
        assert_eq!(value["ere"]["api_token"], json!(""));
        assert_eq!(value["ere"]["api_token_set"], json!(true));
        assert!(!value.to_string().contains("joulo-geheim"));

        config.ere.api_token.clear();
        let value = public_config_value(&config);
        assert_eq!(value["ere"]["api_token_set"], json!(false));
    }
}
