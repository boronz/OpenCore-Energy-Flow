//! Centrale commandoregie: prioriteit, owner en levenscyclus per asset.
//!
//! Rust-port van `hems/core/control_plane.py`. Elke bron (planner, taak,
//! gebruiker, veiligheid, dead-man) heeft een autoriteitsniveau. Een commando
//! van lagere prioriteit wordt geblokkeerd zolang een hogere bron actief is;
//! een nieuwer commando van gelijke of hogere prioriteit vervangt het vorige
//! (`superseded`). Alle commando's worden in een begrensde historie en
//! incidentenlijst vastgelegd.

use crate::config::HemsConfig;
use crate::domain::{
    Capability, CommandAction, CommandResult, ControlCommand, ControlSource, HouseState,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const DEFAULT_HISTORY: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AuthorityLevel {
    Adapter = 10,
    Optimizer = 50,
    Task = 60,
    User = 80,
    Safety = 90,
    Deadman = 100,
}

impl AuthorityLevel {
    pub fn from_source(source: ControlSource) -> Self {
        match source {
            ControlSource::Adapter => Self::Adapter,
            ControlSource::Optimizer => Self::Optimizer,
            ControlSource::Task => Self::Task,
            ControlSource::User => Self::User,
            ControlSource::Safety => Self::Safety,
            ControlSource::Deadman => Self::Deadman,
        }
    }
    pub fn as_i64(self) -> i64 {
        self as i64
    }
}

pub fn source_name(source: ControlSource) -> &'static str {
    match source {
        ControlSource::Optimizer => "optimizer",
        ControlSource::Task => "task",
        ControlSource::Safety => "safety",
        ControlSource::User => "user",
        ControlSource::Deadman => "deadman",
        ControlSource::Adapter => "adapter",
    }
}

#[derive(Debug, Clone)]
struct AssetAuthority {
    source: ControlSource,
    priority: AuthorityLevel,
    expires_at: DateTime<Utc>,
    command_id: String,
}

impl AssetAuthority {
    fn as_json(&self, now: DateTime<Utc>) -> Value {
        json!({
            "source": source_name(self.source),
            "priority": self.priority.as_i64(),
            "expires_at": self.expires_at.to_rfc3339(),
            "active": now < self.expires_at,
            "command_id": self.command_id,
        })
    }
}

#[derive(Default)]
struct Inner {
    authorities: HashMap<String, AssetAuthority>,
    history: VecDeque<Value>,
    incidents: VecDeque<Value>,
    events: VecDeque<Value>,
    observed_count: usize,
}

pub struct ControlPlane {
    inner: Mutex<Inner>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    history_limit: usize,
}

impl Default for ControlPlane {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlPlane {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            locks: Mutex::new(HashMap::new()),
            history_limit: DEFAULT_HISTORY.max(10),
        }
    }

    fn asset_lock(&self, asset_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks
            .entry(asset_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn push_history(inner: &mut Inner, record: Value, history_limit: usize) {
        inner.history.push_back(record);
        while inner.history.len() > history_limit {
            inner.history.pop_front();
        }
    }

    fn push_incident(inner: &mut Inner, record: &Value) {
        inner.incidents.push_back(record.clone());
        while inner.incidents.len() > 100 {
            inner.incidents.pop_front();
        }
    }

    fn emit(inner: &mut Inner, event: &str, record: &Value) {
        inner.events.push_back(json!({"event": event, "payload": record}));
        while inner.events.len() > 200 {
            inner.events.pop_front();
        }
    }

    fn prune_expired(inner: &mut Inner, now: DateTime<Utc>) {
        let mut changed: Vec<Value> = Vec::new();
        for record in inner.history.iter_mut() {
            let state = record.get("state").and_then(Value::as_str).unwrap_or("");
            if !matches!(state, "validated" | "dispatched" | "acknowledged") {
                continue;
            }
            let expired = match record
                .get("valid_until")
                .and_then(Value::as_str)
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            {
                Some(valid_until) => now > valid_until.with_timezone(&Utc),
                None => false,
            };
            if !expired {
                continue;
            }
            let mut updated = record.clone();
            if let Some(object) = updated.as_object_mut() {
                object.insert("state".into(), json!("expired"));
                object.insert(
                    "message".into(),
                    json!(format!("verlopen om {}", now.to_rfc3339())),
                );
            }
            *record = updated.clone();
            changed.push(updated);
        }
        for updated in changed {
            Self::push_incident(inner, &updated);
            Self::emit(inner, "expired", &updated);
        }
    }

    fn validate(command: &ControlCommand, config: &HemsConfig) -> Option<String> {
        let asset = config.assets.iter().find(|asset| asset.id == command.asset_id)?;
        if command.action == CommandAction::Noop {
            return None;
        }
        // Oude configuraties hebben soms geen capabilities; die behandelen we
        // als "niet verder ingeperkt" zodat bestaande installs blijven werken.
        if asset.capabilities.is_empty() {
            return None;
        }
        let required: &[Capability] = match command.action {
            CommandAction::SetPower => &[Capability::SetPower],
            CommandAction::SetCurrent => &[Capability::SetCurrent],
            CommandAction::SetOnOff => &[Capability::SetOnOff, Capability::SgReady],
            CommandAction::SetChargingProfile => &[Capability::SetChargingProfile],
            CommandAction::SetSocTarget => &[Capability::SetSocTarget],
            CommandAction::SetPhaseMode => &[Capability::SetPhaseMode],
            CommandAction::Curtail => &[Capability::Curtail],
            CommandAction::SgReady => &[Capability::SgReady],
            CommandAction::Noop => return None,
        };
        if required
            .iter()
            .any(|capability| asset.capabilities.contains(capability))
        {
            None
        } else {
            Some(format!(
                "{} ondersteunt {} niet volgens het devicecontract",
                command.asset_id,
                command.action.as_str()
            ))
        }
    }

    fn authority_window(command: &ControlCommand, now: DateTime<Utc>) -> DateTime<Utc> {
        if let Some(valid_until) = command.valid_until {
            return valid_until;
        }
        let seconds = match command.source {
            ControlSource::Safety => 15,
            ControlSource::Deadman => 60,
            ControlSource::User => 30,
            _ => 30,
        };
        now + Duration::seconds(seconds)
    }

    fn base_record(
        command: &ControlCommand,
        priority: AuthorityLevel,
        now: DateTime<Utc>,
        state: &str,
    ) -> Value {
        json!({
            "command_id": command.command_id,
            "asset_id": command.asset_id,
            "action": command.action.as_str(),
            "source": source_name(command.source),
            "authority": priority.as_i64(),
            "state": state,
            "reason": command.reason,
            "created_at": now.to_rfc3339(),
            "valid_until": command.valid_until.map(|value| value.to_rfc3339()),
            "message": "",
            "applied": false,
            "requested_value": command.value,
            "mode": command.mode,
            "observed_value": Value::Null,
            "observed_at": Value::Null,
            "shadow": false,
        })
    }

    /// Dien een commando in bij de control-plane. `apply` voert het
    /// daadwerkelijke adaptercommando uit zodra autoriteit en validatie het
    /// toestaan.
    pub async fn submit<F, Fut>(
        &self,
        mut command: ControlCommand,
        config: &HemsConfig,
        apply: F,
    ) -> CommandResult
    where
        F: FnOnce(ControlCommand) -> Fut,
        Fut: std::future::Future<Output = CommandResult>,
    {
        let now = Utc::now();
        let asset_lock = self.asset_lock(&command.asset_id);
        let _guard = asset_lock.lock().await;
        let priority = AuthorityLevel::from_source(command.source);
        if command.command_id.is_empty() {
            command.command_id = format!("cp-{}", &Uuid::new_v4().simple().to_string()[..12]);
        }
        let command_id = command.command_id.clone();
        let asset_id = command.asset_id.clone();

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::prune_expired(&mut inner, now);
            if let Some(error) = Self::validate(&command, config) {
                let mut record = Self::base_record(&command, priority, now, "blocked");
                if let Some(object) = record.as_object_mut() {
                    object.insert("message".into(), json!(error));
                }
                Self::push_incident(&mut inner, &record);
                Self::emit(&mut inner, "incident", &record);
                Self::push_history(&mut inner, record, self.history_limit);
                return CommandResult {
                    asset_id,
                    command_id,
                    ok: false,
                    applied: false,
                    message: error,
                    ts: now,
                };
            }
            let current = inner.authorities.get(&asset_id).cloned();
            let current = match current {
                Some(authority) if now >= authority.expires_at => {
                    inner.authorities.remove(&asset_id);
                    None
                }
                other => other,
            };
            if let Some(current) = &current {
                if priority < current.priority {
                    let message = format!(
                        "geblokkeerd door {} (prioriteit {})",
                        source_name(current.source),
                        current.priority.as_i64()
                    );
                    let mut record = Self::base_record(&command, priority, now, "blocked");
                    if let Some(object) = record.as_object_mut() {
                        object.insert("message".into(), json!(message));
                    }
                    Self::push_incident(&mut inner, &record);
                    Self::emit(&mut inner, "incident", &record);
                    Self::push_history(&mut inner, record, self.history_limit);
                    return CommandResult {
                        asset_id,
                        command_id,
                        ok: false,
                        applied: false,
                        message,
                        ts: now,
                    };
                }
            }
            if let Some(current) = &current {
                if !current.command_id.is_empty() {
                    Self::supersede(&mut inner, &current.command_id, now);
                }
            }
            let record = Self::base_record(&command, priority, now, "dispatched");
            Self::push_history(&mut inner, record, self.history_limit);
        }

        let mut result = apply(command.clone()).await;
        if result.command_id.is_empty() {
            result.command_id = command_id.clone();
        }
        result.asset_id = asset_id.clone();

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let state = if result.ok { "acknowledged" } else { "failed" };
            let mut updated: Option<Value> = None;
            for record in inner.history.iter_mut().rev() {
                if record.get("command_id").and_then(Value::as_str) == Some(command_id.as_str())
                    && record.get("state").and_then(Value::as_str) == Some("dispatched")
                {
                    if let Some(object) = record.as_object_mut() {
                        object.insert("state".into(), json!(state));
                        object.insert("applied".into(), json!(result.applied));
                        object.insert("message".into(), json!(result.message));
                    }
                    updated = Some(record.clone());
                    break;
                }
            }
            if let Some(record) = &updated {
                if !result.ok {
                    Self::push_incident(&mut inner, record);
                    Self::emit(&mut inner, "incident", record);
                }
            }
            inner.authorities.insert(
                asset_id,
                AssetAuthority {
                    source: command.source,
                    priority,
                    expires_at: Self::authority_window(&command, now),
                    command_id,
                },
            );
        }
        result
    }

    fn supersede(inner: &mut Inner, command_id: &str, now: DateTime<Utc>) {
        for record in inner.history.iter_mut().rev() {
            if record.get("command_id").and_then(Value::as_str) != Some(command_id) {
                continue;
            }
            let state = record.get("state").and_then(Value::as_str).unwrap_or("");
            if !matches!(state, "validated" | "dispatched" | "acknowledged") {
                continue;
            }
            if let Some(object) = record.as_object_mut() {
                object.insert("state".into(), json!("superseded"));
                object.insert(
                    "message".into(),
                    json!(format!("vervangen om {}", now.to_rfc3339())),
                );
            }
            let updated = record.clone();
            Self::push_incident(inner, &updated);
            Self::emit(inner, "superseded", &updated);
            return;
        }
    }

    /// Registreer de veilige standen van de dead-man als hoogste autoriteit.
    pub fn record_emergency(&self, reason: &str, results: &[CommandResult]) {
        let now = Utc::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for result in results {
            let command_id = if result.command_id.is_empty() {
                format!("deadman-{}", &Uuid::new_v4().simple().to_string()[..12])
            } else {
                result.command_id.clone()
            };
            let state = if result.ok { "acknowledged" } else { "failed" };
            let record = json!({
                "command_id": command_id,
                "asset_id": result.asset_id,
                "action": "safe_default",
                "source": "deadman",
                "authority": AuthorityLevel::Deadman.as_i64(),
                "state": state,
                "reason": reason,
                "created_at": now.to_rfc3339(),
                "valid_until": Value::Null,
                "message": result.message,
                "applied": result.applied,
                "requested_value": Value::Null,
                "mode": "",
                "shadow": false,
            });
            Self::push_history(&mut inner, record.clone(), self.history_limit);
            if !result.ok {
                Self::push_incident(&mut inner, &record);
                Self::emit(&mut inner, "incident", &record);
            }
            inner.authorities.insert(
                result.asset_id.clone(),
                AssetAuthority {
                    source: ControlSource::Deadman,
                    priority: AuthorityLevel::Deadman,
                    expires_at: now + Duration::seconds(60),
                    command_id,
                },
            );
        }
    }

    /// Markeer gecommitteerde commando's als `observed` zodra de huisstatus
    /// het gevraagde effect bevestigt.
    pub fn observe_house(&self, house: &HouseState, now: DateTime<Utc>) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut observed = 0usize;
        let mut updated_records: Vec<Value> = Vec::new();
        for record in inner.history.iter_mut().rev() {
            let state = record.get("state").and_then(Value::as_str).unwrap_or("");
            if state != "acknowledged" {
                continue;
            }
            let created = record
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.with_timezone(&Utc));
            if let Some(created) = created {
                if (now - created).num_seconds() > 120 {
                    continue;
                }
            }
            let action = record.get("action").and_then(Value::as_str).unwrap_or("");
            let action = match action {
                "set_current" | "set_power" => action,
                _ => continue,
            };
            let target = record
                .get("requested_value")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let actual = match action {
                "set_current" => house.ev.as_ref().map(|ev| ev.current_a),
                "set_power" => house.battery.as_ref().map(|battery| battery.power_w),
                _ => None,
            };
            let Some(actual) = actual else { continue };
            let tolerance = if action == "set_current" {
                0.5_f64.max(target.abs() * 0.10)
            } else {
                100.0_f64.max(target.abs() * 0.25)
            };
            if (actual.abs() - target.abs()).abs() <= tolerance {
                if let Some(object) = record.as_object_mut() {
                    object.insert("state".into(), json!("observed"));
                    object.insert("observed_value".into(), json!((actual * 100.0).round() / 100.0));
                    object.insert("observed_at".into(), json!(now.to_rfc3339()));
                    object.insert("message".into(), json!(format!("effect bevestigd: {actual:.2}")));
                }
                let updated = record.clone();
                updated_records.push(updated);
                observed += 1;
            }
        }
        for updated in updated_records {
            inner.observed_count += 1;
            Self::emit(&mut inner, "observed", &updated);
        }
        observed
    }

    pub fn status(&self) -> Value {
        let now = Utc::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired(&mut inner, now);
        let authorities: Map<String, Value> = inner
            .authorities
            .iter()
            .map(|(asset_id, authority)| (asset_id.clone(), authority.as_json(now)))
            .collect();
        let history: Vec<Value> = inner
            .history
            .iter()
            .rev()
            .take(20)
            .rev()
            .cloned()
            .collect();
        let incidents: Vec<Value> = inner
            .incidents
            .iter()
            .rev()
            .take(20)
            .rev()
            .cloned()
            .collect();
        json!({
            "feature_enabled": true,
            "shadow": false,
            "authorities": authorities,
            "history": history,
            "incidents": incidents,
            "observed": inner.observed_count,
        })
    }

    /// Haal de auditgebeurtenissen op die sinds de vorige aanroep zijn ontstaan.
    pub fn take_events(&self) -> Vec<Value> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.events.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AssetConfig, AssetKind, CommandAction};
    use serde_json::json;

    fn config_with_battery() -> HemsConfig {
        let mut config = HemsConfig::default();
        config.adapters.clear();
        config.assets.clear();
        config.assets.push(AssetConfig {
            id: "battery".into(),
            name: "Accu".into(),
            kind: AssetKind::Battery,
            adapter: "sim".into(),
            enabled: true,
            capabilities: vec![Capability::SetPower],
            limits: Default::default(),
            priority: 50,
            options: Default::default(),
            brand: String::new(),
            model: String::new(),
            phase: None,
        });
        config
    }

    fn command(source: ControlSource, value: f64) -> ControlCommand {
        ControlCommand {
            asset_id: "battery".into(),
            action: CommandAction::SetPower,
            value: Some(value),
            mode: "setpoint".into(),
            payload: Default::default(),
            source,
            reason: "test".into(),
            valid_until: None,
            created_at: Utc::now(),
            command_id: String::new(),
        }
    }

    fn ok_result(command: &ControlCommand) -> CommandResult {
        CommandResult {
            asset_id: command.asset_id.clone(),
            command_id: command.command_id.clone(),
            ok: true,
            applied: true,
            message: "ok".into(),
            ts: Utc::now(),
        }
    }

    #[tokio::test]
    async fn lower_priority_is_blocked_by_active_authority() {
        let plane = ControlPlane::new();
        let config = config_with_battery();
        let user = command(ControlSource::User, 1000.0);
        let result = plane
            .submit(user, &config, |command| async move { ok_result(&command) })
            .await;
        assert!(result.ok);
        let optimizer = command(ControlSource::Optimizer, -500.0);
        let result = plane
            .submit(optimizer, &config, |command| async move { ok_result(&command) })
            .await;
        assert!(!result.ok);
        assert!(result.message.contains("geblokkeerd door user"));
        let status = plane.status();
        assert_eq!(status["authorities"]["battery"]["source"], json!("user"));
        assert!(status["incidents"].as_array().unwrap().iter().any(|item| item["state"] == "blocked"));
    }

    #[tokio::test]
    async fn higher_priority_supersedes_and_validation_blocks_unknown_action() {
        let plane = ControlPlane::new();
        let config = config_with_battery();
        let optimizer = command(ControlSource::Optimizer, 1000.0);
        plane
            .submit(optimizer.clone(), &config, |command| async move { ok_result(&command) })
            .await;
        let safety = command(ControlSource::Safety, 0.0);
        let result = plane
            .submit(safety, &config, |command| async move { ok_result(&command) })
            .await;
        assert!(result.ok);
        let status = plane.status();
        assert!(status["history"].as_array().unwrap().iter().any(|item| item["state"] == "superseded"));
        let mut bad = command(ControlSource::User, 1.0);
        bad.action = CommandAction::Curtail;
        let result = plane
            .submit(bad, &config, |command| async move { ok_result(&command) })
            .await;
        assert!(!result.ok);
        assert!(result.message.contains("ondersteunt"));
    }

    #[tokio::test]
    async fn observation_marks_command_observed() {
        let plane = ControlPlane::new();
        let config = config_with_battery();
        let cmd = command(ControlSource::User, 1200.0);
        plane
            .submit(cmd, &config, |command| async move { ok_result(&command) })
            .await;
        let house = HouseState {
            battery: Some(crate::domain::BatteryState {
                power_w: 1180.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let observed = plane.observe_house(&house, Utc::now());
        assert_eq!(observed, 1);
        let status = plane.status();
        assert!(status["history"].as_array().unwrap().iter().any(|item| item["state"] == "observed"));
    }
}
