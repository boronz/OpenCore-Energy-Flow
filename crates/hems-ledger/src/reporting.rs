//! Rapportage voor de Kosten-tab.
//!
//! Rust-port van `hems/core/ledger/overview.py` en de bijbehorende
//! aggregaties uit `hems/api/app.py` (`ledger_overview`, `ledger_energy`,
//! `ledger_day`, `battery_history`). De uitvoer volgt exact de JSON-contracten
//! die de webinterface verwacht.

use crate::store::LedgerStore;
use chrono::{DateTime, Datelike, NaiveDate, SecondsFormat, Utc};
use chrono_tz::Tz;
use hems_core::domain::round_to;
use hems_core::timeutil::{local_day_bounds, parse_datetime};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};

pub const GROUPS: [&str; 5] = ["hour", "day", "week", "month", "year"];

fn map_f64(row: &Map<String, Value>, key: &str) -> f64 {
    row.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn map_str(row: &Map<String, Value>, key: &str) -> String {
    row.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn parse_date(value: &str) -> anyhow::Result<NaiveDate> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .map_err(|e| anyhow::anyhow!("ongeldige datum {value:?}: {e}"))
}

/// Port van `period_bounds`: accepteer `YYYY-MM`, `YYYY-MM-DD` of
/// `YYYY-MM-DD..YYYY-MM-DD`. De grenzen worden in de opgegeven tijdzone op
/// lokale middernacht gelegd en als UTC teruggegeven.
pub fn period_bounds(period: &str, tz: Tz) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    let period = period.trim();
    if let Some((left, right)) = period.split_once("..") {
        let start_day = parse_date(left)?;
        let end_day = parse_date(right)?;
        let start = local_day_bounds(start_day, tz).0;
        let end = local_day_bounds(end_day, tz).1;
        return Ok((start, end));
    }
    if period.len() == 7 {
        let year: i32 = period[0..4]
            .parse()
            .map_err(|_| anyhow::anyhow!("ongeldig jaar in periode {period:?}"))?;
        let month: u32 = period[5..7]
            .parse()
            .map_err(|_| anyhow::anyhow!("ongeldige maand in periode {period:?}"))?;
        if !(1..=12).contains(&month) {
            anyhow::bail!("ongeldige maand in periode {period:?}");
        }
        let first = NaiveDate::from_ymd_opt(year, month, 1)
            .ok_or_else(|| anyhow::anyhow!("ongeldige periode {period:?}"))?;
        let next_first = if month == 12 {
            NaiveDate::from_ymd_opt(year + 1, 1, 1)
        } else {
            NaiveDate::from_ymd_opt(year, month + 1, 1)
        }
        .ok_or_else(|| anyhow::anyhow!("ongeldige periode {period:?}"))?;
        let start = local_day_bounds(first, tz).0;
        let end = local_day_bounds(next_first, tz).0;
        return Ok((start, end));
    }
    if period.len() == 10 {
        let day = parse_date(period)?;
        return Ok(local_day_bounds(day, tz));
    }
    anyhow::bail!("periode moet YYYY-MM, YYYY-MM-DD of YYYY-MM-DD..YYYY-MM-DD zijn")
}

/// Port van `_period` uit `api/app.py`: relatieve periodes voor
/// `/api/ledger/summary` plus de kalenderperiodes van `period_bounds`.
pub fn summary_period(
    period: Option<&str>,
    tz: Tz,
    now: DateTime<Utc>,
) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    let value = period
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "today".to_string());
    let local_now = now.with_timezone(&tz);
    let today = local_now.date_naive();
    match value.as_str() {
        "today" | "vandaag" => Ok(local_day_bounds(today, tz)),
        "yesterday" | "gisteren" => {
            Ok(local_day_bounds(today - chrono::Duration::days(1), tz))
        }
        "month" | "deze-maand" | "maand" => {
            period_bounds(&today.format("%Y-%m").to_string(), tz)
        }
        "week" | "7d" | "7-dagen" => {
            let start = local_now - chrono::Duration::days(7);
            Ok((start.with_timezone(&Utc), now))
        }
        "30d" | "30-dagen" => {
            let start = local_now - chrono::Duration::days(30);
            Ok((start.with_timezone(&Utc), now))
        }
        other => period_bounds(other, tz),
    }
}

fn bucket_key(moment: &DateTime<Tz>, group: &str) -> String {
    match group {
        "hour" => moment.format("%Y-%m-%dT%H").to_string(),
        "week" => {
            let iso = moment.iso_week();
            format!("{}-W{:02}", iso.year(), iso.week())
        }
        "month" => moment.format("%Y-%m").to_string(),
        "year" => moment.format("%Y").to_string(),
        _ => moment.format("%Y-%m-%d").to_string(),
    }
}

fn bucket_label(key: &str, group: &str) -> String {
    match group {
        "hour" => format!("{}:00", &key[key.len().saturating_sub(2)..]),
        "week" => {
            let week: u32 = key
                .split("-W")
                .nth(1)
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            format!("Week {week}")
        }
        "month" | "year" => key.to_string(),
        // Python `_bucket_label` doet `day, month = key[5:10].split("-")`,
        // maar key[5:10] is "MM-DD": het label werd daardoor maand-dag
        // ("12-31") in plaats van de bedoelde Nederlandse dag-maand ("31-12").
        _ => format!("{}-{}", &key[8..10], &key[5..7]),
    }
}

fn iso_utc(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::AutoSi, false)
}

#[derive(Default)]
struct OverviewBucket {
    import_kwh: f64,
    export_kwh: f64,
    solar_kwh: f64,
    import_eur: f64,
    export_eur: f64,
    intervals: f64,
}

#[derive(Default)]
struct AssetTotals {
    kwh: f64,
    cost_eur: f64,
    solar_kwh: f64,
}

/// Port van `overview.build_overview`.
pub fn build_overview(
    store: &LedgerStore,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    group: &str,
    tz: Tz,
    standing_charges_eur: f64,
    names: &HashMap<String, String>,
) -> anyhow::Result<Value> {
    if !GROUPS.contains(&group) {
        anyhow::bail!("Onbekende groepering {group:?}");
    }
    let rows = store.energy_intervals(start, end)?;
    let mut buckets: BTreeMap<String, OverviewBucket> = BTreeMap::new();
    let mut starts: HashMap<String, DateTime<Tz>> = HashMap::new();
    for row in &rows {
        let moment = parse_datetime(&map_str(row, "interval_start"))?.with_timezone(&tz);
        let key = bucket_key(&moment, group);
        starts.entry(key.clone()).or_insert(moment);
        let bucket = buckets.entry(key).or_default();
        let import_kwh = map_f64(row, "grid_import_kwh");
        let export_kwh = map_f64(row, "grid_export_kwh");
        bucket.import_kwh += import_kwh;
        bucket.export_kwh += export_kwh;
        bucket.solar_kwh += map_f64(row, "solar_kwh");
        bucket.import_eur += import_kwh * map_f64(row, "import_price_eur_kwh");
        bucket.export_eur += export_kwh * map_f64(row, "export_price_eur_kwh");
        bucket.intervals += 1.0;
    }
    let total_intervals: f64 = buckets.values().map(|b| b.intervals).sum();
    let total_intervals = if total_intervals == 0.0 { 1.0 } else { total_intervals };
    let mut series = Vec::new();
    for (key, item) in &buckets {
        let standing = if standing_charges_eur != 0.0 {
            standing_charges_eur * item.intervals / total_intervals
        } else {
            0.0
        };
        let net = item.import_eur - item.export_eur;
        let start_iso = starts
            .get(key)
            .map(|m| m.to_rfc3339_opts(SecondsFormat::AutoSi, false))
            .unwrap_or_else(|| iso_utc(start));
        series.push(json!({
            "key": key,
            "label": bucket_label(key, group),
            "start": start_iso,
            "import_kwh": round_to(item.import_kwh, 4),
            "export_kwh": round_to(item.export_kwh, 4),
            "solar_kwh": round_to(item.solar_kwh, 4),
            "import_eur": round_to(item.import_eur, 4),
            "export_eur": round_to(item.export_eur, 4),
            "net_eur": round_to(net, 4),
            "standing_eur": round_to(standing, 4),
            "total_eur": round_to(net + standing, 4),
        }));
    }

    let summary = store.summary(start, end, standing_charges_eur)?;
    let allocations = store.allocations_between(start, end, None)?;
    let mut asset_order: Vec<String> = Vec::new();
    let mut asset_map: HashMap<String, AssetTotals> = HashMap::new();
    let mut solar_used = 0.0;
    for allocation in &allocations {
        let asset_id = map_str(allocation, "asset_id");
        if !asset_map.contains_key(&asset_id) {
            asset_order.push(asset_id.clone());
        }
        let entry = asset_map.entry(asset_id).or_default();
        entry.kwh += map_f64(allocation, "total_kwh");
        entry.cost_eur += map_f64(allocation, "cost_eur");
        let solar = map_f64(allocation, "solar_kwh");
        entry.solar_kwh += solar;
        solar_used += solar;
    }
    asset_order.sort_by(|a, b| {
        asset_map[b]
            .cost_eur
            .partial_cmp(&asset_map[a].cost_eur)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let per_asset: Vec<Value> = asset_order
        .iter()
        .map(|asset_id| {
            let entry = &asset_map[asset_id];
            json!({
                "asset_id": asset_id,
                "name": names.get(asset_id).cloned().unwrap_or_else(|| asset_id.clone()),
                "kwh": round_to(entry.kwh, 3),
                "cost_eur": round_to(entry.cost_eur, 3),
            })
        })
        .collect();

    let effective_end = end.min(Utc::now());
    let expected = ((effective_end - start).num_seconds() as f64 / 900.0).max(0.0);
    let complete = if expected > 0.0 {
        rows.len() as f64 >= expected * 0.9
    } else {
        true
    };
    let nonempty: Vec<&Value> = series
        .iter()
        .filter(|item| {
            item["total_eur"].as_f64().unwrap_or(0.0) != 0.0
                || item["import_kwh"].as_f64().unwrap_or(0.0) != 0.0
                || item["export_kwh"].as_f64().unwrap_or(0.0) != 0.0
        })
        .collect();
    let most_expensive = nonempty
        .iter()
        .max_by(|a, b| {
            a["total_eur"]
                .as_f64()
                .unwrap_or(0.0)
                .partial_cmp(&b["total_eur"].as_f64().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|item| (*item).clone());
    let cheapest = nonempty
        .iter()
        .min_by(|a, b| {
            a["total_eur"]
                .as_f64()
                .unwrap_or(0.0)
                .partial_cmp(&b["total_eur"].as_f64().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|item| (*item).clone());
    let biggest_asset = per_asset.first().cloned();
    let self_consumption_pct = if summary.solar_kwh > 0.0 {
        json!(round_to(solar_used / summary.solar_kwh * 100.0, 1))
    } else {
        Value::Null
    };

    Ok(json!({
        "period_start": iso_utc(start),
        "period_end": iso_utc(end),
        "group": group,
        "totals": {
            "total_eur": summary.total_eur,
            "energy_eur": round_to(summary.grid_import_eur - summary.grid_export_eur, 3),
            "import_eur": summary.grid_import_eur,
            "export_eur": summary.grid_export_eur,
            "standing_eur": summary.standing_charges_eur,
            "system_eur": summary.system_eur,
            "import_kwh": summary.grid_import_kwh,
            "export_kwh": summary.grid_export_kwh,
            "solar_kwh": summary.solar_kwh,
            "battery_kwh": summary.battery_kwh,
            "self_consumption_pct": self_consumption_pct,
            "per_asset": per_asset,
        },
        "series": series,
        "insights": {
            "most_expensive": most_expensive,
            "cheapest": cheapest,
            "biggest_asset": biggest_asset,
        },
        "data_quality": {
            "intervals": rows.len(),
            "expected_intervals": expected.round() as i64,
            "complete": complete,
        },
    }))
}

#[derive(Default)]
struct EnergyBucket {
    seconds: f64,
    import_kwh: f64,
    export_kwh: f64,
    solar_kwh: f64,
    battery_charge_kwh: f64,
    battery_discharge_kwh: f64,
    ev_kwh: f64,
    heat_pump_kwh: f64,
    price_weighted: f64,
    price_weight_kwh: f64,
}

/// Port van `ledger_energy` uit `api/app.py`.
pub fn build_energy(
    store: &LedgerStore,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    battery_asset_id: &str,
    names: &HashMap<String, String>,
) -> anyhow::Result<Value> {
    let duration_s = (end - start).num_seconds() as f64;
    let bucket_s: i64 = if duration_s <= 2.0 * 86400.0 {
        900
    } else if duration_s <= 14.0 * 86400.0 {
        3600
    } else if duration_s <= 60.0 * 86400.0 {
        6 * 3600
    } else {
        86400
    };
    let rows = store.energy_intervals(start, end)?;
    let mut buckets: BTreeMap<i64, EnergyBucket> = BTreeMap::new();
    for row in &rows {
        let moment = parse_datetime(&map_str(row, "interval_start"))?;
        let key = moment.timestamp().div_euclid(bucket_s) * bucket_s;
        let seconds = match parse_datetime(&map_str(row, "interval_end")) {
            Ok(slot_end) => ((slot_end - moment).num_milliseconds() as f64 / 1000.0).max(1.0),
            Err(_) => bucket_s as f64,
        };
        let bucket = buckets.entry(key).or_default();
        bucket.seconds += seconds;
        let import_kwh = map_f64(row, "grid_import_kwh");
        bucket.import_kwh += import_kwh;
        bucket.export_kwh += map_f64(row, "grid_export_kwh");
        bucket.solar_kwh += map_f64(row, "solar_kwh");
        bucket.battery_charge_kwh += map_f64(row, "battery_charge_kwh");
        bucket.battery_discharge_kwh += map_f64(row, "battery_discharge_kwh");
        bucket.ev_kwh += map_f64(row, "ev_kwh");
        bucket.heat_pump_kwh += map_f64(row, "heat_pump_kwh");
        bucket.price_weighted += map_f64(row, "import_price_eur_kwh") * import_kwh;
        bucket.price_weight_kwh += import_kwh;
    }
    let mut soc_by_bucket: BTreeMap<i64, f64> = BTreeMap::new();
    if let Ok(samples) = store.asset_soc_between(start, end, battery_asset_id) {
        for sample in &samples {
            if let Ok(sample_ts) = parse_datetime(&map_str(sample, "ts")) {
                let key = sample_ts.timestamp().div_euclid(bucket_s) * bucket_s;
                if let Some(soc) = sample.get("soc_pct").and_then(Value::as_f64) {
                    soc_by_bucket.insert(key, soc);
                }
            }
        }
    }
    let bucket_start = |key: i64| {
        DateTime::<Utc>::from_timestamp(key, 0)
            .map(|d| d.to_rfc3339_opts(SecondsFormat::AutoSi, false))
            .unwrap_or_default()
    };
    let mut series = Vec::new();
    let mut last_soc: Option<f64> = None;
    for (key, bucket) in &buckets {
        let hours = (bucket.seconds / 3600.0).max(1e-9);
        if let Some(soc) = soc_by_bucket.get(key) {
            last_soc = Some(*soc);
        }
        let price = if bucket.price_weight_kwh > 0.0 {
            bucket.price_weighted / bucket.price_weight_kwh
        } else {
            0.0
        };
        series.push(json!({
            "start": bucket_start(*key),
            "grid_import_w": round_to(bucket.import_kwh / hours * 1000.0, 1),
            "grid_export_w": round_to(bucket.export_kwh / hours * 1000.0, 1),
            "grid_w": round_to((bucket.import_kwh - bucket.export_kwh) / hours * 1000.0, 1),
            "battery_charge_w": round_to(bucket.battery_charge_kwh / hours * 1000.0, 1),
            "battery_discharge_w": round_to(bucket.battery_discharge_kwh / hours * 1000.0, 1),
            "battery_w": round_to((bucket.battery_charge_kwh - bucket.battery_discharge_kwh) / hours * 1000.0, 1),
            "ev_w": round_to(bucket.ev_kwh / hours * 1000.0, 1),
            "solar_w": round_to(bucket.solar_kwh / hours * 1000.0, 1),
            "heat_pump_w": round_to(bucket.heat_pump_kwh / hours * 1000.0, 1),
            "price_import_eur_kwh": round_to(price, 6),
            "soc_pct": last_soc.map(|value| round_to(value, 2)),
        }));
    }

    let allocations = store.allocations_between(start, end, None)?;
    let mut device_buckets: HashMap<String, BTreeMap<i64, f64>> = HashMap::new();
    let mut device_totals: HashMap<String, f64> = HashMap::new();
    for row in &allocations {
        let Ok(moment) = parse_datetime(&map_str(row, "interval_start")) else {
            continue;
        };
        let asset_id = map_str(row, "asset_id");
        let key = moment.timestamp().div_euclid(bucket_s) * bucket_s;
        let kwh = map_f64(row, "total_kwh");
        *device_buckets
            .entry(asset_id.clone())
            .or_default()
            .entry(key)
            .or_insert(0.0) += kwh;
        *device_totals.entry(asset_id).or_insert(0.0) += kwh;
    }
    let mut ordered: Vec<(String, f64)> = device_totals
        .iter()
        .map(|(asset_id, total)| (asset_id.clone(), *total))
        .collect();
    ordered.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut devices = Vec::new();
    for (asset_id, total) in ordered {
        if total <= 0.0 {
            continue;
        }
        let name = names.get(&asset_id).cloned().unwrap_or_else(|| asset_id.clone());
        let per_bucket = device_buckets.get(&asset_id).cloned().unwrap_or_default();
        let mut device_series = Vec::new();
        for (key, bucket) in &buckets {
            let hours = (bucket.seconds / 3600.0).max(1e-9);
            let power = per_bucket.get(key).copied().unwrap_or(0.0);
            device_series.push(json!({
                "start": bucket_start(*key),
                "power_w": round_to(power / hours * 1000.0, 1),
            }));
        }
        devices.push(json!({
            "asset_id": asset_id,
            "name": name,
            "kwh": round_to(total, 3),
            "series": device_series,
        }));
    }

    Ok(json!({
        "bucket_s": bucket_s,
        "start": iso_utc(start),
        "end": iso_utc(end),
        "series": series,
        "devices": devices,
    }))
}

#[derive(Default)]
struct DayAssetTotals {
    kwh: f64,
    cost_eur: f64,
    grid_kwh: f64,
    solar_kwh: f64,
    battery_kwh: f64,
}

/// Port van `ledger_day` uit `api/app.py`.
pub fn build_day(
    store: &LedgerStore,
    day: NaiveDate,
    tz: Tz,
    standing_charges_eur: f64,
    names: &HashMap<String, String>,
) -> anyhow::Result<Value> {
    let (start, end) = local_day_bounds(day, tz);
    let summary = store.summary(start, end, standing_charges_eur)?;
    let rows = store.energy_intervals(start, end)?;
    let mut intervals: Vec<Value> = rows
        .iter()
        .map(|row| {
            let import_kwh = map_f64(row, "grid_import_kwh");
            let export_kwh = map_f64(row, "grid_export_kwh");
            json!({
                "start": row.get("interval_start").cloned().unwrap_or(Value::Null),
                "end": row.get("interval_end").cloned().unwrap_or(Value::Null),
                "import_kwh": row.get("grid_import_kwh").cloned().unwrap_or(json!(0.0)),
                "export_kwh": row.get("grid_export_kwh").cloned().unwrap_or(json!(0.0)),
                "import_eur": round_to(import_kwh * map_f64(row, "import_price_eur_kwh"), 4),
                "export_eur": round_to(export_kwh * map_f64(row, "export_price_eur_kwh"), 4),
                "solar_kwh": row.get("solar_kwh").cloned().unwrap_or(json!(0.0)),
            })
        })
        .collect();
    intervals.sort_by(|a, b| {
        b["import_eur"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["import_eur"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    intervals.truncate(12);

    let allocations = store.allocations_between(start, end, None)?;
    let mut asset_order: Vec<String> = Vec::new();
    let mut per_asset_map: HashMap<String, DayAssetTotals> = HashMap::new();
    for allocation in &allocations {
        let asset_id = map_str(allocation, "asset_id");
        if !per_asset_map.contains_key(&asset_id) {
            asset_order.push(asset_id.clone());
        }
        let entry = per_asset_map.entry(asset_id).or_default();
        entry.kwh += map_f64(allocation, "total_kwh");
        entry.cost_eur += map_f64(allocation, "cost_eur");
        entry.grid_kwh += map_f64(allocation, "grid_kwh");
        entry.solar_kwh += map_f64(allocation, "solar_kwh");
        entry.battery_kwh += map_f64(allocation, "battery_kwh");
    }
    asset_order.sort_by(|a, b| {
        per_asset_map[b]
            .cost_eur
            .partial_cmp(&per_asset_map[a].cost_eur)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let per_asset: Vec<Value> = asset_order
        .iter()
        .map(|asset_id| {
            let entry = &per_asset_map[asset_id];
            json!({
                "asset_id": asset_id,
                "name": names.get(asset_id).cloned().unwrap_or_else(|| asset_id.clone()),
                "kwh": round_to(entry.kwh, 3),
                "cost_eur": round_to(entry.cost_eur, 3),
                "grid_kwh": round_to(entry.grid_kwh, 3),
                "solar_kwh": round_to(entry.solar_kwh, 3),
                "battery_kwh": round_to(entry.battery_kwh, 3),
            })
        })
        .collect();

    Ok(json!({
        "day": day.format("%Y-%m-%d").to_string(),
        "totals": summary,
        "intervals": intervals,
        "per_asset": per_asset,
    }))
}

/// Port van `battery_history` uit `api/app.py`: SoC- en vermogenspunten,
/// downsampled tot ongeveer 600 punten met behoud van het laatste punt.
pub fn battery_history(
    store: &LedgerStore,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    asset_id: &str,
) -> anyhow::Result<Value> {
    let rows = store.asset_samples_between(start, end, Some(asset_id))?;
    let mut samples: Vec<Value> = Vec::new();
    for row in &rows {
        let Some(soc) = row.get("soc_pct").and_then(Value::as_f64) else {
            continue;
        };
        samples.push(json!({
            "ts": row.get("ts").cloned().unwrap_or(Value::Null),
            "soc_pct": round_to(soc, 2),
            "power_w": round_to(map_f64(row, "power_w"), 1),
        }));
    }
    let stride = std::cmp::max(1, (samples.len() + 599) / 600);
    if stride > 1 && !samples.is_empty() {
        let mut downsampled: Vec<Value> = samples.iter().step_by(stride as usize).cloned().collect();
        if (samples.len() - 1) % stride as usize != 0 {
            if let Some(last) = samples.last() {
                downsampled.push(last.clone());
            }
        }
        samples = downsampled;
    }
    Ok(json!({"asset_id": asset_id, "samples": samples}))
}
