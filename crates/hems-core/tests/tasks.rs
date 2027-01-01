//! Gedragstests voor taken: modellen, kaartcatalogus, validatie en sjablonen
//! (port van `hems/core/tasks/models.py`, `cards.py` en `templates.py`).

use chrono::{TimeZone, Utc};
use chrono_tz::Europe::Amsterdam;
use hems_core::domain::AssetConfig;
use hems_core::tasks::{
    catalog, catalog_payload, get_card, is_available, next_occurrence, parse_task_time,
    task_capabilities, template_payload, templates, validate_task, CardKind, Task,
    TaskCapabilities, TaskKind,
};
use serde_json::{json, Value};

fn assets() -> Vec<AssetConfig> {
    serde_json::from_value(json!([
        {"id": "ev", "name": "Laadpaal", "kind": "ev_charger", "adapter": "sim", "enabled": true, "capabilities": ["set_current", "read_soc"]},
        {"id": "battery", "name": "Accu", "kind": "battery", "adapter": "sim", "enabled": true, "capabilities": ["set_power"]},
        {"id": "plug", "name": "Stekker", "kind": "smart_plug", "adapter": "sim", "enabled": true, "capabilities": ["set_on_off"]}
    ]))
    .unwrap()
}

#[test]
fn catalog_matches_python_cards() {
    assert_eq!(catalog().len(), 49);
    let price_above = get_card("price_above").expect("price_above");
    assert_eq!(price_above.kind, CardKind::Trigger);
    assert_eq!(price_above.task_kinds, vec![TaskKind::Event]);
    assert_eq!(
        price_above.args.iter().map(|arg| arg.name.as_str()).collect::<Vec<_>>(),
        vec!["ct", "price_kind"]
    );
    let level = get_card("price_level_is").expect("price_level_is");
    assert!(level.supports_for);
    assert_eq!(level.task_kinds, vec![TaskKind::Policy, TaskKind::Event]);
    assert_eq!(level.args.len(), 1);
    assert_eq!(level.args[0].options.len(), 5);
    assert_eq!(level.args[0].default, json!("cheap"));
    let level_changed = get_card("price_level_changed").expect("price_level_changed");
    assert_eq!(level_changed.args[0].options.len(), 6);
    assert_eq!(level_changed.args[0].default, json!("any"));
    let action = get_card("asset_set_power").expect("asset_set_power");
    assert_eq!(action.kind, CardKind::Action);
    assert_eq!(action.label, "Stuur apparaat naar vermogen");
    assert_eq!(action.args[0].asset_kinds, vec!["smart_plug".to_string()]);
    assert_eq!(action.args[0].capability.as_deref(), Some("set_power"));
    assert!(get_card("bestaat_niet").is_none());
}

#[test]
fn availability_and_catalog_payload() {
    let caps = TaskCapabilities {
        ev: true,
        battery: false,
        heat_pump: false,
        plan: true,
        prices: true,
        heat_pump_control: false,
    };
    assert!(is_available(get_card("price_above").unwrap(), &caps));
    assert!(is_available(get_card("ev_connected").unwrap(), &caps));
    assert!(!is_available(get_card("battery_soc_above").unwrap(), &caps));
    assert!(!is_available(get_card("hp_set_on").unwrap(), &caps));
    let payload = catalog_payload(&caps, &assets());
    assert_eq!(payload.len(), 49);
    // Gesorteerd op kind en label (hoofdletterongevoelig).
    for pair in payload.windows(2) {
        let left = (pair[0]["kind"].as_str().unwrap(), pair[0]["label"].as_str().unwrap().to_lowercase());
        let right = (pair[1]["kind"].as_str().unwrap(), pair[1]["label"].as_str().unwrap().to_lowercase());
        assert!(left <= right, "{left:?} > {right:?}");
    }
    let ev_card = payload
        .iter()
        .find(|item| item["type"] == json!("ev_connected"))
        .unwrap();
    assert_eq!(ev_card["available"], json!(true));
    assert_eq!(ev_card["assets"].as_array().unwrap().len(), 1);
    assert_eq!(ev_card["assets"][0]["id"], json!("ev"));
    let battery_card = payload
        .iter()
        .find(|item| item["type"] == json!("battery_soc_above"))
        .unwrap();
    assert_eq!(battery_card["available"], json!(false));
    let notify = payload
        .iter()
        .find(|item| item["type"] == json!("notify"))
        .unwrap();
    assert_eq!(notify["assets"].as_array().unwrap().len(), 3);
    // Capabilities uit de configuratie: assets en globale schakelaars.
    let derived = task_capabilities(&assets(), false, true, false, false);
    assert!(derived.ev && derived.battery && !derived.heat_pump);
    assert!(derived.plan && derived.prices);
}

#[test]
fn templates_are_valid_tasks() {
    let payload = template_payload();
    assert_eq!(payload.len(), 5);
    assert_eq!(templates().len(), 5);
    assert_eq!(payload[0]["id"], json!("geen_accu_voor_ev"));
    let first = &payload[0]["task"];
    assert_eq!(first["id"], json!("template_geen_accu_voor_ev"));
    assert_eq!(first["kind"], json!("policy"));
    assert_eq!(first["nodes"].as_array().unwrap().len(), 4);
    assert_eq!(first["edges"].as_array().unwrap().len(), 3);
    assert_eq!(first["nodes"][2]["for_s"].as_f64(), Some(300.0));
    for template in &payload {
        let task = Task::parse(template["task"].clone()).expect("sjabloon parseert");
        assert!(
            validate_task(&task, &assets()).is_empty(),
            "sjabloon {} ongeldig: {:?}",
            template["id"],
            validate_task(&task, &assets())
        );
    }
}

#[test]
fn task_parse_migrates_old_columns_to_graph() {
    let raw = json!({
        "id": " Test_Task ",
        "name": " Test ",
        "kind": "event",
        "triggers": [{"id": "t1", "type": "schedule_daily", "args": {"time": "07:00"}}],
        "conditions": [{"id": "c1", "type": "ev_connected"}],
        "actions": [{"id": "a1", "type": "notify", "args": {"message": "Hallo", "level": "info"}}]
    });
    let task = Task::parse(raw).unwrap();
    assert_eq!(task.id, "test_task");
    assert_eq!(task.name, "Test");
    assert_eq!(task.nodes.len(), 3);
    assert_eq!(task.edges.len(), 2);
    assert_eq!(task.edges[0].source, "t1");
    assert_eq!(task.edges[0].port, hems_core::tasks::Port::Next);
    assert_eq!(task.edges[0].target, "c1");
    assert_eq!(task.edges[1].port, hems_core::tasks::Port::True);
    assert_eq!(task.nodes[0].x, 340.0);
    assert_eq!(task.nodes[1].x, 620.0);
    assert_eq!(task.nodes[2].x, 900.0);
    assert!(validate_task(&task, &assets()).is_empty());
    let trigger = task.trigger_node().expect("trigger");
    assert_eq!(trigger.id, "t1");
    assert_eq!(task.outgoing("t1", hems_core::tasks::Port::Next).unwrap().id, "c1");
    // Serialisatie bevat geen oude kolommen meer.
    let value = serde_json::to_value(&task).unwrap();
    assert!(value.get("triggers").is_none());
    assert!(value.get("nodes").is_some());
}

fn task_error(raw: Value) -> String {
    match Task::parse(raw) {
        Ok(task) => validate_task(&task, &assets()).join(" | "),
        Err(err) => err.to_string(),
    }
}

#[test]
fn parse_rejects_invalid_structure() {
    let err = task_error(json!({
        "id": "x", "name": "X", "kind": "event",
        "triggers": [
            {"id": "t1", "type": "schedule_daily"},
            {"id": "t2", "type": "new_plan"}
        ],
        "actions": [{"id": "a1", "type": "notify", "args": {"message": "x"}}]
    }));
    assert!(err.contains("precies één 'Als'-kaart"), "{err}");

    let err = task_error(json!({"id": "x", "name": "X", "nodes": [{"id": "c1", "type": "ev_connected"}]}));
    assert!(err.contains("minimaal één actie"), "{err}");

    let err = task_error(json!({
        "id": "x", "name": "X",
        "nodes": [{"id": "a1", "type": "notify", "args": {"message": "x"}, "negate": true}]
    }));
    assert!(err.contains("alleen voorwaarden kunnen omgekeerd worden"), "{err}");

    let err = task_error(json!({
        "id": "x", "name": "X", "kind": "event",
        "nodes": [
            {"id": "t1", "type": "new_plan"},
            {"id": "a1", "type": "notify", "args": {"message": "x"}},
            {"id": "c1", "type": "ev_connected"},
            {"id": "c2", "type": "ev_connected"}
        ],
        "edges": [
            {"source": "t1", "port": "next", "target": "a1"},
            {"source": "c1", "port": "true", "target": "c2"},
            {"source": "c2", "port": "true", "target": "c1"}
        ]
    }));
    assert!(err.contains("niet bereikbaar"), "{err}");

    let err = task_error(json!({
        "id": "Bad Id", "name": "X",
        "nodes": [{"id": "a1", "type": "notify", "args": {"message": "x"}}]
    }));
    assert!(err.contains("taak-id"), "{err}");

    let err = task_error(json!({
        "id": "x", "name": "X",
        "nodes": [{"id": "Bad!", "type": "notify", "args": {"message": "x"}}]
    }));
    assert!(err.contains("kaart-id"), "{err}");

    let err = task_error(json!({
        "id": "x", "name": "X", "kind": "policy",
        "nodes": [{"id": "t1", "type": "new_plan"}, {"id": "a1", "type": "notify", "args": {"message": "x"}}],
        "edges": [{"source": "t1", "port": "next", "target": "a1"}]
    }));
    assert!(err.contains("beleidstaak gebruikt geen 'Als'-kaart"), "{err}");
}

#[test]
fn card_validation_errors() {
    // Verkeerd apparaat/capability + numerieke grens.
    let task = Task::parse(json!({
        "id": "t", "name": "T",
        "nodes": [{"id": "a1", "type": "asset_set_power", "args": {"asset": "plug", "w": -5}}]
    }))
    .unwrap();
    let errors = validate_task(&task, &assets()).join(" | ");
    assert!(errors.contains("plug ondersteunt set_power niet"), "{errors}");
    assert!(errors.contains("Vermogen moet minimaal 0 zijn"), "{errors}");

    // Leeg verplicht tekstveld.
    let task = Task::parse(json!({
        "id": "t", "name": "T",
        "nodes": [{"id": "a1", "type": "notify", "args": {"message": "  "}}]
    }))
    .unwrap();
    let errors = validate_task(&task, &assets()).join(" | ");
    assert!(errors.contains("Stuur melding: Bericht mag niet leeg zijn"), "{errors}");

    // Ongeldig tijdstip en ongeldige enum.
    let task = Task::parse(json!({
        "id": "t", "name": "T", "kind": "event",
        "nodes": [
            {"id": "t1", "type": "schedule_daily", "args": {"time": "25:99"}},
            {"id": "a1", "type": "notify", "args": {"message": "x", "level": "bogus"}}
        ],
        "edges": [{"source": "t1", "port": "next", "target": "a1"}]
    }))
    .unwrap();
    let errors = validate_task(&task, &assets()).join(" | ");
    assert!(errors.contains("Elke dag om: Tijd moet een tijd zijn als HH:MM"), "{errors}");
    assert!(errors.contains("Stuur melding: Soort heeft een ongeldige waarde"), "{errors}");

    // Ongeldige weekdag en onbekende instelling.
    let task = Task::parse(json!({
        "id": "t", "name": "T",
        "nodes": [
            {"id": "c1", "type": "time_window", "args": {"days": ["mon", "xyz"]}},
            {"id": "c2", "type": "price_is_above", "args": {"ct": 999, "foo": 1}},
            {"id": "a1", "type": "notify", "args": {"message": "x"}}
        ],
        "edges": [
            {"source": "c1", "port": "true", "target": "c2"},
            {"source": "c2", "port": "true", "target": "a1"}
        ]
    }))
    .unwrap();
    let errors = validate_task(&task, &assets()).join(" | ");
    assert!(errors.contains("Tijdvenster: ongeldige dag 'xyz'"), "{errors}");
    assert!(errors.contains("Prijs is hoger dan: Drempel mag maximaal 500 zijn"), "{errors}");
    assert!(errors.contains("onbekende instelling(en) voor 'price_is_above': foo"), "{errors}");

    // Onbekend apparaat.
    let task = Task::parse(json!({
        "id": "t", "name": "T",
        "nodes": [{"id": "a1", "type": "asset_set_power", "args": {"asset": "bestaat_niet"}}]
    }))
    .unwrap();
    let errors = validate_task(&task, &assets()).join(" | ");
    assert!(errors.contains("onbekend apparaat 'bestaat_niet'"), "{errors}");

    // Ontbrekende verplichte waarde zonder default (Apparaat bij plug_set_on).
    let task = Task::parse(json!({
        "id": "t", "name": "T",
        "nodes": [{"id": "a1", "type": "plug_set_on", "args": {"on": "on"}}]
    }))
    .unwrap();
    let errors = validate_task(&task, &assets()).join(" | ");
    assert!(errors.contains("Zet stekker: Apparaat ontbreekt"), "{errors}");
}

#[test]
fn task_times_parse_and_next_occurrence() {
    assert_eq!(parse_task_time("07:30").unwrap(), (7, 30));
    assert!(parse_task_time("24:00").is_err());
    assert!(parse_task_time("7:30").is_err());
    let tz = Amsterdam;
    let now = tz.with_ymd_and_hms(2027, 1, 1, 18, 0, 0).unwrap();
    let next = next_occurrence(now, "07:30").unwrap();
    assert_eq!(next, tz.with_ymd_and_hms(2027, 1, 2, 7, 30, 0).unwrap());
    let next = next_occurrence(now, "19:00").unwrap();
    assert_eq!(next, tz.with_ymd_and_hms(2027, 1, 1, 19, 0, 0).unwrap());
    let _ = Utc::now();
}
