//! Canonieke domeinmodellen — geen I/O, geen netwerk, geen database.
//!
//! Alle bedragen zijn euro's, alle energiedebieten kWh, alle vermogens watt en
//! alle tijdstempels UTC. Een positief vermogen betekent verbruik/inkoop; een
//! negatief vermogen betekent opwek/levering. Voor de batterij geldt:
//! positief = laden, negatief = ontladen. Dit is de enige conventie in de
//! hele codebase.
//!
//! De JSON-vorm is identiek aan de Python-versie (pydantic `model_dump`),
//! zodat `config.json`, de REST-API en de webinterface compatible blijven.

use crate::timeutil;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

// ---------------------------------------------------------------------------
// Enums (snake_case-strings, identiek aan Python StrEnum)
// ---------------------------------------------------------------------------

// Enum-serialisatie gebeurt met `#[serde(rename_all = "snake_case")]`; de
// Rust-varianten heten daar bewust zo naar.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    GridMeter,
    PvInverter,
    Battery,
    EvCharger,
    HeatPump,
    SmartPlug,
    Baseload,
    Weather,
}

impl AssetKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AssetKind::GridMeter => "grid_meter",
            AssetKind::PvInverter => "pv_inverter",
            AssetKind::Battery => "battery",
            AssetKind::EvCharger => "ev_charger",
            AssetKind::HeatPump => "heat_pump",
            AssetKind::SmartPlug => "smart_plug",
            AssetKind::Baseload => "baseload",
            AssetKind::Weather => "weather",
        }
    }
}

impl std::fmt::Display for AssetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    MeasurePower,
    MeasureEnergy,
    MeasurePhases,
    ReadSoc,
    SetPower,
    SetCurrent,
    SetOnOff,
    SetChargingProfile,
    SetSocTarget,
    SetPhaseMode,
    Curtail,
    SgReady,
    ReadTemperature,
    Rfid,
    MidMeter,
}

impl Capability {
    pub fn as_str(&self) -> &'static str {
        match self {
            Capability::MeasurePower => "measure_power",
            Capability::MeasureEnergy => "measure_energy",
            Capability::MeasurePhases => "measure_phases",
            Capability::ReadSoc => "read_soc",
            Capability::SetPower => "set_power",
            Capability::SetCurrent => "set_current",
            Capability::SetOnOff => "set_on_off",
            Capability::SetChargingProfile => "set_charging_profile",
            Capability::SetSocTarget => "set_soc_target",
            Capability::SetPhaseMode => "set_phase_mode",
            Capability::Curtail => "curtail",
            Capability::SgReady => "sg_ready",
            Capability::ReadTemperature => "read_temperature",
            Capability::Rfid => "rfid",
            Capability::MidMeter => "mid_meter",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandAction {
    SetPower,
    SetCurrent,
    SetOnOff,
    SetChargingProfile,
    SetSocTarget,
    SetPhaseMode,
    Curtail,
    SgReady,
    Noop,
}

impl CommandAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            CommandAction::SetPower => "set_power",
            CommandAction::SetCurrent => "set_current",
            CommandAction::SetOnOff => "set_on_off",
            CommandAction::SetChargingProfile => "set_charging_profile",
            CommandAction::SetSocTarget => "set_soc_target",
            CommandAction::SetPhaseMode => "set_phase_mode",
            CommandAction::Curtail => "curtail",
            CommandAction::SgReady => "sg_ready",
            CommandAction::Noop => "noop",
        }
    }
}

/// Planner-modi: kosten minimaliseren, eigen verbruik maximaliseren of uit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyName {
    #[default]
    CostMinimization,
    SelfConsumption,
    /// Planner uit: geen plan en geen automatische sturing.
    Off,
}

impl StrategyName {
    pub fn as_str(&self) -> &'static str {
        match self {
            StrategyName::CostMinimization => "cost_minimization",
            StrategyName::SelfConsumption => "self_consumption",
            StrategyName::Off => "off",
        }
    }

    /// Accepteert ook legacy-namen en valt terug op kostenminimalisatie,
    /// zoals `_migrate_optimizer_strategy` in Python.
    pub fn parse_lenient(raw: &str) -> StrategyName {
        match raw.trim().to_lowercase().as_str() {
            "cost_minimization" => StrategyName::CostMinimization,
            "self_consumption" | "max_self_consumption" | "self_sufficiency" => {
                StrategyName::SelfConsumption
            }
            "off" => StrategyName::Off,
            _ => StrategyName::CostMinimization,
        }
    }
}

impl std::fmt::Display for StrategyName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractType {
    DynamicQuarter,
    DynamicHour,
    Fixed,
    Variable,
}

impl ContractType {
    pub fn as_str(&self) -> &'static str {
        match self {
            ContractType::DynamicQuarter => "dynamic_quarter",
            ContractType::DynamicHour => "dynamic_hour",
            ContractType::Fixed => "fixed",
            ContractType::Variable => "variable",
        }
    }

    /// Metaliassen uit de Python-validator (`_contract`).
    pub fn parse_lenient(raw: &str) -> Option<ContractType> {
        match raw.trim().to_lowercase().as_str() {
            "dynamic_quarter" | "dynamic" | "dynamic_15" | "quarter" => {
                Some(ContractType::DynamicQuarter)
            }
            "dynamic_hour" | "dynamic_hourly" | "hour" => Some(ContractType::DynamicHour),
            "fixed" => Some(ContractType::Fixed),
            "variable" => Some(ContractType::Variable),
            _ => None,
        }
    }

    pub fn is_dynamic(self) -> bool {
        matches!(self, ContractType::DynamicQuarter | ContractType::DynamicHour)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceSource {
    Epexprijzen,
    #[default]
    Manual,
    Fallback,
}

impl PriceSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            PriceSource::Epexprijzen => "epexprijzen",
            PriceSource::Manual => "manual",
            PriceSource::Fallback => "fallback",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllocationRule {
    Proportional,
    Priority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnergyOrigin {
    #[default]
    Grid,
    Solar,
    Battery,
    Unknown,
}

impl EnergyOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            EnergyOrigin::Grid => "grid",
            EnergyOrigin::Solar => "solar",
            EnergyOrigin::Battery => "battery",
            EnergyOrigin::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    #[default]
    Active,
    Completed,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceHealth {
    Online,
    Degraded,
    Offline,
    Unknown,
}

/// Kwaliteit van een meetwaarde, los van de apparaatgezondheid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementQuality {
    #[default]
    Good,
    Degraded,
    Stale,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlSource {
    #[default]
    Optimizer,
    Task,
    Safety,
    User,
    Deadman,
    Adapter,
}

impl PlanReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            PlanReason::Price => "price",
            PlanReason::SelfConsumption => "self_consumption",
            PlanReason::Peak => "peak",
            PlanReason::Comfort => "comfort",
            PlanReason::Reserve => "reserve",
            PlanReason::Idle => "idle",
            PlanReason::Curtail => "curtail",
            PlanReason::GridCharge => "grid_charge",
        }
    }
}

impl SessionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionStatus::Active => "active",
            SessionStatus::Completed => "completed",
            SessionStatus::Cancelled => "cancelled",
            SessionStatus::Error => "error",
        }
    }
}

impl ControlSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            ControlSource::Optimizer => "optimizer",
            ControlSource::Task => "task",
            ControlSource::Safety => "safety",
            ControlSource::User => "user",
            ControlSource::Deadman => "deadman",
            ControlSource::Adapter => "adapter",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlanReason {
    Price,
    SelfConsumption,
    Peak,
    Comfort,
    Reserve,
    #[default]
    Idle,
    Curtail,
    GridCharge,
}

// ---------------------------------------------------------------------------
// Tijd en prijzen
// ---------------------------------------------------------------------------

fn default_true() -> bool {
    true
}

fn default_generated_at() -> DateTime<Utc> {
    Utc::now()
}

fn default_now() -> DateTime<Utc> {
    Utc::now()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeSlot {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    #[serde(skip)]
    pub duration_h: f64,
    #[serde(skip)]
    pub duration_min: i64,
}

impl TimeSlot {
    pub fn new(start: DateTime<Utc>, end: DateTime<Utc>) -> anyhow::Result<Self> {
        anyhow::ensure!(end > start, "einde moet na start liggen");
        Ok(Self {
            start,
            end,
            duration_h: timeutil::duration_hours(start, end),
            duration_min: (end - start).num_seconds() / 60,
        })
    }
}

/// Marginale prijs voor één kwartier of uur.
///
/// `import_eur_kwh` is inclusief energiebelasting, btw, inkoopopslag en
/// terugleverkosten-vrij; `export_eur_kwh` is wat de gebruiker netto ontvangt
/// bij teruglevering (na terugleverkosten).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceSlot {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub import_eur_kwh: f64,
    pub export_eur_kwh: f64,
    #[serde(default)]
    pub market_eur_kwh: Option<f64>,
    #[serde(default)]
    pub components: Map<String, Value>,
    #[serde(default)]
    pub source: PriceSource,
    #[serde(default = "one_f64")]
    pub confidence: f64,
}

fn one_f64() -> f64 {
    1.0
}

impl PriceSlot {
    pub fn spread_eur_kwh(&self) -> f64 {
        self.import_eur_kwh - self.export_eur_kwh
    }

    pub fn is_negative(&self) -> bool {
        self.import_eur_kwh < 0.0
    }

    pub fn import_ct_kwh(&self) -> f64 {
        self.import_eur_kwh * 100.0
    }

    pub fn export_ct_kwh(&self) -> f64 {
        self.export_eur_kwh * 100.0
    }

    pub fn duration_h(&self) -> f64 {
        timeutil::duration_hours(self.start, self.end)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceSeries {
    pub slots: Vec<PriceSlot>,
    #[serde(default)]
    pub source: PriceSource,
    #[serde(default = "default_generated_at")]
    pub generated_at: DateTime<Utc>,
    #[serde(default = "default_currency")]
    pub currency: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn default_currency() -> String {
    "EUR".to_string()
}

impl PriceSeries {
    pub fn new(slots: Vec<PriceSlot>, source: PriceSource) -> anyhow::Result<Self> {
        // Gesorteerd en zonder overlappingen, zoals de pydantic-validator.
        let mut ordered = slots;
        ordered.sort_by_key(|s| s.start);
        for pair in ordered.windows(2) {
            anyhow::ensure!(pair[0].end <= pair[1].start, "prijsslots overlappen");
        }
        Ok(Self {
            slots: ordered,
            source,
            generated_at: Utc::now(),
            currency: "EUR".to_string(),
            warnings: Vec::new(),
        })
    }

    pub fn at(&self, moment: DateTime<Utc>) -> Option<&PriceSlot> {
        self.slots
            .iter()
            .find(|slot| slot.start <= moment && moment < slot.end)
    }

    pub fn between(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> Vec<&PriceSlot> {
        self.slots
            .iter()
            .filter(|slot| slot.start < end && slot.end > start)
            .collect()
    }

    pub fn negative_slots(&self) -> usize {
        self.slots.iter().filter(|s| s.import_eur_kwh < 0.0).count()
    }

    pub fn average_import(&self) -> f64 {
        if self.slots.is_empty() {
            return 0.0;
        }
        let total_h: f64 = self.slots.iter().map(|s| s.duration_h()).sum();
        if total_h <= 0.0 {
            return 0.0;
        }
        let weighted: f64 = self
            .slots
            .iter()
            .map(|s| s.import_eur_kwh * s.duration_h())
            .sum();
        weighted / total_h
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaxTable {
    pub year: i32,
    pub vat_pct: f64,
    pub energy_tax_electricity_incl_vat: f64,
    pub energy_tax_gas_incl_vat: f64,
    #[serde(default = "default_export_min_pct")]
    pub export_min_pct_of_supply: f64,
    #[serde(default = "default_tax_source")]
    pub source: String,
}

fn default_export_min_pct() -> f64 {
    0.5
}

fn default_tax_source() -> String {
    "Belastingplan".to_string()
}

impl TaxTable {
    pub fn vat_factor(&self) -> f64 {
        1.0 + self.vat_pct / 100.0
    }

    pub fn energy_tax_electricity_excl_vat(&self) -> f64 {
        self.energy_tax_electricity_incl_vat / self.vat_factor()
    }

    pub fn energy_tax_gas_excl_vat(&self) -> f64 {
        self.energy_tax_gas_incl_vat / self.vat_factor()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapacityTariff {
    pub operator: String,
    pub year: i32,
    pub light_connection_eur_year_excl_vat: f64,
    pub heavy_connection_eur_year_excl_vat: f64,
    #[serde(default)]
    pub note: String,
}

// ---------------------------------------------------------------------------
// Meter, apparaten en besturing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeterReading {
    /// Referentietijd van de meting.
    #[serde(default = "default_now")]
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub received_ts: Option<DateTime<Utc>>,
    #[serde(default)]
    pub source_ts: Option<DateTime<Utc>>,
    #[serde(default)]
    pub quality: MeasurementQuality,
    #[serde(default)]
    pub sequence: i64,
    #[serde(default)]
    pub power_import_w: f64,
    #[serde(default)]
    pub power_export_w: f64,
    #[serde(default)]
    pub current_l1_a: f64,
    #[serde(default)]
    pub current_l2_a: f64,
    #[serde(default)]
    pub current_l3_a: f64,
    #[serde(default = "default_voltage")]
    pub voltage_l1_v: f64,
    #[serde(default = "default_voltage")]
    pub voltage_l2_v: f64,
    #[serde(default = "default_voltage")]
    pub voltage_l3_v: f64,
    #[serde(default)]
    pub import_energy_kwh: Option<f64>,
    #[serde(default)]
    pub export_energy_kwh: Option<f64>,
    #[serde(default)]
    pub gas_m3: Option<f64>,
    #[serde(default)]
    pub tariff_indicator: Option<i64>,
    #[serde(default = "default_three")]
    pub phases: i64,
    #[serde(default = "default_unknown")]
    pub source: String,
    #[serde(default)]
    pub extra: Map<String, Value>,
}

fn default_voltage() -> f64 {
    230.0
}

fn default_three() -> i64 {
    3
}

fn default_unknown() -> String {
    "unknown".to_string()
}

impl Default for MeterReading {
    fn default() -> Self {
        Self {
            ts: Utc::now(),
            received_ts: None,
            source_ts: None,
            quality: MeasurementQuality::Good,
            sequence: 0,
            power_import_w: 0.0,
            power_export_w: 0.0,
            current_l1_a: 0.0,
            current_l2_a: 0.0,
            current_l3_a: 0.0,
            voltage_l1_v: 230.0,
            voltage_l2_v: 230.0,
            voltage_l3_v: 230.0,
            import_energy_kwh: None,
            export_energy_kwh: None,
            gas_m3: None,
            tariff_indicator: None,
            phases: 3,
            source: "unknown".to_string(),
            extra: Map::new(),
        }
    }
}

impl MeterReading {
    pub fn net_power_w(&self) -> f64 {
        self.power_import_w - self.power_export_w
    }

    pub fn max_current_a(&self) -> f64 {
        self.current_l1_a.max(self.current_l2_a).max(self.current_l3_a)
    }

    pub fn total_current_a(&self) -> f64 {
        self.current_l1_a + self.current_l2_a + self.current_l3_a
    }

    pub fn per_phase_current(&self) -> Vec<f64> {
        let values = [self.current_l1_a, self.current_l2_a, self.current_l3_a];
        let n = (self.phases.clamp(1, 3)) as usize;
        values[..n].to_vec()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AssetLimits {
    #[serde(default)]
    pub max_power_w: Option<f64>,
    #[serde(default)]
    pub min_power_w: Option<f64>,
    #[serde(default)]
    pub min_current_a: Option<f64>,
    #[serde(default)]
    pub max_current_a: Option<f64>,
    #[serde(default = "default_one")]
    pub phases: i64,
    #[serde(default = "default_voltage")]
    pub voltage_v: f64,
    #[serde(default)]
    pub capacity_kwh: Option<f64>,
    #[serde(default)]
    pub max_charge_w: Option<f64>,
    #[serde(default)]
    pub max_discharge_w: Option<f64>,
    #[serde(default = "default_efficiency")]
    pub efficiency: f64,
    #[serde(default = "default_min_soc")]
    pub min_soc_pct: f64,
    #[serde(default = "default_max_soc")]
    pub max_soc_pct: f64,
    #[serde(default)]
    pub min_run_time_s: i64,
    #[serde(default)]
    pub min_off_time_s: i64,
}

fn default_one() -> i64 {
    1
}

fn default_efficiency() -> f64 {
    0.95
}

fn default_min_soc() -> f64 {
    5.0
}

fn default_max_soc() -> f64 {
    100.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetConfig {
    pub id: String,
    pub name: String,
    pub kind: AssetKind,
    pub adapter: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub limits: AssetLimits,
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default)]
    pub options: Map<String, Value>,
    #[serde(default)]
    pub brand: String,
    #[serde(default)]
    pub model: String,
    /// Fase waarop dit enkelfase-apparaat is aangesloten (1, 2 of 3).
    /// `None` betekent: onbekend of symmetrisch over alle fasen.
    #[serde(default)]
    pub phase: Option<i64>,
}

fn default_priority() -> i64 {
    50
}

impl AssetConfig {
    pub fn validate_id(raw: &str) -> anyhow::Result<String> {
        let cleaned: String = raw
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| if c == ' ' { '_' } else { c })
            .collect();
        anyhow::ensure!(
            !cleaned.is_empty()
                && cleaned
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')),
            "ongeldige asset-id"
        );
        Ok(cleaned)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetState {
    pub asset_id: String,
    pub kind: AssetKind,
    #[serde(default = "default_now")]
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub received_ts: Option<DateTime<Utc>>,
    #[serde(default)]
    pub source_ts: Option<DateTime<Utc>>,
    #[serde(default)]
    pub quality: MeasurementQuality,
    #[serde(default)]
    pub sequence: i64,
    #[serde(default = "default_true")]
    pub online: bool,
    #[serde(default)]
    pub power_w: f64,
    #[serde(default)]
    pub soc_pct: Option<f64>,
    #[serde(default)]
    pub energy_kwh: Option<f64>,
    #[serde(default)]
    pub temperature_c: Option<f64>,
    #[serde(default)]
    pub current_a: Option<f64>,
    #[serde(default)]
    pub phases: Option<i64>,
    #[serde(default)]
    pub phase: Option<i64>,
    #[serde(default)]
    pub health: DeviceHealth,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub extra: Map<String, Value>,
}

impl Default for DeviceHealth {
    fn default() -> Self {
        DeviceHealth::Unknown
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlCommand {
    pub asset_id: String,
    pub action: CommandAction,
    #[serde(default)]
    pub value: Option<f64>,
    #[serde(default = "default_mode_setpoint")]
    pub mode: String,
    #[serde(default)]
    pub payload: Map<String, Value>,
    #[serde(default)]
    pub source: ControlSource,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub valid_until: Option<DateTime<Utc>>,
    #[serde(default = "default_now")]
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub command_id: String,
}

fn default_mode_setpoint() -> String {
    "setpoint".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResult {
    pub asset_id: String,
    pub command_id: String,
    pub ok: bool,
    #[serde(default)]
    pub applied: bool,
    #[serde(default)]
    pub message: String,
    #[serde(default = "default_now")]
    pub ts: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// Voorspellingen en toestand
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatteryState {
    #[serde(default = "default_battery_id")]
    pub asset_id: String,
    #[serde(default = "default_soc")]
    pub soc_pct: f64,
    #[serde(default = "default_capacity")]
    pub capacity_kwh: f64,
    #[serde(default)]
    pub power_w: f64,
    #[serde(default)]
    pub temperature_c: Option<f64>,
    #[serde(default = "default_true")]
    pub online: bool,
    #[serde(default = "default_reserve")]
    pub reserve_soc_pct: f64,
    #[serde(default = "default_5000")]
    pub max_charge_w: f64,
    #[serde(default = "default_5000")]
    pub max_discharge_w: f64,
    #[serde(default = "default_efficiency")]
    pub efficiency: f64,
    #[serde(default)]
    pub charge_efficiency: Option<f64>,
    #[serde(default)]
    pub discharge_efficiency: Option<f64>,
    #[serde(default)]
    pub phase: Option<i64>,
    #[serde(default)]
    pub cycles_total: f64,
}

fn default_battery_id() -> String {
    "battery".to_string()
}

fn default_soc() -> f64 {
    50.0
}

fn default_capacity() -> f64 {
    10.0
}

fn default_reserve() -> f64 {
    10.0
}

fn default_5000() -> f64 {
    5000.0
}

impl Default for BatteryState {
    fn default() -> Self {
        Self {
            asset_id: "battery".to_string(),
            soc_pct: 50.0,
            capacity_kwh: 10.0,
            power_w: 0.0,
            temperature_c: None,
            online: true,
            reserve_soc_pct: 10.0,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            efficiency: 0.95,
            charge_efficiency: None,
            discharge_efficiency: None,
            phase: None,
            cycles_total: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvState {
    #[serde(default = "default_ev_id")]
    pub asset_id: String,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub charging: bool,
    #[serde(default)]
    pub soc_pct: Option<f64>,
    #[serde(default = "default_ev_target")]
    pub target_soc_pct: f64,
    #[serde(default)]
    pub minimum_soc_pct: f64,
    #[serde(default = "default_ev_capacity")]
    pub battery_capacity_kwh: f64,
    #[serde(default)]
    pub departure: Option<DateTime<Utc>>,
    #[serde(default = "default_true")]
    pub deadline_hard: bool,
    #[serde(default)]
    pub energy_needed_kwh: Option<f64>,
    #[serde(default)]
    pub power_w: f64,
    #[serde(default)]
    pub current_a: f64,
    #[serde(default = "default_three")]
    pub phases: i64,
    #[serde(default)]
    pub vehicle: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default = "default_smart")]
    pub mode: String,
    #[serde(default)]
    pub status_reason: String,
    #[serde(default)]
    pub phase: Option<i64>,
    #[serde(default = "default_charger")]
    pub soc_source: String,
    #[serde(default)]
    pub soc_updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub soc_stale: bool,
    #[serde(default)]
    pub range_km: Option<f64>,
    #[serde(default)]
    pub extra: Map<String, Value>,
}

fn default_ev_id() -> String {
    "ev_charger".to_string()
}

fn default_ev_target() -> f64 {
    80.0
}

fn default_ev_capacity() -> f64 {
    60.0
}

fn default_smart() -> String {
    "smart".to_string()
}

fn default_charger() -> String {
    "charger".to_string()
}

impl Default for EvState {
    fn default() -> Self {
        Self {
            asset_id: "ev_charger".to_string(),
            connected: false,
            charging: false,
            soc_pct: None,
            target_soc_pct: 80.0,
            minimum_soc_pct: 0.0,
            battery_capacity_kwh: 60.0,
            departure: None,
            deadline_hard: true,
            energy_needed_kwh: None,
            power_w: 0.0,
            current_a: 0.0,
            phases: 3,
            vehicle: String::new(),
            tag: String::new(),
            session_id: None,
            mode: "smart".to_string(),
            status_reason: String::new(),
            phase: None,
            soc_source: "charger".to_string(),
            soc_updated_at: None,
            soc_stale: false,
            range_km: None,
            extra: Map::new(),
        }
    }
}

impl Default for ThermalState {
    fn default() -> Self {
        Self {
            asset_id: "heat_pump".to_string(),
            buffer_temp_c: None,
            dhw_temp_c: None,
            indoor_temp_c: None,
            outdoor_temp_c: None,
            setpoint_c: 20.0,
            buffer_setpoint_c: 45.0,
            dhw_setpoint_c: 55.0,
            on: false,
            power_w: 0.0,
            sg_ready_state: 2,
            phase: None,
        }
    }
}

impl EvState {
    /// Leidt `energy_needed_kwh` af zoals de pydantic-modelvalidator.
    pub fn derive_energy(&mut self) {
        if self.energy_needed_kwh.is_none() {
            if let Some(soc) = self.soc_pct {
                let delta = ((self.target_soc_pct - soc) / 100.0).max(0.0);
                self.energy_needed_kwh = Some(round_to(delta * self.battery_capacity_kwh, 3));
            }
        }
    }
}

/// Laatste auto-SoC uit Home Assistant (port van
/// `hems/runtime/vehicle_soc.py::VehicleSocState`).
///
/// De service bewaart de waarde met bron en leeftijd; de huishoudstatus neemt
/// hem alleen over zolang hij vers genoeg is.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VehicleSocState {
    #[serde(default)]
    pub soc_pct: Option<f64>,
    #[serde(default)]
    pub range_km: Option<f64>,
    #[serde(default)]
    pub target_soc_pct: Option<f64>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default = "default_true")]
    pub stale: bool,
    #[serde(default)]
    pub error: String,
}

impl Default for VehicleSocState {
    fn default() -> Self {
        Self {
            soc_pct: None,
            range_km: None,
            target_soc_pct: None,
            source: String::new(),
            updated_at: None,
            stale: true,
            error: String::new(),
        }
    }
}

impl VehicleSocState {
    /// Zelfde vorm en veldvolgorde als `VehicleSocState.as_dict()` in Python.
    pub fn as_dict(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Afronding zoals Python `round(x, decimals)`: correct afgerond op de
/// binaire waarde (half-to-even), zonder de fouten van een factor-vermenig-
/// validie aanpak.
pub fn round_to(value: f64, decimals: u32) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let formatted = format!("{:.*}", decimals as usize, value);
    formatted.parse::<f64>().unwrap_or(value)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThermalState {
    #[serde(default = "default_hp_id")]
    pub asset_id: String,
    #[serde(default)]
    pub buffer_temp_c: Option<f64>,
    #[serde(default)]
    pub dhw_temp_c: Option<f64>,
    #[serde(default)]
    pub indoor_temp_c: Option<f64>,
    #[serde(default)]
    pub outdoor_temp_c: Option<f64>,
    #[serde(default = "default_setpoint")]
    pub setpoint_c: f64,
    #[serde(default = "default_buffer_setpoint")]
    pub buffer_setpoint_c: f64,
    #[serde(default = "default_dhw_setpoint")]
    pub dhw_setpoint_c: f64,
    #[serde(default)]
    pub on: bool,
    #[serde(default)]
    pub power_w: f64,
    #[serde(default = "default_sg_ready")]
    pub sg_ready_state: i64,
    #[serde(default)]
    pub phase: Option<i64>,
}

fn default_hp_id() -> String {
    "heat_pump".to_string()
}

fn default_setpoint() -> f64 {
    20.0
}

fn default_buffer_setpoint() -> f64 {
    45.0
}

fn default_dhw_setpoint() -> f64 {
    55.0
}

fn default_sg_ready() -> i64 {
    2
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HouseState {
    #[serde(default = "default_now")]
    pub now: DateTime<Utc>,
    // Zie handmatige Default-implementatie hieronder.
    #[serde(default)]
    pub meter: Option<MeterReading>,
    #[serde(default)]
    pub assets: Vec<AssetState>,
    #[serde(default)]
    pub battery: Option<BatteryState>,
    #[serde(default)]
    pub ev: Option<EvState>,
    #[serde(default)]
    pub thermal: Option<ThermalState>,
    #[serde(default)]
    pub pv_power_w: f64,
    #[serde(default)]
    pub baseload_w: f64,
}

impl Default for HouseState {
    fn default() -> Self {
        Self {
            now: Utc::now(),
            meter: None,
            assets: Vec::new(),
            battery: None,
            ev: None,
            thermal: None,
            pv_power_w: 0.0,
            baseload_w: 0.0,
        }
    }
}

impl HouseState {
    pub fn asset(&self, asset_id: &str) -> Option<&AssetState> {
        self.assets.iter().find(|a| a.asset_id == asset_id)
    }
}

// ---------------------------------------------------------------------------
// Optimalisatie
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimizationParams {
    #[serde(default)]
    pub strategy: StrategyName,
    #[serde(default = "default_true")]
    pub battery_enabled: bool,
    #[serde(default = "default_min_soc")]
    pub battery_min_soc_pct: f64,
    #[serde(default = "default_max_soc")]
    pub battery_max_soc_pct: f64,
    #[serde(default = "default_reserve")]
    pub battery_reserve_soc_pct: f64,
    #[serde(default = "default_degradation")]
    pub battery_degradation_eur_kwh: f64,
    #[serde(default)]
    pub battery_terminal_value_eur_kwh: Option<f64>,
    #[serde(default = "default_true")]
    pub battery_allow_export: bool,
    #[serde(default)]
    pub battery_allow_grid_charge: bool,
    #[serde(default)]
    pub battery_grid_charge_tax_ack: bool,
    #[serde(default)]
    pub battery_max_charge_price_eur_kwh: f64,
    #[serde(default)]
    pub battery_local_ct: bool,
    #[serde(default)]
    pub battery_target_kwh: f64,
    #[serde(default)]
    pub battery_target_index: Option<i64>,
    #[serde(default)]
    pub battery_target_max_price_eur_kwh: f64,
    #[serde(default = "default_target_penalty")]
    pub battery_target_penalty_eur_kwh: f64,
    #[serde(default)]
    pub battery_target_hard: bool,
    #[serde(default)]
    pub battery_post_target_max_soc_pct: Option<f64>,
    #[serde(default)]
    pub battery_post_target_grace_slots: i64,
    #[serde(default)]
    pub battery_reserve_until_pct: f64,
    #[serde(default)]
    pub battery_reserve_until: Option<DateTime<Utc>>,
    #[serde(default = "default_true")]
    pub ev_enabled: bool,
    #[serde(default = "default_ev_min_current")]
    pub ev_min_current_a: f64,
    #[serde(default = "default_ev_max_current")]
    pub ev_max_current_a: f64,
    #[serde(default = "default_three")]
    pub ev_phases: i64,
    #[serde(default = "default_voltage")]
    pub ev_voltage_v: f64,
    #[serde(default = "default_ev_target")]
    pub ev_target_soc_pct: f64,
    #[serde(default)]
    pub ev_minimum_soc_pct: f64,
    #[serde(default)]
    pub ev_departure: Option<DateTime<Utc>>,
    #[serde(default = "default_true")]
    pub ev_deadline_hard: bool,
    #[serde(default = "default_true")]
    pub ev_allow_battery_support: bool,
    #[serde(default = "default_ev_capacity")]
    pub ev_battery_capacity_kwh: f64,
    #[serde(default = "default_ev_efficiency")]
    pub ev_charge_efficiency: f64,
    #[serde(default)]
    pub heat_pump_enabled: bool,
    #[serde(default = "default_hp_max")]
    pub heat_pump_max_w: f64,
    #[serde(default = "default_hp_min")]
    pub heat_pump_min_w: f64,
    #[serde(default = "default_one")]
    pub heat_pump_min_run_slots: i64,
    #[serde(default = "default_one")]
    pub heat_pump_min_off_slots: i64,
    #[serde(default = "default_fuse")]
    pub grid_fuse_a: f64,
    #[serde(default = "default_three")]
    pub grid_phases: i64,
    #[serde(default = "default_voltage")]
    pub grid_voltage_v: f64,
    #[serde(default = "default_safety_margin")]
    pub grid_safety_margin_a: f64,
    #[serde(default)]
    pub max_grid_import_w: Option<f64>,
    #[serde(default)]
    pub max_grid_export_w: Option<f64>,
    #[serde(default = "default_true")]
    pub allow_export: bool,
    #[serde(default = "default_true")]
    pub allow_curtailment: bool,
    #[serde(default)]
    pub self_consumption_weight_eur_kwh: f64,
    #[serde(default = "default_true")]
    pub prefer_full_power: bool,
    #[serde(default = "default_full_power_penalty")]
    pub full_power_penalty_eur_kwh: f64,
    #[serde(default = "default_comfort_band")]
    pub comfort_band_c: f64,
    #[serde(default = "default_soft_penalty")]
    pub soft_constraint_penalty_eur_kwh: f64,
    #[serde(default = "default_time_limit")]
    pub time_limit_s: f64,
    #[serde(default = "default_mip_gap")]
    pub mip_gap: f64,
    #[serde(default = "default_true")]
    pub use_milp: bool,
    #[serde(default = "default_ev_soft")]
    pub min_ev_energy_soft_penalty: f64,
}

fn default_degradation() -> f64 {
    0.02
}

fn default_target_penalty() -> f64 {
    0.10
}

fn default_ev_min_current() -> f64 {
    6.0
}

fn default_ev_max_current() -> f64 {
    16.0
}

fn default_ev_efficiency() -> f64 {
    0.92
}

fn default_hp_max() -> f64 {
    3000.0
}

fn default_hp_min() -> f64 {
    800.0
}

fn default_fuse() -> f64 {
    25.0
}

fn default_safety_margin() -> f64 {
    1.0
}

fn default_full_power_penalty() -> f64 {
    1.0
}

fn default_comfort_band() -> f64 {
    1.0
}

fn default_soft_penalty() -> f64 {
    50.0
}

fn default_time_limit() -> f64 {
    8.0
}

fn default_mip_gap() -> f64 {
    0.005
}

fn default_ev_soft() -> f64 {
    10.0
}

impl Default for OptimizationParams {
    fn default() -> Self {
        Self {
            strategy: StrategyName::CostMinimization,
            battery_enabled: true,
            battery_min_soc_pct: 10.0,
            battery_max_soc_pct: 100.0,
            battery_reserve_soc_pct: 10.0,
            battery_degradation_eur_kwh: 0.02,
            battery_terminal_value_eur_kwh: None,
            battery_allow_export: true,
            battery_allow_grid_charge: false,
            battery_grid_charge_tax_ack: false,
            battery_max_charge_price_eur_kwh: 0.0,
            battery_local_ct: false,
            battery_target_kwh: 0.0,
            battery_target_index: None,
            battery_target_max_price_eur_kwh: 0.0,
            battery_target_penalty_eur_kwh: 0.10,
            battery_target_hard: false,
            battery_post_target_max_soc_pct: None,
            battery_post_target_grace_slots: 0,
            battery_reserve_until_pct: 0.0,
            battery_reserve_until: None,
            ev_enabled: true,
            ev_min_current_a: 6.0,
            ev_max_current_a: 16.0,
            ev_phases: 3,
            ev_voltage_v: 230.0,
            ev_target_soc_pct: 80.0,
            ev_minimum_soc_pct: 0.0,
            ev_departure: None,
            ev_deadline_hard: true,
            ev_allow_battery_support: true,
            ev_battery_capacity_kwh: 60.0,
            ev_charge_efficiency: 0.92,
            heat_pump_enabled: false,
            heat_pump_max_w: 3000.0,
            heat_pump_min_w: 800.0,
            heat_pump_min_run_slots: 1,
            heat_pump_min_off_slots: 1,
            grid_fuse_a: 25.0,
            grid_phases: 3,
            grid_voltage_v: 230.0,
            grid_safety_margin_a: 1.0,
            max_grid_import_w: None,
            max_grid_export_w: None,
            allow_export: true,
            allow_curtailment: true,
            self_consumption_weight_eur_kwh: 0.0,
            prefer_full_power: true,
            full_power_penalty_eur_kwh: 1.0,
            comfort_band_c: 1.0,
            soft_constraint_penalty_eur_kwh: 50.0,
            time_limit_s: 8.0,
            mip_gap: 0.005,
            use_milp: true,
            min_ev_energy_soft_penalty: 10.0,
        }
    }
}

/// Alle invoer voor één MPC-cyclus, netjes gescheiden van I/O.
#[derive(Debug, Clone)]
pub struct OptimizationInput {
    // (Clone nodig voor de async-optimizer met fallback.)
    pub now: DateTime<Utc>,
    pub slots: Vec<TimeSlot>,
    pub prices: Vec<PriceSlot>,
    pub pv_w: Vec<f64>,
    pub baseload_w: Vec<f64>,
    pub battery: Option<BatteryState>,
    pub ev: Option<EvState>,
    pub thermal: Option<ThermalState>,
    pub params: OptimizationParams,
}

impl OptimizationInput {
    pub fn new(
        now: DateTime<Utc>,
        slots: Vec<TimeSlot>,
        prices: Vec<PriceSlot>,
        pv_w: Vec<f64>,
        baseload_w: Vec<f64>,
        battery: Option<BatteryState>,
        ev: Option<EvState>,
        thermal: Option<ThermalState>,
        params: OptimizationParams,
    ) -> anyhow::Result<Self> {
        let count = slots.len();
        anyhow::ensure!(prices.len() == count, "prijzen en slots verschillen in lengte");
        anyhow::ensure!(pv_w.is_empty() || pv_w.len() == count, "PV-voorspelling en slots verschillen in lengte");
        anyhow::ensure!(
            baseload_w.is_empty() || baseload_w.len() == count,
            "baseload en slots verschillen in lengte"
        );
        for (slot, price) in slots.iter().zip(prices.iter()) {
            anyhow::ensure!(
                slot.start == price.start && slot.end == price.end,
                "prijs en slot zijn niet uitgelijnd"
            );
        }
        Ok(Self {
            now,
            slots,
            prices,
            pv_w,
            baseload_w,
            battery,
            ev,
            thermal,
            params,
        })
    }

    pub fn horizon_start(&self) -> DateTime<Utc> {
        self.slots.first().map(|s| s.start).unwrap_or(self.now)
    }

    pub fn horizon_end(&self) -> DateTime<Utc> {
        self.slots.last().map(|s| s.end).unwrap_or(self.now)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanSlot {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    #[serde(default)]
    pub grid_import_w: f64,
    #[serde(default)]
    pub grid_export_w: f64,
    #[serde(default)]
    pub battery_charge_w: f64,
    #[serde(default)]
    pub battery_discharge_w: f64,
    /// `setpoint` | `self_consumption` | `hold`
    #[serde(default = "default_mode_setpoint")]
    pub battery_mode: String,
    #[serde(default)]
    pub battery_reason: String,
    #[serde(default)]
    pub ev_power_w: f64,
    #[serde(default)]
    pub ev_current_a: f64,
    #[serde(default)]
    pub ev_connected: bool,
    #[serde(default)]
    pub hp_power_w: f64,
    #[serde(default)]
    pub hp_on: bool,
    #[serde(default)]
    pub curtail_w: f64,
    #[serde(default)]
    pub soc_pct: Option<f64>,
    #[serde(default)]
    pub ev_soc_pct: Option<f64>,
    #[serde(default)]
    pub baseload_w: f64,
    #[serde(default)]
    pub pv_w: f64,
    #[serde(default)]
    pub price_import_eur_kwh: f64,
    #[serde(default)]
    pub price_export_eur_kwh: f64,
    #[serde(default)]
    pub cost_eur: f64,
    #[serde(default)]
    pub reason: PlanReason,
}

impl PlanSlot {
    pub fn total_load_w(&self) -> f64 {
        self.baseload_w + self.ev_power_w + self.hp_power_w + self.battery_charge_w.max(0.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub plan_id: String,
    #[serde(default = "default_now")]
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub strategy: StrategyName,
    pub horizon_start: DateTime<Utc>,
    pub horizon_end: DateTime<Utc>,
    #[serde(default)]
    pub slots: Vec<PlanSlot>,
    #[serde(default)]
    pub objective_eur: f64,
    #[serde(default = "default_unknown_solver")]
    pub solver: String,
    #[serde(default)]
    pub solve_ms: f64,
    #[serde(default = "default_true")]
    pub feasible: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn default_unknown_solver() -> String {
    "unknown".to_string()
}

impl Plan {
    pub fn first_slot(&self) -> Option<&PlanSlot> {
        self.slots.first()
    }

    pub fn planned_cost_eur(&self) -> f64 {
        round_to(self.slots.iter().map(|s| s.cost_eur).sum(), 6)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OptimizerStatus {
    #[serde(default)]
    pub last_run: Option<DateTime<Utc>>,
    #[serde(default)]
    pub next_run: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_solve_ms: f64,
    #[serde(default)]
    pub solver: String,
    #[serde(default = "default_true")]
    pub feasible: bool,
    #[serde(default)]
    pub objective_eur: f64,
    #[serde(default)]
    pub strategy: StrategyName,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyStatus {
    #[serde(default)]
    pub last_check: Option<DateTime<Utc>>,
    #[serde(default = "default_fuse")]
    pub fuse_limit_a: f64,
    #[serde(default)]
    pub effective_limit_a: Option<f64>,
    #[serde(default)]
    pub phase_currents_a: Vec<f64>,
    #[serde(default)]
    pub max_current_a: f64,
    #[serde(default = "default_fuse")]
    pub headroom_a: f64,
    #[serde(default)]
    pub dlb_active: bool,
    #[serde(default)]
    pub tripped: bool,
    /// Noodafschakeling actief (EV en batterij op 0).
    #[serde(default)]
    pub emergency_active: bool,
    /// Fase van het gefaseerde herstel.
    #[serde(default)]
    pub recovery_phase: String,
    #[serde(default)]
    pub dlb_start_a: Option<f64>,
    #[serde(default)]
    pub emergency_cutoff_a: Option<f64>,
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(default)]
    pub last_action: String,
    #[serde(default = "default_true")]
    pub watchdog_ok: bool,
    #[serde(default)]
    pub deadman_triggered: bool,
}

impl Default for SafetyStatus {
    fn default() -> Self {
        Self {
            last_check: None,
            fuse_limit_a: 25.0,
            effective_limit_a: None,
            phase_currents_a: Vec::new(),
            max_current_a: 0.0,
            headroom_a: 25.0,
            dlb_active: false,
            tripped: false,
            emergency_active: false,
            recovery_phase: String::new(),
            dlb_start_a: None,
            emergency_cutoff_a: None,
            actions: Vec::new(),
            last_action: String::new(),
            watchdog_ok: true,
            deadman_triggered: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WatchdogStatus {
    #[serde(default)]
    pub last_seen: Option<DateTime<Utc>>,
    #[serde(default)]
    pub age_s: f64,
    #[serde(default = "default_true")]
    pub ok: bool,
    #[serde(default)]
    pub triggered: bool,
    #[serde(default)]
    pub reason: String,
}

// ---------------------------------------------------------------------------
// Grootboek, kosten en EV-declaratie
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerInterval {
    pub interval_start: DateTime<Utc>,
    pub interval_end: DateTime<Utc>,
    pub asset_id: String,
    #[serde(default)]
    pub grid_kwh: f64,
    #[serde(default)]
    pub solar_kwh: f64,
    #[serde(default)]
    pub battery_kwh: f64,
    #[serde(default)]
    pub total_kwh: f64,
    #[serde(default)]
    pub import_price_eur_kwh: f64,
    #[serde(default)]
    pub export_price_eur_kwh: f64,
    #[serde(default)]
    pub cost_eur: f64,
    #[serde(default)]
    pub detail: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostEntry {
    pub interval_start: DateTime<Utc>,
    pub interval_end: DateTime<Utc>,
    pub asset_id: String,
    pub energy_kwh: f64,
    #[serde(default)]
    pub origin: EnergyOrigin,
    #[serde(default)]
    pub unit_price_eur_kwh: f64,
    #[serde(default)]
    pub cost_eur: f64,
    #[serde(default = "default_consumption")]
    pub category: String,
}

fn default_consumption() -> String {
    "consumption".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostSummary {
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    #[serde(default)]
    pub total_eur: f64,
    #[serde(default)]
    pub grid_import_eur: f64,
    #[serde(default)]
    pub grid_export_eur: f64,
    #[serde(default)]
    pub solar_eur: f64,
    #[serde(default)]
    pub battery_eur: f64,
    #[serde(default)]
    pub standing_charges_eur: f64,
    #[serde(default)]
    pub system_eur: f64,
    #[serde(default)]
    pub energy_kwh: f64,
    #[serde(default)]
    pub grid_import_kwh: f64,
    #[serde(default)]
    pub grid_export_kwh: f64,
    #[serde(default)]
    pub solar_kwh: f64,
    #[serde(default)]
    pub battery_kwh: f64,
    #[serde(default)]
    pub per_asset: Map<String, Value>,
    #[serde(default)]
    pub per_asset_kwh: Map<String, Value>,
    #[serde(default)]
    pub capacity_tariff_eur: f64,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvCostBreakdown {
    #[serde(default)]
    pub energy_kwh: f64,
    #[serde(default)]
    pub grid_kwh: f64,
    #[serde(default)]
    pub solar_kwh: f64,
    #[serde(default)]
    pub battery_kwh: f64,
    #[serde(default)]
    pub energy_cost_eur: f64,
    #[serde(default)]
    pub fixed_cost_eur: f64,
    #[serde(default)]
    pub total_eur: f64,
    #[serde(default)]
    pub compensation_eur: f64,
    #[serde(default)]
    pub net_eur: f64,
    #[serde(default)]
    pub profit_eur: f64,
    #[serde(default)]
    pub effective_price_eur_kwh: f64,
    #[serde(default)]
    pub detail: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvSession {
    pub session_id: String,
    pub asset_id: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub vehicle: String,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub start_meter_kwh: Option<f64>,
    #[serde(default)]
    pub end_meter_kwh: Option<f64>,
    #[serde(default)]
    pub energy_kwh: f64,
    #[serde(default)]
    pub status: SessionStatus,
    #[serde(default)]
    pub cost: EvCostBreakdown,
    #[serde(default)]
    pub compensation_eur: f64,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub meter_source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompensationCredit {
    pub credit_id: String,
    pub session_id: String,
    pub energy_kwh: f64,
    pub amount_eur: f64,
    #[serde(default = "default_pending")]
    pub status: String,
    #[serde(default = "default_now")]
    pub created_at: DateTime<Utc>,
}

fn default_pending() -> String {
    "pending".to_string()
}

// ---------------------------------------------------------------------------
// Runtime en API
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeStatus {
    #[serde(default = "default_now")]
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub setup_required: bool,
    #[serde(default = "default_now")]
    pub now: DateTime<Utc>,
    #[serde(default = "default_dry_run")]
    pub mode: String,
    #[serde(default)]
    pub demo: bool,
    #[serde(default)]
    pub safe_mode: bool,
    #[serde(default = "default_auto")]
    pub battery_manual: String,
    #[serde(default)]
    pub strategy: StrategyName,
    #[serde(default)]
    pub house: HouseState,
    #[serde(default)]
    pub optimizer: OptimizerStatus,
    #[serde(default)]
    pub safety: SafetyStatus,
    #[serde(default)]
    pub watchdog: WatchdogStatus,
    #[serde(default)]
    pub adapters: Map<String, Value>,
    #[serde(default)]
    pub battery_target: Option<Value>,
    #[serde(default)]
    pub vehicle_soc: Option<Value>,
    #[serde(default)]
    pub battery_control: Option<Value>,
    #[serde(default)]
    pub active_vehicle: String,
    #[serde(default)]
    pub ev_assist: bool,
    #[serde(default)]
    pub tasks: Map<String, Value>,
    #[serde(default)]
    pub data_health: Map<String, Value>,
    #[serde(default)]
    pub control_plane: Map<String, Value>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default = "default_version")]
    pub version: String,
}

fn default_dry_run() -> String {
    "dry_run".to_string()
}

fn default_auto() -> String {
    "auto".to_string()
}

fn default_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    #[serde(default = "default_ok")]
    pub status: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub uptime_s: f64,
    #[serde(default = "default_true")]
    pub database: bool,
    #[serde(default = "default_true")]
    pub optimizer: bool,
    #[serde(default)]
    pub adapters: Map<String, Value>,
}

fn default_ok() -> String {
    "ok".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacktestResult {
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    #[serde(default)]
    pub actual_cost_eur: f64,
    #[serde(default)]
    pub optimized_cost_eur: f64,
    #[serde(default)]
    pub savings_eur: f64,
    #[serde(default)]
    pub savings_pct: f64,
    #[serde(default)]
    pub actual_import_kwh: f64,
    #[serde(default)]
    pub optimized_import_kwh: f64,
    #[serde(default)]
    pub actual_export_kwh: f64,
    #[serde(default)]
    pub optimized_export_kwh: f64,
    #[serde(default)]
    pub slots: i64,
    #[serde(default)]
    pub solver: String,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// Hulpfunctie: rounds zoals Python `round(x, 6)` voor tariefcomponenten.
pub fn round6(value: f64) -> f64 {
    round_to(value, 6)
}

/// Rounds zoals Python `round(x, 8)`.
pub fn round8(value: f64) -> f64 {
    round_to(value, 8)
}
