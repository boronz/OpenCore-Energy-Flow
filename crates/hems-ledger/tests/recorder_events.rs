//! Gedragstests voor EV-sessie-events in het grootboek — port van de
//! sessiedelen in `tests/test_ledger.py`.

use chrono::{TimeZone, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::SessionStatus;
use hems_ledger::{Database, LedgerRecorder, LedgerStore};
use serde_json::json;

fn setup() -> (std::sync::Arc<LedgerStore>, LedgerRecorder) {
    let db = std::sync::Arc::new(Database::open("sqlite:///:memory:").unwrap());
    let store = std::sync::Arc::new(LedgerStore::new(db));
    let recorder = LedgerRecorder::new(store.clone(), HemsConfig::default());
    (store, recorder)
}

#[test]
fn ev_session_lifecycle_started_meter_stopped() {
    let (store, mut recorder) = setup();
    let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 18, 0, 0).unwrap();

    // Start.
    recorder
        .handle_event(
            "ev_session_started",
            "ev_charger",
            t0,
            &json!({"session_id": "s1", "meter_start_kwh": 100.0, "tag": "kaart1", "vehicle": "ID.4"}),
        )
        .unwrap();
    let session = store.get_ev_session("s1").unwrap().expect("sessie s1");
    assert_eq!(session.status, SessionStatus::Active);
    assert_eq!(session.start_meter_kwh, Some(100.0));
    assert_eq!(session.tag, "kaart1");

    // Meterstand halverwege.
    recorder
        .handle_event(
            "ev_meter",
            "ev_charger",
            t0 + chrono::Duration::minutes(30),
            &json!({"session_id": "s1", "meter_kwh": 105.5, "power_w": 7000.0, "soc_pct": 45.0}),
        )
        .unwrap();
    let session = store.get_ev_session("s1").unwrap().unwrap();
    assert!((session.energy_kwh - 5.5).abs() < 1e-9);

    // Stop.
    recorder
        .handle_event(
            "ev_session_stopped",
            "ev_charger",
            t0 + chrono::Duration::minutes(60),
            &json!({"session_id": "s1", "meter_stop_kwh": 108.0}),
        )
        .unwrap();
    let session = store.get_ev_session("s1").unwrap().unwrap();
    assert_eq!(session.status, SessionStatus::Completed);
    assert!(session.ended_at.is_some());
    assert!((session.energy_kwh - 8.0).abs() < 1e-9);
}

#[test]
fn ev_session_resumes_within_merge_gap() {
    let (store, mut recorder) = setup();
    let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 18, 0, 0).unwrap();

    recorder
        .handle_event(
            "ev_session_started",
            "ev_charger",
            t0,
            &json!({"session_id": "eerste", "meter_start_kwh": 10.0}),
        )
        .unwrap();
    recorder
        .handle_event(
            "ev_session_stopped",
            "ev_charger",
            t0 + chrono::Duration::minutes(5),
            &json!({"session_id": "eerste", "meter_stop_kwh": 12.0}),
        )
        .unwrap();

    // Nieuwe sessie-id binnen de samenvoegkuil (standaard 600 s): hergebruik.
    recorder
        .handle_event(
            "ev_session_started",
            "ev_charger",
            t0 + chrono::Duration::minutes(8),
            &json!({"session_id": "tweede"}),
        )
        .unwrap();
    let resumed = store.get_ev_session("eerste").unwrap().unwrap();
    assert_eq!(resumed.status, SessionStatus::Active);
    assert!(resumed.ended_at.is_none());
    assert!(resumed.notes.contains("hervat"));
    // Het alias koppelt "tweede" aan de hervatte sessie.
    let _ = store;
}

#[test]
fn ev_meter_wh_fallback_converts_to_kwh() {
    let (store, mut recorder) = setup();
    let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 18, 0, 0).unwrap();
    recorder
        .handle_event(
            "ev_session_started",
            "ev_charger",
            t0,
            &json!({"session_id": "s2", "meter_start_kwh": 0.0}),
        )
        .unwrap();
    recorder
        .handle_event(
            "ev_meter",
            "ev_charger",
            t0 + chrono::Duration::minutes(10),
            &json!({"session_id": "s2", "meter_wh": 3500.0}),
        )
        .unwrap();
    let session = store.get_ev_session("s2").unwrap().unwrap();
    assert!((session.energy_kwh - 3.5).abs() < 1e-9);
}

#[test]
fn unknown_event_kind_is_ignored() {
    let (_store, mut recorder) = setup();
    let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 18, 0, 0).unwrap();
    recorder
        .handle_event("state", "pv", t0, &json!({"power_w": 100.0}))
        .unwrap();
    // Geen sessies aangemaakt.
}

/// Regressietest: `save_prices` en `save_plan` roepen na hun transactie
/// `set_setting` aan, wat dezelfde database-mutex opnieuw vergrendelt. Als de
/// conn-guard niet eerder valt, hangen deze methoden voor altijd (de test
/// time-out hieronder vangt dat af).
#[test]
fn save_prices_and_save_plan_do_not_deadlock() {
    let db = std::sync::Arc::new(Database::open("sqlite:///:memory:").unwrap());
    let store = std::sync::Arc::new(LedgerStore::new(db));

    let (tx, rx): (std::sync::mpsc::Sender<bool>, std::sync::mpsc::Receiver<bool>) =
        std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // Prijzenserie met twee sloten.
        let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let slot = |start: chrono::DateTime<Utc>, end: chrono::DateTime<Utc>, imp: f64, exp: f64| {
            hems_core::domain::PriceSlot {
                start,
                end,
                import_eur_kwh: imp,
                export_eur_kwh: exp,
                market_eur_kwh: None,
                components: Default::default(),
                source: hems_core::domain::PriceSource::Fallback,
                saldering: false,
                confidence: 1.0,
            }
        };
        let series = hems_core::domain::PriceSeries::new(
            vec![
                slot(t0, t0 + chrono::Duration::minutes(30), 0.30, 0.05),
                slot(t0 + chrono::Duration::minutes(30), t0 + chrono::Duration::hours(1), 0.35, 0.06),
            ],
            hems_core::domain::PriceSource::Fallback,
        )
        .unwrap();
        store.save_prices(&series).unwrap();

        // Een minimal plan opslaan (schema-toereikend).
        let plan = hems_core::domain::Plan {
            plan_id: "test-plan".to_string(),
            created_at: t0,
            strategy: hems_core::domain::StrategyName::CostMinimization,
            horizon_start: t0,
            horizon_end: t0 + chrono::Duration::hours(1),
            slots: Vec::new(),
            objective_eur: 1.0,
            solver: "test".to_string(),
            solve_ms: 1.0,
            feasible: true,
            warnings: Vec::new(),
        };
        store.save_plan(&plan).unwrap();
        let _ = tx.send(true);
    });

    assert!(
        rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
        "save_prices/save_plan bleef hangen (mutex-deadlock)"
    );
}