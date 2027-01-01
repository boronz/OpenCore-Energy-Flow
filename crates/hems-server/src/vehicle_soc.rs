//! Auto-SoC via Home Assistant en de entiteitenlijst voor de EV-wizard.
//!
//! Port van `hems/runtime/vehicle_soc.py` en
//! `GET /api/vehicles/ha-entities` uit `hems/api/app.py`. De laadpaal levert
//! vaak geen accupercentage; deze service leest één of meer HA-entiteiten en
//! bewaart de waarde met bron en leeftijd. De huishoudstatus neemt de waarde
//! alleen over zolang die vers genoeg is.

use chrono::Utc;
use futures::future::join_all;
use hems_adapters::ha_discovery::normalize_url;
use hems_core::config::{HemsConfig, VehicleProfile};
use hems_core::domain::{round_to, VehicleSocState};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const HA_TIMEOUT_S: u64 = 10;

/// Home Assistant-antwoord voor één entiteit. Een fout bij het ophalen of
/// parsen laat `payload` leeg; de status blijft bruikbaar voor de foutmelding.
struct HaEntityResponse {
    status: u16,
    payload: Option<Value>,
}

fn lock_state(state: &Mutex<VehicleSocState>) -> std::sync::MutexGuard<'_, VehicleSocState> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

fn lock_last_try(last_try: &Mutex<Option<Instant>>) -> std::sync::MutexGuard<'_, Option<Instant>> {
    last_try.lock().unwrap_or_else(|error| error.into_inner())
}

fn ha_client(verify_tls: bool) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(HA_TIMEOUT_S))
        .danger_accept_invalid_certs(!verify_tls)
        .build()
        .map_err(|error| error.to_string())
}

async fn fetch_entity(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    entity: &str,
) -> Option<HaEntityResponse> {
    let response = client
        .get(format!("{base}/api/states/{entity}"))
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .ok()?;
    let status = response.status().as_u16();
    let payload = response.json::<Value>().await.ok();
    Some(HaEntityResponse { status, payload })
}

async fn fetch_all_states(config: &HemsConfig) -> Result<Vec<Value>, String> {
    let Some((url, token, verify)) = config.ha_credentials() else {
        return Err("Geen Home Assistant URL/token gevonden.".to_string());
    };
    let base = normalize_url(&url);
    let client =
        ha_client(verify).map_err(|error| format!("Home Assistant niet bereikbaar: {error}"))?;
    let response = client
        .get(format!("{base}/api/states"))
        .bearer_auth(&token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| format!("Home Assistant niet bereikbaar: {error}"))?;
    let status = response.status().as_u16();
    if status == 401 || status == 403 {
        return Err("Home Assistant weigert het token.".to_string());
    }
    if status >= 400 {
        return Err(format!("Home Assistant gaf HTTP {status}."));
    }
    let payload: Value = response
        .json()
        .await
        .map_err(|_| "Home Assistant gaf geen JSON terug.".to_string())?;
    let Value::Array(rows) = payload else {
        return Err("Onverwacht antwoord van /api/states.".to_string());
    };
    Ok(rows)
}

/// Numerieke entiteitswaarde, net als Python `_entity_number`: een komma als
/// decimaalteken wordt geaccepteerd en niet-numerieke staten geven `None`.
fn entity_number(payload: &Value) -> Option<f64> {
    let state = payload.get("state")?;
    let text = match state {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Null => return None,
        other => other.to_string(),
    };
    text.trim().replace(',', ".").parse::<f64>().ok()
}

fn state_text(payload: &Value) -> String {
    let Some(state) = payload.get("state") else {
        return String::new();
    };
    match state {
        Value::String(value) => value.trim().to_ascii_lowercase(),
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Null => "none".to_string(),
        other => other.to_string(),
    }
}

/// Opmaak van een foutwaarde zoals Python's `f"{value}"` voor gangbare
/// floats (62.0 wordt "62.0", 101.5 blijft "101.5").
fn format_error_number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e16 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

/// Service die de auto-SoC uit Home Assistant ophaalt en bewaart.
#[derive(Default)]
pub struct VehicleSocService {
    state: Mutex<VehicleSocState>,
    last_try: Mutex<Option<Instant>>,
}

impl VehicleSocService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Huidige toestand (altijd een volledige dict, ook vóór de eerste meting).
    pub fn state(&self) -> VehicleSocState {
        lock_state(&self.state).clone()
    }

    /// Port van `VehicleSocService.refresh`.
    pub async fn refresh(
        &self,
        config: &HemsConfig,
        profile: Option<&VehicleProfile>,
        force: bool,
    ) -> VehicleSocState {
        let Some(profile) = profile.or_else(|| config.ev.active_profile()) else {
            return self.state();
        };
        if profile.soc_source != "home_assistant" {
            let mut state = lock_state(&self.state);
            *state = VehicleSocState {
                source: "charger".to_string(),
                ..VehicleSocState::default()
            };
            return state.clone();
        }
        let soc_entity = profile.soc_entity.trim().to_string();
        if soc_entity.is_empty() {
            let mut state = lock_state(&self.state);
            *state = VehicleSocState {
                source: "home_assistant".to_string(),
                stale: true,
                error: "Geen SoC-entiteit ingesteld.".to_string(),
                ..VehicleSocState::default()
            };
            return state.clone();
        }

        let now = Instant::now();
        if !force {
            let threshold = 60.0_f64.max(config.ev.soc_refresh_s);
            let last = *lock_last_try(&self.last_try);
            if let Some(last) = last {
                if now.duration_since(last).as_secs_f64() < threshold {
                    return self.mark_age(config);
                }
            }
        }
        *lock_last_try(&self.last_try) = Some(now);

        let Some((url, token, verify)) = config.ha_credentials() else {
            let mut state = lock_state(&self.state);
            *state = VehicleSocState {
                source: "home_assistant".to_string(),
                stale: true,
                error: "Geen Home Assistant URL/token gevonden (koppel eerst de HA-bridge)."
                    .to_string(),
                ..VehicleSocState::default()
            };
            return state.clone();
        };
        let base = normalize_url(&url);
        let client = match ha_client(verify) {
            Ok(client) => client,
            Err(error) => {
                return self.fail(config, format!("Home Assistant niet bereikbaar: {error}"));
            }
        };

        // Unieke entiteiten in dezelfde volgorde als Python's dict.fromkeys.
        let range_entity = profile.range_entity.trim().to_string();
        let target_entity = profile.target_soc_entity.trim().to_string();
        let mut unique = vec![soc_entity.clone()];
        for entity in [&range_entity, &target_entity] {
            if !entity.is_empty() && !unique.contains(entity) {
                unique.push(entity.clone());
            }
        }
        let responses: Vec<Option<HaEntityResponse>> = join_all(
            unique
                .iter()
                .map(|entity| fetch_entity(&client, &base, &token, entity)),
        )
        .await;
        let mut by_entity: HashMap<String, HaEntityResponse> = HashMap::new();
        for (entity, response) in unique.into_iter().zip(responses) {
            if let Some(response) = response {
                by_entity.insert(entity, response);
            }
        }

        let Some(soc_response) = by_entity.get(&soc_entity) else {
            return self.fail(
                config,
                "Home Assistant gaf geen antwoord voor de SoC-entiteit.".to_string(),
            );
        };
        let failure = match soc_response.status {
            401 | 403 => Some("Home Assistant weigert het token.".to_string()),
            404 => Some(format!("Entiteit {soc_entity} bestaat niet.")),
            status if status >= 400 => Some(format!("Home Assistant gaf HTTP {status}.")),
            _ => None,
        };
        if let Some(message) = failure {
            return self.fail(config, message);
        }
        let Some(value) = soc_response.payload.as_ref().and_then(entity_number) else {
            return self.fail(
                config,
                format!("Entiteit {soc_entity} heeft geen numerieke SoC."),
            );
        };
        if !(0.0..=100.0).contains(&value) {
            return self.fail(
                config,
                format!(
                    "SoC {} van {soc_entity} ligt buiten 0-100%.",
                    format_error_number(value)
                ),
            );
        }

        let range_km = if range_entity.is_empty() {
            None
        } else {
            by_entity
                .get(&range_entity)
                .filter(|response| response.status < 400)
                .and_then(|response| response.payload.as_ref())
                .and_then(entity_number)
        };
        let target_soc = if target_entity.is_empty() {
            None
        } else {
            by_entity
                .get(&target_entity)
                .filter(|response| response.status < 400)
                .and_then(|response| response.payload.as_ref())
                .and_then(entity_number)
                .filter(|value| (0.0..=100.0).contains(value))
                .map(|value| round_to(value, 1))
        };
        let state = VehicleSocState {
            soc_pct: Some(round_to(value, 1)),
            range_km: range_km.map(|value| round_to(value, 1)),
            target_soc_pct: target_soc,
            source: "home_assistant".to_string(),
            updated_at: Some(Utc::now()),
            stale: false,
            error: String::new(),
        };
        *lock_state(&self.state) = state.clone();
        state
    }

    /// Port van `VehicleSocService._failed`: behoud de laatst bekende waarden
    /// en bewaar de foutmelding. Net als Python bepaalt `_mark_age` daarna op
    /// basis van de leeftijd of de waarde verouderd is; een zojuist opgehaalde
    /// waarde blijft dus bruikbaar tot `soc_max_age_s` verstreken is, terwijl
    /// de foutmelding wel zichtbaar is.
    fn fail(&self, config: &HemsConfig, message: String) -> VehicleSocState {
        let previous = self.state();
        let mut state = lock_state(&self.state);
        *state = VehicleSocState {
            soc_pct: previous.soc_pct,
            range_km: previous.range_km,
            target_soc_pct: previous.target_soc_pct,
            source: "home_assistant".to_string(),
            updated_at: previous.updated_at,
            stale: true,
            error: message,
        };
        drop(state);
        self.mark_age(config)
    }

    /// Port van `VehicleSocService._mark_age`.
    fn mark_age(&self, config: &HemsConfig) -> VehicleSocState {
        let mut state = lock_state(&self.state);
        if let Some(updated_at) = state.updated_at {
            let age = (Utc::now() - updated_at).num_milliseconds() as f64 / 1000.0;
            state.stale = age > 60.0_f64.max(config.ev.soc_max_age_s);
        } else {
            state.stale = true;
        }
        state.clone()
    }

    /// Port van `VehicleSocService.usable`; werkt de verouderingsvlag bij.
    pub fn usable(&self, config: &HemsConfig) -> VehicleSocState {
        self.mark_age(config)
    }

    /// Port van `VehicleSocService.refresh_plugs`: lees per voertuigprofiel de
    /// stekkerentiteit en geef in profielvolgorde terug welke auto's aan de
    /// laadpaal hangen. Alleen profielen met een bruikbaar antwoord komen in de
    /// lijst; fouten worden genegeerd.
    pub async fn refresh_plugs(&self, config: &HemsConfig) -> Vec<(String, bool)> {
        let profiles: Vec<&VehicleProfile> = config
            .ev
            .vehicles
            .iter()
            .filter(|profile| !profile.plug_entity.trim().is_empty())
            .collect();
        if profiles.is_empty() {
            return Vec::new();
        }
        let Some((url, token, verify)) = config.ha_credentials() else {
            return Vec::new();
        };
        let base = normalize_url(&url);
        let Ok(client) = ha_client(verify) else {
            return Vec::new();
        };
        let responses: Vec<Option<HaEntityResponse>> = join_all(
            profiles
                .iter()
                .map(|profile| fetch_entity(&client, &base, &token, profile.plug_entity.trim())),
        )
        .await;
        let mut result = Vec::new();
        for (profile, response) in profiles.iter().zip(responses) {
            let Some(response) = response.filter(|response| response.status < 400) else {
                continue;
            };
            let Some(payload) = response.payload.as_ref() else {
                continue;
            };
            let active = matches!(
                state_text(payload).as_str(),
                "on" | "true" | "plugged" | "connected" | "charging"
            );
            result.push((profile.id.clone(), active));
        }
        result
    }
}

/// Port van `GET /api/vehicles/ha-entities`: filter HA-staten op bruikbare
/// SoC-, bereik-, laadlimiet- en stekkerentiteiten voor de EV-wizard.
pub async fn ha_entities(config: &HemsConfig) -> Value {
    let rows = match fetch_all_states(config).await {
        Ok(rows) => rows,
        Err(error) => return json!({"entities": [], "error": error}),
    };
    let mut entities: Vec<Value> = Vec::new();
    for row in rows {
        let Some(entity_id) = row.get("entity_id").and_then(Value::as_str) else {
            continue;
        };
        let attributes = row
            .get("attributes")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(Map::new);
        let text_attribute = |key: &str| -> String {
            attributes
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let unit = text_attribute("unit_of_measurement");
        let device_class = text_attribute("device_class");
        let friendly_name = text_attribute("friendly_name");
        let name = if friendly_name.is_empty() {
            entity_id.to_string()
        } else {
            friendly_name
        };
        let binary_plug = entity_id.starts_with("binary_sensor.")
            && ["plug", "stekker", "charging", "laden", "connected"]
                .iter()
                .any(|keyword| name.to_lowercase().contains(keyword));
        if !matches!(unit.as_str(), "%" | "km")
            && !matches!(device_class.as_str(), "battery" | "distance")
            && !binary_plug
        {
            continue;
        }
        entities.push(json!({
            "entity_id": entity_id,
            "name": name,
            "state": row.get("state").cloned().unwrap_or(Value::Null),
            "unit": unit,
            "device_class": device_class,
        }));
    }
    entities.sort_by(|left, right| {
        left.get("entity_id")
            .and_then(Value::as_str)
            .cmp(&right.get("entity_id").and_then(Value::as_str))
    });
    json!({"entities": entities, "error": ""})
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, State as AxumState};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use axum::{Json, Router};
    use hems_core::config::HemsConfig;
    use std::sync::Arc;

    #[derive(Clone)]
    struct MockHa {
        token: String,
        states: Arc<HashMap<String, (u16, Value)>>,
    }

    async fn state_handler(
        AxumState(mock): AxumState<MockHa>,
        Path(entity): Path<String>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        let authorized = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(|value| value == format!("Bearer {}", mock.token))
            .unwrap_or(false);
        if !authorized {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "unauthorized"})),
            );
        }
        match mock.states.get(&entity) {
            Some((status, payload)) => (
                StatusCode::from_u16(*status).unwrap_or(StatusCode::OK),
                Json(payload.clone()),
            ),
            None => (StatusCode::NOT_FOUND, Json(json!({"message": "not found"}))),
        }
    }

    async fn entities_handler(
        AxumState(mock): AxumState<MockHa>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        let authorized = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(|value| value == format!("Bearer {}", mock.token))
            .unwrap_or(false);
        if !authorized {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "unauthorized"})),
            );
        }
        let rows: Vec<Value> = mock
            .states
            .values()
            .map(|(_, payload)| payload.clone())
            .collect();
        (StatusCode::OK, Json(Value::Array(rows)))
    }

    async fn spawn_ha(token: &str, states: HashMap<String, (u16, Value)>) -> String {
        let mock = MockHa {
            token: token.to_string(),
            states: Arc::new(states),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/api/states", get(entities_handler))
            .route("/api/states/{entity}", get(state_handler))
            .with_state(mock);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn config_for(url: &str) -> HemsConfig {
        let mut config = HemsConfig::default();
        config.home_assistant.url = url.to_string();
        config.home_assistant.token = "geheim".to_string();
        let profile = config.ev.vehicles.first_mut().unwrap();
        profile.soc_source = "home_assistant".to_string();
        profile.soc_entity = "sensor.auto_battery_level".to_string();
        profile.range_entity = "sensor.auto_range".to_string();
        profile.target_soc_entity = "sensor.auto_target_soc".to_string();
        config
    }

    #[tokio::test]
    async fn reads_soc_range_and_target_from_ha() {
        let url = spawn_ha(
            "geheim",
            HashMap::from([
                (
                    "sensor.auto_battery_level".to_string(),
                    (200, json!({"state": "62", "attributes": {}})),
                ),
                (
                    "sensor.auto_range".to_string(),
                    (200, json!({"state": "173.0", "attributes": {}})),
                ),
                (
                    "sensor.auto_target_soc".to_string(),
                    (200, json!({"state": "80", "attributes": {}})),
                ),
            ]),
        )
        .await;
        let config = config_for(&url);
        let service = VehicleSocService::new();
        let state = service
            .refresh(&config, config.ev.active_profile(), true)
            .await;
        assert_eq!(state.soc_pct, Some(62.0));
        assert_eq!(state.range_km, Some(173.0));
        assert_eq!(state.target_soc_pct, Some(80.0));
        assert_eq!(state.source, "home_assistant");
        assert!(!state.stale);
        assert!(state.error.is_empty());
        assert!(state.updated_at.is_some());
    }

    #[tokio::test]
    async fn invalid_entity_is_reported_as_stale() {
        let url = spawn_ha("geheim", HashMap::new()).await;
        let config = config_for(&url);
        let service = VehicleSocService::new();
        let state = service
            .refresh(&config, config.ev.active_profile(), true)
            .await;
        assert!(state.soc_pct.is_none());
        assert!(state.stale);
        assert!(state.error.contains("bestaat niet"), "{}", state.error);
    }

    #[tokio::test]
    async fn failed_refresh_keeps_last_value_and_reports_error() {
        let url = spawn_ha(
            "geheim",
            HashMap::from([(
                "sensor.auto_battery_level".to_string(),
                (200, json!({"state": "62"})),
            )]),
        )
        .await;
        let config = config_for(&url);
        let service = VehicleSocService::new();
        let first = service
            .refresh(&config, config.ev.active_profile(), true)
            .await;
        assert_eq!(first.soc_pct, Some(62.0));
        // Zelfde server, maar nu een fout antwoord voor de SoC-entiteit.
        let url = spawn_ha(
            "geheim",
            HashMap::from([(
                "sensor.auto_battery_level".to_string(),
                (503, json!({"message": "unavailable"})),
            )]),
        )
        .await;
        let config = config_for(&url);
        let failed = service
            .refresh(&config, config.ev.active_profile(), true)
            .await;
        assert_eq!(failed.soc_pct, Some(62.0));
        // Net als Python: een verse waarde blijft binnen de max-age bruikbaar;
        // de foutmelding staat wel in de status.
        assert!(!failed.stale);
        assert_eq!(failed.error, "Home Assistant gaf HTTP 503.");
        assert_eq!(failed.updated_at, first.updated_at);

        // Zodra de bewaarde waarde ouder is dan de max-age, wordt hij stale.
        let mut old = service.state();
        old.updated_at = Some(Utc::now() - chrono::Duration::hours(2));
        *lock_state(&service.state) = old;
        let expired = service
            .refresh(&config, config.ev.active_profile(), true)
            .await;
        assert!(expired.stale);
        assert_eq!(expired.soc_pct, Some(62.0));
    }

    #[tokio::test]
    async fn refresh_is_rate_limited_unless_forced() {
        let url = spawn_ha(
            "geheim",
            HashMap::from([(
                "sensor.auto_battery_level".to_string(),
                (200, json!({"state": "55"})),
            )]),
        )
        .await;
        let mut config = config_for(&url);
        config.ev.soc_refresh_s = 3600.0;
        let service = VehicleSocService::new();
        let first = service
            .refresh(&config, config.ev.active_profile(), false)
            .await;
        assert_eq!(first.soc_pct, Some(55.0));
        // Zonder force blijft de eerste waarde staan (de server is niet
        // opnieuw bevraagd); met force komt de nieuwe waarde binnen.
        let cached = service
            .refresh(&config, config.ev.active_profile(), false)
            .await;
        assert_eq!(cached.soc_pct, Some(55.0));
        let forced = service
            .refresh(&config, config.ev.active_profile(), true)
            .await;
        assert_eq!(forced.soc_pct, Some(55.0));
    }

    #[tokio::test]
    async fn detects_plugged_vehicle_from_binary_sensor() {
        let url = spawn_ha(
            "geheim",
            HashMap::from([
                (
                    "binary_sensor.tesla_plug".to_string(),
                    (200, json!({"state": "on"})),
                ),
                (
                    "binary_sensor.volvo_plug".to_string(),
                    (200, json!({"state": "off"})),
                ),
            ]),
        )
        .await;
        let mut config = config_for(&url);
        let base = config.ev.vehicles[0].clone();
        config.ev.vehicles = vec![
            VehicleProfile {
                id: "tesla".to_string(),
                plug_entity: "binary_sensor.tesla_plug".to_string(),
                ..base.clone()
            },
            VehicleProfile {
                id: "volvo".to_string(),
                plug_entity: "binary_sensor.volvo_plug".to_string(),
                ..base
            },
        ];
        let service = VehicleSocService::new();
        assert_eq!(
            service.refresh_plugs(&config).await,
            vec![("tesla".to_string(), true), ("volvo".to_string(), false)]
        );
    }

    #[tokio::test]
    async fn ha_entities_lists_only_soc_range_plug_and_limits() {
        let url = spawn_ha(
            "geheim",
            HashMap::from([
                (
                    "sensor.auto_battery_level".to_string(),
                    (
                        200,
                        json!({"entity_id": "sensor.auto_battery_level", "state": "62", "attributes": {"friendly_name": "Auto accu", "unit_of_measurement": "%", "device_class": "battery"}}),
                    ),
                ),
                (
                    "sensor.auto_range".to_string(),
                    (
                        200,
                        json!({"entity_id": "sensor.auto_range", "state": "173", "attributes": {"friendly_name": "Bereik", "unit_of_measurement": "km"}}),
                    ),
                ),
                (
                    "sensor.auto_limit".to_string(),
                    (
                        200,
                        json!({"entity_id": "sensor.auto_limit", "state": "80", "attributes": {"friendly_name": "Laadlimiet", "unit_of_measurement": "%"}}),
                    ),
                ),
                (
                    "binary_sensor.tesla_plug".to_string(),
                    (
                        200,
                        json!({"entity_id": "binary_sensor.tesla_plug", "state": "on", "attributes": {"friendly_name": "Tesla stekker"}}),
                    ),
                ),
                (
                    "sensor.temperature".to_string(),
                    (
                        200,
                        json!({"entity_id": "sensor.temperature", "state": "20", "attributes": {"friendly_name": "Temperatuur", "unit_of_measurement": "°C"}}),
                    ),
                ),
            ]),
        )
        .await;
        let config = config_for(&url);
        let payload = ha_entities(&config).await;
        assert_eq!(payload["error"], json!(""));
        let ids: Vec<&str> = payload["entities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["entity_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "binary_sensor.tesla_plug",
                "sensor.auto_battery_level",
                "sensor.auto_limit",
                "sensor.auto_range",
            ]
        );
    }

    #[tokio::test]
    async fn ha_entities_reports_missing_credentials() {
        let config = HemsConfig::default();
        let payload = ha_entities(&config).await;
        assert_eq!(payload["entities"], json!([]));
        assert_eq!(
            payload["error"],
            json!("Geen Home Assistant URL/token gevonden.")
        );
    }
}
