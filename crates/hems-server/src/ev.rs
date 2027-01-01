//! EV-runtime: vijf laadmodi, PV-hysterese, fasewissel en actuator.
//!
//! Rust-port van `hems/runtime/ev/` (types, policy, actuator, controller).
//! De policy is puur en klokonafhankelijk; de actuator is de enige plek die
//! EV-stroom/fase schrijft via de control-plane.

use crate::runtime::dispatch_command;
use crate::state::AppState;
use chrono::{DateTime, Duration, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    CommandAction, CommandResult, ControlCommand, ControlSource, EvState, HouseState, PlanSlot,
    SafetyStatus,
};
use hems_core::limits::effective_grid_limit_a;
use serde_json::Map;
use std::sync::Arc;

pub const START_MARGIN_A: f64 = 0.5;
pub const STOP_MARGIN_A: f64 = 0.5;
pub const PHASE_UP_FACTOR: f64 = 1.1;
pub const PHASE_DOWN_FACTOR: f64 = 0.7;
pub const CURRENT_DEADBAND_A: f64 = 0.4;
pub const PHASE_MEASURE_GUARD_S: f64 = 60.0;
pub const PHASE_RETRY_S: f64 = 60.0;
pub const PHASE_FAILURE_BACKOFF_S: f64 = 600.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvMode {
    Off,
    Pv,
    MinPv,
    Smart,
    Fast,
}

impl EvMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "off" => Some(Self::Off),
            "pv" => Some(Self::Pv),
            "min_pv" => Some(Self::MinPv),
            "smart" => Some(Self::Smart),
            "fast" => Some(Self::Fast),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Pv => "pv",
            Self::MinPv => "min_pv",
            Self::Smart => "smart",
            Self::Fast => "fast",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargerState {
    Disconnected,
    AuthRequired,
    Ready,
    Charging,
    Fault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvReason {
    Disconnected,
    Fault,
    Off,
    Dlb,
    Fast,
    FastWait,
    TargetReached,
    SmartCharge,
    SmartIdle,
    PvCharge,
    PvMin,
    PvWait,
    PvStop,
    Fuse,
    PhaseSwitch(i64),
    TaskPause,
    TaskLimit,
}

impl EvReason {
    pub fn text(self) -> String {
        match self {
            Self::Disconnected => "niet aangesloten".into(),
            Self::Fault => "laadpaal niet beschikbaar".into(),
            Self::Off => "uit".into(),
            Self::Dlb => "DLB actief".into(),
            Self::Fast => "snel laden: maximaal beschikbaar".into(),
            Self::FastWait => "snel laden: maximaal beschikbaar; wacht op auto".into(),
            Self::TargetReached => "doel-SoC bereikt".into(),
            Self::SmartCharge => "planner: laadblok".into(),
            Self::SmartIdle => "planner: geen laadblok".into(),
            Self::PvCharge => "PV-overschot".into(),
            Self::PvMin => "minimum + PV-overschot".into(),
            Self::PvWait => "wacht op PV-overschot".into(),
            Self::PvStop => "PV-overschot te laag".into(),
            Self::Fuse => "geen ruimte onder de hoofdzekering".into(),
            Self::PhaseSwitch(phases) => format!("fasewissel naar {phases}-fase"),
            Self::TaskPause => "taak: EV gepauzeerd".into(),
            Self::TaskLimit => "taak: stroom begrensd".into(),
        }
    }
}

/// Port van `EvController._apply_task_overrides`: taak-overrides op één plek,
/// de policy zelf blijft puur.
fn apply_task_overrides(
    config: &HemsConfig,
    decision: EvDecision,
    pause: bool,
    max_current: Option<f64>,
) -> EvDecision {
    let Some(current) = decision.current_a else {
        return decision;
    };
    if pause {
        return EvDecision {
            current_a: Some(0.0),
            reason: EvReason::TaskPause,
            ..decision
        };
    }
    if let Some(max_current) = max_current {
        let mut limited = current.min(max_current.max(0.0));
        let minimum = config.ev.min_current_a.max(0.0);
        if limited < minimum - 1e-9 {
            limited = 0.0;
        }
        if limited < current - 1e-9 {
            return EvDecision {
                current_a: Some(limited),
                reason: EvReason::TaskLimit,
                ..decision
            };
        }
    }
    decision
}

#[derive(Debug, Clone)]
pub struct EvSnapshot {
    pub state: ChargerState,
    pub connected: bool,
    pub charging: bool,
    pub current_a: f64,
    pub power_w: f64,
    pub phases: Option<i64>,
    pub phases_measured: bool,
    pub soc_pct: Option<f64>,
    pub target_soc_pct: f64,
}

impl EvSnapshot {
    pub fn from_ev(ev: Option<&EvState>) -> Self {
        let Some(ev) = ev else {
            return Self {
                state: ChargerState::Disconnected,
                connected: false,
                charging: false,
                current_a: 0.0,
                power_w: 0.0,
                phases: None,
                phases_measured: false,
                soc_pct: None,
                target_soc_pct: 80.0,
            };
        };
        let phases_measured = ev
            .extra
            .get("phases_measured")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let phases = if phases_measured && (ev.phases == 1 || ev.phases == 3) {
            Some(ev.phases)
        } else {
            None
        };
        Self {
            state: normalize_charge_state(ev),
            connected: ev.connected,
            charging: ev.charging,
            current_a: ev.current_a,
            power_w: ev.power_w,
            phases,
            phases_measured,
            soc_pct: ev.soc_pct,
            target_soc_pct: if ev.target_soc_pct > 0.0 {
                ev.target_soc_pct
            } else {
                80.0
            },
        }
    }
}

pub fn normalize_charge_state(ev: &EvState) -> ChargerState {
    if !ev.connected {
        return ChargerState::Disconnected;
    }
    let raw = ev
        .extra
        .get("charge_state")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let mapped = match raw.as_str() {
        "disconnected" => Some(ChargerState::Disconnected),
        "auth_required" | "pending_auth" | "plugged_in_pending_auth" => {
            Some(ChargerState::AuthRequired)
        }
        "ready" | "plugged_in_ready" | "vehicle_ready" => Some(ChargerState::Ready),
        "charging" => Some(ChargerState::Charging),
        "fault" => Some(ChargerState::Fault),
        _ => None,
    };
    if let Some(state) = mapped {
        return state;
    }
    let label = ev
        .extra
        .get("status_label")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if label.contains("pending_auth") {
        return ChargerState::AuthRequired;
    }
    if label.contains("fault") {
        return ChargerState::Fault;
    }
    let code = ev.extra.get("status_code").and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|raw| raw.trim().parse().ok()))
    });
    if let Some(code) = code {
        match code {
            1 => return ChargerState::AuthRequired,
            3 | 4 => return ChargerState::Charging,
            0 => return ChargerState::Disconnected,
            _ => {}
        }
    }
    if ev.charging {
        ChargerState::Charging
    } else {
        ChargerState::Ready
    }
}

#[derive(Debug, Clone)]
pub struct EvDecision {
    pub current_a: Option<f64>,
    pub phase: Option<i64>,
    pub reason: EvReason,
    pub state: ChargerState,
}

#[derive(Debug, Default)]
pub struct EvPolicy {
    mode: Option<EvMode>,
    running: bool,
    enable_since: Option<f64>,
    disable_since: Option<f64>,
}

impl EvPolicy {
    pub fn reset(&mut self) {
        self.mode = None;
        self.running = false;
        self.enable_since = None;
        self.disable_since = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn decide(
        &mut self,
        config: &HemsConfig,
        snapshot: &EvSnapshot,
        house: &HouseState,
        plan_slot: Option<&PlanSlot>,
        safety: &SafetyStatus,
        current_phases: i64,
        now: DateTime<Utc>,
    ) -> EvDecision {
        let mode = EvMode::parse(&config.ev.mode).unwrap_or(EvMode::Smart);
        if self.mode != Some(mode) {
            self.mode = Some(mode);
            self.running = false;
            self.enable_since = None;
            self.disable_since = None;
        }
        let decision = |current_a: Option<f64>, phase: Option<i64>, reason: EvReason| EvDecision {
            current_a,
            phase,
            reason,
            state: snapshot.state,
        };
        if snapshot.state == ChargerState::Disconnected {
            return decision(None, None, EvReason::Disconnected);
        }
        if snapshot.state == ChargerState::Fault {
            return decision(None, None, EvReason::Fault);
        }
        if mode == EvMode::Off {
            return decision(Some(0.0), None, EvReason::Off);
        }
        if safety.dlb_active {
            return decision(None, None, EvReason::Dlb);
        }
        let minimum = config.ev.min_current_a.max(0.0);
        let maximum = config
            .ev
            .max_current_a
            .max(minimum)
            .min(max_by_fuse(config, house, current_phases));
        if mode != EvMode::Fast && target_reached(snapshot) {
            return decision(Some(0.0), None, EvReason::TargetReached);
        }
        if snapshot.state == ChargerState::AuthRequired && mode == EvMode::Fast {
            return decision(
                Some((maximum * 10.0).round() / 10.0),
                fixed_phase(config, current_phases),
                EvReason::FastWait,
            );
        }
        // In de overige modi blijft de modus leidend: ook bij wachten op
        // autorisatie moet HEMS een niet-nul stroomlimiet blijven aanbieden.
        if maximum + 1e-6 < minimum {
            return decision(Some(0.0), None, EvReason::Fuse);
        }
        let surplus_w = surplus_w(config, house);
        let voltage = config.ev.voltage_v.max(1.0);
        let phases = current_phases.max(1) as f64;
        let surplus_a = surplus_w / (voltage * phases);
        let phase = desired_phase(config, current_phases, surplus_w, minimum);
        let fixed = fixed_phase(config, current_phases);
        if mode == EvMode::Fast {
            return decision(
                Some((maximum * 10.0).round() / 10.0),
                fixed,
                EvReason::Fast,
            );
        }
        if mode == EvMode::Smart {
            return smart_decision(snapshot, plan_slot, minimum, maximum, fixed, decision);
        }
        if mode == EvMode::MinPv {
            let target = minimum + surplus_a.max(0.0);
            let target = target.min(maximum).max(minimum);
            return decision(
                Some((target * 10.0).round() / 10.0),
                phase,
                EvReason::PvMin,
            );
        }
        // PV-modus met enable/disable-hysterese.
        let timestamp = now.timestamp() as f64;
        if !self.running {
            if surplus_a >= minimum + START_MARGIN_A {
                match self.enable_since {
                    None => self.enable_since = Some(timestamp),
                    Some(since)
                        if timestamp - since >= config.ev.enable_delay_s.max(0.0) =>
                    {
                        self.running = true;
                        self.enable_since = None;
                        self.disable_since = None;
                    }
                    _ => {}
                }
            } else {
                self.enable_since = None;
            }
            if !self.running {
                return decision(Some(0.0), phase, EvReason::PvWait);
            }
        }
        if surplus_a < minimum - STOP_MARGIN_A {
            match self.disable_since {
                None => self.disable_since = Some(timestamp),
                Some(since)
                    if timestamp - since >= config.ev.disable_delay_s.max(0.0) =>
                {
                    self.running = false;
                    self.disable_since = None;
                    self.enable_since = None;
                    return decision(Some(0.0), phase, EvReason::PvStop);
                }
                _ => {}
            }
        } else {
            self.disable_since = None;
        }
        let target = surplus_a.max(minimum).min(maximum);
        decision(
            Some((target * 10.0).round() / 10.0),
            phase,
            EvReason::PvCharge,
        )
    }
}

fn smart_decision<F>(
    _snapshot: &EvSnapshot,
    plan_slot: Option<&PlanSlot>,
    minimum: f64,
    maximum: f64,
    fixed: Option<i64>,
    decision: F,
) -> EvDecision
where
    F: Fn(Option<f64>, Option<i64>, EvReason) -> EvDecision,
{
    let Some(slot) = plan_slot else {
        return decision(Some(0.0), fixed, EvReason::SmartIdle);
    };
    let desired = slot.ev_current_a.max(0.0);
    if desired <= 0.0 {
        return decision(Some(0.0), fixed, EvReason::SmartIdle);
    }
    let target = desired.max(minimum).min(maximum);
    decision(
        Some((target * 10.0).round() / 10.0),
        fixed,
        EvReason::SmartCharge,
    )
}

fn target_reached(snapshot: &EvSnapshot) -> bool {
    match snapshot.soc_pct {
        Some(soc) => soc >= snapshot.target_soc_pct - 0.5,
        None => false,
    }
}

fn max_by_fuse(config: &HemsConfig, house: &HouseState, phases: i64) -> f64 {
    let limit_a = effective_grid_limit_a(config);
    let available_w = (limit_a
        * config.grid.phases.max(1) as f64
        * config.grid.voltage_v.max(1.0)
        - house.baseload_w.max(0.0))
        .max(0.0);
    available_w
        / (config.ev.voltage_v.max(1.0) * phases.max(1) as f64)
}

fn surplus_w(config: &HemsConfig, house: &HouseState) -> f64 {
    let pv = house.pv_power_w.max(0.0);
    let baseload = house.baseload_w.max(0.0);
    if pv > 0.0 {
        let mut available = pv - baseload;
        if config.ev.pv_priority == "battery_first" {
            if let Some(battery) = &house.battery {
                available -= battery.power_w.max(0.0);
            }
        }
        return available.max(0.0);
    }
    if let Some(meter) = &house.meter {
        let export = (-meter.net_power_w()).max(0.0);
        let discharge = house
            .battery
            .as_ref()
            .map(|battery| (-battery.power_w).max(0.0))
            .unwrap_or(0.0);
        return (export - discharge).max(0.0);
    }
    0.0
}

fn fixed_phase(config: &HemsConfig, current_phases: i64) -> Option<i64> {
    if !config.ev.switch_phases {
        return None;
    }
    let configured = config.ev.phases;
    if configured != 1 && configured != 3 {
        return None;
    }
    if current_phases != 1 && current_phases != 3 {
        return None;
    }
    if configured != current_phases {
        Some(configured)
    } else {
        None
    }
}

fn desired_phase(
    config: &HemsConfig,
    current_phases: i64,
    surplus_w: f64,
    minimum: f64,
) -> Option<i64> {
    let mode = EvMode::parse(&config.ev.mode)?;
    if mode != EvMode::Pv && mode != EvMode::MinPv {
        return None;
    }
    if !config.ev.switch_phases || (current_phases != 1 && current_phases != 3) {
        return None;
    }
    let threshold_w = minimum * config.ev.voltage_v.max(1.0) * 3.0;
    if current_phases == 1 && surplus_w >= threshold_w * PHASE_UP_FACTOR {
        return Some(3);
    }
    if current_phases == 3 && surplus_w < threshold_w * PHASE_DOWN_FACTOR {
        return Some(1);
    }
    None
}

// ---------------------------------------------------------------------------
// Actuator en controller
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct EvActuator {
    last_current: Option<f64>,
    known_phases: Option<i64>,
    phase_guard_until: f64,
    phase_retry_at: f64,
}

impl EvActuator {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn known_phases(&self) -> Option<i64> {
        self.known_phases
    }
    pub fn measurement_locked(&self, now: f64) -> bool {
        now < self.phase_guard_until
    }
    pub fn update_phases(&mut self, phases: Option<i64>, now: f64) {
        if matches!(phases, Some(1) | Some(3)) && !self.measurement_locked(now) {
            self.known_phases = phases;
        }
    }
    fn normalize(target: f64, min_current: f64, max_current: f64) -> f64 {
        let value = max_current.max(min_current).min(target.max(min_current));
        if value > 0.0 && value < min_current {
            min_current
        } else {
            value
        }
    }
}

pub struct EvController {
    policy: EvPolicy,
    actuator: EvActuator,
    status_reason: String,
}

impl Default for EvController {
    fn default() -> Self {
        Self::new()
    }
}

impl EvController {
    pub fn new() -> Self {
        Self {
            policy: EvPolicy::default(),
            actuator: EvActuator::default(),
            status_reason: String::new(),
        }
    }

    pub fn reset(&mut self) {
        self.policy.reset();
        self.actuator.reset();
        self.status_reason.clear();
    }

    /// Eén regelstap: lees de huisstatus, bepaal de beslissing en schrijf via
    /// de control-plane.
    pub async fn tick(&mut self, state: &Arc<AppState>) -> EvDecision {
        let (config, house, plan, safety) = {
            let core = state.core.read().await;
            (
                core.config.clone(),
                core.house.clone(),
                core.plan.clone(),
                core.safety_status.clone(),
            )
        };
        let now = Utc::now();
        let timestamp = now.timestamp() as f64;
        let snapshot = EvSnapshot::from_ev(house.ev.as_ref());
        self.actuator.update_phases(snapshot.phases, timestamp);
        let configured_phases = config.ev.phases.clamp(1, 3);
        let current_phases = if self.actuator.measurement_locked(timestamp) {
            self.actuator
                .known_phases()
                .unwrap_or(configured_phases)
        } else {
            snapshot
                .phases
                .or(self.actuator.known_phases())
                .unwrap_or(configured_phases)
        };
        let plan_slot = plan
            .as_ref()
            .and_then(|plan| plan.slots.iter().find(|slot| slot.start <= now && now < slot.end));
        let decision = self.policy.decide(
            &config,
            &snapshot,
            &house,
            plan_slot,
            &safety,
            current_phases,
            now,
        );
        let overrides = state.tasks.lock().await.step.overrides.clone();
        let decision = apply_task_overrides(
            &config,
            decision,
            overrides.ev_pause,
            overrides.ev_max_current_a,
        );
        self.apply(state, &decision, &snapshot, &config, now, timestamp)
            .await;
        self.status_reason = status_reason(&decision);
        state.core.write().await.ev_status_reason = self.status_reason.clone();
        decision
    }

    async fn apply(
        &mut self,
        state: &Arc<AppState>,
        decision: &EvDecision,
        snapshot: &EvSnapshot,
        config: &HemsConfig,
        now: DateTime<Utc>,
        timestamp: f64,
    ) {
        let minimum = config.ev.min_current_a.max(0.0);
        let maximum = config.ev.max_current_a.max(minimum);
        if let Some(target_phase) = decision.phase {
            if !self.actuator.measurement_locked(timestamp) {
                if let Some(current) =
                    self.switch_phase(state, target_phase, snapshot, minimum, config, now, timestamp)
                        .await
                {
                    let _ = current;
                    return;
                }
            }
        }
        let Some(target) = decision.current_a else {
            // Veiligheid (DLB) is eigenaar; volgende ronde opnieuw synchroniseren.
            self.actuator.last_current = None;
            return;
        };
        if target <= 0.0 {
            if self
                .actuator
                .last_current
                .map(|last| last > 0.1)
                .unwrap_or(true)
            {
                let _ = write_ev_current(state, 0.0, &decision.reason.text(), config, now).await;
                self.actuator.last_current = Some(0.0);
            }
            return;
        }
        let target = EvActuator::normalize(target, minimum, maximum);
        let actual = snapshot.current_a.max(0.0);
        let starting = self
            .actuator
            .last_current
            .map(|last| last <= 0.1)
            .unwrap_or(true);
        if starting && actual <= 0.1 && target > minimum {
            // Een sessie begint altijd op de minimumstroom; volgende ronde
            // schaalt pas op naar het doel.
            let result = write_ev_current(state, minimum, &decision.reason.text(), config, now).await;
            if result.ok {
                self.actuator.last_current = Some(minimum);
            }
            return;
        }
        let should_write = self
            .actuator
            .last_current
            .map(|last| (target - last).abs() >= CURRENT_DEADBAND_A)
            .unwrap_or(true);
        if should_write {
            let result = write_ev_current(state, target, &decision.reason.text(), config, now).await;
            if result.ok {
                self.actuator.last_current = Some(target);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn switch_phase(
        &mut self,
        state: &Arc<AppState>,
        target_phase: i64,
        snapshot: &EvSnapshot,
        minimum: f64,
        config: &HemsConfig,
        now: DateTime<Utc>,
        timestamp: f64,
    ) -> Option<f64> {
        let target_phase = if target_phase >= 3 { 3 } else { 1 };
        let current = snapshot.phases.or(self.actuator.known_phases);
        if current == Some(target_phase) {
            self.actuator.known_phases = Some(target_phase);
            return None;
        }
        if timestamp < self.actuator.phase_retry_at {
            return None;
        }
        let reason = EvReason::PhaseSwitch(target_phase).text();
        let active = self
            .actuator
            .last_current
            .unwrap_or(0.0)
            .max(snapshot.current_a.max(0.0));
        if active > minimum + 0.1 {
            let result = write_ev_current(state, minimum, &reason, config, now).await;
            if !result.ok {
                self.actuator.phase_retry_at = timestamp + PHASE_FAILURE_BACKOFF_S;
                return None;
            }
            self.actuator.last_current = Some(minimum);
        }
        let result = write_ev_phases(state, target_phase, &reason, config, now).await;
        if result.ok {
            self.actuator.known_phases = Some(target_phase);
            self.actuator.phase_guard_until = timestamp + PHASE_MEASURE_GUARD_S;
            self.actuator.phase_retry_at = timestamp + PHASE_RETRY_S;
            if let Some(last) = self.actuator.last_current {
                if last > 0.0 {
                    return Some(last);
                }
            }
            return None;
        }
        // Fasekeuze niet ondersteund of mislukt: lang niet opnieuw proberen en
        // gewoon de stroom blijven volgen.
        self.actuator.known_phases = None;
        self.actuator.phase_retry_at = timestamp + PHASE_FAILURE_BACKOFF_S;
        None
    }
}

fn status_reason(decision: &EvDecision) -> String {
    let reason = decision.reason.text();
    if decision.state == ChargerState::AuthRequired
        && decision.current_a.unwrap_or(0.0) > 0.0
        && !reason.contains("wacht op auto")
    {
        return format!("{reason}; wacht op auto");
    }
    reason
}

async fn write_ev_current(
    state: &Arc<AppState>,
    current_a: f64,
    reason: &str,
    config: &HemsConfig,
    now: DateTime<Utc>,
) -> CommandResult {
    let valid_for = (config.ev.control_interval_s.max(2.0) * 2.0).max(10.0);
    let command = ControlCommand {
        asset_id: config.ev.asset_id.clone(),
        action: CommandAction::SetCurrent,
        value: Some((current_a * 10.0).round() / 10.0),
        mode: "setpoint".into(),
        payload: Map::new(),
        source: ControlSource::Optimizer,
        reason: reason.to_string(),
        valid_until: Some(now + Duration::seconds(valid_for as i64)),
        created_at: now,
        command_id: String::new(),
    };
    dispatch_command(state, &command).await
}

async fn write_ev_phases(
    state: &Arc<AppState>,
    phases: i64,
    reason: &str,
    config: &HemsConfig,
    now: DateTime<Utc>,
) -> CommandResult {
    let valid_for = (config.ev.control_interval_s.max(2.0) * 2.0).max(10.0);
    let command = ControlCommand {
        asset_id: config.ev.asset_id.clone(),
        action: CommandAction::SetPhaseMode,
        value: Some(phases as f64),
        mode: "setpoint".into(),
        payload: Map::new(),
        source: ControlSource::Optimizer,
        reason: reason.to_string(),
        valid_until: Some(now + Duration::seconds(valid_for as i64)),
        created_at: now,
        command_id: String::new(),
    };
    dispatch_command(state, &command).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hems_core::domain::{BatteryState, MeasurementQuality, MeterReading};

    fn config(mode: &str) -> HemsConfig {
        let mut config = HemsConfig::default();
        config.ev.mode = mode.into();
        config.ev.min_current_a = 6.0;
        config.ev.max_current_a = 16.0;
        config.ev.phases = 3;
        config.ev.voltage_v = 230.0;
        config.ev.enable_delay_s = 10.0;
        config.ev.disable_delay_s = 10.0;
        config.ev.switch_phases = false;
        config.grid.fuse_a = 25.0;
        config.grid.safety_margin_a = 1.0;
        config.grid.phases = 3;
        config.grid.voltage_v = 230.0;
        config
    }

    fn snapshot(state: ChargerState, soc: Option<f64>) -> EvSnapshot {
        EvSnapshot {
            state,
            connected: state != ChargerState::Disconnected,
            charging: state == ChargerState::Charging,
            current_a: 0.0,
            power_w: 0.0,
            phases: None,
            phases_measured: false,
            soc_pct: soc,
            target_soc_pct: 80.0,
        }
    }

    fn house_with_pv(pv_w: f64, baseload_w: f64) -> HouseState {
        HouseState {
            pv_power_w: pv_w,
            baseload_w,
            ..Default::default()
        }
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2027-01-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn off_and_disconnected_and_fault() {
        let mut policy = EvPolicy::default();
        let cfg = config("off");
        let safety = SafetyStatus::default();
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, None),
            &house_with_pv(0.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::Off);
        assert_eq!(d.current_a, Some(0.0));
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Disconnected, None),
            &house_with_pv(0.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::Disconnected);
        assert_eq!(d.current_a, None);
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Fault, None),
            &house_with_pv(0.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::Fault);
    }

    #[test]
    fn fast_charges_to_maximum_and_waits_on_auth() {
        let mut policy = EvPolicy::default();
        let cfg = config("fast");
        let safety = SafetyStatus::default();
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, None),
            &house_with_pv(0.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::Fast);
        assert_eq!(d.current_a, Some(16.0));
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::AuthRequired, None),
            &house_with_pv(0.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::FastWait);
        assert_eq!(d.current_a, Some(16.0));
    }

    #[test]
    fn smart_follows_plan_slot_and_stops_without_plan() {
        let mut policy = EvPolicy::default();
        let cfg = config("smart");
        let safety = SafetyStatus::default();
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house_with_pv(0.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::SmartIdle);
        assert_eq!(d.current_a, Some(0.0));
        let mut slot = PlanSlot {
            start: now() - Duration::minutes(5),
            end: now() + Duration::minutes(5),
            ..default_slot()
        };
        slot.ev_current_a = 10.0;
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house_with_pv(0.0, 0.0),
            Some(&slot),
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::SmartCharge);
        assert_eq!(d.current_a, Some(10.0));
        slot.ev_current_a = 2.0; // onder minimum → minimumstroom
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house_with_pv(0.0, 0.0),
            Some(&slot),
            &safety,
            3,
            now(),
        );
        assert_eq!(d.current_a, Some(6.0));
    }

    fn default_slot() -> PlanSlot {
        PlanSlot {
            start: now(),
            end: now() + Duration::minutes(15),
            grid_import_w: 0.0,
            grid_export_w: 0.0,
            battery_charge_w: 0.0,
            battery_discharge_w: 0.0,
            battery_mode: "setpoint".into(),
            battery_reason: String::new(),
            ev_power_w: 0.0,
            ev_current_a: 0.0,
            ev_connected: true,
            hp_power_w: 0.0,
            hp_on: false,
            curtail_w: 0.0,
            soc_pct: None,
            ev_soc_pct: None,
            baseload_w: 0.0,
            pv_w: 0.0,
            price_import_eur_kwh: 0.2,
            price_export_eur_kwh: 0.05,
            cost_eur: 0.0,
            reason: hems_core::domain::PlanReason::Idle,
        }
    }

    #[test]
    fn target_soc_reached_stops_non_fast_modes() {
        let cfg = config("pv");
        let safety = SafetyStatus::default();
        for mode in ["pv", "min_pv", "smart"] {
            let mut policy = EvPolicy::default();
            let mut cfg = cfg.clone();
            cfg.ev.mode = mode.into();
            let d = policy.decide(
                &cfg,
                &snapshot(ChargerState::Ready, Some(80.0)),
                &house_with_pv(5000.0, 100.0),
                None,
                &safety,
                3,
                now(),
            );
            assert_eq!(d.reason, EvReason::TargetReached, "mode {mode}");
            assert_eq!(d.current_a, Some(0.0));
        }
    }

    #[test]
    fn pv_hysteresis_starts_after_enable_delay_and_stops_after_disable_delay() {
        let mut policy = EvPolicy::default();
        let cfg = config("pv");
        let safety = SafetyStatus::default();
        // 5000 W PV - 500 W basislast = 4500 W ≈ 6,52 A (1-fase? 3-fase: 6,52 A)
        let mut house = house_with_pv(5000.0, 500.0);
        let start = now();
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house,
            None,
            &safety,
            3,
            start,
        );
        assert_eq!(d.reason, EvReason::PvWait);
        assert_eq!(d.current_a, Some(0.0));
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house,
            None,
            &safety,
            3,
            start + Duration::seconds(9),
        );
        assert_eq!(d.reason, EvReason::PvWait);
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house,
            None,
            &safety,
            3,
            start + Duration::seconds(10),
        );
        assert_eq!(d.reason, EvReason::PvCharge);
        assert_eq!(d.current_a, Some(6.5));
        // PV valt weg: nog even laden, daarna stoppen.
        house = house_with_pv(600.0, 500.0);
        let t1 = start + Duration::seconds(20);
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house,
            None,
            &safety,
            3,
            t1,
        );
        assert_eq!(d.reason, EvReason::PvCharge);
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house,
            None,
            &safety,
            3,
            t1 + Duration::seconds(9),
        );
        assert_eq!(d.reason, EvReason::PvCharge);
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house,
            None,
            &safety,
            3,
            t1 + Duration::seconds(10),
        );
        assert_eq!(d.reason, EvReason::PvStop);
        assert_eq!(d.current_a, Some(0.0));
    }

    #[test]
    fn min_pv_always_offers_minimum_plus_surplus() {
        let mut policy = EvPolicy::default();
        let cfg = config("min_pv");
        let safety = SafetyStatus::default();
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house_with_pv(0.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::PvMin);
        assert_eq!(d.current_a, Some(6.0));
        // 2300 W overschot bij 3 fasen = 3,33 A → 9,3 A
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house_with_pv(2300.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.current_a, Some(9.3));
    }

    #[test]
    fn fuse_limit_can_block_charging() {
        let mut policy = EvPolicy::default();
        let mut cfg = config("fast");
        cfg.grid.fuse_a = 10.0;
        cfg.grid.safety_margin_a = 1.0;
        let safety = SafetyStatus::default();
        // 9 A * 3 * 230 = 6210 W; basislast 6900 W → geen ruimte.
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, None),
            &house_with_pv(0.0, 6900.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::Fuse);
        assert_eq!(d.current_a, Some(0.0));
    }

    #[test]
    fn dlb_takes_ownership_without_command() {
        let mut policy = EvPolicy::default();
        let cfg = config("fast");
        let mut safety = SafetyStatus::default();
        safety.dlb_active = true;
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Charging, None),
            &house_with_pv(0.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        assert_eq!(d.reason, EvReason::Dlb);
        assert_eq!(d.current_a, None);
    }

    #[test]
    fn phase_switching_up_and_down_in_pv_mode() {
        let mut policy = EvPolicy::default();
        let mut cfg = config("pv");
        cfg.ev.switch_phases = true;
        cfg.ev.enable_delay_s = 0.0;
        let safety = SafetyStatus::default();
        // Drempel 6 A * 230 V * 3 = 4140 W; omhoog bij 4554 W.
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house_with_pv(5000.0, 0.0),
            None,
            &safety,
            1,
            now(),
        );
        assert_eq!(d.phase, Some(3));
        // Omlaag bij minder dan 0,7 * 4140 = 2898 W (3-fase).
        let d = policy.decide(
            &cfg,
            &snapshot(ChargerState::Ready, Some(40.0)),
            &house_with_pv(2000.0, 0.0),
            None,
            &safety,
            3,
            now(),
        );
        // Eerst draait de PV-hysterese nog: running was net true.
        assert_eq!(d.phase, Some(1));
    }

    #[test]
    fn surplus_uses_meter_export_when_no_pv_and_honours_battery_priority() {
        let cfg = config("pv");
        let mut house = house_with_pv(0.0, 0.0);
        house.meter = Some(MeterReading {
            power_export_w: 3000.0,
            power_import_w: 0.0,
            quality: MeasurementQuality::Good,
            ..Default::default()
        });
        assert!((surplus_w(&cfg, &house) - 3000.0).abs() < 1e-6);
        house.battery = Some(BatteryState {
            power_w: -1000.0,
            ..Default::default()
        });
        // Ontladen van de accu telt niet als PV-overschot.
        assert!((surplus_w(&cfg, &house) - 2000.0).abs() < 1e-6);
        let mut battery_house = house_with_pv(5000.0, 500.0);
        battery_house.battery = Some(BatteryState {
            power_w: 1000.0,
            ..Default::default()
        });
        let mut cfg_battery = cfg.clone();
        cfg_battery.ev.pv_priority = "battery_first".into();
        assert!((surplus_w(&cfg_battery, &battery_house) - 3500.0).abs() < 1e-6);
    }

    #[test]
    fn actuator_phase_guard_blocks_measurement_and_retry() {
        let mut actuator = EvActuator::default();
        actuator.phase_guard_until = 100.0;
        assert!(actuator.measurement_locked(50.0));
        actuator.update_phases(Some(3), 50.0);
        assert_eq!(actuator.known_phases(), None);
        actuator.update_phases(Some(3), 100.0);
        assert_eq!(actuator.known_phases(), Some(3));
        assert!(!actuator.measurement_locked(100.0));
    }

    #[test]
    fn snapshot_detects_auth_and_measured_phases() {
        let mut ev = EvState {
            asset_id: "ev".into(),
            connected: true,
            phases: 3,
            ..Default::default()
        };
        ev.extra.insert("status_code".into(), serde_json::json!(1));
        let snapshot = EvSnapshot::from_ev(Some(&ev));
        assert_eq!(snapshot.state, ChargerState::AuthRequired);
        assert_eq!(snapshot.phases, None);
        ev.extra
            .insert("phases_measured".into(), serde_json::json!(true));
        let snapshot = EvSnapshot::from_ev(Some(&ev));
        assert_eq!(snapshot.phases, Some(3));
    }

    #[test]
    fn task_overrides_pause_limit_and_respect_minimum() {
        let cfg = config("fast");
        let decision = EvDecision {
            current_a: Some(10.0),
            phase: None,
            reason: EvReason::Fast,
            state: ChargerState::Charging,
        };
        // Pauzeren wint van alles.
        let paused = apply_task_overrides(&cfg, decision.clone(), true, Some(8.0));
        assert_eq!(paused.current_a, Some(0.0));
        assert_eq!(paused.reason, EvReason::TaskPause);
        assert_eq!(paused.reason.text(), "taak: EV gepauzeerd");
        // Begrenzen tot 8 A.
        let limited = apply_task_overrides(&cfg, decision.clone(), false, Some(8.0));
        assert_eq!(limited.current_a, Some(8.0));
        assert_eq!(limited.reason, EvReason::TaskLimit);
        assert_eq!(limited.reason.text(), "taak: stroom begrensd");
        // Onder de minimumstroom (6 A) wordt 0 A.
        let below = apply_task_overrides(&cfg, decision.clone(), false, Some(3.0));
        assert_eq!(below.current_a, Some(0.0));
        // Een ruimer maximum laat de policy-beslissing ongemoeid.
        let unchanged = apply_task_overrides(&cfg, decision.clone(), false, Some(20.0));
        assert_eq!(unchanged.current_a, Some(10.0));
        assert_eq!(unchanged.reason, EvReason::Fast);
        // Zonder stroombeslissing (DLB/uit) doet de override niets.
        let none = EvDecision {
            current_a: None,
            ..decision
        };
        let unchanged = apply_task_overrides(&cfg, none, true, Some(8.0));
        assert_eq!(unchanged.current_a, None);
    }
}
