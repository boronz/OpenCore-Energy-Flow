//! HomeWizard P1-adapter: pollt de lokale API v1 (HTTP, geen token) of v2
//! (HTTPS + Bearer-token) en levert een canonieke `MeterReading`.
//!
//! Rust-port van `hems/plugins/homewizard_p1/`. De adapter is bewust
//! robuust opgezet:
//!
//! * **v2-protocol** — HTTPS, `Authorization: Bearer <token>` en
//!   `X-Api-Version: 2` op elke request; metingen komen van
//!   `GET /api/measurement`, apparaatinfo van `GET /api`, en een token vraag
//!   je aan met `POST /api/user` (na het indrukken van de knop op de meter).
//! * **TLS** — de keten wordt gevalideerd tegen de meegeleverde HomeWizard-CA.
//!   De officiële certificaathostnaam is `appliance/p1dongle/<serial>` (met
//!   slashes, geen geldige DNS-naam). Omdat `reqwest` de TLS-servernaam niet
//!   per verzoek kan overschrijven, controleren we de keten wel en de
//!   hostnaam niet (`danger_accept_invalid_hostnames`). Met
//!   `verify_tls = false` vervalt ook de ketencontrole.
//! * **Tolerantie** — HomeWizard laat velden weg die niet beschikbaar zijn en
//!   kan `null` sturen. Eén ontbrekend, `null` of anders getypeerd veld mag
//!   nooit de hele meting laten mislukken; onbekende velden worden genegeerd.
//!   Een antwoord zonder enig bekend veld is een fout — nooit stil een
//!   nulmeting die als "online" wordt gepresenteerd.

use crate::base::{Adapter, AdapterCore, AdapterSnapshot};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use hems_core::config::AdapterConfig;
use hems_core::domain::{
    AssetConfig, AssetKind, AssetState, CommandResult, ControlCommand, DeviceHealth, MeterReading,
};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const HOMEWIZARD_CA_PEM: &str = include_str!("../../assets/homewizard-ca.pem");

// ---------------------------------------------------------------------------
// Fouten
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum HomeWizardError {
    /// 401/403: token ontbreekt, is geweigerd of heeft geen rechten.
    #[error("{0}")]
    Auth(String),
    /// 403 op `POST /api/user`: de fysieke knop moet (opnieuw) worden ingedrukt.
    #[error("{0}")]
    PairingRequired(String),
    #[error("{0}")]
    Other(String),
}

fn api_error_detail(payload: &Value) -> String {
    payload
        .get("error")
        .and_then(|v| v.as_str())
        .map(|s| format!(" ({s})"))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Meetmodel (canonieke API v2-vorm; v1 wordt eerst genormaliseerd)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HomeWizardMeasurement {
    pub unique_id: Option<String>,
    pub protocol_version: Option<i64>,
    pub meter_model: Option<String>,
    pub timestamp: Option<String>,
    pub tariff: Option<i64>,

    pub energy_import_kwh: Option<f64>,
    pub energy_import_t1_kwh: Option<f64>,
    pub energy_import_t2_kwh: Option<f64>,
    pub energy_import_t3_kwh: Option<f64>,
    pub energy_import_t4_kwh: Option<f64>,
    pub energy_export_kwh: Option<f64>,
    pub energy_export_t1_kwh: Option<f64>,
    pub energy_export_t2_kwh: Option<f64>,
    pub energy_export_t3_kwh: Option<f64>,
    pub energy_export_t4_kwh: Option<f64>,

    pub power_w: Option<f64>,
    pub power_l1_w: Option<f64>,
    pub power_l2_w: Option<f64>,
    pub power_l3_w: Option<f64>,
    pub voltage_v: Option<f64>,
    pub voltage_l1_v: Option<f64>,
    pub voltage_l2_v: Option<f64>,
    pub voltage_l3_v: Option<f64>,
    pub current_a: Option<f64>,
    pub current_l1_a: Option<f64>,
    pub current_l2_a: Option<f64>,
    pub current_l3_a: Option<f64>,
    pub frequency_hz: Option<f64>,

    /// Alleen objecten; een `null` of afwijkende waarde wordt genegeerd.
    pub external: Vec<Value>,
}

fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_as_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| s.trim().parse::<f64>().ok().map(|f| f as i64)),
        _ => None,
    }
}

fn value_as_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

impl HomeWizardMeasurement {
    /// Parse een gemeten payload (v2 of reeds genormaliseerde v1) zonder dat
    /// één ontbrekend of verkeerd getypeerd veld de rest van de meting weggooit.
    pub fn from_payload(payload: &Value) -> Result<Self, HomeWizardError> {
        let Some(map) = payload.as_object() else {
            return Err(HomeWizardError::Other(
                "HomeWizard-meting is geen JSON-object".to_string(),
            ));
        };
        let mut m = Self::default();
        let mut recognized = 0usize;

        macro_rules! take_float {
            ($field:ident) => {
                if let Some(parsed) = map.get(stringify!($field)).and_then(value_as_f64) {
                    m.$field = Some(parsed);
                    recognized += 1;
                }
            };
        }
        macro_rules! take_int {
            ($field:ident) => {
                if let Some(parsed) = map.get(stringify!($field)).and_then(value_as_i64) {
                    m.$field = Some(parsed);
                    recognized += 1;
                }
            };
        }
        macro_rules! take_string {
            ($field:ident) => {
                if let Some(parsed) = map.get(stringify!($field)).and_then(value_as_string) {
                    m.$field = Some(parsed);
                    recognized += 1;
                }
            };
        }

        take_string!(unique_id);
        take_string!(meter_model);
        take_string!(timestamp);
        take_int!(protocol_version);
        take_int!(tariff);

        take_float!(energy_import_kwh);
        take_float!(energy_import_t1_kwh);
        take_float!(energy_import_t2_kwh);
        take_float!(energy_import_t3_kwh);
        take_float!(energy_import_t4_kwh);
        take_float!(energy_export_kwh);
        take_float!(energy_export_t1_kwh);
        take_float!(energy_export_t2_kwh);
        take_float!(energy_export_t3_kwh);
        take_float!(energy_export_t4_kwh);

        take_float!(power_w);
        take_float!(power_l1_w);
        take_float!(power_l2_w);
        take_float!(power_l3_w);
        take_float!(voltage_v);
        take_float!(voltage_l1_v);
        take_float!(voltage_l2_v);
        take_float!(voltage_l3_v);
        take_float!(current_a);
        take_float!(current_l1_a);
        take_float!(current_l2_a);
        take_float!(current_l3_a);
        take_float!(frequency_hz);

        if let Some(Value::Array(items)) = map.get("external") {
            for item in items {
                if item.is_object() {
                    m.external.push(item.clone());
                    recognized += 1;
                }
            }
        }

        if recognized == 0 {
            return Err(HomeWizardError::Other(
                "HomeWizard-meting bevat geen bekende velden".to_string(),
            ));
        }
        Ok(m)
    }

    pub fn import_total(&self) -> Option<f64> {
        if let Some(v) = self.energy_import_kwh {
            return Some(v);
        }
        let present: Vec<f64> = [
            self.energy_import_t1_kwh,
            self.energy_import_t2_kwh,
            self.energy_import_t3_kwh,
            self.energy_import_t4_kwh,
        ]
        .into_iter()
        .flatten()
        .collect();
        if present.is_empty() {
            None
        } else {
            Some(present.iter().sum())
        }
    }

    pub fn export_total(&self) -> Option<f64> {
        if let Some(v) = self.energy_export_kwh {
            return Some(v);
        }
        let present: Vec<f64> = [
            self.energy_export_t1_kwh,
            self.energy_export_t2_kwh,
            self.energy_export_t3_kwh,
            self.energy_export_t4_kwh,
        ]
        .into_iter()
        .flatten()
        .collect();
        if present.is_empty() {
            None
        } else {
            Some(present.iter().sum())
        }
    }

    pub fn gas_m3(&self) -> Option<f64> {
        for external in &self.external {
            let is_gas = external.get("type").and_then(|v| v.as_str()) == Some("gas_meter")
                && external.get("unit").and_then(|v| v.as_str()) == Some("m3");
            if is_gas {
                if let Some(value) = external.get("value").and_then(value_as_f64) {
                    return Some(value);
                }
            }
        }
        None
    }

    pub fn phases(&self) -> i64 {
        if [self.power_l3_w, self.voltage_l3_v, self.current_l3_a]
            .iter()
            .any(|v| v.is_some())
        {
            return 3;
        }
        if [self.power_l2_w, self.voltage_l2_v, self.current_l2_a]
            .iter()
            .any(|v| v.is_some())
        {
            return 2;
        }
        1
    }

    /// De P1-timestamp is lokale tijd zonder tijdzone; interpreteer die in de
    /// ingestelde tijdzone van de woning.
    pub fn meter_timestamp(&self, tz: Tz) -> Option<DateTime<Utc>> {
        let raw = self.timestamp.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
            if let Ok(naive) = NaiveDateTime::parse_from_str(raw, fmt) {
                return tz
                    .from_local_datetime(&naive)
                    .earliest()
                    .map(|local| local.with_timezone(&Utc));
            }
        }
        None
    }
}

/// Vertaal HomeWizard API v1-veldnamen naar het v2-model.
pub fn normalize_v1(payload: &Value) -> Value {
    let Value::Object(map) = payload else {
        return payload.clone();
    };
    let mut normalized = map.clone();
    const MAPPINGS: [(&str, &str); 25] = [
        ("energy_import_kwh", "total_power_import_kwh"),
        ("energy_import_t1_kwh", "total_power_import_t1_kwh"),
        ("energy_import_t2_kwh", "total_power_import_t2_kwh"),
        ("energy_import_t3_kwh", "total_power_import_t3_kwh"),
        ("energy_import_t4_kwh", "total_power_import_t4_kwh"),
        ("energy_export_kwh", "total_power_export_kwh"),
        ("energy_export_t1_kwh", "total_power_export_t1_kwh"),
        ("energy_export_t2_kwh", "total_power_export_t2_kwh"),
        ("energy_export_t3_kwh", "total_power_export_t3_kwh"),
        ("energy_export_t4_kwh", "total_power_export_t4_kwh"),
        ("power_w", "active_power_w"),
        ("power_l1_w", "active_power_l1_w"),
        ("power_l2_w", "active_power_l2_w"),
        ("power_l3_w", "active_power_l3_w"),
        ("voltage_v", "active_voltage_v"),
        ("voltage_l1_v", "active_voltage_l1_v"),
        ("voltage_l2_v", "active_voltage_l2_v"),
        ("voltage_l3_v", "active_voltage_l3_v"),
        ("current_a", "active_current_a"),
        ("current_l1_a", "active_current_l1_a"),
        ("current_l2_a", "active_current_l2_a"),
        ("current_l3_a", "active_current_l3_a"),
        ("frequency_hz", "active_frequency_hz"),
        ("protocol_version", "smr_version"),
        ("tariff", "active_tariff"),
    ];
    for (target, source) in MAPPINGS {
        if !normalized.contains_key(target) {
            if let Some(value) = map.get(source) {
                normalized.insert(target.to_string(), value.clone());
            }
        }
    }
    if !normalized.contains_key("energy_import_kwh") {
        let parts: Vec<f64> = (1..=4)
            .filter_map(|i| {
                map.get(&format!("total_power_import_t{i}_kwh"))
                    .and_then(value_as_f64)
            })
            .collect();
        if !parts.is_empty() {
            normalized.insert("energy_import_kwh".to_string(), json!(parts.iter().sum::<f64>()));
        }
    }
    if !normalized.contains_key("energy_export_kwh") {
        let parts: Vec<f64> = (1..=4)
            .filter_map(|i| {
                map.get(&format!("total_power_export_t{i}_kwh"))
                    .and_then(value_as_f64)
            })
            .collect();
        if !parts.is_empty() {
            normalized.insert("energy_export_kwh".to_string(), json!(parts.iter().sum::<f64>()));
        }
    }
    if !normalized.contains_key("voltage_l1_v") {
        if let Some(v) = normalized.get("voltage_v").cloned() {
            normalized.insert("voltage_l1_v".to_string(), v);
        }
    }
    if !normalized.contains_key("current_l1_a") {
        if let Some(v) = normalized.get("current_a").cloned() {
            normalized.insert("current_l1_a".to_string(), v);
        }
    }
    if let Some(gas) = map.get("total_gas_m3") {
        let external_empty = normalized
            .get("external")
            .and_then(|v| v.as_array())
            .map(Vec::is_empty)
            .unwrap_or(true);
        if external_empty {
            normalized.insert(
                "external".to_string(),
                json!([{
                    "type": "gas_meter",
                    "value": gas,
                    "unit": "m3",
                    "timestamp": map.get("gas_timestamp").cloned().unwrap_or(Value::Null),
                }]),
            );
        }
    }
    Value::Object(normalized)
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Splitst een host-opgave als `https://192.168.1.50/` of
/// `192.168.1.50:443` op in een kale host en een poort. Een expliciete poort
/// in de host wint; anders geldt de geconfigureerde poort of de standaard voor
/// de gekozen API-versie (v1: 80, v2: 443).
fn normalize_target(raw_host: &str, port: u16, api_version: &str) -> (String, u16) {
    let trimmed = raw_host.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let authority = without_scheme.split('/').next().unwrap_or("").trim();
    let (host, inline_port) = match authority.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(parsed) if parsed > 0 => (h.trim().to_string(), Some(parsed)),
            _ => (authority.to_string(), None),
        },
        None => (authority.to_string(), None),
    };
    let default_port = if api_version == "1" { 80 } else { 443 };
    let chosen = inline_port.unwrap_or(if port == 0 { default_port } else { port });
    (host, chosen)
}

/// Headers voor een API-verzoek. v2 vereist altijd `X-Api-Version: 2` en — als
/// het verzoek beveiligd is — een Bearer-token; v1 gebruikt geen van beide.
fn request_headers(
    api_version: &str,
    token: &str,
    with_token: bool,
) -> Result<Vec<(&'static str, String)>, HomeWizardError> {
    let mut headers: Vec<(&'static str, String)> = vec![("Accept", "application/json".to_string())];
    if api_version == "1" {
        return Ok(headers);
    }
    headers.push(("X-Api-Version", "2".to_string()));
    if with_token {
        if token.is_empty() {
            return Err(HomeWizardError::Auth(
                "HomeWizard-token ontbreekt; koppel het apparaat eerst".to_string(),
            ));
        }
        headers.push(("Authorization", format!("Bearer {token}")));
    }
    Ok(headers)
}

#[derive(Clone)]
pub struct HomeWizardClient {
    token: String,
    api_version: String,
    base_url: String,
    host: String,
    port: u16,
    http: Option<reqwest::Client>,
    build_error: Option<String>,
}

impl HomeWizardClient {
    pub fn new(
        host: &str,
        port: u16,
        token: &str,
        timeout_s: f64,
        verify_tls: bool,
        api_version: &str,
    ) -> Self {
        let api_version = if api_version.trim() == "1" { "1" } else { "2" }.to_string();
        let (host, port) = normalize_target(host, port, &api_version);
        let scheme = if api_version == "1" { "http" } else { "https" };
        let base_url = format!("{scheme}://{host}:{port}");
        let mut build_error: Option<String> = None;

        let mut builder = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs_f64(timeout_s.max(0.5)))
            .connect_timeout(std::time::Duration::from_secs_f64(
                timeout_s.max(0.5).min(10.0),
            ))
            .user_agent("OpenCore-Energy-Flow/1.0")
            .redirect(reqwest::redirect::Policy::none());
        if api_version != "1" {
            if verify_tls {
                match reqwest::Certificate::from_pem(HOMEWIZARD_CA_PEM.as_bytes()) {
                    Ok(cert) => {
                        builder = builder
                            .add_root_certificate(cert)
                            // HomeWizard's certificaatnaam bevat slashes en is
                            // geen geldige DNS-naam; de keten tegen de CA blijft
                            // wel gevalideerd.
                            .danger_accept_invalid_hostnames(true);
                    }
                    Err(e) => {
                        build_error = Some(format!("HomeWizard CA-certificaat ongeldig: {e}"));
                    }
                }
            } else {
                builder = builder.danger_accept_invalid_certs(true);
            }
        }

        let http = if build_error.is_none() {
            match builder.build() {
                Ok(client) => Some(client),
                Err(e) => {
                    build_error = Some(format!("HTTP-client bouwen mislukt: {e}"));
                    None
                }
            }
        } else {
            None
        };

        Self {
            token: token.trim().to_string(),
            api_version,
            base_url,
            host,
            port,
            http,
            build_error,
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn api_version(&self) -> &str {
        &self.api_version
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        with_token: bool,
        body: Option<&Value>,
    ) -> Result<(u16, Value), HomeWizardError> {
        let Some(http) = &self.http else {
            return Err(HomeWizardError::Other(
                self.build_error
                    .clone()
                    .unwrap_or_else(|| "HTTP-client niet beschikbaar".to_string()),
            ));
        };
        let headers = request_headers(&self.api_version, &self.token, with_token)?;
        let url = format!("{}{}", self.base_url, path);
        let mut request = http.request(method, &url);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(err) => {
                let message = if err.is_timeout() {
                    format!("HomeWizard reageerde niet binnen de tijdslimiet: {err}")
                } else if err.is_connect() {
                    format!("HomeWizard niet bereikbaar: {err}")
                } else {
                    format!("HomeWizard-verzoek mislukt: {err}")
                };
                return Err(HomeWizardError::Other(message));
            }
        };
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|err| HomeWizardError::Other(format!("HomeWizard-antwoord lezen mislukt: {err}")))?;
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok((status, payload))
    }

    pub async fn measurement(&self) -> Result<Value, HomeWizardError> {
        let path = if self.api_version == "1" {
            "/api/v1/data"
        } else {
            "/api/measurement"
        };
        let (status, payload) = self.send(reqwest::Method::GET, path, true, None).await?;
        if status == 401 || status == 403 {
            return Err(HomeWizardError::Auth(format!(
                "HomeWizard wees het token af (HTTP {status}{})",
                api_error_detail(&payload)
            )));
        }
        if status != 200 {
            return Err(HomeWizardError::Other(format!(
                "HomeWizard meting gaf HTTP {status}{}",
                api_error_detail(&payload)
            )));
        }
        if !payload.is_object() {
            return Err(HomeWizardError::Other(
                "HomeWizard meting gaf geen geldig JSON-object".to_string(),
            ));
        }
        Ok(payload)
    }

    pub async fn device_info(&self) -> Result<Value, HomeWizardError> {
        let (status, payload) = self.send(reqwest::Method::GET, "/api", true, None).await?;
        if status == 401 || status == 403 {
            return Err(HomeWizardError::Auth(format!(
                "HomeWizard wees het token af (HTTP {status}{})",
                api_error_detail(&payload)
            )));
        }
        if status != 200 {
            return Err(HomeWizardError::Other(format!(
                "HomeWizard device-info gaf HTTP {status}{}",
                api_error_detail(&payload)
            )));
        }
        if !payload.is_object() {
            return Err(HomeWizardError::Other(
                "HomeWizard device-info gaf geen geldig JSON-object".to_string(),
            ));
        }
        Ok(payload)
    }

    /// Vraag een lokaal token aan (`POST /api/user`). De meter antwoordt met
    /// 403 (`user:creation-not-enabled`) zolang de gebruiker de knop op de
    /// meter niet heeft ingedrukt; daarna geeft een nieuwe aanvraag binnen
    /// 30 seconden het token. Retourneert het token als String.
    pub async fn request_token(&self, name: &str) -> Result<String, HomeWizardError> {
        let name = name.trim();
        if !name.starts_with("local/") || name.len() <= "local/".len() || name.len() > "local/".len() + 40 {
            return Err(HomeWizardError::Other(
                "HomeWizard-gebruikersnaam moet de vorm local/<naam> hebben (1-40 tekens)".to_string(),
            ));
        }
        let body = json!({ "name": name });
        let (status, payload) =
            self.send(reqwest::Method::POST, "/api/user", false, Some(&body)).await?;
        match status {
            200 => payload
                .get("token")
                .and_then(|v| v.as_str())
                .filter(|token| !token.is_empty())
                .map(str::to_string)
                .ok_or_else(|| HomeWizardError::Other("HomeWizard gaf geen token terug".to_string())),
            403 => Err(HomeWizardError::PairingRequired(
                "Druk op de knop van de HomeWizard P1-meter en probeer het opnieuw (binnen 30 seconden)."
                    .to_string(),
            )),
            401 => Err(HomeWizardError::Auth(
                "HomeWizard weigert het aanmaken van een gebruiker (HTTP 401)".to_string(),
            )),
            _ => Err(HomeWizardError::Other(format!(
                "HomeWizard-token aanvragen mislukt (HTTP {status}{})",
                api_error_detail(&payload)
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct P1State {
    measurement: Option<HomeWizardMeasurement>,
    last_ok: Option<DateTime<Utc>>,
    last_error: String,
    consecutive_errors: i64,
    device_info: Value,
    device_info_attempted: bool,
    raw: Value,
    serial: String,
}

pub struct HomeWizardP1Adapter {
    core: Arc<AdapterCore>,
    client: HomeWizardClient,
    state: Arc<tokio::sync::Mutex<P1State>>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<tokio::sync::Notify>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    host: String,
    port: u16,
    api_version: String,
    tz: Tz,
    poll_interval_s: f64,
    stale_after_s: f64,
}

impl HomeWizardP1Adapter {
    fn stale_snapshot(&self, warning: &str) -> AdapterSnapshot {
        let now = Utc::now();
        let asset_id = self
            .core
            .first_asset_of_kind(AssetKind::GridMeter)
            .map(|a| a.id.clone())
            .unwrap_or_else(|| self.core.adapter_id().to_string());
        let state = AssetState {
            asset_id,
            kind: AssetKind::GridMeter,
            ts: now,
            received_ts: None,
            source_ts: None,
            quality: hems_core::domain::MeasurementQuality::Unknown,
            sequence: 0,
            online: false,
            power_w: 0.0,
            soc_pct: None,
            energy_kwh: None,
            temperature_c: None,
            current_a: None,
            phases: None,
            phase: None,
            health: DeviceHealth::Offline,
            detail: warning.to_string(),
            extra: Map::new(),
        };
        let mut warnings = vec![warning.to_string()];
        for w in self.core.warnings() {
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
        AdapterSnapshot {
            states: vec![state],
            meter: None,
            warnings,
        }
    }

    fn meter_reading(
        &self,
        measurement: &HomeWizardMeasurement,
        now: DateTime<Utc>,
        serial: &str,
        device_info: &Value,
    ) -> MeterReading {
        let phase_powers: Vec<f64> = [
            measurement.power_l1_w,
            measurement.power_l2_w,
            measurement.power_l3_w,
        ]
        .into_iter()
        .flatten()
        .collect();
        let power = measurement
            .power_w
            .unwrap_or_else(|| phase_powers.iter().sum());
        let phases = measurement.phases().max(1);
        let voltage = measurement.voltage_v.or(measurement.voltage_l1_v).unwrap_or(230.0);
        let mut l1 = measurement.current_l1_a;
        let mut l2 = measurement.current_l2_a;
        let mut l3 = measurement.current_l3_a;
        if l1.is_none() {
            if let Some(p) = measurement.power_l1_w {
                if voltage > 0.0 {
                    l1 = Some(p.abs() / voltage);
                }
            }
        }
        if l2.is_none() {
            if let Some(p) = measurement.power_l2_w {
                if voltage > 0.0 {
                    l2 = Some(p.abs() / voltage);
                }
            }
        }
        if l3.is_none() {
            if let Some(p) = measurement.power_l3_w {
                if voltage > 0.0 {
                    l3 = Some(p.abs() / voltage);
                }
            }
        }
        let mut extra = Map::new();
        extra.insert("unique_id".into(), json!(measurement.unique_id));
        extra.insert("meter_model".into(), json!(measurement.meter_model));
        extra.insert("protocol_version".into(), json!(measurement.protocol_version));
        extra.insert("meter_timestamp".into(), json!(measurement.timestamp));
        extra.insert("frequency_hz".into(), json!(measurement.frequency_hz));
        extra.insert("power_l1_w".into(), json!(measurement.power_l1_w));
        extra.insert("power_l2_w".into(), json!(measurement.power_l2_w));
        extra.insert("power_l3_w".into(), json!(measurement.power_l3_w));
        extra.insert("serial".into(), json!(serial));
        extra.insert("device_info".into(), device_info.clone());
        MeterReading {
            ts: now,
            received_ts: Some(now),
            source_ts: measurement.meter_timestamp(self.tz),
            quality: hems_core::domain::MeasurementQuality::Good,
            sequence: 0,
            power_import_w: power.max(0.0),
            power_export_w: (-power).max(0.0),
            current_l1_a: l1.unwrap_or(0.0).abs(),
            current_l2_a: if phases >= 2 { l2.unwrap_or(0.0).abs() } else { 0.0 },
            current_l3_a: if phases >= 3 { l3.unwrap_or(0.0).abs() } else { 0.0 },
            voltage_l1_v: measurement.voltage_l1_v.unwrap_or(voltage),
            voltage_l2_v: measurement.voltage_l2_v.unwrap_or(voltage),
            voltage_l3_v: measurement.voltage_l3_v.unwrap_or(voltage),
            import_energy_kwh: measurement.import_total(),
            export_energy_kwh: measurement.export_total(),
            gas_m3: measurement.gas_m3(),
            tariff_indicator: measurement.tariff,
            phases,
            source: "homewizard_p1".to_string(),
            extra,
        }
    }
}

#[async_trait]
impl Adapter for HomeWizardP1Adapter {
    fn adapter_type(&self) -> &'static str {
        "homewizard_p1"
    }

    fn core(&self) -> &AdapterCore {
        &self.core
    }

    /// Een externe P1-meter is leidend boven de inverter-CT (Deye: 100).
    fn meter_priority(&self) -> i32 {
        110
    }

    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        if self.host.is_empty() {
            self.core.set_health(DeviceHealth::Offline, "HomeWizard host ontbreekt");
            self.core.warning("HomeWizard: host ontbreekt");
            return Ok(());
        }
        if self.api_version != "1" && self.client.token.is_empty() {
            self.core
                .set_health(DeviceHealth::Offline, "HomeWizard-token ontbreekt; koppel het apparaat eerst");
            self.core.warning("HomeWizard: token ontbreekt");
            return Ok(());
        }
        if self.task.lock().await.is_some() {
            return Ok(());
        }
        self.stop.store(false, Ordering::Relaxed);
        let state = self.state.clone();
        let core = self.core.clone();
        let client = self.client.clone();
        let stop = self.stop.clone();
        let stop_notify = self.stop_notify.clone();
        let api_version = self.api_version.clone();
        let poll_interval_s = self.poll_interval_s;
        let task = tokio::spawn(async move {
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let started = std::time::Instant::now();
                let result: Result<(Value, HomeWizardMeasurement), HomeWizardError> = async {
                    let raw = client.measurement().await?;
                    let normalized = if api_version == "1" {
                        normalize_v1(&raw)
                    } else {
                        raw.clone()
                    };
                    let measurement = HomeWizardMeasurement::from_payload(&normalized)?;
                    Ok((raw, measurement))
                }
                .await;

                let errors: i64;
                match result {
                    Ok((raw, measurement)) => {
                        let mut st = state.lock().await;
                        if let Some(uid) = measurement.unique_id.as_ref() {
                            if st.serial.is_empty() {
                                // Handmatige configuratie zonder mDNS-serial.
                                st.serial = uid.clone();
                            }
                        }
                        st.raw = raw;
                        st.measurement = Some(measurement);
                        st.last_ok = Some(Utc::now());
                        st.last_error.clear();
                        st.consecutive_errors = 0;
                        errors = 0;
                        let fetch_device_info = !st.device_info_attempted;
                        st.device_info_attempted = true;
                        drop(st);
                        core.set_health(DeviceHealth::Online, "HomeWizard P1 online");
                        if fetch_device_info {
                            // Eenmalig proberen; apparaatinfo is nuttig voor
                            // diagnostiek maar niet vereist voor de meting.
                            if let Ok(info) = client.device_info().await {
                                let mut st = state.lock().await;
                                if info.is_object() {
                                    st.device_info = info;
                                }
                            }
                        }
                    }
                    Err(HomeWizardError::Auth(err)) => {
                        let mut st = state.lock().await;
                        st.last_error = err.clone();
                        st.consecutive_errors += 1;
                        errors = st.consecutive_errors;
                        drop(st);
                        core.set_health(DeviceHealth::Offline, &err);
                        if errors == 1 {
                            core.warning("HomeWizard: token geweigerd; koppel opnieuw.");
                        }
                    }
                    Err(HomeWizardError::PairingRequired(err)) => {
                        let mut st = state.lock().await;
                        st.last_error = err.clone();
                        st.consecutive_errors += 1;
                        errors = st.consecutive_errors;
                        drop(st);
                        core.set_health(DeviceHealth::Offline, &err);
                        if errors == 1 {
                            core.warning(&format!("HomeWizard: {err}"));
                        }
                    }
                    Err(HomeWizardError::Other(err)) => {
                        let mut st = state.lock().await;
                        st.last_error = err.clone();
                        st.consecutive_errors += 1;
                        errors = st.consecutive_errors;
                        drop(st);
                        core.set_health(DeviceHealth::Offline, &err);
                        if errors == 1 {
                            core.warning(&format!("HomeWizard: {err}"));
                        }
                    }
                }
                let elapsed = started.elapsed().as_secs_f64();
                let wait = if errors == 0 {
                    (poll_interval_s - elapsed).max(0.5)
                } else {
                    (2.0 * (errors - 1).max(0) as f64)
                        .min(30.0)
                        .max(poll_interval_s)
                };
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs_f64(wait)) => {}
                    _ = stop_notify.notified() => break,
                }
            }
        });
        *self.task.lock().await = Some(task);
        self.core
            .set_health(DeviceHealth::Unknown, "wacht op eerste meting");
        Ok(())
    }

    async fn stop(self: Arc<Self>) -> anyhow::Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.stop_notify.notify_waiters();
        if let Some(task) = self.task.lock().await.take() {
            let _ = task.await;
        }
        self.core.set_health(DeviceHealth::Offline, "gestopt");
        Ok(())
    }

    async fn read(&self) -> AdapterSnapshot {
        let now = Utc::now();
        let st = self.state.lock().await;
        let (Some(measurement), Some(last_ok)) = (&st.measurement, st.last_ok) else {
            return self.stale_snapshot("nog geen HomeWizard-meting");
        };
        let age = (now - last_ok).num_milliseconds() as f64 / 1000.0;
        if age > self.stale_after_s {
            drop(st);
            self.core
                .set_health(DeviceHealth::Offline, &format!("laatste meting {age:.0} s oud"));
            return self.stale_snapshot(&format!("laatste meting {age:.0} s oud"));
        }
        let reading = self.meter_reading(measurement, now, &st.serial, &st.device_info);
        let grid = self.core.first_asset_of_kind(AssetKind::GridMeter);
        let asset_id = grid
            .map(|a| a.id.clone())
            .unwrap_or_else(|| self.core.adapter_id().to_string());
        let mut extra = Map::new();
        extra.insert("current_l1_a".into(), json!(reading.current_l1_a));
        extra.insert("current_l2_a".into(), json!(reading.current_l2_a));
        extra.insert("current_l3_a".into(), json!(reading.current_l3_a));
        extra.insert("import_energy_kwh".into(), json!(reading.import_energy_kwh));
        extra.insert("export_energy_kwh".into(), json!(reading.export_energy_kwh));
        extra.insert("serial".into(), json!(st.serial));
        extra.insert("device_info".into(), st.device_info.clone());
        let state = AssetState {
            asset_id,
            kind: AssetKind::GridMeter,
            ts: now,
            received_ts: Some(now),
            source_ts: reading.source_ts,
            quality: hems_core::domain::MeasurementQuality::Good,
            sequence: 0,
            online: true,
            power_w: reading.net_power_w(),
            soc_pct: None,
            energy_kwh: reading.import_energy_kwh,
            temperature_c: None,
            current_a: Some(reading.max_current_a()),
            phases: Some(reading.phases),
            phase: None,
            health: DeviceHealth::Online,
            detail: "HomeWizard P1".to_string(),
            extra,
        };
        AdapterSnapshot {
            states: vec![state],
            meter: Some(reading),
            warnings: self.core.warnings(),
        }
    }

    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        self.core.result(
            command,
            false,
            false,
            "HomeWizard P1 is een meetapparaat en kan niet worden aangestuurd",
        )
    }

    fn diagnostics(&self) -> Value {
        let st = self.state.try_lock();
        let (serial, last_read_at, decoded, raw) = match st {
            Ok(st) => (
                st.serial.clone(),
                st.last_ok.map(|t| t.to_rfc3339()),
                json!({
                    "power_w": st.measurement.as_ref().and_then(|m| m.power_w),
                    "import_kwh": st.measurement.as_ref().and_then(|m| m.import_total()),
                    "export_kwh": st.measurement.as_ref().and_then(|m| m.export_total()),
                    "gas_m3": st.measurement.as_ref().and_then(|m| m.gas_m3()),
                }),
                st.raw.clone(),
            ),
            Err(_) => (String::new(), None, json!({}), Value::Null),
        };
        self.core.diagnostics(
            self.adapter_type(),
            json!({
                "plugin": "homewizard_p1",
                "api_version": self.api_version,
                "host": self.host,
                "port": self.port,
                "serial": serial,
                "last_read_at": last_read_at,
                "decoded": decoded,
                "raw": raw,
            }),
        )
    }
}

pub fn build(
    adapter_config: &AdapterConfig,
    assets: Vec<AssetConfig>,
    tz: Tz,
) -> HomeWizardP1Adapter {
    let core = Arc::new(AdapterCore::new(&adapter_config.id, &adapter_config.options, assets));
    let raw_host = core.option_str("host");
    let token = core.option_str("token");
    let poll_interval_s = core.option_float("poll_interval_s", 1.0).max(0.5);
    let timeout_s = core.option_float("timeout_s", 2.5).max(0.5);
    let stale_after_s = core.option_float("stale_after_s", 5.0).max(2.0);
    let verify_tls = core.option_bool("verify_tls", true);
    let api_version = {
        let v = core.option_str("api_version");
        if v.is_empty() { "2".to_string() } else { v }
    };
    let configured_port = core.option_int("port", 0).clamp(0, u16::MAX as i64) as u16;
    let (host, port) = normalize_target(&raw_host, configured_port, &api_version);

    let client = HomeWizardClient::new(&host, port, &token, timeout_s, verify_tls, &api_version);
    let api_version = client.api_version().to_string();

    HomeWizardP1Adapter {
        core,
        client,
        state: Arc::new(tokio::sync::Mutex::new(P1State::default())),
        stop: Arc::new(AtomicBool::new(false)),
        stop_notify: Arc::new(tokio::sync::Notify::new()),
        task: tokio::sync::Mutex::new(None),
        host,
        port,
        api_version,
        tz,
        poll_interval_s,
        stale_after_s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_three_phase_measurement_parses() {
        let payload = json!({
            "protocol_version": 50,
            "meter_model": "ISKRA  2M550T-101",
            "unique_id": "4E6576657220476F6E6E61204C657420596F7520446F776E",
            "timestamp": "2024-06-28T14:12:34",
            "tariff": 2,
            "energy_import_kwh": 13779.338,
            "energy_import_t1_kwh": 10830.511,
            "energy_import_t2_kwh": 2948.827,
            "energy_export_kwh": 0,
            "power_w": -543,
            "power_l1_w": -676,
            "power_l2_w": 133,
            "power_l3_w": 0,
            "current_a": 6.0,
            "current_l1_a": -4.0,
            "current_l2_a": 2.0,
            "current_l3_a": 0.0,
            "voltage_sag_l1_count": 1,
            "average_power_15m_w": 123.0,
            "external": [
                {"unique_id": "gas", "type": "gas_meter", "timestamp": "2024-06-28T14:00:00", "value": 2569.646, "unit": "m3"}
            ]
        });
        let m = HomeWizardMeasurement::from_payload(&payload).unwrap();
        assert_eq!(m.unique_id.as_deref(), Some("4E6576657220476F6E6E61204C657420596F7520446F776E"));
        assert_eq!(m.protocol_version, Some(50));
        assert_eq!(m.tariff, Some(2));
        assert_eq!(m.power_w, Some(-543.0));
        assert_eq!(m.import_total(), Some(13779.338));
        assert_eq!(m.export_total(), Some(0.0));
        assert_eq!(m.gas_m3(), Some(2569.646));
        assert_eq!(m.phases(), 3);
    }

    #[test]
    fn v2_minimal_one_phase_sums_tariffs() {
        let payload = json!({
            "protocol_version": 50,
            "meter_model": "ISKRA  2M550T-101",
            "energy_import_t1_kwh": 10830.511,
            "energy_import_t2_kwh": 2948.827,
            "energy_export_t1_kwh": 1285.951,
            "energy_export_t2_kwh": 2876.51,
            "power_w": -678,
            "power_l1_w": -676
        });
        let m = HomeWizardMeasurement::from_payload(&payload).unwrap();
        assert_eq!(m.import_total(), Some(13779.338));
        assert_eq!(m.export_total(), Some(4162.461));
        assert_eq!(m.phases(), 1);
        assert_eq!(m.power_w, Some(-678.0));
    }

    #[test]
    fn v2_null_and_unknown_fields_are_tolerated() {
        let payload = json!({
            "power_w": null,
            "power_l1_w": 100.0,
            "energy_import_kwh": "123.5",
            "external": null,
            "toekomstig_veld": {"anything": true}
        });
        let m = HomeWizardMeasurement::from_payload(&payload).unwrap();
        assert_eq!(m.power_w, None);
        assert_eq!(m.power_l1_w, Some(100.0));
        assert_eq!(m.import_total(), Some(123.5));
        assert!(m.external.is_empty());
        assert_eq!(m.phases(), 1);
    }

    #[test]
    fn v2_bad_field_type_does_not_discard_other_fields() {
        let payload = json!({
            "power_w": -500.0,
            "current_l1_a": "niet-een-getal",
            "energy_import_kwh": 42.0
        });
        let m = HomeWizardMeasurement::from_payload(&payload).unwrap();
        assert_eq!(m.power_w, Some(-500.0));
        assert_eq!(m.current_l1_a, None);
        assert_eq!(m.import_total(), Some(42.0));
    }

    #[test]
    fn empty_or_unrecognized_payload_is_an_error() {
        assert!(HomeWizardMeasurement::from_payload(&json!({})).is_err());
        assert!(HomeWizardMeasurement::from_payload(&json!({"onbekend": 1})).is_err());
        assert!(HomeWizardMeasurement::from_payload(&json!([])).is_err());
    }

    #[test]
    fn v1_normalization_maps_fields() {
        let payload = json!({
            "total_power_import_kwh": 1000.0,
            "total_power_export_kwh": 200.0,
            "active_power_w": -300.0,
            "active_current_l1_a": 2.0,
            "active_voltage_l1_v": 230.0,
            "active_voltage_v": 230.0,
            "active_tariff": 2,
            "smr_version": 5,
            "total_gas_m3": 42.0,
        });
        let normalized = normalize_v1(&payload);
        assert_eq!(normalized["energy_import_kwh"], json!(1000.0));
        assert_eq!(normalized["energy_export_kwh"], json!(200.0));
        assert_eq!(normalized["power_w"], json!(-300.0));
        assert_eq!(normalized["current_l1_a"], json!(2.0));
        assert_eq!(normalized["protocol_version"], json!(5));
        assert_eq!(normalized["tariff"], json!(2));
        let m = HomeWizardMeasurement::from_payload(&normalized).unwrap();
        assert_eq!(m.gas_m3(), Some(42.0));
        assert_eq!(m.phases(), 1);
        assert_eq!(m.tariff, Some(2));
    }

    #[test]
    fn v1_normalization_sums_tariff_segments() {
        let payload = json!({
            "total_power_import_t1_kwh": 10.0,
            "total_power_import_t2_kwh": 20.0,
            "total_power_export_t1_kwh": 5.0,
        });
        let normalized = normalize_v1(&payload);
        assert_eq!(normalized["energy_import_kwh"], json!(30.0));
        assert_eq!(normalized["energy_export_kwh"], json!(5.0));
    }

    #[test]
    fn phases_detection() {
        let m = HomeWizardMeasurement::from_payload(&json!({"power_l2_w": 100.0})).unwrap();
        assert_eq!(m.phases(), 2);
        let m = HomeWizardMeasurement::from_payload(&json!({"power_w": 100.0})).unwrap();
        assert_eq!(m.phases(), 1);
    }

    #[test]
    fn v2_headers_include_version_and_bearer() {
        let headers = request_headers("2", "ABC123", true).unwrap();
        assert!(headers.contains(&("X-Api-Version", "2".to_string())));
        assert!(headers.contains(&("Authorization", "Bearer ABC123".to_string())));
        let headers = request_headers("2", "ABC123", false).unwrap();
        assert!(headers.contains(&("X-Api-Version", "2".to_string())));
        assert!(!headers.iter().any(|(name, _)| *name == "Authorization"));
    }

    #[test]
    fn v2_requires_token_only_for_authorized_requests() {
        assert!(matches!(
            request_headers("2", "", true),
            Err(HomeWizardError::Auth(_))
        ));
        assert!(request_headers("2", "", false).is_ok());
    }

    #[test]
    fn v1_uses_no_v2_auth_headers() {
        let headers = request_headers("1", "", true).unwrap();
        assert!(!headers.iter().any(|(name, _)| *name == "Authorization"));
        assert!(!headers.iter().any(|(name, _)| *name == "X-Api-Version"));
    }

    #[test]
    fn target_normalization_strips_scheme_path_and_defaults_port() {
        assert_eq!(
            normalize_target("https://192.168.1.50/", 0, "2"),
            ("192.168.1.50".to_string(), 443)
        );
        assert_eq!(
            normalize_target("192.168.1.50", 0, "1"),
            ("192.168.1.50".to_string(), 80)
        );
        assert_eq!(
            normalize_target("192.168.1.50:444", 0, "2"),
            ("192.168.1.50".to_string(), 444)
        );
        assert_eq!(
            normalize_target("192.168.1.50", 443, "2"),
            ("192.168.1.50".to_string(), 443)
        );
    }

    #[test]
    fn timestamp_is_interpreted_in_site_timezone() {
        let m = HomeWizardMeasurement::from_payload(&json!({"timestamp": "2024-06-28T14:12:34", "power_w": 1.0})).unwrap();
        let tz: Tz = "Europe/Amsterdam".parse().unwrap();
        let parsed = m.meter_timestamp(tz).unwrap();
        // Zomertijd: UTC+2.
        assert_eq!(parsed.to_rfc3339(), "2024-06-28T12:12:34+00:00");
    }

    #[tokio::test]
    async fn v2_measurement_without_token_fails_before_network() {
        let client = HomeWizardClient::new("127.0.0.1", 443, "", 1.0, true, "2");
        assert!(matches!(client.measurement().await, Err(HomeWizardError::Auth(_))));
    }

    #[tokio::test]
    async fn v1_client_fetches_measurement_over_http() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"active_power_w": -250.0, "total_power_import_kwh": 10.0}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            request
        });
        let client = HomeWizardClient::new("127.0.0.1", port, "", 2.0, true, "1");
        let payload = client.measurement().await.unwrap();
        assert_eq!(payload["active_power_w"], json!(-250.0));
        let request = handle.join().unwrap();
        assert!(request.starts_with("GET /api/v1/data HTTP/1.1"));
        assert!(!request.to_lowercase().contains("authorization"));
        assert!(!request.to_lowercase().contains("x-api-version"));
    }

    #[test]
    fn build_defaults_to_v2_and_443() {
        let mut adapter = AdapterConfig::default();
        adapter.id = "p1".into();
        adapter.adapter_type = "homewizard_p1".into();
        adapter.enabled = true;
        adapter.options.insert("host".into(), json!("192.168.1.50"));
        adapter.options.insert("token".into(), json!("TOKEN"));
        let tz: Tz = "Europe/Amsterdam".parse().unwrap();
        let built = build(&adapter, Vec::new(), tz);
        assert_eq!(built.api_version, "2");
        assert_eq!(built.port, 443);
        assert_eq!(built.client.base_url(), "https://192.168.1.50:443");
    }
}
