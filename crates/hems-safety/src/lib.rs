//! Snelle veiligheidsregelaar (Dynamic Load Balancing).
//!
//! Rust-port van `hems/runtime/safety.py`. Deze laag is bewust onafhankelijk
//! van de optimizer. Elke seconde vergelijkt zij de hoogste fasecurrent van de
//! netmeter met de hoofdzekering en grijpt direct in op de EV-lader en de
//! batterij. Stekkers en warmtepompen worden niet automatisch geschakeld;
//! gebruikers kunnen die via Taken laten uitschakelen.

use chrono::{DateTime, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    round_to, AssetKind, AssetState, Capability, CommandAction, ControlCommand, ControlSource,
    EvState, MeterReading, Plan, PlanSlot, SafetyStatus,
};
use hems_core::limits::effective_grid_limit_a;
use hems_core::protection::{
    dlb_start_a, emergency_cutoff_a, emergency_release_a, trip_time_s,
};

/// Dode band op de DLB-activering: pas boven de grens plus deze marge wordt
/// ingegrepen, zodat meetruis rond de grens geen pendelgedrag veroorzaakt.
/// Het herstel vereist al een stroom onder de grens minus 2 A.
pub const DLB_TRIGGER_MARGIN_A: f64 = 0.5;

struct BatteryUnit {
    asset_id: String,
    power_w: f64,
    soc_pct: Option<f64>,
    phase: Option<i64>,
    phase_voltage: f64,
    max_discharge_w: f64,
}

pub struct SafetyController {
    config: HemsConfig,
    ev_limit: Option<f64>,
    dlb_since: Option<DateTime<Utc>>,
    dlb_recovered_since: Option<DateTime<Utc>>,
    ev_throttle_target: f64,
    ev_min_since: Option<DateTime<Utc>>,
    ev_command_at: Option<DateTime<Utc>>,
    overload_since: Option<DateTime<Utc>>,
    dlb_active: bool,
    ev_restart_after_dlb: bool,
    saw_fresh_meter: bool,
    last_action: String,
    // Noodafschakeling en gefaseerd herstel.
    emergency_active: bool,
    emergency_count: i64,
    emergency_cmd_at: Option<DateTime<Utc>>,
    release_since: Option<DateTime<Utc>>,
    recovery_phase: String,
    recovery_phase_since: Option<DateTime<Utc>>,
    recovery_wait_s: f64,
    ev_ramp_current: f64,
    ev_ramp_at: Option<DateTime<Utc>>,
    #[allow(dead_code)]
    recovery_cmd_at: Option<DateTime<Utc>>,
}

impl SafetyController {
    pub fn new(config: HemsConfig) -> Self {
        Self {
            config,
            ev_limit: None,
            dlb_since: None,
            dlb_recovered_since: None,
            ev_throttle_target: 0.0,
            ev_min_since: None,
            ev_command_at: None,
            overload_since: None,
            dlb_active: false,
            ev_restart_after_dlb: false,
            saw_fresh_meter: false,
            last_action: String::new(),
            emergency_active: false,
            emergency_count: 0,
            emergency_cmd_at: None,
            release_since: None,
            recovery_phase: String::new(),
            recovery_phase_since: None,
            recovery_wait_s: 0.0,
            ev_ramp_current: 0.0,
            ev_ramp_at: None,
            recovery_cmd_at: None,
        }
    }

    pub fn config(&self) -> &HemsConfig {
        &self.config
    }

    pub fn fuse_limit_a(&self) -> f64 {
        (self.config.grid.fuse_a - self.config.grid.safety_margin_a).max(1.0)
    }

    pub fn effective_limit_a(&self) -> f64 {
        effective_grid_limit_a(&self.config)
    }

    fn battery_units(&self, states: &[AssetState]) -> Vec<BatteryUnit> {
        let mut units = Vec::new();
        for state in states {
            if state.kind != AssetKind::Battery || !state.online {
                continue;
            }
            let Some(asset) = self.config.asset(&state.asset_id) else {
                continue;
            };
            if !asset.enabled || !asset.capabilities.contains(&Capability::SetPower) {
                continue;
            }
            let phase = asset.phase.or(state.phase);
            // Spanning waarmee één ampère fase-excess naar batterijvermogen gaat.
            let voltage = self.config.grid.voltage_v.max(1.0);
            let phase_voltage = if asset.phase.is_some() {
                voltage
            } else {
                let adapter = self.config.adapters.iter().find(|a| a.id == asset.adapter);
                let is_marstek = adapter.map(|a| a.adapter_type == "marstek").unwrap_or(false);
                if is_marstek {
                    // Marstek is een enkelfase-accu; zonder faseconfiguratie mogen we
                    // niet met 3 x 230 V rekenen.
                    voltage
                } else if !units.is_empty() && units.iter().all(|u: &BatteryUnit| u.phase.is_none()) {
                    voltage * self.config.grid.phases.max(1) as f64
                } else {
                    voltage
                }
            };
            // De Python-versie bekijkt ook de huidige states; benader met de
            // verzamelde units nadat alle zijn toegevoegd (zie opmerking hieronder).
            units.push(BatteryUnit {
                asset_id: state.asset_id.clone(),
                power_w: state.power_w,
                soc_pct: state.soc_pct,
                phase,
                phase_voltage,
                max_discharge_w: asset
                    .limits
                    .max_discharge_w
                    .unwrap_or(self.config.battery.max_discharge_w)
                    .max(0.0),
            });
        }
        // Tweede ronde: fase-spanning hangt af of alle units een fase kennen.
        let all_known_phase = !units.is_empty() && units.iter().all(|u| u.phase.is_some());
        if !all_known_phase {
            let voltage = self.config.grid.voltage_v.max(1.0);
            for unit in &mut units {
                let adapter_is_marstek = self
                    .config
                    .assets
                    .iter()
                    .find(|a| a.id == unit.asset_id)
                    .and_then(|a| self.config.adapters.iter().find(|ad| ad.id == a.adapter))
                    .map(|ad| ad.adapter_type == "marstek")
                    .unwrap_or(false);
                if unit.phase.is_none() && !adapter_is_marstek {
                    unit.phase_voltage = voltage * self.config.grid.phases.max(1) as f64;
                }
            }
        }
        units
    }

    /// Units op de overbelaste fase; val terug op alle units als fasen nog
    /// niet geconfigureerd zijn.
    fn phase_candidates<'a>(units: &'a [BatteryUnit], phase: i64) -> Vec<&'a BatteryUnit> {
        let known: Vec<&BatteryUnit> = units.iter().filter(|u| u.phase.is_some()).collect();
        if known.is_empty() {
            return units.iter().collect();
        }
        units.iter().filter(|u| u.phase == Some(phase)).collect()
    }

    fn meter_stale(&self, meter: &MeterReading, now: DateTime<Utc>) -> bool {
        let received = meter.received_ts.unwrap_or(meter.ts);
        hems_core::limits::is_stale(
            Some(received),
            meter.quality,
            Some(now),
            (4.0f64).max(3.0 * self.config.safety.interval_s),
        )
    }

    pub fn evaluate(
        &mut self,
        meter: Option<&MeterReading>,
        ev_state: Option<&EvState>,
        plan: Option<&Plan>,
        states: Option<&[AssetState]>,
        now: Option<DateTime<Utc>>,
    ) -> (SafetyStatus, Vec<ControlCommand>) {
        let now = now.unwrap_or_else(Utc::now);
        let limit = dlb_start_a(self.config.grid.fuse_a, self.config.safety.dlb_start_a);
        let cutoff = emergency_cutoff_a(self.config.grid.fuse_a, self.config.safety.emergency_cutoff_a);
        let release = emergency_release_a(cutoff, self.config.safety.emergency_release_margin_a);
        let mut commands: Vec<ControlCommand> = Vec::new();
        let mut actions: Vec<String> = Vec::new();
        let states: &[AssetState] = states.unwrap_or(&[]);

        let Some(meter) = meter else {
            return (
                SafetyStatus {
                    last_check: Some(now),
                    fuse_limit_a: self.fuse_limit_a(),
                    effective_limit_a: Some(limit),
                    phase_currents_a: Vec::new(),
                    max_current_a: 0.0,
                    headroom_a: self.fuse_limit_a(),
                    dlb_active: false,
                    tripped: false,
                    emergency_active: self.emergency_active,
                    recovery_phase: self.recovery_phase.clone(),
                    dlb_start_a: None,
                    emergency_cutoff_a: None,
                    actions: Vec::new(),
                    last_action: self.last_action.clone(),
                    watchdog_ok: true,
                    deadman_triggered: false,
                },
                commands,
            );
        };

        let currents = meter.per_phase_current();
        let max_current = currents.iter().cloned().fold(0.0f64, f64::max);
        let overloaded_phase = if currents.is_empty() {
            1
        } else {
            currents
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(index, _)| index as i64 + 1)
                .unwrap_or(1)
        };
        let headroom = limit - max_current;
        let mut tripped = false;
        let ev_asset = self.config.ev.asset_id.clone();
        let plan_slot: Option<&PlanSlot> = plan.and_then(|p| p.first_slot());
        let ev_mode = self.config.ev.mode.clone();
        let plan_ev = match ev_mode.as_str() {
            "smart" => plan_slot.map(|s| s.ev_current_a).unwrap_or(0.0),
            "off" => 0.0,
            // Fast/PV/min-PV worden door de EV-policy bestuurd. De
            // veiligheidslaag mag die modes niet alsnog op plan-0 zetten.
            _ => self.config.ev.max_current_a,
        };
        let ev_connected = ev_state.map(|e| e.connected).unwrap_or(false);
        let current_ev = ev_state.map(|e| e.current_a).unwrap_or(0.0);
        let min_current = self.config.ev.min_current_a;
        let max_current_limit = self.config.ev.max_current_a;
        let mut remaining_excess = 0.0;
        let meter_stale = self.meter_stale(meter, now);
        if meter_stale && !self.saw_fresh_meter {
            // Na een herstart kan de eerste CT-snapshot nog de oude waarde van
            // vóór het stoppen bevatten. Niet direct ingrijpen op die meting.
            return (
                SafetyStatus {
                    last_check: Some(now),
                    fuse_limit_a: self.fuse_limit_a(),
                    effective_limit_a: Some(limit),
                    phase_currents_a: currents.iter().map(|v| round_to(*v, 2)).collect(),
                    max_current_a: round_to(max_current, 2),
                    headroom_a: round_to(headroom, 2),
                    dlb_active: false,
                    tripped: false,
                    emergency_active: false,
                    recovery_phase: String::new(),
                    dlb_start_a: Some(limit),
                    emergency_cutoff_a: Some(cutoff),
                    actions: Vec::new(),
                    last_action: "Wacht op eerste verse CT-meting.".to_string(),
                    watchdog_ok: true,
                    deadman_triggered: false,
                },
                commands,
            );
        }
        if !meter_stale {
            self.saw_fresh_meter = true;
        }

        if self.emergency_active || (max_current >= cutoff && !meter_stale) {
            return self.emergency_step(
                now,
                &currents,
                max_current,
                ev_state,
                states,
                plan_ev,
                limit,
                cutoff,
                release,
                meter_stale,
            );
        }

        if max_current > limit + DLB_TRIGGER_MARGIN_A {
            self.dlb_active = true;
            self.dlb_recovered_since = None;
            if self.dlb_since.is_none() {
                self.dlb_since = Some(now);
            }
            if self.overload_since.is_none() {
                self.overload_since = Some(now);
            }
            let excess = max_current - limit;
            remaining_excess = excess;
            actions.push(format!("Fasecurrent {max_current:.1} A boven grens {limit:.1} A."));
            let delay_s = self.config.safety.dlb_overload_delay_s.max(0.0);
            let max_delay_s = delay_s.max(self.config.safety.dlb_overload_max_s);
            let emergency_extra = self.config.safety.dlb_emergency_extra_a.max(0.0);
            let overload_age_s = (now - self.overload_since.unwrap()).num_milliseconds() as f64 / 1000.0;
            let stale = meter_stale;
            let emergency = excess > emergency_extra;
            let trip_s = trip_time_s(
                self.config.grid.fuse_a,
                self.config.grid.ambient_c,
                &self.config.grid.protection_curve,
                max_current,
            );
            let thermal_urgent = trip_s.map(|t| t < 60.0).unwrap_or(false);
            if thermal_urgent {
                actions.push(format!(
                    "Thermische curve: geschatte trip binnen {:.0} s; direct ingrijpen.",
                    trip_s.unwrap_or(0.0)
                ));
            }
            if stale || thermal_urgent {
                if stale {
                    actions.push("CT-meting verouderd; direct ingrijpen zonder wachttijd.".to_string());
                }
            } else if !emergency && delay_s > 0.0 && overload_age_s < delay_s {
                actions.push(format!(
                    "Wacht {:.0} s op bevestiging overbelasting.",
                    delay_s - overload_age_s
                ));
                self.last_action = actions.last().cloned().unwrap_or_default();
                return (
                    self.status_of(now, &currents, max_current, headroom, true, false, &actions, limit, cutoff),
                    commands,
                );
            }
            // Stuur na een ingreep niet elke seconde een nieuw target op dezelfde
            // oude meting; wacht op echte feedback.
            let settle_s = self.config.safety.ev_feedback_settle_s.max(0.0);
            let feedback_age_s = self
                .ev_command_at
                .map(|at| (now - at).num_milliseconds() as f64 / 1000.0)
                .unwrap_or(settle_s);
            if settle_s > 0.0 && feedback_age_s < settle_s {
                actions.push(format!(
                    "Wacht {:.0} s op CT/EV-feedback.",
                    settle_s - feedback_age_s
                ));
                self.last_action = actions.last().cloned().unwrap_or_default();
                return (
                    self.status_of(now, &currents, max_current, headroom, true, false, &actions, limit, cutoff),
                    commands,
                );
            }
            let ev_not_following = (now - self.dlb_since.unwrap()).num_milliseconds() as f64 / 1000.0
                >= self.config.safety.ev_throttle_grace_s.max(1.0)
                && current_ev > self.ev_throttle_target + 0.5;

            if ev_connected && current_ev > 0.0 {
                let force_zero = overload_age_s >= max_delay_s;
                let mut target;
                if force_zero {
                    target = 0.0;
                    actions.push(format!(
                        "DLB: maximale wachttijd {max_delay_s:.0} s overschreden; EV naar 0 A."
                    ));
                } else {
                    target = (current_ev - excess - 0.2).max(0.0);
                    if target < min_current {
                        // Eerst terug naar de minimumlaadstroom.
                        target = min_current;
                        if current_ev <= min_current + 0.1 {
                            if self.ev_min_since.is_none() {
                                self.ev_min_since = Some(now);
                            }
                            let grace = self.config.safety.ev_throttle_grace_s.max(1.0);
                            if (now - self.ev_min_since.unwrap()).num_milliseconds() as f64 / 1000.0 >= grace {
                                target = 0.0;
                                actions.push(format!("EV na {grace:.0} s op minimum nog te hoog; naar 0 A."));
                            }
                        } else {
                            self.ev_min_since = Some(now);
                        }
                    } else {
                        self.ev_min_since = None;
                    }
                }
                target = target.min(max_current_limit);
                if target != current_ev {
                    commands.push(ControlCommand {
                        asset_id: ev_asset.clone(),
                        action: CommandAction::SetCurrent,
                        value: Some(round_to(target, 1)),
                        mode: "setpoint".to_string(),
                        payload: Default::default(),
                        source: ControlSource::Safety,
                        reason: "DLB: hoofdzekering ontlasten".to_string(),
                        valid_until: None,
                        created_at: now,
                        command_id: String::new(),
                    });
                    self.ev_limit = Some(target);
                    self.ev_throttle_target = target;
                    self.ev_command_at = Some(now);
                    self.ev_restart_after_dlb = true;
                    actions.push(format!("EV-laadstroom verlaagd naar {target:.1} A."));
                    if ev_not_following {
                        actions.push("EV volgt de verlaging niet; batterijlaadstroom wordt begrensd.".to_string());
                    } else {
                        remaining_excess = (excess - (current_ev - target)).max(0.0);
                    }
                }
            }

            if remaining_excess > 0.05 && !ev_connected {
                remaining_excess = excess;
            }

            let mut battery_charge_reduced = false;
            if remaining_excess > 0.05 {
                let units = self.battery_units(states);
                let candidates = Self::phase_candidates(&units, overloaded_phase);
                for unit in candidates {
                    if unit.power_w <= 0.0 {
                        continue;
                    }
                    let phase_voltage = unit.phase_voltage;
                    let reduce_w = unit.power_w.min(remaining_excess * phase_voltage);
                    let new_power = (unit.power_w - reduce_w).max(0.0);
                    if new_power >= unit.power_w - 0.1 {
                        continue;
                    }
                    commands.push(ControlCommand {
                        asset_id: unit.asset_id.clone(),
                        action: CommandAction::SetPower,
                        value: Some(round_to(new_power, 1)),
                        mode: "setpoint".to_string(),
                        payload: Default::default(),
                        source: ControlSource::Safety,
                        reason: "DLB: batterijlaadstroom verlagen".to_string(),
                        valid_until: None,
                        created_at: now,
                        command_id: String::new(),
                    });
                    actions.push(format!(
                        "Batterij {} laadstroom verlaagd naar {:.0} W.",
                        unit.asset_id, new_power
                    ));
                    remaining_excess =
                        (remaining_excess - (unit.power_w - new_power) / phase_voltage).max(0.0);
                    battery_charge_reduced = true;
                    if remaining_excess <= 0.05 {
                        break;
                    }
                }
            }

            // Laatste redmiddel: batterij op de overbelaste fase ontladen.
            if remaining_excess > 0.05 && !battery_charge_reduced {
                let units = self.battery_units(states);
                let candidates = Self::phase_candidates(&units, overloaded_phase);
                for unit in candidates {
                    let soc = unit.soc_pct.unwrap_or(0.0);
                    let floor = self
                        .config
                        .battery
                        .reserve_soc_pct
                        .max(self.config.battery.min_soc_pct);
                    if soc <= floor {
                        continue;
                    }
                    let phase_voltage = unit.phase_voltage;
                    let current_discharge = (-unit.power_w).max(0.0);
                    let extra_w = (unit.max_discharge_w - current_discharge)
                        .max(0.0)
                        .min(remaining_excess * phase_voltage);
                    if extra_w <= 0.1 {
                        continue;
                    }
                    let discharge_w = current_discharge + extra_w;
                    commands.push(ControlCommand {
                        asset_id: unit.asset_id.clone(),
                        action: CommandAction::SetPower,
                        value: Some(-round_to(discharge_w, 1)),
                        mode: "setpoint".to_string(),
                        payload: Default::default(),
                        source: ControlSource::Safety,
                        reason: "DLB: batterij ondersteunt hoofdzekering".to_string(),
                        valid_until: None,
                        created_at: now,
                        command_id: String::new(),
                    });
                    actions.push(format!(
                        "Batterij {} ontlaadt {:.0} W voor netontlasting.",
                        unit.asset_id, discharge_w
                    ));
                    remaining_excess = (remaining_excess - extra_w / phase_voltage).max(0.0);
                    if remaining_excess <= 0.05 {
                        break;
                    }
                }
            }

            tripped = remaining_excess > 2.0;
            if tripped {
                actions.push(
                    "Grens ook na EV- en batterijmaatregelen overschreden; overige lasten worden niet automatisch geschakeld."
                        .to_string(),
                );
            }
            if let Some(last) = actions.last() {
                self.last_action = last.clone();
            }
        } else {
            self.ev_min_since = None;
            self.ev_command_at = None;
            self.overload_since = None;
            // Na een DLB-ingreep eerst een rustperiode aanhouden.
            let recovered;
            if self.dlb_active && max_current < limit - 2.0 {
                if self.dlb_recovered_since.is_none() {
                    self.dlb_recovered_since = Some(now);
                }
                recovered = (now - self.dlb_recovered_since.unwrap()).num_milliseconds() as f64 / 1000.0
                    >= self.config.safety.dlb_recovery_s;
            } else {
                self.dlb_recovered_since = None;
                recovered = !self.dlb_active;
            }
            // Herstel langzaam richting het kwartierplan, met dode band.
            if recovered
                && self.ev_restart_after_dlb
                && ev_connected
                && current_ev > 0.1
                && headroom > 1.5
                && plan_ev > current_ev + 0.4
            {
                // Alleen de stroom van een nog lopende sessie herstellen.
                let mut target = plan_ev.min(current_ev + self.config.safety.ev_reduction_step_a);
                target = target.min(max_current_limit);
                if target >= min_current && target != current_ev {
                    commands.push(ControlCommand {
                        asset_id: ev_asset.clone(),
                        action: CommandAction::SetCurrent,
                        value: Some(round_to(target, 1)),
                        mode: "setpoint".to_string(),
                        payload: Default::default(),
                        source: ControlSource::Safety,
                        reason: "DLB: laadstroom herstellen binnen plan".to_string(),
                        valid_until: None,
                        created_at: now,
                        command_id: String::new(),
                    });
                    self.ev_limit = Some(target);
                    self.ev_restart_after_dlb = false;
                    actions.push(format!("EV-laadstroom hersteld naar {target:.1} A."));
                }
            }
            if recovered && current_ev > 0.1 {
                self.ev_restart_after_dlb = false;
            }
            if recovered {
                self.dlb_active = false;
                self.dlb_since = None;
                self.dlb_recovered_since = None;
                self.ev_throttle_target = 0.0;
            }
            if self.ev_limit.is_some()
                && (ev_mode == "smart" || ev_mode == "off")
                && plan_ev <= 0.0
                && current_ev > 0.0
            {
                commands.push(ControlCommand {
                    asset_id: ev_asset.clone(),
                    action: CommandAction::SetCurrent,
                    value: Some(0.0),
                    mode: "setpoint".to_string(),
                    payload: Default::default(),
                    source: ControlSource::Safety,
                    reason: "Plan vraagt geen EV-lading".to_string(),
                    valid_until: None,
                    created_at: now,
                    command_id: String::new(),
                });
                self.ev_limit = Some(0.0);
                actions.push("EV-laden gestopt volgens plan.".to_string());
            }
            if let Some(last) = actions.last() {
                self.last_action = last.clone();
            }
        }

        let mut status = self.status_of(now, &currents, max_current, headroom, self.dlb_active, tripped, &actions, limit, cutoff);
        status.emergency_active = self.emergency_active;
        status.recovery_phase = self.recovery_phase.clone();
        if !commands.is_empty() {
            tracing::warn!("Veiligheidsingreep: {}", actions.join("; "));
        }
        (status, commands)
    }

    fn status_of(
        &self,
        now: DateTime<Utc>,
        currents: &[f64],
        max_current: f64,
        headroom: f64,
        dlb_active: bool,
        tripped: bool,
        actions: &[String],
        limit: f64,
        cutoff: f64,
    ) -> SafetyStatus {
        SafetyStatus {
            last_check: Some(now),
            fuse_limit_a: self.fuse_limit_a(),
            effective_limit_a: Some(limit),
            phase_currents_a: currents.iter().map(|v| round_to(*v, 2)).collect(),
            max_current_a: round_to(max_current, 2),
            headroom_a: round_to(headroom, 2),
            dlb_active,
            tripped,
            emergency_active: self.emergency_active,
            recovery_phase: self.recovery_phase.clone(),
            dlb_start_a: Some(limit),
            emergency_cutoff_a: Some(cutoff),
            actions: actions.to_vec(),
            last_action: actions.last().cloned().unwrap_or_else(|| self.last_action.clone()),
            watchdog_ok: true,
            deadman_triggered: false,
        }
    }

    // -- noodafschakeling en gefaseerd herstel ------------------------------

    #[allow(clippy::too_many_arguments)]
    fn emergency_step(
        &mut self,
        now: DateTime<Utc>,
        currents: &[f64],
        max_current: f64,
        ev_state: Option<&EvState>,
        states: &[AssetState],
        plan_ev: f64,
        limit: f64,
        cutoff: f64,
        release: f64,
        stale: bool,
    ) -> (SafetyStatus, Vec<ControlCommand>) {
        let mut commands: Vec<ControlCommand> = Vec::new();
        let mut actions: Vec<String> = Vec::new();
        let ev_asset = self.config.ev.asset_id.clone();
        let ev_connected = ev_state.map(|e| e.connected).unwrap_or(false);
        let current_ev = ev_state.map(|e| e.current_a).unwrap_or(0.0);
        let min_current = self.config.ev.min_current_a.max(0.0);
        let max_limit = min_current.max(self.config.ev.max_current_a);
        let step = self.config.safety.recovery_ev_step_a.max(0.1);
        let step_s = self.config.safety.recovery_ev_step_s.max(0.5);

        if stale {
            // Verouderde CT-meting: geen nieuwe acties, ook niet tijdens herstel.
            actions.push("Wacht op verse CT-meting; geen nieuwe acties.".to_string());
            let status = self.status_of(now, currents, max_current, limit - max_current, true, false, &actions, limit, cutoff);
            return (status, Vec::new());
        }

        if !self.emergency_active {
            // Nieuwe noodafschakeling.
            self.emergency_active = true;
            self.emergency_count += 1;
            let base_wait = self.config.safety.emergency_release_s.max(0.0);
            self.recovery_wait_s = (base_wait * 2f64.powi((self.emergency_count - 1) as i32))
                .min(base_wait.max(self.config.safety.recovery_backoff_max_s));
            self.release_since = None;
            self.recovery_phase = "wait".to_string();
            self.recovery_phase_since = Some(now);
            self.ev_ramp_at = None;
            actions.push(format!(
                "Noodafschakeling: fasecurrent {max_current:.1} A boven {cutoff:.1} A; EV en batterij naar 0; overige lasten worden niet automatisch geschakeld."
            ));
            tracing::warn!("Noodafschakeling: {max_current:.1} A >= {cutoff:.1} A");
        } else {
            actions.push(format!(
                "Noodafschakeling actief ({}); fasecurrent {max_current:.1} A.",
                self.recovery_phase
            ));
        }

        let phase_now = self.recovery_phase.clone();
        if ev_connected && current_ev > 0.1 && phase_now == "wait" {
            commands.push(self.ev_command(&ev_asset, 0.0, now, "DLB: noodafschakeling"));
        }
        let emergency_cmd_old = self
            .emergency_cmd_at
            .map(|at| (now - at).num_milliseconds() as f64 / 1000.0 >= 5.0)
            .unwrap_or(true);
        if phase_now == "wait" && emergency_cmd_old {
            for state in states {
                if state.kind != AssetKind::Battery || state.power_w <= 100.0 {
                    continue; // ontladen/terugleveren niet aanraken
                }
                commands.push(ControlCommand {
                    asset_id: state.asset_id.clone(),
                    action: CommandAction::SetPower,
                    value: Some(0.0),
                    mode: "setpoint".to_string(),
                    payload: Default::default(),
                    source: ControlSource::Safety,
                    reason: "DLB: noodafschakeling".to_string(),
                    valid_until: None,
                    created_at: now,
                    command_id: String::new(),
                });
                actions.push(format!("Accu {} laadstroom naar 0 W.", state.asset_id));
            }
            self.emergency_cmd_at = Some(now);
        } else if phase_now == "ev_min" || phase_now == "ev_ramp" {
            // Laadstroom van de accu blijft 0 tot het herstel klaar is.
            for state in states {
                if state.kind != AssetKind::Battery || state.power_w <= 100.0 {
                    continue;
                }
                let recent = self
                    .emergency_cmd_at
                    .map(|at| (now - at).num_milliseconds() as f64 / 1000.0 < 5.0)
                    .unwrap_or(false);
                if recent {
                    continue;
                }
                commands.push(ControlCommand {
                    asset_id: state.asset_id.clone(),
                    action: CommandAction::SetPower,
                    value: Some(0.0),
                    mode: "setpoint".to_string(),
                    payload: Default::default(),
                    source: ControlSource::Safety,
                    reason: "DLB: herstel accu".to_string(),
                    valid_until: None,
                    created_at: now,
                    command_id: String::new(),
                });
                self.emergency_cmd_at = Some(now);
            }
        }

        // Herstel pas als de stroom onder de release-drempel is geweest.
        let mut phase = self.recovery_phase.clone();
        if max_current < cutoff && phase == "wait" {
            if max_current < release {
                if self.release_since.is_none() {
                    self.release_since = Some(now);
                }
                let waited = (now - self.release_since.unwrap()).num_milliseconds() as f64 / 1000.0;
                if waited >= self.recovery_wait_s {
                    phase = if ev_connected && plan_ev > 0.0 {
                        "ev_min".to_string()
                    } else {
                        "done".to_string()
                    };
                    // Vervang een eerdere 0 A-noodopdracht door het herstelplan.
                    commands.retain(|command| {
                        !(command.asset_id == ev_asset
                            && command.action == CommandAction::SetCurrent
                            && command.value.unwrap_or(0.0) == 0.0)
                    });
                    self.recovery_phase = phase.clone();
                    self.recovery_phase_since = Some(now);
                    self.recovery_cmd_at = None;
                    if phase == "ev_min" {
                        actions.push("Herstel: fasecurrent laag genoeg; EV terug op minimumstroom.".to_string());
                    } else {
                        actions.push("Herstel: fasecurrent laag genoeg; geen EV-herstel nodig.".to_string());
                    }
                }
            } else {
                self.release_since = None;
            }
        }

        let phase = self.recovery_phase.clone();
        if phase == "ev_min" {
            if max_current >= limit {
                self.recovery_phase = "wait".to_string();
                self.release_since = None;
                actions.push("Herstel onderbroken: EV op minimum geeft nog te hoge stroom.".to_string());
            } else {
                if ev_connected && plan_ev > 0.0 && (current_ev - min_current).abs() > 0.1 {
                    commands.push(self.ev_command(&ev_asset, min_current, now, "DLB: herstel EV"));
                }
                let stable_s = self.config.safety.recovery_ev_min_s.max(0.0);
                if self
                    .recovery_phase_since
                    .map(|since| (now - since).num_milliseconds() as f64 / 1000.0 >= stable_s)
                    .unwrap_or(false)
                {
                    self.recovery_phase = "ev_ramp".to_string();
                    self.recovery_phase_since = Some(now);
                    self.ev_ramp_current = min_current.max(current_ev);
                    self.ev_ramp_at = Some(now);
                    actions.push("Herstel: EV gaat stapsgewijs omhoog.".to_string());
                }
            }
        } else if phase == "ev_ramp" {
            let target = plan_ev.max(0.0).min(max_limit);
            if ev_connected && target > 0.0 {
                if max_current >= limit {
                    self.ev_ramp_current = (min_current.max(self.ev_ramp_current - step));
                    self.ev_ramp_at = Some(now);
                    actions.push(format!(
                        "Herstel: EV terug naar {:.1} A wegens netbelasting.",
                        self.ev_ramp_current
                    ));
                } else if self
                    .ev_ramp_at
                    .map(|at| (now - at).num_milliseconds() as f64 / 1000.0 >= step_s)
                    .unwrap_or(true)
                {
                    self.ev_ramp_current = target.min(self.ev_ramp_current + step);
                    self.ev_ramp_at = Some(now);
                }
                if self.ev_ramp_current >= target - 0.05 {
                    self.recovery_phase = "done".to_string();
                    actions.push("Herstel: EV op doelniveau.".to_string());
                } else {
                    commands.push(self.ev_command(&ev_asset, self.ev_ramp_current, now, "DLB: herstel EV"));
                }
            } else {
                self.recovery_phase = "done".to_string();
            }
        } else if phase == "done" {
            self.emergency_active = false;
            self.recovery_phase = String::new();
            self.release_since = None;
            self.emergency_cmd_at = None;
            self.recovery_cmd_at = None;
            self.ev_ramp_at = None;
            self.dlb_active = false;
            // Een voltooid herstel begint schoon.
            self.emergency_count = 0;
            self.recovery_wait_s = 0.0;
            actions.push("Herstel voltooid; normale regeling hervat.".to_string());
        }

        let mut status = self.status_of(now, currents, max_current, limit - max_current, true, false, &actions, limit, cutoff);
        status.emergency_active = self.emergency_active;
        status.recovery_phase = self.recovery_phase.clone();
        if !commands.is_empty() {
            tracing::warn!(
                "Noodafschakeling/herstel: {}",
                if actions.is_empty() { "commando's".to_string() } else { actions.join("; ") }
            );
        }
        (status, commands)
    }

    fn ev_command(&self, ev_asset: &str, current_a: f64, now: DateTime<Utc>, reason: &str) -> ControlCommand {
        ControlCommand {
            asset_id: ev_asset.to_string(),
            action: CommandAction::SetCurrent,
            value: Some(round_to(current_a.max(0.0), 1)),
            mode: "setpoint".to_string(),
            payload: Default::default(),
            source: ControlSource::Safety,
            reason: reason.to_string(),
            valid_until: None,
            created_at: now,
            command_id: String::new(),
        }
    }

    pub fn reset(&mut self) {
        self.ev_limit = None;
        self.dlb_active = false;
        self.dlb_since = None;
        self.dlb_recovered_since = None;
        self.ev_throttle_target = 0.0;
        self.overload_since = None;
        self.last_action = String::new();
        self.emergency_active = false;
        self.emergency_count = 0;
        self.emergency_cmd_at = None;
        self.release_since = None;
        self.recovery_phase = String::new();
        self.recovery_phase_since = None;
        self.recovery_wait_s = 0.0;
        self.ev_ramp_current = 0.0;
        self.ev_ramp_at = None;
        self.recovery_cmd_at = None;
    }
}

/// Write-throttling en hysteresis voor trage/EEPROM-gevoelige apparaten.
///
/// Rust-port van `CommandGate` uit `hems/runtime/safety.py`.
pub struct CommandGate {
    pub min_interval_s: f64,
    pub hysteresis: f64,
    pub max_per_hour: i64,
    last_value: std::collections::BTreeMap<(String, String), f64>,
    last_time: std::collections::BTreeMap<(String, String), DateTime<Utc>>,
    writes: std::collections::BTreeMap<(String, String), Vec<DateTime<Utc>>>,
}

impl CommandGate {
    pub fn new(min_interval_s: f64, hysteresis: f64, max_per_hour: i64) -> Self {
        Self {
            min_interval_s,
            hysteresis,
            max_per_hour,
            last_value: Default::default(),
            last_time: Default::default(),
            writes: Default::default(),
        }
    }

    pub fn allow(&mut self, asset_id: &str, action: &str, value: f64, now: DateTime<Utc>, force: bool) -> bool {
        let key = (asset_id.to_string(), action.to_string());
        if force {
            self.record(&key, value, now);
            return true;
        }
        if let Some(previous) = self.last_value.get(&key) {
            if (value - previous).abs() < self.hysteresis {
                return false;
            }
        }
        if let Some(last_time) = self.last_time.get(&key) {
            if (now - *last_time).num_milliseconds() as f64 / 1000.0 < self.min_interval_s {
                return false;
            }
        }
        let writes = self
            .writes
            .entry(key.clone())
            .or_default();
        writes.retain(|moment| (now - *moment).num_seconds() < 3600);
        if (writes.len() as i64) >= self.max_per_hour {
            return false;
        }
        self.record(&key, value, now);
        true
    }

    fn record(&mut self, key: &(String, String), value: f64, now: DateTime<Utc>) {
        self.last_value.insert(key.clone(), value);
        self.last_time.insert(key.clone(), now);
        self.writes.entry(key.clone()).or_default().push(now);
    }

    pub fn mark(&mut self, asset_id: &str, action: &str, value: f64, now: Option<DateTime<Utc>>) {
        let key = (asset_id.to_string(), action.to_string());
        self.record(&key, value, now.unwrap_or_else(Utc::now));
    }
}

/// Dead-man's switch en watchdog.
///
/// Rust-port van `hems/runtime/deadman.py`.
pub struct DeadmanSwitch {
    pub timeout_s: f64,
    pub enabled: bool,
    last_seen: Option<DateTime<Utc>>,
    triggered: bool,
    reason: String,
}

impl DeadmanSwitch {
    pub fn new(timeout_s: i64, enabled: bool) -> Self {
        Self {
            timeout_s: (timeout_s as f64).max(30.0),
            enabled,
            last_seen: None,
            triggered: false,
            reason: String::new(),
        }
    }

    pub fn touch(&mut self, now: Option<DateTime<Utc>>) {
        self.last_seen = Some(now.unwrap_or_else(Utc::now));
        if self.triggered {
            tracing::warn!("Dead-man hersteld; besturing is weer actief.");
        }
        self.triggered = false;
        self.reason = String::new();
    }

    /// Retourneert (nieuw geactiveerd?, status).
    pub fn check(&mut self, now: Option<DateTime<Utc>>) -> (bool, hems_core::domain::WatchdogStatus) {
        let now = now.unwrap_or_else(Utc::now);
        if !self.enabled {
            return (
                false,
                hems_core::domain::WatchdogStatus {
                    last_seen: self.last_seen,
                    age_s: 0.0,
                    ok: true,
                    triggered: false,
                    reason: String::new(),
                },
            );
        }
        if self.last_seen.is_none() {
            self.last_seen = Some(now);
        }
        let age = (now - self.last_seen.unwrap()).num_milliseconds() as f64 / 1000.0;
        let should_trigger = age > self.timeout_s && !self.triggered;
        if should_trigger {
            self.triggered = true;
            self.reason = format!("geen besturingscyclus gedurende {age:.0} s");
            tracing::error!("Dead-man geactiveerd: {}", self.reason);
        }
        let status = hems_core::domain::WatchdogStatus {
            last_seen: self.last_seen,
            age_s: round_to(age, 1),
            ok: age <= self.timeout_s,
            triggered: self.triggered,
            reason: self.reason.clone(),
        };
        (should_trigger, status)
    }

    pub fn triggered(&self) -> bool {
        self.triggered
    }

    pub fn reset(&mut self) {
        self.triggered = false;
        self.reason = String::new();
        self.last_seen = None;
    }
}