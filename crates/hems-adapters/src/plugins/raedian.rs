//! RAEDIAN NEO/NEX AC-laadpaal via het lokale Modbus-protocol (evcc-compatibel).
//!
//! Rust-port van `hems/plugins/raedian/`. Ondersteunt Modbus TCP en Modbus
//! RTU-over-TCP (RS485-gateway). Een directe seriële poort (COM/tty) wordt nog
//! niet ondersteund en geeft een duidelijke foutmelding.

use crate::base::{Adapter, AdapterCore, AdapterSnapshot};
use crate::modbus::{ModbusClient, ModbusError};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hems_core::config::AdapterConfig;
use hems_core::domain::{
    AssetConfig, AssetKind, AssetState, CommandAction, CommandResult, ControlCommand,
    DeviceHealth, MeasurementQuality,
};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const REG_STATUS: u16 = 0x800C;
pub const REG_CURRENTS: u16 = 0x8010;
pub const REG_VOLTAGES: u16 = 0x8016;
pub const REG_POWER: u16 = 0x801C;
pub const REG_ENERGY: u16 = 0x801E;
pub const REG_MAX_CURRENT: u16 = 0x8100;
pub const REG_PHASES: u16 = 0x8102;
pub const REG_START_STOP: u16 = 0x8105;

fn status_label(code: i64) -> &'static str {
    match code {
        0x00 => "idle",
        0x01 => "plugged_in_pending_auth",
        0x02 => "plugged_in_ready",
        0x03 => "vehicle_ready",
        0x04 => "charging",
        _ => "unknown",
    }
}

pub fn u32_from_registers(registers: &[u16]) -> u32 {
    match (registers.first(), registers.get(1)) {
        (Some(high), Some(low)) => ((*high as u32) << 16) | (*low as u32),
        _ => 0,
    }
}

pub fn u32_registers(value: u32) -> [u16; 2] {
    [((value >> 16) & 0xFFFF) as u16, (value & 0xFFFF) as u16]
}

fn decode_values(raw: &RaedianRaw) -> RaedianValues {
    let currents = [
        u32_from_registers(&raw.currents[0..2]) as f64 / 1000.0,
        u32_from_registers(&raw.currents[2..4]) as f64 / 1000.0,
        u32_from_registers(&raw.currents[4..6]) as f64 / 1000.0,
    ];
    let voltages = [
        u32_from_registers(&raw.voltages[0..2]) as f64 / 10.0,
        u32_from_registers(&raw.voltages[2..4]) as f64 / 10.0,
        u32_from_registers(&raw.voltages[4..6]) as f64 / 10.0,
    ];
    let phases = if currents[1] > 0.1 || currents[2] > 0.1 {
        Some(3)
    } else if currents.iter().any(|value| *value > 0.1) {
        Some(1)
    } else {
        None
    };
    let phase = if phases == Some(1) {
        currents
            .iter()
            .position(|value| *value > 0.1)
            .map(|index| index as i64 + 1)
    } else {
        None
    };
    let status_word = raw.status.get(1).copied().unwrap_or(0);
    let status_byte = ((status_word >> 8) & 0xFF) as i64;
    RaedianValues {
        status_code: status_byte & 0x7F,
        status_flag: status_byte & 0x80 != 0,
        power_w: u32_from_registers(&raw.power) as f64,
        energy_kwh: u32_from_registers(&raw.energy) as f64 / 1000.0,
        currents,
        voltages,
        phases,
        phase,
    }
}

#[derive(Debug, Clone, Default)]
struct RaedianRaw {
    status: Vec<u16>,
    power: Vec<u16>,
    energy: Vec<u16>,
    currents: Vec<u16>,
    voltages: Vec<u16>,
}

#[derive(Debug, Clone, Default)]
struct RaedianValues {
    status_code: i64,
    status_flag: bool,
    power_w: f64,
    energy_kwh: f64,
    currents: [f64; 3],
    voltages: [f64; 3],
    phases: Option<i64>,
    phase: Option<i64>,
}

#[derive(Debug, Default)]
struct RaedianState {
    values: Option<RaedianValues>,
    raw: Option<RaedianRaw>,
    last_ok: Option<DateTime<Utc>>,
    last_error: String,
    current_ma: i64,
    enabled: bool,
    session_id: Option<String>,
    session_start_kwh: Option<f64>,
    session_last_emit: i64,
    consecutive_errors: i64,
}

pub struct RaedianAdapter {
    core: Arc<AdapterCore>,
    client: Arc<tokio::sync::Mutex<ModbusClient>>,
    state: Arc<tokio::sync::Mutex<RaedianState>>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<tokio::sync::Notify>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    transport_name: String,
    host: String,
    port: u16,
    device: String,
    interval_s: f64,
    stale_after_s: f64,
    mid_meter: bool,
    ev_asset_id: String,
}

#[allow(dead_code)]
impl RaedianAdapter {
    fn stale_snapshot(&self, warning: &str) -> AdapterSnapshot {
        let now = Utc::now();
        let state = AssetState {
            asset_id: self.ev_asset_id.clone(),
            kind: AssetKind::EvCharger,
            ts: now,
            received_ts: None,
            source_ts: None,
            quality: MeasurementQuality::Unknown,
            sequence: 0,
            online: false,
            power_w: 0.0,
            soc_pct: None,
            energy_kwh: None,
            temperature_c: None,
            current_a: None,
            phases: None,
            phase: None,
            health: DeviceHealth::Offline,
            detail: "Raedian offline".to_string(),
            extra: Map::new(),
        };
        let mut warnings = vec![warning.to_string()];
        for warning in self.core.warnings() {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        AdapterSnapshot {
            states: vec![state],
            meter: None,
            warnings,
        }
    }

    fn emit(&self, kind: &str, data: Value) {
        self.core.emit(kind, &self.ev_asset_id, data);
    }

    fn update_session(&self, state: &mut RaedianState, values: &RaedianValues, now: DateTime<Utc>) {
        let connected = values.status_code != 0;
        let energy = values.energy_kwh;
        let now_ms = now.timestamp_millis();
        if connected && state.session_id.is_none() {
            let session_id = format!("raedian-{}-{}", self.ev_asset_id, now_ms);
            state.session_id = Some(session_id.clone());
            state.session_start_kwh = Some(energy);
            state.session_last_emit = 0;
            self.emit(
                "ev_session_started",
                json!({
                    "session_id": session_id,
                    "asset_id": self.ev_asset_id,
                    "meter_start_kwh": (energy * 1e6).round() / 1e6,
                    "meter_source": if self.mid_meter { "raedian_mid" } else { "raedian_meter" },
                    "tag": "",
                    "vehicle": "",
                }),
            );
        } else if connected && state.session_id.is_some() {
            if now.timestamp() - state.session_last_emit >= 30 {
                state.session_last_emit = now.timestamp();
                let session_id = state.session_id.clone().unwrap_or_default();
                let start = state.session_start_kwh.unwrap_or(energy);
                let max_current = values.currents.iter().cloned().fold(0.0_f64, f64::max);
                self.emit(
                    "ev_meter",
                    json!({
                        "session_id": session_id,
                        "meter_kwh": (energy * 1e6).round() / 1e6,
                        "energy_kwh": ((energy - start).max(0.0) * 1e6).round() / 1e6,
                        "power_w": (values.power_w * 10.0).round() / 10.0,
                        "current_a": max_current,
                        "source": "raedian",
                    }),
                );
            }
        } else if !connected && state.session_id.is_some() {
            let session_id = state.session_id.take().unwrap_or_default();
            let start = state.session_start_kwh.take().unwrap_or(energy);
            state.session_last_emit = 0;
            self.emit(
                "ev_session_stopped",
                json!({
                    "session_id": session_id,
                    "meter_stop_kwh": (energy * 1e6).round() / 1e6,
                    "energy_kwh": ((energy - start).max(0.0) * 1e6).round() / 1e6,
                    "reason": "unplugged",
                }),
            );
        }
    }

    async fn poll_once(&self) -> Result<(), ModbusError> {
        let mut client = self.client.lock().await;
        let status = client.read_holding(REG_STATUS, 2).await?;
        let power = client.read_holding(REG_POWER, 2).await?;
        let energy = client.read_holding(REG_ENERGY, 2).await?;
        let currents = client.read_holding(REG_CURRENTS, 6).await?;
        let voltages = client.read_holding(REG_VOLTAGES, 6).await?;
        drop(client);
        if currents.len() < 6 || voltages.len() < 6 {
            return Err(ModbusError::Protocol("RAEDIAN gaf te weinig stroom-/spanningsregisters".into()));
        }
        let raw = RaedianRaw {
            status,
            power,
            energy,
            currents,
            voltages,
        };
        let values = decode_values(&raw);
        let now = Utc::now();
        let mut state = self.state.lock().await;
        state.raw = Some(raw);
        state.values = Some(values.clone());
        state.last_ok = Some(now);
        state.last_error.clear();
        state.consecutive_errors = 0;
        self.update_session(&mut state, &values, now);
        Ok(())
    }
}

#[async_trait]
impl Adapter for RaedianAdapter {
    fn adapter_type(&self) -> &'static str {
        "raedian"
    }

    fn core(&self) -> &AdapterCore {
        &self.core
    }

    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        if self.transport_name == "rs485" {
            self.core.set_health(
                DeviceHealth::Offline,
                "RAEDIAN seriële RS485-poort wordt nog niet ondersteund; gebruik Modbus TCP of RTU-over-TCP",
            );
            self.core.warning(
                "Raedian: directe seriële RS485-poort wordt nog niet ondersteund; gebruik een RS485-naar-TCP-gateway",
            );
            return Ok(());
        }
        if self.host.is_empty() {
            self.core.set_health(DeviceHealth::Offline, "Raedian-host ontbreekt");
            self.core.warning("Raedian: host ontbreekt");
            return Ok(());
        }
        if self.task.lock().await.is_some() {
            return Ok(());
        }
        self.stop.store(false, Ordering::Relaxed);
        let adapter = self.clone_for_task();
        let task = tokio::spawn(async move {
            loop {
                if adapter.stop.load(Ordering::Relaxed) {
                    break;
                }
                let started = std::time::Instant::now();
                let errors = match adapter.poll_once().await {
                    Ok(()) => {
                        adapter.core.set_health(DeviceHealth::Online, "Raedian online");
                        0
                    }
                    Err(err) => {
                        let mut state = adapter.state.lock().await;
                        state.last_error = err.to_string();
                        state.consecutive_errors += 1;
                        let count = state.consecutive_errors;
                        drop(state);
                        adapter.client.lock().await.close();
                        adapter.core.set_health(DeviceHealth::Offline, &err.to_string());
                        if count == 1 {
                            adapter.core.warning(&format!("Raedian: {err}"));
                        }
                        count
                    }
                };
                let elapsed = started.elapsed().as_secs_f64();
                let wait = if errors == 0 {
                    (adapter.interval_s - elapsed).max(0.5)
                } else {
                    (2.0 * (errors - 1) as f64).min(30.0).max(adapter.interval_s)
                };
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs_f64(wait)) => {}
                    _ = adapter.stop_notify.notified() => break,
                }
            }
        });
        *self.task.lock().await = Some(task);
        self.core
            .set_health(DeviceHealth::Unknown, "wacht op eerste meting");
        Ok(())
    }

    async fn stop(self: Arc<Self>) -> anyhow::Result<()> {
        {
            let mut state = self.state.lock().await;
            if let Some(session_id) = state.session_id.take() {
                let energy = state.values.as_ref().map(|v| v.energy_kwh).unwrap_or(0.0);
                let start = state.session_start_kwh.take().unwrap_or(energy);
                self.emit(
                    "ev_session_stopped",
                    json!({
                        "session_id": session_id,
                        "meter_stop_kwh": energy,
                        "energy_kwh": (energy - start).max(0.0),
                        "reason": "adapter_stop",
                    }),
                );
            }
        }
        self.stop.store(true, Ordering::Relaxed);
        self.stop_notify.notify_waiters();
        if let Some(task) = self.task.lock().await.take() {
            let _ = task.await;
        }
        self.client.lock().await.close();
        self.core.set_health(DeviceHealth::Offline, "gestopt");
        Ok(())
    }

    async fn read(&self) -> AdapterSnapshot {
        let now = Utc::now();
        let state = self.state.lock().await;
        let fresh = state
            .last_ok
            .map(|last_ok| (now - last_ok).num_milliseconds() as f64 / 1000.0 <= self.stale_after_s)
            .unwrap_or(false);
        let Some(values) = state.values.as_ref().filter(|_| fresh) else {
            let warning = if state.last_ok.is_none() {
                "nog geen Raedian-meting".to_string()
            } else {
                "Raedian-meting is verouderd".to_string()
            };
            drop(state);
            return self.stale_snapshot(&warning);
        };
        let online = true;
        let connected = values.status_code != 0;
        let charging = values.status_code == 4 || (values.status_code == 3 && values.power_w > 50.0);
        let max_current = values.currents.iter().cloned().fold(0.0_f64, f64::max);
        let mut extra = Map::new();
        extra.insert("connected".into(), json!(connected));
        extra.insert("charging".into(), json!(charging));
        extra.insert("status_code".into(), json!(values.status_code));
        extra.insert("status_flag".into(), json!(values.status_flag));
        extra.insert("status_label".into(), json!(status_label(values.status_code)));
        extra.insert("currents".into(), json!(values.currents));
        extra.insert("voltages".into(), json!(values.voltages));
        extra.insert("energy_kwh".into(), json!(values.energy_kwh));
        extra.insert("phases".into(), json!(values.phases));
        extra.insert("phase".into(), json!(values.phase));
        let asset = AssetState {
            asset_id: self.ev_asset_id.clone(),
            kind: AssetKind::EvCharger,
            ts: now,
            received_ts: Some(now),
            source_ts: None,
            quality: MeasurementQuality::Good,
            sequence: 0,
            online,
            power_w: values.power_w,
            soc_pct: None,
            energy_kwh: Some(values.energy_kwh),
            temperature_c: None,
            current_a: Some(max_current),
            phases: values.phases,
            phase: if values.phases == Some(1) { values.phase } else { None },
            health: DeviceHealth::Online,
            detail: format!("Raedian {}", status_label(values.status_code)),
            extra,
        };
        AdapterSnapshot {
            states: vec![asset],
            meter: None,
            warnings: Vec::new(),
        }
    }

    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        let online = {
            let state = self.state.lock().await;
            state.last_ok.is_some() && self.core.health() == DeviceHealth::Online
        };
        if !online {
            return self.core.result(command, false, false, "Raedian is niet online");
        }
        let mut client = self.client.lock().await;
        let outcome: Result<(), ModbusError> = match command.action {
            CommandAction::SetCurrent => {
                let current = command.value.unwrap_or(0.0).max(0.0);
                let milliamps = (current * 1000.0).round() as u32;
                let result = client
                    .write_registers(REG_MAX_CURRENT, &u32_registers(milliamps))
                    .await;
                if result.is_ok() {
                    let mut state = self.state.lock().await;
                    state.current_ma = milliamps as i64;
                    state.enabled = current > 0.0;
                }
                result
            }
            CommandAction::SetOnOff => {
                let enabled = command.value.unwrap_or(0.0) > 0.5;
                let mut state = self.state.lock().await;
                let current = if enabled { state.current_ma.max(6000) } else { 0 };
                state.enabled = enabled;
                let result = client
                    .write_registers(REG_MAX_CURRENT, &u32_registers(current as u32))
                    .await;
                drop(state);
                result
            }
            CommandAction::SetPhaseMode => {
                let phases = command.value.unwrap_or(1.0).round() as i64;
                client
                    .write_register(REG_PHASES, if phases >= 3 { 2 } else { 1 })
                    .await
            }
            CommandAction::SetChargingProfile => {
                let current = command
                    .payload
                    .get("max_current_a")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0)
                    .max(0.0);
                let milliamps = (current * 1000.0).round() as u32;
                let result = client
                    .write_registers(REG_MAX_CURRENT, &u32_registers(milliamps))
                    .await;
                if result.is_ok() {
                    let mut state = self.state.lock().await;
                    state.current_ma = milliamps as i64;
                }
                result
            }
            _ => {
                return self.core.result(
                    command,
                    false,
                    false,
                    "Raedian ondersteunt deze actie niet",
                )
            }
        };
        match outcome {
            Ok(()) => self
                .core
                .result(command, true, true, "Raedian-commando uitgevoerd"),
            Err(err) => {
                self.client.lock().await.close();
                self.core
                    .result(command, false, false, &format!("Raedian-commando mislukt: {err}"))
            }
        }
    }

    fn diagnostics(&self) -> Value {
        let (last_read_at, values, raw) = match self.state.try_lock() {
            Ok(state) => (
                state.last_ok.map(|t| t.to_rfc3339()),
                state.values.as_ref().map(|v| {
                    json!({
                        "status_code": v.status_code,
                        "status_flag": v.status_flag,
                        "status_label": status_label(v.status_code),
                        "power_w": v.power_w,
                        "energy_kwh": v.energy_kwh,
                        "currents": v.currents,
                        "voltages": v.voltages,
                        "phases": v.phases,
                        "phase": v.phase,
                    })
                }),
                state.raw.as_ref().map(|raw| {
                    json!({
                        "status": raw.status,
                        "power": raw.power,
                        "energy": raw.energy,
                        "currents": raw.currents,
                        "voltages": raw.voltages,
                    })
                }),
            ),
            Err(_) => (None, None, None),
        };
        self.core.diagnostics(
            self.adapter_type(),
            json!({
                "plugin": "raedian",
                "transport": self.transport_name,
                "host": self.host,
                "port": self.port,
                "device": self.device,
                "last_read_at": last_read_at,
                "decoded": values,
                "raw": raw.unwrap_or(Value::Null),
            }),
        )
    }
}

impl RaedianAdapter {
    fn clone_for_task(&self) -> RaedianTaskHandle {
        RaedianTaskHandle {
            core: self.core.clone(),
            client: self.client.clone(),
            state: self.state.clone(),
            stop: self.stop.clone(),
            stop_notify: self.stop_notify.clone(),
            interval_s: self.interval_s,
            ev_asset_id: self.ev_asset_id.clone(),
            mid_meter: self.mid_meter,
        }
    }
}

struct RaedianTaskHandle {
    core: Arc<AdapterCore>,
    client: Arc<tokio::sync::Mutex<ModbusClient>>,
    state: Arc<tokio::sync::Mutex<RaedianState>>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<tokio::sync::Notify>,
    interval_s: f64,
    ev_asset_id: String,
    mid_meter: bool,
}

impl RaedianTaskHandle {
    async fn poll_once(&self) -> Result<(), ModbusError> {
        let mut client = self.client.lock().await;
        let status = client.read_holding(REG_STATUS, 2).await?;
        let power = client.read_holding(REG_POWER, 2).await?;
        let energy = client.read_holding(REG_ENERGY, 2).await?;
        let currents = client.read_holding(REG_CURRENTS, 6).await?;
        let voltages = client.read_holding(REG_VOLTAGES, 6).await?;
        drop(client);
        if currents.len() < 6 || voltages.len() < 6 {
            return Err(ModbusError::Protocol(
                "RAEDIAN gaf te weinig stroom-/spanningsregisters".into(),
            ));
        }
        let raw = RaedianRaw {
            status,
            power,
            energy,
            currents,
            voltages,
        };
        let values = decode_values(&raw);
        let now = Utc::now();
        let mut state = self.state.lock().await;
        let previous_session = state.session_id.clone();
        let previous_start = state.session_start_kwh;
        let previous_emit = state.session_last_emit;
        state.raw = Some(raw);
        state.values = Some(values.clone());
        state.last_ok = Some(now);
        state.last_error.clear();
        state.consecutive_errors = 0;
        drop(state);
        // Sessie-events via de gedeelde core (zelfde logica als hierboven).
        let connected = values.status_code != 0;
        let energy = values.energy_kwh;
        if connected && previous_session.is_none() {
            let session_id = format!("raedian-{}-{}", self.ev_asset_id, now.timestamp_millis());
            let mut state = self.state.lock().await;
            state.session_id = Some(session_id.clone());
            state.session_start_kwh = Some(energy);
            state.session_last_emit = 0;
            drop(state);
            self.core.emit(
                "ev_session_started",
                &self.ev_asset_id,
                json!({
                    "session_id": session_id,
                    "asset_id": self.ev_asset_id,
                    "meter_start_kwh": energy,
                    "meter_source": if self.mid_meter { "raedian_mid" } else { "raedian_meter" },
                    "tag": "",
                    "vehicle": "",
                }),
            );
        } else if connected && previous_session.is_some() {
            if now.timestamp() - previous_emit >= 30 {
                let mut state = self.state.lock().await;
                state.session_last_emit = now.timestamp();
                drop(state);
                let session_id = previous_session.unwrap_or_default();
                let start = previous_start.unwrap_or(energy);
                let max_current = values.currents.iter().cloned().fold(0.0_f64, f64::max);
                self.core.emit(
                    "ev_meter",
                    &self.ev_asset_id,
                    json!({
                        "session_id": session_id,
                        "meter_kwh": energy,
                        "energy_kwh": (energy - start).max(0.0),
                        "power_w": values.power_w,
                        "current_a": max_current,
                        "source": "raedian",
                    }),
                );
            }
        } else if !connected && previous_session.is_some() {
            let mut state = self.state.lock().await;
            let session_id = state.session_id.take().unwrap_or_default();
            let start = state.session_start_kwh.take().unwrap_or(energy);
            state.session_last_emit = 0;
            drop(state);
            self.core.emit(
                "ev_session_stopped",
                &self.ev_asset_id,
                json!({
                    "session_id": session_id,
                    "meter_stop_kwh": energy,
                    "energy_kwh": (energy - start).max(0.0),
                    "reason": "unplugged",
                }),
            );
        }
        Ok(())
    }
}

fn preview_text(options: &Map<String, Value>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn preview_int(options: &Map<String, Value>, key: &str, default: i64) -> i64 {
    match options.get(key) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(default),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .or_else(|_| text.trim().parse::<f64>().map(|value| value as i64))
            .unwrap_or(default),
        _ => default,
    }
}

/// Lees de laadpaal eenmalig uit voor de reviewstap van de wizard.
///
/// Port van `RaedianPlugin.preview` in Python: lees status, vermogen, stromen
/// en spanningen en geef ze terug zonder de adapter te starten.
pub async fn preview(options: &Map<String, Value>) -> Value {
    let transport_name = preview_text(options, "transport").unwrap_or_else(|| "tcpip".to_string());
    if transport_name == "rs485" {
        return json!({
            "ok": false,
            "message": "RAEDIAN seriële RS485-poort wordt nog niet ondersteund; gebruik Modbus TCP of RTU-over-TCP",
        });
    }
    let Some(host) = preview_text(options, "host") else {
        return json!({"ok": false, "message": "Vul een IP-adres of host in."});
    };
    let port = match preview_int(options, "port", 502) {
        value if value > 0 => value.min(u16::MAX as i64) as u16,
        _ => 502,
    };
    let unit_id = preview_int(options, "unit_id", 1).clamp(1, 247) as u8;
    let rtu = transport_name == "rtu_tcp";
    let mut client = ModbusClient::new(&host, port, unit_id, 4.0, rtu);
    let result: Result<Value, String> = async {
        let status = client
            .read_holding(REG_STATUS, 2)
            .await
            .map_err(|error| error.to_string())?;
        let power = client
            .read_holding(REG_POWER, 2)
            .await
            .map_err(|error| error.to_string())?;
        let currents = client
            .read_holding(REG_CURRENTS, 6)
            .await
            .map_err(|error| error.to_string())?;
        let voltages = client
            .read_holding(REG_VOLTAGES, 6)
            .await
            .map_err(|error| error.to_string())?;
        if status.len() < 2 || power.len() < 2 || currents.len() < 6 || voltages.len() < 6 {
            return Err("RAEDIAN gaf een onvolledig antwoord".to_string());
        }
        let status_byte = ((status[1] >> 8) & 0xFF) as i64;
        Ok(json!({
            "ok": true,
            "model": "RAEDIAN NEO/NEX",
            "values": {
                "status_code": status_byte & 0x7F,
                "power_w": u32_from_registers(&power),
                "current_l1_a": u32_from_registers(&currents[0..2]) as f64 / 1000.0,
                "current_l2_a": u32_from_registers(&currents[2..4]) as f64 / 1000.0,
                "current_l3_a": u32_from_registers(&currents[4..6]) as f64 / 1000.0,
                "voltage_l1_v": u32_from_registers(&voltages[0..2]) as f64 / 10.0,
                "voltage_l2_v": u32_from_registers(&voltages[2..4]) as f64 / 10.0,
                "voltage_l3_v": u32_from_registers(&voltages[4..6]) as f64 / 10.0,
            },
        }))
    }
    .await;
    client.close();
    match result {
        Ok(payload) => payload,
        Err(message) => json!({"ok": false, "message": message}),
    }
}

pub fn build(
    adapter_config: &AdapterConfig,
    assets: Vec<AssetConfig>,
    _tz: chrono_tz::Tz,
) -> RaedianAdapter {
    let ev_asset_id = assets
        .iter()
        .find(|asset| asset.kind == AssetKind::EvCharger)
        .map(|asset| asset.id.clone())
        .unwrap_or_else(|| adapter_config.id.clone());
    let core = Arc::new(AdapterCore::new(&adapter_config.id, &adapter_config.options, assets));
    let transport_name = {
        let value = core.option_str("transport");
        if value.is_empty() { "tcpip".to_string() } else { value }
    };
    let host = core.option_str("host");
    let port = core.option_int("port", 502).clamp(1, u16::MAX as i64) as u16;
    let unit_id = core.option_int("unit_id", 1).clamp(1, 247) as u8;
    let device = core.option_str("device");
    let interval_s = core.option_float("interval_s", 2.0).max(1.0);
    let timeout_s = core.option_float("timeout_s", 3.0).max(2.0);
    let stale_after_s = core
        .option_float("stale_after_s", 10.0)
        .max(interval_s * 3.0);
    let mid_meter = core.option_bool("mid_meter", true);
    let rtu = transport_name == "rtu_tcp";
    let client = ModbusClient::new(&host, port, unit_id, timeout_s, rtu);
    RaedianAdapter {
        core,
        client: Arc::new(tokio::sync::Mutex::new(client)),
        state: Arc::new(tokio::sync::Mutex::new(RaedianState::default())),
        stop: Arc::new(AtomicBool::new(false)),
        stop_notify: Arc::new(tokio::sync::Notify::new()),
        task: tokio::sync::Mutex::new(None),
        transport_name,
        host,
        port,
        device,
        interval_s,
        stale_after_s,
        mid_meter,
        ev_asset_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u32_roundtrip_and_decode() {
        assert_eq!(u32_from_registers(&u32_registers(0x1234_5678)), 0x1234_5678);
        let raw = RaedianRaw {
            status: vec![0, 0x8400],
            power: vec![0, 7360],
            energy: vec![0, 12_500],
            currents: vec![0, 0, 0, 1000, 0, 1234],
            voltages: vec![0, 2300, 0, 2310, 0, 2290],
        };
        // status: hoogste byte 0x84 => flag aan, code 0x04 (charging, 7-bit mask)
        let values = decode_values(&raw);
        assert_eq!(values.status_code, 0x04);
        assert!(values.status_flag);
        assert_eq!(values.power_w, 7360.0);
        assert_eq!(values.energy_kwh, 12.5);
        assert_eq!(values.phases, Some(3));
        assert!((values.currents[2] - 1.234).abs() < 1e-6);
    }

    #[test]
    fn single_phase_detection() {
        let raw = RaedianRaw {
            status: vec![0, 0x0300],
            power: vec![0, 2000],
            energy: vec![0, 0],
            currents: vec![0, 8700, 0, 0, 0, 0],
            voltages: vec![0, 2300, 0, 2300, 0, 2300],
        };
        let values = decode_values(&raw);
        assert_eq!(values.phases, Some(1));
        assert_eq!(values.phase, Some(1));
    }

    #[test]
    fn idle_has_no_phases() {
        let raw = RaedianRaw {
            status: vec![0, 0],
            power: vec![0, 0],
            energy: vec![0, 1000],
            currents: vec![0, 0, 0, 0, 0, 0],
            voltages: vec![0, 2300, 0, 2300, 0, 2300],
        };
        let values = decode_values(&raw);
        assert_eq!(values.status_code, 0);
        assert_eq!(values.phases, None);
        assert_eq!(values.phase, None);
    }

    #[tokio::test]
    async fn poll_and_set_current_against_mock_modbus() {
        use std::collections::HashMap;
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mut registers: HashMap<u16, u16> = HashMap::new();
        registers.insert(REG_STATUS, 0);
        registers.insert(REG_STATUS + 1, 0x0300); // vehicle_ready
        registers.insert(REG_POWER, 0);
        registers.insert(REG_POWER + 1, 2000); // 2000 W
        registers.insert(REG_ENERGY, 0);
        registers.insert(REG_ENERGY + 1, 12_500); // 12,5 kWh
        // L1 = 16 A, L2/L3 = 0; spanningen 230 V.
        registers.insert(REG_CURRENTS + 1, 16_000);
        registers.insert(REG_VOLTAGES + 1, 2300);
        registers.insert(REG_VOLTAGES + 3, 2300);
        registers.insert(REG_VOLTAGES + 5, 2300);
        let registers = Arc::new(registers);
        let writes: Arc<Mutex<Vec<(u16, Vec<u16>)>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_registers = registers.clone();
        let server_writes = writes.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let regs = server_registers.clone();
                let writes = server_writes.clone();
                tokio::spawn(async move {
                    loop {
                        let mut header = [0u8; 7];
                        if socket.read_exact(&mut header).await.is_err() {
                            break;
                        }
                        let length = u16::from_be_bytes([header[4], header[5]]) as usize;
                        if length < 2 {
                            break;
                        }
                        let mut pdu = vec![0u8; length - 1];
                        if socket.read_exact(&mut pdu).await.is_err() {
                            break;
                        }
                        let tid = [header[0], header[1]];
                        let unit = header[6];
                        let response_pdu: Vec<u8> = match pdu[0] {
                            0x03 => {
                                let address = u16::from_be_bytes([pdu[1], pdu[2]]);
                                let count = u16::from_be_bytes([pdu[3], pdu[4]]);
                                let mut response = vec![0x03, (count * 2) as u8];
                                for offset in 0..count {
                                    let value = *regs.get(&(address + offset)).unwrap_or(&0);
                                    response.extend_from_slice(&value.to_be_bytes());
                                }
                                response
                            }
                            0x06 => {
                                let address = u16::from_be_bytes([pdu[1], pdu[2]]);
                                let value = u16::from_be_bytes([pdu[3], pdu[4]]);
                                writes.lock().unwrap().push((address, vec![value]));
                                pdu.clone()
                            }
                            0x10 => {
                                let address = u16::from_be_bytes([pdu[1], pdu[2]]);
                                let count = u16::from_be_bytes([pdu[3], pdu[4]]) as usize;
                                let mut values = Vec::new();
                                for index in 0..count {
                                    values.push(u16::from_be_bytes([
                                        pdu[6 + index * 2],
                                        pdu[7 + index * 2],
                                    ]));
                                }
                                writes.lock().unwrap().push((address, values));
                                let mut response = vec![0x10];
                                response.extend_from_slice(&pdu[1..5]);
                                response
                            }
                            function => vec![function | 0x80, 1],
                        };
                        let length = (response_pdu.len() + 1) as u16;
                        let mut response = Vec::new();
                        response.extend_from_slice(&tid);
                        response.extend_from_slice(&[0, 0]);
                        response.extend_from_slice(&length.to_be_bytes());
                        response.push(unit);
                        response.extend_from_slice(&response_pdu);
                        if socket.write_all(&response).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let mut adapter_config = AdapterConfig::default();
        adapter_config.id = "raedian".into();
        adapter_config.adapter_type = "raedian".into();
        adapter_config.enabled = true;
        adapter_config
            .options
            .insert("host".into(), json!("127.0.0.1"));
        adapter_config
            .options
            .insert("port".into(), json!(port));
        adapter_config
            .options
            .insert("transport".into(), json!("tcpip"));
        adapter_config
            .options
            .insert("interval_s".into(), json!(1.0));
        let assets = crate::setup::default_assets("raedian");
        let tz: chrono_tz::Tz = "Europe/Amsterdam".parse().unwrap();
        let adapter = Arc::new(build(&adapter_config, assets, tz));
        adapter.clone().start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let snapshot = adapter.read().await;
        let ev = snapshot
            .states
            .iter()
            .find(|state| state.kind == AssetKind::EvCharger)
            .expect("ev-state");
        assert!((ev.power_w - 2000.0).abs() < 1e-6, "power {}", ev.power_w);
        assert_eq!(ev.energy_kwh, Some(12.5));
        assert_eq!(ev.current_a, Some(16.0));
        assert_eq!(ev.phases, Some(1));
        assert_eq!(ev.phase, Some(1));
        assert!(ev.detail.contains("vehicle_ready"), "detail {}", ev.detail);

        let command = ControlCommand {
            asset_id: "ev_charger".into(),
            action: CommandAction::SetCurrent,
            value: Some(10.0),
            mode: "setpoint".into(),
            payload: Map::new(),
            source: hems_core::domain::ControlSource::Optimizer,
            reason: "test".into(),
            valid_until: None,
            created_at: Utc::now(),
            command_id: String::new(),
        };
        let result = adapter.apply(&command).await;
        assert!(result.ok, "apply failed: {}", result.message);
        assert!(result.applied);
        let recorded = writes.lock().unwrap().clone();
        assert!(
            recorded
                .iter()
                .any(|(address, values)| *address == REG_MAX_CURRENT && values == &vec![0, 10_000]),
            "verwachtte write naar 0x{REG_MAX_CURRENT:04X} met 10000 mA, kreeg {recorded:?}"
        );
        adapter.clone().stop().await.unwrap();
        server.abort();
    }

    async fn spawn_read_mock(
        registers: std::collections::HashMap<u16, u16>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let registers = Arc::new(registers);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let regs = registers.clone();
                tokio::spawn(async move {
                    loop {
                        let mut header = [0u8; 7];
                        if socket.read_exact(&mut header).await.is_err() {
                            break;
                        }
                        let length = u16::from_be_bytes([header[4], header[5]]) as usize;
                        if length < 2 {
                            break;
                        }
                        let mut pdu = vec![0u8; length - 1];
                        if socket.read_exact(&mut pdu).await.is_err() {
                            break;
                        }
                        let tid = [header[0], header[1]];
                        let unit = header[6];
                        let response_pdu: Vec<u8> = match pdu[0] {
                            0x03 => {
                                let address = u16::from_be_bytes([pdu[1], pdu[2]]);
                                let count = u16::from_be_bytes([pdu[3], pdu[4]]);
                                let mut response = vec![0x03, (count * 2) as u8];
                                for offset in 0..count {
                                    let value = *regs.get(&(address + offset)).unwrap_or(&0);
                                    response.extend_from_slice(&value.to_be_bytes());
                                }
                                response
                            }
                            function => vec![function | 0x80, 1],
                        };
                        let length = (response_pdu.len() + 1) as u16;
                        let mut response = Vec::new();
                        response.extend_from_slice(&tid);
                        response.extend_from_slice(&[0, 0]);
                        response.extend_from_slice(&length.to_be_bytes());
                        response.push(unit);
                        response.extend_from_slice(&response_pdu);
                        if socket.write_all(&response).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (port, server)
    }

    #[tokio::test]
    async fn preview_reads_status_power_currents_and_voltages() {
        let mut registers = std::collections::HashMap::new();
        registers.insert(REG_STATUS + 1, 0x8400);
        registers.insert(REG_POWER + 1, 7360);
        registers.insert(REG_CURRENTS + 1, 16_000);
        registers.insert(REG_CURRENTS + 3, 1000);
        registers.insert(REG_VOLTAGES + 1, 2300);
        registers.insert(REG_VOLTAGES + 3, 2310);
        registers.insert(REG_VOLTAGES + 5, 2290);
        let (port, server) = spawn_read_mock(registers).await;
        let mut options = Map::new();
        options.insert("host".into(), json!("127.0.0.1"));
        options.insert("port".into(), json!(port));
        options.insert("transport".into(), json!("tcpip"));
        let payload = preview(&options).await;
        assert_eq!(payload["ok"], json!(true), "{payload}");
        assert_eq!(payload["model"], json!("RAEDIAN NEO/NEX"));
        assert_eq!(payload["values"]["status_code"], json!(4));
        assert_eq!(payload["values"]["power_w"], json!(7360));
        assert_eq!(payload["values"]["current_l1_a"], json!(16.0));
        assert_eq!(payload["values"]["current_l2_a"], json!(1.0));
        assert_eq!(payload["values"]["current_l3_a"], json!(0.0));
        assert_eq!(payload["values"]["voltage_l1_v"], json!(230.0));
        assert_eq!(payload["values"]["voltage_l2_v"], json!(231.0));
        assert_eq!(payload["values"]["voltage_l3_v"], json!(229.0));
        // De preview start geen adapter en laat geen achtergrondtaak achter.
        server.abort();
    }

    #[tokio::test]
    async fn preview_reports_missing_host_and_unreachable_device() {
        let payload = preview(&Map::new()).await;
        assert_eq!(payload["ok"], json!(false), "{payload}");
        assert!(payload["message"]
            .as_str()
            .unwrap_or("")
            .contains("IP-adres"));

        let mut options = Map::new();
        options.insert("host".into(), json!("127.0.0.1"));
        options.insert("port".into(), json!(1));
        let payload = preview(&options).await;
        assert_eq!(payload["ok"], json!(false), "{payload}");
        assert!(payload["message"].as_str().unwrap_or("").len() > 10);

        let mut serial = Map::new();
        serial.insert("transport".into(), json!("rs485"));
        serial.insert("host".into(), json!("127.0.0.1"));
        let payload = preview(&serial).await;
        assert_eq!(payload["ok"], json!(false), "{payload}");
        assert!(payload["message"]
            .as_str()
            .unwrap_or("")
            .contains("RS485"));
    }
}
