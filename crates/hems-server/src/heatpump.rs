//! Warmtepomp-overzicht: port van de Python-API `/api/heatpump` en de
//! integratiehelpers uit `api/app.py` (`_integrate_kwh`, `_integrate_cost`,
//! `_daily_counter_delta`).

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{round_to, AssetKind, Capability, HouseState};
use hems_core::timeutil::{parse_datetime, tz_or};
use hems_ledger::reporting::summary_period;
use hems_ledger::LedgerStore;
use serde_json::{json, Map, Value};

/// Integreer een vermogensreeks naar kWh met de trapeziumregel.
pub fn integrate_kwh(points: &[(DateTime<Utc>, f64)]) -> f64 {
    let mut ordered = points.to_vec();
    ordered.sort_by_key(|item| item.0);
    let mut total = 0.0;
    for pair in ordered.windows(2) {
        let (t0, v0) = pair[0];
        let (t1, v1) = pair[1];
        let hours = (t1 - t0).num_milliseconds() as f64 / 3_600_000.0;
        if hours > 0.0 {
            total += (v0 + v1) / 2.0 * hours / 1000.0;
        }
    }
    round_to(total, 3)
}

/// Dagdelta van een cumulatieve energieteller; `None` bij reset of geen data.
pub fn daily_counter_delta(
    points: &[(DateTime<Utc>, f64)],
    start: DateTime<Utc>,
) -> Option<f64> {
    let mut ordered = points.to_vec();
    ordered.sort_by_key(|item| item.0);
    let before: Vec<f64> = ordered
        .iter()
        .filter(|(ts, _)| *ts <= start)
        .map(|(_, value)| *value)
        .collect();
    let after: Vec<f64> = ordered
        .iter()
        .filter(|(ts, _)| *ts > start)
        .map(|(_, value)| *value)
        .collect();
    let baseline = if let Some(last) = before.last() {
        *last
    } else if let Some(first) = after.first() {
        *first
    } else {
        return None;
    };
    let last_after = *after.last()?;
    let delta = last_after - baseline;
    if delta < 0.0 {
        return None;
    }
    Some(round_to(delta, 3))
}

/// Integreer vermogen naar kosten met de prijs per kwartier.
pub fn integrate_cost(
    store: &LedgerStore,
    points: &[(DateTime<Utc>, f64)],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> f64 {
    let mut ordered = points.to_vec();
    ordered.sort_by_key(|item| item.0);
    let mut total = 0.0;
    for pair in ordered.windows(2) {
        let (t0, v0) = pair[0];
        let (t1, v1) = pair[1];
        let left = t0.max(start);
        let right = t1.min(end);
        if right <= left {
            continue;
        }
        let hours = (right - left).num_milliseconds() as f64 / 3_600_000.0;
        let energy = (v0 + v1) / 2.0 * hours / 1000.0;
        let midpoint = left + (right - left) / 2;
        if let Ok(Some(price)) = store.price_at(midpoint) {
            total += energy * price.import_eur_kwh;
        }
    }
    round_to(total, 3)
}

fn map_f64(row: &Map<String, Value>, key: &str) -> f64 {
    row.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn map_str(row: &Map<String, Value>, key: &str) -> String {
    row.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn empty_payload() -> Value {
    json!({
        "asset": null,
        "state": null,
        "extra": {},
        "health": "unknown",
        "read_only": true,
        "today": {"electric_kwh": 0.0, "heat_kwh": 0.0, "cost_eur": 0.0, "cop": null},
        "season": {"electric_kwh": null, "heat_kwh": null, "cop": null},
        "series": {"ts": [], "power_w": [], "cop": []},
        "warnings": [],
    })
}

/// Port van de Python-handler `heatpump()`.
pub fn build_heatpump_payload(
    store: &LedgerStore,
    config: &HemsConfig,
    house: &HouseState,
    now: DateTime<Utc>,
    health: Option<&str>,
    adapter_warnings: &[String],
) -> anyhow::Result<Value> {
    let Some(asset) = config
        .assets
        .iter()
        .find(|item| item.kind == AssetKind::HeatPump)
    else {
        return Ok(empty_payload());
    };
    let state = house.assets.iter().find(|item| item.asset_id == asset.id);
    let tz = tz_or(&config.site.timezone);
    let (start, _) = summary_period(Some("today"), tz, now)?;
    let allocations = store.allocations_between(start, now, Some(&asset.id))?;
    let electric_kwh = round_to(
        allocations
            .iter()
            .map(|row| map_f64(row, "total_kwh"))
            .sum::<f64>(),
        3,
    );
    let mut cost_eur = round_to(
        allocations
            .iter()
            .map(|row| map_f64(row, "cost_eur"))
            .sum::<f64>(),
        3,
    );

    let rows = store.asset_samples_between(now - Duration::hours(24), now, None)?;
    let mut heat_points: Vec<(DateTime<Utc>, f64)> = Vec::new();
    let mut power_points: Vec<(DateTime<Utc>, f64)> = Vec::new();
    let mut counter_points: Vec<(DateTime<Utc>, f64)> = Vec::new();
    let mut series: Vec<(DateTime<Utc>, f64, Option<f64>)> = Vec::new();
    for row in &rows {
        if map_str(row, "asset_id") != asset.id {
            continue;
        }
        let Ok(ts) = parse_datetime(&map_str(row, "ts")) else {
            continue;
        };
        let power = map_f64(row, "power_w");
        if start <= ts && ts <= now {
            power_points.push((ts, power));
        }
        let payload: Map<String, Value> = row
            .get("extra_json")
            .and_then(Value::as_str)
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        if let Some(raw) = payload.get("power_out_w") {
            if !raw.is_null() {
                let value = raw
                    .as_f64()
                    .or_else(|| raw.as_str().and_then(|text| text.parse().ok()));
                if let Some(value) = value {
                    if start <= ts && ts <= now {
                        heat_points.push((ts, value));
                    }
                }
            }
        }
        if let Some(counter) = payload.get("energy_electric_kwh").and_then(Value::as_f64) {
            counter_points.push((ts, counter));
        }
        let cop_value = payload
            .get("cop")
            .and_then(Value::as_f64)
            .map(|value| round_to(value, 2));
        series.push((ts, round_to(power, 1), cop_value));
    }
    let step = std::cmp::max(1, series.len() / 480);
    if series.len() > 1 && step > 1 {
        series = series.iter().step_by(step).cloned().collect();
    }
    let heat_today = integrate_kwh(&heat_points);
    let extra = state.map(|state| state.extra.clone()).unwrap_or_default();

    // Een dagverbruik boven het fysieke maximum kan alleen door een cumulatieve
    // teller of een datumfout ontstaan. Reken dan terug uit de gemeten
    // vermogensreeks, zodat kWh, kosten en COP dezelfde basis hebben.
    let elapsed_h = (((now - start).num_milliseconds() as f64) / 3_600_000.0).max(0.1);
    let max_power_w = asset
        .limits
        .max_power_w
        .unwrap_or(0.0)
        .max(config.heat_pump.max_power_w);
    let measured_electric = integrate_kwh(&power_points);
    let max_daily_kwh = max_power_w * elapsed_h / 1000.0 * 1.25;
    let mut electric_kwh = electric_kwh;
    let mut correction = String::new();
    let counter_delta = daily_counter_delta(&counter_points, start);
    if electric_kwh > max_daily_kwh {
        if let Some(delta) = counter_delta {
            if delta > 0.0 && delta <= max_daily_kwh {
                electric_kwh = delta;
                let mut energy_cost = integrate_cost(store, &power_points, start, now);
                if measured_electric > 0.0 {
                    energy_cost *= delta / measured_electric;
                }
                cost_eur = round_to(energy_cost, 3);
                correction = "Warmtepomp-dagcijfers uit de cumulatieve meterstand.".to_string();
            } else if measured_electric > 0.0 {
                electric_kwh = measured_electric;
                cost_eur = integrate_cost(store, &power_points, start, now);
                correction = "Warmtepomp-dagcijfers gecorrigeerd uit de vermogensreeks.".to_string();
            }
        } else if measured_electric > 0.0 {
            electric_kwh = measured_electric;
            cost_eur = integrate_cost(store, &power_points, start, now);
            correction = "Warmtepomp-dagcijfers gecorrigeerd uit de vermogensreeks.".to_string();
        }
    } else if cost_eur > 5.0f64.max(electric_kwh * 2.0) && !power_points.is_empty() {
        cost_eur = integrate_cost(store, &power_points, start, now);
        correction = "Warmtepomp-kosten gecontroleerd tegen de kwartierprijzen.".to_string();
    }

    let write_caps = [
        Capability::SetPower,
        Capability::SetCurrent,
        Capability::SetOnOff,
        Capability::SetChargingProfile,
        Capability::SetSocTarget,
        Capability::SetPhaseMode,
        Capability::Curtail,
        Capability::SgReady,
    ];
    let read_only = !asset
        .capabilities
        .iter()
        .any(|capability| write_caps.contains(capability));

    let mut warnings: Vec<String> = adapter_warnings
        .iter()
        .skip(adapter_warnings.len().saturating_sub(5))
        .cloned()
        .collect();
    if !correction.is_empty() {
        warnings.push(correction);
    }
    let ts_series: Vec<String> = series
        .iter()
        .map(|(ts, _, _)| ts.to_rfc3339_opts(SecondsFormat::AutoSi, false))
        .collect();
    let power_series: Vec<f64> = series.iter().map(|(_, power, _)| *power).collect();
    let cop_series: Vec<Option<f64>> = series.iter().map(|(_, _, cop)| *cop).collect();

    let season_value = |key: &str| extra.get(key).cloned().unwrap_or(Value::Null);
    Ok(json!({
        "asset": asset,
        "state": state,
        "extra": extra,
        "health": health.unwrap_or("unknown"),
        "read_only": read_only,
        "today": {
            "electric_kwh": electric_kwh,
            "heat_kwh": heat_today,
            "cost_eur": cost_eur,
            "cop": if electric_kwh > 0.0 { Some(round_to(heat_today / electric_kwh, 2)) } else { None },
        },
        "season": {
            "electric_kwh": season_value("energy_electric_kwh"),
            "heat_kwh": season_value("energy_heat_kwh"),
            "cop": season_value("cop_seasonal"),
        },
        "series": {
            "ts": ts_series,
            "power_w": power_series,
            "cop": cop_series,
        },
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use hems_core::domain::{
        AssetState, LedgerInterval, PriceSeries, PriceSlot, PriceSource,
    };
    use hems_ledger::allocation::IntervalFlows;
    use hems_ledger::Database;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn store() -> LedgerStore {
        LedgerStore::new(Arc::new(Database::open("sqlite:///:memory:").unwrap()))
    }

    fn config(max_power_w: f64, write_cap: bool) -> HemsConfig {
        let mut config = HemsConfig::default();
        let capabilities = if write_cap {
            json!(["set_power"])
        } else {
            json!([])
        };
        config.assets = serde_json::from_value(json!([{
            "id": "heat_pump",
            "name": "Warmtepomp",
            "kind": "heat_pump",
            "adapter": "simulator",
            "enabled": true,
            "capabilities": capabilities,
            "limits": {"max_power_w": max_power_w},
        }]))
        .unwrap();
        config.heat_pump.max_power_w = max_power_w;
        config
    }

    fn house() -> HouseState {
        let mut house = HouseState::default();
        house.assets = serde_json::from_value(json!([{
            "asset_id": "heat_pump",
            "kind": "heat_pump",
            "power_w": 1500.0,
            "online": true,
            "extra": {
                "power_out_w": 4500.0,
                "cop": 3.5,
                "energy_electric_kwh": 123.4,
                "energy_heat_kwh": 456.7,
                "cop_seasonal": 3.8
            }
        }]))
        .unwrap();
        house
    }

    fn sample(ts: DateTime<Utc>, power: f64, extra: Value) -> AssetState {
        serde_json::from_value(json!({
            "asset_id": "heat_pump",
            "kind": "heat_pump",
            "ts": ts,
            "power_w": power,
            "online": true,
            "extra": extra,
        }))
        .unwrap()
    }

    fn save_allocation(store: &LedgerStore, start: DateTime<Utc>, kwh: f64, cost: f64) {
        let flows = IntervalFlows {
            start,
            end: start + Duration::minutes(15),
            grid_import_kwh: kwh,
            grid_export_kwh: 0.0,
            solar_kwh: 0.0,
            battery_charge_kwh: 0.0,
            battery_discharge_kwh: 0.0,
            ev_kwh: 0.0,
            heat_pump_kwh: kwh,
            baseload_kwh: 0.0,
            cost_eur: cost,
            loads: BTreeMap::from([("heat_pump".to_string(), kwh)]),
            import_price_eur_kwh: 0.30,
            export_price_eur_kwh: 0.10,
        };
        let allocations = vec![LedgerInterval {
            interval_start: start,
            interval_end: start + Duration::minutes(15),
            asset_id: "heat_pump".to_string(),
            grid_kwh: kwh,
            solar_kwh: 0.0,
            battery_kwh: 0.0,
            total_kwh: kwh,
            import_price_eur_kwh: 0.30,
            export_price_eur_kwh: 0.10,
            cost_eur: cost,
            detail: Default::default(),
        }];
        store
            .save_energy_interval(&flows, &json!({}), None, &allocations)
            .unwrap();
    }

    #[test]
    fn integrate_kwh_uses_trapezoid_on_sorted_points() {
        let t0 = Utc.with_ymd_and_hms(2027, 1, 1, 10, 0, 0).unwrap();
        let t1 = t0 + Duration::minutes(30);
        assert_eq!(integrate_kwh(&[]), 0.0);
        assert_eq!(integrate_kwh(&[(t1, 2000.0), (t0, 1000.0)]), 0.75);
    }

    #[test]
    fn daily_counter_delta_handles_baseline_and_reset() {
        let start = Utc.with_ymd_and_hms(2027, 1, 1, 10, 0, 0).unwrap();
        let points = [
            (start - Duration::minutes(5), 100.0),
            (start + Duration::minutes(5), 110.0),
            (start + Duration::minutes(15), 120.0),
        ];
        assert_eq!(daily_counter_delta(&points, start), Some(20.0));
        // Geen data vóór start: gebruik de eerste waarde na start als basis.
        let after_only = [
            (start + Duration::minutes(5), 10.0),
            (start + Duration::minutes(15), 12.0),
        ];
        assert_eq!(daily_counter_delta(&after_only, start), Some(2.0));
        // Reset: negatieve delta → None.
        let reset = [
            (start - Duration::minutes(5), 100.0),
            (start + Duration::minutes(5), 90.0),
        ];
        assert_eq!(daily_counter_delta(&reset, start), None);
        assert_eq!(daily_counter_delta(&[], start), None);
    }

    #[test]
    fn heatpump_payload_builds_today_series_and_seasons() {
        let store = store();
        let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
        let t_a = Utc.with_ymd_and_hms(2027, 1, 1, 10, 0, 0).unwrap();
        let t_b = t_a + Duration::minutes(30);
        let t_c = t_a + Duration::hours(1);
        let extra_1 = json!({
            "power_out_w": 4500.0,
            "cop": 3.0,
            "energy_electric_kwh": 100.0,
            "energy_heat_kwh": 200.0,
            "cop_seasonal": 3.8
        });
        let extra_3 = json!({
            "power_out_w": 0.0,
            "energy_electric_kwh": 103.0,
            "energy_heat_kwh": 206.0
        });
        store
            .add_asset_states(&[
                sample(t_a, 1500.0, extra_1.clone()),
                sample(t_b, 1500.0, extra_1),
                sample(t_c, 0.0, extra_3),
            ])
            .unwrap();
        save_allocation(&store, t_a, 1.5, 0.45);
        let payload = build_heatpump_payload(
            &store,
            &config(6000.0, true),
            &house(),
            now,
            Some("online"),
            &["w1".into(), "w2".into(), "w3".into(), "w4".into(), "w5".into(), "w6".into()],
        )
        .unwrap();
        assert_eq!(payload["asset"]["name"], json!("Warmtepomp"));
        assert_eq!(payload["state"]["power_w"], json!(1500.0));
        assert_eq!(payload["health"], json!("online"));
        assert_eq!(payload["read_only"], json!(false));
        assert_eq!(payload["today"]["electric_kwh"], json!(1.5));
        assert!((payload["today"]["heat_kwh"].as_f64().unwrap() - 3.375).abs() < 1e-9);
        assert_eq!(payload["today"]["cost_eur"], json!(0.45));
        assert!((payload["today"]["cop"].as_f64().unwrap() - 2.25).abs() < 1e-9);
        assert_eq!(payload["season"]["electric_kwh"], json!(123.4));
        assert_eq!(payload["season"]["heat_kwh"], json!(456.7));
        assert_eq!(payload["season"]["cop"], json!(3.8));
        assert_eq!(payload["series"]["ts"].as_array().unwrap().len(), 3);
        assert_eq!(payload["series"]["power_w"], json!([1500.0, 1500.0, 0.0]));
        assert_eq!(payload["series"]["cop"], json!([3.0, 3.0, null]));
        let warnings = payload["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 5);
        assert_eq!(warnings[0], json!("w2"));
        assert_eq!(warnings[4], json!("w6"));
        assert_eq!(payload["extra"]["power_out_w"], json!(4500.0));
    }

    #[test]
    fn heatpump_payload_is_empty_without_configured_pump() {
        let store = store();
        let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
        let payload = build_heatpump_payload(
            &store,
            &HemsConfig::default(),
            &house(),
            now,
            None,
            &[],
        )
        .unwrap();
        assert_eq!(payload["asset"], Value::Null);
        assert_eq!(payload["state"], Value::Null);
        assert_eq!(payload["extra"], json!({}));
        assert_eq!(payload["health"], json!("unknown"));
        assert_eq!(payload["read_only"], json!(true));
        assert_eq!(payload["today"]["electric_kwh"], json!(0.0));
        assert_eq!(payload["today"]["cop"], Value::Null);
        assert_eq!(payload["series"]["ts"], json!([]));
        assert_eq!(payload["warnings"], json!([]));
    }

    #[test]
    fn heatpump_corrects_impossible_daily_energy_from_power_series() {
        let store = store();
        let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
        let t_a = Utc.with_ymd_and_hms(2027, 1, 1, 10, 0, 0).unwrap();
        let t_b = t_a + Duration::minutes(30);
        store
            .add_asset_states(&[
                sample(t_a, 1000.0, json!({"power_out_w": 3000.0})),
                sample(t_b, 1000.0, json!({"power_out_w": 3000.0})),
            ])
            .unwrap();
        // Onmogelijk hoge dagwaarde uit een cumulatieve teller.
        save_allocation(&store, t_a, 50.0, 15.0);
        // Prijzen voor de kwartierintegratie.
        for index in 0..2 {
            let start = t_a + Duration::minutes(15 * index);
            let slot = PriceSlot {
                start,
                end: start + Duration::minutes(15),
                import_eur_kwh: 0.30,
                export_eur_kwh: 0.10,
                market_eur_kwh: Some(0.20),
                components: Default::default(),
                source: PriceSource::Manual,
                confidence: 1.0,
            };
            let series = PriceSeries::new(vec![slot], PriceSource::Manual).unwrap();
            store.save_prices(&series).unwrap();
        }
        let payload = build_heatpump_payload(
            &store,
            &config(1000.0, false),
            &house(),
            now,
            Some("online"),
            &[],
        )
        .unwrap();
        assert_eq!(payload["read_only"], json!(true));
        // 0,5 uur à 1000 W = 0,5 kWh; kosten 0,5 * 0,30 = 0,15.
        assert_eq!(payload["today"]["electric_kwh"], json!(0.5));
        assert_eq!(payload["today"]["cost_eur"], json!(0.15));
        let warnings = payload["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0],
            json!("Warmtepomp-dagcijfers gecorrigeerd uit de vermogensreeks.")
        );
    }
}
