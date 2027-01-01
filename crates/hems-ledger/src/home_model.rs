//! Opslag en training van het per-woning geleerde profiel: port van
//! `hems/core/home_model.py` (`HomeModelStore`, `train_home_model`).

use crate::store::LedgerStore;
use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use chrono_tz::Tz;
use hems_core::domain::round_to;
use hems_core::home_model::{
    bin_index, fallback_profile, HomeModel, MIN_DAYS, PROFILE_BINS, READY_COVERAGE, READY_DAYS,
};
use hems_core::timeutil::parse_datetime;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

pub const CURRENT_KEY: &str = "home_model";
pub const PREVIOUS_KEY: &str = "home_model_previous";

fn map_f64(row: &Map<String, Value>, key: &str) -> f64 {
    row.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some((sorted[mid - 1] + sorted[mid]) / 2.0)
    }
}

/// Laad het huidige model; `None` bij ontbrekende of ongeldige opslag.
pub fn load_home_model(store: &LedgerStore) -> Option<HomeModel> {
    let raw = store.get_setting(CURRENT_KEY).ok().flatten()?;
    let model: HomeModel = serde_json::from_str(&raw).ok()?;
    model.normalized()
}

/// Sla een model op en bewaar het vorige als rollback-versie.
pub fn save_home_model(store: &LedgerStore, model: &HomeModel) -> anyhow::Result<()> {
    if let Some(current) = load_home_model(store) {
        store.set_setting(PREVIOUS_KEY, &serde_json::to_string(&current)?)?;
    }
    store.set_setting(CURRENT_KEY, &serde_json::to_string(model)?)?;
    Ok(())
}

/// Rol terug naar de vorige modelversie (en bewaar de huidige als vorige).
pub fn rollback_home_model(store: &LedgerStore) -> anyhow::Result<Option<HomeModel>> {
    let Some(raw) = store.get_setting(PREVIOUS_KEY)? else {
        return Ok(None);
    };
    let Ok(previous) = serde_json::from_str::<HomeModel>(&raw) else {
        return Ok(None);
    };
    let Some(previous) = previous.normalized() else {
        return Ok(None);
    };
    if let Some(current) = load_home_model(store) {
        store.set_setting(PREVIOUS_KEY, &serde_json::to_string(&current)?)?;
    }
    store.set_setting(CURRENT_KEY, &serde_json::to_string(&previous)?)?;
    Ok(Some(previous))
}

/// Leer baseload- en PV-profielen uit afgesloten kwartierintervallen.
pub fn train_home_model(
    store: &LedgerStore,
    tz: Tz,
    now: Option<DateTime<Utc>>,
    days: i64,
) -> anyhow::Result<HomeModel> {
    let finish = now.unwrap_or_else(Utc::now);
    let start = finish - Duration::days(days.max(1));
    let rows = store.energy_intervals(start, finish)?;
    let mut events: Vec<(DateTime<Utc>, f64, f64, usize)> = Vec::new();
    let mut sample_days: HashSet<String> = HashSet::new();
    for row in &rows {
        let Some(raw) = row.get("interval_start").and_then(Value::as_str) else {
            continue;
        };
        let Ok(moment) = parse_datetime(raw) else {
            continue;
        };
        let baseload_w = (map_f64(row, "baseload_kwh") * 4.0 * 1000.0).max(0.0);
        let pv_w = (map_f64(row, "solar_kwh") * 4.0 * 1000.0).max(0.0);
        events.push((moment, baseload_w, pv_w, bin_index(moment, tz)));
        sample_days.insert(
            moment
                .with_timezone(&tz)
                .date_naive()
                .format("%Y-%m-%d")
                .to_string(),
        );
    }
    events.sort_by_key(|item| item.0);
    let split = ((events.len() as f64) * 0.8) as usize;
    let split = split.min(events.len());
    let (training, validation) = events.split_at(split);
    let mut training_bins: HashMap<usize, Vec<f64>> = HashMap::new();
    let mut pv_bins: HashMap<usize, Vec<f64>> = HashMap::new();
    for (_, value, pv_value, index) in training {
        training_bins.entry(*index).or_default().push(*value);
        pv_bins.entry(*index).or_default().push(*pv_value);
    }
    let fallback = fallback_profile();
    let mut profile = vec![0.0; PROFILE_BINS];
    let mut pv_profile = vec![0.0; PROFILE_BINS];
    let mut fallback_bins = 0usize;
    for index in 0..PROFILE_BINS {
        match training_bins.get(&index) {
            Some(values) => profile[index] = round_to(median(values).unwrap_or(0.0), 3),
            None => {
                profile[index] = fallback[index];
                fallback_bins += 1;
            }
        }
        match pv_bins.get(&index) {
            Some(values) => pv_profile[index] = round_to(median(values).unwrap_or(0.0), 3),
            None => pv_profile[index] = 0.0,
        }
    }
    let errors: Vec<f64> = validation
        .iter()
        .filter(|(_, _, _, index)| training_bins.contains_key(index))
        .map(|(_, value, _, index)| (value - profile[*index]).abs())
        .collect();
    let pv_errors: Vec<f64> = validation
        .iter()
        .filter(|(_, _, _, index)| pv_bins.contains_key(index))
        .map(|(_, _, pv_value, index)| (pv_value - pv_profile[*index]).abs())
        .collect();
    let coverage = training_bins.len() as f64 / PROFILE_BINS as f64;
    let pv_coverage = pv_bins.len() as f64 / PROFILE_BINS as f64;

    let sessions = store.ev_sessions_between(start, finish)?;
    let session_energy: Vec<f64> = sessions
        .iter()
        .filter(|session| session.energy_kwh > 0.0)
        .map(|session| session.energy_kwh)
        .collect();
    let arrivals: Vec<f64> = sessions
        .iter()
        .map(|session| {
            let local = session.started_at.with_timezone(&tz);
            local.hour() as f64 + local.minute() as f64 / 60.0
        })
        .collect();
    let departures: Vec<f64> = sessions
        .iter()
        .filter_map(|session| session.ended_at)
        .map(|ended| {
            let local = ended.with_timezone(&tz);
            local.hour() as f64 + local.minute() as f64 / 60.0
        })
        .collect();
    let ev_confidence = (sessions.len() as f64 / 10.0).min(1.0);
    let sample_day_count = sample_days.len();
    let status = if events.len() < 96 || sample_day_count < MIN_DAYS {
        "insufficient"
    } else if sample_day_count < READY_DAYS || coverage < READY_COVERAGE {
        "preliminary"
    } else {
        "ready"
    };
    let confidence = if status == "insufficient" {
        0.0
    } else {
        (sample_day_count as f64 / 14.0).min(1.0) * coverage
    };
    let notes = vec![
        format!(
            "{} kwartierintervallen uit {} dagen.",
            events.len(),
            sample_day_count
        ),
        format!(
            "{} van {} baseloadbins gebruiken het vaste profiel.",
            fallback_bins, PROFILE_BINS
        ),
        format!("PV-profieldekking: {:.0}%.", pv_coverage * 100.0),
        format!("EV-sessies: {}.", sessions.len()),
    ];
    Ok(HomeModel {
        version: 1,
        trained_at: finish,
        sample_days: sample_day_count as i64,
        sample_intervals: events.len() as i64,
        coverage: round_to(coverage, 4),
        confidence: round_to(confidence, 4),
        mae_w: if errors.is_empty() {
            None
        } else {
            Some(round_to(
                errors.iter().sum::<f64>() / errors.len() as f64,
                2,
            ))
        },
        status: status.to_string(),
        baseload_profile_w: profile,
        pv_profile_w: pv_profile.clone(),
        pv_coverage: round_to(pv_coverage, 4),
        pv_mae_w: if pv_errors.is_empty() {
            None
        } else {
            Some(round_to(
                pv_errors.iter().sum::<f64>() / pv_errors.len() as f64,
                2,
            ))
        },
        pv_peak_w: round_to(pv_profile.iter().cloned().fold(0.0f64, f64::max), 2),
        ev_session_count: sessions.len() as i64,
        ev_energy_kwh_median: median(&session_energy).map(|value| round_to(value, 3)),
        ev_arrival_hour_median: median(&arrivals).map(|value| round_to(value, 2)),
        ev_departure_hour_median: median(&departures).map(|value| round_to(value, 2)),
        ev_confidence: round_to(ev_confidence, 4),
        notes,
    })
}
