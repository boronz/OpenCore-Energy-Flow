//! Device-setup, discovery en adapterbeheer.
//!
//! Port van de Python-endpoints onder `/api/setup/*`, `/api/discovery/*`,
//! `/api/adapters/*`, `/api/assets/*` en `/api/diagnostics/*`. De wizard in de
//! webinterface is ongewijzigd; deze module levert de contracten die hij
//! verwacht.

use crate::state::AppState;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use hems_adapters::plugins::homewizard_p1::{
    normalize_v1, HomeWizardClient, HomeWizardError, HomeWizardMeasurement,
};
use hems_adapters::setup as plugin_setup;
use hems_core::config::{self, AdapterConfig, HemsConfig};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": message.into() }))).into_response()
}

fn trimmed_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn value_u16(value: Option<&Value>) -> Option<u16> {
    let value = value?;
    if let Some(n) = value.as_u64() {
        return u16::try_from(n).ok();
    }
    if let Some(f) = value.as_f64() {
        if f >= 0.0 && f <= u16::MAX as f64 {
            return Some(f as u16);
        }
    }
    value.as_str().and_then(|s| s.trim().parse::<u16>().ok())
}

/// Zoekt een veld eerst op het hoogste niveau van de request-body, daarna in
/// `body.options` (de wizard stuurt een deel van de velden beide kanten op).
fn field<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    body.get(key)
        .filter(|v| !v.is_null())
        .or_else(|| {
            body.get("options")
                .and_then(|o| o.get(key))
                .filter(|v| !v.is_null())
        })
}

fn existing_field<'a>(existing: Option<&'a Map<String, Value>>, key: &str) -> Option<&'a Value> {
    existing.and_then(|map| map.get(key)).filter(|v| !v.is_null())
}

fn unique_id(base: &str, taken: &HashSet<String>) -> String {
    let base = if base.trim().is_empty() { "adapter" } else { base.trim() };
    if !taken.contains(base) {
        return base.to_string();
    }
    for index in 2..1000 {
        let candidate = format!("{base}_{index}");
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    format!("{base}_{}", uuid::Uuid::new_v4())
}

fn api_version_from(body: &Value, existing: Option<&Map<String, Value>>) -> String {
    if let Some(raw) = trimmed_str(field(body, "api_version")) {
        return if raw == "1" { "1".to_string() } else { "2".to_string() };
    }
    if let Some(raw) = trimmed_str(field(body, "transport")) {
        if raw == "v1" || raw == "1" {
            return "1".to_string();
        }
        if raw == "v2" || raw == "2" {
            return "2".to_string();
        }
    }
    if let Some(raw) = trimmed_str(existing_field(existing, "api_version")) {
        return if raw == "1" { "1".to_string() } else { "2".to_string() };
    }
    "2".to_string()
}

/// Bouw de adapter-opties voor HomeWizard uit de request-body, met bestaande
/// opties als fallback (bij bewerken). Een leeg token bij bewerken behoudt
/// het bestaande token.
fn homewizard_options(
    body: &Value,
    existing: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    let api_version = api_version_from(body, existing);
    let host = trimmed_str(field(body, "host"))
        .or_else(|| trimmed_str(existing_field(existing, "host")))
        .ok_or_else(|| "Vul een IP-adres of host in.".to_string())?;
    let default_port = if api_version == "1" { 80 } else { 443 };
    let port = value_u16(field(body, "port"))
        .filter(|p| *p > 0)
        .or_else(|| {
            existing_field(existing, "port")
                .and_then(|v| value_u16(Some(v)))
                .filter(|p| *p > 0)
        })
        .unwrap_or(default_port);
    let token = trimmed_str(field(body, "token"))
        .or_else(|| trimmed_str(existing_field(existing, "token")))
        .unwrap_or_default();
    if api_version != "1" && token.is_empty() {
        return Err(
            "Vul een API-token in (API v2). Maak het token aan via de koppelknop of de HomeWizard-app."
                .to_string(),
        );
    }
    let serial = trimmed_str(field(body, "serial"))
        .or_else(|| trimmed_str(existing_field(existing, "serial")))
        .unwrap_or_default();

    let mut options = existing.cloned().unwrap_or_default();
    options.insert("host".into(), json!(host));
    options.insert("port".into(), json!(port));
    options.insert("api_version".into(), json!(api_version));
    options.insert("token".into(), json!(token));
    options.insert("serial".into(), json!(serial));
    if !options.contains_key("verify_tls") {
        options.insert("verify_tls".into(), json!(true));
    }
    if !options.contains_key("poll_interval_s") {
        options.insert("poll_interval_s".into(), json!(1.0));
    }
    if !options.contains_key("stale_after_s") {
        options.insert("stale_after_s".into(), json!(5.0));
    }
    if !options.contains_key("timeout_s") {
        options.insert("timeout_s".into(), json!(2.5));
    }
    options.insert("product_type".into(), json!("p1dongle"));
    Ok(options)
}

/// Sla de configuratie op, werk de runtime-state bij en herlaad de adapters
/// live. Geeft de waarschuwingen van de reload terug.
async fn persist_and_reload(
    state: &Arc<AppState>,
    new_config: HemsConfig,
) -> Result<Vec<String>, Response> {
    if let Err(err) = config::save_config(&new_config, Some(&state.config_path)) {
        return Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("opslaan mislukt: {err}"),
        ));
    }
    {
        let mut core = state.core.write().await;
        core.config = new_config.clone();
    }
    let warnings = crate::runtime::reload_adapters(state, &new_config).await;
    for warning in &warnings {
        tracing::warn!("adapter-reload: {warning}");
    }
    Ok(warnings)
}

/// Voeg een adapter met standaard-assets toe aan de configuratie in geheugen.
/// Retourneert (adapter_id, asset_ids).
fn attach_plugin(
    config: &mut HemsConfig,
    plugin_id: &str,
    body: &Value,
) -> Result<(String, Vec<String>), String> {
    if plugin_setup::plugin_for(plugin_id).is_none() {
        return Err(format!(
            "Plugin {plugin_id:?} is niet geïmplementeerd in deze versie."
        ));
    }
    let taken_adapters: HashSet<String> = config.adapters.iter().map(|a| a.id.clone()).collect();
    let adapter_id = unique_id(plugin_id, &taken_adapters);

    let options = match plugin_id {
        "homewizard_p1" => homewizard_options(body, None)?,
        "simulator" => Map::new(),
        _ => return Err(format!("Plugin {plugin_id:?} ondersteunt geen setup.")),
    };
    let enabled = body.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);

    let custom_names = body.get("asset_names").and_then(|v| v.as_object());
    let mut taken_assets: HashSet<String> = config.assets.iter().map(|a| a.id.clone()).collect();
    let phase = body.get("phase").and_then(|v| v.as_i64()).filter(|p| (1..=3).contains(p));
    let mut assets = plugin_setup::default_assets(plugin_id);
    let mut asset_ids = Vec::new();
    for mut asset in assets.drain(..) {
        let base_id = asset.id.clone();
        let custom_name = custom_names
            .and_then(|names| names.get(&base_id))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let Some(name) = custom_name {
            asset.name = name.to_string();
        }
        let id = unique_id(&base_id, &taken_assets);
        taken_assets.insert(id.clone());
        asset.id = id.clone();
        asset.adapter = adapter_id.clone();
        asset.enabled = true;
        asset.phase = phase;
        asset_ids.push(id);
        config.assets.push(asset);
    }
    config.adapters.push(AdapterConfig {
        id: adapter_id.clone(),
        adapter_type: plugin_id.to_string(),
        enabled,
        options,
    });
    Ok((adapter_id, asset_ids))
}

// ---------------------------------------------------------------------------
// GET setup/categories, setup/plugins, setup/plugins/{id}/models
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct PluginQuery {
    #[serde(default)]
    pub category: Option<String>,
}

pub async fn categories() -> Json<Value> {
    Json(plugin_setup::categories_payload())
}

pub async fn plugins(Query(query): Query<PluginQuery>) -> Json<Value> {
    Json(plugin_setup::plugins_payload(query.category.as_deref()))
}

pub async fn plugin_models(Path(plugin_id): Path<String>) -> Response {
    match plugin_setup::plugin_for(&plugin_id) {
        Some(manifest) => Json(json!({
            "plugin": manifest,
            "models": manifest.get("models").cloned().unwrap_or_else(|| json!([])),
            "transports": manifest.get("transports").cloned().unwrap_or_else(|| json!([])),
        }))
        .into_response(),
        None => json_error(
            StatusCode::NOT_FOUND,
            format!("Plugin {plugin_id:?} niet gevonden."),
        ),
    }
}

// ---------------------------------------------------------------------------
// POST setup/preview
// ---------------------------------------------------------------------------

pub async fn preview(Json(body): Json<Value>) -> Response {
    let plugin_id = trimmed_str(field(&body, "plugin_id")).unwrap_or_default();
    match plugin_id.as_str() {
        "homewizard_p1" => {
            let api_version = api_version_from(&body, None);
            let Some(host) = trimmed_str(field(&body, "host")) else {
                return Json(json!({"ok": false, "message": "Vul een IP-adres of host in."}))
                    .into_response();
            };
            let default_port = if api_version == "1" { 80 } else { 443 };
            let port = value_u16(field(&body, "port"))
                .filter(|p| *p > 0)
                .unwrap_or(default_port);
            let token = trimmed_str(field(&body, "token")).unwrap_or_default();
            if api_version != "1" && token.is_empty() {
                return Json(json!({
                    "ok": false,
                    "message": "Vul een API-token in (API v2)."
                }))
                .into_response();
            }
            let client = HomeWizardClient::new(&host, port, &token, 3.0, true, &api_version);
            let raw = match client.measurement().await {
                Ok(raw) => raw,
                Err(err) => {
                    return Json(json!({"ok": false, "message": err.to_string()})).into_response()
                }
            };
            let normalized = if api_version == "1" {
                normalize_v1(&raw)
            } else {
                raw.clone()
            };
            let measurement = match HomeWizardMeasurement::from_payload(&normalized) {
                Ok(measurement) => measurement,
                Err(err) => {
                    return Json(json!({"ok": false, "message": err.to_string()})).into_response()
                }
            };
            let mut values = Map::new();
            if let Some(v) = measurement.power_w {
                values.insert("power_w".into(), json!(v));
            }
            if let Some(v) = measurement.import_total() {
                values.insert("energy_import_kwh".into(), json!(v));
            }
            if let Some(v) = measurement.export_total() {
                values.insert("energy_export_kwh".into(), json!(v));
            }
            if let Some(v) = measurement.current_l1_a {
                values.insert("current_l1_a".into(), json!(v));
            }
            if let Some(v) = measurement.voltage_l1_v.or(measurement.voltage_v) {
                values.insert("voltage_v".into(), json!(v));
            }
            if let Some(v) = measurement.gas_m3() {
                values.insert("gas_m3".into(), json!(v));
            }
            let model = trimmed_str(field(&body, "model")).unwrap_or_else(|| "homewizard-p1".into());
            Json(json!({
                "ok": true,
                "model": model,
                "message": format!("Verbinding OK · API v{api_version}"),
                "values": Value::Object(values),
            }))
            .into_response()
        }
        "simulator" => Json(json!({
            "ok": true,
            "model": "simulator",
            "message": "Simulator is gereed (geen netwerkverbinding nodig).",
            "values": {},
        }))
        .into_response(),
        other => Json(json!({
            "ok": false,
            "message": format!("Plugin {other:?} is niet geïmplementeerd in deze versie.")
        }))
        .into_response(),
    }
}

// ---------------------------------------------------------------------------
// POST setup/assets
// ---------------------------------------------------------------------------

pub async fn add_assets(Json(body): Json<Value>) -> Response {
    let plugin_id = trimmed_str(field(&body, "plugin_id")).unwrap_or_default();
    if plugin_setup::plugin_for(&plugin_id).is_none() {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Plugin {plugin_id:?} is niet geïmplementeerd."),
        );
    }
    let assets = plugin_setup::default_assets(&plugin_id);
    let payload: Vec<Value> = assets
        .iter()
        .map(|asset| {
            json!({
                "id": asset.id,
                "name": asset.name,
                "kind": asset.kind,
                "capabilities": asset.capabilities,
                "limits": asset.limits,
            })
        })
        .collect();
    Json(json!({"assets": payload})).into_response()
}

// ---------------------------------------------------------------------------
// POST setup/complete
// ---------------------------------------------------------------------------

pub async fn complete(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let plugin_id = trimmed_str(field(&body, "plugin_id")).unwrap_or_default();
    let mut new_config = {
        let core = state.core.read().await;
        core.config.clone()
    };
    let (adapter_id, asset_ids) = match attach_plugin(&mut new_config, &plugin_id, &body) {
        Ok(result) => result,
        Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
    };
    match persist_and_reload(&state, new_config).await {
        Ok(warnings) => Json(json!({
            "ok": true,
            "adapter_id": adapter_id,
            "asset_ids": asset_ids,
            "restart_required": false,
            "warnings": warnings,
        }))
        .into_response(),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// PUT setup/devices/{adapter_id}
// ---------------------------------------------------------------------------

pub async fn edit_device(
    State(state): State<Arc<AppState>>,
    Path(adapter_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut new_config = {
        let core = state.core.read().await;
        core.config.clone()
    };
    let Some(adapter) = new_config.adapters.iter_mut().find(|a| a.id == adapter_id) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Adapter {adapter_id:?} niet gevonden."),
        );
    };
    let adapter_type = adapter.adapter_type.clone();
    match adapter_type.as_str() {
        "homewizard_p1" => match homewizard_options(&body, Some(&adapter.options)) {
            Ok(options) => adapter.options = options,
            Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
        },
        "simulator" => {}
        other => {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Adaptertype {other:?} kan niet via de wizard worden bewerkt."),
            )
        }
    }
    if let Some(enabled) = body.get("enabled").and_then(|v| v.as_bool()) {
        adapter.enabled = enabled;
    }
    if let Some(enabled) = body.get("asset_names") {
        if let Some(names) = enabled.as_object() {
            for asset in new_config
                .assets
                .iter_mut()
                .filter(|asset| asset.adapter == adapter_id)
            {
                if let Some(name) = names
                    .get(&asset.id)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                {
                    asset.name = name.to_string();
                }
            }
        }
    }
    if let Some(phase) = body
        .get("phase")
        .and_then(|v| v.as_i64())
        .filter(|p| (1..=3).contains(p))
    {
        for asset in new_config
            .assets
            .iter_mut()
            .filter(|asset| asset.adapter == adapter_id)
        {
            asset.phase = Some(phase);
        }
    }
    match persist_and_reload(&state, new_config).await {
        Ok(warnings) => Json(json!({
            "ok": true,
            "adapter_id": adapter_id,
            "restart_required": false,
            "warnings": warnings,
        }))
        .into_response(),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// DELETE adapters/{adapter_id}, assets/{asset_id}
// ---------------------------------------------------------------------------

pub async fn delete_adapter(
    State(state): State<Arc<AppState>>,
    Path(adapter_id): Path<String>,
) -> Response {
    let mut new_config = {
        let core = state.core.read().await;
        core.config.clone()
    };
    let before = new_config.adapters.len();
    new_config.adapters.retain(|a| a.id != adapter_id);
    if new_config.adapters.len() == before {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Adapter {adapter_id:?} niet gevonden."),
        );
    }
    new_config.assets.retain(|asset| asset.adapter != adapter_id);
    match persist_and_reload(&state, new_config).await {
        Ok(warnings) => Json(json!({
            "ok": true,
            "restart_required": false,
            "warnings": warnings,
        }))
        .into_response(),
        Err(response) => response,
    }
}

pub async fn delete_asset(
    State(state): State<Arc<AppState>>,
    Path(asset_id): Path<String>,
) -> Response {
    let mut new_config = {
        let core = state.core.read().await;
        core.config.clone()
    };
    let before = new_config.assets.len();
    new_config.assets.retain(|asset| asset.id != asset_id);
    if new_config.assets.len() == before {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Apparaat {asset_id:?} niet gevonden."),
        );
    }
    match persist_and_reload(&state, new_config).await {
        Ok(warnings) => Json(json!({
            "ok": true,
            "restart_required": false,
            "warnings": warnings,
        }))
        .into_response(),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// Discovery: /api/discovery, /scan, /pair, /add
// ---------------------------------------------------------------------------

pub async fn discovery_status() -> Json<Value> {
    Json(json!({"devices": [], "scanned_at": Value::Null, "error": Value::Null}))
}

pub async fn discovery_scan() -> Json<Value> {
    // mDNS-/subnetscan is nog niet geïmplementeerd in de Rust-versie. Handmatig
    // IP invullen werkt wel; de UI biedt daarvoor het veld "IP-adres".
    Json(json!({
        "devices": [],
        "scanned_at": chrono::Utc::now().to_rfc3339(),
        "error": Value::Null,
        "message": "Netwerkscan is in deze versie nog niet beschikbaar; vul het IP-adres handmatig in.",
    }))
}

pub async fn discovery_pair(Json(body): Json<Value>) -> Response {
    let plugin_id = trimmed_str(field(&body, "plugin_id")).unwrap_or_else(|| "homewizard_p1".into());
    if plugin_id != "homewizard_p1" {
        return Json(json!({
            "status": "error",
            "message": format!("Koppelen is niet geïmplementeerd voor {plugin_id:?}.")
        }))
        .into_response();
    }
    let Some(host) = trimmed_str(field(&body, "host")) else {
        return Json(json!({"status": "error", "message": "IP-adres ontbreekt."})).into_response();
    };
    let api_version = api_version_from(&body, None);
    let default_port = if api_version == "1" { 80 } else { 443 };
    let port = value_u16(field(&body, "port"))
        .filter(|p| *p > 0)
        .unwrap_or(default_port);
    let client = HomeWizardClient::new(&host, port, "", 3.0, true, &api_version);
    match client.request_token("local/opencore-energy-flow").await {
        Ok(token) => {
            let mut serial = trimmed_str(field(&body, "serial")).unwrap_or_default();
            let mut product = trimmed_str(field(&body, "product"))
                .unwrap_or_else(|| "P1 Meter".into());
            let mut name = trimmed_str(field(&body, "name"))
                .unwrap_or_else(|| "HomeWizard P1".into());
            let info_client =
                HomeWizardClient::new(&host, port, &token, 3.0, true, &api_version);
            if let Ok(info) = info_client.device_info().await {
                if let Some(value) = trimmed_str(info.get("serial")) {
                    serial = value;
                }
                if let Some(value) = trimmed_str(info.get("product_name")) {
                    if !value.is_empty() {
                        name = value;
                    }
                }
                if let Some(value) = trimmed_str(info.get("product_type")) {
                    product = value;
                }
            }
            let device_id = trimmed_str(field(&body, "device_id")).unwrap_or_else(|| host.clone());
            Json(json!({
                "status": "paired",
                "message": "P1-meter gekoppeld.",
                "token": token,
                "device": {
                    "plugin_id": "homewizard_p1",
                    "device_id": device_id,
                    "host": host,
                    "port": port,
                    "serial": serial,
                    "name": name,
                    "product": product,
                    "api_version": api_version,
                    "auth_required": true,
                    "verified": true,
                    "metadata": {"source": "gekoppeld"},
                }
            }))
            .into_response()
        }
        Err(HomeWizardError::PairingRequired(message)) => Json(json!({
            "status": "button_required",
            "message": message,
        }))
        .into_response(),
        Err(err) => Json(json!({
            "status": "error",
            "message": err.to_string(),
        }))
        .into_response(),
    }
}

pub async fn discovery_add(State(state): State<Arc<AppState>>, Json(mut body): Json<Value>) -> Response {
    let plugin_id = trimmed_str(field(&body, "plugin_id")).unwrap_or_default();
    let name = trimmed_str(field(&body, "name")).unwrap_or_else(|| "HomeWizard P1".into());
    if let Some(map) = body.as_object_mut() {
        map.insert("asset_names".into(), json!({"grid": name}));
    }
    let mut new_config = {
        let core = state.core.read().await;
        core.config.clone()
    };
    let (adapter_id, asset_ids) = match attach_plugin(&mut new_config, &plugin_id, &body) {
        Ok(result) => result,
        Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
    };
    match persist_and_reload(&state, new_config).await {
        Ok(warnings) => Json(json!({
            "ok": true,
            "adapter_id": adapter_id,
            "asset_id": asset_ids.first().cloned().unwrap_or_default(),
            "restart_required": false,
            "warnings": warnings,
        }))
        .into_response(),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// Diagnostics: /api/diagnostics en /api/diagnostics/{adapter_id}
// ---------------------------------------------------------------------------

pub async fn diagnostics_all(State(state): State<Arc<AppState>>) -> Json<Value> {
    let adapters = state.adapters.read().await.diagnostics();
    Json(json!({"adapters": adapters}))
}

pub async fn diagnostics_one(
    State(state): State<Arc<AppState>>,
    Path(adapter_id): Path<String>,
) -> Response {
    let diagnostics = state.adapters.read().await.diagnostics();
    match diagnostics.get(&adapter_id) {
        Some(value) => Json(value.clone()).into_response(),
        None => json_error(
            StatusCode::NOT_FOUND,
            format!("Adapter {adapter_id:?} niet gevonden."),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hems_core::domain::AssetKind;

    fn body_with_plugin(plugin_id: &str) -> Value {
        json!({"plugin_id": plugin_id})
    }

    #[test]
    fn homewizard_requires_host_and_v2_token() {
        assert!(homewizard_options(&json!({}), None).is_err());
        let err = homewizard_options(&json!({"host": "192.168.1.50"}), None)
            .expect_err("v2 zonder token moet falen");
        assert!(err.contains("token"));
        // v1 heeft geen token nodig.
        let options = homewizard_options(
            &json!({"host": "192.168.1.50", "api_version": "1"}),
            None,
        )
        .unwrap();
        assert_eq!(options["api_version"], json!("1"));
        assert_eq!(options["port"], json!(80));
    }

    #[test]
    fn edit_keeps_existing_token_when_field_empty() {
        let existing = Map::from_iter([
            ("host".to_string(), json!("192.168.1.50")),
            ("token".to_string(), json!("BESTAAND")),
            ("api_version".to_string(), json!("2")),
        ]);
        let options = homewizard_options(&json!({"host": "192.168.1.60", "token": ""}), Some(&existing)).unwrap();
        assert_eq!(options["token"], json!("BESTAAND"));
        assert_eq!(options["host"], json!("192.168.1.60"));
        assert_eq!(options["port"], json!(443));
    }

    #[test]
    fn attach_plugin_makes_unique_ids_and_assets() {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        let body = json!({"plugin_id": "simulator", "asset_names": {"grid": "Mijn meter"}});
        let (first_adapter, first_assets) = attach_plugin(&mut config, "simulator", &body).unwrap();
        assert_eq!(first_adapter, "simulator");
        assert_eq!(first_assets.len(), 5);
        assert_eq!(config.adapters[0].adapter_type, "simulator");
        assert_eq!(config.adapters[0].options.len(), 0);
        assert_eq!(config.assets[0].name, "Mijn meter");
        assert!(config.assets.iter().all(|a| a.adapter == "simulator"));
        assert_eq!(config.assets[0].kind, AssetKind::GridMeter);

        let (second_adapter, second_assets) = attach_plugin(&mut config, "simulator", &body_with_plugin("simulator")).unwrap();
        assert_eq!(second_adapter, "simulator_2");
        assert_eq!(second_assets[0], "grid_2");
        assert_eq!(config.adapters.len(), 2);
        assert_eq!(config.assets.len(), 10);
        // Alle id's uniek en verwijzingen kloppen.
        for (index, asset) in config.assets.iter().enumerate() {
            assert!(
                !config.assets[..index].iter().any(|other| other.id == asset.id),
                "dubbele asset-id {}",
                asset.id
            );
        }
        assert!(config.assets.iter().all(|a| config.adapters.iter().any(|ad| ad.id == a.adapter)));
    }

    #[test]
    fn attach_unknown_plugin_is_rejected() {
        let mut config = HemsConfig::default();
        assert!(attach_plugin(&mut config, "deye", &json!({})).is_err());
        assert!(config.adapters.is_empty());
    }

    #[test]
    fn api_version_derived_from_transport() {
        assert_eq!(api_version_from(&json!({"transport": "v1"}), None), "1");
        assert_eq!(api_version_from(&json!({"transport": "v2"}), None), "2");
        assert_eq!(api_version_from(&json!({"api_version": "1", "transport": "v2"}), None), "1");
        assert_eq!(api_version_from(&json!({}), None), "2");
    }
}
