//! Joulo ERE-koppeling.
//!
//! Port van `hems/core/ere/` en de ERE-routes uit `hems/api/app.py`. De token
//! wordt als Bearer-token naar de Joulo-functie-API gestuurd en nooit gelogd
//! of in foutmeldingen opgenomen. De publieke ERE-marktprijs komt van
//! `joulo.nl/api/ere-price`; die feed blokkeert sommige standaard
//! User-Agents via Cloudflare, daarom sturen we een expliciete User-Agent mee.

use crate::state::AppState;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const USER_AGENT: &str = "opencore-energy-flow";
const POSITION_TIMEOUT_S: f64 = 15.0;
const PRICE_TIMEOUT_S: f64 = 10.0;
const PRICE_CACHE_S: u64 = 3600;
const PRICE_ENDPOINT_CACHE_S: u64 = 300;

#[derive(Debug)]
pub struct JouloError(pub String);

impl std::fmt::Display for JouloError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JouloError {}

#[derive(Default)]
struct EreCache {
    payload: Option<Value>,
    payload_at: Option<Instant>,
    price: Option<Value>,
    price_at: Option<Instant>,
}

static ERE_CACHE: OnceLock<Mutex<EreCache>> = OnceLock::new();

fn cache() -> &'static Mutex<EreCache> {
    ERE_CACHE.get_or_init(|| Mutex::new(EreCache::default()))
}

/// Wis de ERE-cache na een configuratiewijziging (token, aan/uit, URL's).
pub async fn clear_cache() {
    *cache().lock().await = EreCache::default();
}

fn normalize_token(token: &str) -> String {
    let trimmed = token.trim();
    if trimmed
        .get(..7)
        .map(|prefix| prefix.eq_ignore_ascii_case("bearer "))
        .unwrap_or(false)
    {
        trimmed[7..].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn http_client(timeout_s: f64) -> Result<reqwest::Client, JouloError> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(timeout_s))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|err| JouloError(format!("Joulo-verbinding mislukt: {err}")))
}

struct JouloClient {
    token: String,
    base_url: String,
    http: reqwest::Client,
}

impl JouloClient {
    fn new(token: &str, base_url: &str) -> Result<Self, JouloError> {
        let token = normalize_token(token);
        if token.is_empty() {
            return Err(JouloError("Joulo API-token ontbreekt".into()));
        }
        Ok(Self {
            token,
            base_url: base_url.trim_end_matches('/').to_string(),
            http: http_client(POSITION_TIMEOUT_S)?,
        })
    }

    async fn get(&self, path: &str, year: Option<i32>) -> Result<Value, JouloError> {
        let url = format!("{}/{}", self.base_url, path.trim_start_matches('/'));
        let mut request = self
            .http
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/json");
        if let Some(year) = year {
            request = request.query(&[("year", year)]);
        }
        let response = request
            .send()
            .await
            .map_err(|err| JouloError(format!("Joulo-verbinding mislukt: {err}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED
            || status == reqwest::StatusCode::FORBIDDEN
        {
            return Err(JouloError(
                "Joulo API-token is ongeldig of heeft onvoldoende rechten".into(),
            ));
        }
        if !status.is_success() {
            return Err(JouloError(format!(
                "Joulo API-fout: HTTP {}",
                status.as_u16()
            )));
        }
        response
            .json::<Value>()
            .await
            .map_err(|_| JouloError("Joulo gaf geen geldige JSON terug".into()))
    }

    async fn ere_position(&self, year: i32) -> Result<Value, JouloError> {
        let data = self.get("/ere-position", Some(year)).await?;
        if !data.is_object() {
            return Err(JouloError("Onverwacht ERE-position-antwoord".into()));
        }
        Ok(data)
    }

    async fn energy(&self) -> Result<Value, JouloError> {
        let data = self.get("/energy", None).await?;
        Ok(if data.is_object() {
            data
        } else {
            json!({"data": data})
        })
    }
}

async fn fetch_ere_price(url: &str) -> Result<Value, JouloError> {
    let http = http_client(PRICE_TIMEOUT_S)?;
    let response = http
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|err| JouloError(format!("ERE-prijsfeed onbereikbaar: {err}")))?;
    if !response.status().is_success() {
        return Err(JouloError(format!(
            "ERE-prijsfeed onbereikbaar: HTTP {}",
            response.status().as_u16()
        )));
    }
    let data = response
        .json::<Value>()
        .await
        .map_err(|_| JouloError("ERE-prijsfeed onbereikbaar: ongeldige JSON".into()))?;
    if !data.is_object() || data.get("ok") == Some(&Value::Bool(false)) {
        let message = data
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("ERE-prijsfeed gaf een fout terug");
        return Err(JouloError(message.to_string()));
    }
    Ok(data)
}

fn json_error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({"detail": detail.into()}))).into_response()
}

async fn ere_payload(state: &Arc<AppState>, force: bool) -> Result<Value, (StatusCode, String)> {
    let config = state.core.read().await.config.clone();
    let cfg = &config.ere;
    if !cfg.active {
        return Ok(json!({
            "enabled": false,
            "configured": !cfg.api_token.trim().is_empty(),
            "provider": cfg.provider,
            "position": Value::Null,
            "price": Value::Null,
        }));
    }
    if cfg.api_token.trim().is_empty() {
        return Ok(json!({
            "enabled": true,
            "configured": false,
            "provider": cfg.provider,
            "position": Value::Null,
            "price": Value::Null,
        }));
    }
    let provider = cfg.provider.trim().to_lowercase();
    if !provider.is_empty() && provider != "joulo" {
        return Err((
            StatusCode::BAD_REQUEST,
            "Alleen de Joulo-provider is geconfigureerd".to_string(),
        ));
    }

    let now = Instant::now();
    let ttl = Duration::from_secs(cfg.refresh_interval_s.clamp(60, 86400) as u64);
    if !force {
        let guard = cache().lock().await;
        if let (Some(payload), Some(at)) = (&guard.payload, guard.payload_at) {
            if now.duration_since(at) < ttl {
                return Ok(payload.clone());
            }
        }
    }

    let client = JouloClient::new(&cfg.api_token, &cfg.base_url)
        .map_err(|err| (StatusCode::BAD_REQUEST, err.0))?;
    let year = Utc::now().year();
    let position = client
        .ere_position(year)
        .await
        .map_err(|err| (StatusCode::BAD_GATEWAY, err.0))?;
    let energy = client.energy().await.ok();

    let cached_price = {
        let guard = cache().lock().await;
        if force {
            None
        } else {
            guard
                .price
                .clone()
                .filter(|_| {
                    guard
                        .price_at
                        .map(|at| now.duration_since(at) < Duration::from_secs(PRICE_CACHE_S))
                        .unwrap_or(false)
                })
        }
    };
    let price = match cached_price {
        Some(price) => Some(price),
        None => match fetch_ere_price(&cfg.price_url).await {
            Ok(price) => {
                let mut guard = cache().lock().await;
                guard.price = Some(price.clone());
                guard.price_at = Some(now);
                Some(price)
            }
            Err(_) => None,
        },
    };

    let payload = json!({
        "enabled": true,
        "configured": true,
        "provider": "joulo",
        "position": position,
        "energy": energy,
        "price": price,
        "fetched_at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
    });
    {
        let mut guard = cache().lock().await;
        guard.payload = Some(payload.clone());
        guard.payload_at = Some(now);
    }
    Ok(payload)
}

pub async fn ere_status(State(state): State<Arc<AppState>>) -> Response {
    match ere_payload(&state, false).await {
        Ok(payload) => Json(payload).into_response(),
        Err((status, detail)) => json_error(status, detail),
    }
}

pub async fn ere_refresh(State(state): State<Arc<AppState>>) -> Response {
    match ere_payload(&state, true).await {
        Ok(payload) => Json(payload).into_response(),
        Err((status, detail)) => json_error(status, detail),
    }
}

#[derive(Deserialize)]
pub struct EreEnabledBody {
    pub enabled: bool,
}

pub async fn ere_set_enabled(
    State(state): State<Arc<AppState>>,
    Json(body): Json<EreEnabledBody>,
) -> Response {
    let mut config = state.core.read().await.config.clone();
    config.ere.active = body.enabled;
    match crate::setup::persist_and_reload(&state, config.clone()).await {
        Ok(warnings) => {
            clear_cache().await;
            let _ = state.store.audit(
                "ui",
                "ere_enabled_changed",
                Some(&json!({"enabled": body.enabled})),
            );
            Json(json!({
                "ok": true,
                "enabled": body.enabled,
                "warnings": warnings,
            }))
            .into_response()
        }
        Err(response) => response,
    }
}

pub async fn ere_disconnect(State(state): State<Arc<AppState>>) -> Response {
    let mut config = state.core.read().await.config.clone();
    config.ere.active = false;
    config.ere.api_token.clear();
    config.ere.provider = "joulo".to_string();
    match crate::setup::persist_and_reload(&state, config.clone()).await {
        Ok(_) => {
            clear_cache().await;
            let _ = state
                .store
                .audit("ui", "ere_disconnected", Some(&json!({})));
            Json(json!({"ok": true})).into_response()
        }
        Err(response) => response,
    }
}

pub async fn ere_price(State(state): State<Arc<AppState>>) -> Response {
    let config = state.core.read().await.config.clone();
    let now = Instant::now();
    {
        let guard = cache().lock().await;
        if let (Some(price), Some(at)) = (&guard.price, guard.price_at) {
            if now.duration_since(at) < Duration::from_secs(PRICE_ENDPOINT_CACHE_S) {
                return Json(json!({"ok": true, "price": price})).into_response();
            }
        }
    }
    match fetch_ere_price(&config.ere.price_url).await {
        Ok(price) => {
            let mut guard = cache().lock().await;
            guard.price = Some(price.clone());
            guard.price_at = Some(now);
            Json(json!({"ok": true, "price": price})).into_response()
        }
        Err(err) => json_error(StatusCode::BAD_GATEWAY, err.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Query, State as AxumState};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use std::collections::HashMap;

    #[derive(Clone)]
    struct MockJoulo {
        token: String,
        user_agent: Arc<std::sync::Mutex<String>>,
    }

    fn authorized(headers: &HeaderMap, token: &str) -> bool {
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            == Some(format!("Bearer {token}").as_str())
    }

    async fn mock_position(
        AxumState(mock): AxumState<MockJoulo>,
        Query(query): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        if !authorized(&headers, &mock.token) {
            return (StatusCode::UNAUTHORIZED, Json(json!({"detail": "unauthorized"})));
        }
        if query.get("year").map(String::as_str) != Some("2027") {
            return (StatusCode::BAD_REQUEST, Json(json!({"detail": "jaar ontbreekt"})));
        }
        (
            StatusCode::OK,
            Json(json!({
                "compliance_year": 2027,
                "pending_ere": 0.9582,
                "total_expected_eur": 348.49
            })),
        )
    }

    async fn mock_energy() -> Json<Value> {
        // Een lijst: de client hoort die onder "data" te verpakken.
        Json(json!([{"month": "2027-01", "kwh": 120.5}]))
    }

    async fn mock_price(
        AxumState(mock): AxumState<MockJoulo>,
        headers: HeaderMap,
    ) -> Json<Value> {
        if let Some(ua) = headers.get("user-agent").and_then(|value| value.to_str().ok()) {
            *mock.user_agent.lock().unwrap() = ua.to_string();
        }
        Json(json!({"ok": true, "current": {"mid_eur": 0.071}}))
    }

    async fn mock_price_error() -> Json<Value> {
        Json(json!({"ok": false, "message": "feedfout"}))
    }

    async fn spawn_joulo(token: &str) -> (String, Arc<std::sync::Mutex<String>>) {
        let user_agent = Arc::new(std::sync::Mutex::new(String::new()));
        let mock = MockJoulo {
            token: token.to_string(),
            user_agent: user_agent.clone(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/functions/v1/api/ere-position", get(mock_position))
            .route("/functions/v1/api/energy", get(mock_energy))
            .route("/ere-price", get(mock_price))
            .route("/ere-price-error", get(mock_price_error))
            .with_state(mock);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), user_agent)
    }

    #[test]
    fn bearer_prefix_and_whitespace_are_stripped() {
        assert_eq!(normalize_token("  Bearer jpt_abc  "), "jpt_abc");
        assert_eq!(normalize_token("bearer jpt_abc"), "jpt_abc");
        assert_eq!(normalize_token("jpt_abc"), "jpt_abc");
        assert_eq!(normalize_token("   "), "");
    }

    #[tokio::test]
    async fn client_sends_token_and_year_and_wraps_energy() {
        let (base, _) = spawn_joulo("jpt_test").await;
        let client = JouloClient::new(
            "  Bearer jpt_test  ",
            &format!("{base}/functions/v1/api"),
        )
        .unwrap();

        let position = client.ere_position(2027).await.unwrap();
        assert_eq!(position["pending_ere"], json!(0.9582));

        let energy = client.energy().await.unwrap();
        assert!(energy["data"].is_array(), "{energy}");
    }

    #[tokio::test]
    async fn client_reports_rejected_token() {
        let (base, _) = spawn_joulo("jpt_test").await;
        let client =
            JouloClient::new("jpt_verkeerd", &format!("{base}/functions/v1/api")).unwrap();
        let error = client.ere_position(2027).await.unwrap_err();
        assert!(
            error.0.contains("ongeldig of heeft onvoldoende rechten"),
            "{error}"
        );
        assert!(!error.0.contains("jpt_verkeerd"), "token mag niet lekken");
    }

    #[tokio::test]
    async fn price_feed_uses_own_user_agent_and_rejects_error_payload() {
        let (base, user_agent) = spawn_joulo("jpt_test").await;
        let price = fetch_ere_price(&format!("{base}/ere-price"))
            .await
            .unwrap();
        assert_eq!(price["current"]["mid_eur"], json!(0.071));
        assert_eq!(*user_agent.lock().unwrap(), USER_AGENT);

        let error = fetch_ere_price(&format!("{base}/ere-price-error"))
            .await
            .unwrap_err();
        assert!(error.0.contains("feedfout"), "{error}");
    }
}
