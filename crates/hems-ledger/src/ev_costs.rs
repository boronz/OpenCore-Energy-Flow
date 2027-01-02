//! EV-laadsessies, integrale kostprijs en ERE-verrekening.
//!
//! Rust-port van `hems/core/ledger/ev.py`. Per sessie worden de werkelijke
//! energiekosten (net, zon tegen marginale kostprijs en accu tegen de
//! gemiddelde inkoopprijs van de accu-inhoud, gedeeld door het laad- en
//! ontlaadrendement), vaste kosten en de laadvergoeding berekend. De uitkomst
//! wordt in de sessie opgeslagen; een vergoeding boven nul komt daarnaast als
//! `CompensationCredit` in het grootboek.

use crate::compensation::average_rate;
use crate::store::LedgerStore;
use chrono::{DateTime, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    round_to, Capability, CompensationCredit, EvCostBreakdown, EvSession, SessionStatus,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub struct EvCostService<'a> {
    store: &'a LedgerStore,
    config: &'a HemsConfig,
}

impl<'a> EvCostService<'a> {
    pub fn new(store: &'a LedgerStore, config: &'a HemsConfig) -> Self {
        Self { store, config }
    }

    fn has_mid_meter(&self, asset_id: &str, session: &EvSession) -> bool {
        if session.meter_source.to_lowercase().contains("mid") {
            return true;
        }
        let Some(asset) = self.config.asset(asset_id) else {
            return false;
        };
        if asset
            .capabilities
            .iter()
            .any(|capability| matches!(capability, Capability::MidMeter))
        {
            return true;
        }
        // Oudere RAEDIAN-sessies hebben nog meter_source "raedian_meter";
        // het 0x801E-register is MID zodra de adapteroptie aan staat.
        let Some(adapter) = self
            .config
            .adapters
            .iter()
            .find(|adapter| adapter.id == asset.adapter)
        else {
            return false;
        };
        if adapter.adapter_type == "raedian" {
            let value = match adapter.options.get("mid_meter") {
                None => "true".to_string(),
                Some(Value::String(text)) => text.clone(),
                Some(Value::Bool(flag)) => flag.to_string(),
                Some(Value::Number(number)) => number.to_string(),
                Some(other) => other.to_string(),
            };
            let value = value.trim().to_lowercase();
            return !matches!(value.as_str(), "false" | "0" | "no" | "off");
        }
        false
    }

    /// Herbereken de kostprijs, vergoeding en netto-uitkomst van een sessie.
    pub fn finalize_session(&self, session_id: &str) -> anyhow::Result<Option<EvSession>> {
        let Some(mut session) = self.store.get_ev_session(session_id)? else {
            return Ok(None);
        };
        let end = session.ended_at.unwrap_or_else(Utc::now);
        let allocations = self.store.allocations_between(
            session.started_at,
            end,
            Some(&session.asset_id),
        )?;
        let alloc_energy: f64 = allocations
            .iter()
            .map(|row| map_f64(row, "total_kwh"))
            .sum();
        let mut energy = session.energy_kwh;
        if energy <= 0.0 {
            energy = alloc_energy;
        }
        let mut grid_kwh: f64 = allocations.iter().map(|row| map_f64(row, "grid_kwh")).sum();
        let mut solar_kwh: f64 = allocations.iter().map(|row| map_f64(row, "solar_kwh")).sum();
        let mut battery_kwh: f64 = allocations
            .iter()
            .map(|row| map_f64(row, "battery_kwh"))
            .sum();
        if alloc_energy > 0.0 && energy > 0.0 {
            let scale = energy / alloc_energy;
            grid_kwh *= scale;
            solar_kwh *= scale;
            battery_kwh *= scale;
        } else if energy > 0.0 {
            grid_kwh = energy;
        }

        let scale = if alloc_energy != 0.0 && energy > 0.0 {
            energy / alloc_energy
        } else {
            0.0
        };
        // De accu-inkoopprijs in het grootboek is de prijs per kWh
        // accu-inhoud (DC, vóór omzettingsverliezen). Om de kosten van een
        // kWh die daadwerkelijk aan de auto wordt geleverd te bepalen, delen
        // we door het laad- en ontlaadrendement. Zo wordt een goedkope
        // nachtelijke laadsessie niet te optimistisch gewaardeerd.
        let legacy_round_trip = self.config.battery.efficiency.clamp(0.05, 1.0);
        let legacy_side = legacy_round_trip.sqrt();
        let charge_efficiency = self
            .config
            .battery
            .charge_efficiency
            .unwrap_or(legacy_side)
            .clamp(0.05, 1.0);
        let discharge_efficiency = self
            .config
            .battery
            .discharge_efficiency
            .unwrap_or(legacy_side)
            .clamp(0.05, 1.0);
        let round_trip_efficiency =
            (charge_efficiency * discharge_efficiency).clamp(0.05, 1.0);
        let mut battery_cost_unscaled = 0.0;
        let mut battery_priced_kwh_unscaled = 0.0;
        let mut battery_purchase_weighted_unscaled = 0.0;
        let mut energy_cost = 0.0;
        if !allocations.is_empty() && alloc_energy > 0.0 {
            // Fiscaal is alleen de werkelijke integrale kostprijs bruikbaar:
            // netstroom tegen de actuele prijs, accu-energie tegen de
            // gemiddelde inkoopprijs gedeeld door het laad-/ontlaadrendement
            // en zon tegen de ingestelde marginale kostprijs. Intervallen van
            // vóór de inkoopprijsregistratie vallen terug op de actuele
            // importprijs (conservatief).
            let purchases = self
                .store
                .interval_purchases_between(session.started_at, end)?;
            let pv_cost = self.config.ledger.pv_marginal_cost_eur_kwh.max(0.0);
            let mut purchase_cost = 0.0;
            for row in &allocations {
                let interval_start = map_str(row, "interval_start");
                let Some((import_price, battery_purchase)) = purchases.get(&interval_start) else {
                    purchase_cost += map_f64(row, "cost_eur");
                    continue;
                };
                let row_battery_kwh = map_f64(row, "battery_kwh");
                let row_battery_purchase = row_battery_kwh * battery_purchase;
                battery_priced_kwh_unscaled += row_battery_kwh;
                battery_purchase_weighted_unscaled += row_battery_purchase;
                battery_cost_unscaled += row_battery_purchase / round_trip_efficiency;
                purchase_cost += map_f64(row, "grid_kwh") * import_price;
                purchase_cost += row_battery_purchase / round_trip_efficiency;
                purchase_cost += map_f64(row, "solar_kwh") * pv_cost;
            }
            energy_cost = purchase_cost * scale;
        }
        if energy_cost <= 0.0 && energy > 0.0 {
            energy_cost = energy * self.average_price(session.started_at, end)?;
        }
        let battery_priced_kwh = battery_priced_kwh_unscaled * scale;
        let battery_cost = battery_cost_unscaled * scale;
        let battery_purchase_average = if battery_priced_kwh_unscaled > 0.0 {
            battery_purchase_weighted_unscaled / battery_priced_kwh_unscaled
        } else {
            0.0
        };

        let fixed_cost = energy * self.config.ledger.fixed_cost_per_kwh;
        let total = energy_cost + fixed_cost;
        let compensation = &self.config.compensation;
        let has_mid = self.has_mid_meter(&session.asset_id, &session);
        let compensation_allowed =
            compensation.enabled && (has_mid || !compensation.require_mid_meter);
        let mut compensation_rate = 0.0;
        let mut compensation_detail = Map::new();
        compensation_detail.insert("mode".to_string(), json!(compensation.mode));
        compensation_detail.insert(
            "fixed_rate_eur_kwh".to_string(),
            json!(compensation.rate_eur_kwh),
        );
        compensation_detail.insert(
            "surcharge_eur_kwh".to_string(),
            json!(compensation.dynamic_surcharge_eur_kwh),
        );
        compensation_detail.insert(
            "surcharge_pct".to_string(),
            json!(compensation.dynamic_surcharge_pct),
        );
        compensation_detail.insert(
            "backup_rate_eur_kwh".to_string(),
            json!(compensation.backup_rate_eur_kwh),
        );
        if compensation_allowed {
            if compensation.mode == "fixed" {
                compensation_rate = compensation.rate_eur_kwh.max(0.0);
            } else {
                let price_slots = self.store.price_series(session.started_at, end)?.slots;
                let average = average_rate(
                    &price_slots,
                    &compensation.mode,
                    compensation.rate_eur_kwh,
                    compensation.dynamic_surcharge_eur_kwh,
                    compensation.dynamic_surcharge_pct,
                    compensation.backup_rate_eur_kwh,
                    &compensation.dynamic_interval,
                );
                compensation_rate = average.unwrap_or_else(|| compensation.backup_rate_eur_kwh.max(0.0));
            }
        }
        compensation_detail.insert(
            "rate_eur_kwh".to_string(),
            json!(round_to(compensation_rate, 6)),
        );
        let compensation_amount = round_to(energy * compensation_rate, 6);
        let net = (total - compensation_amount).max(0.0);
        let profit = compensation_amount - total;
        let effective = if energy > 0.0 { total / energy } else { 0.0 };
        let mut detail = Map::new();
        detail.insert("mid_meter".to_string(), json!(if has_mid { 1.0 } else { 0.0 }));
        detail.insert("allocated_kwh".to_string(), json!(round_to(alloc_energy, 6)));
        detail.insert(
            "fixed_cost_per_kwh".to_string(),
            json!(self.config.ledger.fixed_cost_per_kwh),
        );
        detail.insert(
            "compensation".to_string(),
            Value::Object(compensation_detail),
        );
        detail.insert(
            "battery".to_string(),
            json!({
                "kwh": round_to(battery_priced_kwh, 6),
                "allocated_kwh": round_to(battery_kwh, 6),
                "purchase_eur_kwh": round_to(battery_purchase_average, 6),
                "energy_cost_eur": round_to(battery_cost, 6),
                "charge_efficiency": round_to(charge_efficiency, 4),
                "discharge_efficiency": round_to(discharge_efficiency, 4),
                "round_trip_efficiency": round_to(round_trip_efficiency, 4),
            }),
        );
        let breakdown = EvCostBreakdown {
            energy_kwh: round_to(energy, 6),
            grid_kwh: round_to(grid_kwh, 6),
            solar_kwh: round_to(solar_kwh, 6),
            battery_kwh: round_to(battery_kwh, 6),
            energy_cost_eur: round_to(energy_cost, 6),
            fixed_cost_eur: round_to(fixed_cost, 6),
            total_eur: round_to(total, 6),
            compensation_eur: round_to(compensation_amount, 6),
            net_eur: round_to(net, 6),
            profit_eur: round_to(profit, 6),
            effective_price_eur_kwh: round_to(effective, 6),
            detail,
        };
        session.cost = breakdown;
        session.compensation_eur = compensation_amount;
        if session.status == SessionStatus::Active && session.ended_at.is_some() {
            session.status = SessionStatus::Completed;
        }
        if !has_mid && compensation.enabled && compensation.require_mid_meter {
            let note = "Geen MID-meter vastgesteld; laadvergoeding niet toegekend.";
            if !session.notes.contains(note) {
                session.notes = if session.notes.is_empty() {
                    note.to_string()
                } else {
                    format!("{} {note}", session.notes)
                };
            }
        }
        self.store.upsert_ev_session(&session)?;
        if compensation_amount > 0.0 {
            self.store.save_compensation_credit(&CompensationCredit {
                credit_id: format!("comp-{session_id}"),
                session_id: session_id.to_string(),
                energy_kwh: round_to(energy, 6),
                amount_eur: compensation_amount,
                status: "registered".to_string(),
                created_at: Utc::now(),
            })?;
        }
        Ok(Some(session))
    }

    fn average_price(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> anyhow::Result<f64> {
        let prices = self.store.price_series(start, end)?;
        if prices.slots.is_empty() {
            return Ok(self.config.tariffs.fixed_import_eur_kwh);
        }
        let total_hours: f64 = prices.slots.iter().map(|slot| slot.duration_h()).sum();
        if total_hours == 0.0 {
            return Ok(0.0);
        }
        let weighted: f64 = prices
            .slots
            .iter()
            .map(|slot| slot.import_eur_kwh * slot.duration_h())
            .sum();
        Ok(weighted / total_hours)
    }

}

fn map_f64(row: &Map<String, Value>, key: &str) -> f64 {
    row.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn map_str(row: &Map<String, Value>, key: &str) -> String {
    row.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}
