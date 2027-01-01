//! Gedragstests voor de taken-evaluator (port van `context.py`, `evaluate.py`
//! en `evaluator.py`).

use chrono::{DateTime, TimeZone, Timelike, Utc};
use chrono_tz::Europe::Amsterdam;
use hems_core::domain::{
    AssetConfig, HouseState, Plan, PriceSeries, PriceSlot, PriceSource, SafetyStatus,
};
use hems_core::tasks::{
    build_context, changed_edge, classify_price, evaluate_condition, explain_task, falling_edge,
    rising_edge, trigger_signal, Task, TaskContext, TaskLimits, TaskStateStore, TaskStep,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

fn tz() -> chrono_tz::Tz {
    Amsterdam
}

fn ctx_at(time: DateTime<Utc>, values: Value) -> TaskContext {
    let local = time.with_timezone(&tz());
    let map: Map<String, Value> = values.as_object().unwrap().clone();
    TaskContext {
        now: time,
        local,
        values: map.into_iter().collect(),
        assets: HashMap::new(),
    }
}

fn ctx_values(values: Value) -> TaskContext {
    ctx_at(
        Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap(),
        values,
    )
}

fn policy_task(id: &str, name: &str, priority: i64, nodes: Value, edges: Value) -> Task {
    Task::parse(json!({
        "id": id, "name": name, "kind": "policy", "priority": priority,
        "nodes": nodes, "edges": edges,
    }))
    .unwrap()
}

fn event_task(id: &str, name: &str, priority: i64, cooldown_s: f64, nodes: Value, edges: Value) -> Task {
    Task::parse(json!({
        "id": id, "name": name, "kind": "event", "priority": priority, "cooldown_s": cooldown_s,
        "nodes": nodes, "edges": edges,
    }))
    .unwrap()
}

#[test]
fn classify_price_thresholds() {
    assert_eq!(classify_price(0.30, 0.10, 1.10, 0.03), "very_cheap");
    assert_eq!(classify_price(0.31, 0.10, 1.10, 0.03), "cheap");
    assert_eq!(classify_price(0.51, 0.10, 1.10, 0.03), "normal");
    assert_eq!(classify_price(0.71, 0.10, 1.10, 0.03), "expensive");
    assert_eq!(classify_price(0.91, 0.10, 1.10, 0.03), "very_expensive");
    // Vlakke dagrange → normaal.
    assert_eq!(classify_price(0.50, 0.50, 0.52, 0.03), "normal");
    assert_eq!(classify_price(0.50, 0.50, 0.50, 0.03), "normal");
}

fn price_slot(start: DateTime<Utc>, import: f64, export: f64) -> PriceSlot {
    PriceSlot {
        start,
        end: start + chrono::Duration::minutes(15),
        import_eur_kwh: import,
        export_eur_kwh: export,
        market_eur_kwh: Some(0.10),
        components: Default::default(),
        source: PriceSource::Manual,
        confidence: 1.0,
    }
}

#[test]
fn context_contains_price_battery_ev_grid_and_plan_values() {
    let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let prices = PriceSeries::new(
        vec![
            price_slot(now, 0.20, 0.05),
            price_slot(now + chrono::Duration::minutes(15), 0.30, 0.06),
            price_slot(now + chrono::Duration::minutes(30), 0.10, 0.04),
            price_slot(now + chrono::Duration::minutes(45), 0.20, 0.05),
        ],
        PriceSource::Manual,
    )
    .unwrap();
    let mut house: HouseState = serde_json::from_value(json!({
        "battery": {"online": true, "soc_pct": 40.0, "power_w": 300.0, "reserve_soc_pct": 20.0,
                    "max_charge_w": 3000.0, "max_discharge_w": 2500.0},
        "ev": {"connected": true, "charging": true, "soc_pct": 55.0, "target_soc_pct": 80.0,
               "minimum_soc_pct": 10.0, "power_w": 2000.0, "current_a": 10.0,
               "energy_needed_kwh": 12.5, "session_id": "s1",
               "departure": now + chrono::Duration::minutes(90)},
        "meter": {"power_import_w": 1500.0, "power_export_w": 500.0,
                  "current_l1_a": 10.0, "current_l2_a": 5.0, "current_l3_a": 3.0},
        "thermal": {"power_w": 800.0},
        "pv_power_w": 2100.0, "baseload_w": 450.0,
        "assets": [
            {"asset_id": "plug", "kind": "smart_plug", "online": true, "power_w": 123.0, "soc_pct": null}
        ]
    }))
    .unwrap();
    house.now = now;
    let plan: Plan = serde_json::from_value(json!({
        "plan_id": "p1",
        "horizon_start": now - chrono::Duration::hours(1),
        "horizon_end": now + chrono::Duration::hours(1),
        "strategy": "cost_minimization",
        "feasible": true,
        "slots": [
            {"start": now - chrono::Duration::minutes(15), "end": now + chrono::Duration::minutes(15),
             "ev_current_a": 8.0, "ev_power_w": 1800.0, "battery_charge_w": 500.0,
             "battery_discharge_w": 0.0, "curtail_w": 0.0, "reason": "price"}
        ]
    }))
    .unwrap();
    let safety: SafetyStatus =
        serde_json::from_value(json!({"headroom_a": 12.5, "dlb_active": true, "emergency_active": false})).unwrap();
    let context = build_context(
        now,
        tz(),
        &house,
        Some(&plan),
        Some(&prices),
        &safety,
        "pv",
        25.0,
        3,
    );
    let get = |key: &str| context.get(key).cloned().unwrap_or(Value::Null);
    // 1 januari 2027 is een vrijdag; 12:00 UTC = 13:00 CET.
    assert_eq!(get("time.weekday"), json!(4));
    assert_eq!(get("time.is_weekend"), json!(false));
    assert_eq!(get("time.minute_of_day"), json!(780));
    assert_eq!(get("time.hour"), json!(13));
    assert_eq!(get("time.local_time"), json!("13:00"));
    assert_eq!(get("price.now_import_ct"), json!(20.0));
    assert_eq!(get("price.now_export_ct"), json!(5.0));
    assert_eq!(get("price.negative"), json!(false));
    assert_eq!(get("price.source"), json!("manual"));
    assert_eq!(get("price.min_24h_ct"), json!(10.0));
    assert_eq!(get("price.max_24h_ct"), json!(30.0));
    assert_eq!(get("price.avg_24h_ct"), json!(20.0));
    assert_eq!(get("price.level"), json!("normal"));
    assert_eq!(get("price.rank_pct_24h"), json!(75.0));
    assert_eq!(get("price.is_cheapest_quarter"), json!(false));
    assert_eq!(get("price.cheapest_quarter_start"), json!("2027-01-01T12:30:00+00:00"));
    assert_eq!(get("price.next_cheap_start"), json!("2027-01-01T12:30:00+00:00"));

    assert_eq!(get("battery.online"), json!(true));
    assert_eq!(get("battery.soc_pct"), json!(40.0));
    assert_eq!(get("battery.power_w"), json!(300.0));
    assert_eq!(get("battery.charging"), json!(true));
    assert_eq!(get("battery.discharging"), json!(false));
    assert_eq!(get("battery.reserve_pct"), json!(20.0));
    assert_eq!(get("battery.reserve_reached"), json!(false));
    assert_eq!(get("battery.max_charge_w"), json!(3000.0));
    assert_eq!(get("battery.max_discharge_w"), json!(2500.0));

    assert_eq!(get("ev.connected"), json!(true));
    assert_eq!(get("ev.charging"), json!(true));
    assert_eq!(get("ev.soc_pct"), json!(55.0));
    assert_eq!(get("ev.target_pct"), json!(80.0));
    assert_eq!(get("ev.minimum_pct"), json!(10.0));
    assert_eq!(get("ev.power_w"), json!(2000.0));
    assert_eq!(get("ev.current_a"), json!(10.0));
    assert_eq!(get("ev.energy_needed_kwh"), json!(12.5));
    assert_eq!(get("ev.mode"), json!("pv"));
    assert_eq!(get("ev.departure_in_min"), json!(90.0));
    assert_eq!(get("ev.session_id"), json!("s1"));

    assert_eq!(get("grid.import_w"), json!(1000.0));
    assert_eq!(get("grid.export_w"), json!(0.0));
    assert_eq!(get("grid.max_phase_a"), json!(10.0));
    assert_eq!(get("grid.fuse_a"), json!(25.0));
    assert_eq!(get("grid.phases"), json!(3));
    assert_eq!(get("grid.headroom_a"), json!(12.5));
    assert_eq!(get("grid.dlb_active"), json!(true));
    assert_eq!(get("grid.emergency_active"), json!(false));

    assert_eq!(get("house.pv_w"), json!(2100.0));
    assert_eq!(get("house.baseload_w"), json!(450.0));
    assert_eq!(get("house.hp_w"), json!(800.0));

    assert_eq!(get("plan.available"), json!(true));
    assert_eq!(get("plan.feasible"), json!(true));
    assert_eq!(get("plan.id"), json!("p1"));
    assert_eq!(get("plan.strategy"), json!("cost_minimization"));
    assert_eq!(get("plan.ev_current_a"), json!(8.0));
    assert_eq!(get("plan.ev_power_w"), json!(1800.0));
    assert_eq!(get("plan.battery_w"), json!(500.0));
    assert_eq!(get("plan.reason"), json!("price"));
    assert_eq!(get("plan.curtail_w"), json!(0.0));

    assert_eq!(get("asset.plug.online"), json!(true));
    assert_eq!(get("asset.plug.power_w"), json!(123.0));
    assert_eq!(get("asset.plug.soc_pct"), Value::Null);
    // De meter levert een impliciete grid_meter-asset.
    assert_eq!(get("asset.grid_meter.online"), json!(true));
    assert!(context.asset("plug").is_some());
    assert!(context.asset("grid_meter").is_some());
    assert_eq!(context.local.hour(), 13);
}

#[test]
fn missing_runtime_data_stays_unknown() {
    let context = ctx_values(json!({}));
    let card = |card_type: &str, args: Value| {
        hems_core::tasks::TaskCard {
            id: "c1".to_string(),
            card_type: card_type.to_string(),
            args: args.as_object().unwrap().clone(),
            for_s: None,
            negate: false,
        }
    };
    assert_eq!(
        evaluate_condition(&card("price_is_above", json!({"ct": 20})), &context),
        None
    );
    assert_eq!(evaluate_condition(&card("ev_connected", json!({})), &context), None);
    assert_eq!(evaluate_condition(&card("asset_online", json!({"asset": "x"})), &context), None);
    assert_eq!(evaluate_condition(&card("plan_says", json!({"state": "ev_charge"})), &context), None);
    assert_eq!(trigger_signal(&card("price_negative", json!({})), &context), Value::Null);
    assert_eq!(trigger_signal(&card("new_plan", json!({})), &context), Value::Null);
}

#[test]
fn conditions_evaluate_with_unknown_semantics() {
    let values = json!({
        "price.now_import_ct": 25.0, "price.now_export_ct": 5.0, "price.level": "cheap",
        "ev.connected": true, "ev.charging": true, "ev.soc_pct": 55.0, "ev.mode": "pv",
        "battery.soc_pct": 40.0, "battery.charging": null, "battery.reserve_reached": false,
        "grid.max_phase_a": 12.0, "grid.headroom_a": 10.0, "grid.dlb_active": false,
        "grid.emergency_active": false, "house.pv_w": 2000.0,
        "plan.available": true, "plan.ev_current_a": 6.0, "plan.battery_w": -100.0,
        "plan.curtail_w": 0.0, "plan.feasible": true
    });
    let context = ctx_values(values);
    let card = |card_type: &str, args: Value, negate: bool| hems_core::tasks::TaskCard {
        id: "c1".to_string(),
        card_type: card_type.to_string(),
        args: args.as_object().unwrap().clone(),
        for_s: None,
        negate,
    };
    let check = |card_type: &str, args: Value, expected: Option<bool>| {
        assert_eq!(evaluate_condition(&card(card_type, args, false), &context), expected, "{card_type}");
    };
    check("price_is_above", json!({"ct": 20, "price_kind": "import"}), Some(true));
    check("price_is_above", json!({"ct": 30, "price_kind": "import"}), Some(false));
    check("price_is_below", json!({"ct": 30, "price_kind": "import"}), Some(true));
    check("price_is_above", json!({"ct": 4, "price_kind": "export"}), Some(true));
    check("price_level_is", json!({"level": "cheap"}), Some(true));
    check("price_level_is", json!({"level": "expensive"}), Some(false));
    check("ev_connected", json!({}), Some(true));
    check("ev_charging", json!({}), Some(true));
    check("ev_mode_is", json!({"mode": "pv"}), Some(true));
    check("ev_mode_is", json!({"mode": "fast"}), Some(false));
    check("ev_soc_above", json!({"pct": 50}), Some(true));
    check("ev_soc_below", json!({"pct": 50}), Some(false));
    check("battery_soc_above", json!({"pct": 30}), Some(true));
    check("battery_soc_below", json!({"pct": 30}), Some(false));
    check("battery_reserve_reached", json!({}), Some(false));
    check("grid_phase_current_above", json!({"a": 10}), Some(true));
    check("grid_dlb_active", json!({}), Some(false));
    check("grid_headroom_below", json!({"a": 15}), Some(true));
    check("grid_headroom_below", json!({"a": 5}), Some(false));
    check("pv_above", json!({"w": 1500}), Some(true));
    check("plan_says", json!({"state": "ev_charge"}), Some(true));
    check("plan_says", json!({"state": "ev_idle"}), Some(false));
    check("plan_says", json!({"state": "battery_discharge"}), Some(true));
    check("plan_says", json!({"state": "battery_charge"}), Some(false));
    check("charging_active", json!({"mode": "ev"}), Some(true));
    check("charging_active", json!({"mode": "battery"}), None);
    check("charging_active", json!({"mode": "either"}), Some(true));
    check("charging_active", json!({"mode": "both"}), None);
    check("onbekend", json!({}), None);

    // Tijdvenster (lokale tijd 13:00 CET, vrijdag).
    check("time_window", json!({"start": "06:00", "end": "22:00", "days": ["fri"]}), Some(true));
    check("time_window", json!({"start": "06:00", "end": "22:00", "days": ["mon"]}), Some(false));
    check("time_window", json!({"start": "22:00", "end": "06:00", "days": ["fri"]}), Some(false));
    check("time_window", json!({"start": "12:00", "end": "12:00"}), Some(true));
    check("time_window", json!({"start": "06:00", "end": "22:00"}), Some(true));
}

#[test]
fn charging_active_three_valued_logic() {
    let card = hems_core::tasks::TaskCard {
        id: "c".to_string(),
        card_type: "charging_active".to_string(),
        args: json!({"mode": "both"}).as_object().unwrap().clone(),
        for_s: None,
        negate: false,
    };
    let context = ctx_values(json!({"ev.charging": true, "battery.charging": true}));
    assert_eq!(evaluate_condition(&card, &context), Some(true));
    let context = ctx_values(json!({"ev.charging": true, "battery.charging": false}));
    assert_eq!(evaluate_condition(&card, &context), Some(false));
}

#[test]
fn triggers_and_edges() {
    let context = ctx_values(json!({
        "price.now_import_ct": 25.0, "price.negative": false, "price.level": "cheap",
        "price.is_cheapest_quarter": true, "ev.connected": true, "ev.charging": false,
        "battery.soc_pct": 40.0, "grid.import_w": 1000.0, "house.pv_w": 2000.0,
        "plan.id": "p1", "plan.feasible": false, "grid.dlb_active": false
    }));
    let card = |card_type: &str, args: Value| hems_core::tasks::TaskCard {
        id: "t".to_string(),
        card_type: card_type.to_string(),
        args: args.as_object().unwrap().clone(),
        for_s: None,
        negate: false,
    };
    assert_eq!(trigger_signal(&card("price_above", json!({"ct": 20})), &context), json!(true));
    assert_eq!(trigger_signal(&card("price_below", json!({"ct": 20})), &context), json!(false));
    assert_eq!(trigger_signal(&card("price_negative", json!({})), &context), json!(false));
    assert_eq!(trigger_signal(&card("price_level_changed", json!({})), &context), json!("cheap"));
    assert_eq!(trigger_signal(&card("cheapest_quarter_start", json!({})), &context), json!(true));
    assert_eq!(trigger_signal(&card("ev_disconnected", json!({})), &context), json!(true));
    assert_eq!(trigger_signal(&card("ev_charging_stopped", json!({})), &context), json!(false));
    assert_eq!(trigger_signal(&card("battery_soc_above", json!({"pct": 30})), &context), json!(true));
    assert_eq!(trigger_signal(&card("grid_import_above", json!({"w": 500})), &context), json!(true));
    assert_eq!(trigger_signal(&card("pv_above", json!({"w": 2500})), &context), json!(false));
    assert_eq!(trigger_signal(&card("new_plan", json!({})), &context), json!("p1"));
    assert_eq!(trigger_signal(&card("plan_infeasible", json!({})), &context), json!(true));
    assert_eq!(trigger_signal(&card("dlb_active", json!({})), &context), json!(false));
    assert_eq!(trigger_signal(&card("onbekend", json!({})), &context), Value::Null);

    assert!(rising_edge(&json!(false), &json!(true)));
    assert!(!rising_edge(&json!(true), &json!(true)));
    assert!(!rising_edge(&Value::Null, &json!(true)));
    assert!(falling_edge(&json!(true), &json!(false)));
    assert!(!falling_edge(&json!(false), &json!(false)));
    assert!(changed_edge(&json!("cheap"), &json!("expensive")));
    assert!(!changed_edge(&json!("cheap"), &json!("cheap")));
    assert!(!changed_edge(&Value::Null, &json!("cheap")));
}

#[test]
fn policy_conditions_dwell_and_sustained_overrides() {
    let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let values = json!({"price.now_import_ct": 25.0});
    let task = policy_task(
        "taak",
        "Laadpaal temmen",
        50,
        json!([
            {"id": "c1", "type": "price_is_above", "args": {"ct": 20, "price_kind": "import"}, "for_s": 300},
            {"id": "a1", "type": "ev_set_current", "args": {"a": 8}}
        ]),
        json!([{"source": "c1", "port": "true", "target": "a1"}]),
    );
    let mut store = TaskStateStore::default();
    let limits = TaskLimits::default();
    let step1 = store.step(&[task.clone()], &ctx_at(now, values.clone()), &limits, tz());
    let trace = &step1.traces[0];
    assert_eq!(trace.matched, Some(false));
    assert!(!trace.unknown);
    assert!(trace.applied.is_empty());
    assert!(step1.overrides.ev_max_current_a.is_none());
    assert!(trace.failed.iter().any(|item| item.starts_with("niet waar:")));

    // Na 299 s nog niet aaneengesloten lang genoeg.
    let step2 = store.step(
        &[task.clone()],
        &ctx_at(now + chrono::Duration::seconds(299), values.clone()),
        &limits,
        tz(),
    );
    assert_eq!(step2.traces[0].matched, Some(false));
    assert!(step2.traces[0].applied.is_empty());
    // Na 300 s is de voorwaarde aaneengesloten waar → actie aangehouden.
    let step3 = store.step(
        &[task.clone()],
        &ctx_at(now + chrono::Duration::seconds(300), values.clone()),
        &limits,
        tz(),
    );
    let trace = &step3.traces[0];
    assert_eq!(trace.matched, Some(true));
    assert_eq!(trace.applied, vec!["EV-stroom ≤ 8 A".to_string()]);
    assert_eq!(step3.overrides.ev_max_current_a, Some(8.0));
    assert_eq!(step3.overrides.ev_pause, false);
    assert_eq!(
        step3.overrides.sources.get("ev_max_current_a").unwrap(),
        &vec!["Laadpaal temmen".to_string()]
    );

    // Vervalt de voorwaarde → de aangehouden actie vervalt automatisch.
    let step4 = store.step(
        &[task],
        &ctx_at(
            now + chrono::Duration::seconds(600),
            json!({"price.now_import_ct": 5.0}),
        ),
        &limits,
        tz(),
    );
    assert_eq!(step4.traces[0].matched, Some(false));
    assert!(step4.overrides.ev_max_current_a.is_none());
    assert!(!step4.overrides.active());
}

#[test]
fn multiple_tasks_combine_bounds_and_report_overruled() {
    let values = json!({"price.now_import_ct": 25.0});
    let context = ctx_values(values);
    let limits = TaskLimits::default();
    let task_a = policy_task(
        "a",
        "Taak A",
        60,
        json!([
            {"id": "a1", "type": "ev_set_current", "args": {"a": 10}},
            {"id": "a2", "type": "battery_set_power", "args": {"w": 1000}},
            {"id": "a3", "type": "ev_battery_support", "args": {"allowed": "yes"}}
        ]),
        json!([]),
    );
    let task_b = policy_task(
        "b",
        "Taak B",
        50,
        json!([
            {"id": "b1", "type": "ev_set_current", "args": {"a": 8}},
            {"id": "b2", "type": "battery_set_power", "args": {"w": -500}},
            {"id": "b3", "type": "ev_battery_support", "args": {"allowed": "no"}},
            {"id": "b4", "type": "battery_grid_charge", "args": {"allowed": "no"}}
        ]),
        json!([]),
    );
    let mut store = TaskStateStore::default();
    let step = store.step(&[task_b, task_a], &context, &limits, tz());
    // Strengste stroomgrens wint; beide bronnen worden vastgelegd.
    assert_eq!(step.overrides.ev_max_current_a, Some(8.0));
    let sources = step.overrides.sources.get("ev_max_current_a").unwrap();
    assert_eq!(sources, &vec!["Taak A".to_string(), "Taak B".to_string()]);
    // Accu: hoogste prioriteit (A) wint; B wordt overruled.
    assert_eq!(step.overrides.battery_mode.as_deref(), Some("setpoint"));
    assert_eq!(step.overrides.battery_power_w, Some(1000.0));
    let trace_b = step.trace("b").unwrap();
    assert!(trace_b
        .overruled
        .iter()
        .any(|item| item == "accu-stand al door Taak A"));
    // Planner-intents: verbod stapelt (één 'no' wint).
    assert_eq!(step.planner.ev_battery_support, Some(false));
    assert_eq!(step.planner.battery_grid_charge, Some(false));
    let trace_a = step.trace("a").unwrap();
    assert_eq!(trace_a.applied.len(), 3);
}

#[test]
fn planner_intents_price_reserve_and_clamps() {
    let values = json!({"price.now_import_ct": 25.0});
    let context = ctx_values(values);
    let task = policy_task(
        "p",
        "Planner",
        50,
        json!([
            {"id": "a1", "type": "battery_max_charge_price", "args": {"ct": 15}},
            {"id": "a2", "type": "battery_reserve_until", "args": {"pct": 120, "time": "06:00"}},
            {"id": "a3", "type": "battery_hold"},
            {"id": "a4", "type": "battery_no_discharge"},
            {"id": "a5", "type": "hp_set_on", "args": {"on": "off"}},
            {"id": "a6", "type": "plug_hold", "args": {"asset": "plug", "on": "on"}}
        ]),
        json!([]),
    );
    let limits = TaskLimits {
        ev_min_current_a: 6.0,
        ev_max_current_a: 16.0,
        battery_max_charge_w: 2000.0,
        battery_max_discharge_w: 1000.0,
    };
    let mut store = TaskStateStore::default();
    let step = store.step(&[task], &context, &limits, tz());
    assert_eq!(step.planner.battery_max_charge_price_eur_kwh, Some(0.15));
    assert_eq!(step.planner.battery_reserve_pct, Some(100.0));
    assert!(step.planner.battery_reserve_until.is_some());
    let trace = &step.traces[0];
    assert_eq!(trace.matched, Some(true));
    assert_eq!(step.overrides.battery_mode.as_deref(), Some("hold"));
    assert_eq!(step.overrides.battery_power_w, Some(0.0));
    assert!(step.overrides.battery_block_discharge);
    assert_eq!(step.overrides.hp_on, Some(false));
    assert_eq!(step.overrides.plug_holds.get("plug"), Some(&true));
    assert!(step.overrides.sources.contains_key("plug:plug"));
    assert_eq!(trace.applied.len(), 6);
}

#[test]
fn event_triggers_fire_on_edges_with_cooldown() {
    let base = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let task = event_task(
        "e",
        "Prijsmelding",
        50,
        60.0,
        json!([
            {"id": "t1", "type": "price_above", "args": {"ct": 20, "price_kind": "import"}},
            {"id": "a1", "type": "notify", "args": {"message": "Duur!", "level": "warning"}}
        ]),
        json!([{"source": "t1", "port": "next", "target": "a1"}]),
    );
    let mut store = TaskStateStore::default();
    let limits = TaskLimits::default();
    let step = |store: &mut TaskStateStore, secs: i64, price: f64| -> TaskStep {
        store.step(
            std::slice::from_ref(&task),
            &ctx_at(
                base + chrono::Duration::seconds(secs),
                json!({"price.now_import_ct": price}),
            ),
            &limits,
            tz(),
        )
    };
    // Eerste waarneming initialiseert alleen de rand.
    let s = step(&mut store, 0, 25.0);
    assert!(!s.traces[0].fired);
    assert!(s.events.is_empty());
    // Prijs onder drempel → geen gebeurtenis.
    let s = step(&mut store, 10, 15.0);
    assert!(!s.traces[0].fired);
    // Opgaande rand → gebeurtenis.
    let s = step(&mut store, 20, 25.0);
    assert!(s.traces[0].fired);
    assert_eq!(s.events.len(), 1);
    assert_eq!(s.events[0].card.card_type, "notify");
    assert_eq!(s.traces[0].matched, Some(true));
    // Zelfde niveau nogmaals → geen nieuwe rand.
    let s = step(&mut store, 30, 26.0);
    assert!(!s.traces[0].fired);
    assert!(s.events.is_empty());
    // Opnieuw een rand binnen de cooldown → geblokkeerd.
    let s = step(&mut store, 40, 15.0);
    assert!(!s.traces[0].fired);
    let s = step(&mut store, 50, 25.0);
    assert!(!s.traces[0].fired);
    assert!(s.traces[0].failed.iter().any(|item| item == "cooldown actief"));
    assert!(s.events.is_empty());
    // Na de cooldown (20 s + 60 s) opnieuw een rand → vuurt weer.
    let s = step(&mut store, 70, 15.0);
    assert!(!s.traces[0].fired);
    let s = step(&mut store, 81, 25.0);
    assert!(s.traces[0].fired);
    assert_eq!(s.events.len(), 1);
}

#[test]
fn schedule_daily_and_interval_triggers() {
    let base = Utc.with_ymd_and_hms(2027, 1, 1, 6, 0, 0).unwrap(); // 07:00 lokaal
    let daily = event_task(
        "d",
        "Dagelijks",
        50,
        0.0,
        json!([
            {"id": "t1", "type": "schedule_daily", "args": {"time": "07:30"}},
            {"id": "a1", "type": "notify", "args": {"message": "Goedemorgen"}}
        ]),
        json!([{"source": "t1", "port": "next", "target": "a1"}]),
    );
    let mut store = TaskStateStore::default();
    let limits = TaskLimits::default();
    let mut run = |store: &mut TaskStateStore, time: DateTime<Utc>| {
        store.step(std::slice::from_ref(&daily), &ctx_at(time, json!({})), &limits, tz())
    };
    // Eerste ronde om 07:00 (vóór 07:30) → fired_on = gisteren, niet vuren.
    let s = run(&mut store, base);
    assert!(!s.traces[0].fired);
    // Om 07:31 lokale tijd → vuren.
    let s = run(&mut store, base + chrono::Duration::minutes(31));
    assert!(s.traces[0].fired);
    assert_eq!(s.events.len(), 1);
    // Nog eens om 07:32 → niet opnieuw vuren dezelfde dag.
    let s = run(&mut store, base + chrono::Duration::minutes(32));
    assert!(!s.traces[0].fired);
    // Volgende dag 07:31 → opnieuw vuren.
    let s = run(&mut store, base + chrono::Duration::days(1) + chrono::Duration::minutes(31));
    assert!(s.traces[0].fired);

    // Na een herstart midden op de dag niet meteen opnieuw vuren.
    let mut restarted = TaskStateStore::default();
    let s = restarted.step(
        std::slice::from_ref(&daily),
        &ctx_at(base + chrono::Duration::minutes(35), json!({})),
        &limits,
        tz(),
    );
    assert!(!s.traces[0].fired);

    // Interval-trigger: eerste ronde initialiseert, daarna per interval.
    let interval = event_task(
        "i",
        "Interval",
        50,
        0.0,
        json!([
            {"id": "t1", "type": "schedule_interval", "args": {"minutes": 15}},
            {"id": "a1", "type": "notify", "args": {"message": "Tick"}}
        ]),
        json!([{"source": "t1", "port": "next", "target": "a1"}]),
    );
    let mut store = TaskStateStore::default();
    let s = store.step(
        std::slice::from_ref(&interval),
        &ctx_at(base, json!({})),
        &limits,
        tz(),
    );
    assert!(!s.traces[0].fired);
    let s = store.step(
        std::slice::from_ref(&interval),
        &ctx_at(base + chrono::Duration::minutes(15), json!({})),
        &limits,
        tz(),
    );
    assert!(s.traces[0].fired);
}

#[test]
fn event_action_effects_and_wrong_task_kind() {
    // Een beleidsactie in een gebeurtenistaak is ongeldig.
    let bad = event_task(
        "e",
        "Fout",
        50,
        0.0,
        json!([
            {"id": "t1", "type": "new_plan"},
            {"id": "a1", "type": "battery_hold"}
        ]),
        json!([{"source": "t1", "port": "next", "target": "a1"}]),
    );
    let mut store = TaskStateStore::default();
    let base = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let limits = TaskLimits::default();
    let s = store.step(std::slice::from_ref(&bad), &ctx_at(base, json!({"plan.id": "p1"})), &limits, tz());
    // Eerste waarneming: geen rand.
    assert!(!s.traces[0].fired);
    let s = store.step(
        std::slice::from_ref(&bad),
        &ctx_at(base + chrono::Duration::minutes(1), json!({"plan.id": "p2"})),
        &limits,
        tz(),
    );
    assert!(s.traces[0].fired);
    assert!(s.events.is_empty());
    assert!(s.traces[0]
        .failed
        .iter()
        .any(|item| item == "actie 'battery_hold' hoort niet in een gebeurtenistaak"));

    // Een gebeurtenisactie in een beleidstaak is ongeldig.
    let wrong = policy_task(
        "p",
        "Fout",
        50,
        json!([{"id": "a1", "type": "notify", "args": {"message": "x"}}]),
        json!([]),
    );
    let s = store.step(&[wrong], &ctx_at(base, json!({})), &limits, tz());
    assert!(s.traces[0]
        .failed
        .iter()
        .any(|item| item == "actie 'notify' hoort niet in een beleidstaak"));
}

#[test]
fn explain_task_walks_without_applying() {
    let base = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let task = policy_task(
        "u",
        "Uitleg",
        50,
        json!([
            {"id": "c1", "type": "price_is_above", "args": {"ct": 20, "price_kind": "import"}},
            {"id": "a1", "type": "ev_set_current", "args": {"a": 8}}
        ]),
        json!([{"source": "c1", "port": "true", "target": "a1"}]),
    );
    let explanation = explain_task(&task, &ctx_at(base, json!({"price.now_import_ct": 25.0})));
    assert_eq!(explanation["task_id"], json!("u"));
    assert_eq!(explanation["kind"], json!("policy"));
    assert_eq!(explanation["matched"], json!(true));
    assert_eq!(explanation["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(explanation["conditions"].as_array().unwrap().len(), 1);
    assert_eq!(explanation["conditions"][0]["result"], json!(true));
    assert_eq!(explanation["conditions"][0]["port"], json!("true"));
    assert_eq!(explanation["conditions"][0]["node_id"], json!("c1"));
    assert_eq!(explanation["actions"], json!(["EV-stroom ≤ 8 A"]));
    assert_eq!(explanation["at"], json!("2027-01-01T12:00:00+00:00"));

    // Onbekende data → resultaat null, port error, matched null.
    let explanation = explain_task(&task, &ctx_at(base, json!({})));
    assert!(explanation["matched"].is_null());
    assert!(explanation["conditions"][0]["result"].is_null());
    assert_eq!(explanation["conditions"][0]["port"], json!("error"));
    assert_eq!(explanation["actions"], json!([]));

    // Gebeurtenistaak met trigger in de uitleg.
    let event = event_task(
        "e",
        "Gebeurtenis",
        50,
        0.0,
        json!([
            {"id": "t1", "type": "price_above", "args": {"ct": 20, "price_kind": "import"}},
            {"id": "a1", "type": "notify", "args": {"message": "Duur"}}
        ]),
        json!([{"source": "t1", "port": "next", "target": "a1"}]),
    );
    let explanation = explain_task(&event, &ctx_at(base, json!({"price.now_import_ct": 25.0})));
    assert_eq!(explanation["kind"], json!("event"));
    assert_eq!(explanation["trigger"]["card_id"], json!("t1"));
    assert_eq!(explanation["trigger"]["signal"], json!(true));
    assert_eq!(explanation["actions"], json!(["melding sturen"]));
    assert_eq!(explanation["matched"], json!(true));
}

#[test]
fn task_capabilities_and_limits_defaults() {
    let assets: Vec<AssetConfig> = serde_json::from_value(json!([
        {"id": "hp", "name": "WP", "kind": "heat_pump", "adapter": "sim", "enabled": true, "capabilities": ["set_on_off"]},
        {"id": "ev", "name": "EV", "kind": "ev_charger", "adapter": "sim", "enabled": true, "capabilities": []}
    ]))
    .unwrap();
    let caps = hems_core::tasks::task_capabilities(&assets, false, false, false, false);
    assert!(caps.ev && caps.heat_pump && caps.heat_pump_control && !caps.battery);
    let limits = TaskLimits::default();
    assert_eq!(limits.ev_min_current_a, 6.0);
    assert_eq!(limits.ev_max_current_a, 16.0);
}
