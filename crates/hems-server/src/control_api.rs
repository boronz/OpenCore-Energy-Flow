//! Sturings-API's: strategie, EV-modi, handmatige batterijstand en
//! apparaatcommando's. Alle schrijfacties lopen via de control-plane.

use crate::runtime::dispatch_command;
use crate::setup::persist_and_reload;
use crate::state::AppState;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use hems_core::domain::{
    CommandAction, CommandResult, ControlCommand, ControlSource, StrategyName,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

type AppStateArc = Arc<AppState>;

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": message.into() }))).into_response()
}

fn parse_action(raw: &str) -> Option<CommandAction> {
    match raw.trim() {
        "set_power" => Some(CommandAction::SetPower),
        "set_current" => Some(CommandAction::SetCurrent),
        "set_on_off" => Some(CommandAction::SetOnOff),
        "set_charging_profile" => Some(CommandAction::SetChargingProfile),
        "set_soc_target" => Some(CommandAction::SetSocTarget),
        "set_phase_mode" => Some(CommandAction::SetPhaseMode),
        "curtail" => Some(CommandAction::Curtail),
        "sg_ready" => Some(CommandAction::SgReady),
        "noop" => Some(CommandAction::Noop),
        _ => None,
    }
}

fn strategy_from(raw: &str) -> Option<StrategyName> {
    match raw.trim() {
        "cost_minimization" => Some(StrategyName::CostMinimization),
        "self_consumption" => Some(StrategyName::SelfConsumption),
        "off" => Some(StrategyName::Off),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// PUT /api/strategy
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct StrategyRequest {
    pub strategy: String,
}

pub async fn set_strategy(
    State(state): State<AppStateArc>,
    Json(body): Json<StrategyRequest>,
) -> Response {
    let Some(strategy) = strategy_from(&body.strategy) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Onbekende strategie {:?}", body.strategy),
        );
    };
    let mut new_config = state.core.read().await.config.clone();
    new_config.optimizer.strategy = strategy;
    let warnings = match persist_and_reload(&state, new_config).await {
        Ok(warnings) => warnings,
        Err(response) => return response,
    };
    if strategy == StrategyName::Off {
        // Een setpoint uit een vorige planning mag niet blijven hangen.
        {
            let mut core = state.core.write().await;
            core.plan = None;
        }
        let config = state.core.read().await.config.clone();
        if config.battery.enabled {
            let now = chrono::Utc::now();
            let command = ControlCommand {
                asset_id: config.battery.asset_id.clone(),
                action: CommandAction::SetPower,
                value: Some(0.0),
                mode: "self_consumption".into(),
                payload: Map::new(),
                source: ControlSource::User,
                reason: "Planner uit; lokale regeling hervatten".into(),
                valid_until: Some(now + chrono::Duration::seconds(30)),
                created_at: now,
                command_id: String::new(),
            };
            let _ = dispatch_command(&state, &command).await;
        }
    }
    let _ = state.store.audit(
        "ui",
        "strategy_changed",
        Some(&json!({"strategy": strategy.as_str()})),
    );
    Json(json!({
        "ok": true,
        "strategy": strategy.as_str(),
        "warnings": warnings,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// PUT /api/ev/mode|assist|switch-phases
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct EvModeRequest {
    pub mode: String,
}

pub async fn set_ev_mode(
    State(state): State<AppStateArc>,
    Json(body): Json<EvModeRequest>,
) -> Response {
    if !["off", "pv", "min_pv", "fast", "smart"].contains(&body.mode.as_str()) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Onbekende EV-modus {:?}", body.mode),
        );
    }
    let mut new_config = state.core.read().await.config.clone();
    new_config.ev.mode = body.mode.clone();
    if body.mode != "fast" {
        state.core.write().await.ev_assist_active = false;
    }
    let warnings = match persist_and_reload(&state, new_config).await {
        Ok(warnings) => warnings,
        Err(response) => return response,
    };
    let _ = state.store.audit(
        "ui",
        "ev_mode_changed",
        Some(&json!({"mode": body.mode})),
    );
    Json(json!({"ok": true, "mode": body.mode, "warnings": warnings})).into_response()
}

#[derive(Deserialize)]
pub struct EnabledRequest {
    pub enabled: bool,
}

pub async fn set_ev_assist(
    State(state): State<AppStateArc>,
    Json(body): Json<EnabledRequest>,
) -> Response {
    if body.enabled {
        let mode = state.core.read().await.config.ev.mode.clone();
        if mode != "fast" {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Accu-ondersteuning is alleen beschikbaar in de modus Snel",
            );
        }
    }
    state.core.write().await.ev_assist_active = body.enabled;
    let _ = state.store.audit(
        "ui",
        "ev_assist_changed",
        Some(&json!({"enabled": body.enabled})),
    );
    Json(json!({"ok": true, "enabled": body.enabled})).into_response()
}

pub async fn set_ev_switch_phases(
    State(state): State<AppStateArc>,
    Json(body): Json<EnabledRequest>,
) -> Response {
    let mut new_config = state.core.read().await.config.clone();
    new_config.ev.switch_phases = body.enabled;
    let warnings = match persist_and_reload(&state, new_config).await {
        Ok(warnings) => warnings,
        Err(response) => return response,
    };
    let _ = state.store.audit(
        "ui",
        "ev_switch_phases_changed",
        Some(&json!({"enabled": body.enabled})),
    );
    Json(json!({"ok": true, "enabled": body.enabled, "warnings": warnings})).into_response()
}

// ---------------------------------------------------------------------------
// POST /api/battery/manual
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct BatteryManualRequest {
    pub mode: String,
}

pub async fn battery_manual(
    State(state): State<AppStateArc>,
    Json(body): Json<BatteryManualRequest>,
) -> Response {
    if !["auto", "charge", "discharge"].contains(&body.mode.as_str()) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Onbekende handmatige batterijmodus",
        );
    }
    if body.mode != "auto" {
        let config = state.core.read().await.config.clone();
        if !config.battery.enabled {
            return json_error(StatusCode::BAD_REQUEST, "Batterij is niet ingeschakeld");
        }
        let Some(asset) = config.asset(&config.battery.asset_id) else {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Batterijbesturing is niet beschikbaar",
            );
        };
        if !asset.capabilities.is_empty()
            && !asset
                .capabilities
                .contains(&hems_core::domain::Capability::SetPower)
        {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Batterijbesturing is niet beschikbaar",
            );
        }
    }
    state.core.write().await.manual_battery_mode = body.mode.clone();
    if body.mode == "auto" {
        let config = state.core.read().await.config.clone();
        let now = chrono::Utc::now();
        let command = ControlCommand {
            asset_id: config.battery.asset_id.clone(),
            action: CommandAction::SetPower,
            value: Some(0.0),
            mode: "setpoint".into(),
            payload: Map::new(),
            source: ControlSource::User,
            reason: "Handmatige batterijmodus uit".into(),
            valid_until: None,
            created_at: now,
            command_id: String::new(),
        };
        let _ = dispatch_command(&state, &command).await;
    }
    let _ = state.store.audit(
        "ui",
        "battery_manual_mode",
        Some(&json!({"mode": body.mode})),
    );
    Json(json!({"ok": true, "mode": body.mode})).into_response()
}

// ---------------------------------------------------------------------------
// POST /api/devices/{asset_id}/command en GET /api/commands
// ---------------------------------------------------------------------------

fn default_reason() -> String {
    "Handmatige bediening via webinterface".to_string()
}

#[derive(Deserialize)]
pub struct CommandRequest {
    pub action: String,
    #[serde(default)]
    pub value: Option<f64>,
    #[serde(default = "default_reason")]
    pub reason: String,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub payload: Map<String, Value>,
    #[serde(default)]
    pub mode: Option<String>,
}

pub async fn device_command(
    State(state): State<AppStateArc>,
    Path(asset_id): Path<String>,
    Json(body): Json<CommandRequest>,
) -> Response {
    let config = state.core.read().await.config.clone();
    if config.asset(&asset_id).is_none() {
        return json_error(StatusCode::NOT_FOUND, "Onbekend apparaat");
    }
    let Some(action) = parse_action(&body.action) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Onbekende actie {:?}", body.action),
        );
    };
    let now = chrono::Utc::now();
    let command = ControlCommand {
        asset_id: asset_id.clone(),
        action,
        value: body.value,
        mode: body.mode.unwrap_or_else(|| "setpoint".to_string()),
        payload: body.payload.clone(),
        source: ControlSource::User,
        reason: body.reason.clone(),
        valid_until: None,
        created_at: now,
        command_id: String::new(),
    };
    let result: CommandResult = dispatch_command(&state, &command).await;
    let _ = state.store.audit(
        "ui",
        "manual_command",
        Some(&json!({
            "asset_id": asset_id,
            "action": body.action,
            "value": body.value,
            "force": body.force,
        })),
    );
    Json(result).into_response()
}

#[derive(Deserialize)]
pub struct CommandsQuery {
    #[serde(default = "default_limit")]
    pub limit: i64,
}

fn default_limit() -> i64 {
    30
}

pub async fn commands(
    State(state): State<AppStateArc>,
    Query(query): Query<CommandsQuery>,
) -> Response {
    let limit = query.limit.clamp(1, 200);
    match state.store.recent_commands(limit) {
        Ok(commands) => Json(json!({"commands": commands})).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_and_strategies_parse() {
        assert_eq!(parse_action("set_power"), Some(CommandAction::SetPower));
        assert_eq!(parse_action("curtail"), Some(CommandAction::Curtail));
        assert_eq!(parse_action("onbekend"), None);
        assert_eq!(strategy_from("off"), Some(StrategyName::Off));
        assert_eq!(
            strategy_from("self_consumption"),
            Some(StrategyName::SelfConsumption)
        );
        assert_eq!(strategy_from("iets"), None);
    }
}
