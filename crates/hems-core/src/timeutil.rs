//! UTC-eerst tijdhulpen.
//!
//! Alle interne tijdstempels zijn `DateTime<Utc>`. Lokale tijd
//! (Europe/Amsterdam) wordt uitsluitend gebruikt aan de randen: bij het
//! inlezen van contracttarieven, het tonen van grafieken en het bepalen van
//! een kalenderdag. Zo blijven zomer-/wintertijd correct (een etmaal telt
//! 92, 96 of 100 kwartieren).

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use std::collections::BTreeMap;

pub const QUARTER_MINUTES: i64 = 15;

pub fn default_tz() -> Tz {
    "Europe/Amsterdam".parse().expect("vaste tijdzone bestaat")
}

pub fn tz_or(key: &str) -> Tz {
    key.trim().parse::<Tz>().unwrap_or_else(|_| default_tz())
}

/// Valideer dat `value` UTC is (het Rust-type garandeert dit al) en geef het
/// terug. Bestaat voor API-pariteit met `ensure_utc` uit Python.
#[inline]
pub fn ensure_utc(value: DateTime<Utc>) -> DateTime<Utc> {
    value
}

/// Parse ISO-8601 en normaliseer naar UTC. Een tijdstempel zonder offset
/// wordt als UTC geïnterpreteerd (bewust, voor externe invoer zoals API en
/// configuratie); intern is `DateTime<Utc>` per definitie UTC.
pub fn parse_datetime(value: &str) -> anyhow::Result<DateTime<Utc>> {
    let raw = value.trim();
    if raw.is_empty() {
        anyhow::bail!("leeg tijdstempel");
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc));
    }
    //chrono accepteert ook "2026-12-30T12:00:00+00:00" via parse_from_rfc3339;
    //naïeve waarden (geen offset) hieronder als UTC.
    let naive = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f"))
        .map_err(|e| anyhow::anyhow!("ongeldig tijdstempel {value:?}: {e}"))?;
    Ok(Utc.from_utc_datetime(&naive))
}

pub fn utcnow() -> DateTime<Utc> {
    Utc::now()
}

/// Rond `value` naar beneden af op een UTC-rooster van `minutes`.
pub fn floor_to(value: DateTime<Utc>, minutes: i64) -> DateTime<Utc> {
    let step = minutes * 60;
    let epoch = value.timestamp();
    let floored = epoch - epoch.rem_euclid(step);
    Utc.timestamp_opt(floored, 0).single().expect("geldige epoch")
}

pub fn ceil_to(value: DateTime<Utc>, minutes: i64) -> DateTime<Utc> {
    let floored = floor_to(value, minutes);
    if floored == value {
        return floored;
    }
    floored + chrono::Duration::minutes(minutes)
}

pub fn quarter_floor(value: DateTime<Utc>) -> DateTime<Utc> {
    floor_to(value, QUARTER_MINUTES)
}

/// UTC-gerichte starttijdstempels in `[start, end)`.
pub fn slot_grid(start: DateTime<Utc>, end: DateTime<Utc>, minutes: i64) -> Vec<DateTime<Utc>> {
    let begin = ceil_to(start, minutes);
    let mut result = Vec::new();
    let mut cursor = begin;
    let step = chrono::Duration::minutes(minutes);
    while cursor < end {
        result.push(cursor);
        cursor += step;
    }
    result
}

/// UTC-grenzen van een lokale kalenderdag.
pub fn local_day_bounds(day: NaiveDate, tz: Tz) -> (DateTime<Utc>, DateTime<Utc>) {
    let start_local = tz
        .from_local_datetime(&day.and_time(chrono::NaiveTime::MIN))
        .single()
        .expect("geldige lokale datum");
    let end_local = tz
        .from_local_datetime(&(day + chrono::Duration::days(1)).and_time(chrono::NaiveTime::MIN))
        .single()
        .expect("geldige lokale datum");
    (start_local.with_timezone(&Utc), end_local.with_timezone(&Utc))
}

/// Alle UTC-kwartierstarts van een lokale dag (92/96/100 bij DST).
pub fn local_day_quarters(day: NaiveDate, tz: Tz, minutes: i64) -> Vec<DateTime<Utc>> {
    let (start, end) = local_day_bounds(day, tz);
    slot_grid(start, end, minutes)
}

pub fn expected_quarters(day: NaiveDate, tz: Tz) -> i64 {
    let (start, end) = local_day_bounds(day, tz);
    (end - start).num_seconds() / 900
}

pub fn to_local(value: DateTime<Utc>, tz: Tz) -> DateTime<Tz> {
    value.with_timezone(&tz)
}

pub fn local_date(value: DateTime<Utc>, tz: Tz) -> NaiveDate {
    to_local(value, tz).date_naive()
}

/// ISO-8601 met `Z`-suffix, zoals `iso_z` in Python.
pub fn iso_z(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
}

/// Lokale klokuur-start als UTC; gebruikt voor uurcontracten.
///
/// Tijdens de herhaal-uur bij wintertijd levert dit twee verschillende
/// UTC-uren op die elk hun eigen vier kwartieren hebben. Bij het overslaan
/// van een uur in het voorjaar bestaat dat uur niet (23 uur op die dag).
pub fn hour_key(value: DateTime<Utc>, tz: Tz) -> DateTime<Utc> {
    let local = to_local(value, tz);
    let naive = local
        .date_naive()
        .and_time(chrono::NaiveTime::from_hms_opt(
            local.hour(),
            0,
            0,
        ).expect("hele uur"))
        .and_local_timezone(tz)
        .single();
    match naive {
        Some(dt) => dt.with_timezone(&Utc),
        // Overtollige/ontbreende lokale uur: val terug op platte UTC-uur.
        None => value
            .with_timezone(&Utc)
            .date_naive()
            .and_time(chrono::NaiveTime::from_hms_opt(value.hour(), 0, 0).expect("hele uur"))
            .and_utc(),
    }
}

pub fn group_hours(
    starts: &[DateTime<Utc>],
    tz: Tz,
) -> BTreeMap<DateTime<Utc>, Vec<DateTime<Utc>>> {
    let mut grouped: BTreeMap<DateTime<Utc>, Vec<DateTime<Utc>>> = BTreeMap::new();
    for start in starts {
        grouped.entry(hour_key(*start, tz)).or_default().push(*start);
    }
    grouped
}

pub fn duration_hours(start: DateTime<Utc>, end: DateTime<Utc>) -> f64 {
    (end - start).num_microseconds().unwrap_or(0) as f64 / 3_600_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn floor_and_ceil_quarter() {
        let dt = Utc.with_ymd_and_hms(2026, 6, 1, 12, 7, 30).unwrap();
        assert_eq!(quarter_floor(dt), Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap());
        assert_eq!(ceil_to(dt, 15), Utc.with_ymd_and_hms(2026, 6, 1, 12, 15, 0).unwrap());
        let exact = Utc.with_ymd_and_hms(2026, 6, 1, 12, 15, 0).unwrap();
        assert_eq!(ceil_to(exact, 15), exact);
    }

    #[test]
    fn winter_day_has_96_quarters_summer_day_has_92() {
        let tz = default_tz();
        // 28 maart 2026: zomertijdstart (23 uur), 25 oktober: wintertijdstart.
        let spring = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        let autumn = NaiveDate::from_ymd_opt(2026, 10, 25).unwrap();
        let winter = NaiveDate::from_ymd_opt(2026, 1, 15).unwrap();
        assert_eq!(expected_quarters(winter, tz), 96);
        assert_eq!(expected_quarters(spring, tz), 92);
        assert_eq!(expected_quarters(autumn, tz), 100);
    }

    #[test]
    fn slot_grid_is_half_open() {
        let start = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
        let end = start + Duration::hours(1);
        let grid = slot_grid(start, end, 15);
        assert_eq!(grid.len(), 4);
        assert_eq!(grid[0], start);
        assert!(grid[3] < end);
    }

    #[test]
    fn parse_datetime_handles_z_and_naive() {
        let a = parse_datetime("2026-12-30T12:00:00Z").unwrap();
        let b = parse_datetime("2026-12-30T13:00:00+01:00").unwrap();
        assert_eq!(a, b);
        let c = parse_datetime("2026-12-30T12:00:00").unwrap();
        assert_eq!(c, a);
    }
}