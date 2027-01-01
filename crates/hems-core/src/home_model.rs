//! Per-woning geleerd baseloadmodel.
//!
//! Rust-port van `hems/core/home_model.py`: per weekdag/weekend en per
//! kwartier een mediane baseload (en PV-profiel) uit het grootboek, met een
//! vaste terugval wanneer er nog te weinig data is. Opslaan en rollback
//! gebeuren in de `settings`-tabel (zie `hems-ledger/src/home_model.rs`).

use crate::domain::round_to;
use crate::load_profile::default_profile_w;
use chrono::{DateTime, Datelike, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

pub const PROFILE_BINS: usize = 192; // 2 dagtypen x 96 kwartieren
pub const TRAIN_DAYS: i64 = 28;
pub const MIN_DAYS: usize = 2;
pub const READY_DAYS: usize = 7;
pub const READY_COVERAGE: f64 = 0.75;

/// Port van `_bin_index`: weekenddag (za/zo) × 96 + uur × 4 + kwartier.
pub fn bin_index(moment: DateTime<Utc>, tz: Tz) -> usize {
    let local = moment.with_timezone(&tz);
    let weekend = i64::from(local.weekday().num_days_from_monday() >= 5);
    (weekend * 96) as usize + local.hour() as usize * 4 + (local.minute() / 15) as usize
}

/// Port van `_fallback_profile`: het vaste huishoudprofiel per bin.
pub fn fallback_profile() -> Vec<f64> {
    (0..PROFILE_BINS)
        .map(|index| {
            let weekend = index / 96;
            let slot = index % 96;
            let minutes = slot * 15;
            let hour = (minutes / 60) as u32;
            let minute = (minutes % 60) as u32;
            round_to(default_profile_w(hour, minute, weekend == 1), 3)
        })
        .collect()
}

fn default_version() -> i64 {
    1
}

fn default_status() -> String {
    "insufficient".to_string()
}

fn default_profile() -> Vec<f64> {
    vec![0.0; PROFILE_BINS]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HomeModel {
    #[serde(default = "default_version")]
    pub version: i64,
    pub trained_at: DateTime<Utc>,
    #[serde(default)]
    pub sample_days: i64,
    #[serde(default)]
    pub sample_intervals: i64,
    #[serde(default)]
    pub coverage: f64,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default)]
    pub mae_w: Option<f64>,
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default = "default_profile")]
    pub baseload_profile_w: Vec<f64>,
    #[serde(default = "default_profile")]
    pub pv_profile_w: Vec<f64>,
    #[serde(default)]
    pub pv_coverage: f64,
    #[serde(default)]
    pub pv_mae_w: Option<f64>,
    #[serde(default)]
    pub pv_peak_w: f64,
    #[serde(default)]
    pub ev_session_count: i64,
    #[serde(default)]
    pub ev_energy_kwh_median: Option<f64>,
    #[serde(default)]
    pub ev_arrival_hour_median: Option<f64>,
    #[serde(default)]
    pub ev_departure_hour_median: Option<f64>,
    #[serde(default)]
    pub ev_confidence: f64,
    #[serde(default)]
    pub notes: Vec<String>,
}

impl HomeModel {
    /// Valideer/normaliseer zoals de pydantic-validatoren in Python: beide
    /// profielen moeten exact 192 waarden hebben en worden op ≥ 0 begrensd.
    pub fn normalized(mut self) -> Option<Self> {
        if self.baseload_profile_w.len() != PROFILE_BINS
            || self.pv_profile_w.len() != PROFILE_BINS
        {
            return None;
        }
        for value in &mut self.baseload_profile_w {
            *value = value.max(0.0);
        }
        for value in &mut self.pv_profile_w {
            *value = value.max(0.0);
        }
        Some(self)
    }

    pub fn baseload_w(&self, moment: DateTime<Utc>, tz: Tz) -> f64 {
        self.baseload_profile_w[bin_index(moment, tz)]
    }

    pub fn pv_w(&self, moment: DateTime<Utc>, tz: Tz) -> f64 {
        self.pv_profile_w[bin_index(moment, tz)]
    }
}
