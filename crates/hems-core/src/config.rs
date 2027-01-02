//! Configuratie: omgevingsinstellingen, Nederlandse tarieftabellen en
//! HEMS-config (`config.json`).
//!
//! Infrastructuur (poort, datadir, database, token) komt uit
//! omgevingsvariabelen met prefix `HEMS_`. Inhoudelijke configuratie
//! (contract, accu, EV, adapters) staat in `/data/config.json` en is via de
//! webinterface en de Home Assistant App-opties aanpasbaar.
//!
//! De JSON-vorm en alle migraties zijn identiek aan de Python-versie, zodat
//! bestaande `config.json`-bestanden 1-op-1 laadbaar blijven.

use crate::domain::{
    AllocationRule, AssetConfig, AssetKind, ContractType, PriceSource, StrategyName, TaxTable,
    CapacityTariff,
};
use chrono::Datelike;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Versie van de draaiende app. De Docker-/add-onbuild geeft
/// `HEMS_BUILD_VERSION` mee uit `APP_VERSION` (uit `ha-app/config.yaml`),
/// zodat de app-versie kan stijgen zonder `Cargo.toml`/`Cargo.lock` te wijzigen
/// en de dependency-cache te breken. Lokaal valt dit terug op de Cargo-versie.
pub fn build_version() -> String {
    resolve_build_version(std::env::var("HEMS_BUILD_VERSION").ok())
}

fn resolve_build_version(override_value: Option<String>) -> String {
    override_value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| VERSION.to_string())
}

fn dotenv_pairs(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
        {
            continue;
        }
        let mut value = value.trim().to_string();
        if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value = value[1..value.len() - 1].to_string();
        }
        pairs.push((key.to_string(), value));
    }
    pairs
}

/// Lees `.env` uit de werkmap, zoals pydantic-settings in Python. Bestaande
/// procesvariabelen winnen; ongeldige regels worden overgeslagen.
pub fn load_dotenv() {
    let Ok(text) = std::fs::read_to_string(".env") else {
        return;
    };
    for (key, value) in dotenv_pairs(&text) {
        if std::env::var_os(&key).is_none() {
            std::env::set_var(key, value);
        }
    }
}

// ---------------------------------------------------------------------------
// Nederlandse fiscale en netwerktabellen
// ---------------------------------------------------------------------------

pub fn tax_tables() -> BTreeMap<i32, TaxTable> {
    let mut tables = BTreeMap::new();
    tables.insert(
        2026,
        TaxTable {
            year: 2026,
            vat_pct: 21.0,
            energy_tax_electricity_incl_vat: 0.1108,
            energy_tax_gas_incl_vat: 0.7268,
            export_min_pct_of_supply: 0.5,
            source: "Belastingdienst / Belastingplan 2026".to_string(),
        },
    );
    tables.insert(
        2027,
        TaxTable {
            year: 2027,
            vat_pct: 21.0,
            energy_tax_electricity_incl_vat: 0.1065,
            energy_tax_gas_incl_vat: 0.7457,
            export_min_pct_of_supply: 0.5,
            source: "Voorstel Belastingplan 2027 (stand november 2026)".to_string(),
        },
    );
    tables
}

pub fn capacity_tariffs() -> Vec<CapacityTariff> {
    vec![
        CapacityTariff { operator: "liander".into(), year: 2026, light_connection_eur_year_excl_vat: 297.84, heavy_connection_eur_year_excl_vat: 1489.20, note: String::new() },
        CapacityTariff { operator: "enexis".into(), year: 2026, light_connection_eur_year_excl_vat: 305.36, heavy_connection_eur_year_excl_vat: 1526.80, note: String::new() },
        CapacityTariff { operator: "stedin".into(), year: 2026, light_connection_eur_year_excl_vat: 291.76, heavy_connection_eur_year_excl_vat: 1458.80, note: String::new() },
        CapacityTariff { operator: "liander".into(), year: 2027, light_connection_eur_year_excl_vat: 382.52, heavy_connection_eur_year_excl_vat: 1912.60, note: String::new() },
        CapacityTariff { operator: "enexis".into(), year: 2027, light_connection_eur_year_excl_vat: 363.88, heavy_connection_eur_year_excl_vat: 1819.40, note: String::new() },
        CapacityTariff { operator: "stedin".into(), year: 2027, light_connection_eur_year_excl_vat: 346.00, heavy_connection_eur_year_excl_vat: 1730.00, note: String::new() },
    ]
}

pub const GRID_OPERATORS: [&str; 4] = ["liander", "enexis", "stedin", "custom"];

/// Geef de dichtstbijzijnde bekende fiscale tabel (2026 of 2027).
pub fn tax_table_for(year: i32) -> TaxTable {
    let tables = tax_tables();
    if let Some(table) = tables.get(&year) {
        return table.clone();
    }
    let min_year = *tables.keys().next().unwrap();
    let max_year = *tables.keys().next_back().unwrap();
    if year < min_year {
        return tables[&min_year].clone();
    }
    tables[&max_year].clone()
}

pub fn capacity_tariff_for(operator: &str, year: i32) -> Option<CapacityTariff> {
    let key_operator = operator.trim().to_lowercase();
    if !GRID_OPERATORS.contains(&key_operator.as_str()) || key_operator == "custom" {
        return None;
    }
    let tariffs = capacity_tariffs();
    let years: Vec<i32> = tariffs.iter().map(|t| t.year).collect();
    let uniq: Vec<i32> = {
        let mut v = years.clone();
        v.sort_unstable();
        v.dedup();
        v
    };
    let chosen = *uniq
        .iter()
        .min_by_key(|candidate| (*candidate - year).abs())
        .unwrap_or(&year);
    tariffs
        .into_iter()
        .find(|t| t.operator == key_operator && t.year == chosen)
}

// ---------------------------------------------------------------------------
// Omgevingsinstellingen
// ---------------------------------------------------------------------------

fn env_str(key: &str) -> Option<String> {
    std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn env_bool(key: &str) -> Option<bool> {
    let raw = env_str(key)?;
    match raw.to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Omgevingsinstellingen (HEMS_-prefix), zoals `Settings` in pydantic-settings.
#[derive(Debug, Clone)]
pub struct Settings {
    pub data_dir: PathBuf,
    pub database_url: String,
    pub host: String,
    pub port: u16,
    pub log_level: String,
    pub safe_mode: bool,
    pub dev_api: bool,
    pub direct_api: bool,
    pub auth_token: String,
    pub trust_ingress: bool,
    pub demo: Option<bool>,
    pub config_file: Option<PathBuf>,
    pub options_file: Option<PathBuf>,
    pub timezone: String,
    pub version: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            data_dir: env_str("HEMS_DATA_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("data")),
            database_url: env_str("HEMS_DATABASE_URL").unwrap_or_default(),
            host: env_str("HEMS_HOST").unwrap_or_else(|| "0.0.0.0".to_string()),
            port: env_str("HEMS_PORT").and_then(|v| v.parse().ok()).unwrap_or(8099),
            log_level: env_str("HEMS_LOG_LEVEL").unwrap_or_else(|| "INFO".to_string()),
            safe_mode: env_bool("HEMS_SAFE_MODE").unwrap_or(false),
            dev_api: env_bool("HEMS_DEV_API").unwrap_or(false),
            direct_api: env_bool("HEMS_DIRECT_API").unwrap_or(false),
            auth_token: env_str("HEMS_AUTH_TOKEN").unwrap_or_default(),
            trust_ingress: env_bool("HEMS_TRUST_INGRESS").unwrap_or(true),
            demo: env_bool("HEMS_DEMO"),
            config_file: env_str("HEMS_CONFIG_FILE").map(PathBuf::from),
            options_file: env_str("HEMS_OPTIONS_FILE").map(PathBuf::from),
            timezone: env_str("HEMS_TIMEZONE").unwrap_or_else(|| "Europe/Amsterdam".to_string()),
            version: build_version(),
        }
    }
}

impl Settings {
    pub fn resolved_database_url(&self) -> String {
        if !self.database_url.is_empty() {
            return self.database_url.clone();
        }
        format!("sqlite:///{}", self.data_dir.join("hems.db").display())
    }

    pub fn resolved_config_file(&self) -> PathBuf {
        self.config_file.clone().unwrap_or_else(|| self.data_dir.join("config.json"))
    }

    pub fn ensure_directories(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(self.data_dir.join("exports"))?;
        std::fs::create_dir_all(self.data_dir.join("logs"))?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Inhoudelijke configuratie
// ---------------------------------------------------------------------------

fn empty_map() -> Map<String, Value> {
    Map::new()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SiteConfig {
    pub name: String,
    pub timezone: String,
    pub postcode: String,
    pub country: String,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
}

impl Default for SiteConfig {
    fn default() -> Self {
        Self {
            name: "Mijn woning".to_string(),
            timezone: "Europe/Amsterdam".to_string(),
            postcode: String::new(),
            country: "NL".to_string(),
            latitude: None,
            longitude: None,
        }
    }
}

impl SiteConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if let Some(lat) = self.latitude {
            anyhow::ensure!((-90.0..=90.0).contains(&lat), "breedtegraad moet tussen -90 en 90 liggen");
        }
        if let Some(lon) = self.longitude {
            anyhow::ensure!((-180.0..=180.0).contains(&lon), "lengtegraad moet tussen -180 en 180 liggen");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ForecastConfig {
    pub enabled: bool,
    pub provider: String,
    pub use_home_assistant_location: bool,
    pub pv_kwp: f64,
    pub pv_tilt_deg: f64,
    pub pv_azimuth_deg: f64,
    pub system_loss_pct: f64,
    pub temperature_coefficient_pct_per_c: f64,
    pub refresh_interval_s: i64,
    pub stale_after_s: i64,
    pub timeout_s: f64,
    pub use_pv: bool,
    pub use_temperature: bool,
}

impl Default for ForecastConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "open_meteo".to_string(),
            use_home_assistant_location: true,
            pv_kwp: 0.0,
            pv_tilt_deg: 35.0,
            pv_azimuth_deg: 180.0,
            system_loss_pct: 14.0,
            temperature_coefficient_pct_per_c: -0.4,
            refresh_interval_s: 900,
            stale_after_s: 3600,
            timeout_s: 8.0,
            use_pv: true,
            use_temperature: true,
        }
    }
}

impl ForecastConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!((0.0..=1000.0).contains(&self.pv_kwp), "PV-vermogen moet tussen 0 en 1000 kWp liggen");
        anyhow::ensure!((0.0..=90.0).contains(&self.pv_tilt_deg), "hellingshoek moet tussen 0 en 90 graden liggen");
        anyhow::ensure!((0.0..=360.0).contains(&self.pv_azimuth_deg), "azimut moet tussen 0 en 360 graden liggen");
        anyhow::ensure!((0.0..=50.0).contains(&self.system_loss_pct), "systeemverlies moet tussen 0 en 50 procent liggen");
        anyhow::ensure!(
            (-2.0..=2.0).contains(&self.temperature_coefficient_pct_per_c),
            "temperatuurcoëfficiënt moet tussen -2 en 2 %/°C liggen"
        );
        anyhow::ensure!(self.refresh_interval_s >= 60, "forecastinterval moet minimaal 60 seconden zijn");
        anyhow::ensure!(self.stale_after_s >= 60, "forecastinterval moet minimaal 60 seconden zijn");
        anyhow::ensure!((1.0..=60.0).contains(&self.timeout_s), "forecast-timeout moet tussen 1 en 60 seconden liggen");
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GridConfig {
    pub operator: String,
    pub connection: String,
    pub phases: i64,
    pub fuse_a: f64,
    pub voltage_v: f64,
    pub safety_margin_a: f64,
    pub plan_limit_a: Option<f64>,
    pub protection_curve: String,
    pub ambient_c: f64,
    pub max_import_w: Option<f64>,
    pub max_export_w: Option<f64>,
    pub heavy_connection: bool,
}

impl Default for GridConfig {
    fn default() -> Self {
        Self {
            operator: "liander".to_string(),
            connection: "3x25".to_string(),
            phases: 3,
            fuse_a: 25.0,
            voltage_v: 230.0,
            safety_margin_a: 1.0,
            plan_limit_a: None,
            protection_curve: "B".to_string(),
            ambient_c: 25.0,
            max_import_w: None,
            max_export_w: None,
            heavy_connection: false,
        }
    }
}

impl GridConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            GRID_OPERATORS.contains(&self.operator.to_lowercase().as_str()),
            "onbekende netbeheerder: {}",
            self.operator
        );
        anyhow::ensure!((5.0..=200.0).contains(&self.fuse_a), "hoofdzekering moet tussen 5 en 200 A liggen");
        anyhow::ensure!((0.0..=60.0).contains(&self.ambient_c), "omgevingstemperatuur moet tussen 0 en 60 °C liggen");
        if let Some(limit) = self.plan_limit_a {
            anyhow::ensure!(
                (1.0..=self.fuse_a).contains(&limit),
                "plan_limit_a moet tussen 1 en fuse_a liggen"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TariffConfig {
    pub contract_type: ContractType,
    pub supplier: String,
    pub price_source: PriceSource,
    pub epexprijzen_api_url: String,
    pub epexprijzen_provider: String,
    pub tax_year: Option<i32>,
    pub supplier_markup_eur_kwh: f64,
    pub purchase_fee_eur_kwh: f64,
    pub export_fee_eur_kwh: f64,
    pub export_fee_pct_of_supply: Option<f64>,
    pub export_fee_min_pct_of_supply: f64,
    #[serde(rename = "teruglever_kosten_eur_kwh")]
    pub teruglever_kosten_eur_kwh: f64,
    pub fixed_import_eur_kwh: f64,
    pub fixed_export_eur_kwh: f64,
    pub standing_charge_eur_day: f64,
    pub enforce_export_minimum: bool,
    pub tax_correction: String,
    pub energy_tax_override_eur_kwh_incl_vat: Option<f64>,
    pub vat_override_pct: Option<f64>,
}

impl Default for TariffConfig {
    fn default() -> Self {
        Self {
            contract_type: ContractType::DynamicQuarter,
            supplier: "EnergyZero".to_string(),
            price_source: PriceSource::Epexprijzen,
            epexprijzen_api_url: "https://epexprijzen.nl/api/v1".to_string(),
            epexprijzen_provider: "energyzero".to_string(),
            tax_year: None,
            supplier_markup_eur_kwh: 0.0,
            purchase_fee_eur_kwh: 0.0,
            export_fee_eur_kwh: 0.0,
            export_fee_pct_of_supply: None,
            export_fee_min_pct_of_supply: 0.5,
            teruglever_kosten_eur_kwh: 0.0,
            fixed_import_eur_kwh: 0.30,
            fixed_export_eur_kwh: 0.05,
            standing_charge_eur_day: 0.0,
            enforce_export_minimum: true,
            tax_correction: "none".to_string(),
            energy_tax_override_eur_kwh_incl_vat: None,
            vat_override_pct: None,
        }
    }
}

impl TariffConfig {
    pub fn is_dynamic(&self) -> bool {
        self.contract_type.is_dynamic()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BatteryConfig {
    pub enabled: bool,
    pub asset_id: String,
    pub asset_ids: Vec<String>,
    pub capacity_kwh: f64,
    pub max_charge_w: f64,
    pub max_discharge_w: f64,
    pub efficiency: f64,
    pub charge_efficiency: Option<f64>,
    pub discharge_efficiency: Option<f64>,
    /// Laat de periodieke kalibratie het laad-/ontlaadrendement bijwerken.
    pub efficiency_calibration_enabled: bool,
    pub terminal_value_eur_kwh: Option<f64>,
    pub min_soc_pct: f64,
    pub max_soc_pct: f64,
    pub reserve_soc_pct: f64,
    pub degradation_cost_eur_kwh: f64,
    pub allow_export: bool,
    pub local_self_consumption: bool,
    pub grid_control: String,
    pub on_control_loss: String,
    pub allow_grid_charge: bool,
    pub grid_charge_tax_ack: bool,
    pub deye_self_consumption_ack: bool,
    pub calibration_enabled: bool,
    pub calibration_interval_days: i64,
    pub calibration_hold_h: f64,
    pub calibration_day: i64,
    pub temp_warn_low_c: f64,
    pub temp_charge_block_low_c: f64,
    pub temp_warn_high_c: f64,
    pub temp_charge_block_high_c: f64,
    pub dynamic_target: bool,
    pub target_window_h: f64,
    pub target_margin_pct: f64,
    pub target_include_ev: bool,
    pub max_charge_price_eur_kwh: f64,
    pub zero_export_enabled: bool,
    pub zero_export_per_phase: bool,
    pub zero_export_deadband_w: f64,
    pub zero_export_interval_s: f64,
    pub zero_export_gain: f64,
}

impl Default for BatteryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            asset_id: "battery".to_string(),
            asset_ids: Vec::new(),
            capacity_kwh: 10.0,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            efficiency: 0.95,
            charge_efficiency: None,
            discharge_efficiency: None,
            efficiency_calibration_enabled: true,
            terminal_value_eur_kwh: None,
            min_soc_pct: 5.0,
            max_soc_pct: 100.0,
            reserve_soc_pct: 10.0,
            degradation_cost_eur_kwh: 0.02,
            allow_export: true,
            local_self_consumption: false,
            grid_control: "hems".to_string(),
            on_control_loss: "idle".to_string(),
            allow_grid_charge: false,
            grid_charge_tax_ack: false,
            deye_self_consumption_ack: false,
            calibration_enabled: true,
            calibration_interval_days: 30,
            calibration_hold_h: 2.0,
            calibration_day: -1,
            temp_warn_low_c: 5.0,
            temp_charge_block_low_c: 0.0,
            temp_warn_high_c: 45.0,
            temp_charge_block_high_c: 50.0,
            dynamic_target: false,
            target_window_h: 4.0,
            target_margin_pct: 15.0,
            target_include_ev: false,
            max_charge_price_eur_kwh: 0.0,
            zero_export_enabled: false,
            zero_export_per_phase: false,
            zero_export_deadband_w: 40.0,
            zero_export_interval_s: 3.0,
            zero_export_gain: 0.8,
        }
    }
}

impl BatteryConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (0.05..=1.0).contains(&self.efficiency),
            "batterijrendement moet tussen 0,05 en 1,0 liggen"
        );
        for value in [self.charge_efficiency, self.discharge_efficiency].into_iter().flatten() {
            anyhow::ensure!((0.05..=1.0).contains(&value), "batterijrendement moet tussen 0,05 en 1,0 liggen");
        }
        if let Some(value) = self.terminal_value_eur_kwh {
            anyhow::ensure!(value >= 0.0, "terminalewaarde mag niet negatief zijn");
        }
        anyhow::ensure!((0.25..=12.0).contains(&self.target_window_h), "Doelvenster moet tussen 0,25 en 12 uur liggen");
        anyhow::ensure!((0.0..=100.0).contains(&self.target_margin_pct), "Doelmarge moet tussen 0 en 100% liggen");
        anyhow::ensure!(self.max_charge_price_eur_kwh >= 0.0, "Maximale laadprijs mag niet negatief zijn");
        Ok(())
    }
}

pub const VEHICLE_DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VehicleProfile {
    pub id: String,
    pub name: String,
    pub capacity_kwh: f64,
    pub target_soc_pct: f64,
    pub minimum_soc_pct: f64,
    pub soc_source: String,
    pub soc_entity: String,
    pub range_entity: String,
    pub target_soc_entity: String,
    pub plug_entity: String,
    pub schedule: BTreeMap<String, String>,
    pub deadline_hard: bool,
}

impl Default for VehicleProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            capacity_kwh: 60.0,
            target_soc_pct: 80.0,
            minimum_soc_pct: 0.0,
            soc_source: "home_assistant".to_string(),
            soc_entity: String::new(),
            range_entity: String::new(),
            target_soc_entity: String::new(),
            plug_entity: String::new(),
            schedule: BTreeMap::new(),
            deadline_hard: true,
        }
    }
}

impl VehicleProfile {
    /// Volgende vertrektijd naïef: het eerstvolgende lipschema-moment na
    /// `now + 10 minuten`, zoals `departure_for` in Python.
    pub fn departure_for(&self, now: chrono::DateTime<chrono::Utc>, tz: chrono_tz::Tz) -> Option<chrono::DateTime<chrono::Utc>> {
        let local = now.with_timezone(&tz);
        for offset in 0..8i64 {
            let day = local + chrono::Duration::days(offset);
            let key = match day.weekday() {
                chrono::Weekday::Mon => "mon",
                chrono::Weekday::Tue => "tue",
                chrono::Weekday::Wed => "wed",
                chrono::Weekday::Thu => "thu",
                chrono::Weekday::Fri => "fri",
                chrono::Weekday::Sat => "sat",
                chrono::Weekday::Sun => "sun",
            };
            let raw = self.schedule.get(key)?;
            let parts: Vec<&str> = raw.split(':').collect();
            if parts.len() != 2 {
                continue;
            }
            let hour: i32 = parts[0].parse().ok()?;
            let minute: i32 = parts[1].parse().ok()?;
            let candidate = day
                .date_naive()
                .and_time(chrono::NaiveTime::from_hms_opt(hour as u32, minute as u32, 0)?)
                .and_local_timezone(tz)
                .single()?
                .with_timezone(&chrono::Utc);
            if candidate > local + chrono::Duration::minutes(10) {
                return Some(candidate);
            }
        }
        None
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let cleaned = AssetConfig::validate_id(&self.id)?;
        anyhow::ensure!(cleaned == self.id, "auto-id moet genormaliseerd zijn");
        anyhow::ensure!(
            (0.0..=100.0).contains(&self.minimum_soc_pct),
            "minimale SoC moet tussen 0 en 100 procent liggen"
        );
        for (day, raw) in &self.schedule {
            anyhow::ensure!(VEHICLE_DAYS.contains(&day.as_str()), "onbekende dag in schema: {day}");
            let parts: Vec<&str> = raw.split(':').collect();
            anyhow::ensure!(parts.len() == 2, "vertrektijd moet HH:MM zijn");
            let hour: i64 = parts[0].parse().map_err(|_| anyhow::anyhow!("ongeldige vertrektijd"))?;
            let minute: i64 = parts[1].parse().map_err(|_| anyhow::anyhow!("ongeldige vertrektijd"))?;
            anyhow::ensure!((0..=23).contains(&hour) && (0..=59).contains(&minute), "ongeldige vertrektijd");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EvConfig {
    pub enabled: bool,
    pub asset_id: String,
    pub min_current_a: f64,
    pub max_current_a: f64,
    pub phases: i64,
    pub phase: i64,
    pub voltage_v: f64,
    pub battery_capacity_kwh: f64,
    pub target_soc_pct: f64,
    pub departure_time: String,
    pub deadline_hard: bool,
    pub charge_efficiency: f64,
    pub vehicle: String,
    pub tag: String,
    pub mode: String,
    pub pv_priority: String,
    pub session_merge_gap_s: i64,
    pub control_interval_s: f64,
    pub enable_delay_s: f64,
    pub disable_delay_s: f64,
    pub switch_phases: bool,
    pub soc_source: String,
    pub soc_entity: String,
    pub range_entity: String,
    pub target_soc_entity: String,
    pub soc_refresh_s: f64,
    pub soc_max_age_s: f64,
    pub vehicles: Vec<VehicleProfile>,
    pub active_vehicle: String,
}

impl Default for EvConfig {
    fn default() -> Self {
        // Net als de Python-modelvalidator (`_ensure_vehicle`) bevat de
        // standaardconfig altijd één voertuigprofiel met het
        // vertrektijd-schema.
        let mut schedule = BTreeMap::new();
        for day in VEHICLE_DAYS {
            schedule.insert(day.to_string(), "07:30".to_string());
        }
        Self {
            enabled: true,
            asset_id: "ev_charger".to_string(),
            min_current_a: 6.0,
            max_current_a: 16.0,
            phases: 3,
            phase: 0,
            voltage_v: 230.0,
            battery_capacity_kwh: 60.0,
            target_soc_pct: 80.0,
            departure_time: "07:30".to_string(),
            deadline_hard: true,
            charge_efficiency: 0.92,
            vehicle: String::new(),
            tag: String::new(),
            mode: "smart".to_string(),
            pv_priority: "ev_first".to_string(),
            session_merge_gap_s: 600,
            control_interval_s: 5.0,
            enable_delay_s: 60.0,
            disable_delay_s: 180.0,
            switch_phases: false,
            soc_source: "charger".to_string(),
            soc_entity: String::new(),
            range_entity: String::new(),
            target_soc_entity: String::new(),
            soc_refresh_s: 300.0,
            soc_max_age_s: 1800.0,
            vehicles: vec![VehicleProfile {
                id: "default".to_string(),
                name: "Auto".to_string(),
                capacity_kwh: 60.0,
                target_soc_pct: 80.0,
                minimum_soc_pct: 0.0,
                soc_source: "charger".to_string(),
                soc_entity: String::new(),
                range_entity: String::new(),
                target_soc_entity: String::new(),
                plug_entity: String::new(),
                schedule,
                deadline_hard: true,
            }],
            active_vehicle: "default".to_string(),
        }
    }
}

impl EvConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!([0, 1, 2, 3].contains(&self.phase), "fase moet 0, 1, 2 of 3 zijn");
        anyhow::ensure!(
            (2.0..=60.0).contains(&self.control_interval_s),
            "EV-regelinterval moet tussen 2 en 60 seconden liggen"
        );
        anyhow::ensure!(
            (60.0..=3600.0).contains(&self.soc_refresh_s),
            "SoC-verversinterval moet tussen 60 en 3600 seconden liggen"
        );
        anyhow::ensure!(
            (60.0..=86400.0).contains(&self.soc_max_age_s),
            "Maximale SoC-leeftijd moet tussen 60 en 86400 seconden liggen"
        );
        anyhow::ensure!(
            (0..=21600).contains(&self.session_merge_gap_s),
            "Sessie-samenvoegtijd moet tussen 0 en 21600 seconden liggen"
        );
        let parts: Vec<&str> = self.departure_time.split(':').collect();
        anyhow::ensure!(parts.len() == 2, "vertrektijd moet HH:MM zijn");
        let hour: i64 = parts[0].parse().map_err(|_| anyhow::anyhow!("ongeldige vertrektijd"))?;
        let minute: i64 = parts[1].parse().map_err(|_| anyhow::anyhow!("ongeldige vertrektijd"))?;
        anyhow::ensure!((0..=23).contains(&hour) && (0..=59).contains(&minute), "ongeldige vertrektijd");
        for vehicle in &self.vehicles {
            vehicle.validate()?;
        }
        Ok(())
    }

    pub fn min_power_w(&self) -> f64 {
        self.min_current_a * self.voltage_v * self.phases as f64
    }

    pub fn max_power_w(&self) -> f64 {
        self.max_current_a * self.voltage_v * self.phases as f64
    }

    pub fn active_profile(&self) -> Option<&VehicleProfile> {
        self.vehicles
            .iter()
            .find(|v| v.id == self.active_vehicle)
            .or(self.vehicles.first())
    }

    pub fn profile(&self, vehicle_id: Option<&str>) -> Option<&VehicleProfile> {
        match vehicle_id {
            Some(id) => self.vehicles.iter().find(|v| v.id == id),
            None => None,
        }
        .or_else(|| self.active_profile())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HeatPumpConfig {
    pub enabled: bool,
    pub asset_id: String,
    pub max_power_w: f64,
    pub min_power_w: f64,
    pub min_run_slots: i64,
    pub min_off_slots: i64,
    pub buffer_volume_l: f64,
    pub building_thermal_capacity_kwh_per_k: f64,
    pub building_heat_loss_w_per_k: f64,
    pub cop: f64,
    pub sg_ready_enabled: bool,
    pub comfort_band_c: f64,
}

impl Default for HeatPumpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            asset_id: "heat_pump".to_string(),
            max_power_w: 3000.0,
            min_power_w: 800.0,
            min_run_slots: 1,
            min_off_slots: 1,
            buffer_volume_l: 200.0,
            building_thermal_capacity_kwh_per_k: 8.0,
            building_heat_loss_w_per_k: 180.0,
            cop: 3.3,
            sg_ready_enabled: false,
            comfort_band_c: 1.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OptimizerConfig {
    pub interval_s: i64,
    pub strategy: StrategyName,
    pub time_limit_s: f64,
    pub mip_gap: f64,
    pub use_milp: bool,
    pub use_learned_pv_profile: bool,
    pub self_consumption_weight_eur_kwh: f64,
    pub prefer_full_power: bool,
    pub full_power_penalty_eur_kwh: f64,
    pub soft_constraint_penalty_eur_kwh: f64,
    pub allow_curtailment: bool,
    pub dry_run: bool,
}

impl Default for OptimizerConfig {
    fn default() -> Self {
        Self {
            interval_s: 900,
            strategy: StrategyName::CostMinimization,
            time_limit_s: 8.0,
            mip_gap: 0.005,
            use_milp: true,
            use_learned_pv_profile: false,
            self_consumption_weight_eur_kwh: 0.0,
            prefer_full_power: true,
            full_power_penalty_eur_kwh: 1.0,
            soft_constraint_penalty_eur_kwh: 50.0,
            allow_curtailment: true,
            dry_run: false,
        }
    }
}

impl OptimizerConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (0.0..=100.0).contains(&self.full_power_penalty_eur_kwh),
            "volledige-blokboete moet tussen 0 en 100 EUR/kWh liggen"
        );
        anyhow::ensure!(
            (60..=3600).contains(&self.interval_s),
            "MPC-interval moet tussen 60 en 3600 seconden liggen"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    pub interval_s: f64,
    pub deadman_timeout_s: i64,
    pub write_throttle_s: f64,
    pub ev_reduction_step_a: f64,
    pub ev_throttle_grace_s: f64,
    pub ev_feedback_settle_s: f64,
    pub dlb_overload_delay_s: f64,
    pub dlb_emergency_extra_a: f64,
    pub dlb_overload_max_s: f64,
    pub dlb_recovery_s: f64,
    pub dlb_start_a: Option<f64>,
    pub emergency_cutoff_a: Option<f64>,
    pub emergency_release_margin_a: f64,
    pub emergency_release_s: f64,
    pub recovery_backoff_max_s: f64,
    pub recovery_loads_stable_s: f64,
    pub recovery_ev_min_s: f64,
    pub recovery_ev_step_a: f64,
    pub recovery_ev_step_s: f64,
    pub watchdog_enabled: bool,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            interval_s: 1.0,
            deadman_timeout_s: 300,
            write_throttle_s: 30.0,
            ev_reduction_step_a: 1.0,
            ev_throttle_grace_s: 8.0,
            ev_feedback_settle_s: 5.0,
            dlb_overload_delay_s: 5.0,
            dlb_emergency_extra_a: 5.0,
            dlb_overload_max_s: 30.0,
            dlb_recovery_s: 30.0,
            dlb_start_a: None,
            emergency_cutoff_a: None,
            emergency_release_margin_a: 1.0,
            emergency_release_s: 30.0,
            recovery_backoff_max_s: 300.0,
            recovery_loads_stable_s: 60.0,
            recovery_ev_min_s: 60.0,
            recovery_ev_step_a: 1.0,
            recovery_ev_step_s: 5.0,
            watchdog_enabled: true,
        }
    }
}

impl SafetyConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!((5.0..=600.0).contains(&self.dlb_recovery_s), "DLB-hersteltijd moet tussen 5 en 600 seconden liggen");
        anyhow::ensure!((0.0..=30.0).contains(&self.ev_feedback_settle_s), "EV-feedbackwachttijd moet tussen 0 en 30 seconden liggen");
        anyhow::ensure!(
            (0.0..=120.0).contains(&self.dlb_overload_delay_s) && (0.0..=120.0).contains(&self.dlb_overload_max_s),
            "DLB-wachttijd moet tussen 0 en 120 seconden liggen"
        );
        anyhow::ensure!(
            (0.5..=20.0).contains(&self.dlb_emergency_extra_a),
            "DLB-noodmarge moet tussen 0,5 en 20 A liggen"
        );
        anyhow::ensure!(
            self.dlb_overload_max_s >= self.dlb_overload_delay_s,
            "DLB-maximale wachttijd moet groter zijn dan de normale wachttijd"
        );
        anyhow::ensure!(
            (0.5..=30.0).contains(&self.interval_s),
            "veiligheidsinterval moet tussen 0,5 en 30 seconden liggen"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LedgerConfig {
    pub retention_days: i64,
    pub allocation_rule: AllocationRule,
    pub pv_marginal_cost_eur_kwh: f64,
    pub fixed_cost_per_kwh: f64,
    pub sample_interval_s: i64,
}

impl Default for LedgerConfig {
    fn default() -> Self {
        Self {
            retention_days: 3650,
            allocation_rule: AllocationRule::Proportional,
            pv_marginal_cost_eur_kwh: 0.0,
            fixed_cost_per_kwh: 0.0,
            sample_interval_s: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CompensationConfig {
    pub enabled: bool,
    pub mode: String,
    pub rate_eur_kwh: f64,
    pub dynamic_surcharge_eur_kwh: f64,
    pub dynamic_surcharge_pct: f64,
    pub dynamic_interval: String,
    pub backup_rate_eur_kwh: f64,
    pub require_mid_meter: bool,
}

impl Default for CompensationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: "fixed".to_string(),
            rate_eur_kwh: 0.0,
            dynamic_surcharge_eur_kwh: 0.0,
            dynamic_surcharge_pct: 0.0,
            dynamic_interval: "hour".to_string(),
            backup_rate_eur_kwh: 0.0,
            require_mid_meter: true,
        }
    }
}

impl CompensationConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (0.0..=100.0).contains(&self.dynamic_surcharge_pct),
            "toeslagpercentage moet tussen 0 en 100 liggen"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EreConfig {
    pub active: bool,
    pub provider: String,
    /// Wordt in `config.json` bewaard, maar nooit in de publieke API getoond.
    #[serde(default)]
    pub api_token: String,
    pub base_url: String,
    pub price_url: String,
    pub refresh_interval_s: i64,
}

impl Default for EreConfig {
    fn default() -> Self {
        Self {
            active: true,
            provider: "joulo".to_string(),
            api_token: String::new(),
            base_url: "https://api.joulo.nl/functions/v1/api".to_string(),
            price_url: "https://joulo.nl/api/ere-price".to_string(),
            refresh_interval_s: 900,
        }
    }
}

impl EreConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (60..=86400).contains(&self.refresh_interval_s),
            "ERE-verversinterval moet tussen 60 en 86400 seconden liggen"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdapterConfig {
    pub id: String,
    #[serde(rename = "type")]
    pub adapter_type: String,
    pub enabled: bool,
    pub options: Map<String, Value>,
}

impl Default for AdapterConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            adapter_type: String::new(),
            enabled: false,
            options: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HomeAssistantConfig {
    pub url: String,
    pub token: String,
    pub verify_tls: bool,
}

impl Default for HomeAssistantConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            token: String::new(),
            verify_tls: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MqttConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub tls: bool,
    pub tls_insecure: bool,
    pub topic_prefix: String,
    pub discovery_prefix: String,
    pub interval_s: i64,
    pub device_name: String,
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "core-mosquitto".to_string(),
            port: 1883,
            username: String::new(),
            password: String::new(),
            tls: false,
            tls_insecure: false,
            topic_prefix: "kden".to_string(),
            discovery_prefix: "homeassistant".to_string(),
            interval_s: 15,
            device_name: "KD Energy Control".to_string(),
        }
    }
}

impl MqttConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.port >= 1, "MQTT-poort moet tussen 1 en 65535 liggen");
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub language: String,
    pub theme: String,
    pub show_demo_banner: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            language: "nl".to_string(),
            theme: "dark".to_string(),
            show_demo_banner: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FeatureFlags {
    pub tasks: bool,
}

impl Default for FeatureFlags {
    fn default() -> Self {
        Self { tasks: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TasksConfig {
    pub interval_s: f64,
    pub max_tasks: i64,
    /// Taakdefinitionen, bewaard als ruwe JSON zodat `config.json`
    /// round-tript.
    pub items: Vec<Value>,
}

impl Default for TasksConfig {
    fn default() -> Self {
        Self {
            interval_s: 5.0,
            max_tasks: 25,
            items: Vec::new(),
        }
    }
}

impl TasksConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (1.0..=300.0).contains(&self.interval_s),
            "taken-interval moet tussen 1 en 300 seconden liggen"
        );
        anyhow::ensure!(
            (1..=200).contains(&self.max_tasks),
            "max_tasks moet tussen 1 en 200 liggen"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HemsConfig {
    pub version: i64,
    pub setup_completed: bool,
    pub features: FeatureFlags,
    pub site: SiteConfig,
    pub grid: GridConfig,
    pub tariffs: TariffConfig,
    pub battery: BatteryConfig,
    pub ev: EvConfig,
    pub heat_pump: HeatPumpConfig,
    pub optimizer: OptimizerConfig,
    pub forecast: ForecastConfig,
    pub safety: SafetyConfig,
    pub tasks: TasksConfig,
    pub ledger: LedgerConfig,
    pub ere: EreConfig,
    pub compensation: CompensationConfig,
    pub ui: UiConfig,
    pub home_assistant: HomeAssistantConfig,
    pub mqtt: MqttConfig,
    pub adapters: Vec<AdapterConfig>,
    pub assets: Vec<AssetConfig>,
}

impl Default for HemsConfig {
    fn default() -> Self {
        Self {
            version: 1,
            setup_completed: false,
            features: FeatureFlags::default(),
            site: SiteConfig::default(),
            grid: GridConfig::default(),
            tariffs: TariffConfig::default(),
            battery: BatteryConfig::default(),
            ev: EvConfig::default(),
            heat_pump: HeatPumpConfig::default(),
            optimizer: OptimizerConfig::default(),
            forecast: ForecastConfig::default(),
            safety: SafetyConfig::default(),
            tasks: TasksConfig::default(),
            ledger: LedgerConfig::default(),
            ere: EreConfig::default(),
            compensation: CompensationConfig::default(),
            ui: UiConfig::default(),
            home_assistant: HomeAssistantConfig::default(),
            mqtt: MqttConfig::default(),
            adapters: Vec::new(),
            assets: Vec::new(),
        }
    }
}

impl HemsConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        self.site.validate()?;
        self.grid.validate()?;
        self.battery.validate()?;
        self.ev.validate()?;
        self.optimizer.validate()?;
        self.safety.validate()?;
        self.forecast.validate()?;
        self.compensation.validate()?;
        self.ere.validate()?;
        self.mqtt.validate()?;
        self.tasks.validate()?;

        // Eén actief EV-laadpunt.
        let ev_assets = self
            .assets
            .iter()
            .filter(|a| a.kind == AssetKind::EvCharger && a.enabled)
            .count();
        anyhow::ensure!(
            ev_assets <= 1,
            "Meerdere EV-laadpunten worden nog niet ondersteund; gebruik voorlopig één laadpunt en één auto."
        );

        // Unieke ID's en verwijzingen.
        let adapter_ids: Vec<&str> = self.adapters.iter().map(|a| a.id.as_str()).collect();
        anyhow::ensure!(
            adapter_ids.len() == self.adapters.len(),
            "adapter-id's moeten uniek zijn"
        );
        let asset_ids: Vec<&str> = self.assets.iter().map(|a| a.id.as_str()).collect();
        anyhow::ensure!(asset_ids.len() == self.assets.len(), "asset-id's moeten uniek zijn");
        for asset in &self.assets {
            anyhow::ensure!(
                adapter_ids.contains(&asset.adapter.as_str()),
                "asset {:?} verwijst naar onbekende adapter {:?}",
                asset.id,
                asset.adapter
            );
        }
        Ok(())
    }

    pub fn asset(&self, asset_id: &str) -> Option<&AssetConfig> {
        self.assets.iter().find(|a| a.id == asset_id)
    }

    /// Home Assistant-inloggegevens voor o.a. de voorspelling, auto-SoC en de
    /// entiteitenlijst van de EV-wizard (port van `_ha_credentials`).
    ///
    /// De gedeelde `home_assistant`-instellingen gaan voor; anders gebruikt de
    /// eerste ingeschakelde HA-adapter met URL en token zijn eigen gegevens.
    /// Python keek daarbij alleen naar `ha_bridge` en `weheat`; hier tellen ook
    /// de universele `homeassistant`-adapter en `ha_entity` mee, zodat auto-SoC
    /// ook met de moderne HA-koppeling werkt. Een tekstuele `verify_tls`
    /// (`"false"`, `"0"`, `"no"`, `"off"`) geldt als uit, net als in Python.
    pub fn ha_credentials(&self) -> Option<(String, String, bool)> {
        let shared = &self.home_assistant;
        if !shared.url.trim().is_empty() && !shared.token.trim().is_empty() {
            return Some((
                shared.url.trim().to_string(),
                shared.token.trim().to_string(),
                shared.verify_tls,
            ));
        }
        for adapter in &self.adapters {
            if !adapter.enabled
                || !matches!(
                    adapter.adapter_type.as_str(),
                    "ha_bridge" | "weheat" | "homeassistant" | "ha_entity"
                )
            {
                continue;
            }
            let url = adapter
                .options
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let token = adapter
                .options
                .get("token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if url.is_empty() || token.is_empty() {
                continue;
            }
            let verify = match adapter.options.get("verify_tls") {
                None | Some(Value::Null) => true,
                Some(Value::Bool(value)) => *value,
                Some(Value::Number(value)) => value.as_f64().map(|v| v != 0.0).unwrap_or(true),
                Some(Value::String(value)) => !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "false" | "0" | "no" | "off"
                ),
                Some(_) => true,
            };
            return Some((url.to_string(), token.to_string(), verify));
        }
        None
    }

    pub fn to_json(&self) -> anyhow::Result<Value> {
        serde_json::to_value(self).map_err(Into::into)
    }

    /// Bouw een config uit een (mogelijk oud/deel) JSON-object: diepe merge
    /// met de standaardwaarden plus alle migraties uit de Python-versie.
    pub fn from_value(mut data: Value) -> anyhow::Result<Self> {
        data = migrate_ere_compensation(data);
        data = migrate_optimizer_strategy(data);
        data = migrate_optimizer_peak(data);
        data = migrate_ledger_legacy(data);
        data = migrate_tariffs(data);
        data = migrate_removed_ocpp(data);
        data = migrate_homewizard_config(data);

        // Gate: onbekende velden weigeren zoals pydantic `extra="forbid"`,
        // maar alleen na migratie; legacy-sleutels staan er dan niet meer.
        let config: HemsConfig = serde_json::from_value(data)?;
        let mut config = config;
        config.normalize_post_load();
        let config = strip_simulated_devices(config);
        config.validate()?;
        Ok(config)
    }

    /// Nadere normalisatie die in Python in model-validators zit.
    pub fn normalize_post_load(&mut self) {
        self.migrate_home_assistant();
        // Gescheiden laad- en ontlaadrendementen. Oudere configuraties hebben
        // alleen `battery.efficiency` (round-trip). Die wordt als sqrt over
        // laden en ontladen verdeeld. Daarna is `efficiency` alleen nog de
        // afgeleide round-trip voor backwards-compatibiliteit.
        let legacy = self.battery.efficiency.clamp(0.05, 1.0);
        let base = legacy.sqrt();
        let round4 = |value: f64| (value * 10000.0).round() / 10000.0;
        let charge = round4(
            self.battery
                .charge_efficiency
                .unwrap_or(base)
                .clamp(0.05, 1.0),
        );
        let discharge = round4(
            self.battery
                .discharge_efficiency
                .unwrap_or(base)
                .clamp(0.05, 1.0),
        );
        self.battery.charge_efficiency = Some(charge);
        self.battery.discharge_efficiency = Some(discharge);
        self.battery.efficiency = round4((charge * discharge).clamp(0.05, 1.0));
        // Joulo-token: spaties en een optionele "Bearer "-prefix horen niet
        // in de opgeslagen waarde; de UI accepteert beide vormen.
        let raw_token = self.ere.api_token.trim();
        let stripped = if raw_token
            .get(..7)
            .map(|prefix| prefix.eq_ignore_ascii_case("bearer "))
            .unwrap_or(false)
        {
            raw_token[7..].trim()
        } else {
            raw_token
        };
        self.ere.api_token = stripped.to_string();
        self.ere.provider = self.ere.provider.trim().to_lowercase();
        if self.ere.provider.is_empty() {
            self.ere.provider = "joulo".to_string();
        }
        // MQTT-prefixen en interval zoals de Python-validators, met één
        // correctie: een lege discovery_prefix valt terug op "homeassistant"
        // (Python gebruikte daar abusievelijk "kden"). Het interval wordt op
        // 2..300 seconden begrensd.
        let strip_prefix = |value: &str, fallback: &str| {
            let cleaned = value.trim().trim_matches('/').to_string();
            if cleaned.is_empty() {
                fallback.to_string()
            } else {
                cleaned
            }
        };
        self.mqtt.topic_prefix = strip_prefix(&self.mqtt.topic_prefix, "kden");
        self.mqtt.discovery_prefix = strip_prefix(&self.mqtt.discovery_prefix, "homeassistant");
        self.mqtt.interval_s = self.mqtt.interval_s.clamp(2, 300);
        // Handmatig vast tarief: contract geforceerd op "fixed".
        if self.tariffs.price_source == PriceSource::Manual
            && self.tariffs.contract_type != ContractType::Fixed
        {
            self.tariffs.contract_type = ContractType::Fixed;
        }
        // EV: legacy mode "external" -> "fast"; standaard voertuig garanderen.
        if self.ev.mode == "external" {
            self.ev.mode = "fast".to_string();
        }
        if self.ev.vehicles.is_empty() {
            let mut schedule = BTreeMap::new();
            for day in VEHICLE_DAYS {
                schedule.insert(day.to_string(), self.ev.departure_time.clone());
            }
            let name = if self.ev.vehicle.is_empty() { "Auto".to_string() } else { self.ev.vehicle.clone() };
            self.ev.vehicles.push(VehicleProfile {
                id: "default".to_string(),
                name,
                capacity_kwh: self.ev.battery_capacity_kwh,
                target_soc_pct: self.ev.target_soc_pct,
                minimum_soc_pct: 0.0,
                soc_source: self.ev.soc_source.clone(),
                soc_entity: self.ev.soc_entity.clone(),
                range_entity: self.ev.range_entity.clone(),
                target_soc_entity: self.ev.target_soc_entity.clone(),
                plug_entity: String::new(),
                schedule,
                deadline_hard: self.ev.deadline_hard,
            });
        }
        let ids: Vec<String> = self.ev.vehicles.iter().map(|v| v.id.clone()).collect();
        if !ids.contains(&self.ev.active_vehicle) {
            self.ev.active_vehicle = self
                .ev
                .vehicles
                .first()
                .map(|v| v.id.clone())
                .unwrap_or_default();
        }
        // ERE-token normaliseren ("Bearer xxx" -> "xxx").
        let token = self.ere.api_token.trim().to_string();
        let lowered = token.to_lowercase();
        self.ere.api_token = if lowered.starts_with("bearer ") {
            token[7..].trim().to_string()
        } else {
            token
        };
    }

    /// Port van `HemsConfig._migrate_home_assistant`: oude HA-adapters
    /// (`ha_bridge`, `weheat`, `ha_entity`) gaan op in de universele
    /// `homeassistant`-adapter. Adapters met dezelfde URL en hetzelfde token
    /// worden gegroepeerd; adapterbrede entities worden per asset omgezet naar
    /// de universele sleutels (`_legacy_ha_entities`).
    fn migrate_home_assistant(&mut self) {
        let legacy_ids: Vec<String> = self
            .adapters
            .iter()
            .filter(|adapter| {
                matches!(
                    adapter.adapter_type.as_str(),
                    "ha_bridge" | "weheat" | "ha_entity"
                )
            })
            .map(|adapter| adapter.id.clone())
            .collect();
        if legacy_ids.is_empty() {
            return;
        }
        if self.home_assistant.url.trim().is_empty() || self.home_assistant.token.trim().is_empty() {
            let found = self
                .adapters
                .iter()
                .filter(|adapter| legacy_ids.contains(&adapter.id))
                .find_map(|adapter| {
                    let url = adapter
                        .options
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let token = adapter
                        .options
                        .get("token")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if url.is_empty() || token.is_empty() {
                        return None;
                    }
                    let verify = adapter
                        .options
                        .get("verify_tls")
                        .map(value_as_string)
                        .unwrap_or_else(|| "true".to_string());
                    Some((url, token, verify))
                });
            if let Some((url, token, verify)) = found {
                self.home_assistant.url = url.trim_end_matches('/').to_string();
                self.home_assistant.token = token;
                self.home_assistant.verify_tls = !matches!(
                    verify.trim().to_lowercase().as_str(),
                    "false" | "0" | "no" | "off"
                );
            }
        }

        let mut universal: HashMap<(String, String), String> = HashMap::new();
        for adapter in &self.adapters {
            if adapter.adapter_type == "homeassistant" {
                let url = adapter
                    .options
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let token = adapter
                    .options
                    .get("token")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                universal.insert((url, token), adapter.id.clone());
            }
        }

        let mut removed: HashSet<String> = HashSet::new();
        for legacy_id in &legacy_ids {
            let Some(adapter_index) = self
                .adapters
                .iter()
                .position(|adapter| &adapter.id == legacy_id)
            else {
                continue;
            };
            let legacy_options = self.adapters[adapter_index].options.clone();
            let own_assets: Vec<usize> = self
                .assets
                .iter()
                .enumerate()
                .filter(|(_, asset)| &asset.adapter == legacy_id)
                .map(|(index, _)| index)
                .collect();
            if own_assets.is_empty() {
                continue;
            }
            let legacy_url = legacy_options
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let url = if legacy_url.is_empty() {
                self.home_assistant.url.trim().to_string()
            } else {
                legacy_url
            };
            let url = url.trim_end_matches('/').to_string();
            let legacy_token = legacy_options
                .get("token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let token = if legacy_token.is_empty() {
                self.home_assistant.token.trim().to_string()
            } else {
                legacy_token
            };
            if url.is_empty() || token.is_empty() {
                continue;
            }
            let key = (url.clone(), token.clone());
            let target_id = if let Some(target) = universal.get(&key) {
                removed.insert(legacy_id.clone());
                target.clone()
            } else {
                let verify_tls = self.home_assistant.verify_tls;
                let adapter = &mut self.adapters[adapter_index];
                adapter.adapter_type = "homeassistant".to_string();
                adapter.options.insert("url".into(), Value::String(url));
                adapter.options.insert("token".into(), Value::String(token));
                adapter
                    .options
                    .insert("verify_tls".into(), Value::Bool(verify_tls));
                universal.insert(key, legacy_id.clone());
                legacy_id.clone()
            };
            for asset_index in own_assets {
                let asset = &mut self.assets[asset_index];
                let entities = legacy_ha_entities(asset.kind, &legacy_options);
                if !entities.is_empty() {
                    asset
                        .options
                        .insert("entities".into(), Value::Object(entities));
                }
                if let Some(Value::Object(services)) = legacy_options.get("services") {
                    if !services.is_empty() {
                        asset
                            .options
                            .insert("services".into(), Value::Object(services.clone()));
                    }
                }
                asset.adapter = target_id.clone();
            }
        }
        if !removed.is_empty() {
            self.adapters
                .retain(|adapter| !removed.contains(&adapter.id));
        }
    }
}

fn value_as_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Port van `_legacy_ha_entities`: vertaal de oude HA-bridge-sleutels
/// (`grid_power`, `hp_*`, `plug_*`, …) naar de universele adapter.
fn legacy_ha_entities(kind: AssetKind, options: &Map<String, Value>) -> Map<String, Value> {
    let mut source: Map<String, Value> = Map::new();
    if let Some(Value::Object(entities)) = options.get("entities") {
        for (key, value) in entities {
            let text = value_as_string(value);
            if !text.trim().is_empty() {
                source.insert(key.clone(), Value::String(text));
            }
        }
    }
    let get = |key: &str| {
        source
            .get(key)
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()))
    };
    let mut mapped = Map::new();
    match kind {
        AssetKind::GridMeter => {
            mapped.insert("power".into(), get("grid_power"));
            mapped.insert("import_energy".into(), get("grid_import_energy"));
            mapped.insert("export_energy".into(), get("grid_export_energy"));
        }
        AssetKind::PvInverter => {
            mapped.insert("power".into(), get("pv_power"));
        }
        AssetKind::SmartPlug => {
            mapped.insert("plug_power".into(), get("plug_power"));
            mapped.insert("plug_energy".into(), get("plug_energy"));
            mapped.insert("plug_switch".into(), get("plug_switch"));
        }
        AssetKind::EvCharger => {
            mapped.insert("ev_power".into(), get("ev_power"));
            mapped.insert("ev_soc".into(), get("ev_soc"));
            mapped.insert("ev_connected".into(), get("ev_connected"));
            mapped.insert(
                "ev_switch".into(),
                source
                    .get("ev_switch")
                    .cloned()
                    .or_else(|| source.get("ev_connected").cloned())
                    .unwrap_or_else(|| Value::String(String::new())),
            );
        }
        AssetKind::Battery => {
            mapped.insert("battery_power".into(), get("battery_power"));
            mapped.insert("battery_soc".into(), get("battery_soc"));
        }
        // Warmtepomp en overige types houden hun sleutels ongewijzigd.
        _ => return source,
    }
    mapped
}

// ---------------------------------------------------------------------------
// Migraties (identiek aan config.py)
// ---------------------------------------------------------------------------

const ERE_COMPENSATION_FIELDS: [(&str, &str); 8] = [
    ("compensation_mode", "mode"),
    ("rate_eur_kwh", "rate_eur_kwh"),
    ("dynamic_surcharge_eur_kwh", "dynamic_surcharge_eur_kwh"),
    ("dynamic_surcharge_pct", "dynamic_surcharge_pct"),
    ("dynamic_interval", "dynamic_interval"),
    ("backup_rate_eur_kwh", "backup_rate_eur_kwh"),
    ("require_mid_meter", "require_mid_meter"),
    ("enabled", "enabled"),
];

/// Port van `strip_removed_ocpp`: OCPP is niet meer beschikbaar. Oude
/// configuraties mogen geen onbekende adapter of spook-EV houden.
fn migrate_removed_ocpp(mut data: Value) -> Value {
    let Some(object) = data.as_object_mut() else {
        return data;
    };
    let removed_ids: Vec<String> = object
        .get("adapters")
        .and_then(Value::as_array)
        .map(|adapters| {
            adapters
                .iter()
                .filter(|adapter| {
                    adapter
                        .get("type")
                        .and_then(Value::as_str)
                        .map(|kind| kind.eq_ignore_ascii_case("ocpp"))
                        .unwrap_or(false)
                })
                .filter_map(|adapter| adapter.get("id").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if removed_ids.is_empty() {
        return data;
    }
    if let Some(adapters) = object.get_mut("adapters").and_then(Value::as_array_mut) {
        adapters.retain(|adapter| {
            adapter
                .get("id")
                .and_then(Value::as_str)
                .map(|id| !removed_ids.iter().any(|removed| removed == id))
                .unwrap_or(true)
        });
    }
    if let Some(assets) = object.get_mut("assets").and_then(Value::as_array_mut) {
        assets.retain(|asset| {
            asset
                .get("adapter")
                .and_then(Value::as_str)
                .map(|adapter| !removed_ids.iter().any(|removed| removed == adapter))
                .unwrap_or(true)
        });
    }
    let has_ev = object
        .get("assets")
        .and_then(Value::as_array)
        .map(|assets| {
            assets.iter().any(|asset| {
                asset.get("kind").and_then(Value::as_str) == Some("ev_charger")
            })
        })
        .unwrap_or(false);
    if !has_ev {
        let ev = object
            .entry("ev".to_string())
            .or_insert_with(|| Value::Object(Default::default()));
        if let Some(ev) = ev.as_object_mut() {
            ev.insert("enabled".to_string(), Value::Bool(false));
        }
    }
    let ui = object
        .entry("ui".to_string())
        .or_insert_with(|| Value::Object(Default::default()));
    if let Some(ui) = ui.as_object_mut() {
        ui.insert("show_demo_banner".to_string(), Value::Bool(false));
    }
    data
}

/// Port van `normalize_homewizard_config`: HomeWizard noemt de P1 Meter in de
/// API `HWE-P1`, maar in het certificaat `p1dongle`. Oude configs kunnen een
/// ongeldige `tls_hostname` bevatten; normaliseer die zonder de token aan te
/// raken.
fn migrate_homewizard_config(mut data: Value) -> Value {
    let Some(object) = data.as_object_mut() else {
        return data;
    };
    let Some(adapters) = object.get_mut("adapters").and_then(Value::as_array_mut) else {
        return data;
    };
    for adapter in adapters {
        let Some(adapter_object) = adapter.as_object_mut() else {
            continue;
        };
        if adapter_object.get("type").and_then(Value::as_str) != Some("homewizard_p1") {
            continue;
        }
        let options = adapter_object
            .entry("options".to_string())
            .or_insert_with(|| Value::Object(Default::default()));
        let Some(options) = options.as_object_mut() else {
            continue;
        };
        if options.get("product_type").and_then(Value::as_str) != Some("p1dongle") {
            options.insert("product_type".to_string(), Value::String("p1dongle".to_string()));
        }
        let serial = options
            .get("serial")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_lowercase())
            .unwrap_or_default();
        if serial.is_empty() {
            continue;
        }
        let expected = format!("appliance/p1dongle/{serial}");
        if options.get("tls_hostname").and_then(Value::as_str) != Some(expected.as_str()) {
            options.insert("tls_hostname".to_string(), Value::String(expected));
        }
    }
    data
}

fn migrate_ere_compensation(mut data: Value) -> Value {
    let Some(Value::Object(ere)) = data.get("ere").cloned() else {
        return data;
    };
    let mut ere = ere;
    if let Some(vat) = ere.remove("dynamic_vat_pct") {
        ere.entry("dynamic_surcharge_pct".to_string()).or_insert(vat);
    }
    let mut moved = Map::new();
    for (old, new) in ERE_COMPENSATION_FIELDS {
        if let Some(value) = ere.remove(old) {
            moved.insert(new.to_string(), value);
        }
    }
    ere.remove("year");
    data.as_object_mut().unwrap().insert("ere".to_string(), Value::Object(ere));
    if moved.is_empty() {
        return data;
    }
    let compensation = data
        .get("compensation")
        .cloned()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut compensation = compensation;
    for (key, value) in moved {
        compensation.entry(key).or_insert(value);
    }
    data.as_object_mut().unwrap().insert("compensation".to_string(), Value::Object(compensation));
    data
}

fn migrate_optimizer_strategy(mut data: Value) -> Value {
    let Some(Value::Object(optimizer)) = data.get("optimizer").cloned() else {
        return data;
    };
    let Some(raw) = optimizer.get("strategy").and_then(|v| v.as_str()) else {
        return data;
    };
    let value = raw.trim().to_lowercase();
    let known = matches!(
        value.as_str(),
        "cost_minimization" | "self_consumption" | "off"
    );
    if known {
        if value == raw {
            return data;
        }
        data.as_object_mut()
            .unwrap()
            .insert("optimizer".to_string(), Value::Object(optimizer));
        let optimizer = data.get_mut("optimizer").unwrap().as_object_mut().unwrap();
        optimizer.insert("strategy".to_string(), Value::String(value));
        return data;
    }
    let replacement = match value.as_str() {
        "max_self_consumption" | "self_sufficiency" => StrategyName::SelfConsumption,
        _ => StrategyName::CostMinimization,
    };
    tracing::info!("Plannerstrategie {raw:?} bestaat niet meer; {} wordt gebruikt.", replacement);
    let mut optimizer = optimizer;
    optimizer.insert("strategy".to_string(), Value::String(replacement.as_str().to_string()));
    data.as_object_mut().unwrap().insert("optimizer".to_string(), Value::Object(optimizer));
    data
}

fn migrate_optimizer_peak(mut data: Value) -> Value {
    let Some(Value::Object(mut optimizer)) = data.get("optimizer").cloned() else {
        return data;
    };
    if optimizer.remove("peak_penalty_eur_kw").is_some() {
        tracing::info!("Optimizer piekboete is vervallen en wordt genegeerd.");
        data.as_object_mut().unwrap().insert("optimizer".to_string(), Value::Object(optimizer));
    }
    data
}

fn migrate_ledger_legacy(mut data: Value) -> Value {
    let Some(Value::Object(mut ledger)) = data.get("ledger").cloned() else {
        return data;
    };
    let mut removed = false;
    for key in ["battery_marginal_cost_eur_kwh", "energy_tax_refund_export"] {
        if ledger.remove(key).is_some() {
            removed = true;
        }
    }
    if removed {
        tracing::info!("Vervallen grootboekinstellingen worden genegeerd.");
        data.as_object_mut().unwrap().insert("ledger".to_string(), Value::Object(ledger));
    }
    data
}

fn migrate_tariffs(mut data: Value) -> Value {
    let Some(Value::Object(tariffs)) = data.get("tariffs").cloned() else {
        return data;
    };
    let mut tariffs = tariffs;
    let old_source = tariffs
        .get("price_source")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    match old_source.as_str() {
        "energyzero" | "entsoe" | "fixed" => {
            tariffs.insert("price_source".to_string(), Value::String("epexprijzen".to_string()));
            data.as_object_mut().unwrap().insert("setup_completed".to_string(), Value::Bool(false));
        }
        "manual" => {
            tariffs.insert("contract_type".to_string(), Value::String("fixed".to_string()));
        }
        _ => {}
    }
    for obsolete in ["price_api_url", "entsoe_token", "entsoe_area"] {
        tariffs.remove(obsolete);
    }
    // Salderingsregeling is per 1 januari 2027 afgeschaft: de bijbehorende
    // instellingen worden genegeerd. `tax_correction` (belastingcorrectie
    // batterij door de leverancier) blijft bewust behouden.
    for obsolete in [
        "saldering_enabled",
        "saldering_remaining_kwh",
        "saldering_applies_dynamic",
    ] {
        tariffs.remove(obsolete);
    }
    // Contractaliassen normaliseren.
    if let Some(Value::String(contract)) = tariffs.get("contract_type").cloned() {
        if let Some(parsed) = ContractType::parse_lenient(&contract) {
            tariffs.insert("contract_type".to_string(), Value::String(parsed.as_str().to_string()));
        }
    }
    data.as_object_mut().unwrap().insert("tariffs".to_string(), Value::Object(tariffs));
    data
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// Laden en opslaan
// ---------------------------------------------------------------------------

fn read_json_file(path: &Path) -> anyhow::Result<Value> {
    let bytes = std::fs::read(path)?;
    // utf-8-sig: verwijdert een eventuele BOM (Windows-editors).
    let text = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &bytes[3..]
    } else {
        &bytes[..]
    };
    let text = std::str::from_utf8(text)?;
    Ok(serde_json::from_str(text)?)
}

/// Port van Python `strip_simulated_devices`: zodra er echte adapters of
/// assets zijn, verdwijnen de simulator-adapter en al zijn assets. Zo ontstaan
/// geen dubbele (spook)apparaten, zoals een simulator-laadpaal naast een echte
/// laadpaal die samen de EV-validatie laten falen.
///
/// Ook uitgeschakelde, ongebruikte placeholders (`dsmr_p1`, `modbus`,
/// `ha_bridge`, `sg_ready`) worden opgeruimd, net als in Python.
///
/// Bewuste afwijking: een configuratie die uitsluitend uit de simulator
/// bestaat (demo- en testconfiguratie) blijft intact. Python verwijdert de
/// simulator altijd; in Rust is de simulator ook het demo-apparaat.
pub fn strip_simulated_devices(mut config: HemsConfig) -> HemsConfig {
    let simulator_ids: HashSet<String> = config
        .adapters
        .iter()
        .filter(|adapter| adapter.adapter_type == "simulator")
        .map(|adapter| adapter.id.clone())
        .collect();
    let has_real_adapters = config
        .adapters
        .iter()
        .any(|adapter| adapter.adapter_type != "simulator");
    let has_real_assets = config
        .assets
        .iter()
        .any(|asset| !simulator_ids.contains(&asset.adapter));
    let remove_simulators =
        !simulator_ids.is_empty() && (has_real_adapters || has_real_assets);
    let placeholder_types = ["dsmr_p1", "modbus", "ha_bridge", "sg_ready"];
    let used_adapters: HashSet<String> = config
        .assets
        .iter()
        .map(|asset| asset.adapter.clone())
        .collect();
    let mut removed_ids: HashSet<String> = if remove_simulators {
        simulator_ids
    } else {
        HashSet::new()
    };
    config.adapters.retain(|adapter| {
        if removed_ids.contains(&adapter.id) {
            return false;
        }
        if placeholder_types.contains(&adapter.adapter_type.as_str())
            && !adapter.enabled
            && !used_adapters.contains(&adapter.id)
        {
            removed_ids.insert(adapter.id.clone());
            return false;
        }
        true
    });
    if !removed_ids.is_empty() {
        config
            .assets
            .retain(|asset| !removed_ids.contains(&asset.adapter));
        if !config
            .assets
            .iter()
            .any(|asset| asset.kind == AssetKind::Battery)
        {
            config.battery.enabled = false;
        }
        if !config
            .assets
            .iter()
            .any(|asset| asset.kind == AssetKind::EvCharger)
        {
            config.ev.enabled = false;
        }
        if !config
            .assets
            .iter()
            .any(|asset| asset.kind == AssetKind::HeatPump)
        {
            config.heat_pump.enabled = false;
        }
        config.ui.show_demo_banner = false;
    }
    repair_asset_references(config)
}

/// Zorg dat `ev.asset_id`, `battery.asset_id`/`asset_ids` en
/// `heat_pump.asset_id` naar bestaande assets wijzen. Nodig wanneer een
/// simulator-apparaat verdwijnt of wanneer de wizard een nieuw apparaat een
/// afwijkende id geeft (bijvoorbeeld `ev_charger` naast het oude `ev`).
pub fn repair_asset_references(mut config: HemsConfig) -> HemsConfig {
    let ev_ids: Vec<String> = config
        .assets
        .iter()
        .filter(|asset| asset.kind == AssetKind::EvCharger)
        .map(|asset| asset.id.clone())
        .collect();
    if ev_ids.is_empty() {
        config.ev.enabled = false;
    } else if !ev_ids.contains(&config.ev.asset_id) {
        config.ev.asset_id = ev_ids[0].clone();
    }

    let battery_ids: Vec<String> = config
        .assets
        .iter()
        .filter(|asset| asset.kind == AssetKind::Battery)
        .map(|asset| asset.id.clone())
        .collect();
    config
        .battery
        .asset_ids
        .retain(|asset_id| battery_ids.contains(asset_id));
    if battery_ids.is_empty() {
        config.battery.enabled = false;
        config.battery.asset_ids.clear();
    } else if !battery_ids.contains(&config.battery.asset_id) {
        config.battery.asset_id = battery_ids[0].clone();
    }

    let heat_pump_ids: Vec<String> = config
        .assets
        .iter()
        .filter(|asset| asset.kind == AssetKind::HeatPump)
        .map(|asset| asset.id.clone())
        .collect();
    if heat_pump_ids.is_empty() {
        config.heat_pump.enabled = false;
    } else if !heat_pump_ids.contains(&config.heat_pump.asset_id) {
        config.heat_pump.asset_id = heat_pump_ids[0].clone();
    }
    config
}

/// De app-standaard zonder simulatie-apparaten, zoals `APP_DEFAULT_CONFIG`
/// in Python: geen simulator-adapter, batterij/EV/warmtepomp uitgezet.
pub fn app_default_config() -> HemsConfig {
    let mut config = HemsConfig::default();
    config.adapters.retain(|a| a.adapter_type != "simulator");
    config.assets.retain(|a| a.adapter != "sim");
    config.battery.enabled = false;
    config.ev.enabled = false;
    config.heat_pump.enabled = false;
    config.ui.show_demo_banner = false;
    config.normalize_post_load();
    config
}

pub fn load_config(path: Option<&Path>) -> anyhow::Result<HemsConfig> {
    let settings = Settings::default();
    let config_path = path.map(PathBuf::from).unwrap_or_else(|| settings.resolved_config_file());
    if !config_path.exists() {
        return Ok(app_default_config());
    }
    match read_json_file(&config_path) {
        Ok(value) => HemsConfig::from_value(value),
        Err(err) => {
            tracing::warn!(
                "Configuratie {} is niet leesbaar als JSON ({err}); standaardwaarden gebruikt.",
                config_path.display()
            );
            // Net als Python APP_DEFAULT_CONFIG: zonder simulatie-apparaten,
            // zodat een onleesbare configuratie nooit als demo-installatie
            // oogt.
            Ok(app_default_config())
        }
    }
}

pub fn save_config(config: &HemsConfig, path: Option<&Path>) -> anyhow::Result<()> {
    let settings = Settings::default();
    let config_path = path.map(PathBuf::from).unwrap_or_else(|| settings.resolved_config_file());
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = config_path.with_extension("json.tmp");
    let mut text = serde_json::to_string_pretty(config)?;
    text.push('\n');
    std::fs::write(&temporary, text.as_bytes())?;
    std::fs::rename(&temporary, &config_path)?;
    Ok(())
}

/// Pas Home Assistant App-opties (`/data/options.json`) toe op de config.
pub fn apply_ha_options(config: &HemsConfig, options_path: &Path) -> anyhow::Result<HemsConfig> {
    if !options_path.exists() {
        return Ok(config.clone());
    }
    let options = read_json_file(options_path)?;
    let Value::Object(options) = options else {
        return Ok(config.clone());
    };
    let mut data = config.to_json()?;
    let root = data.as_object_mut().unwrap();

    fn set_if(root: &mut Map<String, Value>, options: &Map<String, Value>, key: &str, section: &str, field: &str) {
        let Some(value) = options.get(key) else { return };
        if value.is_null() {
            return;
        }
        if let Value::String(s) = value {
            if s.is_empty() {
                return;
            }
        }
        if let Value::Array(a) = value {
            if a.is_empty() {
                return;
            }
        }
        root.entry(section.to_string()).or_insert_with(|| Value::Object(Map::new()));
        root.get_mut(section).unwrap().as_object_mut().unwrap().insert(field.to_string(), value.clone());
    }

    set_if(root, &options, "grid_operator", "grid", "operator");
    set_if(root, &options, "fuse_a", "grid", "fuse_a");
    set_if(root, &options, "battery_capacity_kwh", "battery", "capacity_kwh");
    set_if(root, &options, "battery_max_charge_w", "battery", "max_charge_w");
    set_if(root, &options, "battery_allow_grid_charge", "battery", "allow_grid_charge");
    set_if(root, &options, "ev_target_soc", "ev", "target_soc_pct");
    set_if(root, &options, "ev_departure_time", "ev", "departure_time");
    set_if(root, &options, "ev_max_current_a", "ev", "max_current_a");
    set_if(root, &options, "compensation_rate", "compensation", "rate_eur_kwh");
    set_if(root, &options, "compensation_enabled", "compensation", "enabled");
    set_if(root, &options, "dry_run", "optimizer", "dry_run");
    set_if(root, &options, "demo", "ui", "show_demo_banner");

    if options.get("demo") == Some(&Value::Bool(false)) {
        if let Some(Value::Array(adapters)) = root.get_mut("adapters") {
            for adapter in adapters {
                if adapter.get("type").and_then(|v| v.as_str()) == Some("simulator") {
                    adapter.as_object_mut().unwrap().insert("enabled".to_string(), Value::Bool(false));
                }
            }
        }
    }

    HemsConfig::from_value(data)
}

/// Of een warmtepomp-asset daadwerkelijk door de optimizer bestuurd kan
/// worden (SET_ON_OFF of SG_READY), zoals `heat_pump_is_controllable`.
pub fn heat_pump_is_controllable(config: &HemsConfig) -> bool {
    use crate::domain::Capability;
    config.assets.iter().any(|asset| {
        asset.kind == AssetKind::HeatPump
            && (asset.capabilities.contains(&Capability::SetOnOff)
                || asset.capabilities.contains(&Capability::SgReady))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_config_is_valid() {
        let config = HemsConfig::default();
        config.validate().unwrap();
    }

    #[test]
    fn build_version_prefers_override_and_falls_back_to_cargo_version() {
        assert_eq!(
            resolve_build_version(Some("0.2.27-beta.1".to_string())),
            "0.2.27-beta.1"
        );
        assert_eq!(resolve_build_version(Some("  ".to_string())), VERSION);
        assert_eq!(resolve_build_version(None), VERSION);
    }

    #[test]
    fn tax_tables_pick_nearest_year() {
        assert_eq!(tax_table_for(2026).year, 2026);
        assert_eq!(tax_table_for(2027).year, 2027);
        assert_eq!(tax_table_for(2020).year, 2026);
        assert_eq!(tax_table_for(2040).year, 2027);
        assert!((tax_table_for(2026).energy_tax_electricity_incl_vat - 0.1108).abs() < 1e-12);
    }

    #[test]
    fn capacity_tariff_picks_nearest_year() {
        let tariff = capacity_tariff_for("liander", 2026).unwrap();
        assert!((tariff.light_connection_eur_year_excl_vat - 297.84).abs() < 1e-9);
        assert!(capacity_tariff_for("custom", 2026).is_none());
        assert!(capacity_tariff_for("onbekend", 2026).is_none());
    }

    #[test]
    fn legacy_strategy_migrates() {
        let data = serde_json::json!({"optimizer": {"strategy": "max_self_consumption"}});
        let config = HemsConfig::from_value(data).unwrap();
        assert_eq!(config.optimizer.strategy, StrategyName::SelfConsumption);
    }

    #[test]
    fn manual_price_source_forces_fixed_contract() {
        let data = serde_json::json!({
            "tariffs": {"price_source": "manual", "contract_type": "dynamic_quarter"}
        });
        let config = HemsConfig::from_value(data).unwrap();
        assert_eq!(config.tariffs.contract_type, ContractType::Fixed);
    }

    #[test]
    fn ere_compensation_migrates() {
        let data = serde_json::json!({
            "ere": {"rate_eur_kwh": 0.05, "dynamic_vat_pct": 9.0, "year": 2026}
        });
        let config = HemsConfig::from_value(data).unwrap();
        assert!((config.compensation.rate_eur_kwh - 0.05).abs() < 1e-12);
        assert!((config.compensation.dynamic_surcharge_pct - 9.0).abs() < 1e-12);
    }

    #[test]
    fn round_trip_json() {
        let config = HemsConfig::default();
        let json = config.to_json().unwrap();
        let restored = HemsConfig::from_value(json).unwrap();
        assert_eq!(restored.grid.fuse_a, config.grid.fuse_a);
        assert_eq!(restored.tariffs.supplier, config.tariffs.supplier);
    }

    #[test]
    fn battery_efficiency_legacy_round_trip_splits_into_charge_and_discharge() {
        let config = HemsConfig::from_value(json!({
            "battery": {"efficiency": 0.9}
        }))
        .unwrap();
        assert_eq!(config.battery.charge_efficiency, Some(0.9487));
        assert_eq!(config.battery.discharge_efficiency, Some(0.9487));
        assert!((config.battery.efficiency - 0.9).abs() < 1e-9);
        assert!(config.battery.efficiency_calibration_enabled);
    }

    #[test]
    fn battery_efficiency_separate_fields_persist_and_drive_round_trip() {
        let config = HemsConfig::from_value(json!({
            "battery": {
                "charge_efficiency": 0.9224,
                "discharge_efficiency": 0.9133,
                "efficiency_calibration_enabled": false
            }
        }))
        .unwrap();
        assert_eq!(config.battery.charge_efficiency, Some(0.9224));
        assert_eq!(config.battery.discharge_efficiency, Some(0.9133));
        let expected_round_trip = (0.9224_f64 * 0.9133_f64 * 10000.0).round() / 10000.0;
        assert!((config.battery.efficiency - expected_round_trip).abs() < 1e-9);
        assert!(!config.battery.efficiency_calibration_enabled);

        let saved = config.to_json().unwrap();
        assert_eq!(saved["battery"]["charge_efficiency"], json!(0.9224));
        assert_eq!(saved["battery"]["discharge_efficiency"], json!(0.9133));
        assert_eq!(
            saved["battery"]["efficiency_calibration_enabled"],
            json!(false)
        );
        let restored = HemsConfig::from_value(saved).unwrap();
        assert_eq!(restored.battery.charge_efficiency, Some(0.9224));
        assert_eq!(restored.battery.discharge_efficiency, Some(0.9133));
    }

    #[test]
    fn legacy_ha_entity_migrates_to_universal_adapter() {
        let data = serde_json::json!({
            "home_assistant": {"url": "", "token": "", "verify_tls": true},
            "adapters": [{
                "id": "ha_old",
                "type": "ha_entity",
                "enabled": true,
                "options": {
                    "url": "http://ha.local:8123",
                    "token": "secret",
                    "entities": {
                        "plug_power": "sensor.power",
                        "plug_energy": "sensor.energy",
                        "plug_switch": "switch.plug"
                    }
                }
            }],
            "assets": [{
                "id": "plug",
                "name": "Oude stekker",
                "kind": "smart_plug",
                "adapter": "ha_old",
                "capabilities": ["measure_power", "measure_energy", "set_on_off"]
            }]
        });
        let config = HemsConfig::from_value(data).unwrap();
        assert_eq!(config.home_assistant.url, "http://ha.local:8123");
        assert_eq!(config.home_assistant.token, "secret");
        assert_eq!(config.adapters.len(), 1);
        assert_eq!(config.adapters[0].adapter_type, "homeassistant");
        assert_eq!(config.assets[0].adapter, "ha_old");
        assert_eq!(
            config.assets[0].options["entities"]["plug_switch"],
            serde_json::json!("switch.plug")
        );
        assert_eq!(
            config.assets[0].options["entities"]["plug_power"],
            serde_json::json!("sensor.power")
        );
        assert_eq!(
            config.assets[0].options["entities"]["plug_energy"],
            serde_json::json!("sensor.energy")
        );
    }

    #[test]
    fn legacy_ha_adapters_group_by_url_and_token() {
        let data = serde_json::json!({
            "home_assistant": {"url": "http://ha.shared:8123", "token": "shared", "verify_tls": false},
            "heat_pump": {"asset_id": "heat_pump", "enabled": true},
            "adapters": [
                {
                    "id": "ha_shared",
                    "type": "homeassistant",
                    "enabled": true,
                    "options": {"url": "http://ha.shared:8123", "token": "shared"}
                },
                {
                    "id": "bridge",
                    "type": "ha_bridge",
                    "enabled": true,
                    "options": {
                        "url": "http://ha.shared:8123/",
                        "token": "shared",
                        "entities": {
                            "grid_power": "sensor.grid_power",
                            "grid_import_energy": "sensor.grid_import",
                            "grid_export_energy": "sensor.grid_export",
                            "pv_power": "sensor.pv_power",
                            "battery_power": "sensor.bat_power",
                            "battery_soc": "sensor.bat_soc",
                            "hp_power_in": "sensor.hp_power",
                            "hp_state": "sensor.hp_state"
                        },
                        "services": {
                            "battery_set_power": {"domain": "number", "service": "set_value", "entity_id": "number.bat"}
                        }
                    }
                },
                {
                    "id": "entity",
                    "type": "ha_entity",
                    "enabled": true,
                    "options": {
                        "url": "http://ha.shared:8123",
                        "token": "shared",
                        "entities": {"plug_power": "sensor.plug_power", "plug_switch": "switch.plug"}
                    }
                }
            ],
            "assets": [
                {"id": "grid", "name": "Grid", "kind": "grid_meter", "adapter": "bridge", "capabilities": ["measure_power", "measure_energy"]},
                {"id": "pv", "name": "PV", "kind": "pv_inverter", "adapter": "bridge", "capabilities": ["measure_power"]},
                {"id": "battery", "name": "Accu", "kind": "battery", "adapter": "bridge", "capabilities": ["read_soc"]},
                {"id": "heat_pump", "name": "WP", "kind": "heat_pump", "adapter": "bridge", "capabilities": ["measure_power"]},
                {"id": "plug", "name": "Stekker", "kind": "smart_plug", "adapter": "entity", "capabilities": ["measure_power", "set_on_off"]}
            ]
        });
        let config = HemsConfig::from_value(data).unwrap();
        // Beide legacy-adapters zijn samengevoegd in de bestaande universele
        // adapter; alleen die blijft over.
        assert_eq!(config.adapters.len(), 1);
        assert_eq!(config.adapters[0].id, "ha_shared");
        assert_eq!(config.adapters[0].adapter_type, "homeassistant");
        assert_eq!(config.adapters[0].options["url"], serde_json::json!("http://ha.shared:8123"));
        assert!(config.assets.iter().all(|asset| asset.adapter == "ha_shared"));
        let asset = |id: &str| {
            config
                .assets
                .iter()
                .find(|asset| asset.id == id)
                .unwrap()
                .clone()
        };
        assert_eq!(asset("grid").options["entities"]["power"], serde_json::json!("sensor.grid_power"));
        assert_eq!(asset("grid").options["entities"]["import_energy"], serde_json::json!("sensor.grid_import"));
        assert_eq!(asset("grid").options["entities"]["export_energy"], serde_json::json!("sensor.grid_export"));
        assert_eq!(asset("pv").options["entities"]["power"], serde_json::json!("sensor.pv_power"));
        assert_eq!(asset("battery").options["entities"]["battery_power"], serde_json::json!("sensor.bat_power"));
        assert_eq!(asset("battery").options["entities"]["battery_soc"], serde_json::json!("sensor.bat_soc"));
        assert_eq!(asset("heat_pump").options["entities"]["hp_power_in"], serde_json::json!("sensor.hp_power"));
        assert_eq!(asset("plug").options["entities"]["plug_switch"], serde_json::json!("switch.plug"));
        assert_eq!(asset("plug").options["entities"]["plug_energy"], serde_json::json!(""));
        // Services worden net als in Python op elke eigen asset gezet.
        assert_eq!(
            asset("battery").options["services"]["battery_set_power"]["entity_id"],
            serde_json::json!("number.bat")
        );
        assert_eq!(config.heat_pump.asset_id, "heat_pump");
    }

    #[test]
    fn legacy_ha_bridge_sets_shared_credentials_and_verify_tls() {
        let data = serde_json::json!({
            "home_assistant": {"url": "", "token": "", "verify_tls": true},
            "adapters": [{
                "id": "bridge",
                "type": "ha_bridge",
                "enabled": true,
                "options": {
                    "url": "http://ha.local:8123/",
                    "token": "tok",
                    "verify_tls": false,
                    "entities": {
                        "grid_power": "sensor.g",
                        "grid_import_energy": "sensor.i",
                        "grid_export_energy": "sensor.e"
                    }
                }
            }],
            "assets": [{
                "id": "grid",
                "name": "Grid",
                "kind": "grid_meter",
                "adapter": "bridge",
                "capabilities": ["measure_power"]
            }]
        });
        let config = HemsConfig::from_value(data).unwrap();
        assert_eq!(config.home_assistant.url, "http://ha.local:8123");
        assert_eq!(config.home_assistant.token, "tok");
        assert!(!config.home_assistant.verify_tls);
        assert_eq!(config.adapters[0].adapter_type, "homeassistant");
        assert_eq!(config.adapters[0].options["url"], serde_json::json!("http://ha.local:8123"));
        assert_eq!(config.adapters[0].options["token"], serde_json::json!("tok"));
        assert_eq!(config.adapters[0].options["verify_tls"], serde_json::json!(false));
        assert_eq!(config.assets[0].options["entities"]["power"], serde_json::json!("sensor.g"));
        assert_eq!(config.assets[0].options["entities"]["import_energy"], serde_json::json!("sensor.i"));
        assert_eq!(config.assets[0].options["entities"]["export_energy"], serde_json::json!("sensor.e"));
    }

    #[test]
    fn legacy_ha_without_credentials_and_weheat_entities() {
        // Zonder URL/token (ook globaal) blijft de legacy-adapter ongemoeid.
        let data = serde_json::json!({
            "adapters": [{
                "id": "bridge",
                "type": "ha_bridge",
                "enabled": true,
                "options": {"entities": {"hp_power": "sensor.hp"}}
            }],
            "assets": [{"id": "hp", "name": "WP", "kind": "heat_pump", "adapter": "bridge"}]
        });
        let config = HemsConfig::from_value(data).unwrap();
        assert_eq!(config.adapters[0].adapter_type, "ha_bridge");
        assert!(config.assets[0].options.get("entities").is_none());

        // Oude Weheat-adapter met hp_*-sleutels: entities blijven gelijk en de
        // adapter wordt universeel.
        let data = serde_json::json!({
            "home_assistant": {"url": "", "token": "", "verify_tls": true},
            "adapters": [{
                "id": "weheat_old",
                "type": "weheat",
                "enabled": true,
                "options": {
                    "url": "http://ha.local:8123",
                    "token": "tok",
                    "entities": {"hp_power_in": "sensor.hp_power", "hp_cop": "sensor.hp_cop"}
                }
            }],
            "assets": [{"id": "wp", "name": "WP", "kind": "heat_pump", "adapter": "weheat_old"}]
        });
        let config = HemsConfig::from_value(data).unwrap();
        assert_eq!(config.adapters[0].adapter_type, "homeassistant");
        assert_eq!(config.assets[0].options["entities"]["hp_power_in"], serde_json::json!("sensor.hp_power"));
        assert_eq!(config.assets[0].options["entities"]["hp_cop"], serde_json::json!("sensor.hp_cop"));
        assert_eq!(config.home_assistant.url, "http://ha.local:8123");
        assert_eq!(config.home_assistant.token, "tok");
    }

    #[test]
    fn ha_credentials_prefers_shared_settings() {
        let mut config = HemsConfig::default();
        config.home_assistant.url = "http://shared.local:8123/".to_string();
        config.home_assistant.token = "shared-token".to_string();
        config.home_assistant.verify_tls = false;
        config.adapters = vec![AdapterConfig {
            id: "ha".to_string(),
            adapter_type: "homeassistant".to_string(),
            enabled: true,
            options: Map::from_iter([
                ("url".to_string(), json!("http://adapter.local:8123")),
                ("token".to_string(), json!("adapter-token")),
            ]),
        }];
        assert_eq!(
            config.ha_credentials(),
            Some((
                "http://shared.local:8123/".to_string(),
                "shared-token".to_string(),
                false
            ))
        );
    }

    #[test]
    fn ha_credentials_reads_universal_and_legacy_adapters() {
        let mut config = HemsConfig::default();
        config.adapters = vec![
            // Uitgeschakelde adapter telt niet mee.
            AdapterConfig {
                id: "uit".to_string(),
                adapter_type: "homeassistant".to_string(),
                enabled: false,
                options: Map::from_iter([
                    ("url".to_string(), json!("http://uit.local:8123")),
                    ("token".to_string(), json!("uit-token")),
                ]),
            },
            // De universele adapter en ha_entity tellen sinds deze ronde mee.
            AdapterConfig {
                id: "ha_entity".to_string(),
                adapter_type: "ha_entity".to_string(),
                enabled: true,
                options: Map::from_iter([
                    ("url".to_string(), json!(" http://ha.local:8123 ")),
                    ("token".to_string(), json!(" geheim ")),
                    ("verify_tls".to_string(), json!("off")),
                ]),
            },
        ];
        assert_eq!(
            config.ha_credentials(),
            Some((
                "http://ha.local:8123".to_string(),
                "geheim".to_string(),
                false
            ))
        );
        // Zonder URL of token geen credentials.
        config.adapters[1].options.remove("token");
        assert_eq!(config.ha_credentials(), None);
    }

    #[test]
    fn mqtt_defaults_and_prefix_normalization_match_python() {
        let config = HemsConfig::default();
        assert_eq!(config.mqtt.topic_prefix, "kden");
        assert_eq!(config.mqtt.discovery_prefix, "homeassistant");
        assert_eq!(config.mqtt.device_name, "KD Energy Control");
        assert_eq!(config.mqtt.interval_s, 15);

        let config = HemsConfig::from_value(json!({
            "mqtt": {
                "topic_prefix": " /mijn/ ",
                "discovery_prefix": "/",
                "interval_s": 999
            }
        }))
        .unwrap();
        assert_eq!(config.mqtt.topic_prefix, "mijn");
        // Python's gedeelde prefix-validator viel ook voor discovery_prefix
        // terug op "kden"; dat is hier gecorrigeerd naar "homeassistant".
        assert_eq!(config.mqtt.discovery_prefix, "homeassistant");
        assert_eq!(config.mqtt.interval_s, 300);

        let config = HemsConfig::from_value(json!({"mqtt": {"interval_s": 1}})).unwrap();
        assert_eq!(config.mqtt.interval_s, 2);
    }

    #[test]
    fn removed_ocpp_is_migrated_out() {
        let config = HemsConfig::from_value(json!({
            "adapters": [
                {"id": "ocpp1", "type": "ocpp", "enabled": true, "options": {}}
            ],
            "assets": [
                {"id": "ev", "name": "EV", "kind": "ev_charger", "adapter": "ocpp1"}
            ],
            "ev": {"enabled": true},
            "ui": {"show_demo_banner": true}
        }))
        .unwrap();
        assert!(config.adapters.is_empty());
        assert!(config.assets.is_empty());
        assert!(!config.ev.enabled);
        assert!(!config.ui.show_demo_banner);
    }

    #[test]
    fn dotenv_pairs_parse_quotes_export_and_comments() {
        let pairs = dotenv_pairs(
            "# commentaar\nHEMS_PORT=8099\nexport HEMS_LOG_LEVEL=\"DEBUG\"\nHEMS_AUTH_TOKEN='geheim'\nongeldig\n",
        );
        assert_eq!(
            pairs,
            vec![
                ("HEMS_PORT".to_string(), "8099".to_string()),
                ("HEMS_LOG_LEVEL".to_string(), "DEBUG".to_string()),
                ("HEMS_AUTH_TOKEN".to_string(), "geheim".to_string()),
            ]
        );
    }

    #[test]
    fn homewizard_tls_hostname_is_normalized() {
        let config = HemsConfig::from_value(json!({
            "adapters": [
                {
                    "id": "hw",
                    "type": "homewizard_p1",
                    "enabled": true,
                    "options": {
                        "serial": "ABC123",
                        "product_type": "HWE-P1",
                        "tls_hostname": "oude-host"
                    }
                }
            ]
        }))
        .unwrap();
        let options = &config.adapters[0].options;
        assert_eq!(options["product_type"], json!("p1dongle"));
        assert_eq!(options["tls_hostname"], json!("appliance/p1dongle/abc123"));
    }

    #[test]
    fn simulator_is_stripped_when_real_devices_exist() {
        let config = HemsConfig::from_value(json!({
            "adapters": [
                {"id": "simulator", "type": "simulator", "enabled": true, "options": {}},
                {"id": "raedian", "type": "raedian", "enabled": true, "options": {"host": "10.0.0.5"}}
            ],
            "assets": [
                {"id": "ev", "name": "Sim-laadpaal", "kind": "ev_charger", "adapter": "simulator"},
                {"id": "grid", "name": "Sim-meter", "kind": "grid_meter", "adapter": "simulator"},
                {"id": "ev_charger", "name": "RAEDIAN laadpaal", "kind": "ev_charger", "adapter": "raedian"}
            ],
            "ev": {"enabled": true}
        }))
        .unwrap();
        let adapters: Vec<&str> = config
            .adapters
            .iter()
            .map(|adapter| adapter.adapter_type.as_str())
            .collect();
        assert_eq!(adapters, vec!["raedian"]);
        let assets: Vec<&str> = config
            .assets
            .iter()
            .map(|asset| asset.adapter.as_str())
            .collect();
        assert_eq!(assets, vec!["raedian"]);
        assert!(config.ev.enabled);
        assert_eq!(config.ev.asset_id, "ev_charger");
        assert!(!config.ui.show_demo_banner);
        config.validate().unwrap();
    }

    #[test]
    fn simulator_only_demo_config_is_kept() {
        let config = HemsConfig::from_value(json!({
            "adapters": [
                {"id": "simulator", "type": "simulator", "enabled": true, "options": {}}
            ],
            "assets": [
                {"id": "grid", "name": "Sim-meter", "kind": "grid_meter", "adapter": "simulator"},
                {"id": "ev", "name": "Sim-laadpaal", "kind": "ev_charger", "adapter": "simulator"}
            ],
            "ev": {"enabled": true}
        }))
        .unwrap();
        assert_eq!(config.adapters.len(), 1);
        assert_eq!(config.adapters[0].adapter_type, "simulator");
        assert_eq!(config.assets.len(), 2);
        assert!(config.ev.enabled);
        assert!(config.ui.show_demo_banner);
    }

    #[test]
    fn two_real_ev_chargers_are_still_rejected() {
        let error = HemsConfig::from_value(json!({
            "adapters": [
                {"id": "raedian", "type": "raedian", "enabled": true, "options": {}},
                {"id": "raedian_2", "type": "raedian", "enabled": true, "options": {}}
            ],
            "assets": [
                {"id": "ev", "name": "Laadpaal 1", "kind": "ev_charger", "adapter": "raedian"},
                {"id": "ev_2", "name": "Laadpaal 2", "kind": "ev_charger", "adapter": "raedian_2"}
            ]
        }))
        .unwrap_err();
        assert!(
            error.to_string().contains("Meerdere EV-laadpunten"),
            "{error}"
        );
    }

    #[test]
    fn unused_disabled_placeholders_are_removed() {
        let config = HemsConfig::from_value(json!({
            "adapters": [
                {"id": "modbus_oud", "type": "modbus", "enabled": false, "options": {}},
                {"id": "raedian", "type": "raedian", "enabled": true, "options": {}}
            ],
            "assets": [
                {"id": "ev", "name": "Laadpaal", "kind": "ev_charger", "adapter": "raedian"}
            ]
        }))
        .unwrap();
        assert_eq!(config.adapters.len(), 1);
        assert_eq!(config.adapters[0].id, "raedian");
    }

    #[test]
    fn dangling_primary_asset_references_are_repaired() {
        let config = HemsConfig::from_value(json!({
            "adapters": [
                {"id": "deye", "type": "deye", "enabled": true, "options": {}},
                {"id": "weheat", "type": "homeassistant", "enabled": true, "options": {}},
                {"id": "raedian", "type": "raedian", "enabled": true, "options": {}}
            ],
            "assets": [
                {"id": "battery_2", "name": "Accu", "kind": "battery", "adapter": "deye"},
                {"id": "heat_pump_2", "name": "WP", "kind": "heat_pump", "adapter": "weheat"},
                {"id": "ev_charger", "name": "Laadpaal", "kind": "ev_charger", "adapter": "raedian"}
            ],
            "battery": {"enabled": true, "asset_id": "battery", "asset_ids": ["battery", "battery_2"]},
            "heat_pump": {"enabled": true, "asset_id": "heat_pump"},
            "ev": {"enabled": true, "asset_id": "ev"}
        }))
        .unwrap();
        assert_eq!(config.battery.asset_id, "battery_2");
        assert_eq!(config.battery.asset_ids, vec!["battery_2".to_string()]);
        assert_eq!(config.heat_pump.asset_id, "heat_pump_2");
        assert_eq!(config.ev.asset_id, "ev_charger");
        assert!(config.battery.enabled && config.heat_pump.enabled && config.ev.enabled);
    }

    #[test]
    fn primary_configuration_is_disabled_without_matching_asset() {
        let config = HemsConfig::from_value(json!({
            "battery": {"enabled": true, "asset_id": "battery"},
            "heat_pump": {"enabled": true, "asset_id": "heat_pump"},
            "ev": {"enabled": true, "asset_id": "ev"}
        }))
        .unwrap();
        assert!(!config.battery.enabled);
        assert!(!config.heat_pump.enabled);
        assert!(!config.ev.enabled);
    }

    #[test]
    fn ere_token_persists_and_is_normalized() {
        let config = HemsConfig::from_value(json!({
            "ere": {
                "active": true,
                "provider": "  Joulo ",
                "api_token": "  Bearer jpt_voorbeeld  ",
                "refresh_interval_s": 900
            }
        }))
        .unwrap();
        assert_eq!(config.ere.api_token, "jpt_voorbeeld");
        assert_eq!(config.ere.provider, "joulo");

        // Het token moet in config.json bewaard blijven (anders werkt de
        // koppeling na een herstart niet meer).
        let saved = config.to_json().unwrap();
        assert_eq!(saved["ere"]["api_token"], json!("jpt_voorbeeld"));
        let restored = HemsConfig::from_value(saved).unwrap();
        assert_eq!(restored.ere.api_token, "jpt_voorbeeld");
        assert_eq!(restored.ere.provider, "joulo");
    }
}
