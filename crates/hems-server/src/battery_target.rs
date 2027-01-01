//! Dynamische accu-doelstelling en LFP-kalibratie voor de planner.
//!
//! Rust-port van de doel- en kalibratielogica in `hems/runtime/engine.py`
//! (`_calibration_active`, `_calibration_weekday`, `_check_calibration_complete`,
//! `_apply_calibration_target`, `_apply_dynamic_target`, `_historical_heat_pump_w`
//! en `_warn_target_shortfall`). De controller is puur: hij rekent op de
//! `OptimizationInput` en de opgeslagen meetreeksen en schrijft alleen de
//! kalibratie-administratie (`calibration_last`) naar de instellingen.

use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use hems_core::config::HemsConfig;
use hems_core::domain::{
    round_to, HouseState, OptimizationInput, Plan, PlanSlot, StrategyName, TimeSlot,
};
use hems_core::timeutil::parse_datetime;
use hems_ledger::LedgerStore;
use serde_json::{json, Value};
use std::collections::HashMap;

const CALIBRATION_REASON: &str = "LFP-kalibratie: laden naar 100 % voor top-balancing, daarna ontladen tot het normale max. SoC.";
const TARGET_SHORTFALL_REASON: &str =
    "Doel verlaagd: onvoldoende laadtijd of goedkope/toegestane laadcapaciteit vóór het venster.";
const MILP_REQUIRED_REASON: &str = "Harde doelstelling vereist de MILP-optimizer.";

#[derive(Debug, Default)]
pub struct BatteryTargetController {
    info: Option<Value>,
    calibration_hold_since: Option<DateTime<Utc>>,
    calib_weekday_cache: Option<(String, i64)>,
}

#[derive(Debug, Default, Clone)]
struct WindowMetrics {
    baseload_kwh: f64,
    pv_kwh: f64,
    heat_pump_kwh: f64,
    ev_kwh: f64,
    net_kwh: f64,
}

struct BestWindow {
    start: usize,
    end: usize,
    score: f64,
    requested_kwh: f64,
    target_kwh: f64,
    available_kwh: f64,
    metrics: WindowMetrics,
}

impl BatteryTargetController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Port van `run_optimizer`: controleer eerst de kalibratie-afronding, kies
    /// daarna een kalibratie- of dynamisch doel en pas de planner-parameters aan.
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &mut self,
        config: &HemsConfig,
        store: Option<&LedgerStore>,
        house: &HouseState,
        data: &mut OptimizationInput,
        now: DateTime<Utc>,
        tz: Tz,
    ) {
        self.check_calibration_complete(config, store, house, now);
        self.apply_calibration_target(config, store, data, now, tz);
        self.apply_dynamic_target(config, store, house, data, now, tz);
    }

    /// Doelinfo voor `/api/status`, zolang het doel nog niet verlopen is. Net
    /// als Python wordt info zonder geldige `end` (zoals de MELDING dat de
    /// MILP ontbreekt) niet in de status getoond.
    pub fn info_for_status(&self, now: DateTime<Utc>) -> Option<Value> {
        let info = self.info.as_ref()?;
        let end = info
            .get("end")
            .and_then(Value::as_str)
            .and_then(|raw| parse_datetime(raw).ok())?;
        if end > now {
            Some(info.clone())
        } else {
            None
        }
    }

    #[cfg(test)]
    fn info(&self) -> Option<&Value> {
        self.info.as_ref()
    }

    // -- kalibratie ---------------------------------------------------------

    fn calibration_last(store: Option<&LedgerStore>) -> Option<DateTime<Utc>> {
        let raw = store?.get_setting("calibration_last").ok().flatten()?;
        parse_datetime(&raw).ok()
    }

    fn calibration_weekday(
        &mut self,
        config: &HemsConfig,
        store: Option<&LedgerStore>,
        now: DateTime<Utc>,
    ) -> i64 {
        let configured = config.battery.calibration_day;
        if (0..=6).contains(&configured) {
            return configured;
        }
        let today = now.date_naive().to_string();
        if let Some((cached_day, weekday)) = &self.calib_weekday_cache {
            if *cached_day == today {
                return *weekday;
            }
        }
        let mut totals: [Vec<f64>; 7] = Default::default();
        if let Some(store) = store {
            if let Ok(series) = store.price_series(now - Duration::days(28), now) {
                for slot in &series.slots {
                    let day = slot.start.weekday().num_days_from_monday() as usize;
                    totals[day].push(slot.import_eur_kwh);
                }
            }
        }
        let mut weekday = 6i64;
        let mut best: Option<f64> = None;
        for (day, values) in totals.iter().enumerate() {
            if values.is_empty() {
                continue;
            }
            let mean = values.iter().sum::<f64>() / values.len() as f64;
            if best.map(|current| mean < current).unwrap_or(true) {
                best = Some(mean);
                weekday = day as i64;
            }
        }
        self.calib_weekday_cache = Some((today, weekday));
        weekday
    }

    /// Port van `_calibration_active`: kalibratie aan, accu aan, sinds de
    /// laatste kalibratie minimaal `calibration_interval_days` verstreken en
    /// vandaag de (geconfigureerde of goedkoopste) weekdag.
    fn calibration_active(
        &mut self,
        config: &HemsConfig,
        store: Option<&LedgerStore>,
        now: DateTime<Utc>,
    ) -> bool {
        if !config.battery.calibration_enabled || !config.battery.enabled {
            return false;
        }
        if let Some(last) = Self::calibration_last(store) {
            if (now.date_naive() - last.date_naive()).num_days()
                < config.battery.calibration_interval_days
            {
                return false;
            }
        }
        let weekday = self.calibration_weekday(config, store, now);
        now.weekday().num_days_from_monday() as i64 == weekday
    }

    /// Port van `_check_calibration_complete`: leg de kalibratiedatum vast
    /// nadat de accu de hold-periode op ≥ 99,5 % heeft volgehouden.
    fn check_calibration_complete(
        &mut self,
        config: &HemsConfig,
        store: Option<&LedgerStore>,
        house: &HouseState,
        now: DateTime<Utc>,
    ) {
        if !self.calibration_active(config, store, now) {
            self.calibration_hold_since = None;
            return;
        }
        let soc = house.battery.as_ref().map(|battery| battery.soc_pct);
        let hold_s = config.battery.calibration_hold_h.max(0.0) * 3600.0;
        if self.calibration_hold_since.is_none() {
            if let Some(soc) = soc {
                if soc >= 99.5 {
                    self.calibration_hold_since = Some(now);
                }
            }
            return;
        }
        let elapsed_s = self
            .calibration_hold_since
            .map(|since| (now - since).num_milliseconds() as f64 / 1000.0)
            .unwrap_or(0.0);
        if elapsed_s >= hold_s {
            if let Some(store) = store {
                let stamp = now.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false);
                if let Err(err) = store.set_setting("calibration_last", &stamp) {
                    tracing::warn!("kalibratiedatum opslaan mislukt: {err}");
                }
            }
            self.calibration_hold_since = None;
            tracing::info!("LFP-kalibratie voltooid op {}", now.date_naive());
            return;
        }
        let normal_max = config.battery.max_soc_pct.clamp(0.0, 100.0);
        if let Some(soc) = soc {
            if soc < (normal_max - 5.0).max(0.0) {
                self.calibration_hold_since = None;
            }
        }
    }

    /// Port van `_apply_calibration_target`: laad op naar 100 %, houd vast
    /// tot de deadline en daarna geldt weer het normale max. SoC.
    fn apply_calibration_target(
        &mut self,
        config: &HemsConfig,
        store: Option<&LedgerStore>,
        data: &mut OptimizationInput,
        now: DateTime<Utc>,
        tz: Tz,
    ) -> bool {
        if !self.calibration_active(config, store, now) {
            return false;
        }
        let Some(battery) = data.battery.as_ref() else {
            return false;
        };
        if !data.params.battery_enabled {
            return false;
        }
        if data.slots.is_empty() {
            return false;
        }
        let capacity = battery.capacity_kwh.max(0.1);
        data.params.battery_max_soc_pct = 100.0;
        let soc_pct = battery.soc_pct;
        let charge_eff = battery.charge_efficiency.unwrap_or(0.95).clamp(0.05, 1.0);
        let need_kwh = ((1.0 - soc_pct / 100.0) * capacity / charge_eff).max(0.0);
        let hold_h = config.battery.calibration_hold_h.max(0.0);
        let per_slot_kwh = (battery.max_charge_w.max(0.0) * 0.25 / 1000.0).max(0.01);
        let n_slots = ((need_kwh / per_slot_kwh).ceil() as usize).max(1);
        let mut ranked: Vec<usize> = (0..data.slots.len()).collect();
        ranked.sort_by(|left, right| {
            data.prices[*left]
                .import_eur_kwh
                .total_cmp(&data.prices[*right].import_eur_kwh)
        });
        let last_end = data.slots.last().map(|slot| slot.end).unwrap_or(now);
        let topup_end = ranked
            .iter()
            .take(n_slots)
            .filter_map(|index| data.slots.get(*index).map(|slot| slot.end))
            .max()
            .unwrap_or(last_end);
        let hold = Duration::milliseconds((hold_h * 3_600_000.0).round() as i64);
        let deadline = (topup_end + hold).min(last_end);
        let mut target_index = data.slots.len();
        let mut target_end = last_end;
        for (index, slot) in data.slots.iter().enumerate() {
            if slot.end >= deadline {
                target_index = index + 1;
                target_end = slot.end;
                break;
            }
        }
        let normal_max_soc = config.battery.max_soc_pct.clamp(0.0, 100.0);
        let mut post_target_grace_slots = 0i64;
        if normal_max_soc < 100.0 - 1e-9 {
            let surplus_kwh = (100.0 - normal_max_soc) / 100.0 * capacity;
            let max_discharge_w = data
                .battery
                .as_ref()
                .map(|item| item.max_discharge_w.max(0.0))
                .unwrap_or(0.0);
            let efficiency = data
                .battery
                .as_ref()
                .map(|item| item.efficiency.clamp(0.05, 1.0))
                .unwrap_or(0.95);
            let eta_discharge = data
                .battery
                .as_ref()
                .and_then(|item| item.discharge_efficiency)
                .map(|value| value.clamp(0.05, 1.0))
                .unwrap_or_else(|| efficiency.sqrt());
            let dt_h = data
                .slots
                .first()
                .map(|slot| slot.duration_h.max(0.01))
                .unwrap_or(0.25);
            if max_discharge_w > 0.0 && surplus_kwh > 0.0 {
                let per_slot_kwh = (max_discharge_w * dt_h / 1000.0 * eta_discharge).max(0.01);
                post_target_grace_slots = ((surplus_kwh / per_slot_kwh).ceil() as i64).max(1);
            }
        }
        data.params.battery_target_kwh = capacity;
        data.params.battery_target_index = Some(target_index as i64);
        data.params.battery_target_hard = true;
        data.params.battery_target_max_price_eur_kwh = 0.0;
        data.params.battery_post_target_max_soc_pct = if post_target_grace_slots > 0 {
            Some(normal_max_soc)
        } else {
            None
        };
        data.params.battery_post_target_grace_slots = post_target_grace_slots;
        self.info = Some(json!({
            "target_kwh": round_to(capacity, 2),
            "requested_kwh": round_to(capacity, 2),
            "target_soc_pct": 100.0,
            "requested_soc_pct": 100.0,
            "index": target_index,
            "start": now.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false),
            "end": target_end.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false),
            "start_label": local_label(now, tz),
            "end_label": local_label(target_end, tz),
            "window_h": 0.0,
            "baseload_kwh": 0.0,
            "heat_pump_kwh": 0.0,
            "ev_kwh": 0.0,
            "pv_kwh": 0.0,
            "net_kwh": 0.0,
            "need_kwh": round_to(capacity, 2),
            "reserve_kwh": 0.0,
            "available_kwh": round_to(capacity, 2),
            "shortfall_kwh": 0.0,
            "feasible": true,
            "score_eur": 0.0,
            "reason": CALIBRATION_REASON,
        }));
        true
    }

    // -- dynamisch doel -----------------------------------------------------

    /// Port van `_apply_dynamic_target`: kies het venster met de meeste
    /// vermeden kosten (prijs × netto afname × haalbaarheidsdekking) en zet een
    /// haalbaar hard SoC-doel.
    fn apply_dynamic_target(
        &mut self,
        config: &HemsConfig,
        store: Option<&LedgerStore>,
        house: &HouseState,
        data: &mut OptimizationInput,
        now: DateTime<Utc>,
        tz: Tz,
    ) {
        let cfg = &config.battery;
        let self_consumption = config.optimizer.strategy == StrategyName::SelfConsumption;
        if self.calibration_active(config, store, now)
            && data.battery.is_some()
            && data.params.battery_enabled
        {
            // Het kalibratiedoel staat al in de parameters en in de info; het
            // dynamische doel mag dat niet wissen of overschrijven.
            return;
        }
        self.info = None;
        if (!cfg.dynamic_target && !self_consumption)
            || data.battery.is_none()
            || !data.params.battery_enabled
        {
            return;
        }
        let Some(battery) = data.battery.as_ref() else {
            return;
        };
        if let Some(temp) = battery.temperature_c {
            if temp <= cfg.temp_charge_block_low_c || temp >= cfg.temp_charge_block_high_c {
                return;
            }
        }
        if !data.params.use_milp {
            self.info = Some(json!({
                "feasible": false,
                "reason": MILP_REQUIRED_REASON,
            }));
            return;
        }
        let count = data.slots.len();
        if count < 2 {
            return;
        }
        let window = ((cfg.target_window_h * 4.0).round() as usize).clamp(1, count);
        let capacity = battery.capacity_kwh.max(0.1);
        let min_soc = data.params.battery_min_soc_pct.max(0.0);
        let max_soc = data.params.battery_max_soc_pct.max(min_soc);
        let reserve_soc = data.params.battery_reserve_soc_pct.clamp(min_soc, max_soc);
        let max_kwh = capacity * max_soc / 100.0;
        let reserve_kwh = capacity * reserve_soc / 100.0;
        let stored_kwh = (battery.soc_pct / 100.0 * capacity).clamp(0.0, max_kwh);
        let max_charge_w = battery.max_charge_w.max(0.0);
        let efficiency = battery.efficiency.clamp(0.05, 1.0);
        let eta_charge = efficiency.sqrt();
        let max_charge_price = data.params.battery_max_charge_price_eur_kwh.max(0.0);
        let grid_charge_allowed =
            data.params.battery_allow_grid_charge && data.params.battery_grid_charge_tax_ack;

        let charge_energy_before = |start_index: usize| -> f64 {
            if start_index == 0 || max_charge_w <= 0.0 {
                return 0.0;
            }
            let mut total = 0.0;
            for index in 0..start_index.min(count) {
                let slot = &data.slots[index];
                let pv_w = data.pv_w.get(index).copied().unwrap_or(0.0).max(0.0);
                let price = data
                    .prices
                    .get(index)
                    .map(|slot| slot.import_eur_kwh)
                    .unwrap_or(0.0);
                let grid_allowed_here = grid_charge_allowed
                    && (max_charge_price <= 0.0 || price <= max_charge_price + 1e-9);
                if grid_allowed_here {
                    total += max_charge_w * eta_charge * slot.duration_h / 1000.0;
                } else if pv_w > 0.0 {
                    total += pv_w * eta_charge * slot.duration_h / 1000.0;
                }
                if total >= (max_kwh - stored_kwh).max(0.0) {
                    break;
                }
            }
            total.max(0.0)
        };

        let mut best: Option<BestWindow> = None;
        if count > window {
            for start_index in 1..=(count - window) {
                let end_index = start_index + window;
                let metrics =
                    window_metrics(config, store, house, data, start_index, end_index, tz);
                if metrics.net_kwh <= 0.0 {
                    continue;
                }
                let requested_kwh = (reserve_kwh
                    + metrics.net_kwh * (1.0 + cfg.target_margin_pct / 100.0))
                    .min(max_kwh);
                if requested_kwh <= reserve_kwh + 0.1 {
                    continue;
                }
                let available_kwh = charge_energy_before(start_index);
                let feasible_kwh = requested_kwh.min(max_kwh).min(stored_kwh + available_kwh);
                if feasible_kwh < reserve_kwh + 0.1 {
                    continue;
                }
                let average_price = (start_index..end_index)
                    .map(|index| {
                        data.prices
                            .get(index)
                            .map(|slot| slot.import_eur_kwh.max(0.0))
                            .unwrap_or(0.0)
                    })
                    .sum::<f64>()
                    / window as f64;
                let avoided_eur = average_price * metrics.net_kwh.max(0.0);
                let coverage = if requested_kwh > 0.0 {
                    feasible_kwh / requested_kwh
                } else {
                    0.0
                };
                let score = avoided_eur * coverage;
                if best
                    .as_ref()
                    .map(|current| score > current.score + 1e-9)
                    .unwrap_or(true)
                {
                    best = Some(BestWindow {
                        start: start_index,
                        end: end_index,
                        score,
                        requested_kwh,
                        target_kwh: feasible_kwh,
                        available_kwh,
                        metrics,
                    });
                }
            }
        }
        let Some(best) = best else {
            return;
        };
        let start = best.start;
        let target_kwh = round_to(best.target_kwh, 4);
        let requested_kwh = round_to(best.requested_kwh, 4);
        data.params.battery_target_kwh = target_kwh;
        data.params.battery_target_index = Some(start as i64);
        data.params.battery_target_hard = true;
        data.params.battery_target_max_price_eur_kwh = 0.0;
        let local_start = local_time(data.slots[start].start, tz);
        let local_end = local_time(data.slots[best.end - 1].end, tz);
        let shortfall = (requested_kwh - target_kwh).max(0.0);
        let shortfall_reason = if shortfall <= 1e-6 {
            ""
        } else {
            TARGET_SHORTFALL_REASON
        };
        self.info = Some(json!({
            "target_kwh": round_to(target_kwh, 2),
            "requested_kwh": round_to(requested_kwh, 2),
            "target_soc_pct": round_to(target_kwh / capacity * 100.0, 1),
            "requested_soc_pct": round_to(requested_kwh / capacity * 100.0, 1),
            "index": start,
            "start": local_iso(local_start),
            "end": local_iso(local_end),
            "start_label": local_label(data.slots[start].start, tz),
            "end_label": local_label(data.slots[best.end - 1].end, tz),
            "window_h": round_to(window as f64 / 4.0, 2),
            "baseload_kwh": round_to(best.metrics.baseload_kwh, 2),
            "heat_pump_kwh": round_to(best.metrics.heat_pump_kwh, 2),
            "ev_kwh": round_to(best.metrics.ev_kwh, 2),
            "pv_kwh": round_to(best.metrics.pv_kwh, 2),
            "net_kwh": round_to(best.metrics.net_kwh, 2),
            "need_kwh": round_to(
                best.metrics.net_kwh * (1.0 + cfg.target_margin_pct / 100.0),
                2
            ),
            "reserve_kwh": round_to(reserve_kwh, 2),
            "available_kwh": round_to(best.available_kwh, 2),
            "shortfall_kwh": round_to(shortfall, 3),
            "feasible": shortfall <= 1e-6,
            "score_eur": round_to(best.score, 4),
            "reason": shortfall_reason,
        }));
    }

    /// Port van `_warn_target_shortfall`: voeg waarschuwingen over een niet
    /// gehaald of niet toegepast doel toe aan het plan.
    pub fn warn_target_shortfall(&self, plan: &mut Plan, data: &OptimizationInput) {
        let Some(info) = self.info.as_ref() else {
            return;
        };
        let reason = info.get("reason").and_then(Value::as_str).unwrap_or("");
        let Some(target_soc) = info.get("target_soc_pct").and_then(Value::as_f64) else {
            let text = if reason.is_empty() {
                "Dynamisch laaddoel niet toegepast."
            } else {
                reason
            };
            push_warning(&mut plan.warnings, text);
            return;
        };
        let Some(battery) = data.battery.as_ref() else {
            return;
        };
        let shortfall = info
            .get("shortfall_kwh")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if shortfall > 0.0 {
            let text = if reason.is_empty() {
                "Doel verlaagd wegens onvoldoende laadcapaciteit."
            } else {
                reason
            };
            push_warning(&mut plan.warnings, text);
        }
        let index = info.get("index").and_then(Value::as_i64).unwrap_or(0);
        let actual = if index > 0 {
            plan.slots
                .get((index - 1) as usize)
                .and_then(|slot: &PlanSlot| slot.soc_pct)
        } else {
            Some(battery.soc_pct)
        };
        if let Some(actual) = actual {
            if actual + (1.0f64).max(target_soc * 0.02) < target_soc {
                let label = info
                    .get("start_label")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let message = format!(
                    "Dynamisch laaddoel niet gehaald: {actual:.0}% om {label} in plaats van {target_soc:.0}%."
                );
                push_warning(&mut plan.warnings, &message);
            }
        }
        if !data.params.use_milp {
            push_warning(
                &mut plan.warnings,
                "Dynamisch laaddoel wordt alleen door de MILP ondersteund.",
            );
        }
    }
}

fn push_warning(warnings: &mut Vec<String>, text: &str) {
    if !warnings.iter().any(|existing| existing == text) {
        warnings.push(text.to_string());
    }
}

fn local_time(moment: DateTime<Utc>, tz: Tz) -> DateTime<Tz> {
    moment.with_timezone(&tz)
}

fn local_iso(moment: DateTime<Tz>) -> String {
    moment.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false)
}

fn local_label(moment: DateTime<Utc>, tz: Tz) -> String {
    let local = moment.with_timezone(&tz);
    format!("{:02}:{:02}", local.hour(), local.minute())
}

/// Port van `window_energy`: energie in een venster van `start..end`.
#[allow(clippy::too_many_arguments)]
fn window_metrics(
    config: &HemsConfig,
    store: Option<&LedgerStore>,
    house: &HouseState,
    data: &OptimizationInput,
    start: usize,
    end: usize,
    tz: Tz,
) -> WindowMetrics {
    let slots: &[TimeSlot] = data
        .slots
        .get(start..end.min(data.slots.len()))
        .unwrap_or(&[]);
    let mut baseload_kwh = 0.0;
    let mut pv_kwh = 0.0;
    for (offset, slot) in slots.iter().enumerate() {
        let index = start + offset;
        let baseload_w = data.baseload_w.get(index).copied().unwrap_or(0.0).max(0.0);
        let pv_w = data.pv_w.get(index).copied().unwrap_or(0.0).max(0.0);
        baseload_kwh += baseload_w * slot.duration_h / 1000.0;
        pv_kwh += pv_w * slot.duration_h / 1000.0;
    }
    let heat_pump_w =
        historical_heat_pump_w(house, store, slots, data.params.heat_pump_enabled, tz);
    let heat_pump_kwh = heat_pump_w
        .iter()
        .zip(slots)
        .map(|(power, slot)| power * slot.duration_h / 1000.0)
        .sum::<f64>();
    let mut ev_kwh = 0.0;
    if config.battery.target_include_ev {
        if let Some(ev) = data.ev.as_ref() {
            if ev.connected {
                if let (Some(needed), Some(departure)) = (ev.energy_needed_kwh, ev.departure) {
                    if needed > 0.0 && !slots.is_empty() {
                        let first = slots[0].start;
                        let last = slots[slots.len() - 1].end;
                        if departure >= first && departure <= last {
                            ev_kwh = needed;
                        }
                    }
                }
            }
        }
    }
    WindowMetrics {
        baseload_kwh,
        pv_kwh,
        heat_pump_kwh,
        ev_kwh,
        net_kwh: baseload_kwh + heat_pump_kwh + ev_kwh - pv_kwh,
    }
}

/// Port van `_historical_heat_pump_w`: gemiddeld warmtepompvermogen per
/// (weekend?, uur, minuut) over de laatste 14 dagen, met de huidige meting als
/// terugval.
fn historical_heat_pump_w(
    house: &HouseState,
    store: Option<&LedgerStore>,
    slots: &[TimeSlot],
    include: bool,
    tz: Tz,
) -> Vec<f64> {
    if !include {
        return vec![0.0; slots.len()];
    }
    let fallback = house
        .thermal
        .as_ref()
        .filter(|thermal| thermal.on)
        .map(|thermal| thermal.power_w)
        .unwrap_or(0.0);
    let Some(store) = store else {
        return vec![fallback; slots.len()];
    };
    let end = Utc::now();
    let rows = store
        .energy_intervals(end - Duration::days(14), end)
        .unwrap_or_default();
    let mut buckets: HashMap<(bool, u32, u32), Vec<f64>> = HashMap::new();
    for row in rows {
        let Some(raw) = row.get("interval_start").and_then(Value::as_str) else {
            continue;
        };
        let Ok(stamp) = parse_datetime(raw) else {
            continue;
        };
        let local = stamp.with_timezone(&tz);
        let kwh = row
            .get("heat_pump_kwh")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if kwh <= 0.0 {
            continue;
        }
        let key = (
            local.weekday().num_days_from_monday() >= 5,
            local.hour(),
            local.minute(),
        );
        buckets.entry(key).or_default().push(kwh * 4.0 * 1000.0);
    }
    let averages: HashMap<(bool, u32, u32), f64> = buckets
        .into_iter()
        .filter(|(_, values)| !values.is_empty())
        .map(|(key, values)| {
            let mean = values.iter().sum::<f64>() / values.len() as f64;
            (key, mean)
        })
        .collect();
    slots
        .iter()
        .map(|slot| {
            let local = slot.start.with_timezone(&tz);
            let key = (
                local.weekday().num_days_from_monday() >= 5,
                local.hour(),
                local.minute(),
            );
            averages.get(&key).copied().unwrap_or(fallback)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use hems_core::domain::{
        BatteryState, EvState, OptimizationParams, PriceSlot, PriceSource, StrategyName,
    };
    use hems_ledger::Database;
    use std::sync::Arc;

    fn tz() -> Tz {
        "Europe/Amsterdam".parse().unwrap()
    }

    fn mem_store() -> LedgerStore {
        LedgerStore::new(Arc::new(Database::open("sqlite:///:memory:").unwrap()))
    }

    fn config() -> HemsConfig {
        let mut config = HemsConfig::default();
        config.site.timezone = "Europe/Amsterdam".to_string();
        config.optimizer.strategy = StrategyName::CostMinimization;
        config.optimizer.use_milp = true;
        config.battery.enabled = true;
        config.battery.capacity_kwh = 10.0;
        config.battery.max_charge_w = 5000.0;
        config.battery.max_discharge_w = 5000.0;
        config.battery.min_soc_pct = 5.0;
        config.battery.max_soc_pct = 100.0;
        config.battery.reserve_soc_pct = 10.0;
        config.battery.efficiency = 0.95;
        config.battery.allow_grid_charge = true;
        config.battery.grid_charge_tax_ack = true;
        config.battery.dynamic_target = true;
        config.battery.target_window_h = 2.0;
        config.battery.target_margin_pct = 10.0;
        config.battery.calibration_enabled = false;
        config
    }

    fn battery(soc_pct: f64) -> BatteryState {
        BatteryState {
            soc_pct,
            capacity_kwh: 10.0,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            efficiency: 0.95,
            ..Default::default()
        }
    }

    fn input(config: &HemsConfig, now: DateTime<Utc>, soc_pct: f64) -> OptimizationInput {
        let mut slots = Vec::new();
        let mut prices = Vec::new();
        let mut pv = Vec::new();
        let mut baseload = Vec::new();
        // 12 uur, 8 kwartieren per uur; tussen 18:00 en 20:00 lokaal is de
        // stroom duur (80 ct), daarbuiten 25 ct.
        for index in 0..48 {
            let start = now + Duration::minutes(index * 15);
            let end = start + Duration::minutes(15);
            slots.push(TimeSlot::new(start, end).unwrap());
            let local_hour = start.with_timezone(&tz()).hour();
            let price = if (18..20).contains(&local_hour) {
                0.80
            } else {
                0.25
            };
            prices.push(PriceSlot {
                start,
                end,
                import_eur_kwh: price,
                export_eur_kwh: 0.05,
                market_eur_kwh: None,
                components: Default::default(),
                source: PriceSource::Manual,
                confidence: 1.0,
            });
            pv.push(if (10..16).contains(&local_hour) {
                2500.0
            } else {
                0.0
            });
            baseload.push(400.0);
        }
        OptimizationInput {
            now,
            slots,
            prices,
            pv_w: pv,
            baseload_w: baseload,
            battery: Some(battery(soc_pct)),
            ev: None,
            thermal: None,
            params: OptimizationParams {
                use_milp: true,
                battery_enabled: true,
                battery_min_soc_pct: config.battery.min_soc_pct,
                battery_max_soc_pct: config.battery.max_soc_pct,
                battery_reserve_soc_pct: config.battery.reserve_soc_pct,
                battery_allow_grid_charge: config.battery.allow_grid_charge,
                battery_grid_charge_tax_ack: config.battery.grid_charge_tax_ack,
                ..Default::default()
            },
        }
    }

    fn now_at(hour: u32) -> DateTime<Utc> {
        tz().with_ymd_and_hms(2027, 1, 4, hour, 0, 0)
            .single()
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn dynamic_target_picks_expensive_window_and_sets_hard_goal() {
        let cfg = config();
        let store = mem_store();
        let now = now_at(12);
        let mut data = input(&cfg, now, 50.0);
        let house = HouseState {
            battery: Some(battery(50.0)),
            ..Default::default()
        };
        let mut controller = BatteryTargetController::new();
        controller.apply(&cfg, Some(&store), &house, &mut data, now, tz());
        let info = controller.info().expect("doelinfo");
        assert_eq!(info["feasible"], json!(true));
        assert_eq!(info["window_h"], json!(2.0));
        assert_eq!(info["shortfall_kwh"], json!(0.0));
        assert_eq!(info["reason"], json!(""));
        // Venster 18:00-20:00 lokaal; de index is de start-slot (12:00 + 24
        // kwartieren = 18:00).
        assert_eq!(info["index"], json!(24));
        assert_eq!(info["start_label"], json!("18:00"));
        assert_eq!(info["end_label"], json!("20:00"));
        // Het doel is reserve (1 kWh) + netto afname in het venster (0,8 kWh)
        // × marge (1,1) = 1,88 kWh; dat is 18,8 % van 10 kWh. Het doel mag
        // onder de huidige SoC liggen; de planner ontlaadt dan tot dat doel.
        let target_soc = info["target_soc_pct"].as_f64().unwrap();
        assert!((target_soc - 18.8).abs() < 0.2, "{target_soc}");
        assert!((info["target_kwh"].as_f64().unwrap() - 1.88).abs() < 0.02);
        assert_eq!(data.params.battery_target_hard, true);
        assert_eq!(data.params.battery_target_index, Some(24));
        assert_eq!(data.params.battery_target_max_price_eur_kwh, 0.0);
        let target_kwh = data.params.battery_target_kwh;
        assert!((target_kwh - info["target_kwh"].as_f64().unwrap()).abs() < 1e-6);
        // Prijs van het gekozen venster zit in de score.
        assert!(info["score_eur"].as_f64().unwrap() > 0.0);
        // Zonder verlopen einddatum is de info zichtbaar in de status.
        assert!(controller.info_for_status(now).is_some());
        // Na het venster is de info verlopen.
        assert!(controller
            .info_for_status(now + Duration::hours(9))
            .is_none());
    }

    #[test]
    fn dynamic_target_requires_milp_and_respects_temp_block_and_strategy() {
        let cfg = config();
        let store = mem_store();
        let now = now_at(12);
        let house = HouseState {
            battery: Some(battery(50.0)),
            ..Default::default()
        };
        let mut controller = BatteryTargetController::new();

        // Geen MILP: reden in de info (niet in status) en in planwaarschuwing.
        let mut data = input(&cfg, now, 50.0);
        data.params.use_milp = false;
        controller.apply(&cfg, Some(&store), &house, &mut data, now, tz());
        assert_eq!(
            controller.info().unwrap()["reason"],
            json!("Harde doelstelling vereist de MILP-optimizer.")
        );
        assert!(controller.info_for_status(now).is_none());
        assert_eq!(data.params.battery_target_kwh, 0.0);
        let mut plan = Plan {
            plan_id: "p".into(),
            created_at: now,
            strategy: StrategyName::CostMinimization,
            horizon_start: now,
            horizon_end: now,
            slots: vec![],
            objective_eur: 0.0,
            solver: "heuristisch".into(),
            solve_ms: 0.0,
            feasible: true,
            warnings: vec![],
        };
        controller.warn_target_shortfall(&mut plan, &data);
        assert!(plan
            .warnings
            .contains(&"Harde doelstelling vereist de MILP-optimizer.".to_string()));

        // Te koude accu blokkeert het doel.
        let mut cold = input(&cfg, now, 50.0);
        cold.battery.as_mut().unwrap().temperature_c = Some(-5.0);
        let mut cold_house = house.clone();
        cold_house.battery.as_mut().unwrap().temperature_c = Some(-5.0);
        controller.apply(&cfg, Some(&store), &cold_house, &mut cold, now, tz());
        assert!(controller.info().is_none());
        assert_eq!(cold.params.battery_target_kwh, 0.0);

        // Zonder dynamic_target en zonder zelfconsumptie: geen doel.
        let mut plain = config();
        plain.battery.dynamic_target = false;
        let mut data = input(&plain, now, 50.0);
        controller.apply(&plain, Some(&store), &house, &mut data, now, tz());
        assert!(controller.info().is_none());
        assert_eq!(data.params.battery_target_kwh, 0.0);

        // Zelfconsumptie activeert het dynamische doel ook zonder de vlag.
        let mut self_use = plain.clone();
        self_use.optimizer.strategy = StrategyName::SelfConsumption;
        let mut data = input(&self_use, now, 50.0);
        controller.apply(&self_use, Some(&store), &house, &mut data, now, tz());
        assert!(controller.info().is_some());
        assert!(data.params.battery_target_kwh > 0.0);
    }

    #[test]
    fn calibration_goes_to_hundred_percent_and_completes_after_hold() {
        let mut cfg = config();
        cfg.battery.dynamic_target = false;
        cfg.battery.calibration_enabled = true;
        cfg.battery.calibration_day = 0; // maandag; 2027-01-04 is maandag
        cfg.battery.calibration_interval_days = 30;
        cfg.battery.calibration_hold_h = 2.0;
        cfg.battery.max_soc_pct = 90.0;
        let store = mem_store();
        let now = now_at(12);
        let house = HouseState {
            battery: Some(battery(80.0)),
            ..Default::default()
        };
        let mut data = input(&cfg, now, 80.0);
        let mut controller = BatteryTargetController::new();
        controller.apply(&cfg, Some(&store), &house, &mut data, now, tz());
        let info = controller.info().expect("kalibratie-info");
        assert_eq!(info["target_soc_pct"], json!(100.0));
        assert_eq!(info["requested_soc_pct"], json!(100.0));
        assert_eq!(info["feasible"], json!(true));
        assert!(info["reason"]
            .as_str()
            .unwrap()
            .starts_with("LFP-kalibratie"));
        assert_eq!(data.params.battery_max_soc_pct, 100.0);
        assert_eq!(data.params.battery_target_kwh, 10.0);
        assert_eq!(data.params.battery_target_hard, true);
        assert_eq!(data.params.battery_post_target_max_soc_pct, Some(90.0));
        assert!(data.params.battery_post_target_grace_slots >= 1);
        assert_eq!(
            data.params.battery_target_index,
            Some(info["index"].as_i64().unwrap())
        );
        // 80% → 100% kost 2 kWh / 0,95 ≈ 2,11 kWh; bij 5 kW laadvermogen zijn
        // dat 2 kwartieren (0,5 kWh per kwartier) → doel rond 12:30 + 2 uur.
        assert_eq!(info["start_label"], json!("12:00"));
        assert_eq!(info["end_label"], json!("14:30"));

        // Bij 99,5% start de hold; na 2 uur wordt de kalibratiedatum vastgelegd.
        let full_house = HouseState {
            battery: Some(battery(100.0)),
            ..Default::default()
        };
        let mut second = input(&cfg, now, 100.0);
        controller.apply(&cfg, Some(&store), &full_house, &mut second, now, tz());
        assert_eq!(store.get_setting("calibration_last").unwrap(), None);
        // Zelfde dag, 2 uur later: hold voltooid → calibration_last gezet.
        let later = now + Duration::hours(2) + Duration::minutes(1);
        let mut third = input(&cfg, later, 100.0);
        controller.apply(&cfg, Some(&store), &full_house, &mut third, later, tz());
        let stored = store
            .get_setting("calibration_last")
            .unwrap()
            .expect("datum");
        assert!(parse_datetime(&stored).unwrap() > now);
        // Binnen de intervalperiode is kalibratie daarna niet meer actief.
        let next_day = now + Duration::days(1);
        let mut fourth = input(&cfg, next_day, 100.0);
        controller.apply(&cfg, Some(&store), &full_house, &mut fourth, next_day, tz());
        assert!(controller.info().is_none());
        assert_eq!(fourth.params.battery_target_kwh, 0.0);
    }

    #[test]
    fn calibration_weekday_without_config_uses_cheapest_day_and_caches() {
        let mut cfg = config();
        cfg.battery.calibration_enabled = true;
        cfg.battery.calibration_day = -1;
        let store = mem_store();
        let now = now_at(12);
        // 28 dagen prijzen: woensdag is structureel het goedkoopst.
        let mut slots = Vec::new();
        for day in 0..28 {
            for hour in 0..24 {
                let start = now - Duration::days(day) - Duration::hours(hour);
                let weekday = start.with_timezone(&tz()).weekday().num_days_from_monday();
                let price = if weekday == 2 { 0.10 } else { 0.40 };
                slots.push(PriceSlot {
                    start,
                    end: start + Duration::hours(1),
                    import_eur_kwh: price,
                    export_eur_kwh: 0.05,
                    market_eur_kwh: None,
                    components: Default::default(),
                    source: PriceSource::Manual,
                    confidence: 1.0,
                });
            }
        }
        store
            .save_prices(&hems_core::domain::PriceSeries {
                slots,
                source: PriceSource::Manual,
                generated_at: now,
                currency: "EUR".into(),
                warnings: vec![],
            })
            .unwrap();
        let mut controller = BatteryTargetController::new();
        let weekday = controller.calibration_weekday(&cfg, Some(&store), now);
        assert_eq!(weekday, 2);
        assert_eq!(controller.calib_weekday_cache.as_ref().unwrap().1, 2);
    }

    #[test]
    fn shortfall_warns_about_unreached_target_and_heuristic_note() {
        let cfg = config();
        let store = mem_store();
        let now = now_at(12);
        let house = HouseState {
            battery: Some(battery(50.0)),
            ..Default::default()
        };
        let mut data = input(&cfg, now, 50.0);
        let mut controller = BatteryTargetController::new();
        controller.apply(&cfg, Some(&store), &house, &mut data, now, tz());
        let target_index = data.params.battery_target_index.unwrap() as usize;
        // Voor deze waarschuwingstest een doel boven de geplande 60 % zetten.
        controller.info = Some(json!({
            "target_soc_pct": 80.0,
            "index": target_index,
            "start_label": "18:00",
            "shortfall_kwh": 0.0,
            "reason": "",
        }));
        let mut plan = Plan {
            plan_id: "p".into(),
            created_at: now,
            strategy: StrategyName::CostMinimization,
            horizon_start: now,
            horizon_end: now,
            slots: (0..data.slots.len())
                .map(|index| PlanSlot {
                    start: data.slots[index].start,
                    end: data.slots[index].end,
                    grid_import_w: 0.0,
                    grid_export_w: 0.0,
                    battery_charge_w: 0.0,
                    battery_discharge_w: 0.0,
                    battery_mode: "hold".to_string(),
                    battery_reason: String::new(),
                    ev_power_w: 0.0,
                    ev_current_a: 0.0,
                    ev_connected: false,
                    hp_power_w: 0.0,
                    hp_on: false,
                    curtail_w: 0.0,
                    soc_pct: Some(if index == target_index - 1 {
                        60.0
                    } else {
                        50.0
                    }),
                    ev_soc_pct: None,
                    baseload_w: 0.0,
                    pv_w: 0.0,
                    price_import_eur_kwh: 0.0,
                    price_export_eur_kwh: 0.0,
                    cost_eur: 0.0,
                    reason: Default::default(),
                })
                .collect(),
            objective_eur: 0.0,
            solver: "milp".into(),
            solve_ms: 0.0,
            feasible: true,
            warnings: vec![],
        };
        controller.warn_target_shortfall(&mut plan, &data);
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.starts_with("Dynamisch laaddoel niet gehaald: 60% om 18:00")));
        // Zonder MILP komt daar de extra toelichting bij.
        data.params.use_milp = false;
        controller.warn_target_shortfall(&mut plan, &data);
        assert!(plan
            .warnings
            .contains(&"Dynamisch laaddoel wordt alleen door de MILP ondersteund.".to_string()));
    }

    #[test]
    fn target_include_ev_counts_needed_energy_in_window() {
        let mut cfg = config();
        cfg.battery.target_include_ev = true;
        cfg.battery.target_window_h = 4.0;
        let store = mem_store();
        let now = now_at(12);
        let mut data = input(&cfg, now, 30.0);
        data.ev = Some(EvState {
            asset_id: "ev".into(),
            connected: true,
            energy_needed_kwh: Some(20.0),
            departure: Some(now + Duration::hours(6)),
            ..Default::default()
        });
        let house = HouseState {
            battery: Some(battery(30.0)),
            ..Default::default()
        };
        let mut controller = BatteryTargetController::new();
        controller.apply(&cfg, Some(&store), &house, &mut data, now, tz());
        let info = controller.info().expect("doelinfo");
        assert!(info["ev_kwh"].as_f64().unwrap() > 0.0, "{info}");
        // Het gekozen venster bevat de vertrektijd (18:00 lokaal) en dus de EV.
        assert!(info["net_kwh"].as_f64().unwrap() > 0.0);
    }
}
