//! Gedragstests voor het vaste baseloadprofiel en de modelbin-indeling.

use chrono::{TimeZone, Utc};
use chrono_tz::Tz;
use hems_core::home_model::{bin_index, fallback_profile, PROFILE_BINS};
use hems_core::load_profile::default_profile_w;

#[test]
fn default_profile_has_morning_and_evening_peaks() {
    let morning = default_profile_w(7, 30, false);
    let evening = default_profile_w(19, 0, false);
    let night = default_profile_w(3, 0, false);
    // 180 + 650 + verwaarloosbare avondcomponent.
    assert!(morning > 825.0 && morning < 835.0, "morning {morning}");
    // 180 + 850 + verwaarloosbare ochtendcomponent.
    assert!(evening > 1025.0 && evening < 1035.0, "evening {evening}");
    assert!(night > 175.0 && night < 185.0, "night {night}");
    // Weekend geeft een vaste boost van 120 W.
    assert!((default_profile_w(12, 0, true) - default_profile_w(12, 0, false) - 120.0).abs() < 1e-9);
}

#[test]
fn fallback_profile_has_192_bins_with_weekend_boost() {
    let profile = fallback_profile();
    assert_eq!(profile.len(), PROFILE_BINS);
    assert!(profile.iter().all(|value| *value >= 0.0));
    // Weekendbins (index 96..192) zijn de werkdagbins + 120 W (afgerond).
    for slot in 0..96 {
        let weekday = profile[slot];
        let weekend = profile[96 + slot];
        assert!(
            (weekend - (weekday + 120.0)).abs() <= 0.002,
            "slot {slot}: {weekday} vs {weekend}"
        );
    }
}

#[test]
fn bin_index_uses_local_weekday_and_quarter() {
    let tz: Tz = chrono_tz::Europe::Amsterdam;
    // Vrijdag 1 januari 2027, 10:30 UTC = 11:30 lokaal (CET) → 11*4 + 2.
    let friday = Utc.with_ymd_and_hms(2027, 1, 1, 10, 30, 0).unwrap();
    assert_eq!(bin_index(friday, tz), 46);
    // Zaterdag 2 januari, zelfde tijd → weekendblok.
    let saturday = Utc.with_ymd_and_hms(2027, 1, 2, 10, 30, 0).unwrap();
    assert_eq!(bin_index(saturday, tz), 96 + 46);
    // Zondag valt ook in het weekendblok.
    let sunday = Utc.with_ymd_and_hms(2027, 1, 3, 10, 30, 0).unwrap();
    assert_eq!(bin_index(sunday, tz), 96 + 46);
}
