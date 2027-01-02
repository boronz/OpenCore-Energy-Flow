//! Zelfkalibratie van het laad- en ontlaadrendement van de thuisaccu.
//!
//! De kalibratie gebruikt de historische batterijmonsters uit het grootboek
//! (standaard de laatste 30 dagen). Voor Deye-achtige omvormers bevat
//! `extra_json` zowel het DC-accuvermogen (`battery_power`) als het
//! AC-vermogen van de omvormer (`output_power`) en de PV-vermogens. Daaruit
//! leert de module:
//!
//! * de lineaire laad- en ontlaadhelling (met vaste offset);
//! * het vaste standby-vermogen (voor de diagnostics);
//! * de accu-interne round-trip uit schone volledige SOC-cycli.
//!
//! De hellingen en de interne round-trip bepalen het laad- en
//! ontlaadrendement dat de planner gebruikt. De vaste offset en standby
//! worden niet in die rendementen verwerkt: die zitten al in de gemeten
//! baseload (de P1-meter ziet de omvormer als verbruiker). Zo voorkomen we
//! dubbel tellen.
//!
//! De routine schrijft haar leerresultaat en status naar
//! `battery_efficiency_calibration.json` in de datamap. Alleen bij
//! voldoende, schone data en binnen veilige grenzen worden de
//! configuratievelden bijgewerkt.

use crate::state::AppState;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;

const LOOKBACK_DAYS: i64 = 30;
const MIN_SPAN_DAYS: i64 = 7;
const GAP_MAX_SECONDS: f64 = 300.0;
const PV_FREE_MAX_W: f64 = 20.0;
const MIN_CHARGE_AC_W: f64 = 500.0;
const MIN_DISCHARGE_DC_W: f64 = 100.0;
const MIN_FIT_SAMPLES: usize = 150;
const MIN_FIT_R2: f64 = 0.90;
const STANDBY_IDLE_W: f64 = 20.0;
const STANDBY_MIN_SAMPLES: usize = 30;
const MIN_CYCLE_KWH: f64 = 3.0;
const MIN_CYCLE_COUNT: usize = 2;
const MIN_CYCLE_ENERGY_KWH: f64 = 20.0;
const MAX_CYCLE_DAYS: usize = 3;
const MIN_SLOPE: f64 = 0.80;
const MAX_SLOPE: f64 = 1.00;
const MIN_INTERNAL: f64 = 0.70;
const MAX_INTERNAL: f64 = 1.00;
const MIN_EFFICIENCY: f64 = 0.70;
const MAX_EFFICIENCY: f64 = 0.99;
const CALIBRATION_FILE: &str = "battery_efficiency_calibration.json";

static CALIBRATION_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn calibration_lock() -> &'static Mutex<()> {
    CALIBRATION_LOCK.get_or_init(|| Mutex::new(()))
}

fn round4(value: f64) -> f64 {
    (value * 10000.0).round() / 10000.0
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[derive(Debug, Clone)]
struct BatterySample {
    ts: DateTime<Utc>,
    battery_power_w: f64,
    output_power_w: Option<f64>,
    pv_w: Option<f64>,
    soc_pct: Option<f64>,
}

#[derive(Debug, Clone)]
struct LinearFit {
    slope: f64,
    offset_w: f64,
    r2: f64,
    samples: usize,
}

#[derive(Debug, Clone)]
struct CycleWindow {
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    soc_pct: f64,
    dc_in_kwh: f64,
    dc_out_kwh: f64,
    efficiency: f64,
}

#[derive(Debug, Clone)]
struct InternalEstimate {
    value: f64,
    dc_in_kwh: f64,
    dc_out_kwh: f64,
    windows: Vec<CycleWindow>,
    cycle_days: usize,
}

#[derive(Debug, Clone)]
struct Analysis {
    charge: LinearFit,
    discharge: LinearFit,
    standby_w: Option<f64>,
    standby_samples: usize,
    internal: InternalEstimate,
    pv_free_samples: usize,
    charge_efficiency: f64,
    discharge_efficiency: f64,
    round_trip: f64,
}

enum AnalysisError {
    Insufficient(String),
    Rejected(String),
}

impl AnalysisError {
    fn status(&self) -> &'static str {
        match self {
            AnalysisError::Insufficient(_) => "insufficient_data",
            AnalysisError::Rejected(_) => "rejected",
        }
    }

    fn message(&self) -> &str {
        match self {
            AnalysisError::Insufficient(message) | AnalysisError::Rejected(message) => message,
        }
    }
}

fn is_finite(value: f64) -> bool {
    value.is_finite()
}

fn sample_online(row: &Map<String, Value>) -> bool {
    match row.get("online") {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_i64().map(|v| v != 0).unwrap_or(true),
        Some(Value::String(value)) => !matches!(value.as_str(), "0" | "false" | "False"),
        _ => true,
    }
}

fn parse_samples(rows: &[Map<String, Value>]) -> Vec<BatterySample> {
    let mut samples = Vec::with_capacity(rows.len());
    for row in rows {
        if !sample_online(row) {
            continue;
        }
        let Some(ts_text) = row.get("ts").and_then(Value::as_str) else {
            continue;
        };
        let Ok(ts) = DateTime::parse_from_rfc3339(ts_text) else {
            continue;
        };
        let extra: Value = row
            .get("extra_json")
            .and_then(Value::as_str)
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or(Value::Null);
        let values = extra.get("values").unwrap_or(&extra);
        let battery_power_w = values
            .get("battery_power")
            .and_then(Value::as_f64)
            .or_else(|| row.get("power_w").and_then(Value::as_f64));
        let Some(battery_power_w) = battery_power_w.filter(|value| is_finite(*value)) else {
            continue;
        };
        let output_power_w = values
            .get("output_power")
            .and_then(Value::as_f64)
            .filter(|value| is_finite(*value));
        let pv1 = values.get("pv1_power").and_then(Value::as_f64);
        let pv2 = values.get("pv2_power").and_then(Value::as_f64);
        let pv_w = match (pv1, pv2) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
        }
        .filter(|value| is_finite(*value));
        let soc_pct = row
            .get("soc_pct")
            .and_then(Value::as_f64)
            .or_else(|| values.get("battery_soc").and_then(Value::as_f64))
            .filter(|value| is_finite(*value));
        samples.push(BatterySample {
            ts: ts.with_timezone(&Utc),
            battery_power_w,
            output_power_w,
            pv_w,
            soc_pct,
        });
    }
    samples.sort_by_key(|sample| sample.ts);
    samples
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let middle = values.len() / 2;
    if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) / 2.0
    }
}

fn least_squares(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    if points.len() < 2 {
        return None;
    }
    let count = points.len() as f64;
    let mean_x = points.iter().map(|(x, _)| *x).sum::<f64>() / count;
    let mean_y = points.iter().map(|(_, y)| *y).sum::<f64>() / count;
    let sxx = points
        .iter()
        .map(|(x, _)| (x - mean_x).powi(2))
        .sum::<f64>();
    if sxx <= 1e-9 {
        return None;
    }
    let sxy = points
        .iter()
        .map(|(x, y)| (x - mean_x) * (y - mean_y))
        .sum::<f64>();
    let slope = sxy / sxx;
    let offset = mean_y - slope * mean_x;
    Some((slope, offset))
}

/// Robuuste lineaire fit `y = slope * x + offset`. Uitschieters (meer dan
/// 4 MAD van de mediaan) vallen af; daarna wordt opnieuw gefit.
fn robust_fit(points: &[(f64, f64)]) -> Option<LinearFit> {
    if points.len() < MIN_FIT_SAMPLES {
        return None;
    }
    let mut current = points.to_vec();
    for _ in 0..3 {
        let (slope, offset) = least_squares(&current)?;
        let residuals: Vec<f64> = current
            .iter()
            .map(|(x, y)| y - (slope * x + offset))
            .collect();
        let mut residual_values = residuals.clone();
        let residual_median = median(&mut residual_values);
        let mut deviations: Vec<f64> = residuals
            .iter()
            .map(|residual| (residual - residual_median).abs())
            .collect();
        let mad = median(&mut deviations).max(1.0);
        let cutoff = 4.0 * 1.4826 * mad;
        let next: Vec<(f64, f64)> = current
            .iter()
            .zip(residuals.iter())
            .filter(|(_, residual)| (**residual - residual_median).abs() <= cutoff)
            .map(|(point, _)| *point)
            .collect();
        if next.len() == current.len() || next.len() < MIN_FIT_SAMPLES {
            break;
        }
        current = next;
    }
    let (slope, offset) = least_squares(&current)?;
    let mean_y = current.iter().map(|(_, y)| *y).sum::<f64>() / current.len() as f64;
    let total = current
        .iter()
        .map(|(_, y)| (y - mean_y).powi(2))
        .sum::<f64>();
    let residual = current
        .iter()
        .map(|(x, y)| (y - (slope * x + offset)).powi(2))
        .sum::<f64>();
    if total <= 1e-9 {
        return None;
    }
    Some(LinearFit {
        slope,
        offset_w: offset,
        r2: 1.0 - residual / total,
        samples: current.len(),
    })
}

fn standby_estimate(samples: &[BatterySample]) -> (Option<f64>, usize) {
    let mut draws: Vec<f64> = samples
        .iter()
        .filter_map(|sample| {
            let output = sample.output_power_w?;
            let pv = sample.pv_w?;
            if pv <= PV_FREE_MAX_W
                && sample.battery_power_w.abs() <= STANDBY_IDLE_W
                && output < -10.0
            {
                Some(-output)
            } else {
                None
            }
        })
        .collect();
    let count = draws.len();
    if count < STANDBY_MIN_SAMPLES {
        return (None, count);
    }
    (Some(round2(median(&mut draws))), count)
}

fn nearest_index(samples: &[BatterySample], target: DateTime<Utc>) -> Option<usize> {
    if samples.is_empty() {
        return None;
    }
    let position = samples.partition_point(|sample| sample.ts < target);
    let mut best: Option<(usize, i64)> = None;
    for index in [position.saturating_sub(1), position] {
        if index >= samples.len() {
            continue;
        }
        let difference = (samples[index].ts - target).num_seconds().abs();
        if difference > 900 {
            continue;
        }
        if best.map(|(_, previous)| difference < previous).unwrap_or(true) {
            best = Some((index, difference));
        }
    }
    best.map(|(index, _)| index)
}

fn local_midnight(date: NaiveDate, tz: Tz) -> Option<DateTime<Utc>> {
    let naive = date.and_hms_opt(0, 0, 0)?;
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|local| local.with_timezone(&Utc))
}

/// Zoek volledige cycli (SOC begin == SOC eind) op lokale daggrenzen.
///
/// Alleen gatvrije vensters (geen onderbreking > 5 minuten) met voldoende
/// geladen én ontladen DC-energie tellen mee. Eerst worden dagcycli gezocht;
/// pas als die ontbreken, worden 2- en 3-daagse vensters gebruikt.
fn full_cycle_estimate(samples: &[BatterySample], tz: Tz) -> Option<InternalEstimate> {
    let usable: Vec<BatterySample> = samples
        .iter()
        .filter(|sample| sample.soc_pct.is_some())
        .cloned()
        .collect();
    if usable.len() < 100 {
        return None;
    }
    let count = usable.len();
    let mut prefix_in = vec![0.0f64; count];
    let mut prefix_out = vec![0.0f64; count];
    let mut prefix_gaps = vec![0usize; count];
    for index in 1..count {
        let seconds = (usable[index].ts - usable[index - 1].ts).num_milliseconds() as f64 / 1000.0;
        prefix_in[index] = prefix_in[index - 1];
        prefix_out[index] = prefix_out[index - 1];
        prefix_gaps[index] = prefix_gaps[index - 1];
        if seconds > 0.0 && seconds <= GAP_MAX_SECONDS {
            let power = (usable[index - 1].battery_power_w + usable[index].battery_power_w) / 2.0;
            if power >= 0.0 {
                prefix_in[index] += power * seconds / 3_600_000.0;
            } else {
                prefix_out[index] += -power * seconds / 3_600_000.0;
            }
        } else {
            prefix_gaps[index] += 1;
        }
    }
    let first_date = usable[0].ts.with_timezone(&tz).date_naive();
    let last_date = usable[count - 1].ts.with_timezone(&tz).date_naive();
    let mut boundaries: Vec<Option<usize>> = Vec::new();
    let mut date = first_date;
    while date <= last_date {
        let index = local_midnight(date, tz).and_then(|midnight| nearest_index(&usable, midnight));
        boundaries.push(index);
        let Some(next) = date.succ_opt() else {
            break;
        };
        date = next;
    }
    for cycle_days in 1..=MAX_CYCLE_DAYS {
        if boundaries.len() <= cycle_days {
            continue;
        }
        let mut selected: Vec<CycleWindow> = Vec::new();
        let mut next_allowed = 0usize;
        for start_day in 0..boundaries.len().saturating_sub(cycle_days) {
            if start_day < next_allowed {
                continue;
            }
            let (Some(start_index), Some(end_index)) =
                (boundaries[start_day], boundaries[start_day + cycle_days])
            else {
                continue;
            };
            if end_index <= start_index {
                continue;
            }
            let (Some(start_soc), Some(end_soc)) = (
                usable[start_index].soc_pct,
                usable[end_index].soc_pct,
            ) else {
                continue;
            };
            if (start_soc - end_soc).abs() > 0.1 {
                continue;
            }
            if prefix_gaps[end_index] - prefix_gaps[start_index] > 0 {
                continue;
            }
            let dc_in = prefix_in[end_index] - prefix_in[start_index];
            let dc_out = prefix_out[end_index] - prefix_out[start_index];
            if dc_in < MIN_CYCLE_KWH || dc_out < MIN_CYCLE_KWH || dc_in <= 1e-9 {
                continue;
            }
            let efficiency = dc_out / dc_in;
            if !(MIN_INTERNAL..=MAX_INTERNAL).contains(&efficiency) {
                continue;
            }
            selected.push(CycleWindow {
                start: usable[start_index].ts,
                end: usable[end_index].ts,
                soc_pct: start_soc,
                dc_in_kwh: dc_in,
                dc_out_kwh: dc_out,
                efficiency,
            });
            next_allowed = start_day + cycle_days;
        }
        let total_in: f64 = selected.iter().map(|window| window.dc_in_kwh).sum();
        let total_out: f64 = selected.iter().map(|window| window.dc_out_kwh).sum();
        let enough = total_in >= MIN_CYCLE_ENERGY_KWH
            && (selected.len() >= MIN_CYCLE_COUNT || (cycle_days > 1 && !selected.is_empty()));
        if enough && total_in > 1e-9 {
            return Some(InternalEstimate {
                value: total_out / total_in,
                dc_in_kwh: total_in,
                dc_out_kwh: total_out,
                windows: selected,
                cycle_days,
            });
        }
    }
    None
}

fn analyze(samples: &[BatterySample], tz: Tz) -> Result<Analysis, AnalysisError> {
    if samples.is_empty() {
        return Err(AnalysisError::Insufficient(
            "geen batterijmonsters in de laatste 30 dagen".to_string(),
        ));
    }
    let span_days = (samples[samples.len() - 1].ts - samples[0].ts).num_days();
    if span_days < MIN_SPAN_DAYS {
        return Err(AnalysisError::Insufficient(format!(
            "te korte meetperiode ({span_days} dagen; minimaal {MIN_SPAN_DAYS})"
        )));
    }
    let mut pv_free_samples = 0usize;
    let mut charge_points = Vec::new();
    let mut discharge_points = Vec::new();
    for sample in samples {
        let Some(output) = sample.output_power_w else {
            continue;
        };
        let Some(pv) = sample.pv_w else {
            continue;
        };
        if pv > PV_FREE_MAX_W {
            continue;
        }
        pv_free_samples += 1;
        if sample.battery_power_w > 0.0 && output < -20.0 {
            let ac_in = -output;
            if ac_in >= MIN_CHARGE_AC_W {
                charge_points.push((ac_in, sample.battery_power_w));
            }
        } else if sample.battery_power_w < 0.0 && output > 20.0 {
            let dc_out = -sample.battery_power_w;
            if dc_out >= MIN_DISCHARGE_DC_W {
                discharge_points.push((dc_out, output));
            }
        }
    }
    let charge = robust_fit(&charge_points).ok_or_else(|| {
        AnalysisError::Insufficient(format!(
            "onvoldoende PV-vrije laadmetingen ({} punten; minimaal {MIN_FIT_SAMPLES})",
            charge_points.len()
        ))
    })?;
    if charge.r2 < MIN_FIT_R2 {
        return Err(AnalysisError::Rejected(format!(
            "laadmeting te ruisig (R² {:.3})",
            charge.r2
        )));
    }
    if !(MIN_SLOPE..=MAX_SLOPE).contains(&charge.slope) {
        return Err(AnalysisError::Rejected(format!(
            "laadhelling {:.4} buiten veilige grenzen",
            charge.slope
        )));
    }
    let discharge = robust_fit(&discharge_points).ok_or_else(|| {
        AnalysisError::Insufficient(format!(
            "onvoldoende PV-vrije ontlaadmetingen ({} punten; minimaal {MIN_FIT_SAMPLES})",
            discharge_points.len()
        ))
    })?;
    if discharge.r2 < MIN_FIT_R2 {
        return Err(AnalysisError::Rejected(format!(
            "ontlaadmeting te ruisig (R² {:.3})",
            discharge.r2
        )));
    }
    if !(MIN_SLOPE..=MAX_SLOPE).contains(&discharge.slope) {
        return Err(AnalysisError::Rejected(format!(
            "ontlaadhelling {:.4} buiten veilige grenzen",
            discharge.slope
        )));
    }
    let internal = full_cycle_estimate(samples, tz).ok_or_else(|| {
        AnalysisError::Insufficient(
            "onvoldoende schone volledige accucycli (SOC begin = eind, geen meetgaten)".to_string(),
        )
    })?;
    if !(MIN_INTERNAL..=MAX_INTERNAL).contains(&internal.value) {
        return Err(AnalysisError::Rejected(format!(
            "accu-interne round-trip {:.4} buiten veilige grenzen",
            internal.value
        )));
    }
    let internal_sqrt = internal.value.sqrt();
    let charge_efficiency = round4(charge.slope * internal_sqrt);
    let discharge_efficiency = round4(discharge.slope * internal_sqrt);
    if !(MIN_EFFICIENCY..=MAX_EFFICIENCY).contains(&charge_efficiency)
        || !(MIN_EFFICIENCY..=MAX_EFFICIENCY).contains(&discharge_efficiency)
    {
        return Err(AnalysisError::Rejected(format!(
            "geleerde rendementen ({charge_efficiency:.4}/{discharge_efficiency:.4}) buiten veilige grenzen"
        )));
    }
    let (standby_w, standby_samples) = standby_estimate(samples);
    Ok(Analysis {
        charge,
        discharge,
        standby_w,
        standby_samples,
        internal,
        pv_free_samples,
        charge_efficiency,
        discharge_efficiency,
        round_trip: round4(charge_efficiency * discharge_efficiency),
    })
}

fn fit_json(fit: &LinearFit) -> Value {
    json!({
        "slope": round4(fit.slope),
        "offset_w": round2(fit.offset_w),
        "r2": round4(fit.r2),
        "samples": fit.samples,
    })
}

fn data_json(samples: &[BatterySample], pv_free_samples: Option<usize>) -> Value {
    let first = samples.first().map(|sample| sample.ts);
    let last = samples.last().map(|sample| sample.ts);
    json!({
        "samples": samples.len(),
        "pv_free_samples": pv_free_samples,
        "first": first.map(|value| value.to_rfc3339_opts(SecondsFormat::Secs, true)),
        "last": last.map(|value| value.to_rfc3339_opts(SecondsFormat::Secs, true)),
        "span_days": match (first, last) {
            (Some(first), Some(last)) => Some((last - first).num_days()),
            _ => None,
        },
    })
}

fn learned_json(charge: f64, discharge: f64, round_trip: f64) -> Value {
    json!({
        "charge_efficiency": charge,
        "discharge_efficiency": discharge,
        "efficiency": round_trip,
    })
}

fn error_status(mode: &str, error: &AnalysisError, samples: &[BatterySample], previous: &Value) -> Value {
    json!({
        "updated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "status": error.status(),
        "reason": error.message(),
        "mode": mode,
        "applied": false,
        "lookback_days": LOOKBACK_DAYS,
        "data": data_json(samples, None),
        "previous": previous,
    })
}

fn read_status_file(data_dir: &Path) -> Value {
    std::fs::read_to_string(data_dir.join(CALIBRATION_FILE))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

fn write_status_file(data_dir: &Path, status: &Value) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(CALIBRATION_FILE);
    let temporary = path.with_extension("json.tmp");
    let mut text = serde_json::to_string_pretty(status).unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    std::fs::write(&temporary, text.as_bytes())?;
    std::fs::rename(&temporary, &path)
}

/// Lees de laatst bekende kalibratiestatus (of `null` als die er nog niet is).
pub fn read_status(data_dir: &Path) -> Value {
    read_status_file(data_dir)
}

/// Kalibreer het laad- en ontlaadrendement en werk configuratie bij.
///
/// `mode` is alleen voor de administratie ("auto" of "manual"). Een tekort
/// aan data of een afwijzing binnen de grenzen is geen fout: de status wordt
/// vastgelegd en de bestaande configuratie blijft staan.
pub async fn run_calibration(state: &Arc<AppState>, mode: &str) -> anyhow::Result<Value> {
    let _guard = calibration_lock().lock().await;
    let config = state.core.read().await.config.clone();
    let end = Utc::now();
    let begin = end - ChronoDuration::days(LOOKBACK_DAYS);
    let previous = learned_json(
        config.battery.charge_efficiency.unwrap_or_else(|| {
            config.battery.efficiency.clamp(0.05, 1.0).sqrt()
        }),
        config.battery.discharge_efficiency.unwrap_or_else(|| {
            config.battery.efficiency.clamp(0.05, 1.0).sqrt()
        }),
        config.battery.efficiency,
    );
    let rows = match state.store.asset_samples_between(
        begin,
        end,
        Some(&config.battery.asset_id),
    ) {
        Ok(rows) => rows,
        Err(error) => {
            let status = json!({
                "updated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                "status": "error",
                "reason": format!("kan batterijmonsters niet lezen: {error}"),
                "mode": mode,
                "applied": false,
                "lookback_days": LOOKBACK_DAYS,
                "previous": previous,
            });
            let _ = write_status_file(&state.data_dir, &status);
            return Err(error);
        }
    };
    let samples = parse_samples(&rows);
    let tz: Tz = config
        .site
        .timezone
        .parse()
        .unwrap_or_else(|_| "UTC".parse().expect("UTC is een geldige tijdzone"));
    let analysis = match analyze(&samples, tz) {
        Ok(analysis) => analysis,
        Err(error) => {
            let status = error_status(mode, &error, &samples, &previous);
            if let Err(write_error) = write_status_file(&state.data_dir, &status) {
                tracing::warn!("kalibratiestatus opslaan mislukt: {write_error}");
            }
            tracing::info!(
                "batterijrendement niet gekalibreerd ({}): {}",
                error.status(),
                error.message()
            );
            return Ok(status);
        }
    };

    // Lees de configuratie opnieuw vlak voor het toepassen, zodat een
    // gelijktijdige handmatige wijziging niet verloren gaat.
    let mut latest = state.core.read().await.config.clone();
    let charge = analysis.charge_efficiency;
    let discharge = analysis.discharge_efficiency;
    let round_trip = analysis.round_trip;
    let current_charge = latest.battery.charge_efficiency.unwrap_or_else(|| {
        latest.battery.efficiency.clamp(0.05, 1.0).sqrt()
    });
    let current_discharge = latest.battery.discharge_efficiency.unwrap_or_else(|| {
        latest.battery.efficiency.clamp(0.05, 1.0).sqrt()
    });
    let changed = (current_charge - charge).abs() > 0.00005
        || (current_discharge - discharge).abs() > 0.00005
        || (latest.battery.efficiency - round_trip).abs() > 0.00005;
    if changed {
        latest.battery.charge_efficiency = Some(charge);
        latest.battery.discharge_efficiency = Some(discharge);
        latest.battery.efficiency = round_trip;
        if let Err(_response) = crate::setup::persist_and_reload(state, latest.clone()).await {
            let status = json!({
                "updated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                "status": "error",
                "reason": "configuratie met gekalibreerd rendement kon niet worden opgeslagen",
                "mode": mode,
                "applied": false,
                "lookback_days": LOOKBACK_DAYS,
                "data": data_json(&samples, Some(analysis.pv_free_samples)),
                "previous": previous,
                "learned": learned_json(charge, discharge, round_trip),
            });
            let _ = write_status_file(&state.data_dir, &status);
            anyhow::bail!("configuratie met gekalibreerd rendement kon niet worden opgeslagen");
        }
        let _ = state.store.audit(
            if mode == "auto" { "system" } else { "ui" },
            "battery_efficiency_calibrated",
            Some(&json!({
                "charge_efficiency": charge,
                "discharge_efficiency": discharge,
                "efficiency": round_trip,
                "internal_roundtrip": round4(analysis.internal.value),
                "charge_slope": round4(analysis.charge.slope),
                "discharge_slope": round4(analysis.discharge.slope),
                "standby_w": analysis.standby_w,
                "cycle_days": analysis.internal.cycle_days,
            })),
        );
    }

    let windows: Vec<Value> = analysis
        .internal
        .windows
        .iter()
        .take(12)
        .map(|window| {
            json!({
                "start": window.start.to_rfc3339_opts(SecondsFormat::Secs, true),
                "end": window.end.to_rfc3339_opts(SecondsFormat::Secs, true),
                "soc_pct": window.soc_pct,
                "dc_in_kwh": round2(window.dc_in_kwh),
                "dc_out_kwh": round2(window.dc_out_kwh),
                "efficiency": round4(window.efficiency),
            })
        })
        .collect();
    let status = json!({
        "updated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "status": if changed { "applied" } else { "unchanged" },
        "reason": if changed {
            "laad- en ontlaadrendement bijgewerkt uit historische batterijdata"
        } else {
            "geleerde rendementen waren al actief"
        },
        "mode": mode,
        "applied": changed,
        "lookback_days": LOOKBACK_DAYS,
        "data": data_json(&samples, Some(analysis.pv_free_samples)),
        "charge": fit_json(&analysis.charge),
        "discharge": fit_json(&analysis.discharge),
        "standby_w": analysis.standby_w,
        "standby_samples": analysis.standby_samples,
        "internal_roundtrip": {
            "value": round4(analysis.internal.value),
            "dc_in_kwh": round2(analysis.internal.dc_in_kwh),
            "dc_out_kwh": round2(analysis.internal.dc_out_kwh),
            "cycle_days": analysis.internal.cycle_days,
            "windows": windows,
        },
        "learned": learned_json(charge, discharge, round_trip),
        "previous": previous,
    });
    if let Err(write_error) = write_status_file(&state.data_dir, &status) {
        tracing::warn!("kalibratiestatus opslaan mislukt: {write_error}");
    }
    tracing::info!(
        "batterijrendement gekalibreerd: laad {:.4}, ontlaad {:.4}, round-trip {:.4} (accu-intern {:.4})",
        charge,
        discharge,
        round_trip,
        analysis.internal.value
    );
    Ok(status)
}

/// GET `/api/battery/efficiency`: actuele rendementen en laatste kalibratie.
pub async fn efficiency_status(State(state): State<Arc<AppState>>) -> Json<Value> {
    let config = state.core.read().await.config.clone();
    Json(json!({
        "charge_efficiency": config.battery.charge_efficiency,
        "discharge_efficiency": config.battery.discharge_efficiency,
        "efficiency": config.battery.efficiency,
        "calibration_enabled": config.battery.efficiency_calibration_enabled,
        "calibration": read_status_file(&state.data_dir),
    }))
}

/// POST `/api/battery/efficiency/calibrate`: voer de kalibratie nu uit.
pub async fn calibrate_efficiency(State(state): State<Arc<AppState>>) -> Response {
    match run_calibration(&state, "manual").await {
        Ok(status) => Json(status).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": error.to_string()})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robust_fit_removes_outliers_and_recovers_line() {
        let mut points: Vec<(f64, f64)> = (100..400)
            .map(|value| (value as f64, 0.957 * value as f64 - 2.0))
            .collect();
        points.push((300.0, 5000.0));
        let fit = robust_fit(&points).expect("fit");
        assert!((fit.slope - 0.957).abs() < 0.002, "{fit:?}");
        assert!((fit.offset_w + 2.0).abs() < 1.0, "{fit:?}");
        assert!(fit.r2 > 0.999, "{fit:?}");
        assert_eq!(fit.samples, 300);
    }

    #[test]
    fn full_cycles_measure_internal_round_trip() {
        let tz: Tz = "UTC".parse().unwrap();
        let mut samples = Vec::new();
        let start = DateTime::parse_from_rfc3339("2027-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        for minute in 0..=2880 {
            let ts = start + ChronoDuration::minutes(minute);
            let minute_of_day = minute % 1440;
            let (soc, power) = if minute_of_day < 720 {
                (10.0 + 80.0 * minute_of_day as f64 / 720.0, 5000.0)
            } else {
                (90.0 - 80.0 * (minute_of_day - 720) as f64 / 720.0, -5000.0)
            };
            samples.push(BatterySample {
                ts,
                battery_power_w: power,
                output_power_w: Some(power * 0.95),
                pv_w: Some(0.0),
                soc_pct: Some(soc),
            });
        }
        let estimate = full_cycle_estimate(&samples, tz).expect("volledige cycli");
        assert_eq!(estimate.cycle_days, 1);
        assert_eq!(estimate.windows.len(), 2);
        assert!((estimate.value - 1.0).abs() < 0.01, "{estimate:?}");
    }
}
