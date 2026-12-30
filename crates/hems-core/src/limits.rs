//! Effectieve netlimiet en meetkwaliteit.
//!
//! Rust-port van `hems/core/limits.py` en `hems/core/measurements.py`.

use crate::config::HemsConfig;
use crate::domain::{MeasurementQuality, MeterReading};
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

/// Per-fase netlimiet van de aansluiting, minus de veiligheidsmarge.
pub fn effective_grid_limit_a(config: &HemsConfig) -> f64 {
    (config.grid.fuse_a - config.grid.safety_margin_a).max(1.0)
}

pub fn effective_grid_limit_w(config: &HemsConfig) -> f64 {
    effective_grid_limit_a(config) * config.grid.phases.max(1) as f64 * config.grid.voltage_v.max(1.0)
}

/// Planningslimiet per fase (standaard fuse_a - 1 A buffer).
pub fn planning_limit_a(config: &HemsConfig) -> f64 {
    let fuse = config.grid.fuse_a.max(1.0);
    match config.grid.plan_limit_a {
        Some(configured) => (fuse.min(configured)).max(1.0),
        None => (fuse - 1.0).max(1.0),
    }
}

pub fn planning_limit_w(config: &HemsConfig) -> f64 {
    planning_limit_a(config) * config.grid.phases.max(1) as f64 * config.grid.voltage_v.max(1.0)
}

pub fn measurement_age_s(timestamp: Option<DateTime<Utc>>, now: Option<DateTime<Utc>>) -> Option<f64> {
    let timestamp = timestamp?;
    let current = now.unwrap_or_else(Utc::now);
    Some(((current - timestamp).num_milliseconds() as f64 / 1000.0).max(0.0))
}

pub fn is_stale(
    timestamp: Option<DateTime<Utc>>,
    quality: MeasurementQuality,
    now: Option<DateTime<Utc>>,
    max_age_s: f64,
) -> bool {
    if matches!(quality, MeasurementQuality::Stale | MeasurementQuality::Unknown) {
        return true;
    }
    let age = measurement_age_s(timestamp, now);
    age.map(|age| age > max_age_s.max(0.0)).unwrap_or(true)
}

/// Compacte gezondheidsinformatie voor status/API en de data-health-gate.
pub fn meter_health(meter: Option<&MeterReading>, now: Option<DateTime<Utc>>) -> Map<String, Value> {
    let Some(meter) = meter else {
        return json!({
            "available": false,
            "quality": "unknown",
            "received_age_s": null,
            "source_age_s": null,
            "sequence": 0,
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
    };
    let current = now.unwrap_or_else(Utc::now);
    let received = meter.received_ts.or(Some(meter.ts));
    let source = meter.source_ts.or(Some(meter.ts));
    json!({
        "available": true,
        "quality": format!("{:?}", meter.quality).to_lowercase(),
        "received_age_s": crate::domain::round_to(measurement_age_s(received, Some(current)).unwrap_or(0.0), 2),
        "source_age_s": crate::domain::round_to(measurement_age_s(source, Some(current)).unwrap_or(0.0), 2),
        "sequence": meter.sequence,
        "source": meter.source.clone(),
        "ts": received.map(|t| t.to_rfc3339()).unwrap_or_default(),
    })
    .as_object()
    .cloned()
    .unwrap_or_default()
}