//! Pure evaluatie van taalkaarten (port van `hems/core/tasks/evaluate.py`).
//!
//! Geen I/O, geen tijd: alle tijd komt uit de context. Ontbrekende gegevens
//! leveren `None` (onbekend) en nooit `false`; de aanroeper beslist wat dat
//! betekent.

use crate::tasks::cards::parse_task_time;
use crate::tasks::context::TaskContext;
use crate::tasks::models::TaskCard;
use chrono::{Datelike, Timelike};
use serde_json::Value;

const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// Port van `_number`: getal of None; bools, strings en niet-eindige waarden
/// worden als onbekend behandeld.
pub fn value_number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    if value.is_null() || value.is_boolean() {
        return None;
    }
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !number.is_finite() {
        return None;
    }
    Some(number)
}

pub fn arg_number(card: &TaskCard, key: &str) -> Option<f64> {
    value_number(card.args.get(key))
}

/// Port van Python `str(value)` voor de waarden die in taakargumenten
/// voorkomen.
pub fn python_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => {
            if *flag {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

pub fn arg_text(card: &TaskCard, key: &str) -> String {
    match card.args.get(key) {
        Some(Value::Null) | None => String::new(),
        Some(value) => python_string(value),
    }
}

/// Port van Python `bool(value)`.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
    }
}

fn value_bool(ctx: &TaskContext, key: &str) -> Option<bool> {
    ctx.get(key).filter(|value| !value.is_null()).map(truthy)
}

pub(crate) fn price(ctx: &TaskContext, kind: &str) -> Option<f64> {
    let key = if kind == "export" {
        "price.now_export_ct"
    } else {
        "price.now_import_ct"
    };
    value_number(ctx.get(key))
}

fn compare(value: Option<f64>, threshold: Option<f64>, op: &str) -> Option<bool> {
    let value = value?;
    let threshold = threshold?;
    Some(match op {
        "gt" => value > threshold,
        "gte" => value >= threshold,
        "lt" => value < threshold,
        "lte" => value <= threshold,
        "eq" => (value - threshold).abs() < 1e-9,
        "ne" => (value - threshold).abs() >= 1e-9,
        _ => return None,
    })
}

fn in_time_window(
    ctx: &TaskContext,
    start: &str,
    end: &str,
    days: Option<&Vec<String>>,
) -> Option<bool> {
    let (start_hour, start_minute) = parse_task_time(start).ok()?;
    let (end_hour, end_minute) = parse_task_time(end).ok()?;
    let start_minute = start_hour * 60 + start_minute;
    let end_minute = end_hour * 60 + end_minute;
    let all_days: Vec<String> = WEEKDAYS.iter().map(|day| day.to_string()).collect();
    let selected: &[String] = match days {
        Some(days) if !days.is_empty() => days.as_slice(),
        _ => all_days.as_slice(),
    };
    let weekday = ctx.local.weekday().num_days_from_monday() as usize;
    let day_name = WEEKDAYS[weekday % 7];
    if !selected.iter().any(|day| day == day_name) {
        return Some(false);
    }
    let current = ctx.local.hour() * 60 + ctx.local.minute();
    if start_minute == end_minute {
        return Some(true);
    }
    if start_minute < end_minute {
        Some(start_minute <= current && current < end_minute)
    } else {
        Some(current >= start_minute || current < end_minute)
    }
}

fn charging_active(ctx: &TaskContext, mode: &str) -> Option<bool> {
    let ev = value_bool(ctx, "ev.charging");
    let battery = value_bool(ctx, "battery.charging");
    match mode {
        "ev" => ev,
        "battery" => battery,
        "either" => {
            if ev == Some(true) || battery == Some(true) {
                return Some(true);
            }
            if ev.is_none() || battery.is_none() {
                return None;
            }
            Some(false)
        }
        "both" => {
            if ev == Some(false) || battery == Some(false) {
                return Some(false);
            }
            if ev.is_none() || battery.is_none() {
                return None;
            }
            Some(true)
        }
        _ => None,
    }
}

fn plan_says(ctx: &TaskContext, state: &str) -> Option<bool> {
    match ctx.get("plan.available") {
        Some(value) if truthy(value) => {}
        _ => return None,
    }
    match state {
        "ev_charge" => compare(value_number(ctx.get("plan.ev_current_a")), Some(0.1), "gt"),
        "ev_idle" => compare(value_number(ctx.get("plan.ev_current_a")), Some(0.1), "lte"),
        "battery_charge" => compare(value_number(ctx.get("plan.battery_w")), Some(50.0), "gt"),
        "battery_discharge" => compare(value_number(ctx.get("plan.battery_w")), Some(-50.0), "lt"),
        "curtail" => compare(value_number(ctx.get("plan.curtail_w")), Some(1.0), "gt"),
        _ => None,
    }
}

/// Evalueer één voorwaarde; `None` betekent onbekend.
pub fn evaluate_condition(card: &TaskCard, ctx: &TaskContext) -> Option<bool> {
    match card.card_type.as_str() {
        "price_is_above" => compare(
            price(ctx, &arg_text(card, "price_kind")),
            arg_number(card, "ct"),
            "gt",
        ),
        "price_is_below" => compare(
            price(ctx, &arg_text(card, "price_kind")),
            arg_number(card, "ct"),
            "lt",
        ),
        "price_level_is" => {
            let level = ctx.get("price.level")?;
            if level.is_null() {
                None
            } else {
                Some(python_string(level) == arg_text(card, "level"))
            }
        }
        "time_window" => {
            let days: Option<Vec<String>> = card.args.get("days").and_then(Value::as_array).map(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().unwrap_or("").to_string())
                    .collect()
            });
            in_time_window(
                ctx,
                &arg_text(card, "start"),
                &arg_text(card, "end"),
                days.as_ref(),
            )
        }
        "ev_connected" => value_bool(ctx, "ev.connected"),
        "ev_charging" => value_bool(ctx, "ev.charging"),
        "ev_mode_is" => {
            let mode = ctx.get("ev.mode")?;
            if mode.is_null() {
                None
            } else {
                Some(python_string(mode) == arg_text(card, "mode"))
            }
        }
        "ev_soc_above" => compare(
            value_number(ctx.get("ev.soc_pct")),
            arg_number(card, "pct"),
            "gt",
        ),
        "ev_soc_below" => compare(
            value_number(ctx.get("ev.soc_pct")),
            arg_number(card, "pct"),
            "lt",
        ),
        "battery_soc_above" => compare(
            value_number(ctx.get("battery.soc_pct")),
            arg_number(card, "pct"),
            "gt",
        ),
        "battery_soc_below" => compare(
            value_number(ctx.get("battery.soc_pct")),
            arg_number(card, "pct"),
            "lt",
        ),
        "battery_reserve_reached" => value_bool(ctx, "battery.reserve_reached"),
        "grid_phase_current_above" => compare(
            value_number(ctx.get("grid.max_phase_a")),
            arg_number(card, "a"),
            "gt",
        ),
        "grid_dlb_active" => value_bool(ctx, "grid.dlb_active"),
        "grid_emergency_active" => value_bool(ctx, "grid.emergency_active"),
        "grid_headroom_below" => compare(
            value_number(ctx.get("grid.headroom_a")),
            arg_number(card, "a"),
            "lt",
        ),
        "pv_above" => compare(
            value_number(ctx.get("house.pv_w")),
            arg_number(card, "w"),
            "gt",
        ),
        "plan_says" => plan_says(ctx, &arg_text(card, "state")),
        "asset_online" => {
            let state = ctx.asset(&arg_text(card, "asset"))?;
            Some(state.online)
        }
        "asset_power_above" => {
            let state = ctx.asset(&arg_text(card, "asset"))?;
            compare(Some(state.power_w), arg_number(card, "w"), "gt")
        }
        "charging_active" => charging_active(ctx, &arg_text(card, "mode")),
        _ => None,
    }
}

/// Bepaal de waarneembare signaalwaarde van een trigger.
pub fn trigger_signal(card: &TaskCard, ctx: &TaskContext) -> Value {
    let bool_or_null = |value: Option<bool>| value.map(Value::Bool).unwrap_or(Value::Null);
    match card.card_type.as_str() {
        "price_above" => bool_or_null(compare(
            price(ctx, &arg_text(card, "price_kind")),
            arg_number(card, "ct"),
            "gt",
        )),
        "price_below" => bool_or_null(compare(
            price(ctx, &arg_text(card, "price_kind")),
            arg_number(card, "ct"),
            "lt",
        )),
        "price_negative" => bool_or_null(value_bool(ctx, "price.negative")),
        "price_level_changed" => ctx.get("price.level").cloned().unwrap_or(Value::Null),
        "cheapest_quarter_start" => bool_or_null(value_bool(ctx, "price.is_cheapest_quarter")),
        "ev_connected" | "ev_disconnected" => bool_or_null(value_bool(ctx, "ev.connected")),
        "ev_charging_started" | "ev_charging_stopped" => bool_or_null(value_bool(ctx, "ev.charging")),
        "battery_soc_above" => bool_or_null(compare(
            value_number(ctx.get("battery.soc_pct")),
            arg_number(card, "pct"),
            "gt",
        )),
        "battery_soc_below" => bool_or_null(compare(
            value_number(ctx.get("battery.soc_pct")),
            arg_number(card, "pct"),
            "lt",
        )),
        "grid_import_above" => bool_or_null(compare(
            value_number(ctx.get("grid.import_w")),
            arg_number(card, "w"),
            "gt",
        )),
        "pv_above" => bool_or_null(compare(
            value_number(ctx.get("house.pv_w")),
            arg_number(card, "w"),
            "gt",
        )),
        "new_plan" => ctx.get("plan.id").cloned().unwrap_or(Value::Null),
        "plan_infeasible" => match ctx.get("plan.feasible") {
            Some(value) if !value.is_null() => Value::Bool(!truthy(value)),
            _ => Value::Null,
        },
        "dlb_active" => bool_or_null(value_bool(ctx, "grid.dlb_active")),
        _ => Value::Null,
    }
}

/// Detecteer een opgaande rand; de eerste waarneming vuurt nooit.
pub fn rising_edge(previous: &Value, current: &Value) -> bool {
    if previous.is_null() || current.is_null() {
        return false;
    }
    !truthy(previous) && truthy(current)
}

pub fn falling_edge(previous: &Value, current: &Value) -> bool {
    if previous.is_null() || current.is_null() {
        return false;
    }
    truthy(previous) && !truthy(current)
}

pub fn changed_edge(previous: &Value, current: &Value) -> bool {
    if previous.is_null() || current.is_null() {
        return false;
    }
    previous != current
}

pub fn plan_reason_label(reason: Option<&str>) -> String {
    reason.unwrap_or("onbekend").to_string()
}

/// Korte Nederlandse omschrijving voor de trace.
pub fn trigger_description(card: &TaskCard) -> String {
    match card.card_type.as_str() {
        "schedule_daily" => format!("elke dag om {}", arg_text(card, "time")),
        "schedule_interval" => format!(
            "elke {} minuten",
            card.args
                .get("minutes")
                .map(python_string)
                .unwrap_or_else(|| "?".to_string())
        ),
        other => other.to_string(),
    }
}
