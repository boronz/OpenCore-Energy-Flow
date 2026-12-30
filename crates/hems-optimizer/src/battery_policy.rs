//! Planbeleid voor de accu-uitvoermodus.
//!
//! In de zelfconsumptie-modus is de omvormer leidend. De HEMS houdt zich er
//! grotendeels buiten en zet de accu per kwartier op `self_consumption`
//! (lokale CT-loop) of `setpoint` (gepland laadvermogen voor netlaad-blokken).

use hems_core::domain::{OptimizationInput, Plan, StrategyName};

/// Prijs waarbij ontladen net niet rendabel is.
///
/// De referentie is de goedkoopste laadprijs in het plan; zonder laadplan de
/// ingestelde maximale laadprijs. Daarna komen round-tripverlies en
/// degradatie erbij.
pub fn battery_break_even(data: &OptimizationInput, plan: &Plan) -> f64 {
    let planned: Vec<f64> = plan
        .slots
        .iter()
        .filter(|slot| slot.battery_charge_w > 1.0)
        .map(|slot| slot.price_import_eur_kwh)
        .collect();
    let configured = data.params.battery_max_charge_price_eur_kwh.max(0.0);
    let charge_price = if !planned.is_empty() {
        let mut min_price = planned.into_iter().fold(f64::INFINITY, f64::min);
        if configured > 0.0 {
            min_price = min_price.min(configured);
        }
        min_price
    } else {
        configured
    };
    let battery = data.battery.as_ref();
    let mut efficiency = battery.map(|b| b.efficiency).unwrap_or(1.0);
    efficiency = efficiency.clamp(0.05, 1.0);
    let charge_eff = battery
        .map(|b| b.charge_efficiency.unwrap_or(efficiency.sqrt()))
        .unwrap_or(1.0);
    let discharge_eff = battery
        .map(|b| b.discharge_efficiency.unwrap_or(efficiency.sqrt()))
        .unwrap_or(1.0);
    let roundtrip = (charge_eff * discharge_eff).clamp(0.05, 1.0);
    let degradation = data.params.battery_degradation_eur_kwh.max(0.0);
    charge_price / roundtrip + degradation
}

/// Vul `battery_mode` en `battery_reason` per planslot.
///
/// Alleen in de zelfconsumptie-modus. Zelfconsumptie betekent per definitie
/// dat de omvormer het zelf regelt en de HEMS alleen bijlaadt.
pub fn annotate_battery_modes(plan: &mut Plan, data: &OptimizationInput) {
    if data.params.strategy != StrategyName::SelfConsumption {
        return;
    }
    if data.battery.is_none() || !data.params.battery_enabled {
        return;
    }
    let has_target = data.params.battery_target_kwh > 0.0;
    for slot in &mut plan.slots {
        if has_target && slot.battery_charge_w > 1.0 {
            slot.battery_mode = "setpoint".to_string();
            slot.battery_reason = "laadplan".to_string();
        } else {
            slot.battery_mode = "self_consumption".to_string();
            slot.battery_reason = if has_target {
                "lokaal eigen verbruik".to_string()
            } else {
                "zon dekt de vraag".to_string()
            };
        }
    }
}