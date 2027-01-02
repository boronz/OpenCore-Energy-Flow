//! Planbeleid voor de accu-uitvoermodus.
//!
//! In de zelfconsumptie-modus is de omvormer leidend. De HEMS houdt zich er
//! grotendeels buiten en zet de accu per kwartier op `self_consumption`
//! (lokale CT-loop) of `setpoint` (gepland laadvermogen voor netlaad-blokken).
//! In de kostenoptimalisatie wordt de CT-loop gebruikt voor slots waarin de
//! kostenoptimale oplossing lokaal in balans is (eigen verbruik zonder
//! netimport, export, curtailment of EV/warmtepomp-last).

use hems_core::domain::{OptimizationInput, Plan, PlanReason, StrategyName};

/// Tolerantie waarbinnen import/export als "lokaal in balans" geldt.
const CT_BALANCE_TOL_W: f64 = 5.0;
/// Vanaf dit vermogen is er echt batterij-actie of een aparte last.
const BATTERY_ACTION_EPS_W: f64 = 1.0;
/// Drempel waaronder de runtime geen setpoint verstuurt (zelfde als runtime).
const SETPOINT_SEND_MIN_W: f64 = 5.0;

/// Mag de omvormer de accu via zijn lokale CT-loop laten regelen?
///
/// Een CT-loop ziet alleen de netmeter en kan daardoor niet uitsluiten dat de
/// accu een ladende EV voedt. Zodra een taak zegt dat de accu de auto niet mag
/// ondersteunen en de EV **daadwerkelijk laadt**, is de CT-loop dus niet
/// toegestaan. Staat de auto alleen aangesloten (of laadt hij niet), dan mag de
/// CT-loop wel het huis voeden; de runtime schakelt de CT-loop direct uit
/// zodra de EV-laadstroom zichtbaar wordt.
pub fn ct_loop_allowed(data: &OptimizationInput) -> bool {
    if data.params.ev_allow_battery_support {
        return true;
    }
    !data
        .ev
        .as_ref()
        .map(|ev| ev.connected && ev.mode != "off" && (ev.charging || ev.power_w > 100.0))
        .unwrap_or(false)
}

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
/// * Zelfconsumptie: de omvormer regelt het eigen verbruik (CT-loop), behalve
///   in geplande laadblokken (setpoint). Laadt de EV echt, dan is de CT-loop
///   door een EV-taak niet toegestaan en worden niet-laadslots op `hold` gezet;
///   de CT-voorspelling maakt daar later een huis-only setpoint van waar nodig.
/// * Kostenoptimalisatie: alleen wanneer `battery_local_ct` aan staat. Slots
///   die lokaal in balans zijn (geen netimport/export, geen curtailment, geen
///   EV- of warmtepompvermogen) mogen de CT-loop gebruiken. Netladen,
///   batterij-export, gedeeltelijke ontlading en EV/HP-slots blijven setpoint.
///   Slots waarin de accu bewust stil moet blijven krijgen `hold`, zodat de
///   runtime een eerder vrijgegeven CT-loop actief uitschakelt.
pub fn annotate_battery_modes(plan: &mut Plan, data: &OptimizationInput) {
    if data.battery.is_none() || !data.params.battery_enabled {
        return;
    }
    let params = &data.params;
    let ct_allowed = ct_loop_allowed(data);
    match params.strategy {
        StrategyName::SelfConsumption => {
            let has_target = params.battery_target_kwh > 0.0;
            for slot in &mut plan.slots {
                let charge = slot.battery_charge_w > BATTERY_ACTION_EPS_W;
                if charge && (has_target || !ct_allowed) {
                    slot.battery_mode = "setpoint".to_string();
                    slot.battery_reason = if has_target {
                        "laadplan".to_string()
                    } else {
                        "laden".to_string()
                    };
                } else if ct_allowed {
                    slot.battery_mode = "self_consumption".to_string();
                    slot.battery_reason = if has_target {
                        "lokaal eigen verbruik".to_string()
                    } else {
                        "zon dekt de vraag".to_string()
                    };
                } else {
                    // Geen CT toegestaan (EV-taak). De voorspelling vult deze
                    // slots straks met huis-only ontlading en zet ze dan op
                    // setpoint, of laat ze op hold.
                    slot.battery_mode = "hold".to_string();
                    slot.battery_reason = "geen CT tijdens EV-laden".to_string();
                }
            }
        }
        StrategyName::CostMinimization => {
            if !params.battery_local_ct {
                return;
            }
            for slot in &mut plan.slots {
                let charge = slot.battery_charge_w > BATTERY_ACTION_EPS_W;
                let discharge = slot.battery_discharge_w > BATTERY_ACTION_EPS_W;
                let grid_charge = matches!(slot.reason, PlanReason::GridCharge)
                    || (charge && slot.grid_import_w > BATTERY_ACTION_EPS_W);
                let battery_export = discharge && slot.grid_export_w > BATTERY_ACTION_EPS_W;
                let special = slot.curtail_w > CT_BALANCE_TOL_W
                    || slot.ev_power_w > CT_BALANCE_TOL_W
                    || slot.hp_power_w > CT_BALANCE_TOL_W;
                let balanced = slot.grid_import_w <= CT_BALANCE_TOL_W
                    && slot.grid_export_w <= CT_BALANCE_TOL_W;
                if ct_allowed && !special && balanced {
                    // De kostenoptimale oplossing is hier lokaal in balans:
                    // de accu dekt het eigen verbruik of laadt PV-overschot.
                    slot.battery_mode = "self_consumption".to_string();
                    slot.battery_reason = "lokaal eigen verbruik".to_string();
                } else if charge || discharge {
                    slot.battery_mode = "setpoint".to_string();
                    slot.battery_reason = if grid_charge {
                        "netladen".to_string()
                    } else if battery_export {
                        "batterij-export".to_string()
                    } else {
                        "accu-setpoint".to_string()
                    };
                } else {
                    slot.battery_mode = "hold".to_string();
                    slot.battery_reason = "accu hold (plan)".to_string();
                }
            }
        }
        StrategyName::Off => {}
    }
}

fn round6(value: f64) -> f64 {
    let rounded = hems_core::domain::round_to(value, 6);
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn fuse_limits(data: &OptimizationInput) -> (f64, f64) {
    let params = &data.params;
    let phases = params.grid_phases.max(1) as f64;
    let voltage = params.grid_voltage_v.max(1.0);
    let fuse_a = (params.grid_fuse_a - params.grid_safety_margin_a).max(0.0);
    let fuse_w = fuse_a * phases * voltage;
    let mut max_import = fuse_w;
    if let Some(value) = params.max_grid_import_w {
        max_import = max_import.min(value.max(0.0));
    }
    let mut max_export = fuse_w;
    if let Some(value) = params.max_grid_export_w {
        max_export = max_export.min(value.max(0.0));
    }
    (max_import, max_export)
}

/// Voorspel het werkelijke CT-gedrag in de zelfconsumptie-strategie.
///
/// De optimizer zet in zelfconsumptie de setpoint-ontlading op nul, omdat de
/// omvormer het eigen verbruik lokaal regelt. Daardoor zou de SOC in het plan
/// vlak blijven terwijl de CT-loop in werkelijkheid ontlaadt voor de woning.
/// Deze voorspelling simuleert de CT-loop per kwartier (PV eerst naar de
/// lasten, overschot naar de accu, tekort uit de accu tot de reservevloer) en
/// werkt de batterijstromen, netstromen, SOC en kosten van de CT-slots bij.
///
/// Geplande laadblokken (`battery_mode == "setpoint"`) houden hun waarden en
/// worden alleen sequentieel in de SOC-berekening meegenomen. Laadt de EV
/// echt en verbiedt een taak accu-ondersteuning, dan mag de accu alleen het
/// huis voeden; de EV wordt dan uit PV en net gedekt en de slots krijgen een
/// huis-only setpoint of hold.
pub fn apply_self_consumption_forecast(plan: &mut Plan, data: &OptimizationInput) {
    if data.params.strategy != StrategyName::SelfConsumption {
        return;
    }
    let Some(battery) = data.battery.as_ref() else {
        return;
    };
    if !data.params.battery_enabled || !battery.online {
        return;
    }
    let ct_allowed = ct_loop_allowed(data);
    let simulate = |slot: &hems_core::domain::PlanSlot| -> bool {
        if ct_allowed {
            slot.battery_mode == "self_consumption"
        } else {
            slot.battery_mode == "hold"
        }
    };
    if !plan.slots.iter().any(simulate) {
        return;
    }
    let params = &data.params;
    let capacity = battery.capacity_kwh.max(0.1);
    let efficiency = battery.efficiency.clamp(0.05, 1.0);
    let round_trip_eta = efficiency.sqrt();
    let eta_charge = battery
        .charge_efficiency
        .unwrap_or(round_trip_eta)
        .clamp(0.05, 1.0);
    let eta_discharge = battery
        .discharge_efficiency
        .unwrap_or(round_trip_eta)
        .clamp(0.05, 1.0);
    let max_charge = battery.max_charge_w.max(0.0);
    let max_discharge = battery.max_discharge_w.max(0.0);
    let min_pct = params.battery_min_soc_pct.clamp(0.0, 100.0);
    let max_pct = params.battery_max_soc_pct.clamp(min_pct, 100.0);
    let reserve_pct = params
        .battery_reserve_soc_pct
        .clamp(min_pct, max_pct);
    let start_pct = battery.soc_pct.clamp(min_pct, max_pct);
    let soc_min_kwh = min_pct / 100.0 * capacity;
    let soc_max_kwh = max_pct / 100.0 * capacity;
    let mut soc_kwh = start_pct / 100.0 * capacity;
    let reserve_until_pct = params.battery_reserve_until_pct.clamp(0.0, 100.0);
    let (max_import, max_export) = fuse_limits(data);
    let export_penalty = params.self_consumption_weight_eur_kwh.max(0.02);
    let degradation = params.battery_degradation_eur_kwh.max(0.0);

    for (index, slot) in plan.slots.iter_mut().enumerate() {
        let dt_h = data.slots[index].duration_h;
        if dt_h <= 0.0 {
            continue;
        }
        if !simulate(slot) {
            // Gepland laadblok: behoud de stromen, volg de SOC wel
            // sequentieel vanuit de voorspelde CT-stand.
            let charge = slot.battery_charge_w.max(0.0);
            let discharge = slot.battery_discharge_w.max(0.0);
            soc_kwh += eta_charge * charge * dt_h / 1000.0
                - discharge * dt_h / 1000.0 / eta_discharge;
            soc_kwh = soc_kwh.clamp(soc_min_kwh, soc_max_kwh);
            slot.soc_pct = Some(round6(soc_kwh / capacity * 100.0));
            continue;
        }

        let pv = data.pv_w.get(index).copied().unwrap_or(0.0).max(0.0);
        let curtail_orig = slot.curtail_w.max(0.0).min(pv);
        let available_pv = (pv - curtail_orig).max(0.0);
        let house_load = slot.baseload_w.max(0.0) + slot.hp_power_w.max(0.0);
        let ev_load = slot.ev_power_w.max(0.0);
        let total_load = house_load + ev_load;
        let surplus = (available_pv - total_load).max(0.0);
        let deficit = (total_load - available_pv).max(0.0);

        let mut floor_pct = reserve_pct;
        if reserve_until_pct > 0.0 {
            if let Some(until) = params.battery_reserve_until {
                if data.slots[index].start < until {
                    floor_pct = floor_pct.max(reserve_until_pct.min(start_pct));
                }
            }
        }
        let floor_pct = floor_pct.clamp(min_pct, max_pct);
        let floor_kwh = floor_pct / 100.0 * capacity;

        let mut charge = 0.0;
        let mut surplus_left = surplus;
        if surplus > 1e-9 && max_charge > 0.0 && soc_kwh < soc_max_kwh - 1e-9 {
            let room_kwh = (soc_max_kwh - soc_kwh).max(0.0);
            let max_by_room = room_kwh / (eta_charge * dt_h / 1000.0);
            charge = surplus.min(max_charge).min(max_by_room).max(0.0);
            surplus_left = (surplus - charge).max(0.0);
        }

        let mut discharge = 0.0;
        if deficit > 1e-9 && max_discharge > 0.0 && soc_kwh > floor_kwh + 1e-9 {
            let deliverable_kwh = (soc_kwh - floor_kwh).max(0.0) * eta_discharge;
            let max_by_energy = deliverable_kwh / (dt_h / 1000.0);
            // Zonder CT-toestemming mag de accu alleen het huis (exclusief EV)
            // voeden; de EV wordt dan uit PV en net gedekt.
            let target_deficit = if ct_allowed {
                deficit
            } else {
                deficit.min(house_load)
            };
            discharge = target_deficit
                .min(max_discharge)
                .min(max_by_energy)
                .max(0.0);
        }
        let remaining_deficit = (deficit - discharge).max(0.0);
        let grid_import = remaining_deficit.min(max_import);

        let mut export = 0.0;
        let mut curtail = curtail_orig;
        if surplus_left > 1e-9 {
            let export_price = data
                .prices
                .get(index)
                .map(|price| price.export_eur_kwh)
                .unwrap_or(0.0);
            let effective_price = export_price - export_penalty;
            if !params.allow_export
                || (params.allow_curtailment && effective_price <= 0.0)
            {
                curtail += surplus_left;
            } else {
                export = surplus_left.min(max_export).max(0.0);
                let excess = (surplus_left - export).max(0.0);
                if excess > 1e-9 {
                    if params.allow_curtailment {
                        curtail += excess;
                    } else {
                        // Geen curtailment toegestaan: de rest kan niet worden
                        // opgenomen. Houd de export binnen de aansluitgrens.
                        export = surplus_left;
                    }
                }
            }
        }

        soc_kwh += eta_charge * charge * dt_h / 1000.0
            - discharge * dt_h / 1000.0 / eta_discharge;
        soc_kwh = soc_kwh.clamp(soc_min_kwh, soc_max_kwh);
        let soc_end_pct = soc_kwh / capacity * 100.0;
        let cost_eur = round6(
            dt_h * (grid_import / 1000.0 * slot.price_import_eur_kwh
                - export / 1000.0 * slot.price_export_eur_kwh
                + degradation * discharge / 1000.0),
        );

        slot.battery_charge_w = round6(charge);
        slot.battery_discharge_w = round6(discharge);
        slot.grid_import_w = round6(grid_import);
        slot.grid_export_w = round6(export);
        slot.curtail_w = round6(curtail);
        slot.soc_pct = Some(round6(soc_end_pct));
        slot.cost_eur = cost_eur;
        slot.reason = if deficit > 1e-6
            && discharge <= 1e-6
            && soc_end_pct <= reserve_pct + 0.05
        {
            PlanReason::Reserve
        } else {
            PlanReason::SelfConsumption
        };

        if !ct_allowed {
            let net = charge - discharge;
            if net.abs() >= SETPOINT_SEND_MIN_W {
                slot.battery_mode = "setpoint".to_string();
                slot.battery_reason = if net >= 0.0 {
                    "laden voor eigen verbruik".to_string()
                } else {
                    "eigen verbruik (huis)".to_string()
                };
            } else {
                slot.battery_mode = "hold".to_string();
                slot.battery_reason = "geen CT tijdens EV-laden".to_string();
            }
        }
    }
    plan.objective_eur = plan.planned_cost_eur();
}
