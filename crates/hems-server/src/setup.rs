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
use hems_adapters::base::REGISTER_READ_UNSUPPORTED;
use hems_adapters::plugins::homeassistant as ha_plugin;
use hems_adapters::plugins::{deye, raedian};
use hems_adapters::plugins::zigbee2mqtt;
use hems_adapters::ha_discovery;
use hems_adapters::setup as plugin_setup;
use hems_core::config::{self, AdapterConfig, HemsConfig};
use hems_core::domain::{AssetConfig, AssetKind, AssetLimits, Capability};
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

fn value_f64(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_i64(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| s.trim().parse::<f64>().ok().map(|f| f as i64)),
        _ => None,
    }
}

fn value_bool(value: Option<&Value>) -> Option<bool> {
    match value {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::Number(n)) => Some(n.as_f64().unwrap_or(0.0) != 0.0),
        Some(Value::String(s)) => {
            let value = s.trim().to_lowercase();
            if ["1", "true", "yes", "ja", "on", "aan"].contains(&value.as_str()) {
                Some(true)
            } else if ["0", "false", "no", "nee", "off", "uit"].contains(&value.as_str()) {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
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

/// Bouw de adapter-opties voor RAEDIAN uit de request-body.
fn raedian_options(
    body: &Value,
    existing: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    let transport = trimmed_str(field(body, "transport"))
        .or_else(|| trimmed_str(existing_field(existing, "transport")))
        .unwrap_or_else(|| "tcpip".to_string());
    if transport == "rs485" {
        return Err(
            "RS485-seriele poort wordt nog niet ondersteund; gebruik Modbus TCP of RTU-over-TCP."
                .to_string(),
        );
    }
    let host = trimmed_str(field(body, "host"))
        .or_else(|| trimmed_str(existing_field(existing, "host")))
        .ok_or_else(|| "Vul een IP-adres of host in.".to_string())?;
    let port = value_u16(field(body, "port"))
        .filter(|p| *p > 0)
        .or_else(|| existing_field(existing, "port").and_then(|v| value_u16(Some(v))).filter(|p| *p > 0))
        .unwrap_or(502);
    let unit_id = value_i64(field(body, "unit_id"))
        .or_else(|| value_i64(existing_field(existing, "unit_id")))
        .unwrap_or(1)
        .clamp(1, 247);
    let mid_meter = value_bool(field(body, "mid_meter"))
        .or_else(|| value_bool(existing_field(existing, "mid_meter")))
        .unwrap_or(true);
    let mut options = existing.cloned().unwrap_or_default();
    options.insert("transport".into(), json!(transport));
    options.insert("host".into(), json!(host));
    options.insert("port".into(), json!(port));
    options.insert("unit_id".into(), json!(unit_id));
    options.insert("mid_meter".into(), json!(mid_meter));
    if !options.contains_key("interval_s") {
        options.insert("interval_s".into(), json!(2.0));
    }
    if !options.contains_key("timeout_s") {
        options.insert("timeout_s".into(), json!(3.0));
    }
    Ok(options)
}

/// Bouw de adapter-opties voor Deye uit de request-body.
fn deye_options(
    body: &Value,
    existing: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    let mut transport = trimmed_str(field(body, "transport"))
        .or_else(|| trimmed_str(existing_field(existing, "transport")))
        .unwrap_or_else(|| "modbus_tcp".to_string());
    if transport == "solarman" {
        transport = "solarman_v5".to_string();
    }
    let solarman = transport.contains("solarman");
    let host = trimmed_str(field(body, "host"))
        .or_else(|| trimmed_str(existing_field(existing, "host")))
        .ok_or_else(|| "Vul een IP-adres of host in.".to_string())?;
    let logger_serial = value_i64(field(body, "logger_serial"))
        .or_else(|| value_i64(existing_field(existing, "logger_serial")))
        .unwrap_or(0)
        .max(0);
    if solarman && logger_serial == 0 {
        return Err(
            "Vul het serienummer van de Solarman-logger in (staat op de dongle).".to_string(),
        );
    }
    let default_port = if solarman { 8899 } else { 502 };
    let port = value_u16(field(body, "port"))
        .filter(|p| *p > 0)
        .or_else(|| existing_field(existing, "port").and_then(|v| value_u16(Some(v))).filter(|p| *p > 0))
        .unwrap_or(default_port);
    let unit_id = value_i64(field(body, "unit_id"))
        .or_else(|| value_i64(existing_field(existing, "unit_id")))
        .unwrap_or(1)
        .clamp(1, 247);
    let profile = trimmed_str(field(body, "profile"))
        .or_else(|| trimmed_str(body.get("model")))
        .or_else(|| trimmed_str(existing_field(existing, "profile")))
        .unwrap_or_else(|| "auto".to_string());
    if !["auto", "deye_3ph_lv", "deye_3ph_hv"].contains(&profile.as_str()) {
        return Err(format!("Onbekend Deye-profiel {profile:?}."));
    }
    let ct_as_grid_meter = value_bool(field(body, "ct_as_grid_meter"))
        .or_else(|| value_bool(existing_field(existing, "ct_as_grid_meter")))
        .unwrap_or(false);
    let mut control_enabled = value_bool(field(body, "control_enabled"))
        .or_else(|| value_bool(existing_field(existing, "control_enabled")))
        .unwrap_or(false);
    let capacity = value_f64(field(body, "battery_capacity_kwh"))
        .or_else(|| value_f64(existing_field(existing, "battery_capacity_kwh")));
    let max_charge = value_f64(field(body, "battery_max_charge_w"))
        .or_else(|| value_f64(existing_field(existing, "battery_max_charge_w")));
    let max_discharge = value_f64(field(body, "battery_max_discharge_w"))
        .or_else(|| value_f64(existing_field(existing, "battery_max_discharge_w")));
    let min_soc = value_f64(field(body, "battery_min_soc_pct"))
        .or_else(|| value_f64(existing_field(existing, "battery_min_soc_pct")));
    let max_soc = value_f64(field(body, "battery_max_soc_pct"))
        .or_else(|| value_f64(existing_field(existing, "battery_max_soc_pct")));
    let reserve_soc = value_f64(field(body, "battery_reserve_soc_pct"))
        .or_else(|| value_f64(existing_field(existing, "battery_reserve_soc_pct")));
    if control_enabled {
        let complete = capacity.unwrap_or(0.0) > 0.0
            && max_charge.unwrap_or(0.0) > 0.0
            && max_discharge.unwrap_or(0.0) > 0.0
            && min_soc.is_some()
            && max_soc.is_some();
        if !complete {
            control_enabled = false;
            tracing::warn!(
                "Deye: control_enabled zonder volledige batterijspecificaties; SET_POWER wordt niet toegekend"
            );
        }
    }
    let watchdog_s = value_i64(field(body, "watchdog_s"))
        .or_else(|| value_i64(existing_field(existing, "watchdog_s")))
        .unwrap_or(120)
        .clamp(10, 18000);
    let mut options = existing.cloned().unwrap_or_default();
    options.insert("transport".into(), json!(transport));
    options.insert("host".into(), json!(host));
    options.insert("port".into(), json!(port));
    options.insert("unit_id".into(), json!(unit_id));
    options.insert("logger_serial".into(), json!(logger_serial));
    options.insert("profile".into(), json!(profile));
    options.insert("ct_as_grid_meter".into(), json!(ct_as_grid_meter));
    options.insert("control_enabled".into(), json!(control_enabled));
    options.insert("watchdog_s".into(), json!(watchdog_s));
    for (key, value) in [
        ("battery_capacity_kwh", capacity),
        ("battery_max_charge_w", max_charge),
        ("battery_max_discharge_w", max_discharge),
        ("battery_min_soc_pct", min_soc),
        ("battery_max_soc_pct", max_soc),
        ("battery_reserve_soc_pct", reserve_soc),
    ] {
        if let Some(value) = value {
            options.insert(key.into(), json!(value));
        }
    }
    if !options.contains_key("interval_s") {
        options.insert("interval_s".into(), json!(5.0));
    }
    if !options.contains_key("timeout_s") {
        options.insert("timeout_s".into(), json!(5.0));
    }
    Ok(options)
}

/// Verzamel de SG-Ready-relaisentiteiten uit bestaande opties, `entities` en
/// de losse wizardvelden `relay_1`/`relay_2` (met aliassen).
fn sg_ready_entities(
    body: &Value,
    existing: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut entities = Map::new();
    let mut merge = |source: Option<&Map<String, Value>>| {
        let Some(source) = source else { return };
        for (key, alias) in [
            ("relay_1", "sg_ready_relay_1"),
            ("relay_2", "sg_ready_relay_2"),
        ] {
            if let Some(value) = source.get(key).or_else(|| source.get(alias)) {
                if let Some(text) = value.as_str().map(str::trim).filter(|text| !text.is_empty()) {
                    entities.insert(key.to_string(), json!(text));
                }
            }
        }
    };
    merge(existing.and_then(|options| options.get("entities")).and_then(Value::as_object));
    merge(field(body, "entities").and_then(Value::as_object));
    for (key, alias) in [
        ("relay_1", "sg_ready_relay_1"),
        ("relay_2", "sg_ready_relay_2"),
    ] {
        if let Some(value) = field(body, key).or_else(|| field(body, alias)) {
            if let Some(text) = value.as_str() {
                let text = text.trim();
                if text.is_empty() {
                    entities.remove(key);
                } else {
                    entities.insert(key.to_string(), json!(text));
                }
            }
        }
    }
    entities
}

/// Bouw de adapter-opties voor SG-Ready uit de request-body, met bestaande
/// opties als fallback (bij bewerken). Een leeg token bij bewerken behoudt
/// het bestaande token.
fn sg_ready_options(
    body: &Value,
    existing: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    let url = trimmed_str(field(body, "url"))
        .or_else(|| trimmed_str(existing_field(existing, "url")))
        .ok_or_else(|| "Vul de Home Assistant-URL in.".to_string())?;
    let url = url.trim_end_matches('/').to_string();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("De Home Assistant-URL moet met http:// of https:// beginnen.".to_string());
    }
    let token = trimmed_str(field(body, "token"))
        .or_else(|| trimmed_str(existing_field(existing, "token")))
        .unwrap_or_default();
    if token.is_empty() {
        return Err("Vul het Home Assistant-token in.".to_string());
    }
    let entities = sg_ready_entities(body, existing);
    let has_relays = ["relay_1", "relay_2"]
        .iter()
        .all(|key| entities.get(*key).and_then(Value::as_str).is_some());
    if !has_relays {
        return Err("Vul beide SG-Ready-relaisentiteiten in (relay_1 en relay_2).".to_string());
    }
    let mut options = existing.cloned().unwrap_or_default();
    options.insert("url".into(), json!(url));
    options.insert("token".into(), json!(token));
    options.insert("entities".into(), Value::Object(entities));
    if let Some(services) = field(body, "services").and_then(Value::as_object) {
        options.insert("services".into(), Value::Object(services.clone()));
    } else if !options.contains_key("services") {
        options.insert("services".into(), json!({}));
    }
    if let Some(modes) = field(body, "mode_relays").and_then(Value::as_object) {
        options.insert("mode_relays".into(), Value::Object(modes.clone()));
    } else if !options.contains_key("mode_relays") {
        options.insert("mode_relays".into(), json!({}));
    }
    let timeout_s = value_f64(field(body, "timeout_s"))
        .or_else(|| existing_field(existing, "timeout_s").and_then(|v| value_f64(Some(v))))
        .unwrap_or(5.0)
        .max(0.5);
    options.insert("timeout_s".into(), json!(timeout_s));
    let verify_ssl = value_bool(field(body, "verify_ssl"))
        .or_else(|| existing_field(existing, "verify_ssl").and_then(|v| value_bool(Some(v))))
        .unwrap_or(true);
    options.insert("verify_ssl".into(), json!(verify_ssl));
    let device_id = trimmed_str(field(body, "device_id"))
        .or_else(|| trimmed_str(existing_field(existing, "device_id")))
        .unwrap_or_else(|| "sg_ready".to_string());
    options.insert("device_id".into(), json!(device_id));
    options.insert("integration".into(), json!("sg_ready"));
    Ok(options)
}

/// Lees een lijst registerpunten uit een JSON-array of JSON-tekst (de wizard
/// gebruikt tekstvelden). Leeg of afwezig betekent: geen punten.
fn modbus_points(
    body: &Value,
    existing: Option<&Map<String, Value>>,
    key: &str,
) -> Result<Vec<Value>, String> {
    let raw = field(body, key);
    let Some(raw) = raw else {
        return Ok(existing
            .and_then(|options| options.get(key))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default());
    };
    let value = match raw {
        Value::Array(items) => Value::Array(items.clone()),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(Vec::new());
            }
            serde_json::from_str::<Value>(text)
                .map_err(|error| format!("{key} is geen geldige JSON: {error}"))?
        }
        Value::Null => return Ok(Vec::new()),
        _ => return Err(format!("{key} moet een lijst of JSON-tekst zijn.")),
    };
    let Value::Array(items) = value else {
        return Err(format!("{key} moet een JSON-lijst zijn."));
    };
    Ok(items)
}

/// Bouw de adapter-opties voor de generieke Modbus-adapter uit de request-body.
fn modbus_options(
    body: &Value,
    existing: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    let host = trimmed_str(field(body, "host"))
        .or_else(|| trimmed_str(existing_field(existing, "host")))
        .ok_or_else(|| "Vul een IP-adres of host in.".to_string())?;
    let port = value_u16(field(body, "port"))
        .filter(|port| *port > 0)
        .or_else(|| {
            existing_field(existing, "port")
                .and_then(|value| value_u16(Some(value)))
                .filter(|port| *port > 0)
        })
        .unwrap_or(502);
    let unit_id = value_i64(field(body, "unit_id"))
        .or_else(|| value_i64(existing_field(existing, "unit_id")))
        .unwrap_or(1)
        .clamp(1, 247);
    let register_map = trimmed_str(field(body, "register_map"))
        .or_else(|| trimmed_str(existing_field(existing, "register_map")))
        .unwrap_or_else(|| "generic".to_string())
        .to_lowercase();
    if register_map != "generic" && register_map != "sunspec" {
        return Err("register_map moet 'generic' of 'sunspec' zijn.".to_string());
    }
    let mut options = existing.cloned().unwrap_or_default();
    options.insert("host".into(), json!(host));
    options.insert("port".into(), json!(port));
    options.insert("unit_id".into(), json!(unit_id));
    options.insert("register_map".into(), json!(register_map));

    let read_points = modbus_points(body, existing, "read_points")?;
    let write_points = modbus_points(body, existing, "write_points")?;
    if read_points.is_empty() {
        options.remove("read_points");
    } else {
        options.insert("read_points".into(), Value::Array(read_points));
    }
    if write_points.is_empty() {
        options.remove("write_points");
    } else {
        options.insert("write_points".into(), Value::Array(write_points));
    }
    for key in ["sunspec", "sunspec_points"] {
        if let Some(value) = field(body, key).filter(|value| value.is_object()) {
            options.insert(key.into(), value.clone());
        } else if let Some(value) = field(body, key) {
            if let Some(text) = value.as_str() {
                let text = text.trim();
                if !text.is_empty() {
                    let parsed: Value = serde_json::from_str(text)
                        .map_err(|error| format!("{key} is geen geldige JSON: {error}"))?;
                    options.insert(key.into(), parsed);
                }
            }
        }
    }
    for key in ["sunspec_power_address", "sunspec_soc_address"] {
        if let Some(value) = field(body, key) {
            options.insert(key.into(), value.clone());
        }
    }
    for key in ["register_type", "write_register_type"] {
        if let Some(value) = trimmed_str(field(body, key)) {
            options.insert(key.into(), json!(value.to_lowercase()));
        }
    }
    let has_read = options
        .get("read_points")
        .and_then(Value::as_array)
        .map(|items| !items.is_empty())
        .unwrap_or(false)
        || options
            .get("sunspec")
            .and_then(Value::as_object)
            .map(|items| !items.is_empty())
            .unwrap_or(false)
        || options
            .get("sunspec_points")
            .and_then(Value::as_array)
            .map(|items| !items.is_empty())
            .unwrap_or(false)
        || options.contains_key("sunspec_power_address")
        || options.contains_key("sunspec_soc_address");
    if !has_read {
        return Err(
            "Geen leesregisters geconfigureerd (vul read_points of sunspec in).".to_string(),
        );
    }
    let asset_kind = trimmed_str(field(body, "asset_kind"))
        .or_else(|| trimmed_str(existing_field(existing, "asset_kind")))
        .unwrap_or_else(|| "battery".to_string())
        .to_lowercase();
    if asset_kind != "battery" && asset_kind != "pv_inverter" && asset_kind != "grid_meter" {
        return Err("asset_kind moet 'battery', 'pv_inverter' of 'grid_meter' zijn.".to_string());
    }
    options.insert("asset_kind".into(), json!(asset_kind));
    for (key, default) in [
        ("interval_s", 5.0),
        ("timeout_s", 3.0),
        ("write_throttle_s", 30.0),
        ("write_hysteresis", 25.0),
    ] {
        let value = value_f64(field(body, key))
            .or_else(|| existing_field(existing, key).and_then(|value| value_f64(Some(value))))
            .unwrap_or(default);
        options.insert(key.into(), json!(value));
    }
    let max_writes = value_i64(field(body, "max_writes_per_hour"))
        .or_else(|| value_i64(existing_field(existing, "max_writes_per_hour")))
        .unwrap_or(120);
    options.insert("max_writes_per_hour".into(), json!(max_writes));
    for key in ["battery_capacity_kwh", "max_charge_w", "max_discharge_w"] {
        if let Some(value) = value_f64(field(body, key))
            .or_else(|| existing_field(existing, key).and_then(|value| value_f64(Some(value))))
        {
            options.insert(key.into(), json!(value));
        }
    }
    Ok(options)
}

/// Bouw de adapter-opties voor Zigbee2MQTT. Een afwezig wachtwoord bij
/// bewerken behoudt het bestaande geheim; een leeg veld in de body wist het.
fn zigbee_options(
    body: &Value,
    existing: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    let host = trimmed_str(field(body, "host"))
        .or_else(|| trimmed_str(existing_field(existing, "host")))
        .ok_or_else(|| "Vul de MQTT-host in.".to_string())?;
    let friendly_name = trimmed_str(field(body, "friendly_name"))
        .or_else(|| trimmed_str(existing_field(existing, "friendly_name")))
        .ok_or_else(|| "Vul de Zigbee2MQTT-naam in.".to_string())?;
    let port = value_u16(field(body, "port"))
        .filter(|port| *port > 0)
        .or_else(|| {
            existing_field(existing, "port")
                .and_then(|value| value_u16(Some(value)))
                .filter(|port| *port > 0)
        })
        .unwrap_or(1883);
    let mut options = existing.cloned().unwrap_or_default();
    options.insert("host".into(), json!(host));
    options.insert("port".into(), json!(port));
    options.insert("friendly_name".into(), json!(friendly_name));
    for key in ["username", "password"] {
        if let Some(value) = field(body, key) {
            let text = value.as_str().map(str::to_string).unwrap_or_default();
            options.insert(key.into(), json!(text));
        } else if !options.contains_key(key) {
            options.insert(key.into(), json!(""));
        }
    }
    let tls = value_bool(field(body, "tls"))
        .or_else(|| existing_field(existing, "tls").and_then(|value| value_bool(Some(value))))
        .unwrap_or(false);
    options.insert("tls".into(), json!(tls));
    let tls_insecure = value_bool(field(body, "tls_insecure"))
        .or_else(|| {
            existing_field(existing, "tls_insecure").and_then(|value| value_bool(Some(value)))
        })
        .unwrap_or(false);
    options.insert("tls_insecure".into(), json!(tls_insecure));
    let base_topic = trimmed_str(field(body, "base_topic"))
        .or_else(|| trimmed_str(existing_field(existing, "base_topic")))
        .unwrap_or_else(|| "zigbee2mqtt".to_string());
    let base_topic = base_topic.trim_end_matches('/').to_string();
    let base_topic = if base_topic.is_empty() {
        "zigbee2mqtt".to_string()
    } else {
        base_topic
    };
    options.insert("base_topic".into(), json!(base_topic));
    let role = trimmed_str(field(body, "role"))
        .or_else(|| trimmed_str(existing_field(existing, "role")))
        .unwrap_or_else(|| "plug".to_string())
        .to_lowercase();
    if !["plug", "switch", "meter"].contains(&role.as_str()) {
        return Err(format!(
            "Onbekende Zigbee2MQTT-rol {role:?}; kies plug, switch of meter."
        ));
    }
    options.insert("role".into(), json!(role));
    for (key, default) in [
        ("state_field", "state"),
        ("power_field", "power"),
        ("energy_field", "energy"),
        ("voltage_field", "voltage"),
        ("current_field", "current"),
    ] {
        let value = trimmed_str(field(body, key))
            .or_else(|| trimmed_str(existing_field(existing, key)))
            .unwrap_or_else(|| default.to_string());
        options.insert(key.into(), json!(value));
    }
    let stale_after_s = value_f64(field(body, "stale_after_s"))
        .or_else(|| {
            existing_field(existing, "stale_after_s").and_then(|value| value_f64(Some(value)))
        })
        .unwrap_or(300.0)
        .max(30.0);
    options.insert("stale_after_s".into(), json!(stale_after_s));
    if let Some(state_topic) = trimmed_str(field(body, "state_topic"))
        .or_else(|| trimmed_str(existing_field(existing, "state_topic")))
    {
        options.insert("state_topic".into(), json!(state_topic));
    }
    Ok(options)
}

/// Pas de Zigbee2MQTT-rol toe op de assets van de adapter (port van
/// `Zigbee2MqttPlugin.configure_config`): plug/switch schakelbaar, meter
/// alleen meten. De friendly name en veldnamen gaan mee naar `asset.options`.
fn zigbee_configure_assets(
    assets: &mut [AssetConfig],
    adapter_id: &str,
    options: &Map<String, Value>,
) {
    let role = options
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("plug")
        .to_lowercase();
    let pick = |key: &str, default: &str| -> String {
        options
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| default.to_string())
    };
    for asset in assets
        .iter_mut()
        .filter(|asset| asset.adapter == adapter_id)
    {
        let mut capabilities: Vec<Capability> = asset
            .capabilities
            .iter()
            .cloned()
            .filter(|capability| *capability != Capability::SetOnOff)
            .collect();
        for capability in [Capability::MeasurePower, Capability::MeasureEnergy] {
            if !capabilities.contains(&capability) {
                capabilities.push(capability);
            }
        }
        if role != "meter" {
            capabilities.push(Capability::SetOnOff);
        }
        asset.capabilities = capabilities;
        asset.kind = AssetKind::SmartPlug;
        let friendly = options
            .get("friendly_name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                asset
                    .options
                    .get("friendly_name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        asset
            .options
            .insert("friendly_name".into(), json!(friendly));
        for (key, default) in [
            ("state_field", "state"),
            ("power_field", "power"),
            ("energy_field", "energy"),
            ("voltage_field", "voltage"),
            ("current_field", "current"),
        ] {
            asset
                .options
                .insert(key.into(), json!(pick(key, default)));
        }
    }
}

/// Lees de HA-opties uit de request-body: `options` plus de top-level velden
/// die de wizard meestuurt. Een lege top-level `url`/`token` overschrijft de
/// waarden in `options` niet.
fn ha_incoming_options(body: &Value) -> Map<String, Value> {
    let mut options = body
        .get("options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in [
        "url",
        "token",
        "device_id",
        "asset_kind",
        "device_name",
        "manufacturer",
        "model",
        "entities",
        "services",
        "integration",
    ] {
        if let Some(value) = body.get(key).filter(|value| !value.is_null()) {
            if matches!(key, "url" | "token")
                && value
                    .as_str()
                    .map(|text| text.trim().is_empty())
                    .unwrap_or(true)
            {
                continue;
            }
            options.insert(key.to_string(), value.clone());
        }
    }
    options
}

fn ha_identifier_suffix(identifier: &str) -> String {
    let cleaned: String = identifier
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect();
    let start = cleaned.len().saturating_sub(8);
    let suffix = &cleaned[start..];
    if suffix.is_empty() {
        "device".to_string()
    } else {
        suffix.to_string()
    }
}

/// Bouw de adapteropties voor de HA-plugins (`weheat`/`homeassistant`).
fn ha_options(
    body: &Value,
    existing: Option<&Map<String, Value>>,
    plugin_id: &str,
) -> Result<Map<String, Value>, String> {
    let incoming = ha_incoming_options(body);
    let pick = |key: &str| -> Option<String> {
        incoming
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                existing
                    .and_then(|options| options.get(key))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
    };
    let url = pick("url").ok_or_else(|| "Vul de Home Assistant-URL in.".to_string())?;
    let url = ha_discovery::normalize_url(&url);
    let token = incoming
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            existing
                .and_then(|options| options.get("token"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    if token.is_empty() {
        return Err("Vul het Home Assistant-token in.".to_string());
    }
    let device_id = pick("device_id")
        .ok_or_else(|| "Kies eerst een Home Assistant-apparaat of integratie.".to_string())?;
    let mut options = existing.cloned().unwrap_or_default();
    for (key, value) in incoming {
        if matches!(key.as_str(), "url" | "token") {
            continue;
        }
        options.insert(key, value);
    }
    options.insert("url".into(), json!(url));
    options.insert("token".into(), json!(token));
    options.insert("device_id".into(), json!(device_id));
    if plugin_id == "weheat" {
        options.insert("integration".into(), json!("weheat"));
    }
    Ok(options)
}

/// Pas een gewijzigde HA-mapping toe op de enige asset van een
/// `homeassistant`-adapter (port van `HomeAssistantPlugin.configure_config`).
/// Bij meerdere assets blijft de mapping per asset leidend.
fn homeassistant_configure_assets(
    assets: &mut [AssetConfig],
    adapter_id: &str,
    options: &Map<String, Value>,
) {
    let entities = options
        .get("entities")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if entities.is_empty() {
        return;
    }
    let own: Vec<usize> = assets
        .iter()
        .enumerate()
        .filter(|(_, asset)| asset.adapter == adapter_id)
        .map(|(index, _)| index)
        .collect();
    if own.len() != 1 {
        return;
    }
    let asset = &mut assets[own[0]];
    let cleaned: Map<String, Value> = entities
        .iter()
        .filter_map(|(key, value)| value.as_str().map(|text| (key.clone(), json!(text))))
        .collect();
    asset.options.insert("entities".into(), Value::Object(cleaned));
    if let Some(services) = options.get("services") {
        asset.options.insert("services".into(), services.clone());
    }
    if asset.kind == AssetKind::SmartPlug {
        let has = |key: &str| {
            entities
                .get(key)
                .and_then(Value::as_str)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
        };
        let mut capabilities: Vec<Capability> = asset
            .capabilities
            .iter()
            .cloned()
            .filter(|capability| {
                !matches!(
                    capability,
                    Capability::MeasurePower | Capability::MeasureEnergy | Capability::SetOnOff
                )
            })
            .collect();
        if has("plug_power") {
            capabilities.push(Capability::MeasurePower);
        }
        if has("plug_energy") {
            capabilities.push(Capability::MeasureEnergy);
        }
        if has("plug_switch") {
            capabilities.push(Capability::SetOnOff);
        }
        asset.capabilities = capabilities;
    }
}

/// Sla de configuratie op, werk de runtime-state bij en herlaad de adapters
/// live. Geeft de waarschuwingen van de reload terug.
///
/// Net als Python `update_config` worden adapters alleen herbouwd wanneer de
/// adapter- of apparaatdefinities zelf zijn gewijzigd. Een taak opslaan of
/// verwijderen laat de lopende adapters (en hun status, zoals een simulator-
/// stekkerstand) dus ongemoeid.
pub(crate) fn needs_adapter_reload(old: &HemsConfig, new: &HemsConfig) -> bool {
    let old_adapters: Vec<(String, String, bool, String)> = old
        .adapters
        .iter()
        .map(|adapter| {
            (
                adapter.id.clone(),
                adapter.adapter_type.clone(),
                adapter.enabled,
                serde_json::to_string(&adapter.options).unwrap_or_default(),
            )
        })
        .collect();
    let new_adapters: Vec<(String, String, bool, String)> = new
        .adapters
        .iter()
        .map(|adapter| {
            (
                adapter.id.clone(),
                adapter.adapter_type.clone(),
                adapter.enabled,
                serde_json::to_string(&adapter.options).unwrap_or_default(),
            )
        })
        .collect();
    let old_assets: Vec<(String, String, String)> = old
        .assets
        .iter()
        .map(|asset| {
            (
                asset.id.clone(),
                asset.adapter.clone(),
                asset.kind.as_str().to_string(),
            )
        })
        .collect();
    let new_assets: Vec<(String, String, String)> = new
        .assets
        .iter()
        .map(|asset| {
            (
                asset.id.clone(),
                asset.adapter.clone(),
                asset.kind.as_str().to_string(),
            )
        })
        .collect();
    old_adapters != new_adapters || old_assets != new_assets
}

pub(crate) async fn persist_and_reload(
    state: &Arc<AppState>,
    new_config: HemsConfig,
) -> Result<Vec<String>, Response> {
    // Voorkom dat de wizard een configuratie opslaat die bij de volgende start
    // niet meer laadt. Eerst simulator-placeholders opruimen zodra er echte
    // apparaten bijkomen (zoals Python `strip_simulated_devices`), daarna de
    // volledige validatie uitvoeren.
    let new_config = config::strip_simulated_devices(new_config);
    if let Err(err) = new_config.validate() {
        return Err(json_error(StatusCode::UNPROCESSABLE_ENTITY, err.to_string()));
    }
    let old_config = state.core.read().await.config.clone();
    let reload_adapters = needs_adapter_reload(&old_config, &new_config);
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
    state
        .config_generation
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let warnings = if reload_adapters {
        crate::runtime::reload_adapters(state, &new_config).await
    } else {
        Vec::new()
    };
    for warning in &warnings {
        tracing::warn!("adapter-reload: {warning}");
    }
    // Strategie- of configuratiewijziging: laat de planner direct herberekenen
    // in plaats van te wachten op het volgende interval.
    state.planner_notify.notify_one();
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
    let mut options = match plugin_id {
        "homewizard_p1" => homewizard_options(body, None)?,
        "raedian" => raedian_options(body, None)?,
        "deye" => deye_options(body, None)?,
        "sg_ready" => sg_ready_options(body, None)?,
        "modbus" => modbus_options(body, None)?,
        "zigbee2mqtt" => zigbee_options(body, None)?,
        "weheat" => ha_options(body, None, "weheat")?,
        "homeassistant" => ha_options(body, None, "homeassistant")?,
        "ha_bridge" => ha_options(body, None, "ha_bridge")?,
        "ha_entity" => ha_options(body, None, "ha_entity")?,
        "simulator" => Map::new(),
        _ => return Err(format!("Plugin {plugin_id:?} ondersteunt geen setup.")),
    };
    let taken_adapters: HashSet<String> = config.adapters.iter().map(|a| a.id.clone()).collect();
    let adapter_id = if matches!(
        plugin_id,
        "weheat" | "homeassistant" | "ha_bridge" | "ha_entity"
    ) {
        let identifier = options
            .get("device_id")
            .and_then(Value::as_str)
            .unwrap_or("device");
        let prefix = plugin_id.split('_').next().unwrap_or(plugin_id);
        unique_id(
            &format!("{prefix}_{}", ha_identifier_suffix(identifier)),
            &taken_adapters,
        )
    } else {
        unique_id(plugin_id, &taken_adapters)
    };
    let enabled = body.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);

    let custom_names = body.get("asset_names").and_then(|v| v.as_object());
    let mut taken_assets: HashSet<String> = config.assets.iter().map(|a| a.id.clone()).collect();
    let phase = body.get("phase").and_then(|v| v.as_i64()).filter(|p| (1..=3).contains(p));
    let mut assets = plugin_setup::assets_for_plugin(plugin_id, &options);
    let mut asset_ids = Vec::new();
    let mut first_battery_id: Option<String> = None;
    for mut asset in assets.drain(..) {
        if plugin_id == "modbus" {
            match options
                .get("asset_kind")
                .and_then(Value::as_str)
                .unwrap_or("battery")
            {
                "pv_inverter" => {
                    asset.id = "pv_inverter".to_string();
                    asset.name = "Modbus-PV".to_string();
                    asset.kind = AssetKind::PvInverter;
                    asset.capabilities = vec![
                        Capability::MeasurePower,
                        Capability::MeasureEnergy,
                        Capability::Curtail,
                    ];
                    asset.limits.max_charge_w = None;
                    asset.limits.max_discharge_w = None;
                }
                "grid_meter" => {
                    asset.id = "grid_modbus".to_string();
                    asset.name = "Modbus-netmeter".to_string();
                    asset.kind = AssetKind::GridMeter;
                    asset.capabilities = vec![
                        Capability::MeasurePower,
                        Capability::MeasureEnergy,
                        Capability::MeasurePhases,
                    ];
                    asset.limits.phases = 3;
                    asset.limits.max_charge_w = None;
                    asset.limits.max_discharge_w = None;
                }
                _ => {
                    if let Some(value) = options
                        .get("battery_capacity_kwh")
                        .and_then(Value::as_f64)
                        .filter(|value| *value > 0.0)
                    {
                        asset.limits.capacity_kwh = Some(value);
                    }
                    if let Some(value) = options
                        .get("max_charge_w")
                        .and_then(Value::as_f64)
                        .filter(|value| *value > 0.0)
                    {
                        asset.limits.max_charge_w = Some(value);
                    }
                    if let Some(value) = options
                        .get("max_discharge_w")
                        .and_then(Value::as_f64)
                        .filter(|value| *value > 0.0)
                    {
                        asset.limits.max_discharge_w = Some(value);
                    }
                }
            }
        }
        if plugin_id == "deye" {
            match asset.kind {
                AssetKind::Battery => {
                    if let Some(value) = options
                        .get("battery_capacity_kwh")
                        .and_then(|v| v.as_f64())
                        .filter(|v| *v > 0.0)
                    {
                        asset.limits.capacity_kwh = Some(value);
                    }
                    if let Some(value) = options
                        .get("battery_max_charge_w")
                        .and_then(|v| v.as_f64())
                        .filter(|v| *v > 0.0)
                    {
                        asset.limits.max_charge_w = Some(value);
                    }
                    if let Some(value) = options
                        .get("battery_max_discharge_w")
                        .and_then(|v| v.as_f64())
                        .filter(|v| *v > 0.0)
                    {
                        asset.limits.max_discharge_w = Some(value);
                    }
                    if let Some(value) = options.get("battery_min_soc_pct").and_then(|v| v.as_f64()) {
                        asset.limits.min_soc_pct = value;
                    }
                    if let Some(value) = options.get("battery_max_soc_pct").and_then(|v| v.as_f64()) {
                        asset.limits.max_soc_pct = value;
                    }
                    let control_enabled = options
                        .get("control_enabled")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if control_enabled && !asset.capabilities.contains(&Capability::SetPower) {
                        asset.capabilities.push(Capability::SetPower);
                    }
                }
                AssetKind::PvInverter => {
                    if let Some(model) = options.get("profile").and_then(|v| v.as_str()) {
                        if model != "auto" {
                            asset.model = model.to_string();
                        }
                    }
                }
                _ => {}
            }
        }
        if plugin_id == "zigbee2mqtt" {
            if let Some(friendly) = options
                .get("friendly_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                asset.name = friendly.to_string();
            }
        }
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
        if plugin_id == "deye" && asset.kind == AssetKind::Battery && first_battery_id.is_none() {
            first_battery_id = Some(id.clone());
        }
        asset_ids.push(id);
        config.assets.push(asset);
    }
    if plugin_id == "zigbee2mqtt" {
        zigbee_configure_assets(&mut config.assets, &adapter_id, &options);
    }
    if plugin_id == "modbus" {
        let battery = config
            .assets
            .iter()
            .find(|asset| asset.adapter == adapter_id && asset.kind == AssetKind::Battery)
            .map(|asset| asset.id.clone());
        if let Some(battery_id) = battery {
            config.battery.enabled = true;
            config.battery.asset_id = battery_id;
            if let Some(value) = options
                .get("battery_capacity_kwh")
                .and_then(Value::as_f64)
                .filter(|value| *value > 0.0)
            {
                config.battery.capacity_kwh = value;
            }
            if let Some(value) = options
                .get("max_charge_w")
                .and_then(Value::as_f64)
                .filter(|value| *value > 0.0)
            {
                config.battery.max_charge_w = value;
            }
            if let Some(value) = options
                .get("max_discharge_w")
                .and_then(Value::as_f64)
                .filter(|value| *value > 0.0)
            {
                config.battery.max_discharge_w = value;
            }
        }
    }
    if plugin_id == "sg_ready" {
        if let Some(id) = asset_ids.first() {
            config.heat_pump.enabled = true;
            config.heat_pump.asset_id = id.clone();
        }
    }
    if plugin_id == "deye" {
        if let Some(battery_id) = first_battery_id {
            config.battery.enabled = true;
            config.battery.asset_id = battery_id;
        }
        if let Some(value) = options.get("battery_capacity_kwh").and_then(|v| v.as_f64()) {
            config.battery.capacity_kwh = value;
        }
        if let Some(value) = options.get("battery_max_charge_w").and_then(|v| v.as_f64()) {
            config.battery.max_charge_w = value;
        }
        if let Some(value) = options.get("battery_max_discharge_w").and_then(|v| v.as_f64()) {
            config.battery.max_discharge_w = value;
        }
        if let Some(value) = options.get("battery_min_soc_pct").and_then(|v| v.as_f64()) {
            config.battery.min_soc_pct = value;
        }
        if let Some(value) = options.get("battery_max_soc_pct").and_then(|v| v.as_f64()) {
            config.battery.max_soc_pct = value;
        }
        if let Some(value) = options.get("battery_reserve_soc_pct").and_then(|v| v.as_f64()) {
            config.battery.reserve_soc_pct = value;
        }
        let ct_as_grid_meter = options
            .get("ct_as_grid_meter")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if ct_as_grid_meter {
            let grid_id = unique_id("grid_deye", &taken_assets);
            taken_assets.insert(grid_id.clone());
            config.assets.push(AssetConfig {
                id: grid_id.clone(),
                name: "Deye CT netmeter".to_string(),
                kind: AssetKind::GridMeter,
                adapter: adapter_id.clone(),
                enabled: true,
                capabilities: vec![Capability::MeasurePower, Capability::MeasurePhases],
                limits: AssetLimits {
                    phases: 3,
                    max_current_a: Some(25.0),
                    voltage_v: 230.0,
                    ..Default::default()
                },
                priority: 50,
                options: Default::default(),
                brand: "Deye".to_string(),
                model: String::new(),
                phase: None,
            });
            asset_ids.push(grid_id);
        }
    }
    if matches!(
        plugin_id,
        "weheat" | "homeassistant" | "ha_bridge" | "ha_entity"
    ) {
        // De globale TLS-instelling van de HA-koppeling geldt voor alle
        // HA-plugins (Python deed dit alleen voor Weheat).
        options.insert(
            "verify_tls".into(),
            json!(config.home_assistant.verify_tls),
        );
    }
    if matches!(plugin_id, "weheat" | "ha_bridge") {
        if let Some(id) = asset_ids.first() {
            config.heat_pump.enabled = true;
            config.heat_pump.asset_id = id.clone();
        }
    }
    // Net als Python's migratie bij het laden: de globale HA-URL en het token
    // worden bij legacy-plugins overgenomen als die nog leeg zijn. Weheat
    // vult ze altijd (zoals Python's WeheatPlugin.configure_config).
    let update_global = plugin_id == "weheat"
        || config.home_assistant.url.trim().is_empty()
        || config.home_assistant.token.trim().is_empty();
    if matches!(plugin_id, "weheat" | "ha_bridge" | "ha_entity") && update_global {
        if let Some(url) = options
            .get("url")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            config.home_assistant.url = url.trim_end_matches('/').to_string();
        }
        if let Some(token) = options
            .get("token")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            config.home_assistant.token = token.to_string();
        }
    }
    if matches!(plugin_id, "homeassistant" | "ha_bridge" | "ha_entity") {
        // Net als Python's configure_config: bij een slimme stekker alleen de
        // capabilities die de gekozen mapping echt ondersteunt; entities en
        // services gaan mee naar de asset. Bij ha_bridge is dit een
        // warmtepomp, zodat de capabilities ongemoeid blijven.
        homeassistant_configure_assets(&mut config.assets, &adapter_id, &options);
    }
    if matches!(plugin_id, "homeassistant" | "ha_bridge") {
        // Python-bug: de universele HA-plugin zette `heat_pump.asset_id` niet,
        // waardoor een nieuw toegevoegde warmtepomp niet als primair gold. Voor
        // ha_bridge deed Python dit wel via configure_config.
        if let Some(id) = config
            .assets
            .iter()
            .find(|asset| asset.adapter == adapter_id && asset.kind == AssetKind::HeatPump)
            .map(|asset| asset.id.clone())
        {
            config.heat_pump.enabled = true;
            config.heat_pump.asset_id = id;
        }
    }
    config.adapters.push(AdapterConfig {
        id: adapter_id.clone(),
        adapter_type: if matches!(
            plugin_id,
            "weheat" | "homeassistant" | "ha_bridge" | "ha_entity"
        ) {
            "homeassistant".to_string()
        } else {
            plugin_id.to_string()
        },
        enabled,
        options,
    });
    // Net als Python `setup_complete`: schakel de bijbehorende globale
    // configuratie in zodra er een asset van dat type is aangemaakt.
    let has_battery = config
        .assets
        .iter()
        .any(|asset| asset.adapter == adapter_id && asset.kind == AssetKind::Battery);
    let has_ev = config
        .assets
        .iter()
        .any(|asset| asset.adapter == adapter_id && asset.kind == AssetKind::EvCharger);
    let has_heat_pump = config
        .assets
        .iter()
        .any(|asset| asset.adapter == adapter_id && asset.kind == AssetKind::HeatPump);
    if has_battery {
        config.battery.enabled = true;
    }
    if has_ev {
        config.ev.enabled = true;
        if let Some(phase) = phase {
            config.ev.phase = phase;
        }
    }
    if has_heat_pump {
        config.heat_pump.enabled = true;
    }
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

/// `GET /api/plugins` — alle plugin-manifesten met of ze momenteel actief zijn.
pub async fn plugins_all(State(state): State<Arc<AppState>>) -> Json<Value> {
    let enabled: HashSet<String> = {
        let core = state.core.read().await;
        core.config
            .adapters
            .iter()
            .filter(|adapter| adapter.enabled)
            .map(|adapter| adapter.adapter_type.clone())
            .collect()
    };
    let plugins: Vec<Value> = plugin_setup::plugin_manifests()
        .into_iter()
        .map(|mut manifest| {
            let active = manifest
                .get("id")
                .and_then(|value| value.as_str())
                .map(|id| enabled.contains(id))
                .unwrap_or(false);
            if let Some(object) = manifest.as_object_mut() {
                object.insert("enabled".into(), json!(active));
            }
            manifest
        })
        .collect();
    Json(json!({"plugins": plugins}))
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

/// Opties voor `POST /api/setup/preview`: de geneste `options` aangevuld met de
/// top-level velden uit de wizard-request. Python's `SetupPreviewRequest`
/// voegt beide samen voordat de plugin-preview wordt aangeroepen.
fn preview_options(body: &Value) -> Map<String, Value> {
    let mut options = body
        .get("options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in [
        "model",
        "transport",
        "host",
        "port",
        "unit_id",
        "device",
        "baudrate",
        "parity",
        "stopbits",
        "token",
        "api_version",
        "profile",
        "logger_serial",
        "timeout_s",
        "mid_meter",
    ] {
        if let Some(value) = body.get(key).filter(|value| !value.is_null()) {
            let empty_text = value
                .as_str()
                .map(|text| text.trim().is_empty())
                .unwrap_or(false);
            let zero_port = key == "port"
                && value.as_i64().map(|port| port <= 0).unwrap_or(false);
            if empty_text || zero_port {
                continue;
            }
            options.insert(key.to_string(), value.clone());
        }
    }
    options
}

pub async fn preview(Json(body): Json<Value>) -> Response {
    let plugin_id = trimmed_str(field(&body, "plugin_id")).unwrap_or_default();
    match plugin_id.as_str() {
        "raedian" => Json(raedian::preview(&preview_options(&body)).await).into_response(),
        "deye" => Json(deye::preview(&preview_options(&body)).await).into_response(),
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
        "modbus" => match modbus_options(&body, None) {
            Ok(options) => {
                let reads = options
                    .get("read_points")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0)
                    + options
                        .get("sunspec")
                        .and_then(Value::as_object)
                        .map(serde_json::Map::len)
                        .unwrap_or(0)
                    + options
                        .get("sunspec_points")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0);
                let writes = options
                    .get("write_points")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                Json(json!({
                    "ok": true,
                    "model": "modbus",
                    "message": format!(
                        "Modbus-configuratie geldig · {reads} leespunt(en), {writes} schrijfpunt(en)"
                    ),
                    "values": {"read_points": reads, "write_points": writes}
                }))
                .into_response()
            }
            Err(message) => Json(json!({"ok": false, "message": message})).into_response(),
        },
        "zigbee2mqtt" => Json(zigbee2mqtt::preview(&body).await).into_response(),
        "weheat" => {
            Json(ha_plugin::preview_weheat(&ha_incoming_options(&body)).await).into_response()
        }
        "homeassistant" => {
            Json(ha_plugin::preview(&ha_incoming_options(&body)).await).into_response()
        }
        "ha_bridge" => {
            Json(ha_plugin::preview_ha_bridge(&ha_incoming_options(&body)).await).into_response()
        }
        "ha_entity" => {
            Json(ha_plugin::preview_ha_entity(&ha_incoming_options(&body)).await).into_response()
        }
        "sg_ready" => {
            let url = trimmed_str(field(&body, "url")).unwrap_or_default();
            let token = trimmed_str(field(&body, "token")).unwrap_or_default();
            let mut relay_1 = trimmed_str(field(&body, "relay_1")).unwrap_or_default();
            let mut relay_2 = trimmed_str(field(&body, "relay_2")).unwrap_or_default();
            if let Some(entities) = field(&body, "entities").and_then(Value::as_object) {
                if relay_1.is_empty() {
                    relay_1 = trimmed_str(
                        entities
                            .get("relay_1")
                            .or_else(|| entities.get("sg_ready_relay_1")),
                    )
                    .unwrap_or_default();
                }
                if relay_2.is_empty() {
                    relay_2 = trimmed_str(
                        entities
                            .get("relay_2")
                            .or_else(|| entities.get("sg_ready_relay_2")),
                    )
                    .unwrap_or_default();
                }
            }
            if url.is_empty() {
                return Json(json!({
                    "ok": false,
                    "message": "Vul de Home Assistant-URL in."
                }))
                .into_response();
            }
            if token.is_empty() {
                return Json(json!({
                    "ok": false,
                    "message": "Vul het Home Assistant-token in."
                }))
                .into_response();
            }
            if relay_1.is_empty() || relay_2.is_empty() {
                return Json(json!({
                    "ok": false,
                    "message": "Vul beide SG-Ready-relaisentiteiten in (relay_1 en relay_2)."
                }))
                .into_response();
            }
            Json(json!({
                "ok": true,
                "mode": "mapped",
                "device_id": "sg_ready",
                "model": "SG-Ready",
                "message": format!(
                    "SG-Ready-relais ingesteld · {relay_1} en {relay_2} (stand 1..4)"
                ),
                "values": {"relay_1": relay_1, "relay_2": relay_2},
                "mapped": 2,
                "unmapped": [],
                "mapping": {"relay_1": relay_1, "relay_2": relay_2},
                "options": {
                    "url": url.trim_end_matches('/'),
                    "device_id": "sg_ready",
                    "integration": "sg_ready",
                    "entities": {"relay_1": relay_1, "relay_2": relay_2},
                    "services": {}
                }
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

/// Voorgestelde assets voor de reviewstap van de wizard. Voor Zigbee2MQTT
/// nemen ze de friendly name, rol en veldnamen over (zoals Python's
/// `default_assets(device)`), zodat de review de juiste apparaatnaam toont en
/// `asset_names` die naam niet terugzet naar de standaardnaam.
fn setup_assets_for(plugin_id: &str, body: &Value) -> Vec<AssetConfig> {
    if matches!(
        plugin_id,
        "weheat" | "homeassistant" | "ha_bridge" | "ha_entity"
    ) {
        return plugin_setup::assets_for_plugin(plugin_id, &ha_incoming_options(body));
    }
    let mut assets = plugin_setup::default_assets(plugin_id);
    if plugin_id == "zigbee2mqtt" {
        if let Ok(options) = zigbee_options(body, None) {
            if let Some(friendly) = options
                .get("friendly_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
            {
                for asset in &mut assets {
                    asset.name = friendly.clone();
                }
            }
            zigbee_configure_assets(&mut assets, "", &options);
        }
    }
    assets
}

pub async fn add_assets(Json(body): Json<Value>) -> Response {
    let plugin_id = trimmed_str(field(&body, "plugin_id")).unwrap_or_default();
    if plugin_setup::plugin_for(&plugin_id).is_none() {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Plugin {plugin_id:?} is niet geïmplementeerd."),
        );
    }
    let assets = setup_assets_for(&plugin_id, &body);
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
// POST setup/homeassistant/{adapter_id}/assets
// ---------------------------------------------------------------------------

/// Voeg een extra apparaat (asset) toe aan een bestaande Home
/// Assistant-adapter. De adapter leest de entitymapping uit de asset, dus
/// meerdere apparaten delen één HA-verbinding.
pub async fn add_homeassistant_asset(
    State(state): State<Arc<AppState>>,
    Path(adapter_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut new_config = {
        let core = state.core.read().await;
        core.config.clone()
    };
    let Some(adapter) = new_config
        .adapters
        .iter()
        .find(|adapter| adapter.id == adapter_id)
    else {
        return json_error(
            StatusCode::NOT_FOUND,
            "Home Assistant-adapter niet gevonden".to_string(),
        );
    };
    if adapter.adapter_type != "homeassistant" {
        return json_error(
            StatusCode::NOT_FOUND,
            "Home Assistant-adapter niet gevonden".to_string(),
        );
    }
    let entities = body
        .get("entities")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if entities.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Kies minimaal één entiteit".to_string(),
        );
    }
    let name =
        trimmed_str(field(&body, "name")).unwrap_or_else(|| "Home Assistant apparaat".to_string());
    let asset_kind =
        trimmed_str(field(&body, "asset_kind")).unwrap_or_else(|| "smart_plug".to_string());
    let services = body.get("services").cloned().unwrap_or_else(|| json!({}));
    let metadata: Map<String, Value> = serde_json::from_value(json!({
        "asset_kind": asset_kind,
        "device_name": name,
        "entities": entities,
        "services": services,
    }))
    .unwrap_or_default();
    let mut assets = plugin_setup::assets_for_plugin("homeassistant", &metadata);
    let Some(mut asset) = assets.pop() else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Kon geen Home Assistant-asset maken.".to_string(),
        );
    };
    let taken: HashSet<String> = new_config.assets.iter().map(|asset| asset.id.clone()).collect();
    let base_id = format!("ha_{}", new_config.assets.len() + 1);
    let id = unique_id(&base_id, &taken);
    asset.id = id.clone();
    asset.adapter = adapter_id.clone();
    if let Some(manufacturer) = trimmed_str(field(&body, "manufacturer")) {
        asset.brand = manufacturer;
    }
    if let Some(model) = trimmed_str(field(&body, "model")) {
        asset.model = model;
    }
    if let Some(phase) = body
        .get("phase")
        .and_then(Value::as_i64)
        .filter(|phase| (1..=3).contains(phase))
    {
        if matches!(
            asset.kind,
            AssetKind::EvCharger | AssetKind::HeatPump | AssetKind::SmartPlug
        ) {
            asset.phase = Some(phase);
        }
    }
    new_config.assets.push(asset);
    match persist_and_reload(&state, new_config).await {
        Ok(warnings) => Json(json!({
            "ok": true,
            "asset_id": id,
            "restart_required": false,
            "warnings": warnings,
        }))
        .into_response(),
        Err(response) => response,
    }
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
        "raedian" => match raedian_options(&body, Some(&adapter.options)) {
            Ok(options) => adapter.options = options,
            Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
        },
        "deye" => match deye_options(&body, Some(&adapter.options)) {
            Ok(options) => adapter.options = options,
            Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
        },
        "sg_ready" => match sg_ready_options(&body, Some(&adapter.options)) {
            Ok(options) => adapter.options = options,
            Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
        },
        "modbus" => match modbus_options(&body, Some(&adapter.options)) {
            Ok(options) => adapter.options = options,
            Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
        },
        "zigbee2mqtt" => match zigbee_options(&body, Some(&adapter.options)) {
            Ok(options) => adapter.options = options,
            Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
        },
        "homeassistant" | "weheat" => {
            let plugin_id = if adapter_type == "weheat" {
                "weheat"
            } else {
                "homeassistant"
            };
            match ha_options(&body, Some(&adapter.options), plugin_id) {
                Ok(options) => adapter.options = options,
                Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
            }
        }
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
    if adapter_type == "zigbee2mqtt" {
        let options = new_config
            .adapters
            .iter()
            .find(|adapter| adapter.id == adapter_id)
            .map(|adapter| adapter.options.clone())
            .unwrap_or_default();
        zigbee_configure_assets(&mut new_config.assets, &adapter_id, &options);
    }
    if adapter_type == "homeassistant" {
        let options = new_config
            .adapters
            .iter()
            .find(|adapter| adapter.id == adapter_id)
            .map(|adapter| adapter.options.clone())
            .unwrap_or_default();
        homeassistant_configure_assets(&mut new_config.assets, &adapter_id, &options);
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
    Json(crate::discovery::last_scan())
}

pub async fn discovery_scan(Json(body): Json<Value>) -> Json<Value> {
    let subnet = body
        .get("subnet")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Json(crate::discovery::scan(subnet).await)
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

#[derive(Deserialize)]
pub struct RegisterReadRequest {
    pub address: u16,
    #[serde(default = "default_register_count")]
    pub count: u16,
}

fn default_register_count() -> u16 {
    64
}

/// Port van `POST /api/diagnostics/{adapter_id}/registers`.
pub async fn diagnostics_registers(
    State(state): State<Arc<AppState>>,
    Path(adapter_id): Path<String>,
    Json(body): Json<RegisterReadRequest>,
) -> Response {
    if body.count < 1 || body.count > 125 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "registeraantal moet tussen 1 en 125 liggen",
        );
    }
    let adapters = state.adapters.read().await;
    if !adapters.has_adapter(&adapter_id) {
        return json_error(StatusCode::NOT_FOUND, "Adapter niet gevonden");
    }
    match adapters
        .read_register_block(&adapter_id, body.address, body.count)
        .await
    {
        Ok(values) => {
            let hex: Vec<String> = values
                .iter()
                .map(|value| format!("0x{value:04X}"))
                .collect();
            Json(json!({
                "adapter_id": adapter_id,
                "address": body.address,
                "count": values.len(),
                "registers": values,
                "hex": hex,
            }))
            .into_response()
        }
        Err(error) if error == REGISTER_READ_UNSUPPORTED => {
            json_error(StatusCode::BAD_REQUEST, error)
        }
        Err(error) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("Registers lezen mislukt: {error}"),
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

    #[test]
    fn raedian_options_validate_transport_and_host() {
        let options = raedian_options(
            &json!({"host": "192.168.1.80", "transport": "rtu_tcp", "port": 502, "unit_id": 3}),
            None,
        )
        .unwrap();
        assert_eq!(options["transport"], json!("rtu_tcp"));
        assert_eq!(options["host"], json!("192.168.1.80"));
        assert_eq!(options["unit_id"], json!(3));
        assert_eq!(options["mid_meter"], json!(true));
        // Seriële RS485-poort wordt (nog) niet ondersteund.
        assert!(raedian_options(&json!({"host": "x", "transport": "rs485"}), None).is_err());
        assert!(raedian_options(&json!({}), None).is_err());
    }

    #[test]
    fn deye_options_validate_solarman_and_control() {
        let options = deye_options(
            &json!({"host": "192.168.1.70", "transport": "solarman_v5", "logger_serial": 123456}),
            None,
        )
        .unwrap();
        assert_eq!(options["port"], json!(8899));
        assert_eq!(options["logger_serial"], json!(123456));
        assert_eq!(options["profile"], json!("auto"));
        assert_eq!(options["control_enabled"], json!(false));
        // Zonder logger-serie geen Solarman V5.
        assert!(deye_options(
            &json!({"host": "192.168.1.70", "transport": "solarman_v5"}),
            None
        )
        .is_err());
        let options = deye_options(
            &json!({"host": "192.168.1.70", "transport": "modbus_tcp", "profile": "deye_3ph_lv"}),
            None,
        )
        .unwrap();
        assert_eq!(options["port"], json!(502));
        assert_eq!(options["profile"], json!("deye_3ph_lv"));
        // Onbekend profiel wordt geweigerd.
        assert!(deye_options(
            &json!({"host": "192.168.1.70", "profile": "onbekend"}),
            None
        )
        .is_err());
    }

    #[test]
    fn attach_deye_updates_battery_config_and_ct_asset() {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        let body = json!({
            "plugin_id": "deye",
            "host": "192.168.1.70",
            "transport": "modbus_tcp",
            "profile": "auto",
            "control_enabled": true,
            "ct_as_grid_meter": true,
            "battery_capacity_kwh": 15.0,
            "battery_max_charge_w": 6000.0,
            "battery_max_discharge_w": 6000.0,
            "battery_min_soc_pct": 12.0,
            "battery_max_soc_pct": 98.0,
            "battery_reserve_soc_pct": 20.0
        });
        let (adapter_id, asset_ids) = attach_plugin(&mut config, "deye", &body).unwrap();
        assert_eq!(adapter_id, "deye");
        assert_eq!(asset_ids.len(), 3);
        let adapter = config.adapters.iter().find(|a| a.id == "deye").unwrap();
        assert_eq!(adapter.options["control_enabled"], json!(true));
        let battery = config.assets.iter().find(|a| a.id == "battery").unwrap();
        assert_eq!(battery.kind, AssetKind::Battery);
        assert!(battery.capabilities.contains(&Capability::SetPower));
        assert_eq!(battery.limits.capacity_kwh, Some(15.0));
        assert_eq!(battery.limits.min_soc_pct, 12.0);
        assert_eq!(config.battery.asset_id, "battery");
        assert_eq!(config.battery.max_charge_w, 6000.0);
        assert_eq!(config.battery.max_soc_pct, 98.0);
        let grid = config.assets.iter().find(|a| a.id == "grid_deye").unwrap();
        assert_eq!(grid.kind, AssetKind::GridMeter);
        assert_eq!(grid.adapter, "deye");
    }

    #[test]
    fn attach_raedian_creates_ev_asset() {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        let body = json!({"plugin_id": "raedian", "host": "192.168.1.80", "transport": "tcpip"});
        let (adapter_id, asset_ids) = attach_plugin(&mut config, "raedian", &body).unwrap();
        assert_eq!(adapter_id, "raedian");
        assert_eq!(asset_ids, vec!["ev_charger"]);
        let asset = config.assets.iter().find(|a| a.id == "ev_charger").unwrap();
        assert_eq!(asset.kind, AssetKind::EvCharger);
        assert_eq!(asset.adapter, "raedian");
        assert_eq!(config.adapters[0].adapter_type, "raedian");
    }

    #[test]
    fn adapter_reload_only_when_adapter_or_asset_definitions_change() {
        let mut base = HemsConfig::default();
        base.adapters = serde_json::from_value(json!([
            {"id": "sim", "type": "simulator", "enabled": true, "options": {"x": 1}}
        ]))
        .unwrap();
        base.assets = serde_json::from_value(json!([
            {"id": "plug", "name": "Stekker", "kind": "smart_plug", "adapter": "sim"}
        ]))
        .unwrap();

        // Alleen taken/features/planner wijzigen: adapters blijven lopen.
        let mut task_only = base.clone();
        task_only.features.tasks = !base.features.tasks;
        task_only.tasks.interval_s = 2.0;
        task_only.optimizer.interval_s = 300;
        assert!(!needs_adapter_reload(&base, &task_only));

        // Adapteroptie of -status wijzigt: wel herladen.
        let mut adapter_changed = base.clone();
        adapter_changed.adapters[0].options.insert("x".into(), json!(2));
        assert!(needs_adapter_reload(&base, &adapter_changed));
        let mut adapter_disabled = base.clone();
        adapter_disabled.adapters[0].enabled = false;
        assert!(needs_adapter_reload(&base, &adapter_disabled));

        // Apparaatdefinitie wijzigt: wel herladen.
        let mut asset_changed = base.clone();
        asset_changed.assets[0].kind = hems_core::domain::AssetKind::Baseload;
        assert!(needs_adapter_reload(&base, &asset_changed));
        let mut asset_added = base.clone();
        asset_added.assets.push(
            serde_json::from_value(json!({
                "id": "plug2", "name": "Stekker 2", "kind": "smart_plug", "adapter": "sim"
            }))
            .unwrap(),
        );
        assert!(needs_adapter_reload(&base, &asset_added));
    }

    #[test]
    fn attach_sg_ready_sets_relays_and_hp_primary() {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        let body = json!({
            "plugin_id": "sg_ready",
            "url": "http://homeassistant.local:8123/",
            "token": "GEHEIM",
            "relay_1": "switch.sg_ready_1",
            "relay_2": "switch.sg_ready_2"
        });
        let (adapter_id, asset_ids) = attach_plugin(&mut config, "sg_ready", &body).unwrap();
        assert_eq!(adapter_id, "sg_ready");
        assert_eq!(asset_ids, vec!["heat_pump"]);
        assert!(config.heat_pump.enabled);
        assert_eq!(config.heat_pump.asset_id, "heat_pump");
        let asset = config.assets.iter().find(|a| a.id == "heat_pump").unwrap();
        assert_eq!(asset.kind, AssetKind::HeatPump);
        assert!(asset.capabilities.contains(&Capability::SetOnOff));
        assert!(asset.capabilities.contains(&Capability::SgReady));
        assert!(asset.capabilities.contains(&Capability::ReadTemperature));
        let options = &config.adapters[0].options;
        assert_eq!(options["url"], json!("http://homeassistant.local:8123"));
        assert_eq!(options["token"], json!("GEHEIM"));
        assert_eq!(options["entities"]["relay_1"], json!("switch.sg_ready_1"));
        assert_eq!(options["entities"]["relay_2"], json!("switch.sg_ready_2"));
        assert_eq!(options["device_id"], json!("sg_ready"));

        // Beide relais zijn verplicht.
        let mut empty = HemsConfig::default();
        empty.adapters.clear();
        empty.assets.clear();
        assert!(attach_plugin(
            &mut empty,
            "sg_ready",
            &json!({"plugin_id": "sg_ready", "url": "http://ha:8123", "token": "T"})
        )
        .is_err());

        // Bewerken zonder token behoudt het bestaande token; zonder URL
        // (fallback) en met nieuwe relais werkt de bijwerking.
        let updated = sg_ready_options(
            &json!({"url": "http://ha2:8123/", "relay_1": "switch.a", "relay_2": "switch.b"}),
            Some(options),
        )
        .unwrap();
        assert_eq!(updated["token"], json!("GEHEIM"));
        assert_eq!(updated["url"], json!("http://ha2:8123"));
        assert_eq!(updated["entities"]["relay_1"], json!("switch.a"));
        assert!(sg_ready_options(&json!({"url": "ha:8123", "token": "T"}), None).is_err());
    }

    #[test]
    fn attach_modbus_battery_and_pv_with_register_points() {
        let read_points = json!([
            {"name": "battery_power", "address": 40084, "count": 2, "data_type": "int32", "scale": 1, "kind": "power"},
            {"name": "battery_soc", "address": 40090, "data_type": "uint16", "scale": 0.1, "kind": "soc"}
        ]);
        let write_points = json!([
            {"name": "battery_setpoint", "address": 40100, "data_type": "int16", "kind": "power"}
        ]);
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        let body = json!({
            "plugin_id": "modbus",
            "host": "10.0.0.5",
            "port": 1502,
            "unit_id": 2,
            "register_map": "generic",
            "read_points": read_points.to_string(),
            "write_points": write_points.to_string(),
            "asset_kind": "battery",
            "battery_capacity_kwh": 15.0,
            "max_charge_w": 6000.0,
            "max_discharge_w": 7000.0
        });
        let (adapter_id, asset_ids) = attach_plugin(&mut config, "modbus", &body).unwrap();
        assert_eq!(adapter_id, "modbus");
        assert_eq!(asset_ids, vec!["battery"]);
        assert_eq!(config.battery.asset_id, "battery");
        assert!(config.battery.enabled);
        assert_eq!(config.battery.capacity_kwh, 15.0);
        assert_eq!(config.battery.max_charge_w, 6000.0);
        assert_eq!(config.battery.max_discharge_w, 7000.0);
        let asset = &config.assets[0];
        assert_eq!(asset.kind, AssetKind::Battery);
        assert_eq!(asset.limits.capacity_kwh, Some(15.0));
        assert_eq!(asset.limits.max_charge_w, Some(6000.0));
        let options = &config.adapters[0].options;
        assert_eq!(options["host"], json!("10.0.0.5"));
        assert_eq!(options["port"], json!(1502));
        assert_eq!(options["unit_id"], json!(2));
        assert_eq!(options["read_points"].as_array().unwrap().len(), 2);
        assert_eq!(options["write_points"].as_array().unwrap().len(), 1);
        assert_eq!(options["asset_kind"], json!("battery"));
        assert_eq!(options["write_throttle_s"], json!(30.0));
        assert_eq!(options["write_hysteresis"], json!(25.0));
        assert_eq!(options["max_writes_per_hour"], json!(120));

        // Bewerken zonder punten behoudt de bestaande punten.
        let updated = modbus_options(
            &json!({"host": "10.0.0.6", "asset_kind": "pv_inverter"}),
            Some(options),
        )
        .unwrap();
        assert_eq!(updated["host"], json!("10.0.0.6"));
        assert_eq!(updated["read_points"].as_array().unwrap().len(), 2);
        assert_eq!(updated["write_points"].as_array().unwrap().len(), 1);
        assert_eq!(updated["asset_kind"], json!("pv_inverter"));

        // PV-variant: eigen asset-id, kind en capabilities.
        let mut pv_config = HemsConfig::default();
        pv_config.adapters.clear();
        pv_config.assets.clear();
        let pv_body = json!({
            "plugin_id": "modbus",
            "host": "10.0.0.7",
            "read_points": [{"name": "pv_power", "address": 0, "count": 2, "data_type": "int32", "kind": "power"}],
            "write_points": [{"name": "curtail", "address": 10, "data_type": "uint16", "kind": "curtail"}],
            "asset_kind": "pv_inverter"
        });
        let (_, pv_assets) = attach_plugin(&mut pv_config, "modbus", &pv_body).unwrap();
        assert_eq!(pv_assets, vec!["pv_inverter"]);
        let pv = &pv_config.assets[0];
        assert_eq!(pv.kind, AssetKind::PvInverter);
        assert!(pv.capabilities.contains(&Capability::Curtail));
        assert!(!pv.capabilities.contains(&Capability::SetPower));

        // Zonder leesregisters geen setup.
        let mut empty = HemsConfig::default();
        empty.adapters.clear();
        empty.assets.clear();
        assert!(attach_plugin(
            &mut empty,
            "modbus",
            &json!({"host": "10.0.0.8", "asset_kind": "battery"})
        )
        .is_err());
        assert!(modbus_options(
            &json!({"host": "10.0.0.8", "read_points": "geen json"}),
            None
        )
        .is_err());
    }

    #[test]
    fn attach_zigbee2mqtt_applies_roles_and_options() {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        let body = json!({
            "plugin_id": "zigbee2mqtt",
            "host": "core-mosquitto",
            "friendly_name": "wasmachine_plug",
            "base_topic": "zigbee2mqtt/",
            "role": "plug",
            "tls": false
        });
        let (adapter_id, asset_ids) = attach_plugin(&mut config, "zigbee2mqtt", &body).unwrap();
        assert_eq!(adapter_id, "zigbee2mqtt");
        assert_eq!(asset_ids, vec!["plug"]);
        let adapter = &config.adapters[0];
        assert_eq!(adapter.options["host"], json!("core-mosquitto"));
        assert_eq!(adapter.options["port"], json!(1883));
        assert_eq!(adapter.options["base_topic"], json!("zigbee2mqtt"));
        assert_eq!(adapter.options["friendly_name"], json!("wasmachine_plug"));
        assert_eq!(adapter.options["role"], json!("plug"));
        assert_eq!(adapter.options["state_field"], json!("state"));
        assert_eq!(adapter.options["power_field"], json!("power"));
        assert_eq!(adapter.options["energy_field"], json!("energy"));
        assert_eq!(adapter.options["tls"], json!(false));
        assert_eq!(adapter.options["stale_after_s"], json!(300.0));
        let plug = config.assets.iter().find(|asset| asset.id == "plug").unwrap();
        assert_eq!(plug.name, "wasmachine_plug");
        assert_eq!(plug.kind, AssetKind::SmartPlug);
        assert_eq!(plug.adapter, "zigbee2mqtt");
        assert!(plug.capabilities.contains(&Capability::MeasurePower));
        assert!(plug.capabilities.contains(&Capability::MeasureEnergy));
        assert!(plug.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(plug.options["friendly_name"], json!("wasmachine_plug"));
        assert_eq!(plug.options["state_field"], json!("state"));
        assert_eq!(plug.options["power_field"], json!("power"));
        assert_eq!(plug.options["energy_field"], json!("energy"));
        assert_eq!(plug.limits.phases, 1);
        assert_eq!(plug.brand, "Zigbee2MQTT");

        // Tweede apparaat als energiemeter: alleen meten, eigen veldnamen.
        let meter_body = json!({
            "plugin_id": "zigbee2mqtt",
            "host": "core-mosquitto",
            "friendly_name": "meter_keuken",
            "role": "meter",
            "state_field": "switch",
            "power_field": "watt",
            "energy_field": "kwh"
        });
        let (meter_adapter, meter_assets) =
            attach_plugin(&mut config, "zigbee2mqtt", &meter_body).unwrap();
        assert_ne!(meter_adapter, "zigbee2mqtt");
        let meter = config
            .assets
            .iter()
            .find(|asset| asset.id == meter_assets[0])
            .unwrap();
        assert_eq!(meter.name, "meter_keuken");
        assert_eq!(meter.kind, AssetKind::SmartPlug);
        assert!(meter.capabilities.contains(&Capability::MeasurePower));
        assert!(meter.capabilities.contains(&Capability::MeasureEnergy));
        assert!(!meter.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(meter.options["state_field"], json!("switch"));
        assert_eq!(meter.options["power_field"], json!("watt"));
        assert_eq!(meter.options["energy_field"], json!("kwh"));

        // Rol wijzigen via dezelfde configuratie-update als edit_device:
        // van meter naar plug maakt het apparaat weer schakelbaar.
        let mut options = config
            .adapters
            .iter()
            .find(|adapter| adapter.id == meter_adapter)
            .unwrap()
            .options
            .clone();
        options.insert("role".into(), json!("plug"));
        zigbee_configure_assets(&mut config.assets, &meter_adapter, &options);
        let meter = config
            .assets
            .iter()
            .find(|asset| asset.id == meter_assets[0])
            .unwrap();
        assert!(meter.capabilities.contains(&Capability::SetOnOff));

        // Validatie: host en friendly name zijn verplicht; rol moet bekend zijn.
        let mut empty = HemsConfig::default();
        empty.adapters.clear();
        empty.assets.clear();
        assert!(attach_plugin(&mut empty, "zigbee2mqtt", &json!({"friendly_name": "x"})).is_err());
        assert!(attach_plugin(&mut empty, "zigbee2mqtt", &json!({"host": "core-mosquitto"})).is_err());
        assert!(zigbee_options(
            &json!({"host": "core-mosquitto", "friendly_name": "x", "role": "onbekend"}),
            None
        )
        .is_err());

        // Bewerken zonder wachtwoord behoudt het bestaande geheim; een leeg
        // wachtwoord in de body wist het.
        let existing = Map::from_iter([
            ("host".to_string(), json!("oud")),
            ("friendly_name".to_string(), json!("plug")),
            ("password".to_string(), json!("geheim")),
        ]);
        let options = zigbee_options(
            &json!({"host": "nieuw", "friendly_name": "plug"}),
            Some(&existing),
        )
        .unwrap();
        assert_eq!(options["host"], json!("nieuw"));
        assert_eq!(options["password"], json!("geheim"));
        let options = zigbee_options(
            &json!({"host": "nieuw", "friendly_name": "plug", "password": ""}),
            Some(&existing),
        )
        .unwrap();
        assert_eq!(options["password"], json!(""));
        // Een kortere stale_after_s dan 30 seconden wordt op 30 gezet.
        let options = zigbee_options(
            &json!({"host": "h", "friendly_name": "f", "stale_after_s": 5}),
            None,
        )
        .unwrap();
        assert_eq!(options["stale_after_s"], json!(30.0));
    }

    #[test]
    fn proposed_zigbee_assets_follow_friendly_name_and_role() {
        let body = json!({
            "plugin_id": "zigbee2mqtt",
            "host": "core-mosquitto",
            "options": {
                "friendly_name": "wasmachine_plug",
                "role": "plug",
                "state_field": "state"
            }
        });
        let assets = setup_assets_for("zigbee2mqtt", &body);
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].id, "plug");
        assert_eq!(assets[0].name, "wasmachine_plug");
        assert!(assets[0].capabilities.contains(&Capability::SetOnOff));
        assert_eq!(assets[0].options["friendly_name"], json!("wasmachine_plug"));

        let meter = setup_assets_for(
            "zigbee2mqtt",
            &json!({
                "plugin_id": "zigbee2mqtt",
                "host": "core-mosquitto",
                "options": {"friendly_name": "meter_keuken", "role": "meter"}
            }),
        );
        assert_eq!(meter[0].name, "meter_keuken");
        assert!(!meter[0].capabilities.contains(&Capability::SetOnOff));

        // Zonder (volledige) gegevens blijft de standaardasset staan.
        let defaults = setup_assets_for("zigbee2mqtt", &json!({"plugin_id": "zigbee2mqtt"}));
        assert_eq!(defaults[0].name, "Zigbee2MQTT stekker");
        assert!(defaults[0].capabilities.contains(&Capability::SetOnOff));
    }

    #[test]
    fn attach_weheat_creates_homeassistant_adapter_and_primary_heat_pump() {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        let body = json!({
            "plugin_id": "weheat",
            "options": {
                "url": "http://ha.local:8123/",
                "token": "tok-weheat",
                "device_id": "weheat:dev1",
                "integration": "weheat",
                "device_name": "Warmtepomp",
                "manufacturer": "Weheat",
                "model": "Blackbird",
                "entities": {"hp_power_in": "sensor.weheat_power", "hp_cop": "sensor.weheat_cop"},
                "services": {}
            }
        });
        let (adapter_id, asset_ids) = attach_plugin(&mut config, "weheat", &body).unwrap();
        assert_eq!(adapter_id, "weheat_heatdev1");
        assert_eq!(asset_ids, vec!["heat_pump"]);
        let adapter = config.adapters.iter().find(|a| a.id == adapter_id).unwrap();
        assert_eq!(adapter.adapter_type, "homeassistant");
        assert_eq!(adapter.options["url"], json!("http://ha.local:8123"));
        assert_eq!(adapter.options["token"], json!("tok-weheat"));
        assert_eq!(adapter.options["device_id"], json!("weheat:dev1"));
        assert_eq!(adapter.options["integration"], json!("weheat"));
        assert_eq!(adapter.options["device_name"], json!("Warmtepomp"));
        assert_eq!(adapter.options["verify_tls"], json!(true));
        assert_eq!(config.home_assistant.url, "http://ha.local:8123");
        assert_eq!(config.home_assistant.token, "tok-weheat");
        let pump = config.assets.iter().find(|a| a.id == "heat_pump").unwrap();
        assert_eq!(pump.name, "Warmtepomp");
        assert_eq!(pump.kind, AssetKind::HeatPump);
        assert_eq!(pump.brand, "Weheat");
        assert_eq!(pump.model, "Blackbird");
        assert!(pump.capabilities.contains(&Capability::MeasurePower));
        assert!(pump.capabilities.contains(&Capability::ReadTemperature));
        assert!(!pump.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(
            pump.options["entities"]["hp_power_in"],
            json!("sensor.weheat_power")
        );
        assert_eq!(config.heat_pump.asset_id, "heat_pump");
        assert!(config.heat_pump.enabled);
    }

    #[test]
    fn attach_homeassistant_plug_and_heat_pump() {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        config.home_assistant.verify_tls = false;
        let plug_body = json!({
            "plugin_id": "homeassistant",
            "options": {
                "url": "http://ha.local:8123",
                "token": "tok-ha",
                "device_id": "shelly:plug1",
                "asset_kind": "smart_plug",
                "device_name": "Wasmachine plug",
                "manufacturer": "Shelly",
                "model": "Plus Plug S",
                "entities": {
                    "plug_power": "sensor.shelly_power",
                    "plug_energy": "sensor.shelly_energy",
                    "plug_switch": "switch.shelly_relay"
                },
                "services": {"plug_turn_on": {"domain": "switch", "service": "turn_on", "entity_id": "switch.shelly_relay"}}
            }
        });
        let (plug_adapter, plug_assets) =
            attach_plugin(&mut config, "homeassistant", &plug_body).unwrap();
        assert_eq!(plug_adapter, "homeassistant_llyplug1");
        assert_eq!(plug_assets, vec!["ha_1"]);
        let adapter = config.adapters.iter().find(|a| a.id == plug_adapter).unwrap();
        assert_eq!(adapter.adapter_type, "homeassistant");
        assert_eq!(adapter.options["verify_tls"], json!(false));
        let plug = config.assets.iter().find(|a| a.id == "ha_1").unwrap();
        assert_eq!(plug.name, "Wasmachine plug");
        assert_eq!(plug.kind, AssetKind::SmartPlug);
        assert_eq!(plug.brand, "Home Assistant");
        assert!(plug.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(plug.options["entities"]["plug_power"], json!("sensor.shelly_power"));
        assert_eq!(
            plug.options["services"]["plug_turn_on"]["entity_id"],
            json!("switch.shelly_relay")
        );

        // Warmtepomp via de universele HA-plugin wordt primair (Python-bug:
        // daar bleef heat_pump.asset_id op de oude/simulator staan).
        let hp_body = json!({
            "plugin_id": "homeassistant",
            "options": {
                "url": "http://ha.local:8123",
                "token": "tok-ha",
                "device_id": "weheat:wp1",
                "asset_kind": "heat_pump",
                "device_name": "HA warmtepomp",
                "entities": {"hp_power_in": "sensor.weheat_power", "hp_cop": "sensor.weheat_cop"}
            }
        });
        let (hp_adapter, hp_assets) =
            attach_plugin(&mut config, "homeassistant", &hp_body).unwrap();
        assert!(hp_adapter.starts_with("homeassistant_"));
        assert_eq!(hp_assets, vec!["ha_1_2"]);
        let pump = config.assets.iter().find(|a| a.id == "ha_1_2").unwrap();
        assert_eq!(pump.kind, AssetKind::HeatPump);
        assert_eq!(pump.name, "HA warmtepomp");
        assert!(pump.capabilities.contains(&Capability::ReadTemperature));
        assert!(!pump.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(config.heat_pump.asset_id, "ha_1_2");
        assert!(config.heat_pump.enabled);
        // De bestaande primaire instelling van een eerdere adapter blijft
        // staan als een HA-apparaat geen warmtepomp is.
        assert_eq!(config.assets.iter().filter(|a| a.kind == AssetKind::HeatPump).count(), 1);

        // Slimme stekker met alleen een vermogensmeting: net als Python's
        // configure_config verdwijnen set_on_off en measure_energy.
        let power_only = json!({
            "plugin_id": "homeassistant",
            "options": {
                "url": "http://ha.local:8123",
                "token": "tok-ha",
                "device_id": "shelly:power_only",
                "asset_kind": "smart_plug",
                "device_name": "Alleen vermogen",
                "entities": {"plug_power": "sensor.only_power", "plug_energy": "", "plug_switch": ""},
                "services": {}
            }
        });
        let (only_adapter, only_assets) =
            attach_plugin(&mut config, "homeassistant", &power_only).unwrap();
        assert!(only_adapter.starts_with("homeassistant_"));
        let only = config
            .assets
            .iter()
            .find(|asset| asset.id == only_assets[0])
            .unwrap();
        assert_eq!(only.kind, AssetKind::SmartPlug);
        assert_eq!(only.capabilities, vec![Capability::MeasurePower]);
        assert_eq!(config.heat_pump.asset_id, "ha_1_2");

        // Validatie.
        let mut empty = HemsConfig::default();
        empty.adapters.clear();
        empty.assets.clear();
        assert!(attach_plugin(
            &mut empty,
            "weheat",
            &json!({"options": {"token": "t", "device_id": "weheat:dev1"}})
        )
        .is_err());
        assert!(attach_plugin(
            &mut empty,
            "weheat",
            &json!({"options": {"url": "http://ha:8123", "device_id": "weheat:dev1"}})
        )
        .is_err());
        assert!(ha_options(
            &json!({"options": {"url": "http://ha:8123", "token": "t"}}),
            None,
            "weheat"
        )
        .is_err());
        assert_eq!(ha_identifier_suffix("weheat:dev1"), "heatdev1");
        assert_eq!(ha_identifier_suffix("shelly:plug1"), "llyplug1");
        assert_eq!(ha_identifier_suffix(""), "device");
    }

    #[test]
    fn homeassistant_edit_updates_mapping_and_capabilities() {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        let body = json!({
            "plugin_id": "homeassistant",
            "options": {
                "url": "http://ha.local:8123",
                "token": "tok-ha",
                "device_id": "shelly:plug1",
                "asset_kind": "smart_plug",
                "device_name": "Wasmachine plug",
                "entities": {
                    "plug_power": "sensor.shelly_power",
                    "plug_energy": "sensor.shelly_energy",
                    "plug_switch": "switch.shelly_relay"
                },
                "services": {"plug_turn_on": {"domain": "switch", "service": "turn_on", "entity_id": "switch.shelly_relay"}}
            }
        });
        let (adapter_id, asset_ids) =
            attach_plugin(&mut config, "homeassistant", &body).unwrap();
        let asset_id = asset_ids[0].clone();
        let existing = config
            .adapters
            .iter()
            .find(|a| a.id == adapter_id)
            .unwrap()
            .options
            .clone();

        // Bewerken zonder token behoudt het bestaande token; de nieuwe mapping
        // heeft geen schakelaar en geen energie meer.
        let edit = json!({
            "plugin_id": "homeassistant",
            "options": {
                "url": "http://ha.local:8123/",
                "device_id": "shelly:plug1",
                "asset_kind": "smart_plug",
                "device_name": "Wasmachine plug",
                "entities": {"plug_power": "sensor.shelly_power"},
                "services": {}
            }
        });
        let options = ha_options(&edit, Some(&existing), "homeassistant").unwrap();
        assert_eq!(options["token"], json!("tok-ha"));
        assert_eq!(options["url"], json!("http://ha.local:8123"));
        assert_eq!(options["entities"]["plug_power"], json!("sensor.shelly_power"));
        assert!(options["entities"].get("plug_switch").is_none());
        homeassistant_configure_assets(&mut config.assets, &adapter_id, &options);
        let asset = config.assets.iter().find(|a| a.id == asset_id).unwrap();
        assert_eq!(asset.options["entities"], json!({"plug_power": "sensor.shelly_power"}));
        assert_eq!(asset.options["services"], json!({}));
        assert!(asset.capabilities.contains(&Capability::MeasurePower));
        assert!(!asset.capabilities.contains(&Capability::MeasureEnergy));
        assert!(!asset.capabilities.contains(&Capability::SetOnOff));

        // Bij meerdere assets wordt de mapping niet overschreven.
        let mut two = vec![asset.clone(), asset.clone()];
        let before = serde_json::to_string(&two).unwrap();
        homeassistant_configure_assets(&mut two, &adapter_id, &options);
        assert_eq!(serde_json::to_string(&two).unwrap(), before);

        // Lege mapping laat de asset ongemoeid.
        let mut single = vec![asset.clone()];
        let before = serde_json::to_string(&single).unwrap();
        homeassistant_configure_assets(
            &mut single,
            &adapter_id,
            &json!({"entities": {}}).as_object().unwrap().clone(),
        );
        assert_eq!(serde_json::to_string(&single).unwrap(), before);

        // Wizard-review: assets volgen apparaatnaam en rol.
        let proposed = setup_assets_for(
            "weheat",
            &json!({"options": {"device_name": "Warmtepomp", "entities": {"hp_cop": "sensor.cop"}}}),
        );
        assert_eq!(proposed[0].name, "Warmtepomp");
        assert_eq!(proposed[0].kind, AssetKind::HeatPump);
        let proposed = setup_assets_for(
            "homeassistant",
            &json!({"options": {"asset_kind": "grid_meter", "device_name": "P1", "entities": {"power": "sensor.p"}}}),
        );
        assert_eq!(proposed[0].name, "P1");
        assert_eq!(proposed[0].kind, AssetKind::GridMeter);
    }

    #[test]
    fn attach_legacy_ha_plugins_uses_universal_adapter() {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        let bridge_body = json!({
            "plugin_id": "ha_bridge",
            "asset_names": {"heat_pump": "Warmtepomp"},
            "options": {
                "url": "http://ha.local:8123/",
                "token": "tok-bridge",
                "device_id": "weheat:wp1",
                "integration": "weheat",
                "device_name": "Warmtepomp",
                "manufacturer": "Weheat",
                "model": "Blackbird",
                "entities": {"hp_power_in": "sensor.weheat_power", "hp_cop": "sensor.weheat_cop"},
                "services": {}
            }
        });
        let (bridge_adapter, bridge_assets) =
            attach_plugin(&mut config, "ha_bridge", &bridge_body).unwrap();
        assert_eq!(bridge_adapter, "ha_eheatwp1");
        assert_eq!(bridge_assets, vec!["heat_pump"]);
        let adapter = config
            .adapters
            .iter()
            .find(|a| a.id == bridge_adapter)
            .unwrap();
        assert_eq!(adapter.adapter_type, "homeassistant");
        assert_eq!(adapter.options["url"], json!("http://ha.local:8123"));
        assert_eq!(adapter.options["token"], json!("tok-bridge"));
        assert_eq!(adapter.options["integration"], json!("weheat"));
        assert_eq!(adapter.options["verify_tls"], json!(true));
        assert_eq!(config.home_assistant.url, "http://ha.local:8123");
        assert_eq!(config.home_assistant.token, "tok-bridge");
        let pump = config
            .assets
            .iter()
            .find(|a| a.id == "heat_pump")
            .unwrap();
        assert_eq!(pump.name, "Warmtepomp");
        assert_eq!(pump.kind, AssetKind::HeatPump);
        assert_eq!(pump.brand, "Weheat");
        assert_eq!(pump.model, "Blackbird");
        assert_eq!(
            pump.capabilities,
            vec![
                Capability::MeasurePower,
                Capability::MeasureEnergy,
                Capability::ReadTemperature
            ]
        );
        assert_eq!(
            pump.options["entities"]["hp_power_in"],
            json!("sensor.weheat_power")
        );
        assert_eq!(config.heat_pump.asset_id, "heat_pump");
        assert!(config.heat_pump.enabled);

        // ha_entity: legacy stekkerplugin → universele adapter + stekkerasset.
        let entity_body = json!({
            "plugin_id": "ha_entity",
            "asset_names": {"plug": "Wasmachine"},
            "options": {
                "url": "http://ha.local:8123",
                "token": "tok-bridge",
                "device_id": "shelly:plug1",
                "integration": "shelly",
                "device_name": "Wasmachine plug",
                "manufacturer": "Shelly",
                "model": "Plus Plug S",
                "entities": {
                    "plug_power": "sensor.shelly_power",
                    "plug_energy": "sensor.shelly_energy",
                    "plug_switch": "switch.shelly_relay"
                },
                "services": {
                    "plug_turn_on": {"domain": "switch", "service": "turn_on", "entity_id": "switch.shelly_relay"},
                    "plug_turn_off": {"domain": "switch", "service": "turn_off", "entity_id": "switch.shelly_relay"}
                }
            }
        });
        let (entity_adapter, entity_assets) =
            attach_plugin(&mut config, "ha_entity", &entity_body).unwrap();
        assert_eq!(entity_adapter, "ha_llyplug1");
        assert_eq!(entity_assets, vec!["plug"]);
        let adapter = config
            .adapters
            .iter()
            .find(|a| a.id == entity_adapter)
            .unwrap();
        assert_eq!(adapter.adapter_type, "homeassistant");
        assert_eq!(
            adapter.options["entities"]["plug_switch"],
            json!("switch.shelly_relay")
        );
        let plug = config.assets.iter().find(|a| a.id == "plug").unwrap();
        assert_eq!(plug.name, "Wasmachine");
        assert_eq!(plug.kind, AssetKind::SmartPlug);
        assert_eq!(plug.brand, "Shelly");
        assert_eq!(plug.model, "Plus Plug S");
        assert_eq!(plug.limits.max_current_a, Some(16.0));
        assert!(plug.capabilities.contains(&Capability::SetOnOff));
        assert_eq!(
            plug.options["services"]["plug_turn_on"]["entity_id"],
            json!("switch.shelly_relay")
        );

        // Alleen vermogen: capabilities worden teruggebracht (zoals Python's
        // configure_config).
        let power_only = json!({
            "plugin_id": "ha_entity",
            "options": {
                "url": "http://ha.local:8123",
                "token": "tok-bridge",
                "device_id": "shelly:only",
                "device_name": "Alleen vermogen",
                "entities": {"plug_power": "sensor.only_power"},
                "services": {}
            }
        });
        let (_, only_assets) = attach_plugin(&mut config, "ha_entity", &power_only).unwrap();
        let only = config
            .assets
            .iter()
            .find(|a| a.id == only_assets[0])
            .unwrap();
        assert_eq!(only.capabilities, vec![Capability::MeasurePower]);
        assert_eq!(config.home_assistant.url, "http://ha.local:8123");
        assert_eq!(config.home_assistant.token, "tok-bridge");

        // Wizard-review: voorgestelde assets volgen de metadata.
        let proposed = setup_assets_for(
            "ha_bridge",
            &json!({"options": {"device_name": "Warmtepomp", "manufacturer": "Weheat", "entities": {"hp_cop": "sensor.cop"}}}),
        );
        assert_eq!(proposed[0].name, "Warmtepomp");
        assert_eq!(proposed[0].brand, "Weheat");
        assert_eq!(proposed[0].kind, AssetKind::HeatPump);
        let proposed = setup_assets_for(
            "ha_entity",
            &json!({"options": {"device_name": "Wasmachine", "manufacturer": "Shelly", "entities": {"plug_power": "sensor.p"}}}),
        );
        assert_eq!(proposed[0].name, "Wasmachine");
        assert_eq!(proposed[0].kind, AssetKind::SmartPlug);

        // Validatie: url, token en apparaatkeuze zijn verplicht.
        let mut empty = HemsConfig::default();
        empty.adapters.clear();
        empty.assets.clear();
        assert!(attach_plugin(
            &mut empty,
            "ha_bridge",
            &json!({"options": {"token": "t", "device_id": "weheat:wp1"}})
        )
        .is_err());
        assert!(attach_plugin(
            &mut empty,
            "ha_entity",
            &json!({"options": {"url": "http://ha:8123", "device_id": "shelly:plug1"}})
        )
        .is_err());
    }
}
