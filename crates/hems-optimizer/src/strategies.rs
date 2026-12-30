//! Strategiepatroon voor de optimizer.
//!
//! Er is één MILP-kern. Een strategie verandert uitsluitend:
//! * prijscoëfficiënten en boetes in de doelfunctie;
//! * harde versus zachte randvoorwaarden voor EV en warmtepomp;
//! * de gewenste eind-SoC van de accu.

use hems_core::domain::{OptimizationParams, StrategyName};

/// Effectieve knoppen die de MILP-kern per modus meekrijgt.
#[derive(Debug, Clone)]
pub struct StrategyProfile {
    pub name: StrategyName,
    pub export_penalty_eur_kwh: f64,
    pub ev_deadline_hard: bool,
    pub ev_soft_penalty_eur_kwh: f64,
    pub comfort_band_c: f64,
    pub thermal_soft_penalty_eur_k_dt: f64,
    pub battery_no_export: bool,
    /// De accu mag niet via HEMS-setpoints ontladen; het ontladen (eigen
    /// verbruik) wordt overgedragen aan de lokale regeling van de omvormer.
    pub battery_no_discharge: bool,
}

impl StrategyProfile {
    pub fn base(name: StrategyName, params: &OptimizationParams) -> Self {
        Self {
            name,
            export_penalty_eur_kwh: 0.0,
            ev_deadline_hard: params.ev_deadline_hard,
            ev_soft_penalty_eur_kwh: params.min_ev_energy_soft_penalty.max(0.0),
            comfort_band_c: params.comfort_band_c.max(0.1),
            thermal_soft_penalty_eur_k_dt: params.soft_constraint_penalty_eur_kwh.max(0.0),
            battery_no_export: false,
            battery_no_discharge: false,
        }
    }
}

/// Ontkoppelde dispatch die de engine naar een [`hems_core::domain::Plan`]
/// omzet. De MILP-kern en de heuristiek leveren allebei dit object.
#[derive(Debug, Clone)]
pub struct DispatchResult {
    pub grid_import_w: Vec<f64>,
    pub grid_export_w: Vec<f64>,
    pub battery_charge_w: Vec<f64>,
    pub battery_discharge_w: Vec<f64>,
    pub ev_power_w: Vec<f64>,
    pub hp_power_w: Vec<f64>,
    pub curtail_w: Vec<f64>,
    pub ev_connected: Vec<bool>,
    pub hp_on: Vec<bool>,
    pub soc_pct: Option<Vec<f64>>,
    pub ev_soc_pct: Option<Vec<f64>>,
    pub feasible: bool,
    pub solver: String,
    pub warnings: Vec<String>,
}

impl DispatchResult {
    pub fn empty(count: usize, solver: &str, warnings: Vec<String>) -> Self {
        Self {
            grid_import_w: vec![0.0; count],
            grid_export_w: vec![0.0; count],
            battery_charge_w: vec![0.0; count],
            battery_discharge_w: vec![0.0; count],
            ev_power_w: vec![0.0; count],
            hp_power_w: vec![0.0; count],
            curtail_w: vec![0.0; count],
            ev_connected: vec![false; count],
            hp_on: vec![false; count],
            soc_pct: None,
            ev_soc_pct: None,
            feasible: false,
            solver: solver.to_string(),
            warnings,
        }
    }
}

/// Vertaal parameterwaarden naar een effectief strategieprofiel.
pub fn strategy_profile(strategy: StrategyName, params: &OptimizationParams) -> StrategyProfile {
    match strategy {
        StrategyName::CostMinimization => StrategyProfile::base(strategy, params),
        StrategyName::SelfConsumption => {
            let mut profile = StrategyProfile::base(strategy, params);
            // Exportboete minimaal 2 ct/kWh zodat eigen verbruik aantrekkelijker
            // blijft dan terugleveren, ook bij een zeer lage exportprijs.
            profile.export_penalty_eur_kwh = params.self_consumption_weight_eur_kwh.max(0.02);
            profile.battery_no_export = true;
            profile.battery_no_discharge = true;
            profile
        }
        StrategyName::Off => StrategyProfile::base(strategy, params),
    }
}

/// Geef de strategie bij `name`. `off` levert `None`: de runtime hoort dan
/// helemaal niet te rekenen. Onbekende namen vallen terug op kostenminimalisatie.
pub fn get_strategy(name: StrategyName) -> Option<StrategyName> {
    match name {
        StrategyName::Off => None,
        other => Some(other),
    }
}