//! Context voor taken: één platte, getypeerde momentopname.
//!
//! Rust-port van `hems/core/tasks/context.py`. De context is de enige brug
//! tussen de runtime en de taalevaluatie. Ontbrekende waarden zijn `null`
//! (None) en nooit `0`: een taak mag niet ingrijpen op basis van een aanname.

use crate::domain::{
    AssetState, HouseState, Plan, PlanSlot, PriceSeries, PriceSlot, SafetyStatus,
};
use chrono::{DateTime, Datelike, Duration, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde_json::{json, Value};
use std::collections::HashMap;

/// Een prijsverschil kleiner dan dit telt als "vlak" en levert niveau "normaal".
pub const FLAT_SPAN_EUR_KWH: f64 = 0.03;

#[derive(Debug, Clone)]
pub struct TaskContext {
    pub now: DateTime<Utc>,
    pub local: DateTime<Tz>,
    pub values: HashMap<String, Value>,
    pub assets: HashMap<String, AssetState>,
}

impl TaskContext {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }

    pub fn asset(&self, asset_id: &str) -> Option<&AssetState> {
        self.assets.get(asset_id)
    }
}

/// Port van `classify_price`: classificeer de prijs binnen de dagrange in vijf
/// niveaus.
pub fn classify_price(
    current_eur_kwh: f64,
    day_min_eur_kwh: f64,
    day_max_eur_kwh: f64,
    flat_span_eur_kwh: f64,
) -> &'static str {
    let span = (day_max_eur_kwh - day_min_eur_kwh).max(0.0);
    if span <= 0.0 || span < flat_span_eur_kwh.max(0.0) {
        return "normal";
    }
    let position = (current_eur_kwh - day_min_eur_kwh) / span;
    if position <= 0.20 {
        "very_cheap"
    } else if position <= 0.40 {
        "cheap"
    } else if position <= 0.60 {
        "normal"
    } else if position <= 0.80 {
        "expensive"
    } else {
        "very_expensive"
    }
}

fn slot_for(plan: Option<&Plan>, now: DateTime<Utc>) -> Option<PlanSlot> {
    let Some(plan) = plan else {
        return None;
    };
    if plan.slots.is_empty() {
        return None;
    }
    if let Some(slot) = plan.slots.iter().find(|slot| slot.start <= now && now < slot.end) {
        return Some(slot.clone());
    }
    plan.slots.first().cloned()
}

fn price_window(prices: &PriceSeries, now: DateTime<Utc>, hours: i64) -> Vec<PriceSlot> {
    let end = now + Duration::hours(hours);
    let window: Vec<PriceSlot> = prices
        .slots
        .iter()
        .filter(|slot| slot.end > now && slot.start < end)
        .cloned()
        .collect();
    if window.len() >= 2 {
        return window;
    }
    prices
        .slots
        .iter()
        .filter(|slot| slot.end > now)
        .take(96)
        .cloned()
        .collect()
}

fn iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false)
}

/// Port van `build_context`: bouw de context uit de actuele runtime-toestand.
#[allow(clippy::too_many_arguments)]
pub fn build_context(
    now: DateTime<Utc>,
    tz: Tz,
    house: &HouseState,
    plan: Option<&Plan>,
    prices: Option<&PriceSeries>,
    safety: &SafetyStatus,
    ev_mode: &str,
    fuse_a: f64,
    grid_phases: i64,
) -> TaskContext {
    let local = now.with_timezone(&tz);
    let mut values: HashMap<String, Value> = HashMap::new();

    values.insert("time.weekday".to_string(), json!(local.weekday().num_days_from_monday()));
    values.insert("time.is_weekend".to_string(), json!(local.weekday().num_days_from_monday() >= 5));
    values.insert(
        "time.minute_of_day".to_string(),
        json!(local.hour() * 60 + local.minute()),
    );
    values.insert("time.hour".to_string(), json!(local.hour()));
    values.insert("time.local_time".to_string(), json!(local.format("%H:%M").to_string()));

    let window = prices
        .map(|prices| price_window(prices, now, 24))
        .unwrap_or_default();
    let current = prices.and_then(|prices| prices.at(now)).cloned();
    if let Some(current) = &current {
        values.insert("price.now_import_ct".to_string(), json!(current.import_ct_kwh()));
        values.insert("price.now_export_ct".to_string(), json!(current.export_ct_kwh()));
        values.insert("price.negative".to_string(), json!(current.is_negative()));
        values.insert("price.source".to_string(), json!(current.source.as_str()));
    } else {
        for key in ["price.now_import_ct", "price.now_export_ct", "price.negative", "price.source"] {
            values.insert(key.to_string(), Value::Null);
        }
    }
    if !window.is_empty() {
        let imports: Vec<f64> = window.iter().map(|slot| slot.import_eur_kwh).collect();
        let exports: Vec<f64> = window.iter().map(|slot| slot.export_eur_kwh).collect();
        let min_import = imports.iter().cloned().fold(f64::INFINITY, f64::min);
        let max_import = imports.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let avg_import = imports.iter().sum::<f64>() / imports.len() as f64;
        let min_export = exports.iter().cloned().fold(f64::INFINITY, f64::min);
        let max_export = exports.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        values.insert("price.min_24h_ct".to_string(), json!(min_import * 100.0));
        values.insert("price.max_24h_ct".to_string(), json!(max_import * 100.0));
        values.insert("price.avg_24h_ct".to_string(), json!(avg_import * 100.0));
        values.insert("price.min_export_24h_ct".to_string(), json!(min_export * 100.0));
        values.insert("price.max_export_24h_ct".to_string(), json!(max_export * 100.0));
        if let Some(current) = &current {
            values.insert(
                "price.level".to_string(),
                json!(classify_price(
                    current.import_eur_kwh,
                    min_import,
                    max_import,
                    FLAT_SPAN_EUR_KWH
                )),
            );
            let count = imports
                .iter()
                .filter(|value| **value <= current.import_eur_kwh)
                .count();
            values.insert(
                "price.rank_pct_24h".to_string(),
                json!(crate::domain::round_to(
                    100.0 * count as f64 / imports.len() as f64,
                    1
                )),
            );
        } else {
            values.insert("price.level".to_string(), Value::Null);
            values.insert("price.rank_pct_24h".to_string(), Value::Null);
        }
        let cheapest = window
            .iter()
            .min_by(|a, b| a.import_eur_kwh.partial_cmp(&b.import_eur_kwh).unwrap_or(std::cmp::Ordering::Equal))
            .expect("niet-lege prijsreeks");
        values.insert(
            "price.cheapest_quarter_start".to_string(),
            json!(iso(cheapest.start)),
        );
        values.insert(
            "price.is_cheapest_quarter".to_string(),
            json!(cheapest.start <= now && now < cheapest.end),
        );
        let future: Vec<&PriceSlot> = window.iter().filter(|slot| slot.start >= now).collect();
        let next_cheap = future
            .iter()
            .min_by(|a, b| a.import_eur_kwh.partial_cmp(&b.import_eur_kwh).unwrap_or(std::cmp::Ordering::Equal))
            .map(|slot| iso(slot.start));
        values.insert(
            "price.next_cheap_start".to_string(),
            future
                .is_empty()
                .then_some(Value::Null)
                .unwrap_or_else(|| json!(next_cheap)),
        );
    } else {
        for key in [
            "price.min_24h_ct",
            "price.max_24h_ct",
            "price.avg_24h_ct",
            "price.min_export_24h_ct",
            "price.max_export_24h_ct",
            "price.level",
            "price.rank_pct_24h",
            "price.cheapest_quarter_start",
            "price.next_cheap_start",
        ] {
            values.insert(key.to_string(), Value::Null);
        }
        values.insert("price.is_cheapest_quarter".to_string(), Value::Null);
    }

    let battery = house.battery.as_ref();
    values.insert(
        "battery.online".to_string(),
        battery.map(|b| json!(b.online)).unwrap_or(Value::Null),
    );
    values.insert(
        "battery.soc_pct".to_string(),
        battery.map(|b| json!(b.soc_pct)).unwrap_or(Value::Null),
    );
    values.insert(
        "battery.power_w".to_string(),
        battery.map(|b| json!(b.power_w)).unwrap_or(Value::Null),
    );
    values.insert(
        "battery.charging".to_string(),
        battery.map(|b| json!(b.power_w > 50.0)).unwrap_or(Value::Null),
    );
    values.insert(
        "battery.discharging".to_string(),
        battery.map(|b| json!(b.power_w < -50.0)).unwrap_or(Value::Null),
    );
    values.insert(
        "battery.reserve_pct".to_string(),
        battery.map(|b| json!(b.reserve_soc_pct)).unwrap_or(Value::Null),
    );
    values.insert(
        "battery.reserve_reached".to_string(),
        battery
            .map(|b| json!(b.soc_pct <= b.reserve_soc_pct + 0.5))
            .unwrap_or(Value::Null),
    );
    values.insert(
        "battery.max_charge_w".to_string(),
        battery.map(|b| json!(b.max_charge_w)).unwrap_or(Value::Null),
    );
    values.insert(
        "battery.max_discharge_w".to_string(),
        battery.map(|b| json!(b.max_discharge_w)).unwrap_or(Value::Null),
    );

    let ev = house.ev.as_ref();
    values.insert(
        "ev.connected".to_string(),
        ev.map(|e| json!(e.connected)).unwrap_or(Value::Null),
    );
    values.insert(
        "ev.charging".to_string(),
        ev.map(|e| json!(e.charging)).unwrap_or(Value::Null),
    );
    values.insert(
        "ev.soc_pct".to_string(),
        ev.map(|e| e.soc_pct.map(|v| json!(v)).unwrap_or(Value::Null))
            .unwrap_or(Value::Null),
    );
    values.insert(
        "ev.target_pct".to_string(),
        ev.map(|e| json!(e.target_soc_pct)).unwrap_or(Value::Null),
    );
    values.insert(
        "ev.minimum_pct".to_string(),
        ev.map(|e| json!(e.minimum_soc_pct)).unwrap_or(Value::Null),
    );
    values.insert(
        "ev.power_w".to_string(),
        ev.map(|e| json!(e.power_w)).unwrap_or(Value::Null),
    );
    values.insert(
        "ev.current_a".to_string(),
        ev.map(|e| json!(e.current_a)).unwrap_or(Value::Null),
    );
    values.insert(
        "ev.energy_needed_kwh".to_string(),
        ev.map(|e| e.energy_needed_kwh.map(|v| json!(v)).unwrap_or(Value::Null))
            .unwrap_or(Value::Null),
    );
    values.insert("ev.mode".to_string(), json!(ev_mode));
    values.insert(
        "ev.departure_in_min".to_string(),
        ev.and_then(|e| e.departure)
            .map(|departure| {
                json!((((departure - now).num_milliseconds() as f64) / 60000.0).max(0.0))
            })
            .unwrap_or(Value::Null),
    );
    values.insert(
        "ev.session_id".to_string(),
        ev.map(|e| e.session_id.clone().map(|v| json!(v)).unwrap_or(Value::Null))
            .unwrap_or(Value::Null),
    );

    let meter = house.meter.as_ref();
    values.insert(
        "grid.import_w".to_string(),
        meter.map(|m| json!(m.net_power_w().max(0.0))).unwrap_or(Value::Null),
    );
    values.insert(
        "grid.export_w".to_string(),
        meter.map(|m| json!((-m.net_power_w()).max(0.0))).unwrap_or(Value::Null),
    );
    values.insert(
        "grid.max_phase_a".to_string(),
        meter.map(|m| json!(m.max_current_a())).unwrap_or(Value::Null),
    );
    values.insert("grid.fuse_a".to_string(), json!(fuse_a));
    values.insert("grid.phases".to_string(), json!(grid_phases));
    values.insert("grid.headroom_a".to_string(), json!(safety.headroom_a));
    values.insert("grid.dlb_active".to_string(), json!(safety.dlb_active));
    values.insert(
        "grid.emergency_active".to_string(),
        json!(safety.emergency_active),
    );

    values.insert("house.pv_w".to_string(), json!(house.pv_power_w));
    values.insert("house.baseload_w".to_string(), json!(house.baseload_w));
    values.insert(
        "house.hp_w".to_string(),
        house
            .thermal
            .as_ref()
            .map(|thermal| json!(thermal.power_w))
            .unwrap_or(Value::Null),
    );

    let slot = slot_for(plan, now);
    values.insert("plan.available".to_string(), json!(plan.is_some()));
    values.insert(
        "plan.feasible".to_string(),
        plan.map(|plan| json!(plan.feasible)).unwrap_or(Value::Null),
    );
    values.insert(
        "plan.id".to_string(),
        plan.map(|plan| json!(plan.plan_id)).unwrap_or(Value::Null),
    );
    values.insert(
        "plan.strategy".to_string(),
        plan.map(|plan| json!(plan.strategy.as_str())).unwrap_or(Value::Null),
    );
    values.insert(
        "plan.ev_current_a".to_string(),
        slot.as_ref().map(|slot| json!(slot.ev_current_a)).unwrap_or(Value::Null),
    );
    values.insert(
        "plan.ev_power_w".to_string(),
        slot.as_ref().map(|slot| json!(slot.ev_power_w)).unwrap_or(Value::Null),
    );
    values.insert(
        "plan.battery_w".to_string(),
        slot.as_ref()
            .map(|slot| json!(slot.battery_charge_w - slot.battery_discharge_w))
            .unwrap_or(Value::Null),
    );
    values.insert(
        "plan.reason".to_string(),
        slot.as_ref()
            .map(|slot| json!(slot.reason.as_str()))
            .unwrap_or(Value::Null),
    );
    values.insert(
        "plan.curtail_w".to_string(),
        slot.as_ref().map(|slot| json!(slot.curtail_w)).unwrap_or(Value::Null),
    );

    let mut assets: HashMap<String, AssetState> = house
        .assets
        .iter()
        .map(|asset| (asset.asset_id.clone(), asset.clone()))
        .collect();
    if meter.is_some() && !assets.contains_key("grid_meter") {
        if let Ok(grid_state) = serde_json::from_value::<AssetState>(json!({
            "asset_id": "grid_meter",
            "kind": "grid_meter",
        })) {
            assets.insert("grid_meter".to_string(), grid_state);
        }
    }
    for (asset_id, state) in &assets {
        values.insert(format!("asset.{asset_id}.online"), json!(state.online));
        values.insert(format!("asset.{asset_id}.power_w"), json!(state.power_w));
        values.insert(
            format!("asset.{asset_id}.soc_pct"),
            state.soc_pct.map(|v| json!(v)).unwrap_or(Value::Null),
        );
    }

    TaskContext {
        now,
        local,
        values,
        assets,
    }
}

/// Begin van de lokale dag als UTC-tijdstip.
pub fn local_today(now: DateTime<Utc>, tz: Tz) -> DateTime<Utc> {
    let local = now.with_timezone(&tz);
    let date = local.date_naive();
    tz.from_local_datetime(&date.and_time(NaiveTime::MIN))
        .single()
        .map(|value| value.with_timezone(&Utc))
        .unwrap_or(now)
}
