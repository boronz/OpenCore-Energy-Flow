//! Vast baseloadprofiel voor de planner zolang externe voorspelling of
//! historie ontbreekt (port van `hems/core/load_profile.py`).

/// Realistisch Nederlands huishoudprofiel zonder historie of forecast.
/// `is_weekend` komt overeen met Python `local.weekday() >= 5`.
pub fn default_profile_w(hour: u32, minute: u32, is_weekend: bool) -> f64 {
    let hour = hour as f64 + minute as f64 / 60.0;
    let base = 180.0;
    let morning = 650.0 * (-((hour - 7.5).powi(2)) / 2.0).exp();
    let evening = 850.0 * (-((hour - 19.0).powi(2)) / 3.2).exp();
    let night_boost = if is_weekend { 120.0 } else { 0.0 };
    base + morning + evening + night_boost
}
