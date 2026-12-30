//! Gedragstests voor de veiligheidsregelaar — port van de safety-cases in
//! `tests/test_runtime.py`.

use chrono::{TimeZone, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{
    AssetKind, AssetState, CommandAction, ControlSource, EvState, MeterReading, SafetyStatus,
};
use hems_safety::{CommandGate, DeadmanSwitch, SafetyController, DLB_TRIGGER_MARGIN_A};

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
}

fn meter(now: chrono::DateTime<Utc>, l1: f64, l2: f64, l3: f64) -> MeterReading {
    MeterReading {
        ts: now,
        received_ts: Some(now),
        current_l1_a: l1,
        current_l2_a: l2,
        current_l3_a: l3,
        quality: hems_core::domain::MeasurementQuality::Good,
        ..Default::default()
    }
}

fn ev(current_a: f64) -> EvState {
    EvState {
        connected: true,
        charging: current_a > 0.0,
        current_a,
        ..Default::default()
    }
}

#[test]
fn below_limit_no_commands() {
    let config = HemsConfig::default();
    let mut controller = SafetyController::new(config);
    let now = utc(2026, 6, 1, 12, 0, 0);
    let (status, commands) = controller.evaluate(
        Some(&meter(now, 10.0, 10.0, 10.0)),
        Some(&ev(8.0)),
        None,
        None,
        Some(now),
    );
    assert!(commands.is_empty());
    assert!(!status.dlb_active);
    assert!(!status.tripped);
}

#[test]
fn dlb_reduces_ev_current_above_limit() {
    let mut config = HemsConfig::default();
    config.grid.fuse_a = 25.0;
    config.safety.dlb_overload_delay_s = 0.0;
    config.safety.ev_feedback_settle_s = 0.0;
    let mut controller = SafetyController::new(config);
    let now = utc(2026, 6, 1, 12, 0, 0);
    // 27 A op L1: boven de DLB-grens (25,5) maar onder de noodafschakeling (27?
    // cutoff = fuse + 2 = 27; gebruik 26,5 om onder de cutoff te blijven).
    let (status, commands) = controller.evaluate(
        Some(&meter(now, 26.5, 10.0, 10.0)),
        Some(&ev(10.0)),
        None,
        None,
        Some(now),
    );
    assert!(status.dlb_active);
    assert!(!status.emergency_active);
    // Met delay 0 en settle 0 moet er direct een EV-commando komen.
    assert!(!commands.is_empty(), "DLB moet EV-stroom verlagen");
    let command = &commands[0];
    assert_eq!(command.action, CommandAction::SetCurrent);
    assert_eq!(command.source, ControlSource::Safety);
    let target = command.value.unwrap();
    assert!(target < 10.0, "EV-stroom moet omlaag: {target}");
    assert!(target >= 0.0);
}

#[test]
fn dlb_deadband_does_not_pendulum() {
    let config = HemsConfig::default();
    let mut controller = SafetyController::new(config);
    let now = utc(2026, 6, 1, 12, 0, 0);
    // Net boven de grens maar binnen de dode band (0,5 A): geen ingreep.
    let limit = 25.5;
    let (status, commands) = controller.evaluate(
        Some(&meter(now, limit + 0.3, 5.0, 5.0)),
        Some(&ev(8.0)),
        None,
        None,
        Some(now),
    );
    assert!(commands.is_empty());
    assert!(!status.dlb_active);
    let _ = DLB_TRIGGER_MARGIN_A;
}

#[test]
fn emergency_cutoff_sets_ev_and_battery_to_zero() {
    let mut config = HemsConfig::default();
    config.grid.fuse_a = 25.0;
    config.safety.dlb_overload_delay_s = 0.0;
    let mut controller = SafetyController::new(config);
    let now = utc(2026, 6, 1, 12, 0, 0);
    // 28 A: boven de noodafschakeling (27 A).
    let (status, commands) = controller.evaluate(
        Some(&meter(now, 28.0, 10.0, 10.0)),
        Some(&ev(10.0)),
        None,
        None,
        Some(now),
    );
    assert!(status.emergency_active);
    assert_eq!(status.recovery_phase, "wait");
    assert!(commands.iter().any(|c| c.action == CommandAction::SetCurrent && c.value == Some(0.0)));
}

#[test]
fn stale_meter_waits_for_fresh_reading() {
    let config = HemsConfig::default();
    let mut controller = SafetyController::new(config);
    let now = utc(2026, 6, 1, 12, 0, 0);
    let mut reading = meter(now, 30.0, 30.0, 30.0);
    reading.quality = hems_core::domain::MeasurementQuality::Stale;
    let (status, commands) = controller.evaluate(
        Some(&reading),
        Some(&ev(10.0)),
        None,
        None,
        Some(now),
    );
    assert!(commands.is_empty());
    assert_eq!(status.last_action, "Wacht op eerste verse CT-meting.");
}

#[test]
fn recovery_completes_after_current_drops() {
    let mut config = HemsConfig::default();
    config.grid.fuse_a = 25.0;
    config.safety.emergency_release_s = 1.0;
    config.safety.recovery_ev_min_s = 1.0;
    config.safety.recovery_ev_step_s = 0.5;
    let mut controller = SafetyController::new(config);
    let mut now = utc(2026, 6, 1, 12, 0, 0);
    // Eerste noodafschakeling.
    let (_, _) = controller.evaluate(
        Some(&meter(now, 28.0, 10.0, 10.0)),
        Some(&ev(10.0)),
        None,
        None,
        Some(now),
    );
    // Stroom zakt onder release (26 A); na de wachttijd begint herstel.
    for _ in 0..10 {
        now = now + chrono::Duration::seconds(1);
        let (status, _) = controller.evaluate(
            Some(&meter(now, 20.0, 10.0, 10.0)),
            Some(&ev(0.0)),
            None,
            None,
            Some(now),
        );
        if !status.emergency_active && status.recovery_phase.is_empty() {
            break;
        }
    }
    let (status, _) = controller.evaluate(
        Some(&meter(now, 20.0, 10.0, 10.0)),
        Some(&ev(0.0)),
        None,
        None,
        Some(now),
    );
    assert!(!status.emergency_active, "herstel moet voltooid zijn");
}

#[test]
fn command_gate_throttles_and_hysteresis() {
    let now = utc(2026, 6, 1, 12, 0, 0);
    let mut gate = CommandGate::new(30.0, 0.1, 120);
    assert!(gate.allow("dev", "set_power", 1000.0, now, false));
    // Binnen de hysteresis: geweigerd.
    assert!(!gate.allow("dev", "set_power", 1000.05, now + chrono::Duration::seconds(1), false));
    // Binnen de minimum-interval: geweigerd.
    assert!(!gate.allow("dev", "set_power", 2000.0, now + chrono::Duration::seconds(5), false));
    // Na de minimum-interval: toegestaan.
    assert!(gate.allow("dev", "set_power", 2000.0, now + chrono::Duration::seconds(31), false));
}

#[test]
fn deadman_triggers_after_timeout() {
    let now = utc(2026, 6, 1, 12, 0, 0);
    let mut deadman = DeadmanSwitch::new(30, true);
    deadman.touch(Some(now));
    let (triggered, status) = deadman.check(Some(now + chrono::Duration::seconds(10)));
    assert!(!triggered);
    assert!(status.ok);
    let (triggered, status) = deadman.check(Some(now + chrono::Duration::seconds(31)));
    assert!(triggered);
    assert!(!status.ok);
    assert!(deadman.triggered());
    deadman.touch(Some(now + chrono::Duration::seconds(32)));
    assert!(!deadman.triggered());
}

#[test]
fn disabled_deadman_never_triggers() {
    let now = utc(2026, 6, 1, 12, 0, 0);
    let mut deadman = DeadmanSwitch::new(30, false);
    deadman.touch(Some(now));
    let (triggered, _) = deadman.check(Some(now + chrono::Duration::seconds(3600)));
    assert!(!triggered);
}