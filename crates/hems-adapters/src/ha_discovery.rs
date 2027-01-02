//! Discovery van Home Assistant-integraties en hun entiteiten.
//!
//! Rust-port van `hems/plugins/ha_bridge/discovery.py`. De REST-API van Home
//! Assistant kent geen entiteitenregister; dat gaat via de WebSocket-API
//! (`config/entity_registry/list` en `config/device_registry/list`). Deze
//! module combineert die registry met `GET /api/states` (huidige waarde, naam,
//! eenheid, device_class), zodat de wizard integraties als Weheat kan tonen en
//! de entiteiten automatisch kan mappen.

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as RustlsError, SignatureScheme};

/// Entiteiten met deze categorieën nemen we wel mee in de lijst, maar niet in
/// de automatische mapping.
pub const SKIP_CATEGORIES: [&str; 2] = ["diagnostic", "config"];

#[derive(Debug, Clone, Error)]
#[error("{0}")]
pub struct HaDiscoveryError(pub String);

impl HaDiscoveryError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

// ---------------------------------------------------------------------------
// URL's
// ---------------------------------------------------------------------------

/// Kandidaat-URL's voor Home Assistant, in probeervolgorde.
///
/// * `10.0.10.10` (geen schema) → eerst `:8123`, dan poort 80;
/// * `http://10.0.10.10` (expliciet http, geen poort) → eerst poort 80, dan
///   `:8123`;
/// * `https://…` of een expliciete poort → alleen die URL.
pub fn candidate_urls(value: &str) -> Vec<String> {
    let text = value.trim().trim_end_matches('/');
    if text.is_empty() {
        return Vec::new();
    }
    if !text.contains("://") {
        let (authority, _) = authority_and_path(text);
        let Ok((_, port)) = host_port(authority) else {
            return vec![format!("http://{text}")];
        };
        if port.is_some() {
            return vec![format!("http://{text}")];
        }
        return vec![format!("http://{text}:8123"), format!("http://{text}")];
    }
    let Some((scheme, rest)) = text.split_once("://") else {
        return vec![text.to_string()];
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return vec![text.to_string()];
    }
    let (authority, path) = authority_and_path(rest);
    let Ok((host, port)) = host_port(authority) else {
        return vec![text.to_string()];
    };
    match port {
        None if path.is_empty() || path == "/" => {
            vec![format!("http://{authority}"), format!("http://{host}:8123")]
        }
        Some(8123) => vec![text.to_string(), format!("http://{host}")],
        Some(80) => vec![text.to_string(), format!("http://{host}:8123")],
        _ => vec![text.to_string()],
    }
}

/// Splits `host[:poort][/pad]` in de authority en het pad (zonder query/fragment).
fn authority_and_path(rest: &str) -> (&str, &str) {
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let remainder = &rest[end..];
    let path_end = remainder.find(['?', '#']).unwrap_or(remainder.len());
    (authority, &remainder[..path_end])
}

/// Haal host en expliciete poort uit de authority; `Err` bij een ongeldige poort.
fn host_port(authority: &str) -> Result<(String, Option<u16>), ()> {
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(stripped) = hostport.strip_prefix('[') {
        let Some(close) = stripped.find(']') else {
            return Err(());
        };
        let host = stripped[..close].to_lowercase();
        let rest = &stripped[close + 1..];
        if let Some(port) = rest.strip_prefix(':') {
            if port.is_empty() {
                return Ok((host, None));
            }
            return port
                .parse::<u16>()
                .map(|port| (host, Some(port)))
                .map_err(|_| ());
        }
        if rest.is_empty() {
            return Ok((host, None));
        }
        return Err(());
    }
    match hostport.rsplit_once(':') {
        Some((host, port)) => {
            if port.is_empty() {
                return Ok((host.to_lowercase(), None));
            }
            port.parse::<u16>()
                .map(|port| (host.to_lowercase(), Some(port)))
                .map_err(|_| ())
        }
        None => Ok((hostport.to_lowercase(), None)),
    }
}

/// Eerste kandidaat: bruikbare URL zonder de gebruiker te laten raden.
pub fn normalize_url(value: &str) -> String {
    candidate_urls(value).into_iter().next().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// REST
// ---------------------------------------------------------------------------

async fn json_response(response: reqwest::Response) -> Result<Value, HaDiscoveryError> {
    let status = response.status().as_u16();
    if status == 401 || status == 403 {
        return Err(HaDiscoveryError::new("Home Assistant weigert het token"));
    }
    if status >= 400 {
        return Err(HaDiscoveryError::new(format!(
            "Home Assistant gaf HTTP {status}"
        )));
    }
    response
        .json::<Value>()
        .await
        .map_err(|_| HaDiscoveryError::new("Home Assistant gaf geen JSON terug"))
}

async fn get_json(
    url: &str,
    token: &str,
    path: &str,
    timeout_s: f64,
    verify_tls: bool,
) -> Result<Value, HaDiscoveryError> {
    let base = normalize_url(url);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(timeout_s.max(0.5)))
        .danger_accept_invalid_certs(!verify_tls)
        .build()
        .map_err(|error| {
            HaDiscoveryError::new(format!("Home Assistant niet bereikbaar: {error}"))
        })?;
    let response = client
        .get(format!("{base}{path}"))
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .send()
        .await
        .map_err(|error| {
            HaDiscoveryError::new(format!("Home Assistant niet bereikbaar: {error}"))
        })?;
    json_response(response).await
}

/// Haal de HA-installatieconfig op, inclusief locatie en tijdzone.
pub async fn fetch_config(
    url: &str,
    token: &str,
    timeout_s: f64,
    verify_tls: bool,
) -> Result<Value, HaDiscoveryError> {
    let payload = get_json(url, token, "/api/config", timeout_s, verify_tls).await?;
    if !payload.is_object() {
        return Err(HaDiscoveryError::new("Onverwacht antwoord van /api/config"));
    }
    Ok(payload)
}

/// Alle staten in één REST-call, als `entity_id -> state`.
pub async fn fetch_states(
    url: &str,
    token: &str,
    timeout_s: f64,
    verify_tls: bool,
) -> Result<HashMap<String, Value>, HaDiscoveryError> {
    let payload = get_json(url, token, "/api/states", timeout_s, verify_tls).await?;
    let Value::Array(rows) = payload else {
        return Err(HaDiscoveryError::new("Onverwacht antwoord van /api/states"));
    };
    let mut states = HashMap::new();
    for row in rows {
        if let Some(entity_id) = row.get("entity_id").and_then(Value::as_str) {
            if !entity_id.is_empty() {
                states.insert(entity_id.to_string(), row);
            }
        }
    }
    Ok(states)
}

// ---------------------------------------------------------------------------
// WebSocket-registry
// ---------------------------------------------------------------------------

fn websocket_url(url: &str) -> String {
    let base = normalize_url(url);
    let mut ws = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("ws://{base}")
    };
    ws = ws.trim_end_matches('/').to_string();
    ws.push_str("/api/websocket");
    ws
}

#[derive(Debug)]
struct NoCertificateVerification;

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        let provider = rustls::crypto::ring::default_provider();
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        let provider = rustls::crypto::ring::default_provider();
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[allow(deprecated)]
fn ws_tls_config(verify_tls: bool) -> rustls::ClientConfig {
    let builder = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("rustls met standaardprotocolversies");
    if !verify_tls {
        // Zelfde gedrag als de HA-adapter: alleen voor expliciet uitgezette
        // certificaatcontrole; de handshakesignatuur wordt wel gecontroleerd.
        return builder
            .dangerous()
            .with_custom_certificate_verifier(std::sync::Arc::new(NoCertificateVerification))
            .with_no_client_auth();
    }
    let mut roots = rustls::RootCertStore::empty();
    match rustls_native_certs::load_native_certs() {
        Ok(certs) => {
            for cert in certs {
                let _ = roots.add(cert);
            }
        }
        Err(error) => {
            tracing::warn!(
                "Home Assistant-discovery: systeemcertificaten niet geladen ({error}); Mozilla-roots worden gebruikt"
            );
        }
    }
    if roots.is_empty() {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    builder.with_root_certificates(roots).with_no_client_auth()
}

async fn ws_send<S>(
    socket: &mut WebSocketStream<S>,
    payload: &Value,
) -> Result<(), HaDiscoveryError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    socket
        .send(Message::text(payload.to_string()))
        .await
        .map_err(|error| {
            HaDiscoveryError::new(format!("WebSocket naar Home Assistant mislukt: {error}"))
        })
}

async fn ws_read_json<S>(socket: &mut WebSocketStream<S>) -> Result<Value, HaDiscoveryError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str::<Value>(text.as_str()).map_err(|error| {
                    HaDiscoveryError::new(format!(
                        "WebSocket naar Home Assistant mislukt: ongeldige JSON ({error})"
                    ))
                });
            }
            Some(Ok(Message::Ping(payload))) => {
                let _ = socket.send(Message::Pong(payload)).await;
            }
            Some(Ok(Message::Close(_))) => {
                return Err(HaDiscoveryError::new(
                    "WebSocket naar Home Assistant mislukt: verbinding gesloten",
                ));
            }
            Some(Ok(_)) => continue,
            Some(Err(error)) => {
                return Err(HaDiscoveryError::new(format!(
                    "WebSocket naar Home Assistant mislukt: {error}"
                )));
            }
            None => {
                return Err(HaDiscoveryError::new(
                    "WebSocket naar Home Assistant mislukt: verbinding gesloten",
                ));
            }
        }
    }
}

/// Haal de entity- en device-registry op via de WebSocket-API.
async fn registry(
    url: &str,
    token: &str,
    timeout_s: f64,
    verify_tls: bool,
) -> Result<(Vec<Value>, Vec<Value>), HaDiscoveryError> {
    let ws_url = websocket_url(url);
    let operation = async {
        let request = ws_url.clone().into_client_request().map_err(|error| {
            HaDiscoveryError::new(format!("WebSocket naar Home Assistant mislukt: {error}"))
        })?;
        let connector = if ws_url.starts_with("wss://") {
            tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(ws_tls_config(verify_tls)))
        } else {
            tokio_tungstenite::Connector::Plain
        };
        let (mut socket, _) =
            tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
                .await
                .map_err(|error| {
                    HaDiscoveryError::new(format!("WebSocket naar Home Assistant mislukt: {error}"))
                })?;

        let hello = ws_read_json(&mut socket).await?;
        if hello.get("type").and_then(Value::as_str) != Some("auth_required") {
            return Err(HaDiscoveryError::new(
                "Onverwacht welkomstbericht van Home Assistant",
            ));
        }
        ws_send(&mut socket, &json!({"type": "auth", "access_token": token})).await?;
        let auth = ws_read_json(&mut socket).await?;
        if auth.get("type").and_then(Value::as_str) != Some("auth_ok") {
            return Err(HaDiscoveryError::new("Home Assistant weigert het token"));
        }

        let mut results: HashMap<i64, Vec<Value>> = HashMap::new();
        for (id, command) in [
            (1_i64, "config/entity_registry/list"),
            (2_i64, "config/device_registry/list"),
        ] {
            ws_send(&mut socket, &json!({"id": id, "type": command})).await?;
            loop {
                let message = ws_read_json(&mut socket).await?;
                if message.get("id").and_then(Value::as_i64) != Some(id) {
                    continue;
                }
                if message.get("success").and_then(Value::as_bool) != Some(true) {
                    let text = message
                        .get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("registry geweigerd");
                    return Err(HaDiscoveryError::new(format!("Home Assistant: {text}")));
                }
                let rows = message
                    .get("result")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                results.insert(id, rows);
                break;
            }
        }
        let _ = socket.close(None).await;
        Ok::<_, HaDiscoveryError>((
            results.remove(&1).unwrap_or_default(),
            results.remove(&2).unwrap_or_default(),
        ))
    };
    match tokio::time::timeout(Duration::from_secs_f64(timeout_s.max(0.5)), operation).await {
        Ok(result) => result,
        Err(_) => Err(HaDiscoveryError::new(
            "WebSocket naar Home Assistant mislukt: time-out",
        )),
    }
}

// ---------------------------------------------------------------------------
// Integraties en apparaten
// ---------------------------------------------------------------------------

fn value_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

fn capitalized(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

fn device_label(device: Option<&Value>, platform: &str) -> String {
    let name = device
        .map(|device| {
            let by_user = device
                .get("name_by_user")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let name = device
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !by_user.is_empty() {
                by_user.to_string()
            } else {
                name.to_string()
            }
        })
        .unwrap_or_default();
    if name.is_empty() {
        capitalized(platform)
    } else {
        name
    }
}

/// Lijst van (integratie, apparaat)-groepen met entiteiten.
pub async fn list_devices(
    url: &str,
    token: &str,
    platform: Option<&str>,
    timeout_s: f64,
    verify_tls: bool,
) -> Result<Vec<Value>, HaDiscoveryError> {
    let (entities, devices) = registry(url, token, timeout_s, verify_tls).await?;
    let devices_by_id: HashMap<String, &Value> = devices
        .iter()
        .filter_map(|device| {
            let id = value_text(device.get("id"));
            if id.is_empty() {
                None
            } else {
                Some((id, device))
            }
        })
        .collect();
    let mut groups: Vec<Value> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for entity in &entities {
        let entity_id = value_text(entity.get("entity_id"));
        let entity_platform = value_text(entity.get("platform"));
        if entity_id.is_empty() || entity_platform.is_empty() {
            continue;
        }
        if let Some(wanted) = platform {
            if !wanted.is_empty() && entity_platform != wanted {
                continue;
            }
        }
        let device_id = value_text(entity.get("device_id"));
        let key = format!("{entity_platform}:{device_id}");
        let position = match index.get(&key) {
            Some(position) => *position,
            None => {
                let group = json!({
                    "id": key.clone(),
                    "platform": entity_platform,
                    "device_id": device_id,
                    "name": "",
                    "manufacturer": "",
                    "model": "",
                    "entity_count": 0,
                });
                let position = groups.len();
                groups.push(group);
                index.insert(key.clone(), position);
                position
            }
        };
        let group = &mut groups[position];
        let count = group
            .get("entity_count")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        if let Some(object) = group.as_object_mut() {
            object.insert("entity_count".into(), json!(count));
        }
        let device = devices_by_id.get(&device_id).copied();
        let current_name = group
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if device.is_some() && current_name.is_empty() {
            let label = device_label(device, &entity_platform);
            if let Some(object) = group.as_object_mut() {
                object.insert("name".into(), json!(label));
                object.insert(
                    "manufacturer".into(),
                    json!(device
                        .and_then(|device| device.get("manufacturer"))
                        .and_then(Value::as_str)
                        .unwrap_or("")),
                );
                object.insert(
                    "model".into(),
                    json!(device
                        .and_then(|device| device.get("model"))
                        .and_then(Value::as_str)
                        .unwrap_or("")),
                );
            }
        } else if current_name.is_empty() {
            if let Some(object) = group.as_object_mut() {
                object.insert("name".into(), json!(capitalized(&entity_platform)));
            }
        }
    }
    groups.sort_by(|left, right| {
        let left_key = (
            left.get("platform")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            left.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
        let right_key = (
            right
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            right
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
        left_key.cmp(&right_key)
    });
    Ok(groups)
}

/// Entiteiten van één (integratie, apparaat)-selectie met hun staat.
pub async fn discover_device(
    url: &str,
    token: &str,
    selection: &str,
    timeout_s: f64,
    verify_tls: bool,
) -> Result<Value, HaDiscoveryError> {
    let (platform, device_id) = match selection.split_once(':') {
        Some((platform, device_id)) => (platform.to_string(), device_id.to_string()),
        None => (selection.to_string(), String::new()),
    };
    let (entities, devices) = registry(url, token, timeout_s, verify_tls).await?;
    let states = fetch_states(url, token, timeout_s, verify_tls).await?;
    let devices_by_id: HashMap<String, &Value> = devices
        .iter()
        .filter_map(|device| {
            let id = value_text(device.get("id"));
            if id.is_empty() {
                None
            } else {
                Some((id, device))
            }
        })
        .collect();
    let mut selected: Vec<Value> = Vec::new();
    for entity in &entities {
        let entity_id = value_text(entity.get("entity_id"));
        if entity_id.is_empty() || value_text(entity.get("platform")) != platform {
            continue;
        }
        if !device_id.is_empty() && value_text(entity.get("device_id")) != device_id {
            continue;
        }
        let state = states.get(&entity_id);
        let attributes = state
            .and_then(|state| state.get("attributes"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let category = attributes
            .get("entity_category")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if SKIP_CATEGORIES.contains(&category.as_str()) {
            continue;
        }
        let friendly = attributes
            .get("friendly_name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|name| !name.is_empty());
        let name = friendly
            .or_else(|| {
                entity
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|name| !name.is_empty())
            })
            .or_else(|| {
                entity
                    .get("original_name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|name| !name.is_empty())
            })
            .unwrap_or_else(|| entity_id.clone());
        let state_text = match state {
            None => String::new(),
            Some(state) => match state.get("state") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Null) => "None".to_string(),
                Some(other) => other.to_string(),
                None => String::new(),
            },
        };
        selected.push(json!({
            "entity_id": entity_id,
            "name": name,
            "translation_key": value_text(entity.get("translation_key")),
            "unique_id": value_text(entity.get("unique_id")),
            "device_class": attributes.get("device_class").and_then(Value::as_str).unwrap_or(""),
            "unit": attributes.get("unit_of_measurement").and_then(Value::as_str).unwrap_or(""),
            "state": state_text,
            "entity_category": category,
        }));
    }
    let device = devices_by_id.get(&device_id).copied();
    let name = device
        .map(|device| {
            let by_user = device
                .get("name_by_user")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let name = device
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !by_user.is_empty() {
                by_user
            } else if !name.is_empty() {
                name
            } else {
                capitalized(&platform)
            }
        })
        .unwrap_or_else(|| capitalized(&platform));
    Ok(json!({
        "selection": selection,
        "platform": platform,
        "device_id": device_id,
        "name": name,
        "manufacturer": device
            .and_then(|device| device.get("manufacturer"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        "model": device
            .and_then(|device| device.get("model"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        "entities": selected,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::{Json, Router};
    #[derive(Clone)]
    struct MockHa {
        token: String,
        states: Vec<Value>,
        entities: Vec<Value>,
        devices: Vec<Value>,
    }

    async fn states_handler(
        State(mock): State<MockHa>,
        headers: axum::http::HeaderMap,
    ) -> impl IntoResponse {
        if headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some(format!("Bearer {}", mock.token).as_str())
        {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Unauthorized"})),
            );
        }
        (StatusCode::OK, Json(Value::Array(mock.states.clone())))
    }

    async fn config_handler() -> Json<Value> {
        Json(json!({"location_name": "Thuis", "time_zone": "Europe/Amsterdam"}))
    }

    async fn ws_handler(ws: WebSocketUpgrade, State(mock): State<MockHa>) -> impl IntoResponse {
        ws.on_upgrade(move |socket| ws_loop(socket, mock))
    }

    async fn ws_loop(mut socket: WebSocket, mock: MockHa) {
        let _ = socket
            .send(WsMessage::Text(
                json!({"type": "auth_required", "ha_version": "2026.1"})
                    .to_string()
                    .into(),
            ))
            .await;
        let Some(Ok(message)) = socket.recv().await else {
            return;
        };
        let Ok(text) = message.to_text() else {
            return;
        };
        let auth: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let token_ok = auth.get("type").and_then(Value::as_str) == Some("auth")
            && auth.get("access_token").and_then(Value::as_str) == Some(mock.token.as_str());
        if !token_ok {
            let _ = socket
                .send(WsMessage::Text(
                    json!({"type": "auth_invalid", "message": "Invalid access token"})
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
        let _ = socket
            .send(WsMessage::Text(
                json!({"type": "auth_ok"}).to_string().into(),
            ))
            .await;
        while let Some(Ok(message)) = socket.recv().await {
            let Ok(text) = message.to_text() else {
                continue;
            };
            let request: Value = serde_json::from_str(text).unwrap_or(Value::Null);
            let id = request.get("id").and_then(Value::as_i64).unwrap_or(0);
            let result = match request.get("type").and_then(Value::as_str) {
                Some("config/entity_registry/list") => Value::Array(mock.entities.clone()),
                Some("config/device_registry/list") => Value::Array(mock.devices.clone()),
                _ => json!([]),
            };
            let reply = json!({"id": id, "type": "result", "success": true, "result": result});
            if socket
                .send(WsMessage::Text(reply.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    }

    async fn spawn_mock_ha(token: &str) -> String {
        let (entities, devices, states) = sample_ha_data();
        let mock = MockHa {
            token: token.to_string(),
            states,
            entities,
            devices,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/api/states", get(states_handler))
            .route("/api/config", get(config_handler))
            .route("/api/websocket", get(ws_handler))
            .with_state(mock);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn sample_ha_data() -> (Vec<Value>, Vec<Value>, Vec<Value>) {
        let entities = vec![
            json!({"entity_id": "sensor.weheat_power", "platform": "weheat", "device_id": "dev1", "translation_key": "power_input", "name": "Vermogen", "original_name": "Power input", "unique_id": "weheat-power"}),
            json!({"entity_id": "sensor.weheat_cop", "platform": "weheat", "device_id": "dev1", "translation_key": "cop", "name": "COP", "unique_id": "weheat-cop"}),
            json!({"entity_id": "sensor.weheat_diag", "platform": "weheat", "device_id": "dev1", "name": "Diagnostiek", "unique_id": "weheat-diag"}),
            json!({"entity_id": "sensor.shelly_power", "platform": "shelly", "device_id": "dev2", "name": "Stekker vermogen", "unique_id": "shelly-power"}),
            json!({"entity_id": "switch.shelly_relay", "platform": "shelly", "device_id": "dev2", "name": "Stekker relais", "unique_id": "shelly-relay"}),
            json!({"entity_id": "sensor.zonder_apparaat", "platform": "shelly", "name": "Losse sensor", "unique_id": "los"}),
        ];
        let devices = vec![
            json!({"id": "dev1", "name": "Warmtepomp", "manufacturer": "Weheat", "model": "Blackbird"}),
            json!({"id": "dev2", "name": "Wasmachine", "name_by_user": "Wasmachine plug", "manufacturer": "Shelly", "model": "Plus Plug S"}),
        ];
        let states = vec![
            json!({"entity_id": "sensor.weheat_power", "state": "812.5", "attributes": {"friendly_name": "Weheat vermogen", "unit_of_measurement": "W", "device_class": "power"}}),
            json!({"entity_id": "sensor.weheat_cop", "state": "3.9", "attributes": {"friendly_name": "Weheat COP", "unit_of_measurement": ""}}),
            json!({"entity_id": "sensor.weheat_diag", "state": "7", "attributes": {"friendly_name": "Diagnostiek", "entity_category": "diagnostic"}}),
            json!({"entity_id": "sensor.shelly_power", "state": "123.4", "attributes": {"friendly_name": "Stekker vermogen", "unit_of_measurement": "W", "device_class": "power"}}),
            json!({"entity_id": "switch.shelly_relay", "state": "on", "attributes": {"friendly_name": "Stekker relais"}}),
        ];
        (entities, devices, states)
    }

    #[test]
    fn candidate_urls_match_python() {
        assert_eq!(
            candidate_urls("10.0.10.10"),
            vec!["http://10.0.10.10:8123", "http://10.0.10.10"]
        );
        assert_eq!(
            candidate_urls("http://10.0.10.10"),
            vec!["http://10.0.10.10", "http://10.0.10.10:8123"]
        );
        assert_eq!(
            candidate_urls("http://10.0.10.10:8123"),
            vec!["http://10.0.10.10:8123", "http://10.0.10.10"]
        );
        assert_eq!(
            candidate_urls("http://10.0.10.10:80/"),
            vec!["http://10.0.10.10:80", "http://10.0.10.10:8123"]
        );
        assert_eq!(
            candidate_urls("https://ha.example.nl"),
            vec!["https://ha.example.nl"]
        );
        assert_eq!(
            candidate_urls("http://10.0.10.10:8080"),
            vec!["http://10.0.10.10:8080"]
        );
        assert_eq!(
            candidate_urls("10.0.0.5:8123"),
            vec!["http://10.0.0.5:8123"]
        );
        assert_eq!(
            candidate_urls("http://10.0.10.10/pad"),
            vec!["http://10.0.10.10/pad"]
        );
        assert_eq!(candidate_urls("  "), Vec::<String>::new());
        assert_eq!(normalize_url("10.0.10.10"), "http://10.0.10.10:8123");
        assert_eq!(normalize_url(""), "");
    }

    #[tokio::test]
    async fn lists_integrations_and_filters_on_platform() {
        let url = spawn_mock_ha("test-token").await;
        let all = list_devices(&url, "test-token", None, 5.0, true).await.unwrap();
        assert_eq!(all.len(), 3);
        // Gesorteerd op platform en naam.
        assert_eq!(all[0]["platform"], json!("shelly"));
        assert_eq!(all[0]["name"], json!("Shelly"));
        assert_eq!(all[0]["id"], json!("shelly:"));
        assert_eq!(all[0]["entity_count"], json!(1));
        assert_eq!(all[1]["name"], json!("Wasmachine plug"));
        assert_eq!(all[1]["entity_count"], json!(2));
        assert_eq!(all[1]["manufacturer"], json!("Shelly"));
        assert_eq!(all[1]["model"], json!("Plus Plug S"));
        assert_eq!(all[2]["platform"], json!("weheat"));
        assert_eq!(all[2]["name"], json!("Warmtepomp"));
        assert_eq!(all[2]["entity_count"], json!(3));

        let weheat = list_devices(&url, "test-token", Some("weheat"), 5.0, true)
            .await
            .unwrap();
        assert_eq!(weheat.len(), 1);
        assert_eq!(weheat[0]["id"], json!("weheat:dev1"));
        assert_eq!(weheat[0]["name"], json!("Warmtepomp"));
        assert_eq!(weheat[0]["manufacturer"], json!("Weheat"));
    }

    #[tokio::test]
    async fn discovers_device_entities_with_states_and_skips_diagnostics() {
        let url = spawn_mock_ha("test-token").await;
        let info = discover_device(&url, "test-token", "weheat:dev1", 5.0, true)
            .await
            .unwrap();
        assert_eq!(info["selection"], json!("weheat:dev1"));
        assert_eq!(info["platform"], json!("weheat"));
        assert_eq!(info["name"], json!("Warmtepomp"));
        assert_eq!(info["manufacturer"], json!("Weheat"));
        assert_eq!(info["model"], json!("Blackbird"));
        let entities = info["entities"].as_array().unwrap();
        assert_eq!(entities.len(), 2);
        assert_eq!(entities[0]["entity_id"], json!("sensor.weheat_power"));
        assert_eq!(entities[0]["name"], json!("Weheat vermogen"));
        assert_eq!(entities[0]["translation_key"], json!("power_input"));
        assert_eq!(entities[0]["unit"], json!("W"));
        assert_eq!(entities[0]["state"], json!("812.5"));
        assert_eq!(entities[1]["entity_id"], json!("sensor.weheat_cop"));
        // Diagnostiek is uitgesloten.
        assert!(!entities
            .iter()
            .any(|entity| entity["entity_id"] == json!("sensor.weheat_diag")));

        // Selectie zonder platform/device-id: alleen platform "shelly", en
        // een entiteit zonder device_id valt buiten "shelly:dev2".
        let shelly = discover_device(&url, "test-token", "shelly:dev2", 5.0, true)
            .await
            .unwrap();
        assert_eq!(shelly["name"], json!("Wasmachine plug"));
        assert_eq!(shelly["entities"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn reports_auth_and_connection_errors() {
        let url = spawn_mock_ha("test-token").await;
        let error = list_devices(&url, "verkeerd", None, 5.0, true).await.unwrap_err();
        assert_eq!(error.to_string(), "Home Assistant weigert het token");
        let error = fetch_states(&url, "verkeerd", 5.0, true).await.unwrap_err();
        assert_eq!(error.to_string(), "Home Assistant weigert het token");
        let config = fetch_config(&url, "test-token", 5.0, true).await.unwrap();
        assert_eq!(config["location_name"], json!("Thuis"));
        let error = fetch_states("http://127.0.0.1:1", "test-token", 1.0, true)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Home Assistant niet bereikbaar:"),
            "{error}"
        );
        let error = list_devices("http://127.0.0.1:1", "test-token", None, 1.0, true)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("WebSocket naar Home Assistant mislukt:"),
            "{error}"
        );
    }
}
