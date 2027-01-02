//! Tijdreeksgrootboek en kostentoerekening.
//!
//! Rust-port van `hems/core/ledger/store.py`. Het grootboek bewaart vier
//! soorten feiten:
//! 1. ruwe meter- en apparaatmetingen (voor audit en herberekening),
//! 2. afgesloten kwartierintervallen met de werkelijke energiestromen,
//! 3. de toerekening daarvan per apparaat naar herkomst (net, zon, batterij),
//! 4. plannen, EV-sessies, laadvergoeding-credits en besturingen.
//!
//! De SQL is identiek aan de Python-versie; bestaande `hems.db`-bestanden
//! blijven leesbaar.

use crate::database::Database;
use crate::allocation::IntervalFlows;
use chrono::{DateTime, Utc};
use hems_core::domain::{
    AssetState, CompensationCredit, CostSummary, EvCostBreakdown, EvSession, LedgerInterval,
    MeterReading, Plan, PlanSlot, PriceSeries, PriceSlot, PriceSource, SessionStatus, StrategyName,
};
use hems_core::timeutil::{default_tz, iso_z, parse_datetime, tz_or};
use rusqlite::params;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

fn ts(value: DateTime<Utc>) -> String {
    iso_z(value)
}

fn dt(value: Option<String>) -> Option<DateTime<Utc>> {
    value.and_then(|v| parse_datetime(&v).ok())
}

fn required_dt(value: String) -> anyhow::Result<DateTime<Utc>> {
    parse_datetime(&value).map_err(|e| anyhow::anyhow!("verplicht tijdstempel ontbreekt in database: {e}"))
}

// Tekstwaarden blijven tekenreeks (geen automatische JSON-parsing), zodat
// `map_str` overal betrouwbaar de ruwe kolomwaarde geeft; JSON-kolommen wordt
// expliciet geparsed waar nodig.

fn map_f64(row: &Map<String, Value>, key: &str) -> f64 {
    row.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0)
}

fn map_opt_f64(row: &Map<String, Value>, key: &str) -> Option<f64> {
    row.get(key).and_then(|v| v.as_f64())
}

fn map_str(row: &Map<String, Value>, key: &str) -> String {
    row.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn query(db: &Database, statement: &str, params: &[&dyn rusqlite::ToSql]) -> anyhow::Result<Vec<Map<String, Value>>> {
    let conn = db.conn()?;
    let mut stmt = conn.prepare(statement)?;
    let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let rows = stmt
        .query_map(params, |row| {
            let mut map = Map::new();
            for (index, name) in names.iter().enumerate() {
                let value = match row.get_ref(index)? {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(i) => json!(i),
                    rusqlite::types::ValueRef::Real(r) => json!(r),
                    rusqlite::types::ValueRef::Text(t) => {
                        Value::String(String::from_utf8_lossy(t).to_string())
                    }
                    rusqlite::types::ValueRef::Blob(b) => {
                        Value::String(String::from_utf8_lossy(b).to_string())
                    }
                };
                map.insert(name.clone(), value);
            }
            Ok(map)
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

fn query_one(db: &Database, statement: &str, params: &[&dyn rusqlite::ToSql]) -> anyhow::Result<Option<Map<String, Value>>> {
    Ok(query(db, statement, params)?.into_iter().next())
}

pub struct LedgerStore {
    db: std::sync::Arc<Database>,
}

impl LedgerStore {
    pub fn new(db: std::sync::Arc<Database>) -> Self {
        Self { db }
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    /// Eenvoudige database-healthcheck (`SELECT 1`), voor `/api/health`.
    pub fn ping(&self) -> bool {
        self.db
            .conn()
            .ok()
            .and_then(|conn| {
                conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                    .ok()
            })
            .is_some()
    }

    // -- instellingen en audit ------------------------------------------------

    pub fn get_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        let row = query_one(&self.db, "SELECT value FROM settings WHERE key = ?1", &[&key])?;
        Ok(row.and_then(|r| r.get("value").and_then(|v| v.as_str()).map(str::to_string)))
    }

    pub fn set_setting(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO settings(key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
            &[&key, &value.to_string(), &ts(Utc::now())],
        )?;
        Ok(())
    }

    pub fn audit(&self, actor: &str, action: &str, detail: Option<&Value>) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO audit_log(ts, actor, action, detail_json) VALUES (?1, ?2, ?3, ?4)",
            &[
                &ts(Utc::now()),
                &actor.to_string(),
                &action.to_string(),
                &serde_json::to_string(detail.unwrap_or(&json!({})))?,
            ],
        )?;
        Ok(())
    }

    pub fn log_command(&self, command: &hems_core::domain::ControlCommand, result: &hems_core::domain::CommandResult) -> anyhow::Result<()> {
        let mut payload = command.payload.clone();
        payload.insert("value".to_string(), json!(command.value));
        self.db.execute(
            "INSERT INTO control_commands(ts, asset_id, action, payload_json, source, reason, ok, message)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            &[
                &ts(command.created_at),
                &command.asset_id.clone(),
                &command.action.as_str().to_string(),
                &serde_json::to_string(&payload)?,
                &command.source.as_str().to_string(),
                &command.reason.clone(),
                &if result.ok { 1 } else { 0 },
                &result.message.clone(),
            ],
        )?;
        Ok(())
    }

    pub fn recent_commands(&self, limit: i64) -> anyhow::Result<Vec<Map<String, Value>>> {
        query(&self.db, "SELECT * FROM control_commands ORDER BY id DESC LIMIT ?1", &[&limit])
    }

    pub fn recent_audit(&self, actor: Option<&str>, limit: i64) -> anyhow::Result<Vec<Map<String, Value>>> {
        match actor {
            None => query(&self.db, "SELECT * FROM audit_log ORDER BY id DESC LIMIT ?1", &[&limit]),
            Some(actor) => query(
                &self.db,
                "SELECT * FROM audit_log WHERE actor = ?1 ORDER BY id DESC LIMIT ?2",
                &[&actor.to_string(), &limit],
            ),
        }
    }

    // -- prijzen --------------------------------------------------------------

    pub fn save_prices(&self, series: &PriceSeries) -> anyhow::Result<()> {
        if series.slots.is_empty() {
            return Ok(());
        }
        // Belangrijk: laat de conn-guard vallen vóór `set_setting`. Die
        // methode vergrendelt dezelfde (niet herbruikbare) database-mutex
        // opnieuw, wat tot een vastloper (deadlock) zou leiden.
        {
            let conn = self.db.conn()?;
            let tx = conn.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO tariff_slots(start_ts, end_ts, import_eur_kwh, export_eur_kwh, market_eur_kwh,
                     components_json, source, confidence) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(start_ts) DO UPDATE SET end_ts=excluded.end_ts, import_eur_kwh=excluded.import_eur_kwh,
                     export_eur_kwh=excluded.export_eur_kwh, market_eur_kwh=excluded.market_eur_kwh,
                     components_json=excluded.components_json, source=excluded.source,
                     confidence=excluded.confidence",
                )?;
                for slot in &series.slots {
                    stmt.execute(params![
                        ts(slot.start),
                        ts(slot.end),
                        slot.import_eur_kwh,
                        slot.export_eur_kwh,
                        slot.market_eur_kwh,
                        serde_json::to_string(&slot.components)?,
                        slot.source.as_str().to_string(),
                        slot.confidence,
                    ])?;
                }
            }
            tx.commit()?;
        }
        self.set_setting("prices_last_saved", &ts(Utc::now()))?;
        Ok(())
    }

    fn price_slot_from_row(row: &Map<String, Value>) -> anyhow::Result<PriceSlot> {
        Ok(PriceSlot {
            start: required_dt(map_str(row, "start_ts"))?,
            end: required_dt(map_str(row, "end_ts"))?,
            import_eur_kwh: map_f64(row, "import_eur_kwh"),
            export_eur_kwh: map_f64(row, "export_eur_kwh"),
            market_eur_kwh: map_opt_f64(row, "market_eur_kwh"),
            components: serde_json::from_str(&map_str(row, "components_json")).unwrap_or_default(),
            source: match map_str(row, "source").as_str() {
                "epexprijzen" => PriceSource::Epexprijzen,
                "fallback" => PriceSource::Fallback,
                _ => PriceSource::Manual,
            },
            confidence: map_opt_f64(row, "confidence").unwrap_or(1.0),
        })
    }

    pub fn price_series(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> anyhow::Result<PriceSeries> {
        let rows = query(
            &self.db,
            "SELECT * FROM tariff_slots WHERE start_ts >= ?1 AND start_ts < ?2 ORDER BY start_ts",
            &[&ts(start), &ts(end)],
        )?;
        let mut slots = Vec::new();
        for row in &rows {
            slots.push(Self::price_slot_from_row(row)?);
        }
        Ok(PriceSeries::new(slots, PriceSource::Manual)?)
    }

    pub fn price_at(&self, moment: DateTime<Utc>) -> anyhow::Result<Option<PriceSlot>> {
        let row = query_one(
            &self.db,
            "SELECT * FROM tariff_slots WHERE start_ts <= ?1 AND end_ts > ?2 ORDER BY start_ts DESC LIMIT 1",
            &[&ts(moment), &ts(moment)],
        )?;
        row.as_ref().map(Self::price_slot_from_row).transpose()
    }

    // -- metingen -------------------------------------------------------------

    pub fn add_meter_reading(&self, reading: &MeterReading) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO meter_samples(ts, power_import_w, power_export_w, current_l1_a, current_l2_a, current_l3_a,
             voltage_l1_v, voltage_l2_v, voltage_l3_v, import_energy_kwh, export_energy_kwh, gas_m3, tariff_indicator,
             phases, source, extra_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(ts) DO UPDATE SET power_import_w=excluded.power_import_w,
             power_export_w=excluded.power_export_w, current_l1_a=excluded.current_l1_a,
             current_l2_a=excluded.current_l2_a, current_l3_a=excluded.current_l3_a, import_energy_kwh=excluded.import_energy_kwh,
             export_energy_kwh=excluded.export_energy_kwh, gas_m3=excluded.gas_m3, source=excluded.source, extra_json=excluded.extra_json",
            &[
                &ts(reading.ts),
                &reading.power_import_w,
                &reading.power_export_w,
                &reading.current_l1_a,
                &reading.current_l2_a,
                &reading.current_l3_a,
                &reading.voltage_l1_v,
                &reading.voltage_l2_v,
                &reading.voltage_l3_v,
                &reading.import_energy_kwh,
                &reading.export_energy_kwh,
                &reading.gas_m3,
                &reading.tariff_indicator,
                &reading.phases,
                &reading.source.clone(),
                &serde_json::to_string(&reading.extra)?,
            ],
        )?;
        Ok(())
    }

    fn meter_from_row(row: &Map<String, Value>) -> anyhow::Result<MeterReading> {
        Ok(MeterReading {
            ts: required_dt(map_str(row, "ts"))?,
            received_ts: None,
            source_ts: None,
            quality: hems_core::domain::MeasurementQuality::Good,
            sequence: 0,
            power_import_w: map_f64(row, "power_import_w"),
            power_export_w: map_f64(row, "power_export_w"),
            current_l1_a: map_f64(row, "current_l1_a"),
            current_l2_a: map_f64(row, "current_l2_a"),
            current_l3_a: map_f64(row, "current_l3_a"),
            voltage_l1_v: map_opt_f64(row, "voltage_l1_v").unwrap_or(230.0),
            voltage_l2_v: map_opt_f64(row, "voltage_l2_v").unwrap_or(230.0),
            voltage_l3_v: map_opt_f64(row, "voltage_l3_v").unwrap_or(230.0),
            import_energy_kwh: map_opt_f64(row, "import_energy_kwh"),
            export_energy_kwh: map_opt_f64(row, "export_energy_kwh"),
            gas_m3: map_opt_f64(row, "gas_m3"),
            tariff_indicator: row.get("tariff_indicator").and_then(|v| v.as_i64()),
            phases: row.get("phases").and_then(|v| v.as_i64()).unwrap_or(3),
            source: map_str(row, "source"),
            extra: serde_json::from_str(&map_str(row, "extra_json")).unwrap_or_default(),
        })
    }

    pub fn latest_meter(&self) -> anyhow::Result<Option<MeterReading>> {
        let row = query_one(&self.db, "SELECT * FROM meter_samples ORDER BY ts DESC LIMIT 1", &[])?;
        row.as_ref().map(Self::meter_from_row).transpose()
    }

    pub fn meter_between(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> anyhow::Result<Vec<MeterReading>> {
        let rows = query(
            &self.db,
            "SELECT * FROM meter_samples WHERE ts >= ?1 AND ts <= ?2 ORDER BY ts",
            &[&ts(start), &ts(end)],
        )?;
        let mut readings = Vec::new();
        for row in &rows {
            readings.push(Self::meter_from_row(row)?);
        }
        Ok(readings)
    }

    pub fn add_asset_states(&self, states: &[AssetState]) -> anyhow::Result<()> {
        if states.is_empty() {
            return Ok(());
        }
        let conn = self.db.conn()?;
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO asset_samples(ts, asset_id, kind, power_w, soc_pct, energy_kwh, temperature_c, current_a,
                 online, extra_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(ts, asset_id) DO UPDATE SET power_w=excluded.power_w, soc_pct=excluded.soc_pct,
                 energy_kwh=excluded.energy_kwh, temperature_c=excluded.temperature_c, current_a=excluded.current_a,
                 online=excluded.online, extra_json=excluded.extra_json",
            )?;
            for state in states {
                let mut extra = state.extra.clone();
                extra.insert("detail".to_string(), json!(state.detail));
                stmt.execute(params![
                    ts(state.ts),
                    state.asset_id.clone(),
                    state.kind.as_str().to_string(),
                    state.power_w,
                    state.soc_pct,
                    state.energy_kwh,
                    state.temperature_c,
                    state.current_a,
                    if state.online { 1 } else { 0 },
                    serde_json::to_string(&extra)?,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn latest_asset_states(&self) -> anyhow::Result<BTreeMap<String, AssetState>> {
        let rows = query(
            &self.db,
            "SELECT a.* FROM asset_samples a JOIN (SELECT asset_id, MAX(ts) AS max_ts FROM asset_samples GROUP BY asset_id) m
             ON a.asset_id = m.asset_id AND a.ts = m.max_ts",
            &[],
        )?;
        let mut result = BTreeMap::new();
        for row in rows {
            let kind = match map_str(&row, "kind").as_str() {
                "grid_meter" => hems_core::domain::AssetKind::GridMeter,
                "pv_inverter" => hems_core::domain::AssetKind::PvInverter,
                "battery" => hems_core::domain::AssetKind::Battery,
                "ev_charger" => hems_core::domain::AssetKind::EvCharger,
                "heat_pump" => hems_core::domain::AssetKind::HeatPump,
                "smart_plug" => hems_core::domain::AssetKind::SmartPlug,
                "baseload" => hems_core::domain::AssetKind::Baseload,
                _ => hems_core::domain::AssetKind::Weather,
            };
            let state = AssetState {
                asset_id: map_str(&row, "asset_id"),
                kind,
                ts: required_dt(map_str(&row, "ts"))?,
                received_ts: None,
                source_ts: None,
                quality: hems_core::domain::MeasurementQuality::Good,
                sequence: 0,
                online: map_f64(&row, "online") != 0.0,
                power_w: map_f64(&row, "power_w"),
                soc_pct: map_opt_f64(&row, "soc_pct"),
                energy_kwh: map_opt_f64(&row, "energy_kwh"),
                temperature_c: map_opt_f64(&row, "temperature_c"),
                current_a: map_opt_f64(&row, "current_a"),
                phases: None,
                phase: None,
                health: hems_core::domain::DeviceHealth::Unknown,
                detail: String::new(),
                extra: serde_json::from_str(&map_str(&row, "extra_json")).unwrap_or_default(),
            };
            result.insert(state.asset_id.clone(), state);
        }
        Ok(result)
    }

    pub fn asset_samples_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        asset_id: Option<&str>,
    ) -> anyhow::Result<Vec<Map<String, Value>>> {
        match asset_id {
            Some(id) => query(
                &self.db,
                "SELECT * FROM asset_samples WHERE asset_id = ?1 AND ts >= ?2 AND ts <= ?3 ORDER BY ts",
                &[&id.to_string(), &ts(start), &ts(end)],
            ),
            None => query(
                &self.db,
                "SELECT * FROM asset_samples WHERE ts >= ?1 AND ts <= ?2 ORDER BY ts, asset_id",
                &[&ts(start), &ts(end)],
            ),
        }
    }

    /// Alleen tijd en SoC, zodat een jaarhistorie niet onnodig zwaar is.
    pub fn asset_soc_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        asset_id: &str,
    ) -> anyhow::Result<Vec<Map<String, Value>>> {
        query(
            &self.db,
            "SELECT ts, soc_pct FROM asset_samples
             WHERE asset_id = ?1 AND ts >= ?2 AND ts <= ?3 AND soc_pct IS NOT NULL ORDER BY ts",
            &[&asset_id.to_string(), &ts(start), &ts(end)],
        )
    }

    // -- intervallen en toerekening ------------------------------------------

    pub fn save_energy_interval(
        &self,
        flows: &IntervalFlows,
        detail: &Value,
        battery_purchase_eur_kwh: Option<f64>,
        allocations: &[LedgerInterval],
    ) -> anyhow::Result<()> {
        let conn = self.db.conn()?;
        let tx = conn.unchecked_transaction()?;
        {
            tx.execute(
                "INSERT INTO energy_intervals(interval_start, interval_end, grid_import_kwh, grid_export_kwh, solar_kwh,
                 battery_charge_kwh, battery_discharge_kwh, ev_kwh, heat_pump_kwh, baseload_kwh, import_price_eur_kwh,
                 export_price_eur_kwh, cost_eur, battery_purchase_eur_kwh, detail_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                 ON CONFLICT(interval_start) DO UPDATE SET interval_end=excluded.interval_end,
                 grid_import_kwh=excluded.grid_import_kwh, grid_export_kwh=excluded.grid_export_kwh, solar_kwh=excluded.solar_kwh,
                 battery_charge_kwh=excluded.battery_charge_kwh, battery_discharge_kwh=excluded.battery_discharge_kwh,
                 ev_kwh=excluded.ev_kwh, heat_pump_kwh=excluded.heat_pump_kwh, baseload_kwh=excluded.baseload_kwh,
                 import_price_eur_kwh=excluded.import_price_eur_kwh, export_price_eur_kwh=excluded.export_price_eur_kwh,
                 cost_eur=excluded.cost_eur, battery_purchase_eur_kwh=excluded.battery_purchase_eur_kwh,
                 detail_json=excluded.detail_json",
                params![
                    ts(flows.start),
                    ts(flows.end),
                    flows.grid_import_kwh,
                    flows.grid_export_kwh,
                    flows.solar_kwh,
                    flows.battery_charge_kwh,
                    flows.battery_discharge_kwh,
                    flows.ev_kwh,
                    flows.heat_pump_kwh,
                    flows.baseload_kwh,
                    flows.import_price_eur_kwh,
                    flows.export_price_eur_kwh,
                    flows.cost_eur,
                    battery_purchase_eur_kwh,
                    serde_json::to_string(detail)?,
                ],
            )?;
            tx.execute(
                "DELETE FROM interval_allocations WHERE interval_start = ?1",
                params![ts(flows.start)],
            )?;
            let mut stmt = tx.prepare(
                "INSERT INTO interval_allocations(interval_start, asset_id, grid_kwh, solar_kwh, battery_kwh, total_kwh,
                 cost_eur, import_price_eur_kwh, detail_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(interval_start, asset_id) DO UPDATE SET grid_kwh=excluded.grid_kwh, solar_kwh=excluded.solar_kwh,
                 battery_kwh=excluded.battery_kwh, total_kwh=excluded.total_kwh, cost_eur=excluded.cost_eur,
                 import_price_eur_kwh=excluded.import_price_eur_kwh, detail_json=excluded.detail_json",
            )?;
            for item in allocations {
                stmt.execute(params![
                    ts(item.interval_start),
                    item.asset_id.clone(),
                    item.grid_kwh,
                    item.solar_kwh,
                    item.battery_kwh,
                    item.total_kwh,
                    item.cost_eur,
                    item.import_price_eur_kwh,
                    serde_json::to_string(&item.detail)?,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn energy_intervals(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> anyhow::Result<Vec<Map<String, Value>>> {
        query(
            &self.db,
            "SELECT * FROM energy_intervals WHERE interval_start >= ?1 AND interval_start < ?2 ORDER BY interval_start",
            &[&ts(start), &ts(end)],
        )
    }

    pub fn previous_battery_purchase(&self) -> anyhow::Result<Option<f64>> {
        let row = query_one(
            &self.db,
            "SELECT battery_purchase_eur_kwh FROM energy_intervals ORDER BY interval_start DESC LIMIT 1",
            &[],
        )?;
        Ok(row.and_then(|r| r.get("battery_purchase_eur_kwh").and_then(|v| v.as_f64())))
    }

    pub fn interval_purchases_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> anyhow::Result<BTreeMap<String, (f64, f64)>> {
        let rows = query(
            &self.db,
            "SELECT interval_start, import_price_eur_kwh, battery_purchase_eur_kwh
             FROM energy_intervals WHERE interval_start >= ?1 AND interval_start < ?2",
            &[&ts(start), &ts(end)],
        )?;
        let mut result = BTreeMap::new();
        for row in rows {
            let import_price = map_f64(&row, "import_price_eur_kwh");
            let battery_purchase = map_opt_f64(&row, "battery_purchase_eur_kwh").unwrap_or(import_price);
            result.insert(map_str(&row, "interval_start"), (import_price, battery_purchase));
        }
        Ok(result)
    }

    pub fn allocations_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        asset_id: Option<&str>,
    ) -> anyhow::Result<Vec<Map<String, Value>>> {
        match asset_id {
            Some(id) => query(
                &self.db,
                "SELECT * FROM interval_allocations WHERE asset_id = ?1 AND interval_start >= ?2 AND interval_start < ?3
                 ORDER BY interval_start",
                &[&id.to_string(), &ts(start), &ts(end)],
            ),
            None => query(
                &self.db,
                "SELECT * FROM interval_allocations WHERE interval_start >= ?1 AND interval_start < ?2
                 ORDER BY interval_start, asset_id",
                &[&ts(start), &ts(end)],
            ),
        }
    }

    pub fn last_interval_end(&self) -> anyhow::Result<Option<DateTime<Utc>>> {
        let row = query_one(&self.db, "SELECT MAX(interval_end) AS value FROM energy_intervals", &[])?;
        Ok(row.and_then(|r| r.get("value").and_then(|v| v.as_str()).map(str::to_string)).and_then(|v| dt(Some(v))))
    }

    pub fn summary(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        standing_charges_eur: f64,
    ) -> anyhow::Result<CostSummary> {
        let totals = query_one(
            &self.db,
            "SELECT COALESCE(SUM(grid_import_kwh),0) AS grid_import, COALESCE(SUM(grid_export_kwh),0) AS grid_export,
             COALESCE(SUM(solar_kwh),0) AS solar, COALESCE(SUM(battery_charge_kwh),0) AS battery_charge,
             COALESCE(SUM(battery_discharge_kwh),0) AS battery_discharge,
             COALESCE(SUM(grid_import_kwh * import_price_eur_kwh),0) AS import_cost,
             COALESCE(SUM(grid_export_kwh * export_price_eur_kwh),0) AS export_revenue,
             COALESCE(SUM(cost_eur),0) AS cost
             FROM energy_intervals WHERE interval_start >= ?1 AND interval_start < ?2",
            &[&ts(start), &ts(end)],
        )?
        .unwrap_or_default();
        let by_asset = query(
            &self.db,
            "SELECT asset_id, SUM(total_kwh) AS kwh, SUM(grid_kwh) AS grid_kwh, SUM(solar_kwh) AS solar_kwh,
             SUM(battery_kwh) AS battery_kwh, SUM(cost_eur) AS cost FROM interval_allocations
             WHERE interval_start >= ?1 AND interval_start < ?2 GROUP BY asset_id",
            &[&ts(start), &ts(end)],
        )?;
        let mut per_asset = Map::new();
        let mut per_asset_kwh = Map::new();
        let mut per_asset_total = 0.0;
        for row in &by_asset {
            let cost = hems_core::domain::round_to(map_f64(row, "cost"), 6);
            let kwh = hems_core::domain::round_to(map_f64(row, "kwh"), 6);
            per_asset_total += cost;
            per_asset.insert(map_str(row, "asset_id"), json!(cost));
            per_asset_kwh.insert(map_str(row, "asset_id"), json!(kwh));
        }
        let grid_import = map_f64(&totals, "grid_import");
        let grid_export = map_f64(&totals, "grid_export");
        let cost = map_f64(&totals, "cost");
        let system_eur = hems_core::domain::round_to(cost - per_asset_total, 6);
        Ok(CostSummary {
            period_start: start,
            period_end: end,
            total_eur: hems_core::domain::round_to(cost + standing_charges_eur, 6),
            grid_import_eur: hems_core::domain::round_to(map_f64(&totals, "import_cost"), 6),
            grid_export_eur: hems_core::domain::round_to(map_f64(&totals, "export_revenue"), 6),
            solar_eur: 0.0,
            battery_eur: 0.0,
            standing_charges_eur: hems_core::domain::round_to(standing_charges_eur, 6),
            system_eur,
            energy_kwh: hems_core::domain::round_to(grid_import - grid_export, 6),
            grid_import_kwh: hems_core::domain::round_to(grid_import, 6),
            grid_export_kwh: hems_core::domain::round_to(grid_export, 6),
            solar_kwh: hems_core::domain::round_to(map_f64(&totals, "solar"), 6),
            battery_kwh: hems_core::domain::round_to(map_f64(&totals, "battery_discharge"), 6),
            per_asset,
            per_asset_kwh,
            capacity_tariff_eur: 0.0,
            notes: vec![
                "Per-apparaatkosten zijn een toerekening: netstroom tegen de actuele prijs, accu-energie tegen de vermeden kosten op het gebruiksmoment en zon tegen de ingestelde marginale kostprijs; ze kunnen afwijken van de meterrekening.".to_string(),
                "Het systeemsaldo (system_eur) sluit de toerekening aan op de meterkosten: accu-inkoop, round-tripverliezen en het accu-voordeel. Negatief is een voordeel.".to_string(),
            ],
        })
    }

    pub fn daily_costs(&self, start: DateTime<Utc>, end: DateTime<Utc>, timezone: &str) -> anyhow::Result<Vec<Map<String, Value>>> {
        let tz = if timezone.is_empty() { default_tz() } else { tz_or(timezone) };
        let rows = self.energy_intervals(start, end)?;
        let mut buckets: BTreeMap<String, [f64; 4]> = BTreeMap::new();
        for row in &rows {
            let moment = required_dt(map_str(row, "interval_start"))?.with_timezone(&tz);
            let day = moment.date_naive().to_string();
            let bucket = buckets.entry(day).or_insert([0.0; 4]);
            bucket[0] += map_f64(row, "cost_eur");
            bucket[1] += map_f64(row, "grid_import_kwh");
            bucket[2] += map_f64(row, "grid_export_kwh");
            bucket[3] += map_f64(row, "solar_kwh");
        }
        let mut result = Vec::new();
        for (day, values) in buckets {
            let mut map = Map::new();
            map.insert("day".to_string(), json!(day));
            map.insert("cost_eur".to_string(), json!(hems_core::domain::round_to(values[0], 6)));
            map.insert("grid_import_kwh".to_string(), json!(hems_core::domain::round_to(values[1], 6)));
            map.insert("grid_export_kwh".to_string(), json!(hems_core::domain::round_to(values[2], 6)));
            map.insert("solar_kwh".to_string(), json!(hems_core::domain::round_to(values[3], 6)));
            result.push(map);
        }
        Ok(result)
    }

    // -- plannen --------------------------------------------------------------

    pub fn save_plan(&self, plan: &Plan) -> anyhow::Result<()> {
        // Zelfde regel als bij save_prices: laat de conn-guard vallen vóórdat
        // `set_setting` en de opschoon-query's dezelfde mutex opnieuw
        // vergrendelen.
        {
            let conn = self.db.conn()?;
            let tx = conn.unchecked_transaction()?;
            {
            tx.execute(
                "INSERT INTO plans(plan_id, created_at, strategy, horizon_start, horizon_end, objective_eur, solver,
                 solve_ms, feasible, warnings_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(plan_id) DO UPDATE SET created_at=excluded.created_at, strategy=excluded.strategy,
                 horizon_start=excluded.horizon_start, horizon_end=excluded.horizon_end, objective_eur=excluded.objective_eur,
                 solver=excluded.solver, solve_ms=excluded.solve_ms, feasible=excluded.feasible, warnings_json=excluded.warnings_json",
                params![
                    plan.plan_id.clone(),
                    ts(plan.created_at),
                    plan.strategy.as_str().to_string(),
                    ts(plan.horizon_start),
                    ts(plan.horizon_end),
                    plan.objective_eur,
                    plan.solver.clone(),
                    plan.solve_ms,
                    if plan.feasible { 1 } else { 0 },
                    serde_json::to_string(&plan.warnings)?,
                ],
            )?;
            tx.execute("DELETE FROM plan_slots WHERE plan_id = ?1", params![plan.plan_id.clone()])?;
            let mut stmt = tx.prepare(
                "INSERT INTO plan_slots(plan_id, start_ts, end_ts, grid_import_w, grid_export_w, battery_charge_w,
                 battery_discharge_w, ev_power_w, ev_current_a, ev_connected, hp_power_w, hp_on, curtail_w, soc_pct,
                 ev_soc_pct, baseload_w, pv_w, price_import_eur_kwh, price_export_eur_kwh, cost_eur, reason)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
                 ON CONFLICT(plan_id, start_ts) DO UPDATE SET grid_import_w=excluded.grid_import_w,
                 grid_export_w=excluded.grid_export_w, battery_charge_w=excluded.battery_charge_w,
                 battery_discharge_w=excluded.battery_discharge_w, ev_power_w=excluded.ev_power_w,
                 ev_current_a=excluded.ev_current_a, ev_connected=excluded.ev_connected, hp_power_w=excluded.hp_power_w,
                 hp_on=excluded.hp_on, curtail_w=excluded.curtail_w, soc_pct=excluded.soc_pct, ev_soc_pct=excluded.ev_soc_pct,
                 baseload_w=excluded.baseload_w, pv_w=excluded.pv_w, price_import_eur_kwh=excluded.price_import_eur_kwh,
                 price_export_eur_kwh=excluded.price_export_eur_kwh, cost_eur=excluded.cost_eur, reason=excluded.reason",
            )?;
            for slot in &plan.slots {
                stmt.execute(params![
                    plan.plan_id.clone(),
                    ts(slot.start),
                    ts(slot.end),
                    slot.grid_import_w,
                    slot.grid_export_w,
                    slot.battery_charge_w,
                    slot.battery_discharge_w,
                    slot.ev_power_w,
                    slot.ev_current_a,
                    if slot.ev_connected { 1 } else { 0 },
                    slot.hp_power_w,
                    if slot.hp_on { 1 } else { 0 },
                    slot.curtail_w,
                    slot.soc_pct,
                    slot.ev_soc_pct,
                    slot.baseload_w,
                    slot.pv_w,
                    slot.price_import_eur_kwh,
                    slot.price_export_eur_kwh,
                    slot.cost_eur,
                    slot.reason.as_str().to_string(),
                ])?;
            }
            }
            tx.commit()?;
        }
        self.set_setting("last_plan_id", &plan.plan_id)?;
        self.db.execute(
            "DELETE FROM plans WHERE plan_id NOT IN (SELECT plan_id FROM plans ORDER BY created_at DESC LIMIT 500)",
            &[],
        )?;
        self.db.execute(
            "DELETE FROM plan_slots WHERE plan_id NOT IN (SELECT plan_id FROM plans)",
            &[],
        )?;
        Ok(())
    }

    pub fn latest_plan(&self) -> anyhow::Result<Option<Plan>> {
        let plan_id = self.get_setting("last_plan_id")?;
        let mut row = None;
        if let Some(id) = plan_id {
            row = query_one(&self.db, "SELECT * FROM plans WHERE plan_id = ?1", &[&id])?;
        }
        if row.is_none() {
            row = query_one(&self.db, "SELECT * FROM plans ORDER BY created_at DESC LIMIT 1", &[])?;
        }
        match row {
            Some(row) => self.plan_from_row(&row),
            None => Ok(None),
        }
    }

    pub fn plan_from_row(&self, row: &Map<String, Value>) -> anyhow::Result<Option<Plan>> {
        let slot_rows = query(
            &self.db,
            "SELECT * FROM plan_slots WHERE plan_id = ?1 ORDER BY start_ts",
            &[&map_str(row, "plan_id")],
        )?;
        let mut slots = Vec::new();
        for item in &slot_rows {
            slots.push(PlanSlot {
                start: required_dt(map_str(item, "start_ts"))?,
                end: required_dt(map_str(item, "end_ts"))?,
                grid_import_w: map_f64(item, "grid_import_w"),
                grid_export_w: map_f64(item, "grid_export_w"),
                battery_charge_w: map_f64(item, "battery_charge_w"),
                battery_discharge_w: map_f64(item, "battery_discharge_w"),
                battery_mode: "setpoint".to_string(),
                battery_reason: String::new(),
                ev_power_w: map_f64(item, "ev_power_w"),
                ev_current_a: map_f64(item, "ev_current_a"),
                ev_connected: map_f64(item, "ev_connected") != 0.0,
                hp_power_w: map_f64(item, "hp_power_w"),
                hp_on: map_f64(item, "hp_on") != 0.0,
                curtail_w: map_f64(item, "curtail_w"),
                soc_pct: map_opt_f64(item, "soc_pct"),
                ev_soc_pct: map_opt_f64(item, "ev_soc_pct"),
                baseload_w: map_f64(item, "baseload_w"),
                pv_w: map_f64(item, "pv_w"),
                price_import_eur_kwh: map_f64(item, "price_import_eur_kwh"),
                price_export_eur_kwh: map_f64(item, "price_export_eur_kwh"),
                cost_eur: map_f64(item, "cost_eur"),
                reason: match map_str(item, "reason").as_str() {
                    "price" => hems_core::domain::PlanReason::Price,
                    "self_consumption" => hems_core::domain::PlanReason::SelfConsumption,
                    "peak" => hems_core::domain::PlanReason::Peak,
                    "comfort" => hems_core::domain::PlanReason::Comfort,
                    "reserve" => hems_core::domain::PlanReason::Reserve,
                    "curtail" => hems_core::domain::PlanReason::Curtail,
                    "grid_charge" => hems_core::domain::PlanReason::GridCharge,
                    _ => hems_core::domain::PlanReason::Idle,
                },
            });
        }
        // Plannen van vóór 1.152.0 kunnen een vervallen strategie bevatten;
        // die historie moet leesbaar blijven.
        let strategy = StrategyName::parse_lenient(&map_str(row, "strategy"));
        Ok(Some(Plan {
            plan_id: map_str(row, "plan_id"),
            created_at: required_dt(map_str(row, "created_at"))?,
            strategy,
            horizon_start: required_dt(map_str(row, "horizon_start"))?,
            horizon_end: required_dt(map_str(row, "horizon_end"))?,
            slots,
            objective_eur: map_f64(row, "objective_eur"),
            solver: map_str(row, "solver"),
            solve_ms: map_f64(row, "solve_ms"),
            feasible: map_f64(row, "feasible") != 0.0,
            warnings: serde_json::from_str(&map_str(row, "warnings_json")).unwrap_or_default(),
        }))
    }

    pub fn plan_slot_at(&self, moment: DateTime<Utc>) -> anyhow::Result<Option<Map<String, Value>>> {
        query_one(
            &self.db,
            "SELECT plan_slots.*, plans.created_at AS plan_created_at FROM plan_slots
             JOIN plans ON plans.plan_id = plan_slots.plan_id
             WHERE plan_slots.start_ts = ?1 AND plans.created_at <= ?2
             ORDER BY plans.created_at DESC LIMIT 1",
            &[&ts(moment), &ts(moment)],
        )
    }

    pub fn plan_history(&self, limit: i64) -> anyhow::Result<Vec<Map<String, Value>>> {
        query(&self.db, "SELECT * FROM plans ORDER BY created_at DESC LIMIT ?1", &[&limit])
    }

    // -- EV-sessies -----------------------------------------------------------

    pub fn upsert_ev_session(&self, session: &EvSession) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO ev_sessions(session_id, asset_id, tag, vehicle, started_at, ended_at, start_meter_kwh,
             end_meter_kwh, energy_kwh, status, compensation_eur, cost_json, notes, meter_source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(session_id) DO UPDATE SET ended_at=excluded.ended_at, end_meter_kwh=excluded.end_meter_kwh,
             energy_kwh=excluded.energy_kwh, status=excluded.status, compensation_eur=excluded.compensation_eur, cost_json=excluded.cost_json,
             tag=excluded.tag, vehicle=excluded.vehicle, notes=excluded.notes, meter_source=excluded.meter_source",
            &[
                &session.session_id.clone(),
                &session.asset_id.clone(),
                &session.tag.clone(),
                &session.vehicle.clone(),
                &ts(session.started_at),
                &session.ended_at.map(ts),
                &session.start_meter_kwh,
                &session.end_meter_kwh,
                &session.energy_kwh,
                &session.status.as_str().to_string(),
                &session.compensation_eur,
                &serde_json::to_string(&session.cost)?,
                &session.notes.clone(),
                &session.meter_source.clone(),
            ],
        )?;
        Ok(())
    }

    fn ev_session_from_row(row: &Map<String, Value>) -> anyhow::Result<EvSession> {
        let compensation_eur = map_f64(row, "compensation_eur");
        let mut cost: EvCostBreakdown =
            serde_json::from_str(&map_str(row, "cost_json")).unwrap_or_default();
        // Oudere sessies (van vóór de huidige kostprijsberekening) kunnen een
        // ontbrekende of verouderde winst bevatten, terwijl vergoeding en
        // kostprijs wel zijn vastgelegd. Winst is per definitie vergoeding
        // minus kostprijs; netto is het resterende bedrag na vergoeding. Zo
        // tonen tabel, totalen en dashboard altijd dezelfde waarden.
        let profit = hems_core::domain::round_to(compensation_eur - cost.total_eur, 6);
        let net = hems_core::domain::round_to((cost.total_eur - compensation_eur).max(0.0), 6);
        if (cost.profit_eur - profit).abs() > 1e-9 {
            cost.profit_eur = profit;
        }
        if (cost.net_eur - net).abs() > 1e-9 {
            cost.net_eur = net;
        }
        Ok(EvSession {
            session_id: map_str(row, "session_id"),
            asset_id: map_str(row, "asset_id"),
            tag: map_str(row, "tag"),
            vehicle: map_str(row, "vehicle"),
            started_at: required_dt(map_str(row, "started_at"))?,
            ended_at: dt(row.get("ended_at").and_then(|v| v.as_str()).map(str::to_string)),
            start_meter_kwh: map_opt_f64(row, "start_meter_kwh"),
            end_meter_kwh: map_opt_f64(row, "end_meter_kwh"),
            energy_kwh: map_f64(row, "energy_kwh"),
            status: match map_str(row, "status").as_str() {
                "completed" => SessionStatus::Completed,
                "cancelled" => SessionStatus::Cancelled,
                "error" => SessionStatus::Error,
                _ => SessionStatus::Active,
            },
            cost,
            compensation_eur,
            notes: map_str(row, "notes"),
            meter_source: map_str(row, "meter_source"),
        })
    }

    pub fn get_ev_session(&self, session_id: &str) -> anyhow::Result<Option<EvSession>> {
        let row = query_one(
            &self.db,
            "SELECT * FROM ev_sessions WHERE session_id = ?1",
            &[&session_id.to_string()],
        )?;
        row.as_ref().map(Self::ev_session_from_row).transpose()
    }

    pub fn add_ev_meter_value(
        &self,
        session_id: &str,
        ts_value: DateTime<Utc>,
        meter_kwh: Option<f64>,
        power_w: Option<f64>,
        soc_pct: Option<f64>,
        source: &str,
    ) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO ev_meter_values(session_id, ts, meter_kwh, power_w, soc_pct, source) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            &[
                &session_id.to_string(),
                &ts(ts_value),
                &meter_kwh,
                &power_w,
                &soc_pct,
                &source.to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn ev_sessions_between(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> anyhow::Result<Vec<EvSession>> {
        let rows = query(
            &self.db,
            "SELECT * FROM ev_sessions WHERE started_at >= ?1 AND started_at < ?2 AND energy_kwh > 0.01 ORDER BY started_at",
            &[&ts(start), &ts(end)],
        )?;
        let mut result = Vec::new();
        for row in &rows {
            result.push(Self::ev_session_from_row(row)?);
        }
        Ok(result)
    }

    pub fn recent_ev_sessions(&self, limit: i64) -> anyhow::Result<Vec<EvSession>> {
        let rows = query(
            &self.db,
            "SELECT * FROM ev_sessions WHERE energy_kwh > 0.01 ORDER BY started_at DESC LIMIT ?1",
            &[&limit],
        )?;
        let mut result = Vec::new();
        for row in &rows {
            result.push(Self::ev_session_from_row(row)?);
        }
        Ok(result)
    }

    pub fn ev_energy_total_kwh(&self) -> anyhow::Result<f64> {
        let row = query_one(&self.db, "SELECT COALESCE(SUM(ev_kwh), 0) AS value FROM energy_intervals", &[])?;
        Ok(row.map(|r| map_f64(&r, "value")).unwrap_or(0.0))
    }

    pub fn active_ev_sessions(&self) -> anyhow::Result<Vec<EvSession>> {
        let status = "active".to_string();
        let rows = query(
            &self.db,
            "SELECT * FROM ev_sessions WHERE status = ?1 ORDER BY started_at",
            &[&status],
        )?;
        let mut result = Vec::new();
        for row in &rows {
            result.push(Self::ev_session_from_row(row)?);
        }
        Ok(result)
    }

    pub fn ev_meter_values(&self, session_id: &str) -> anyhow::Result<Vec<Map<String, Value>>> {
        query(
            &self.db,
            "SELECT * FROM ev_meter_values WHERE session_id = ?1 ORDER BY ts",
            &[&session_id.to_string()],
        )
    }

    pub fn save_compensation_credit(&self, credit: &CompensationCredit) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO compensation_credits(credit_id, session_id, energy_kwh, amount_eur, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(credit_id) DO UPDATE SET amount_eur=excluded.amount_eur, status=excluded.status",
            &[
                &credit.credit_id.clone(),
                &credit.session_id.clone(),
                &credit.energy_kwh,
                &credit.amount_eur,
                &credit.status.clone(),
                &ts(credit.created_at),
            ],
        )?;
        Ok(())
    }

    pub fn compensation_credits_between(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> anyhow::Result<Vec<Map<String, Value>>> {
        query(
            &self.db,
            "SELECT * FROM compensation_credits WHERE created_at >= ?1 AND created_at < ?2 ORDER BY created_at",
            &[&ts(start), &ts(end)],
        )
    }
}
