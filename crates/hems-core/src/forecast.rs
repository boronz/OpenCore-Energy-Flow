//! Optionele PV-, temperatuur- en weerforecast (Open-Meteo).
//!
//! Rust-port van `hems/core/forecast.py`. De service is geïsoleerd van de
//! planner en veiligheidslus: zonder forecast of bij een providerfout valt de
//! planner terug op bestaande metingen/profielen. Een geslaagde reeks wordt
//! gecachet en na een fout blijft een verse reeks tot `stale_after_s` bruikbaar.

use crate::config::{ForecastConfig, HemsConfig};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Instant;

pub const DEFAULT_BASE_URL: &str = "https://api.open-meteo.com/v1";

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ForecastError(pub String);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForecastPoint {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub pv_w: f64,
    pub temperature_c: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForecastSeries {
    pub points: Vec<ForecastPoint>,
    pub source: String,
    pub fetched_at: DateTime<Utc>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default = "default_true")]
    pub pv_available: bool,
}

fn default_true() -> bool {
    true
}

fn interpolate_optional(first: Option<f64>, second: Option<f64>, fraction: f64) -> Option<f64> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first + (second - first) * fraction),
        (Some(first), None) => Some(first),
        (None, Some(second)) => Some(second),
        (None, None) => None,
    }
}

impl ForecastSeries {
    /// Interpoleer PV en temperatuur lineair tussen de uurpunten.
    pub fn at(&self, moment: DateTime<Utc>) -> (f64, Option<f64>) {
        if self.points.is_empty() {
            return (0.0, None);
        }
        if self.points.len() == 1 {
            let point = &self.points[0];
            if point.start <= moment && moment <= point.end {
                return (point.pv_w.max(0.0), point.temperature_c);
            }
            return (0.0, None);
        }
        if moment < self.points[0].start {
            return (0.0, self.points[0].temperature_c);
        }
        let last = self.points.last().unwrap();
        if moment > last.end {
            return (0.0, last.temperature_c);
        }
        if moment >= last.start {
            return (last.pv_w.max(0.0), last.temperature_c);
        }
        for pair in self.points.windows(2) {
            let current = &pair[0];
            let following = &pair[1];
            if current.start <= moment && moment <= following.start {
                let span = (following.start - current.start).num_milliseconds() as f64;
                let fraction = if span <= 0.0 {
                    0.0
                } else {
                    (moment - current.start).num_milliseconds() as f64 / span
                };
                let pv = current.pv_w + (following.pv_w - current.pv_w) * fraction;
                let temp = interpolate_optional(
                    current.temperature_c,
                    following.temperature_c,
                    fraction,
                );
                return (pv.max(0.0), temp);
            }
        }
        (0.0, None)
    }

    pub fn pv_at(&self, moment: DateTime<Utc>) -> f64 {
        self.at(moment).0
    }

    pub fn temperature_at(&self, moment: DateTime<Utc>) -> Option<f64> {
        self.at(moment).1
    }
}

fn finite(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    if number.is_finite() {
        Some(number)
    } else {
        None
    }
}

/// Eenvoudig PV-model op global tilted irradiance (W/m²).
pub fn pv_from_gti(config: &ForecastConfig, gti: f64, temperature_c: Option<f64>) -> f64 {
    if !config.use_pv || config.pv_kwp <= 0.0 || gti <= 0.0 {
        return 0.0;
    }
    let ambient = temperature_c.unwrap_or(20.0);
    let cell_temp = ambient + 0.03 * gti;
    let temperature_factor =
        1.0 + (config.temperature_coefficient_pct_per_c / 100.0) * (cell_temp - 25.0);
    let pv_w = config.pv_kwp
        * gti
        * (1.0 - config.system_loss_pct / 100.0).max(0.0)
        * temperature_factor.clamp(0.5, 1.2);
    pv_w.max(0.0)
}

/// Parse een Open-Meteo-antwoord naar een forecastreeks.
pub fn parse_open_meteo_payload(
    payload: &Value,
    config: &ForecastConfig,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    fetched_at: DateTime<Utc>,
) -> Result<ForecastSeries, ForecastError> {
    let Some(hourly) = payload.get("hourly").and_then(Value::as_object) else {
        return Err(ForecastError("Open-Meteo-antwoord mist uurwaarden".into()));
    };
    let Some(times) = hourly.get("time").and_then(Value::as_array) else {
        return Err(ForecastError("Open-Meteo-antwoord mist tijdstippen".into()));
    };
    if times.is_empty() {
        return Err(ForecastError("Open-Meteo-antwoord mist tijdstippen".into()));
    }
    let temperatures = match hourly.get("temperature_2m").and_then(Value::as_array) {
        Some(values) if values.len() == times.len() => Some(values),
        _ => return Err(ForecastError("Open-Meteo-antwoord mist temperatuur".into())),
    };
    let irradiances = hourly
        .get("global_tilted_irradiance")
        .and_then(Value::as_array)
        .filter(|values| values.len() == times.len());
    let mut warnings = Vec::new();
    if config.use_pv && config.pv_kwp > 0.0 && irradiances.is_none() {
        warnings.push("Open-Meteo leverde geen GTI; PV-forecast is nul.".to_string());
    }
    let mut points = Vec::new();
    for (index, raw_time) in times.iter().enumerate() {
        let Some(timestamp) = finite(raw_time).map(|value| value as i64) else {
            continue;
        };
        let Some(point_start) = DateTime::from_timestamp(timestamp, 0) else {
            continue;
        };
        let point_end = point_start + Duration::hours(1);
        if point_end < start || point_start > end {
            continue;
        }
        let temperature = temperatures.and_then(|values| values.get(index)).and_then(finite);
        let gti = irradiances
            .and_then(|values| values.get(index))
            .and_then(finite)
            .unwrap_or(0.0)
            .max(0.0);
        let pv_w = pv_from_gti(config, gti, temperature);
        points.push(ForecastPoint {
            start: point_start,
            end: point_end,
            pv_w,
            temperature_c: temperature,
        });
    }
    if points.is_empty() {
        return Err(ForecastError(
            "Open-Meteo leverde geen bruikbare uren".into(),
        ));
    }
    points.sort_by_key(|point| point.start);
    Ok(ForecastSeries {
        points,
        source: "open_meteo".to_string(),
        fetched_at,
        warnings,
        pv_available: config.use_pv && config.pv_kwp > 0.0 && irradiances.is_some(),
    })
}

fn normalize_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

/// Home Assistant-credentials uit de gedeelde configuratie of oude adapters.
fn ha_credentials(config: &HemsConfig) -> Option<(String, String, bool)> {
    let shared = &config.home_assistant;
    if !shared.url.trim().is_empty() && !shared.token.trim().is_empty() {
        return Some((
            shared.url.trim().to_string(),
            shared.token.trim().to_string(),
            shared.verify_tls,
        ));
    }
    for adapter in &config.adapters {
        if !adapter.enabled {
            continue;
        }
        if !matches!(adapter.adapter_type.as_str(), "ha_bridge" | "weheat" | "homeassistant") {
            continue;
        }
        let url = adapter
            .options
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let token = adapter
            .options
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if url.is_empty() || token.is_empty() {
            continue;
        }
        let verify = adapter
            .options
            .get("verify_tls")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        return Some((url.to_string(), token.to_string(), verify));
    }
    None
}

pub struct ForecastService {
    series: Option<ForecastSeries>,
    fetched_monotonic: Option<Instant>,
    last_attempt: Option<Instant>,
    last_error: String,
    warnings: Vec<String>,
    location: Option<(f64, f64)>,
    location_checked: bool,
    quality_samples: u64,
    quality_abs_error: f64,
    quality_bias: f64,
    fingerprint: String,
    stale_after_limit: f64,
}

impl Default for ForecastService {
    fn default() -> Self {
        Self::new()
    }
}

impl ForecastService {
    pub fn new() -> Self {
        Self {
            series: None,
            fetched_monotonic: None,
            last_attempt: None,
            last_error: String::new(),
            warnings: Vec::new(),
            location: None,
            location_checked: false,
            quality_samples: 0,
            quality_abs_error: 0.0,
            quality_bias: 0.0,
            fingerprint: String::new(),
            stale_after_limit: 3600.0,
        }
    }

    pub fn reset(&mut self) {
        self.series = None;
        self.fetched_monotonic = None;
        self.last_attempt = None;
        self.last_error.clear();
        self.warnings.clear();
        self.location = None;
        self.location_checked = false;
        self.quality_samples = 0;
        self.quality_abs_error = 0.0;
        self.quality_bias = 0.0;
        self.stale_after_limit = 3600.0;
    }

    pub fn enabled(config: &HemsConfig) -> bool {
        config.forecast.enabled
            && (config.forecast.use_pv || config.forecast.use_temperature)
    }

    pub fn record_actual(&mut self, predicted_w: f64, actual_w: f64) {
        let error = predicted_w - actual_w;
        self.quality_samples += 1;
        self.quality_abs_error += error.abs();
        self.quality_bias += error;
    }

    pub fn current(&self) -> Option<&ForecastSeries> {
        self.series.as_ref()
    }

    fn fingerprint(config: &HemsConfig) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}",
            config.forecast.enabled,
            config.forecast.use_pv,
            config.forecast.use_temperature,
            config.forecast.pv_kwp,
            config.forecast.provider,
            serde_json::to_string(&config.site).unwrap_or_default()
        )
    }

    async fn resolve_location(&mut self, config: &HemsConfig) -> Option<(f64, f64)> {
        if let Some(location) = self.location {
            return Some(location);
        }
        if let (Some(latitude), Some(longitude)) = (config.site.latitude, config.site.longitude) {
            if (-90.0..=90.0).contains(&latitude) && (-180.0..=180.0).contains(&longitude) {
                self.location = Some((latitude, longitude));
                return self.location;
            }
        }
        if self.location_checked || !config.forecast.use_home_assistant_location {
            return None;
        }
        self.location_checked = true;
        let Some((url, token, verify)) = ha_credentials(config) else {
            return None;
        };
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .danger_accept_invalid_certs(!verify)
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                self.last_error = format!("locatie via Home Assistant mislukt: {err}");
                return None;
            }
        };
        let endpoint = format!("{}/api/config", normalize_url(&url));
        let payload = match client
            .get(&endpoint)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => response.json::<Value>().await.ok(),
            Ok(_) => None,
            Err(err) => {
                self.last_error = format!("locatie via Home Assistant mislukt: {err}");
                return None;
            }
        };
        let payload = payload?;
        let latitude = payload.get("latitude").and_then(Value::as_f64)?;
        let longitude = payload.get("longitude").and_then(Value::as_f64)?;
        if !(-90.0..=90.0).contains(&latitude) || !(-180.0..=180.0).contains(&longitude) {
            return None;
        }
        self.location = Some((latitude, longitude));
        self.location
    }

    fn stale_series(&mut self, warning: Option<&str>) -> Option<ForecastSeries> {
        let Some(series) = self.series.as_mut() else {
            return None;
        };
        let Some(fetched) = self.fetched_monotonic else {
            return None;
        };
        let age = fetched.elapsed().as_secs_f64();
        if age > self.stale_after_limit {
            return None;
        }
        if let Some(warning) = warning {
            if !series.warnings.iter().any(|item| item == warning) {
                series.warnings.push(warning.to_string());
            }
        }
        self.series.clone()
    }

    /// Haal een forecast op met cache, throttling en veilige fallback.
    pub async fn get(
        &mut self,
        config: &HemsConfig,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Option<ForecastSeries> {
        let fingerprint = Self::fingerprint(config);
        if fingerprint != self.fingerprint {
            self.reset();
            self.fingerprint = fingerprint;
        }
        if !Self::enabled(config) {
            return None;
        }
        self.stale_after_limit = config.forecast.stale_after_s.max(60) as f64;
        let now = Instant::now();
        if let (Some(series), Some(fetched)) = (&self.series, self.fetched_monotonic) {
            if fetched.elapsed().as_secs_f64() < config.forecast.refresh_interval_s.max(60) as f64 {
                return Some(series.clone());
            }
        }
        if let Some(last_attempt) = self.last_attempt {
            if last_attempt.elapsed().as_secs_f64() < 60.0 {
                return self.stale_series(None);
            }
        }
        let Some((latitude, longitude)) = self.resolve_location(config).await else {
            self.last_error = "geen locatie voor forecast".to_string();
            return self.stale_series(None);
        };
        self.last_attempt = Some(now);
        let fetched_at = Utc::now();
        let result = self
            .fetch_open_meteo(config, latitude, longitude, start, end, fetched_at)
            .await;
        match result {
            Ok(series) => {
                self.series = Some(series.clone());
                self.fetched_monotonic = Some(now);
                self.last_error.clear();
                self.warnings = series.warnings.clone();
                Some(series)
            }
            Err(err) => {
                self.last_error = err.to_string();
                self.warnings = vec![self.last_error.clone()];
                self.stale_series(Some(&self.last_error.clone()))
            }
        }
    }

    async fn fetch_open_meteo(
        &self,
        config: &HemsConfig,
        latitude: f64,
        longitude: f64,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        fetched_at: DateTime<Utc>,
    ) -> Result<ForecastSeries, ForecastError> {
        if !(-90.0..=90.0).contains(&latitude) || !(-180.0..=180.0).contains(&longitude) {
            return Err(ForecastError("ongeldige locatie voor Open-Meteo".into()));
        }
        let forecast = &config.forecast;
        let mut requested = vec!["temperature_2m".to_string()];
        if forecast.use_pv && forecast.pv_kwp > 0.0 {
            requested.push("global_tilted_irradiance".to_string());
        }
        let mut params: Vec<(String, String)> = vec![
            ("latitude".into(), format!("{:.5}", latitude)),
            ("longitude".into(), format!("{:.5}", longitude)),
            ("hourly".into(), requested.join(",")),
            ("timezone".into(), "UTC".into()),
            ("timeformat".into(), "unixtime".into()),
            ("forecast_days".into(), "3".into()),
        ];
        if requested.iter().any(|item| item == "global_tilted_irradiance") {
            params.push(("tilt".into(), format!("{:.1}", forecast.pv_tilt_deg)));
            params.push(("azimuth".into(), format!("{:.1}", forecast.pv_azimuth_deg)));
        }
        let base = std::env::var("HEMS_OPEN_METEO_BASE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let url = format!("{}/forecast", base.trim_end_matches('/'));
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs_f64(
                (forecast.timeout_s + 1.0).max(1.0),
            ))
            .user_agent("OpenCore-Energy-Flow/1.0")
            .build()
            .map_err(|err| ForecastError(format!("Open-Meteo client: {err}")))?;
        let response = client
            .get(&url)
            .query(&params)
            .send()
            .await
            .map_err(|err| ForecastError(format!("Open-Meteo niet bereikbaar: {err}")))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|err| ForecastError(format!("Open-Meteo-antwoord lezen mislukt: {err}")))?;
        if !status.is_success() {
            return Err(ForecastError(format!("Open-Meteo gaf HTTP {status}")));
        }
        let payload: Value = serde_json::from_str(&text)
            .map_err(|_| ForecastError("Open-Meteo gaf geen geldige JSON".into()))?;
        if !payload.is_object() {
            return Err(ForecastError("Open-Meteo gaf een onverwacht antwoord".into()));
        }
        parse_open_meteo_payload(&payload, forecast, start, end, fetched_at)
    }

    pub fn status(&self, config: &HemsConfig) -> Value {
        let age = self.fetched_monotonic.map(|fetched| fetched.elapsed().as_secs_f64());
        let stale_after = config.forecast.stale_after_s.max(60) as f64;
        let available = self.series.is_some() && age.map(|age| age <= stale_after).unwrap_or(false);
        json!({
            "enabled": Self::enabled(config),
            "available": available,
            "source": self.series.as_ref().map(|series| series.source.clone()).unwrap_or_else(|| config.forecast.provider.clone()),
            "fetched_at": self.series.as_ref().map(|series| series.fetched_at.to_rfc3339()),
            "age_s": age,
            "point_count": self.series.as_ref().map(|series| series.points.len()).unwrap_or(0),
            "location": self.location.map(|(latitude, longitude)| json!({"latitude": latitude, "longitude": longitude})),
            "error": self.last_error,
            "warnings": self.warnings,
            "quality": {
                "samples": self.quality_samples,
                "mae_w": if self.quality_samples > 0 { Some(self.quality_abs_error / self.quality_samples as f64) } else { None },
                "bias_w": if self.quality_samples > 0 { Some(self.quality_bias / self.quality_samples as f64) } else { None },
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ForecastConfig {
        ForecastConfig {
            enabled: true,
            provider: "open_meteo".into(),
            use_home_assistant_location: true,
            pv_kwp: 4.0,
            pv_tilt_deg: 35.0,
            pv_azimuth_deg: 180.0,
            system_loss_pct: 14.0,
            temperature_coefficient_pct_per_c: -0.4,
            refresh_interval_s: 900,
            stale_after_s: 3600,
            timeout_s: 8.0,
            use_pv: true,
            use_temperature: true,
        }
    }

    fn series() -> ForecastSeries {
        let start = DateTime::parse_from_rfc3339("2027-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        ForecastSeries {
            points: vec![
                ForecastPoint {
                    start,
                    end: start + Duration::hours(1),
                    pv_w: 0.0,
                    temperature_c: Some(10.0),
                },
                ForecastPoint {
                    start: start + Duration::hours(1),
                    end: start + Duration::hours(2),
                    pv_w: 1000.0,
                    temperature_c: Some(20.0),
                },
            ],
            source: "open_meteo".into(),
            fetched_at: start,
            warnings: vec![],
            pv_available: true,
        }
    }

    #[test]
    fn interpolation_matches_python_semantics() {
        let series = series();
        let start = series.points[0].start;
        assert_eq!(
            series.at(start + Duration::minutes(30)),
            (500.0, Some(15.0))
        );
        assert_eq!(series.at(start - Duration::hours(2)), (0.0, Some(10.0)));
        assert_eq!(
            series.at(start + Duration::hours(2) + Duration::minutes(1)),
            (0.0, Some(20.0))
        );
        assert_eq!(
            series.at(start + Duration::hours(1) + Duration::minutes(30)),
            (1000.0, Some(20.0))
        );
    }

    #[test]
    fn pv_model_matches_reference_formula() {
        let cfg = config();
        let expected = 4.0 * 800.0 * 0.86 * (1.0 + (-0.004) * (20.0 + 0.03 * 800.0 - 25.0));
        let value = pv_from_gti(&cfg, 800.0, Some(20.0));
        assert!((value - expected).abs() < 1e-6, "{value} != {expected}");
        assert_eq!(pv_from_gti(&cfg, 0.0, Some(20.0)), 0.0);
        let mut no_pv = cfg.clone();
        no_pv.use_pv = false;
        assert_eq!(pv_from_gti(&no_pv, 800.0, Some(20.0)), 0.0);
    }

    #[test]
    fn parse_payload_computes_points_and_handles_missing_gti() {
        let start = DateTime::parse_from_rfc3339("2027-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let base = start.timestamp();
        let payload = json!({
            "hourly": {
                "time": [base, base + 3600],
                "temperature_2m": [20.0, 15.0],
                "global_tilted_irradiance": [0.0, 800.0]
            }
        });
        let result = parse_open_meteo_payload(
            &payload,
            &config(),
            start,
            start + Duration::hours(3),
            Utc::now(),
        )
        .unwrap();
        assert_eq!(result.points.len(), 2);
        assert_eq!(result.points[0].pv_w, 0.0);
        assert!(result.points[1].pv_w > 0.0);
        assert!(result.pv_available);
        // Zonder GTI: temperatuur blijft beschikbaar, PV nul + waarschuwing.
        let payload = json!({
            "hourly": {"time": [base], "temperature_2m": [12.5]}
        });
        let result = parse_open_meteo_payload(
            &payload,
            &config(),
            start,
            start + Duration::hours(1),
            Utc::now(),
        )
        .unwrap();
        assert_eq!(result.points[0].pv_w, 0.0);
        assert_eq!(result.points[0].temperature_c, Some(12.5));
        assert!(!result.pv_available);
        assert!(result.warnings.iter().any(|warning| warning.contains("GTI")));
    }

    #[test]
    fn invalid_payloads_are_errors() {
        let cfg = config();
        let now = Utc::now();
        assert!(parse_open_meteo_payload(&json!({}), &cfg, now, now, now).is_err());
        assert!(parse_open_meteo_payload(
            &json!({"hourly": {"time": [], "temperature_2m": []}}),
            &cfg,
            now,
            now,
            now
        )
        .is_err());
        assert!(parse_open_meteo_payload(
            &json!({"hourly": {"time": [1], "temperature_2m": []}}),
            &cfg,
            now,
            now,
            now
        )
        .is_err());
        assert!(parse_open_meteo_payload(
            &json!({"hourly": {"time": [1], "temperature_2m": [20.0]}}),
            &cfg,
            now,
            now,
            now
        )
        .is_err());
    }

    #[test]
    fn status_reports_disabled_and_quality() {
        let mut hems = HemsConfig::default();
        hems.forecast = config();
        let mut service = ForecastService::new();
        let status = service.status(&hems);
        assert_eq!(status["enabled"], json!(true));
        assert_eq!(status["available"], json!(false));
        assert_eq!(status["point_count"], json!(0));
        service.record_actual(1000.0, 800.0);
        service.record_actual(500.0, 700.0);
        let status = service.status(&hems);
        assert_eq!(status["quality"]["samples"], json!(2));
        assert_eq!(status["quality"]["mae_w"], json!(200.0));
        assert_eq!(status["quality"]["bias_w"], json!(0.0));
        hems.forecast.enabled = false;
        assert!(!ForecastService::enabled(&hems));
    }
}
