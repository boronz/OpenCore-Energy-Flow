//! Universele Home Assistant-adapter voor meerdere assets.
//!
//! Rust-port van `hems/adapters/homeassistant.py`: één adapter beheert één
//! HA-verbinding en meerdere assets. Elke asset heeft zijn eigen
//! entitymapping in `asset.options["entities"]` en eventueel eigen services in
//! `asset.options["services"]`. De adapter leest alle benodigde entiteiten in
//! één `GET /api/states`-call en bouwt per asset een `AssetState`.
//!
//! Daarnaast bevat deze module de live previews van de plugins `weheat` en
//! `homeassistant` (integratie-discovery via de WebSocket-registry) en de
//! mappinghulpjes voor automatische voorstellen.

use crate::base::{make_state, Adapter, AdapterCore, AdapterSnapshot};
use crate::ha_discovery::{candidate_urls, discover_device, list_devices, normalize_url};
use crate::ha_mapping::{
    kind_for, map_heat_pump, mapping_for, services_for, string_mapping, suggest_mapping,
    summary_values, SWITCH_DOMAINS,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hems_core::config::AdapterConfig;
use hems_core::domain::{
    AssetConfig, AssetKind, CommandAction, CommandResult, ControlCommand, DeviceHealth,
    MeasurementQuality, MeterReading,
};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WEHEAT_PLATFORM: &str = "weheat";
const DISCOVERY_TIMEOUT_S: f64 = 10.0;

// ---------------------------------------------------------------------------
// Preview-helpers
// ---------------------------------------------------------------------------

fn option_text(options: &Map<String, Value>, key: &str) -> String {
    options
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn option_bool(options: &Map<String, Value>, key: &str, default: bool) -> bool {
    match options.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => matches!(
            text.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "ja" | "on" | "aan"
        ),
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0) != 0.0,
        _ => default,
    }
}

fn preview_error(message: &str) -> Value {
    json!({"ok": false, "message": message})
}

fn entity_names(entities: &[Value], limit: usize) -> Vec<Value> {
    entities
        .iter()
        .take(limit)
        .map(|entity| json!(entity.get("name").and_then(Value::as_str).unwrap_or("")))
        .collect()
}

fn has_switch(mapping: &Map<String, Value>) -> bool {
    ["plug_switch", "hp_on", "ev_switch"].iter().any(|key| {
        mapping
            .get(*key)
            .and_then(Value::as_str)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
    })
}

struct HeatPumpPreviewSpec<'a> {
    platform: Option<&'a str>,
    wrong_platform_error: &'a str,
    empty_devices_message: &'a str,
    discover_message: &'a str,
    no_fields_message: &'a str,
    fixed_integration: Option<&'a str>,
}

/// Gedeelde preview voor de warmtepomp-plugins (`weheat` en `ha_bridge`).
async fn preview_heat_pump(options: &Map<String, Value>, spec: HeatPumpPreviewSpec<'_>) -> Value {
    let verify_tls = option_bool(options, "verify_tls", true);
    let raw_url = option_text(options, "url");
    let url = normalize_url(&raw_url);
    let token = option_text(options, "token");
    if url.is_empty() || token.is_empty() {
        return preview_error("Vul de Home Assistant-URL en het token in");
    }
    let selection = option_text(options, "device_id");
    let mut devices: Option<Vec<Value>> = None;
    let mut info: Option<Value> = None;
    let mut last_error: Option<String> = None;
    let mut resolved_url = url;
    let mut matched = false;
    for candidate in candidate_urls(&raw_url) {
        if selection.is_empty() {
            match list_devices(
                &candidate,
                &token,
                spec.platform,
                DISCOVERY_TIMEOUT_S,
                verify_tls,
            )
            .await
            {
                Ok(found) => {
                    devices = Some(found);
                    resolved_url = candidate;
                    matched = true;
                    break;
                }
                Err(error) => {
                    last_error = Some(error.to_string());
                }
            }
        } else {
            match discover_device(
                &candidate,
                &token,
                &selection,
                DISCOVERY_TIMEOUT_S,
                verify_tls,
            )
            .await
            {
                Ok(found) => {
                    if let Some(platform) = spec.platform {
                        if found.get("platform").and_then(Value::as_str) != Some(platform) {
                            last_error = Some(spec.wrong_platform_error.to_string());
                            continue;
                        }
                    }
                    info = Some(found);
                    resolved_url = candidate;
                    matched = true;
                    break;
                }
                Err(error) => {
                    last_error = Some(error.to_string());
                }
            }
        }
    }
    if !matched {
        return preview_error(
            last_error
                .as_deref()
                .unwrap_or("Home Assistant niet bereikbaar"),
        );
    }
    if let Some(found) = devices {
        if found.is_empty() {
            return preview_error(spec.empty_devices_message);
        }
        return json!({
            "ok": true,
            "mode": "discover",
            "devices": found,
            "message": spec.discover_message,
        });
    }
    let Some(info) = info else {
        return preview_error("Home Assistant niet bereikbaar");
    };
    let entities: Vec<Value> = info
        .get("entities")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let (mapping, unmapped) = map_heat_pump(&entities);
    if mapping.len() < 3 {
        return json!({
            "ok": false,
            "message": spec.no_fields_message,
            "entities": entity_names(&entities, 20),
        });
    }
    let name = info.get("name").and_then(Value::as_str).unwrap_or("");
    let manufacturer = info
        .get("manufacturer")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = info.get("model").and_then(Value::as_str).unwrap_or("");
    let integration = spec
        .fixed_integration
        .map(str::to_string)
        .or_else(|| {
            info.get("platform")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let label = [manufacturer, model]
        .iter()
        .filter(|part| !part.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    let model_label = if label.is_empty() { name } else { &label };
    let values = summary_values(&entities, &mapping);
    let mut message = format!("{name} · {} velden herkend", mapping.len());
    if !unmapped.is_empty() {
        message.push_str(&format!(" · {} overige entiteiten", unmapped.len()));
    }
    json!({
        "ok": true,
        "mode": "mapped",
        "device_id": info.get("selection").cloned().unwrap_or(Value::Null),
        "model": model_label,
        "values": values,
        "mapped": mapping.len(),
        "unmapped": entity_names(&unmapped, 20),
        "message": message,
        "options": {
            "url": resolved_url,
            "verify_tls": verify_tls,
            "device_id": info.get("selection").cloned().unwrap_or(Value::Null),
            "integration": integration,
            "device_name": name,
            "manufacturer": manufacturer,
            "model": model,
            "entities": mapping,
        },
    })
}

/// Preview van de Weheat-plugin: toont alleen integraties/apparaten van het
/// platform `weheat` en mapt de warmtepompvelden automatisch.
pub async fn preview_weheat(options: &Map<String, Value>) -> Value {
    preview_heat_pump(
        options,
        HeatPumpPreviewSpec {
            platform: Some(WEHEAT_PLATFORM),
            wrong_platform_error: "Dit apparaat hoort niet bij de Weheat-integratie",
            empty_devices_message: "Geen Weheat-apparaten gevonden in Home Assistant. Voeg eerst de Weheat-integratie toe en controleer of die entiteiten heeft.",
            discover_message: "Kies je warmtepomp",
            no_fields_message: "Geen warmtepompvelden herkend. Controleer of de Weheat-integratie in Home Assistant entiteiten levert.",
            fixed_integration: Some(WEHEAT_PLATFORM),
        },
    )
    .await
}

/// Preview van de legacy-plugin `ha_bridge`: elke integratie mag, mits er
/// voldoende warmtepompvelden herkend worden.
pub async fn preview_ha_bridge(options: &Map<String, Value>) -> Value {
    preview_heat_pump(
        options,
        HeatPumpPreviewSpec {
            platform: None,
            wrong_platform_error: "",
            empty_devices_message: "Home Assistant heeft geen integraties met apparaten",
            discover_message: "Kies de integratie of het apparaat",
            no_fields_message: "Geen warmtepompvelden herkend in deze integratie. Kies een Weheat-apparaat of controleer of de integratie is geladen.",
            fixed_integration: None,
        },
    )
    .await
}

fn state_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Preview van de legacy-plugin `ha_entity`: stel zelf de stekkervelden voor
/// op basis van eenheid en naam.
pub async fn preview_ha_entity(options: &Map<String, Value>) -> Value {
    let verify_tls = option_bool(options, "verify_tls", true);
    let raw_url = option_text(options, "url");
    let url = normalize_url(&raw_url);
    let token = option_text(options, "token");
    if url.is_empty() || token.is_empty() {
        return preview_error("Vul de Home Assistant-URL en het token in");
    }
    let selection = option_text(options, "device_id");
    if selection.is_empty() {
        return match list_devices(&url, &token, None, DISCOVERY_TIMEOUT_S, verify_tls).await {
            Ok(devices) => json!({
                "ok": true,
                "mode": "discover",
                "devices": devices,
                "message": "Kies het apparaat waarvan je de stekker wilt koppelen",
            }),
            Err(error) => preview_error(&error.to_string()),
        };
    }
    let info = match discover_device(&url, &token, &selection, DISCOVERY_TIMEOUT_S, verify_tls)
        .await
    {
        Ok(info) => info,
        Err(error) => return preview_error(&error.to_string()),
    };
    let entities: Vec<Value> = info
        .get("entities")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mapping = suggest_mapping(&entities);
    let state_for = |key: &str| -> Option<Value> {
        let entity_id = mapping.get(key).and_then(Value::as_str)?;
        if entity_id.is_empty() {
            return None;
        }
        entities
            .iter()
            .find(|entity| entity.get("entity_id").and_then(Value::as_str) == Some(entity_id))
            .and_then(|entity| entity.get("state").cloned())
    };
    let mut values = Map::new();
    if let Some(state) = state_for("plug_power") {
        values.insert(
            "power_w".into(),
            state_float(&state).map(Value::from).unwrap_or(Value::Null),
        );
    }
    if let Some(state) = state_for("plug_energy") {
        values.insert(
            "energy_kwh".into(),
            state_float(&state).map(Value::from).unwrap_or(Value::Null),
        );
    }
    if let Some(state) = state_for("plug_switch") {
        values.insert("switch_state".into(), state);
    }
    let non_empty = |key: &str| {
        mapping
            .get(key)
            .and_then(Value::as_str)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
    };
    let name = info.get("name").and_then(Value::as_str).unwrap_or("");
    json!({
        "ok": true,
        "mode": "mapped",
        "device_id": info.get("selection").cloned().unwrap_or(Value::Null),
        "model": info.get("name").cloned().unwrap_or(json!("")),
        "values": values,
        "mapping": mapping,
        "choices": entities,
        "has_switch": non_empty("plug_switch"),
        "has_energy": non_empty("plug_energy"),
        "message": format!(
            "{} · {} entiteiten · kies hieronder de juiste velden",
            if name.is_empty() { "Apparaat" } else { name },
            entities.len()
        ),
        "options": {
            "url": url,
            "verify_tls": verify_tls,
            "device_id": info.get("selection").cloned().unwrap_or(Value::Null),
            "integration": info.get("platform").cloned().unwrap_or(json!("")),
            "device_name": info.get("name").cloned().unwrap_or(json!("")),
            "manufacturer": info.get("manufacturer").cloned().unwrap_or(json!("")),
            "model": info.get("model").cloned().unwrap_or(json!("")),
            "entities": mapping,
            "services": services_for(&mapping),
        },
    })
}

/// Preview van de universele Home Assistant-plugin: lijst apparaten of map de
/// gekozen entiteiten op het gekozen assettype.
pub async fn preview(options: &Map<String, Value>) -> Value {
    let verify_tls = option_bool(options, "verify_tls", true);
    let raw_url = option_text(options, "url");
    let url = normalize_url(&raw_url);
    let token = option_text(options, "token");
    if url.is_empty() || token.is_empty() {
        return preview_error("Home Assistant-URL en token ontbreken");
    }
    let selection = option_text(options, "device_id");
    if selection.is_empty() {
        return match list_devices(&url, &token, None, DISCOVERY_TIMEOUT_S, verify_tls).await {
            Ok(devices) => json!({
                "ok": true,
                "mode": "discover",
                "devices": devices,
                "message": "Kies een apparaat",
            }),
            Err(error) => preview_error(&error.to_string()),
        };
    }
    let info = match discover_device(&url, &token, &selection, DISCOVERY_TIMEOUT_S, verify_tls)
        .await
    {
        Ok(info) => info,
        Err(error) => return preview_error(&error.to_string()),
    };
    let entities: Vec<Value> = info
        .get("entities")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let kind = kind_for(options.get("asset_kind").and_then(Value::as_str), &entities);
    let mut mapping = mapping_for(kind, &entities);
    let mut values = Map::new();
    if kind == AssetKind::HeatPump {
        let (hp_mapping, _) = map_heat_pump(&entities);
        values = summary_values(&entities, &hp_mapping);
        mapping = hp_mapping;
    }
    let name = info
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Apparaat");
    json!({
        "ok": true,
        "mode": "mapped",
        "device_id": info.get("selection").cloned().unwrap_or(Value::Null),
        "model": info.get("name").cloned().unwrap_or(json!("")),
        "values": values,
        "mapping": mapping,
        "choices": entities,
        "asset_kind": kind.as_str(),
        "has_switch": has_switch(&mapping),
        "message": format!("{name} · kies de velden"),
        "options": {
            "url": url,
            "verify_tls": verify_tls,
            "device_id": info.get("selection").cloned().unwrap_or(Value::Null),
            "device_name": info.get("name").cloned().unwrap_or(json!("")),
            "manufacturer": info.get("manufacturer").cloned().unwrap_or(json!("")),
            "model": info.get("model").cloned().unwrap_or(json!("")),
            "asset_kind": kind.as_str(),
            "entities": mapping,
        },
    })
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct HaCache {
    cache: HashMap<String, Value>,
    cache_ts: Option<Instant>,
    last_ok: Option<DateTime<Utc>>,
    last_error: String,
}

pub struct HomeAssistantAdapter {
    core: Arc<AdapterCore>,
    url: String,
    token: String,
    verify_tls: bool,
    min_interval_s: f64,
    stale_after_s: f64,
    client: reqwest::Client,
    cache: Mutex<HaCache>,
}

pub fn build(
    adapter_config: &AdapterConfig,
    assets: Vec<AssetConfig>,
    _tz: chrono_tz::Tz,
) -> HomeAssistantAdapter {
    let core = Arc::new(AdapterCore::new(
        &adapter_config.id,
        &adapter_config.options,
        assets,
    ));
    let url = core.option_str("url").trim_end_matches('/').to_string();
    let token = core.option_str("token");
    let verify_tls = core.option_bool("verify_tls", true);
    let timeout_s = core.option_float("timeout_s", 8.0).max(0.5);
    let min_interval_s = core.option_float("min_interval_s", 2.0).max(0.0);
    let stale_after_s = core.option_float("stale_after_s", 60.0).max(10.0);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(timeout_s))
        .danger_accept_invalid_certs(!verify_tls)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    HomeAssistantAdapter {
        core,
        url,
        token,
        verify_tls,
        min_interval_s,
        stale_after_s,
        client,
        cache: Mutex::new(HaCache::default()),
    }
}

fn rounded(value: f64, decimals: i32) -> f64 {
    let factor = 10_f64.powi(decimals);
    (value * factor).round() / factor
}

impl HomeAssistantAdapter {
    fn failure(&self, command: &ControlCommand, message: &str) -> CommandResult {
        self.core.warning(message);
        self.core.result(command, false, false, message)
    }

    fn assets(&self) -> Vec<&AssetConfig> {
        self.core
            .assets
            .iter()
            .filter(|asset| {
                asset.enabled
                    && asset
                        .options
                        .get("entities")
                        .and_then(Value::as_object)
                        .map(|entities| !entities.is_empty())
                        .unwrap_or(false)
            })
            .collect()
    }

    fn entities_for(asset: &AssetConfig) -> Map<String, Value> {
        string_mapping(asset.options.get("entities"))
    }

    fn raw<'a>(
        cache: &'a HashMap<String, Value>,
        asset: &AssetConfig,
        key: &str,
    ) -> Option<&'a Value> {
        let entities = Self::entities_for(asset);
        let entity_id = entities.get(key)?.as_str()?;
        cache.get(entity_id)
    }

    fn entity_state(
        cache: &HashMap<String, Value>,
        asset: &AssetConfig,
        key: &str,
    ) -> Option<String> {
        let payload = Self::raw(cache, asset, key)?;
        payload
            .get("state")
            .map(|state| match state {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .map(|text| text.trim().to_string())
    }

    fn value(cache: &HashMap<String, Value>, asset: &AssetConfig, key: &str) -> Option<f64> {
        let state = Self::entity_state(cache, asset, key)?;
        let lower = state.to_lowercase();
        if matches!(
            lower.as_str(),
            "" | "unknown" | "unavailable" | "none" | "null"
        ) {
            return None;
        }
        lower.parse::<f64>().ok()
    }

    fn bool_value(cache: &HashMap<String, Value>, asset: &AssetConfig, key: &str) -> Option<bool> {
        let state = Self::entity_state(cache, asset, key)?;
        match state.to_lowercase().as_str() {
            "on" | "true" | "1" | "yes" | "open" | "home" | "charging" => Some(true),
            "off" | "false" | "0" | "no" | "closed" | "not_home" | "idle" | "standby" => {
                Some(false)
            }
            _ => None,
        }
    }

    fn text(cache: &HashMap<String, Value>, asset: &AssetConfig, key: &str) -> Option<String> {
        let state = Self::entity_state(cache, asset, key)?;
        if matches!(
            state.to_lowercase().as_str(),
            "" | "unknown" | "unavailable" | "none" | "null"
        ) {
            return None;
        }
        Some(state)
    }

    async fn fetch_states(&self) -> Result<Vec<Value>, String> {
        let response = self
            .client
            .get(format!("{}/api/states", self.url))
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .send()
            .await
            .map_err(|error| format!("Home Assistant niet bereikbaar: {error}"))?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Err("Home Assistant weigert het token".to_string());
        }
        if status >= 400 {
            return Err(format!("/api/states gaf HTTP {status}"));
        }
        let payload: Value = response
            .json()
            .await
            .map_err(|error| format!("/api/states gaf geen geldige JSON: {error}"))?;
        let Value::Array(rows) = payload else {
            return Err("/api/states gaf geen lijst".to_string());
        };
        Ok(rows)
    }

    async fn refresh(&self) -> Result<(), String> {
        let mut wanted: HashSet<String> = HashSet::new();
        for asset in self.assets() {
            for value in Self::entities_for(asset).values() {
                if let Some(entity_id) = value.as_str() {
                    wanted.insert(entity_id.to_string());
                }
            }
        }
        if wanted.is_empty() {
            self.core
                .set_health(DeviceHealth::Unknown, "geen HA-entiteiten geconfigureerd");
            return Ok(());
        }
        let rows = self.fetch_states().await?;
        let mut cache: HashMap<String, Value> = HashMap::new();
        for row in rows {
            if let Some(entity_id) = row.get("entity_id").and_then(Value::as_str) {
                if wanted.contains(entity_id) {
                    cache.insert(entity_id.to_string(), row);
                }
            }
        }
        let mut missing: Vec<String> = wanted
            .iter()
            .filter(|entity_id| !cache.contains_key(*entity_id))
            .cloned()
            .collect();
        missing.sort();
        if !missing.is_empty() {
            let preview = missing
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "{} HA-entiteit(en) niet gevonden: {preview}",
                missing.len()
            ));
        }
        {
            let mut state = self.cache.lock().unwrap_or_else(|error| error.into_inner());
            state.cache = cache;
            state.cache_ts = Some(Instant::now());
            state.last_ok = Some(Utc::now());
            state.last_error.clear();
        }
        self.core
            .set_health(DeviceHealth::Online, "Home Assistant online");
        Ok(())
    }

    fn snapshot(
        &self,
        states: Vec<hems_core::domain::AssetState>,
        meter: Option<MeterReading>,
        warnings: Vec<String>,
    ) -> AdapterSnapshot {
        let mut merged = warnings;
        for warning in self.core.warnings() {
            if !merged.contains(&warning) {
                merged.push(warning);
            }
        }
        AdapterSnapshot {
            states,
            meter,
            warnings: merged,
        }
    }

    fn offline(&self, reason: &str, now: DateTime<Utc>) -> AdapterSnapshot {
        let states = self
            .core
            .assets
            .iter()
            .map(|asset| {
                let mut state = make_state(
                    &self.core,
                    asset,
                    0.0,
                    None,
                    None,
                    None,
                    None,
                    None,
                    asset.phase,
                    Some(false),
                    reason,
                    json!({}),
                );
                state.health = DeviceHealth::Offline;
                state.ts = now;
                state
            })
            .collect();
        self.snapshot(states, None, vec![reason.to_string()])
    }

    fn asset_state(
        &self,
        cache: &HashMap<String, Value>,
        asset: &AssetConfig,
        now: DateTime<Utc>,
    ) -> hems_core::domain::AssetState {
        let state = match asset.kind {
            AssetKind::GridMeter => {
                let power = Self::value(cache, asset, "power").unwrap_or(0.0);
                let energy = Self::value(cache, asset, "import_energy");
                let phases = asset.limits.phases;
                let extra = json!({
                    "grid_power_w": power,
                    "entities": Self::entities_for(asset),
                });
                let mut state = make_state(
                    &self.core,
                    asset,
                    power,
                    None,
                    energy,
                    None,
                    None,
                    Some(phases),
                    asset.phase,
                    None,
                    "",
                    extra,
                );
                state.ts = now;
                state
            }
            AssetKind::PvInverter => {
                let pv_power = Self::value(cache, asset, "power");
                let extra = json!({"pv_power_w": pv_power});
                let mut state = make_state(
                    &self.core,
                    asset,
                    pv_power.unwrap_or(0.0).max(0.0),
                    None,
                    None,
                    None,
                    None,
                    Some(asset.limits.phases),
                    asset.phase,
                    None,
                    "",
                    extra,
                );
                state.ts = now;
                state
            }
            AssetKind::Battery => {
                let battery_power = Self::value(cache, asset, "battery_power");
                let soc = Self::value(cache, asset, "battery_soc");
                let extra = json!({"battery_power_w": battery_power, "battery_soc_pct": soc});
                let mut state = make_state(
                    &self.core,
                    asset,
                    battery_power.unwrap_or(0.0),
                    soc,
                    None,
                    None,
                    None,
                    None,
                    asset.phase,
                    None,
                    "",
                    extra,
                );
                state.ts = now;
                state
            }
            AssetKind::EvCharger => {
                let ev_power = Self::value(cache, asset, "ev_power");
                let soc = Self::value(cache, asset, "ev_soc");
                let connected = Self::bool_value(cache, asset, "ev_connected");
                let extra = json!({
                    "ev_power_w": ev_power,
                    "soc_pct": soc,
                    "connected": connected,
                    "charging": ev_power.unwrap_or(0.0) > 0.0,
                });
                let mut state = make_state(
                    &self.core,
                    asset,
                    ev_power.unwrap_or(0.0),
                    soc,
                    None,
                    None,
                    None,
                    None,
                    asset.phase,
                    None,
                    "",
                    extra,
                );
                state.ts = now;
                state
            }
            AssetKind::SmartPlug => {
                let plug_power = Self::value(cache, asset, "plug_power");
                let energy = Self::value(cache, asset, "plug_energy");
                let switch = Self::bool_value(cache, asset, "plug_switch");
                let extra = json!({
                    "plug_power_w": plug_power,
                    "plug_energy_kwh": energy,
                    "switch_on": switch,
                    "state": Self::text(cache, asset, "plug_switch"),
                });
                let mut state = make_state(
                    &self.core,
                    asset,
                    plug_power.unwrap_or(0.0).max(0.0),
                    None,
                    energy,
                    None,
                    None,
                    None,
                    asset.phase,
                    None,
                    "",
                    extra,
                );
                state.ts = now;
                state
            }
            AssetKind::HeatPump => {
                let power_in = Self::value(cache, asset, "hp_power_in")
                    .or_else(|| Self::value(cache, asset, "hp_power"));
                let power_out = Self::value(cache, asset, "hp_power_out");
                let mut cop = Self::value(cache, asset, "hp_cop");
                if cop.is_none() {
                    if let (Some(power_in), Some(power_out)) = (power_in, power_out) {
                        if power_in != 0.0 {
                            cop = Some(power_out / power_in);
                        }
                    }
                }
                let energy_electric = Self::value(cache, asset, "hp_energy_electric");
                let energy_heat = Self::value(cache, asset, "hp_energy_heat");
                let seasonal = match (energy_heat, energy_electric) {
                    (Some(heat), Some(electric)) if electric != 0.0 => Some(heat / electric),
                    _ => None,
                };
                let extra = json!({
                    "on": Self::bool_value(cache, asset, "hp_on"),
                    "power_w": power_in,
                    "power_out_w": power_out,
                    "cop": cop.map(|value| rounded(value, 2)),
                    "cop_seasonal": seasonal.map(|value| rounded(value, 2)),
                    "state": Self::text(cache, asset, "hp_state"),
                    "indoor_temp_c": Self::value(cache, asset, "hp_room"),
                    "outdoor_temp_c": Self::value(cache, asset, "hp_air_in"),
                    "buffer_temp_c": Self::value(cache, asset, "hp_water_out"),
                    "dhw_temp_c": Self::value(cache, asset, "hp_dhw_top"),
                    "setpoint_c": Self::value(cache, asset, "hp_room_target"),
                    "buffer_setpoint_c": Self::value(cache, asset, "hp_thermostat_setpoint"),
                    "dhw_setpoint_c": Self::value(cache, asset, "hp_dhw_target"),
                    "rpm": Self::value(cache, asset, "hp_rpm"),
                    "compressor_pct": Self::value(cache, asset, "hp_compressor"),
                });
                let mut state = make_state(
                    &self.core,
                    asset,
                    power_in.unwrap_or(0.0),
                    None,
                    None,
                    None,
                    None,
                    None,
                    asset.phase,
                    None,
                    "",
                    extra,
                );
                state.ts = now;
                state
            }
            _ => {
                let mut state = make_state(
                    &self.core,
                    asset,
                    0.0,
                    None,
                    None,
                    None,
                    None,
                    None,
                    asset.phase,
                    Some(false),
                    "onbekend HA-assettype",
                    json!({}),
                );
                state.ts = now;
                state
            }
        };
        state
    }

    fn meter_reading(
        &self,
        cache: &HashMap<String, Value>,
        now: DateTime<Utc>,
    ) -> Option<MeterReading> {
        let asset = self
            .core
            .assets
            .iter()
            .find(|asset| asset.kind == AssetKind::GridMeter)?;
        let power = Self::value(cache, asset, "power")?;
        let import_energy = Self::value(cache, asset, "import_energy");
        let export_energy = Self::value(cache, asset, "export_energy");
        Some(MeterReading {
            ts: now,
            received_ts: None,
            source_ts: None,
            quality: MeasurementQuality::Good,
            sequence: 0,
            power_import_w: power.max(0.0),
            power_export_w: (-power).max(0.0),
            current_l1_a: 0.0,
            current_l2_a: 0.0,
            current_l3_a: 0.0,
            voltage_l1_v: 0.0,
            voltage_l2_v: 0.0,
            voltage_l3_v: 0.0,
            import_energy_kwh: import_energy,
            export_energy_kwh: export_energy,
            gas_m3: None,
            tariff_indicator: None,
            phases: asset.limits.phases,
            source: "homeassistant".to_string(),
            extra: json!({"entities": Self::entities_for(asset)})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        })
    }

    fn service_for(
        asset: &AssetConfig,
        key: &str,
        entity: &str,
    ) -> Option<(String, String, String)> {
        if let Some(service) = asset
            .options
            .get("services")
            .and_then(Value::as_object)
            .and_then(|services| services.get(key))
            .and_then(Value::as_object)
        {
            let domain = service.get("domain").and_then(Value::as_str).unwrap_or("");
            let service_name = service.get("service").and_then(Value::as_str).unwrap_or("");
            if !domain.is_empty() && !service_name.is_empty() {
                let entity_id = service
                    .get("entity_id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(entity);
                return Some((
                    domain.to_string(),
                    service_name.to_string(),
                    entity_id.to_string(),
                ));
            }
        }
        let domain = entity.split('.').next().unwrap_or("");
        if SWITCH_DOMAINS.contains(&domain) {
            let service = if key.ends_with("on") {
                "turn_on"
            } else {
                "turn_off"
            };
            return Some((domain.to_string(), service.to_string(), entity.to_string()));
        }
        None
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|value| value != 0.0).unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

#[async_trait]
impl Adapter for HomeAssistantAdapter {
    fn adapter_type(&self) -> &'static str {
        "homeassistant"
    }

    fn core(&self) -> &AdapterCore {
        &self.core
    }

    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        if self.url.is_empty() || self.token.is_empty() {
            self.core
                .set_health(DeviceHealth::Unknown, "Home Assistant-URL/token ontbreekt");
            self.core
                .warning("homeassistant: gedeelde HA-URL en token ontbreken");
            return Ok(());
        }
        self.core
            .set_health(DeviceHealth::Unknown, "wacht op eerste HA-poll");
        Ok(())
    }

    async fn stop(self: Arc<Self>) -> anyhow::Result<()> {
        self.core.set_health(DeviceHealth::Offline, "gestopt");
        Ok(())
    }

    async fn read(&self) -> AdapterSnapshot {
        let now = Utc::now();
        if self.url.is_empty() || self.token.is_empty() {
            return self.offline("Home Assistant is niet geconfigureerd", now);
        }
        let due = {
            let state = self.cache.lock().unwrap_or_else(|error| error.into_inner());
            state
                .cache_ts
                .map(|ts| ts.elapsed().as_secs_f64() >= self.min_interval_s)
                .unwrap_or(true)
                || state.cache.is_empty()
        };
        if due {
            if let Err(error) = self.refresh().await {
                {
                    let mut state = self.cache.lock().unwrap_or_else(|error| error.into_inner());
                    state.last_error = error.clone();
                }
                let reason = format!("HA-leesfout: {error}");
                self.core.set_health(DeviceHealth::Offline, &reason);
                return self.offline(&reason, now);
            }
        }
        let (last_ok, last_error, cache) = {
            let state = self.cache.lock().unwrap_or_else(|error| error.into_inner());
            (state.last_ok, state.last_error.clone(), state.cache.clone())
        };
        let Some(last_ok) = last_ok else {
            let reason = if last_error.is_empty() {
                "nog geen HA-poll".to_string()
            } else {
                last_error
            };
            return self.offline(&reason, now);
        };
        let age = (now - last_ok).num_milliseconds() as f64 / 1000.0;
        if age > self.stale_after_s {
            let reason = format!("HA-poll is {:.0} s oud", age);
            return self.offline(&reason, now);
        }
        let states = self
            .core
            .assets
            .iter()
            .map(|asset| self.asset_state(&cache, asset, now))
            .collect::<Vec<_>>();
        let meter = self.meter_reading(&cache, now);
        self.snapshot(states, meter, Vec::new())
    }

    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        if self.core.safe_mode() {
            return self.failure(command, "Veilige modus: HA-schrijfacties zijn geblokkeerd");
        }
        let Some(asset) = self.core.asset(&command.asset_id) else {
            return self.failure(command, &format!("onbekend asset '{}'", command.asset_id));
        };
        if command.action != CommandAction::SetOnOff {
            return self.failure(
                command,
                &format!(
                    "homeassistant ondersteunt '{}' niet",
                    command.action.as_str()
                ),
            );
        }
        let on = match command.value {
            Some(value) => value != 0.0,
            None => command.payload.get("on").map(truthy).unwrap_or(false),
        };
        let (key, prefix) = match asset.kind {
            AssetKind::SmartPlug => ("plug_switch", "plug"),
            AssetKind::HeatPump => ("hp_on", "hp"),
            _ => ("ev_switch", "ev"),
        };
        let entities = Self::entities_for(asset);
        let entity = entities
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if entity.is_empty() {
            return self.failure(
                command,
                &format!("geen schakelaar-entiteit voor {}", asset.kind.as_str()),
            );
        }
        let service_key = format!("{prefix}_turn_{}", if on { "on" } else { "off" });
        let Some((domain, service, entity_id)) = Self::service_for(asset, &service_key, &entity)
        else {
            return self.failure(command, &format!("geen schakelservice voor {entity}"));
        };
        let result = self
            .client
            .post(format!("{}/api/services/{domain}/{service}", self.url))
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .json(&json!({"entity_id": entity_id}))
            .send()
            .await;
        match result {
            Err(error) => self.failure(
                command,
                &format!("Home Assistant schakelen mislukt: {error}"),
            ),
            Ok(response) => {
                let status = response.status().as_u16();
                if status >= 400 {
                    return self.failure(
                        command,
                        &format!(
                            "Home Assistant schakelen mislukt: POST {domain}.{service} gaf HTTP {status}"
                        ),
                    );
                }
                self.core.result(
                    command,
                    true,
                    true,
                    &format!("Home Assistant {entity} {}", if on { "aan" } else { "uit" }),
                )
            }
        }
    }

    fn diagnostics(&self) -> Value {
        let state = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        let mut assets: Vec<String> = state.cache.keys().cloned().collect();
        assets.sort();
        let last_ok = state.last_ok.map(|value| value.to_rfc3339());
        self.core.diagnostics(
            self.adapter_type(),
            json!({
                "url": self.url,
                "assets": assets,
                "last_ok": last_ok,
                "verify_tls": self.verify_tls,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use hems_core::domain::ControlSource;
    use std::sync::Arc;

    #[derive(Clone)]
    struct MockHa {
        token: String,
        states: Arc<Mutex<HashMap<String, Value>>>,
        entities: Vec<Value>,
        devices: Vec<Value>,
        services: Arc<Mutex<Vec<(String, String, Value)>>>,
    }

    impl MockHa {
        fn authorized(&self, headers: &HeaderMap) -> bool {
            headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                == Some(format!("Bearer {}", self.token).as_str())
        }
    }

    async fn states_handler(State(mock): State<MockHa>, headers: HeaderMap) -> impl IntoResponse {
        if !mock.authorized(&headers) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Unauthorized"})),
            );
        }
        let rows: Vec<Value> = mock
            .states
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .cloned()
            .collect();
        (StatusCode::OK, Json(Value::Array(rows)))
    }

    async fn service_handler(
        State(mock): State<MockHa>,
        Path((domain, service)): Path<(String, String)>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        if !mock.authorized(&headers) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Unauthorized"})),
            );
        }
        if service == "fail" {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": "service faalde"})),
            );
        }
        mock.services
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((domain, service, body));
        (StatusCode::OK, Json(json!([])))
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

    fn sample_home() -> (Vec<Value>, Vec<Value>, HashMap<String, Value>) {
        let mut entities = Vec::new();
        let mut states = HashMap::new();
        let weheat = [
            (
                "sensor.weheat_power",
                "power_input",
                "Weheat vermogen",
                "812.5",
                "W",
                "power",
                "Weheat vermogen",
            ),
            (
                "sensor.weheat_power_out",
                "power_output",
                "Warmtevermogen",
                "3200.0",
                "W",
                "power",
                "Warmtevermogen",
            ),
            ("sensor.weheat_cop", "cop", "COP", "3.9375", "", "", "COP"),
            (
                "sensor.weheat_water_out",
                "water_outlet_temperature",
                "Aanvoer",
                "34.56",
                "°C",
                "temperature",
                "Aanvoer",
            ),
            (
                "sensor.weheat_outside",
                "outside_temperature",
                "Buiten",
                "8.5",
                "°C",
                "temperature",
                "Buiten",
            ),
            (
                "sensor.weheat_energy",
                "electricity_used",
                "Verbruik",
                "100",
                "kWh",
                "energy",
                "Verbruik",
            ),
            (
                "sensor.weheat_heat",
                "energy_output",
                "Warmte",
                "380",
                "kWh",
                "energy",
                "Warmte",
            ),
            (
                "sensor.weheat_state",
                "heat_pump_state",
                "Status",
                "heating",
                "",
                "",
                "Status",
            ),
            ("sensor.weheat_extra", "", "Overig", "7", "", "", "Overig"),
        ];
        for (entity_id, translation, name, state, unit, device_class, friendly) in weheat {
            entities.push(json!({
                "entity_id": entity_id,
                "platform": "weheat",
                "device_id": "wp1",
                "translation_key": translation,
                "name": name,
                "unique_id": format!("weheat-{entity_id}"),
            }));
            states.insert(
                entity_id.to_string(),
                json!({"entity_id": entity_id, "state": state, "attributes": {
                    "friendly_name": friendly,
                    "unit_of_measurement": unit,
                    "device_class": device_class,
                }}),
            );
        }
        let shelly = [
            (
                "sensor.shelly_power",
                "Stekker vermogen",
                "123.4",
                "W",
                "power",
                "Stekker vermogen",
            ),
            (
                "sensor.shelly_energy",
                "Stekker energie",
                "5.6",
                "kWh",
                "energy",
                "Stekker energie",
            ),
            (
                "switch.shelly_relay",
                "Stekker relais",
                "on",
                "",
                "",
                "Stekker relais",
            ),
            ("sensor.shelly_extra", "Extra", "9", "", "", "Extra"),
        ];
        for (entity_id, name, state, unit, device_class, friendly) in shelly {
            entities.push(json!({
                "entity_id": entity_id,
                "platform": "shelly",
                "device_id": "plug1",
                "name": name,
                "unique_id": format!("shelly-{entity_id}"),
            }));
            states.insert(
                entity_id.to_string(),
                json!({"entity_id": entity_id, "state": state, "attributes": {
                    "friendly_name": friendly,
                    "unit_of_measurement": unit,
                    "device_class": device_class,
                }}),
            );
        }
        let meter = [
            (
                "sensor.p1_power",
                "P1 vermogen",
                "1500",
                "W",
                "power",
                "P1 vermogen",
            ),
            (
                "sensor.p1_import",
                "P1 import",
                "1234.5",
                "kWh",
                "energy",
                "P1 import",
            ),
            (
                "sensor.p1_export",
                "P1 export",
                "200.25",
                "kWh",
                "energy",
                "P1 export",
            ),
        ];
        for (entity_id, name, state, unit, device_class, friendly) in meter {
            entities.push(json!({
                "entity_id": entity_id,
                "platform": "shelly",
                "device_id": "p1",
                "name": name,
                "unique_id": format!("p1-{entity_id}"),
            }));
            states.insert(
                entity_id.to_string(),
                json!({"entity_id": entity_id, "state": state, "attributes": {
                    "friendly_name": friendly,
                    "unit_of_measurement": unit,
                    "device_class": device_class,
                }}),
            );
        }
        let devices = vec![
            json!({"id": "wp1", "name": "Warmtepomp", "manufacturer": "Weheat", "model": "Blackbird"}),
            json!({"id": "plug1", "name": "Wasmachine", "name_by_user": "Wasmachine plug", "manufacturer": "Shelly", "model": "Plus Plug S"}),
            json!({"id": "p1", "name": "P1 meter", "manufacturer": "Shelly", "model": "Pro 3EM"}),
        ];
        (entities, devices, states)
    }

    async fn spawn_home() -> (
        String,
        Arc<Mutex<HashMap<String, Value>>>,
        Arc<Mutex<Vec<(String, String, Value)>>>,
    ) {
        let (entities, devices, states) = sample_home();
        let states = Arc::new(Mutex::new(states));
        let services = Arc::new(Mutex::new(Vec::new()));
        let mock = MockHa {
            token: "test-token".to_string(),
            states: states.clone(),
            entities,
            devices,
            services: services.clone(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/api/states", get(states_handler))
            .route("/api/services/{domain}/{service}", post(service_handler))
            .route("/api/websocket", get(ws_handler))
            .with_state(mock);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), states, services)
    }

    fn adapter_config(url: &str, token: &str) -> AdapterConfig {
        let mut config = AdapterConfig::default();
        config.id = "ha_test".into();
        config.adapter_type = "homeassistant".into();
        config.enabled = true;
        config.options.insert("url".into(), json!(url));
        config.options.insert("token".into(), json!(token));
        config.options.insert("min_interval_s".into(), json!(0.0));
        config
    }

    fn asset(id: &str, kind: &str, entities: Value, services: Value) -> AssetConfig {
        serde_json::from_value(json!({
            "id": id,
            "name": id,
            "kind": kind,
            "adapter": "ha_test",
            "enabled": true,
            "capabilities": ["measure_power", "measure_energy", "set_on_off"],
            "limits": {"phases": 3},
            "options": {"entities": entities, "services": services},
        }))
        .unwrap()
    }

    fn build_with(config: &AdapterConfig, assets: Vec<AssetConfig>) -> Arc<HomeAssistantAdapter> {
        Arc::new(build(config, assets, "Europe/Amsterdam".parse().unwrap()))
    }

    fn home_assets() -> Vec<AssetConfig> {
        vec![
            asset(
                "plug",
                "smart_plug",
                json!({
                    "plug_power": "sensor.shelly_power",
                    "plug_energy": "sensor.shelly_energy",
                    "plug_switch": "switch.shelly_relay",
                }),
                json!({}),
            ),
            asset(
                "heat_pump",
                "heat_pump",
                json!({
                    "hp_power_in": "sensor.weheat_power",
                    "hp_power_out": "sensor.weheat_power_out",
                    "hp_cop": "sensor.weheat_cop",
                    "hp_water_out": "sensor.weheat_water_out",
                    "hp_air_in": "sensor.weheat_outside",
                    "hp_energy_electric": "sensor.weheat_energy",
                    "hp_energy_heat": "sensor.weheat_heat",
                    "hp_state": "sensor.weheat_state",
                }),
                json!({}),
            ),
            asset(
                "grid",
                "grid_meter",
                json!({
                    "power": "sensor.p1_power",
                    "import_energy": "sensor.p1_import",
                    "export_energy": "sensor.p1_export",
                }),
                json!({}),
            ),
        ]
    }

    fn command(asset_id: &str, action: CommandAction, value: Option<f64>) -> ControlCommand {
        ControlCommand {
            asset_id: asset_id.to_string(),
            action,
            value,
            mode: "setpoint".into(),
            payload: Default::default(),
            source: ControlSource::User,
            reason: "test".into(),
            valid_until: None,
            created_at: Utc::now(),
            command_id: String::new(),
        }
    }

    #[tokio::test]
    async fn reads_multiple_assets_from_one_ha_call() {
        let (url, states, _) = spawn_home().await;
        let adapter = build_with(&adapter_config(&url, "test-token"), home_assets());
        adapter.clone().start().await.unwrap();
        let snapshot = adapter.read().await;
        assert!(snapshot.warnings.is_empty());
        let state = |id: &str| {
            snapshot
                .states
                .iter()
                .find(|state| state.asset_id == id)
                .unwrap()
                .clone()
        };
        let plug = state("plug");
        assert_eq!(plug.power_w, 123.4);
        assert_eq!(plug.energy_kwh, Some(5.6));
        assert_eq!(plug.extra["switch_on"], json!(true));
        assert_eq!(plug.extra["state"], json!("on"));
        assert_eq!(plug.health, DeviceHealth::Online);
        assert!(plug.online);

        let heat_pump = state("heat_pump");
        assert_eq!(heat_pump.power_w, 812.5);
        assert_eq!(heat_pump.extra["power_out_w"], json!(3200.0));
        assert_eq!(heat_pump.extra["cop"], json!(3.94));
        assert_eq!(heat_pump.extra["cop_seasonal"], json!(3.8));
        assert_eq!(heat_pump.extra["state"], json!("heating"));
        assert_eq!(heat_pump.extra["on"], Value::Null);
        assert_eq!(heat_pump.extra["indoor_temp_c"], Value::Null);
        assert_eq!(heat_pump.extra["buffer_temp_c"], json!(34.56));
        assert_eq!(heat_pump.extra["outdoor_temp_c"], json!(8.5));

        let grid = state("grid");
        assert_eq!(grid.power_w, 1500.0);
        assert_eq!(grid.energy_kwh, Some(1234.5));
        assert_eq!(grid.phases, Some(3));
        assert_eq!(grid.extra["grid_power_w"], json!(1500.0));
        assert_eq!(grid.extra["entities"]["power"], json!("sensor.p1_power"));

        let meter = snapshot.meter.as_ref().expect("netmeter");
        assert_eq!(meter.power_import_w, 1500.0);
        assert_eq!(meter.power_export_w, 0.0);
        assert_eq!(meter.import_energy_kwh, Some(1234.5));
        assert_eq!(meter.export_energy_kwh, Some(200.25));
        assert_eq!(meter.phases, 3);
        assert_eq!(meter.source, "homeassistant");

        let diagnostics = adapter.diagnostics();
        assert_eq!(diagnostics["url"], json!(url));
        assert_eq!(diagnostics["options"]["token"], json!("***"));
        assert!(diagnostics["assets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == &json!("sensor.shelly_power")));
        assert!(diagnostics["last_ok"].is_string());

        // Nieuwe meting: de cache ververst (min_interval_s = 0).
        {
            let mut states = states.lock().unwrap();
            states.get_mut("switch.shelly_relay").unwrap()["state"] = json!("off");
            states.get_mut("sensor.shelly_power").unwrap()["state"] = json!("0");
            states.get_mut("sensor.shelly_energy").unwrap()["state"] = json!("5.7");
        }
        let snapshot = adapter.read().await;
        let plug = snapshot
            .states
            .iter()
            .find(|state| state.asset_id == "plug")
            .unwrap();
        assert_eq!(plug.power_w, 0.0);
        assert_eq!(plug.energy_kwh, Some(5.7));
        assert_eq!(plug.extra["switch_on"], json!(false));

        // Ontbrekende entiteit → alle assets offline met duidelijke melding.
        states.lock().unwrap().remove("sensor.shelly_energy");
        let snapshot = adapter.read().await;
        assert!(snapshot.states.iter().all(|state| !state.online));
        assert!(snapshot
            .states
            .iter()
            .all(|state| state.health == DeviceHealth::Offline));
        assert!(snapshot.warnings.iter().any(|warning| warning
            == "HA-leesfout: 1 HA-entiteit(en) niet gevonden: sensor.shelly_energy"));
        adapter.clone().stop().await.unwrap();
    }

    #[tokio::test]
    async fn applies_set_on_off_via_ha_services() {
        let (url, _states, services) = spawn_home().await;
        let adapter = build_with(&adapter_config(&url, "test-token"), home_assets());
        let result = adapter
            .apply(&command("plug", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert!(result.ok, "{}", result.message);
        assert!(result.applied);
        assert_eq!(result.message, "Home Assistant switch.shelly_relay aan");
        {
            let calls = services.lock().unwrap().clone();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, "switch");
            assert_eq!(calls[0].1, "turn_on");
            assert_eq!(calls[0].2["entity_id"], json!("switch.shelly_relay"));
        }
        // Uit via payload-on-waarde.
        let mut off = command("plug", CommandAction::SetOnOff, None);
        off.payload.insert("on".into(), json!(false));
        let result = adapter.apply(&off).await;
        assert!(result.ok, "{}", result.message);
        assert_eq!(result.message, "Home Assistant switch.shelly_relay uit");
        // Warmtepomp gebruikt hp_on en de standaard service van het switch-domein.
        let hp = asset(
            "heat_pump",
            "heat_pump",
            json!({"hp_power_in": "sensor.weheat_power", "hp_on": "switch.weheat"}),
            json!({}),
        );
        let hp_adapter = build_with(&adapter_config(&url, "test-token"), vec![hp]);
        let result = hp_adapter
            .apply(&command("heat_pump", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert!(result.ok, "{}", result.message);
        assert_eq!(result.message, "Home Assistant switch.weheat aan");

        // Onbekend asset, verkeerde actie en veilige modus.
        let result = adapter
            .apply(&command("onbekend", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert_eq!(result.message, "onbekend asset 'onbekend'");
        let result = adapter
            .apply(&command("plug", CommandAction::SetPower, Some(100.0)))
            .await;
        assert_eq!(result.message, "homeassistant ondersteunt 'set_power' niet");
        adapter.set_safe_mode(true);
        let result = adapter
            .apply(&command("plug", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert_eq!(
            result.message,
            "Veilige modus: HA-schrijfacties zijn geblokkeerd"
        );
        adapter.set_safe_mode(false);

        // Zonder schakelaar-entiteit.
        let no_switch = asset(
            "plug",
            "smart_plug",
            json!({"plug_power": "sensor.shelly_power"}),
            json!({}),
        );
        let bare = build_with(&adapter_config(&url, "test-token"), vec![no_switch]);
        let result = bare
            .apply(&command("plug", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert_eq!(result.message, "geen schakelaar-entiteit voor smart_plug");
    }

    #[tokio::test]
    async fn custom_service_and_http_failure_are_reported() {
        let (url, _states, services) = spawn_home().await;
        let custom = asset(
            "plug",
            "smart_plug",
            json!({"plug_switch": "switch.shelly_relay"}),
            json!({"plug_turn_on": {"domain": "script", "service": "plug_on", "entity_id": "script.plug_on"}}),
        );
        let adapter = build_with(&adapter_config(&url, "test-token"), vec![custom]);
        let result = adapter
            .apply(&command("plug", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert!(result.ok, "{}", result.message);
        assert_eq!(result.message, "Home Assistant switch.shelly_relay aan");
        {
            let calls = services.lock().unwrap().clone();
            assert_eq!(calls.last().unwrap().0, "script");
            assert_eq!(calls.last().unwrap().1, "plug_on");
            assert_eq!(
                calls.last().unwrap().2["entity_id"],
                json!("script.plug_on")
            );
        }

        let failing = asset(
            "plug",
            "smart_plug",
            json!({"plug_switch": "switch.shelly_relay"}),
            json!({"plug_turn_on": {"domain": "switch", "service": "fail"}}),
        );
        let adapter = build_with(&adapter_config(&url, "test-token"), vec![failing]);
        let result = adapter
            .apply(&command("plug", CommandAction::SetOnOff, Some(1.0)))
            .await;
        assert!(!result.ok);
        assert_eq!(
            result.message,
            "Home Assistant schakelen mislukt: POST switch.fail gaf HTTP 500"
        );
    }

    // -- previews ---------------------------------------------------------

    fn preview_options(
        url: &str,
        token: &str,
        device_id: Option<&str>,
        asset_kind: Option<&str>,
    ) -> Map<String, Value> {
        let mut options = Map::new();
        options.insert("url".into(), json!(url));
        options.insert("token".into(), json!(token));
        if let Some(device_id) = device_id {
            options.insert("device_id".into(), json!(device_id));
        }
        if let Some(kind) = asset_kind {
            options.insert("asset_kind".into(), json!(kind));
        }
        options
    }

    #[tokio::test]
    async fn weheat_preview_lists_and_maps_heat_pump() {
        let (url, _states, _services) = spawn_home().await;
        let devices = preview_weheat(&preview_options(&url, "test-token", None, None)).await;
        assert_eq!(devices["ok"], json!(true), "{devices}");
        assert_eq!(devices["mode"], json!("discover"));
        let list = devices["devices"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["id"], json!("weheat:wp1"));
        assert_eq!(list[0]["name"], json!("Warmtepomp"));
        assert_eq!(list[0]["entity_count"], json!(9));

        let mapped = preview_weheat(&preview_options(
            &url,
            "test-token",
            Some("weheat:wp1"),
            None,
        ))
        .await;
        assert_eq!(mapped["ok"], json!(true), "{mapped}");
        assert_eq!(mapped["mode"], json!("mapped"));
        assert_eq!(mapped["device_id"], json!("weheat:wp1"));
        assert_eq!(mapped["model"], json!("Weheat Blackbird"));
        assert!(mapped["mapped"].as_u64().unwrap() >= 8);
        assert_eq!(mapped["values"]["Elektrisch vermogen (W)"], json!(812.5));
        assert_eq!(mapped["values"]["Warmtevermogen (W)"], json!(3200.0));
        assert_eq!(mapped["values"]["COP"], json!(3.94));
        assert_eq!(mapped["values"]["Aanvoer (°C)"], json!(34.6));
        assert_eq!(mapped["values"]["Buiten (°C)"], json!(8.5));
        assert_eq!(mapped["options"]["integration"], json!("weheat"));
        assert_eq!(mapped["options"]["url"], json!(url));
        assert_eq!(
            mapped["options"]["entities"]["hp_power_in"],
            json!("sensor.weheat_power")
        );
        assert_eq!(
            mapped["options"]["entities"]["hp_energy_heat"],
            json!("sensor.weheat_heat")
        );
        assert_eq!(mapped["options"]["device_name"], json!("Warmtepomp"));
        assert!(mapped["message"]
            .as_str()
            .unwrap()
            .starts_with("Warmtepomp · "));
        assert!(mapped["unmapped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == &json!("Overig")));

        // Een apparaat van een andere integratie wordt geweigerd.
        let wrong = preview_weheat(&preview_options(
            &url,
            "test-token",
            Some("shelly:plug1"),
            None,
        ))
        .await;
        assert_eq!(wrong["ok"], json!(false));
        assert_eq!(
            wrong["message"],
            json!("Dit apparaat hoort niet bij de Weheat-integratie")
        );
        // Validatie en tokenfout.
        let empty = preview_weheat(&Map::new()).await;
        assert_eq!(
            empty["message"],
            json!("Vul de Home Assistant-URL en het token in")
        );
        let denied = preview_weheat(&preview_options(&url, "fout", None, None)).await;
        assert_eq!(denied["ok"], json!(false));
        assert_eq!(denied["message"], json!("Home Assistant weigert het token"));
    }

    #[tokio::test]
    async fn homeassistant_preview_lists_and_maps_assets() {
        let (url, _states, _services) = spawn_home().await;
        let devices = preview(&preview_options(&url, "test-token", None, None)).await;
        assert_eq!(devices["ok"], json!(true), "{devices}");
        assert_eq!(devices["mode"], json!("discover"));
        let list = devices["devices"].as_array().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(devices["message"], json!("Kies een apparaat"));

        let plug = preview(&preview_options(
            &url,
            "test-token",
            Some("shelly:plug1"),
            Some("smart_plug"),
        ))
        .await;
        assert_eq!(plug["ok"], json!(true), "{plug}");
        assert_eq!(plug["asset_kind"], json!("smart_plug"));
        assert_eq!(plug["device_id"], json!("shelly:plug1"));
        assert_eq!(plug["model"], json!("Wasmachine plug"));
        assert_eq!(plug["has_switch"], json!(true));
        assert_eq!(plug["mapping"]["plug_power"], json!("sensor.shelly_power"));
        assert_eq!(
            plug["mapping"]["plug_energy"],
            json!("sensor.shelly_energy")
        );
        assert_eq!(plug["mapping"]["plug_switch"], json!("switch.shelly_relay"));
        assert_eq!(plug["choices"].as_array().unwrap().len(), 4);
        assert_eq!(plug["message"], json!("Wasmachine plug · kies de velden"));
        assert_eq!(
            plug["options"]["entities"]["plug_power"],
            json!("sensor.shelly_power")
        );

        let grid = preview(&preview_options(
            &url,
            "test-token",
            Some("shelly:p1"),
            Some("grid_meter"),
        ))
        .await;
        assert_eq!(grid["asset_kind"], json!("grid_meter"));
        assert_eq!(grid["mapping"]["power"], json!("sensor.p1_power"));
        assert_eq!(grid["mapping"]["import_energy"], json!("sensor.p1_import"));
        assert_eq!(grid["mapping"]["export_energy"], json!("sensor.p1_export"));
        assert_eq!(grid["has_switch"], json!(false));

        let heat_pump = preview(&preview_options(
            &url,
            "test-token",
            Some("weheat:wp1"),
            Some("heat_pump"),
        ))
        .await;
        assert_eq!(heat_pump["asset_kind"], json!("heat_pump"));
        assert_eq!(
            heat_pump["mapping"]["hp_power_in"],
            json!("sensor.weheat_power")
        );
        assert_eq!(heat_pump["mapping"]["hp_cop"], json!("sensor.weheat_cop"));
        assert_eq!(heat_pump["values"]["COP"], json!(3.94));
        assert_eq!(heat_pump["choices"].as_array().unwrap().len(), 9);
        assert_eq!(heat_pump["has_switch"], json!(false));

        let empty = preview(&Map::new()).await;
        assert_eq!(
            empty["message"],
            json!("Home Assistant-URL en token ontbreken")
        );
        let denied = preview(&preview_options(&url, "fout", None, None)).await;
        assert_eq!(denied["message"], json!("Home Assistant weigert het token"));
    }

    #[tokio::test]
    async fn ha_bridge_preview_accepts_any_integration_and_requires_heat_pump() {
        let (url, _states, _services) = spawn_home().await;
        let devices = preview_ha_bridge(&preview_options(&url, "test-token", None, None)).await;
        assert_eq!(devices["ok"], json!(true), "{devices}");
        assert_eq!(devices["mode"], json!("discover"));
        assert_eq!(devices["devices"].as_array().unwrap().len(), 3);
        assert_eq!(
            devices["message"],
            json!("Kies de integratie of het apparaat")
        );
        let mapped = preview_ha_bridge(&preview_options(
            &url,
            "test-token",
            Some("weheat:wp1"),
            None,
        ))
        .await;
        assert_eq!(mapped["ok"], json!(true), "{mapped}");
        assert_eq!(mapped["mode"], json!("mapped"));
        assert_eq!(mapped["options"]["integration"], json!("weheat"));
        assert_eq!(
            mapped["options"]["entities"]["hp_power_in"],
            json!("sensor.weheat_power")
        );
        assert_eq!(mapped["values"]["COP"], json!(3.94));
        assert!(mapped["message"]
            .as_str()
            .unwrap()
            .starts_with("Warmtepomp · "));

        // Een stekkerintegratie heeft geen warmtepompvelden en wordt geweigerd.
        let no_fields = preview_ha_bridge(&preview_options(
            &url,
            "test-token",
            Some("shelly:plug1"),
            None,
        ))
        .await;
        assert_eq!(no_fields["ok"], json!(false));
        assert_eq!(
            no_fields["message"],
            json!("Geen warmtepompvelden herkend in deze integratie. Kies een Weheat-apparaat of controleer of de integratie is geladen.")
        );
        assert!(no_fields["entities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == &json!("Stekker vermogen")));
        let denied = preview_ha_bridge(&preview_options(&url, "fout", None, None)).await;
        assert_eq!(denied["message"], json!("Home Assistant weigert het token"));
    }

    #[tokio::test]
    async fn ha_entity_preview_suggests_plug_mapping_and_values() {
        let (url, _states, _services) = spawn_home().await;
        let devices = preview_ha_entity(&preview_options(&url, "test-token", None, None)).await;
        assert_eq!(devices["ok"], json!(true), "{devices}");
        assert_eq!(devices["mode"], json!("discover"));
        assert_eq!(devices["devices"].as_array().unwrap().len(), 3);
        assert_eq!(
            devices["message"],
            json!("Kies het apparaat waarvan je de stekker wilt koppelen")
        );
        let plug = preview_ha_entity(&preview_options(
            &url,
            "test-token",
            Some("shelly:plug1"),
            None,
        ))
        .await;
        assert_eq!(plug["ok"], json!(true), "{plug}");
        assert_eq!(plug["mapping"]["plug_power"], json!("sensor.shelly_power"));
        assert_eq!(
            plug["mapping"]["plug_energy"],
            json!("sensor.shelly_energy")
        );
        assert_eq!(plug["mapping"]["plug_switch"], json!("switch.shelly_relay"));
        assert_eq!(plug["values"]["power_w"], json!(123.4));
        assert_eq!(plug["values"]["energy_kwh"], json!(5.6));
        assert_eq!(plug["values"]["switch_state"], json!("on"));
        assert_eq!(plug["has_switch"], json!(true));
        assert_eq!(plug["has_energy"], json!(true));
        assert_eq!(plug["choices"].as_array().unwrap().len(), 4);
        assert_eq!(plug["model"], json!("Wasmachine plug"));
        assert_eq!(
            plug["message"],
            json!("Wasmachine plug · 4 entiteiten · kies hieronder de juiste velden")
        );
        assert_eq!(plug["options"]["integration"], json!("shelly"));
        assert_eq!(
            plug["options"]["services"]["plug_turn_on"]["entity_id"],
            json!("switch.shelly_relay")
        );
        assert_eq!(
            plug["options"]["services"]["plug_turn_off"]["service"],
            json!("turn_off")
        );

        // Weheat-apparaat: wel vermogen/energie, geen schakelaar.
        let weheat = preview_ha_entity(&preview_options(
            &url,
            "test-token",
            Some("weheat:wp1"),
            None,
        ))
        .await;
        assert_eq!(weheat["ok"], json!(true), "{weheat}");
        assert_eq!(
            weheat["mapping"]["plug_power"],
            json!("sensor.weheat_power")
        );
        assert_eq!(
            weheat["mapping"]["plug_energy"],
            json!("sensor.weheat_energy")
        );
        assert_eq!(weheat["mapping"]["plug_switch"], json!(""));
        assert_eq!(weheat["has_switch"], json!(false));
        assert_eq!(weheat["has_energy"], json!(true));
        assert_eq!(weheat["values"]["power_w"], json!(812.5));
        assert_eq!(weheat["values"]["energy_kwh"], json!(100.0));
        assert!(weheat["values"].get("switch_state").is_none());
        assert_eq!(weheat["options"]["services"], json!({}));

        let empty = preview_ha_entity(&Map::new()).await;
        assert_eq!(
            empty["message"],
            json!("Vul de Home Assistant-URL en het token in")
        );
        let denied = preview_ha_entity(&preview_options(&url, "fout", None, None)).await;
        assert_eq!(denied["message"], json!("Home Assistant weigert het token"));
    }
}
