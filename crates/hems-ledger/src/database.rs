//! Portable database-laag voor SQLite.
//!
//! Rust-port van `hems/storage/database.py`. De SQL is bewust eenvoudig en
//! dialect-onafhankelijk gehouden: ISO-8601 UTC-teksten, geen
//! databasespecifieke datumfuncties en `ON CONFLICT`-upserts. Het schema is
//! identiek aan de Python-versie, zodat bestaande `hems.db`-bestanden
//! 1-op-1 leesbaar blijven.

use rusqlite::{Connection, params};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

pub const SCHEMA_VERSION: i64 = 2;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DatabaseError(pub String);

pub fn sqlite_path(url: &str) -> Result<PathBuf, DatabaseError> {
    let prefix = "sqlite:///";
    let Some(path) = url.strip_prefix(prefix) else {
        return Err(DatabaseError(format!("geen SQLite-URL: {url}")));
    };
    if path == ":memory:" || path.is_empty() {
        return Ok(PathBuf::from(":memory:"));
    }
    if path.starts_with('/') {
        return Ok(PathBuf::from(path));
    }
    Ok(PathBuf::from(path))
}

pub fn is_postgres(url: &str) -> bool {
    url.starts_with("postgres://") || url.starts_with("postgresql://")
}

pub struct Database {
    url: String,
    conn: Mutex<Connection>,
}

impl Database {
    /// Open (of maak) een database. `sqlite:///pad` of `:memory:`-achtige URL's.
    pub fn open(url: &str) -> Result<Self, DatabaseError> {
        let path = sqlite_path(url)?;
        if path != Path::new(":memory:") {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| DatabaseError(format!("kan datamap niet maken: {e}")))?;
            }
        }
        let conn = Connection::open(&path)
            .map_err(|e| DatabaseError(format!("kan database niet openen: {e}")))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA busy_timeout=5000;",
        )
        .map_err(|e| DatabaseError(format!("PRAGMA mislukt: {e}")))?;
        let db = Self {
            url: url.to_string(),
            conn: Mutex::new(conn),
        };
        db.init_schema()?;
        Ok(db)
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn conn(&self) -> Result<MutexGuard<'_, Connection>, DatabaseError> {
        self.conn.lock().map_err(|e| DatabaseError(format!("database-slot: {e}")))
    }

    pub fn execute(&self, statement: &str, params: &[&dyn rusqlite::ToSql]) -> Result<i64, DatabaseError> {
        let conn = self.conn()?;
        conn.execute(statement, params)
            .map(|rows| rows as i64)
            .map_err(|e| DatabaseError(format!("execute mislukt: {e}")))
    }

    /// Maak een consistente SQLite-kopie voor een back-up.
    ///
    /// Gebruikt `VACUUM INTO`: SQLite garandeert hiermee een consistente
    /// kopie op het moment van uitvoeren, zonder losse WAL-status.
    pub fn backup_to(&self, target: &Path) -> Result<(), DatabaseError> {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| DatabaseError(format!("back-upmap: {e}")))?;
        }
        let target_text = target
            .to_str()
            .ok_or_else(|| DatabaseError("back-uppad is geen geldige UTF-8-tekenreeks".into()))?;
        let conn = self.conn()?;
        conn.execute("VACUUM INTO ?1", params![target_text])
            .map_err(|e| DatabaseError(format!("back-up: {e}")))?;
        Ok(())
    }

    fn migrate_legacy_names(&self, conn: &Connection) -> Result<(), DatabaseError> {
        let table_exists = |conn: &Connection, table: &str| -> bool {
            conn.query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |_| Ok(()),
            )
            .is_ok()
        };
        let table_columns = |conn: &Connection, table: &str| -> Result<Vec<String>, DatabaseError> {
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .map_err(|e| DatabaseError(e.to_string()))?;
            let columns = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|e| DatabaseError(e.to_string()))?
                .filter_map(Result::ok)
                .collect();
            Ok(columns)
        };

        if table_exists(conn, "ev_sessions") {
            let columns = table_columns(conn, "ev_sessions")?;
            if columns.iter().any(|c| c == "ere_eur") && !columns.iter().any(|c| c == "compensation_eur") {
                conn.execute_batch("ALTER TABLE ev_sessions RENAME COLUMN ere_eur TO compensation_eur")
                    .map_err(|e| DatabaseError(e.to_string()))?;
                tracing::info!("Database gemigreerd: ev_sessions.ere_eur -> compensation_eur");
            }
        }
        if table_exists(conn, "ere_credits") && !table_exists(conn, "compensation_credits") {
            conn.execute_batch("ALTER TABLE ere_credits RENAME TO compensation_credits")
                .map_err(|e| DatabaseError(e.to_string()))?;
            tracing::info!("Database gemigreerd: ere_credits -> compensation_credits");
        }
        if table_exists(conn, "energy_intervals") {
            let columns = table_columns(conn, "energy_intervals")?;
            if !columns.iter().any(|c| c == "battery_purchase_eur_kwh") {
                conn.execute_batch("ALTER TABLE energy_intervals ADD COLUMN battery_purchase_eur_kwh REAL")
                    .map_err(|e| DatabaseError(e.to_string()))?;
                tracing::info!("Database gemigreerd: energy_intervals.battery_purchase_eur_kwh toegevoegd");
            }
        }
        Ok(())
    }

    pub fn init_schema(&self) -> Result<(), DatabaseError> {
        // `tariff_slots.saldering` blijft bewust in het schema: bestaande
        // hems.db-bestanden hebben de kolom al, en CREATE TABLE IF NOT
        // EXISTS migreert bestaande tabellen niet. Nieuwe rijen schrijven 0.
        let statements = [
            "CREATE TABLE IF NOT EXISTS schema_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS tariff_slots (
                start_ts TEXT PRIMARY KEY,
                end_ts TEXT NOT NULL,
                import_eur_kwh REAL NOT NULL,
                export_eur_kwh REAL NOT NULL,
                market_eur_kwh REAL,
                components_json TEXT NOT NULL,
                source TEXT NOT NULL,
                saldering INTEGER NOT NULL DEFAULT 0,
                confidence REAL NOT NULL DEFAULT 1
            )",
            "CREATE TABLE IF NOT EXISTS meter_samples (
                ts TEXT PRIMARY KEY,
                power_import_w REAL NOT NULL,
                power_export_w REAL NOT NULL,
                current_l1_a REAL NOT NULL,
                current_l2_a REAL NOT NULL,
                current_l3_a REAL NOT NULL,
                voltage_l1_v REAL NOT NULL,
                voltage_l2_v REAL NOT NULL,
                voltage_l3_v REAL NOT NULL,
                import_energy_kwh REAL,
                export_energy_kwh REAL,
                gas_m3 REAL,
                tariff_indicator INTEGER,
                phases INTEGER NOT NULL DEFAULT 3,
                source TEXT NOT NULL,
                extra_json TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS asset_samples (
                ts TEXT NOT NULL,
                asset_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                power_w REAL NOT NULL,
                soc_pct REAL,
                energy_kwh REAL,
                temperature_c REAL,
                current_a REAL,
                online INTEGER NOT NULL,
                extra_json TEXT NOT NULL,
                PRIMARY KEY (ts, asset_id)
            )",
            "CREATE TABLE IF NOT EXISTS energy_intervals (
                interval_start TEXT PRIMARY KEY,
                interval_end TEXT NOT NULL,
                grid_import_kwh REAL NOT NULL,
                grid_export_kwh REAL NOT NULL,
                solar_kwh REAL NOT NULL,
                battery_charge_kwh REAL NOT NULL,
                battery_discharge_kwh REAL NOT NULL,
                ev_kwh REAL NOT NULL,
                heat_pump_kwh REAL NOT NULL,
                baseload_kwh REAL NOT NULL,
                import_price_eur_kwh REAL NOT NULL,
                export_price_eur_kwh REAL NOT NULL,
                cost_eur REAL NOT NULL,
                battery_purchase_eur_kwh REAL,
                detail_json TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS interval_allocations (
                interval_start TEXT NOT NULL,
                asset_id TEXT NOT NULL,
                grid_kwh REAL NOT NULL,
                solar_kwh REAL NOT NULL,
                battery_kwh REAL NOT NULL,
                total_kwh REAL NOT NULL,
                cost_eur REAL NOT NULL,
                import_price_eur_kwh REAL NOT NULL,
                detail_json TEXT NOT NULL,
                PRIMARY KEY (interval_start, asset_id)
            )",
            "CREATE TABLE IF NOT EXISTS plans (
                plan_id TEXT PRIMARY KEY,
                created_at TEXT NOT NULL,
                strategy TEXT NOT NULL,
                horizon_start TEXT NOT NULL,
                horizon_end TEXT NOT NULL,
                objective_eur REAL NOT NULL,
                solver TEXT NOT NULL,
                solve_ms REAL NOT NULL,
                feasible INTEGER NOT NULL,
                warnings_json TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS plan_slots (
                plan_id TEXT NOT NULL,
                start_ts TEXT NOT NULL,
                end_ts TEXT NOT NULL,
                grid_import_w REAL NOT NULL,
                grid_export_w REAL NOT NULL,
                battery_charge_w REAL NOT NULL,
                battery_discharge_w REAL NOT NULL,
                ev_power_w REAL NOT NULL,
                ev_current_a REAL NOT NULL,
                ev_connected INTEGER NOT NULL,
                hp_power_w REAL NOT NULL,
                hp_on INTEGER NOT NULL,
                curtail_w REAL NOT NULL,
                soc_pct REAL,
                ev_soc_pct REAL,
                baseload_w REAL NOT NULL,
                pv_w REAL NOT NULL,
                price_import_eur_kwh REAL NOT NULL,
                price_export_eur_kwh REAL NOT NULL,
                cost_eur REAL NOT NULL,
                reason TEXT NOT NULL,
                PRIMARY KEY (plan_id, start_ts)
            )",
            "CREATE TABLE IF NOT EXISTS ev_sessions (
                session_id TEXT PRIMARY KEY,
                asset_id TEXT NOT NULL,
                tag TEXT NOT NULL,
                vehicle TEXT NOT NULL,
                started_at TEXT NOT NULL,
                ended_at TEXT,
                start_meter_kwh REAL,
                end_meter_kwh REAL,
                energy_kwh REAL NOT NULL,
                status TEXT NOT NULL,
                compensation_eur REAL NOT NULL,
                cost_json TEXT NOT NULL,
                notes TEXT NOT NULL,
                meter_source TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS ev_meter_values (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                ts TEXT NOT NULL,
                meter_kwh REAL,
                power_w REAL,
                soc_pct REAL,
                source TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS compensation_credits (
                credit_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                energy_kwh REAL NOT NULL,
                amount_eur REAL NOT NULL,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS control_commands (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts TEXT NOT NULL,
                asset_id TEXT NOT NULL,
                action TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                source TEXT NOT NULL,
                reason TEXT NOT NULL,
                ok INTEGER NOT NULL,
                message TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts TEXT NOT NULL,
                actor TEXT NOT NULL,
                action TEXT NOT NULL,
                detail_json TEXT NOT NULL
            )",
            "CREATE INDEX IF NOT EXISTS idx_meter_ts ON meter_samples(ts)",
            "CREATE INDEX IF NOT EXISTS idx_asset_ts ON asset_samples(ts)",
            "CREATE INDEX IF NOT EXISTS idx_asset_id_ts ON asset_samples(asset_id, ts)",
            "CREATE INDEX IF NOT EXISTS idx_energy_start ON energy_intervals(interval_start)",
            "CREATE INDEX IF NOT EXISTS idx_alloc_asset ON interval_allocations(asset_id, interval_start)",
            "CREATE INDEX IF NOT EXISTS idx_session_start ON ev_sessions(started_at)",
            "CREATE INDEX IF NOT EXISTS idx_meter_session ON ev_meter_values(session_id, ts)",
        ];
        {
            let conn = self.conn()?;
            self.migrate_legacy_names(&conn)?;
            for statement in statements {
                conn.execute_batch(statement)
                    .map_err(|e| DatabaseError(format!("schema: {e}")))?;
            }
            conn.execute(
                "INSERT INTO schema_meta(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params!["version", SCHEMA_VERSION.to_string()],
            )
            .map_err(|e| DatabaseError(e.to_string()))?;
        }
        tracing::info!("Database klaar (sqlite)");
        Ok(())
    }
}
