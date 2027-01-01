//! Berekening van de ERE/E-Flux-laadvergoeding.
//!
//! Rust-port van `hems/core/ledger/compensation.py`. Twee varianten: een vast
//! tarief per kWh, of dynamisch `(uurmarktprijs + vaste toeslag) x
//! (1 + toeslagpercentage)`. Bij een ontbrekende of nul marktprijs geldt het
//! vaste back-uptarief; bij een negatieve marktprijs telt het energiedeel als
//! nul, maar blijven toeslag en percentage gelden.

use chrono::{DateTime, Timelike, Utc};
use hems_core::domain::PriceSlot;
use std::collections::BTreeMap;

/// Vergoeding per kWh voor één (uur- of kwartier)marktprijs.
pub fn per_kwh(
    mode: &str,
    market_price_eur_kwh: Option<f64>,
    fixed_rate_eur_kwh: f64,
    surcharge_eur_kwh: f64,
    surcharge_pct: f64,
    backup_rate_eur_kwh: f64,
) -> f64 {
    if mode == "fixed" {
        return fixed_rate_eur_kwh.max(0.0);
    }
    let Some(market) = market_price_eur_kwh else {
        return backup_rate_eur_kwh.max(0.0);
    };
    if market.abs() < 1e-9 {
        return backup_rate_eur_kwh.max(0.0);
    }
    let energy = market.max(0.0);
    ((energy + surcharge_eur_kwh) * (1.0 + surcharge_pct / 100.0)).max(0.0)
}

/// Tijdsgewogen vergoeding per kWh over de sessie.
///
/// `interval = "hour"` middelt de marktprijs eerst per klokuur (zoals
/// E-Flux doet); `"quarter"` gebruikt ieder kwartierslot afzonderlijk.
pub fn average_rate(
    slots: &[PriceSlot],
    mode: &str,
    fixed_rate_eur_kwh: f64,
    surcharge_eur_kwh: f64,
    surcharge_pct: f64,
    backup_rate_eur_kwh: f64,
    interval: &str,
) -> Option<f64> {
    if slots.is_empty() {
        return None;
    }
    let groups: Vec<Vec<&PriceSlot>> = if interval == "quarter" {
        slots.iter().map(|slot| vec![slot]).collect()
    } else {
        let mut buckets: BTreeMap<DateTime<Utc>, Vec<&PriceSlot>> = BTreeMap::new();
        for slot in slots {
            let hour = slot
                .start
                .with_minute(0)
                .and_then(|v| v.with_second(0))
                .and_then(|v| v.with_nanosecond(0))
                .unwrap_or(slot.start);
            buckets.entry(hour).or_default().push(slot);
        }
        buckets.into_values().collect()
    };
    let mut total_hours = 0.0;
    let mut weighted = 0.0;
    for group in groups {
        let hours: f64 = group.iter().map(|slot| slot.duration_h().max(0.0)).sum();
        if hours <= 0.0 {
            continue;
        }
        let mut priced_hours = 0.0;
        let mut market_sum = 0.0;
        for slot in &group {
            if let Some(price) = slot.market_eur_kwh {
                let weight = slot.duration_h().max(0.0);
                priced_hours += weight;
                market_sum += price * weight;
            }
        }
        let market = if priced_hours > 0.0 {
            Some(market_sum / priced_hours)
        } else {
            None
        };
        let rate = per_kwh(
            mode,
            market,
            fixed_rate_eur_kwh,
            surcharge_eur_kwh,
            surcharge_pct,
            backup_rate_eur_kwh,
        );
        weighted += rate * hours;
        total_hours += hours;
    }
    if total_hours > 0.0 {
        Some(weighted / total_hours)
    } else {
        None
    }
}
