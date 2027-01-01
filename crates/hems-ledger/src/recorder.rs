//! Van metingen naar afgesloten kwartierintervallen.
//!
//! Rust-port van `hems/core/ledger/recorder.py`. De recorder integreert
//! vermogens naar energie, gebruikt cumulatieve meterstanden wanneer die
//! betrouwbaar zijn en schrijft per interval één `energy_intervals`-rij plus
//! de toerekening per apparaat.

use crate::allocation::{allocate, IntervalFlows};
use crate::ev_costs::EvCostService;
use crate::store::LedgerStore;
use chrono::{DateTime, Duration, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    AssetKind, AssetState, EvSession, MeterReading, SessionStatus, round_to,
};
use hems_core::timeutil::floor_to;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const INTERVAL_MINUTES: i64 = 15;
pub const MAX_BACKFILL_HOURS: i64 = 72;

/// Integreer een vermogensreeks naar kWh met stapfunctie-randen (trapezium).
fn trapezoid(samples: &[(DateTime<Utc>, f64)], start: DateTime<Utc>, end: DateTime<Utc>) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut points = samples.to_vec();
    points.sort_by_key(|item| item.0);
    let mut total = 0.0;
    for pair in points.windows(2) {
        let (t0, v0) = pair[0];
        let (t1, v1) = pair[1];
        if t1 <= start || t0 >= end {
            continue;
        }
        let left = t0.max(start);
        let right = t1.min(end);
        if right <= left {
            continue;
        }
        total += (v0 + v1) / 2.0 * left.num_seconds_between(right) as f64 / 3600.0 / 1000.0;
    }
    total
}

trait NumSecondsBetween {
    fn num_seconds_between(&self, other: DateTime<Utc>) -> i64;
}

impl NumSecondsBetween for DateTime<Utc> {
    fn num_seconds_between(&self, other: DateTime<Utc>) -> i64 {
        (other - *self).num_seconds()
    }
}

pub struct LedgerRecorder {
    store: std::sync::Arc<LedgerStore>,
    config: HemsConfig,
    last_attempt: Option<DateTime<Utc>>,
    session_aliases: BTreeMap<String, String>,
}

impl LedgerRecorder {
    pub fn new(store: std::sync::Arc<LedgerStore>, config: HemsConfig) -> Self {
        Self {
            store,
            config,
            last_attempt: None,
            session_aliases: BTreeMap::new(),
        }
    }

    // -- EV-events ---------------------------------------------------------

    /// Verwerk een adapterevent (`ev_session_started`, `ev_meter`,
    /// `ev_session_stopped`). Rust-port van `recorder.py::handle_event`.
    pub fn handle_event(
        &mut self,
        kind: &str,
        default_asset_id: &str,
        ts: DateTime<Utc>,
        data: &Value,
    ) -> anyhow::Result<()> {
        match kind {
            "ev_session_started" => {
                let incoming_id = data
                    .get("session_id")
                    .or_else(|| data.get("transaction_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if incoming_id.is_empty() {
                    return Ok(());
                }
                let asset_id = data
                    .get("asset_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(default_asset_id)
                    .to_string();
                let is_new = self.store.get_ev_session(&incoming_id)?.is_none();
                let mut session = self.session_for_start(&incoming_id, &asset_id, ts)?;
                let meter_start = optional_float(data.get("meter_start_kwh"));
                if session.is_none() {
                    session = Some(EvSession {
                        session_id: incoming_id.clone(),
                        asset_id: asset_id.clone(),
                        tag: str_or(data, "tag"),
                        vehicle: str_or(data, "vehicle"),
                        started_at: ts,
                        ended_at: None,
                        start_meter_kwh: meter_start,
                        end_meter_kwh: None,
                        energy_kwh: 0.0,
                        status: SessionStatus::Active,
                        cost: Default::default(),
                        compensation_eur: 0.0,
                        notes: str_or(data, "notes"),
                        meter_source: data
                            .get("meter_source")
                            .and_then(|v| v.as_str())
                            .unwrap_or("ev_session")
                            .to_string(),
                    });
                }
                if is_new {
                    if let Some(s) = &session {
                        self.session_aliases.insert(incoming_id.clone(), s.session_id.clone());
                    }
                }
                if let Some(s) = &mut session {
                    if s.start_meter_kwh.is_none() {
                        s.start_meter_kwh = meter_start;
                    }
                    self.store.upsert_ev_session(s)?;
                }
                self.store.audit("ev", "ev_session_started", Some(data))?;
            }
            "ev_meter" => {
                let incoming_id = data
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if incoming_id.is_empty() {
                    return Ok(());
                }
                let session_id = self
                    .session_aliases
                    .get(&incoming_id)
                    .cloned()
                    .unwrap_or_else(|| incoming_id.clone());
                let Some(mut session) = self.store.get_ev_session(&session_id)? else {
                    return Ok(());
                };
                let mut meter_kwh = optional_float(data.get("meter_kwh"));
                if meter_kwh.is_none() {
                    if let Some(wh) = optional_float(data.get("meter_wh")) {
                        meter_kwh = Some(wh / 1000.0);
                    }
                }
                if let (Some(mk), Some(start)) = (meter_kwh, session.start_meter_kwh) {
                    session.energy_kwh = session.energy_kwh.max(round_to(mk - start, 6));
                } else if data.get("energy_kwh").is_some() {
                    session.energy_kwh =
                        session.energy_kwh.max(optional_float(data.get("energy_kwh")).unwrap_or(0.0));
                }
                self.store.add_ev_meter_value(
                    &session_id,
                    ts,
                    meter_kwh,
                    optional_float(data.get("power_w")),
                    optional_float(data.get("soc_pct")),
                    data.get("source").and_then(|v| v.as_str()).unwrap_or("ev"),
                )?;
                self.store.upsert_ev_session(&session)?;
            }
            "ev_session_stopped" => {
                let incoming_id = data
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if incoming_id.is_empty() {
                    return Ok(());
                }
                let session_id = self
                    .session_aliases
                    .get(&incoming_id)
                    .cloned()
                    .unwrap_or_else(|| incoming_id.clone());
                let Some(mut session) = self.store.get_ev_session(&session_id)? else {
                    return Ok(());
                };
                session.ended_at = Some(ts);
                if let Some(stop_meter) = optional_float(data.get("meter_stop_kwh")) {
                    session.end_meter_kwh = Some(stop_meter);
                }
                if let (Some(start), Some(end)) = (session.start_meter_kwh, session.end_meter_kwh) {
                    session.energy_kwh = session.energy_kwh.max(round_to(end - start, 6));
                }
                session.status = SessionStatus::Completed;
                if data.get("tag").is_some() {
                    session.tag = str_or(data, "tag");
                }
                self.store.upsert_ev_session(&session)?;
                // Port van Python `recorder.py`: bereken direct de integrale
                // kostprijs en laadvergoeding zodra de sessie stopt.
                EvCostService::new(&self.store, &self.config).finalize_session(&session_id)?;
                self.store.audit(
                    "ev",
                    "ev_session_stopped",
                    Some(&json!({"session_id": session_id, "energy_kwh": session.energy_kwh})),
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Hergebruik een sessie bij een korte pauze of herstart.
    fn session_for_start(
        &self,
        incoming_id: &str,
        asset_id: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<EvSession>> {
        if let Some(existing) = self.store.get_ev_session(incoming_id)? {
            return Ok(Some(existing));
        }
        let active: Vec<EvSession> = self
            .store
            .active_ev_sessions()?
            .into_iter()
            .filter(|s| s.asset_id == asset_id)
            .collect();
        if !active.is_empty() {
            let canonical = active
                .iter()
                .max_by_key(|s| s.started_at)
                .unwrap()
                .clone();
            for other in active {
                if other.session_id != canonical.session_id {
                    let mut other = other;
                    other.status = SessionStatus::Completed;
                    other.ended_at = Some(now);
                    self.store.upsert_ev_session(&other)?;
                }
            }
            return Ok(Some(canonical));
        }
        let gap_s = self.config.ev.session_merge_gap_s;
        if gap_s <= 0 {
            return Ok(None);
        }
        let recent: Vec<EvSession> = self
            .store
            .recent_ev_sessions(50)?
            .into_iter()
            .filter(|s| s.asset_id == asset_id)
            .collect();
        if recent.is_empty() {
            return Ok(None);
        }
        let latest = recent
            .iter()
            .max_by_key(|s| s.ended_at.unwrap_or(s.started_at))
            .unwrap()
            .clone();
        let ended = latest.ended_at.unwrap_or(latest.started_at);
        if (now - ended).num_seconds() <= gap_s {
            let mut latest = latest;
            latest.ended_at = None;
            latest.end_meter_kwh = None;
            latest.status = SessionStatus::Active;
            latest.notes = format!("{} · hervat", latest.notes)
                .trim_matches(|c| c == '·' || c == ' ')
                .to_string();
            self.store.upsert_ev_session(&latest)?;
            return Ok(Some(latest));
        }
        Ok(None)
    }

    // -- metingen -------------------------------------------------------------

    pub fn record_snapshot(
        &self,
        meter: Option<&MeterReading>,
        states: &[AssetState],
    ) -> anyhow::Result<()> {
        if let Some(meter) = meter {
            self.store.add_meter_reading(meter)?;
        }
        if !states.is_empty() {
            self.store.add_asset_states(states)?;
        }
        Ok(())
    }

    // -- intervallen ----------------------------------------------------------

    fn start_moment(&self, now: DateTime<Utc>) -> anyhow::Result<Option<DateTime<Utc>>> {
        let last_end = self.store.last_interval_end()?;
        let conn = self.store.db().conn()?;
        let earliest: Option<String> = conn.query_row(
            "SELECT MIN(ts) AS value FROM meter_samples",
            [],
            |row| row.get::<_, Option<String>>(0),
        )?;
        let earliest = earliest.and_then(|v| hems_core::timeutil::parse_datetime(&v).ok());
        let mut candidate = last_end;
        if let Some(attempt) = self.last_attempt {
            candidate = Some(match candidate {
                Some(c) => c.max(attempt),
                None => attempt,
            });
        }
        let mut candidate = candidate.unwrap_or_else(|| earliest.unwrap_or(now - Duration::minutes(INTERVAL_MINUTES)));
        candidate = floor_to(candidate, INTERVAL_MINUTES);
        let backfill_limit = floor_to(now - Duration::hours(MAX_BACKFILL_HOURS), INTERVAL_MINUTES);
        if candidate < backfill_limit {
            candidate = backfill_limit;
        }
        Ok(Some(candidate))
    }

    /// Sluit alle volledige intervallen tot `now` af. Retourneert het aantal.
    pub fn finalize(&mut self, now: Option<DateTime<Utc>>) -> anyhow::Result<usize> {
        let now = now.unwrap_or_else(Utc::now);
        let Some(current) = self.start_moment(now)? else {
            return Ok(0);
        };
        let horizon = floor_to(now, INTERVAL_MINUTES);
        let mut written = 0;
        let mut guard = 0;
        let mut current = current;
        while current + Duration::minutes(INTERVAL_MINUTES) <= horizon && guard < 4 * 72 {
            guard += 1;
            let interval_end = current + Duration::minutes(INTERVAL_MINUTES);
            let meter_rows = self.store.meter_between(current, interval_end)?;
            if !meter_rows.is_empty() {
                self.finalize_interval(current, interval_end, &meter_rows)?;
                written += 1;
            }
            self.last_attempt = Some(current);
            current = interval_end;
        }
        Ok(written)
    }

    fn finalize_interval(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        meter_rows: &[MeterReading],
    ) -> anyhow::Result<()> {
        let meters: Vec<(DateTime<Utc>, &MeterReading)> = meter_rows.iter().map(|r| (r.ts, r)).collect();
        let import_kwh = self.meter_energy(&meters, start, end, "import");
        let export_kwh = self.meter_energy(&meters, start, end, "export");

        let asset_rows = self.store.asset_samples_between(start, end, None)?;
        let mut pv_power: Vec<(DateTime<Utc>, f64)> = Vec::new();
        let mut battery_charge: Vec<(DateTime<Utc>, f64)> = Vec::new();
        let mut battery_discharge: Vec<(DateTime<Utc>, f64)> = Vec::new();
        let mut loads: BTreeMap<String, f64> = BTreeMap::new();
        let mut kind_of: BTreeMap<String, String> = BTreeMap::new();
        let mut grouped: BTreeMap<String, Vec<(DateTime<Utc>, f64)>> = BTreeMap::new();
        let mut outdoor_values: Vec<f64> = Vec::new();

        for row in &asset_rows {
            let ts_value = hems_core::timeutil::parse_datetime(
                row.get("ts").and_then(|v| v.as_str()).unwrap_or(""),
            )?;
            let power = row.get("power_w").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let kind = row.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let asset_id = row.get("asset_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            kind_of.insert(asset_id.clone(), kind.clone());
            grouped.entry(asset_id.clone()).or_default().push((ts_value, power));
            if kind == AssetKind::PvInverter.as_str() {
                pv_power.push((ts_value, power.abs()));
            } else if kind == AssetKind::Battery.as_str() {
                battery_charge.push((ts_value, power.max(0.0)));
                battery_discharge.push((ts_value, (-power).max(0.0)));
            } else if (kind == AssetKind::EvCharger.as_str()
                || kind == AssetKind::HeatPump.as_str()
                || kind == AssetKind::SmartPlug.as_str())
                && power > 0.0
            {
                // Noodfallback: vermogen maal intervalduur, in kWh.
                let hours = (end - start).num_seconds() as f64 / 3600.0;
                let value = power.max(0.0) / 1000.0 * hours;
                let entry = loads.entry(asset_id).or_insert(0.0);
                *entry = entry.max(value);
            }
            if kind == AssetKind::HeatPump.as_str() {
                if let Some(extra) = row.get("extra_json").and_then(|v| v.as_str()) {
                    if let Ok(payload) = serde_json::from_str::<Value>(extra) {
                        for key in ["outdoor_temp_c", "air_in_c", "outside_temperature"] {
                            if let Some(value) = payload.get(key).and_then(|v| v.as_f64()) {
                                outdoor_values.push(value);
                                break;
                            }
                        }
                    }
                }
            }
        }

        let solar = trapezoid(&pv_power, start, end);
        let charge = trapezoid(&battery_charge, start, end);
        let discharge = trapezoid(&battery_discharge, start, end);
        let is_load_kind = |id: &str| {
            let kind = kind_of.get(id).map(String::as_str).unwrap_or("");
            kind == AssetKind::EvCharger.as_str()
                || kind == AssetKind::HeatPump.as_str()
                || kind == AssetKind::SmartPlug.as_str()
        };
        let load_energy: BTreeMap<String, f64> = grouped
            .iter()
            .filter(|(asset_id, _)| is_load_kind(asset_id))
            .map(|(asset_id, samples)| (asset_id.clone(), trapezoid(samples, start, end)))
            .collect();
        for (asset_id, value) in load_energy {
            if value > 1e-9 {
                loads.insert(asset_id, value);
            }
        }
        let ev_kwh: f64 = loads
            .iter()
            .filter(|(id, _)| {
                kind_of.get(id.as_str()).map(String::as_str) == Some(AssetKind::EvCharger.as_str())
            })
            .map(|(_, v)| *v)
            .sum();
        let hp_kwh: f64 = loads
            .iter()
            .filter(|(id, _)| {
                kind_of.get(id.as_str()).map(String::as_str) == Some(AssetKind::HeatPump.as_str())
            })
            .map(|(_, v)| *v)
            .sum();

        let measured_load = import_kwh + solar + discharge - export_kwh - charge;
        let baseload = (measured_load - ev_kwh - hp_kwh).max(0.0);
        if baseload > 1e-9 {
            loads.insert("baseload".to_string(), baseload);
        }

        let midpoint = start + Duration::minutes(((end - start).num_minutes() / 2).max(0));
        let price = self.store.price_at(midpoint)?;
        let import_price = price.as_ref().map(|p| p.import_eur_kwh).unwrap_or(self.config.tariffs.fixed_import_eur_kwh);
        let export_price = price.as_ref().map(|p| p.export_eur_kwh).unwrap_or(self.config.tariffs.fixed_export_eur_kwh);

        let outdoor_temp = if outdoor_values.is_empty() {
            None
        } else {
            Some(round_to(outdoor_values.iter().sum::<f64>() / outdoor_values.len() as f64, 2))
        };

        let flows = IntervalFlows {
            start,
            end,
            grid_import_kwh: import_kwh,
            grid_export_kwh: export_kwh,
            solar_kwh: solar,
            battery_charge_kwh: charge,
            battery_discharge_kwh: discharge,
            ev_kwh,
            heat_pump_kwh: hp_kwh,
            baseload_kwh: baseload,
            cost_eur: round_to(import_kwh * import_price - export_kwh * export_price, 6),
            loads: loads.clone(),
            import_price_eur_kwh: import_price,
            export_price_eur_kwh: export_price,
        };
        let priorities: BTreeMap<String, i64> = self
            .config
            .assets
            .iter()
            .map(|a| (a.id.clone(), a.priority))
            .collect();
        let (summary, allocations) = allocate(
            &flows,
            self.config.ledger.allocation_rule,
            self.config.ledger.pv_marginal_cost_eur_kwh,
            &priorities,
        );

        let grid_charge_kwh = (charge - (solar - loads.values().sum::<f64>()).max(0.0)).max(0.0);
        let pv_charge_kwh = (charge - grid_charge_kwh).max(0.0);
        let battery_purchase =
            self.battery_purchase_price(start, end, charge, discharge, grid_charge_kwh, pv_charge_kwh, import_price)?;

        let mut detail = Map::new();
        detail.insert("meter_samples".to_string(), json!(meter_rows.len()));
        detail.insert("asset_samples".to_string(), json!(asset_rows.len()));
        detail.insert(
            "price_source".to_string(),
            json!(price.as_ref().map(|p| p.source.as_str()).unwrap_or("fallback")),
        );
        detail.insert("outdoor_temp_c".to_string(), json!(outdoor_temp));
        if let Some(summary_obj) = summary.as_object() {
            for (key, value) in summary_obj {
                if key.ends_with("_kwh") {
                    detail.insert(key.clone(), value.clone());
                }
            }
        }

        self.store.save_energy_interval(&flows, &Value::Object(detail), battery_purchase, &allocations)?;
        self.store.audit(
            "ledger",
            "interval_finalized",
            Some(&json!({
                "start": start.to_rfc3339(),
                "import_kwh": round_to(import_kwh, 6),
                "cost_eur": flows.cost_eur,
            })),
        )?;
        Ok(())
    }

    /// Gemiddelde inkoopprijs van de accu-inhoud aan het eind van het interval.
    fn battery_purchase_price(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        charge: f64,
        discharge: f64,
        grid_charge_kwh: f64,
        pv_charge_kwh: f64,
        import_price: f64,
    ) -> anyhow::Result<Option<f64>> {
        let previous = self.store.previous_battery_purchase()?;
        if charge <= 1e-9 {
            return Ok(previous);
        }
        let capacity = self.config.battery.capacity_kwh.max(0.1);
        let soc_rows = self.store.asset_soc_between(start, end, &self.config.battery.asset_id)?;
        let stored_after: Option<f64> = soc_rows.last().and_then(|row| {
            row.get("soc_pct")
                .and_then(|v| v.as_f64())
                .map(|soc| (soc / 100.0 * capacity).max(0.0))
        });
        if let Some(stored_after) = stored_after {
            let stored_before = (stored_after - charge + discharge).max(0.0);
            let total = stored_before + charge;
            if total <= 1e-9 {
                return Ok(previous);
            }
            // Zonder historie waarderen we de al aanwezige accu-inhoud
            // conservatief tegen de huidige inkoopprijs.
            let previous_effective = previous.unwrap_or(import_price);
            let mut base = previous_effective * stored_before;
            base += grid_charge_kwh * import_price;
            // PV-lading weegt tegen 0 en zit al in `charge`.
            return Ok(Some(round_to(base / total, 6)));
        }
        if grid_charge_kwh > 1e-9 {
            return Ok(Some(round_to(import_price, 6)));
        }
        if pv_charge_kwh > 1e-9 {
            return Ok(Some(previous.unwrap_or(0.0)));
        }
        Ok(previous)
    }

    fn meter_energy(
        &self,
        meters: &[(DateTime<Utc>, &MeterReading)],
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        direction: &str,
    ) -> f64 {
        let counters: Vec<(DateTime<Utc>, Option<f64>)> = meters
            .iter()
            .map(|(ts_value, reading)| {
                (
                    *ts_value,
                    if direction == "import" { reading.import_energy_kwh } else { reading.export_energy_kwh },
                )
            })
            .collect();
        let valid: Vec<(DateTime<Utc>, f64)> = counters
            .into_iter()
            .filter_map(|(t, v)| v.map(|value| (t, value)))
            .collect();
        if valid.len() >= 2 && valid.last().unwrap().1 >= valid[0].1 {
            let difference = valid.last().unwrap().1 - valid[0].1;
            if (0.0..=50.0).contains(&difference) {
                return difference;
            }
        }
        let samples: Vec<(DateTime<Utc>, f64)> = meters
            .iter()
            .map(|(t, r)| {
                (
                    *t,
                    if direction == "import" { r.power_import_w } else { r.power_export_w }.max(0.0),
                )
            })
            .collect();
        trapezoid(&samples, start, end)
    }
}

fn optional_float(value: Option<&Value>) -> Option<f64> {
    value.and_then(|v| v.as_f64())
}

fn str_or(data: &Value, key: &str) -> String {
    data.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}
