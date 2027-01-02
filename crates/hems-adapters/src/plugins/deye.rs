//! Deye hybride omvormeradapter (3-fase LV/HV).
//!
//! Rust-port van `hems/plugins/deye/`. Ondersteunt twee transporten:
//! * **Modbus TCP** — via een RS485-naar-TCP-gateway of LAN-logger (poort 502);
//! * **Solarman V5** — rechtstreeks met de WiFi-dongle (poort 8899), met eigen
//!   V5-framing en Modbus-RTU-frames.
//!
//! De adapter leest eerst de identiteit (registers 0-59 + 228/552), kiest
//! daarna automatisch het LV- of HV-profiel en decodeert de telemetrie.
//! Zonder `control_enabled` is de adapter volledig read-only. Met
//! `control_enabled` wordt de batterij via Deye Remote Mode (1100/1101/1104/
//! 1105/1109/1110) bestuurd, inclusief watchdog-heartbeat, SOC-grenzen,
//! zero-export laadlimiter en effectiviteitsbewaking.

use crate::base::{Adapter, AdapterCore, AdapterSnapshot};
use crate::modbus::{crc16_modbus, ModbusClient};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hems_core::config::AdapterConfig;
use hems_core::domain::{
    AssetConfig, AssetKind, AssetState, CommandAction, CommandResult, ControlCommand,
    DeviceHealth, MeasurementQuality, MeterReading, round_to,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const ALLOW_REMOTE_REGISTER: u16 = 228;
const GRID_RELAY_REGISTER: u16 = 552;
const GRID_RELAY_MASK: u16 = 0x04;

const REG_ENABLE: u16 = 1100;
const REG_WATCHDOG: u16 = 1101;
const REG_SIDE: u16 = 1104;
const REG_STRATEGY: u16 = 1105;
const REG_POWER: u16 = 1109;
const REG_SOC: u16 = 1110;
const SIDE_BATTERY: u16 = 1;
const STRATEGY_POWER: u16 = 2;
const POWER_FULL_SCALE: f64 = 1000.0;
const WRITE_WHITELIST: [u16; 6] = [REG_ENABLE, REG_WATCHDOG, REG_SIDE, REG_STRATEGY, REG_POWER, REG_SOC];

// ---------------------------------------------------------------------------
// Registerprofielen
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum DType {
    U16,
    I16,
    U32LE,
    I32LE,
}

#[derive(Debug, Clone, Copy)]
struct Point {
    key: &'static str,
    address: u16,
    count: u8,
    dtype: DType,
    scale: f64,
    offset: f64,
    sign: f64,
    high: Option<u16>,
    mppt_min: u8,
    battery_min: u8,
}

impl Point {
    fn new(key: &'static str, address: u16, dtype: DType) -> Self {
        Self {
            key,
            address,
            count: 1,
            dtype,
            scale: 1.0,
            offset: 0.0,
            sign: 1.0,
            high: None,
            mppt_min: 0,
            battery_min: 0,
        }
    }
    fn count(mut self, count: u8) -> Self {
        self.count = count;
        self
    }
    fn scale(mut self, scale: f64) -> Self {
        self.scale = scale;
        self
    }
    fn offset(mut self, offset: f64) -> Self {
        self.offset = offset;
        self
    }
    fn sign(mut self, sign: f64) -> Self {
        self.sign = sign;
        self
    }
    fn high(mut self, high: u16) -> Self {
        self.high = Some(high);
        self
    }
    fn mppt_min(mut self, min: u8) -> Self {
        self.mppt_min = min;
        self
    }
    fn battery_min(mut self, min: u8) -> Self {
        self.battery_min = min;
        self
    }
}

#[derive(Debug, Clone, Copy)]
struct ReadBlock {
    start: u16,
    count: u16,
}

fn lv_points() -> Vec<Point> {
    use DType::*;
    vec![
        Point::new("rated_power_w", 20, U32LE).count(2).scale(0.1),
        Point::new("pv1_power", 672, U16),
        Point::new("pv2_power", 673, U16),
        Point::new("pv3_power", 674, U16).mppt_min(3),
        Point::new("pv4_power", 675, U16).mppt_min(4),
        Point::new("grid_power", 625, I16),
        Point::new("grid_l1_power", 622, I16),
        Point::new("grid_l2_power", 623, I16),
        Point::new("grid_l3_power", 624, I16),
        Point::new("grid_l1_voltage", 598, U16).scale(0.1),
        Point::new("grid_l2_voltage", 599, U16).scale(0.1),
        Point::new("grid_l3_voltage", 600, U16).scale(0.1),
        Point::new("load_power", 653, I16),
        Point::new("load_l1_power", 650, I16),
        Point::new("load_l2_power", 651, I16),
        Point::new("load_l3_power", 652, I16),
        Point::new("load_l1_voltage", 644, U16).scale(0.1),
        Point::new("load_l2_voltage", 645, U16).scale(0.1),
        Point::new("load_l3_voltage", 646, U16).scale(0.1),
        Point::new("output_power", 636, I16),
        Point::new("battery_soc", 588, U16),
        Point::new("battery_power", 590, I16).sign(-1.0),
        Point::new("battery_voltage", 587, U16).scale(0.01),
        Point::new("battery_current", 591, I16).scale(0.01),
        Point::new("battery_temperature", 586, I16).scale(0.1).offset(-100.0),
        Point::new("battery2_soc", 589, U16).battery_min(2),
        Point::new("battery2_power", 595, I16).sign(-1.0).battery_min(2),
        Point::new("battery2_voltage", 593, U16).scale(0.01).battery_min(2),
        Point::new("battery2_current", 594, I16).scale(0.01).battery_min(2),
        Point::new("battery_charge_today_kwh", 514, U16).scale(0.1),
        Point::new("battery_discharge_today_kwh", 515, U16).scale(0.1),
        Point::new("battery_total_charge_kwh", 516, U16).scale(0.1),
        Point::new("battery_total_discharge_kwh", 517, U16).scale(0.1),
        Point::new("battery_bms_temperature", 217, U16).scale(0.1).offset(-100.0),
        Point::new("inverter_temperature", 540, I16).scale(0.1).offset(-100.0),
        Point::new("energy_mode", 141, U16),
        Point::new("limit_control", 142, U16),
        Point::new("solar_sell", 145, U16),
        Point::new("tou_enabled", 146, U16),
        Point::new("grid_charge_enable", 130, U16),
        Point::new("grid_charge_current", 128, U16),
        Point::new("max_charge_current", 108, U16),
        Point::new("max_discharge_current", 109, U16),
        Point::new("charge_current_limit", 212, U16),
        Point::new("discharge_current_limit", 213, U16),
    ]
}

fn hv_points() -> Vec<Point> {
    use DType::*;
    vec![
        Point::new("rated_power_w", 20, U32LE).count(2).scale(0.1),
        Point::new("pv1_power", 672, U16),
        Point::new("pv2_power", 673, U16),
        Point::new("pv3_power", 674, U16).mppt_min(3),
        Point::new("pv4_power", 675, U16).mppt_min(4),
        Point::new("grid_power", 625, I32LE).high(690),
        Point::new("grid_l1_power", 622, I32LE).high(687),
        Point::new("grid_l2_power", 623, I32LE).high(688),
        Point::new("grid_l3_power", 624, I32LE).high(689),
        Point::new("grid_l1_voltage", 598, U16).scale(0.1),
        Point::new("grid_l2_voltage", 599, U16).scale(0.1),
        Point::new("grid_l3_voltage", 600, U16).scale(0.1),
        Point::new("load_power", 653, I32LE).high(699),
        Point::new("load_l1_power", 650, I32LE).high(696),
        Point::new("load_l2_power", 651, I32LE).high(697),
        Point::new("load_l3_power", 652, I32LE).high(698),
        Point::new("load_l1_voltage", 644, U16).scale(0.1),
        Point::new("load_l2_voltage", 645, U16).scale(0.1),
        Point::new("load_l3_voltage", 646, U16).scale(0.1),
        Point::new("output_power", 636, I32LE).high(694),
        Point::new("battery_soc", 588, U16),
        Point::new("battery_power", 590, I16).scale(10.0).sign(-1.0),
        Point::new("battery_voltage", 587, U16).scale(0.1),
        Point::new("battery_current", 591, I16).scale(0.01),
        Point::new("battery_temperature", 586, I16).scale(0.1).offset(-100.0),
        Point::new("battery2_soc", 589, U16).battery_min(2),
        Point::new("battery2_power", 595, I16).scale(10.0).sign(-1.0).battery_min(2),
        Point::new("battery2_voltage", 593, U16).scale(0.1).battery_min(2),
        Point::new("battery2_current", 594, I16).scale(0.01).battery_min(2),
        Point::new("battery_charge_today_kwh", 514, U16).scale(0.1),
        Point::new("battery_discharge_today_kwh", 515, U16).scale(0.1),
        Point::new("battery_total_charge_kwh", 516, U16).scale(0.1),
        Point::new("battery_total_discharge_kwh", 517, U16).scale(0.1),
        Point::new("battery_bms_temperature", 217, U16).scale(0.1).offset(-100.0),
        Point::new("inverter_temperature", 540, I16).scale(0.1).offset(-100.0),
        Point::new("energy_mode", 141, U16),
        Point::new("limit_control", 142, U16),
        Point::new("solar_sell", 145, U16),
        Point::new("tou_enabled", 146, U16),
        Point::new("grid_charge_enable", 130, U16),
        Point::new("grid_charge_current", 128, U16),
        Point::new("max_charge_current", 108, U16),
        Point::new("max_discharge_current", 109, U16),
        Point::new("charge_current_limit", 212, U16),
        Point::new("discharge_current_limit", 213, U16),
    ]
}

fn profile_for_id(profile_id: &str) -> Option<(&'static str, u16, bool, Vec<Point>)> {
    match profile_id {
        "deye_3ph_lv" => Some(("deye_3ph_lv", 0x0500, false, lv_points())),
        "deye_3ph_hv" => Some(("deye_3ph_hv", 0x0600, true, hv_points())),
        _ => None,
    }
}

fn profile_for_device_type(device_type: u16) -> Option<(&'static str, bool, Vec<Point>)> {
    match device_type {
        0x0500 => Some(("deye_3ph_lv", false, lv_points())),
        0x0600 | 0x0601 => Some(("deye_3ph_hv", true, hv_points())),
        _ => None,
    }
}

fn filtered_points(points: Vec<Point>, identity: &DeyeIdentity) -> Vec<Point> {
    points
        .into_iter()
        .filter(|point| {
            (point.mppt_min == 0 || identity.mppt_count as u8 >= point.mppt_min)
                && (point.battery_min == 0 || identity.battery_inputs as u8 >= point.battery_min)
        })
        .collect()
}

fn build_read_blocks(points: &[Point], include_high: bool) -> Vec<ReadBlock> {
    let mut segments: BTreeSet<(u16, u16)> = BTreeSet::new();
    for point in points {
        segments.insert((point.address, point.count.max(1) as u16));
        if include_high {
            if let Some(high) = point.high {
                segments.insert((high, 1));
            }
        }
    }
    let mut blocks = Vec::new();
    let mut current_start: Option<u16> = None;
    let mut current_end: u16 = 0;
    for (start, count) in segments {
        let end = start + count;
        match current_start {
            None => {
                current_start = Some(start);
                current_end = end;
            }
            Some(begin) => {
                let gap = start.saturating_sub(current_end);
                if end <= begin + 16 && gap <= 2 {
                    if end > current_end {
                        current_end = end;
                    }
                } else {
                    blocks.push(ReadBlock {
                        start: begin,
                        count: current_end - begin,
                    });
                    current_start = Some(start);
                    current_end = end;
                }
            }
        }
    }
    if let Some(begin) = current_start {
        blocks.push(ReadBlock {
            start: begin,
            count: current_end - begin,
        });
    }
    blocks
}

fn decode_point(point: &Point, raw: &BTreeMap<u16, u16>) -> Option<f64> {
    let low = *raw.get(&point.address)? as u32;
    let value = match point.high {
        Some(high_address) => {
            if let Some(high) = raw.get(&high_address) {
                let combined = ((*high as u32) << 16) | low;
                match point.dtype {
                    DType::I32LE => (combined as i32) as f64,
                    _ => combined as f64,
                }
            } else {
                // Oudere firmware zonder high word: 16-bit low fallback.
                match point.dtype {
                    DType::I16 | DType::I32LE => (low as u16 as i16) as f64,
                    _ => low as f64,
                }
            }
        }
        None => match point.dtype {
            DType::U16 => low as f64,
            DType::I16 => (low as u16 as i16) as f64,
            DType::U32LE | DType::I32LE => {
                let high = *raw.get(&(point.address + 1))? as u32;
                let combined = (high << 16) | low;
                if point.dtype == DType::I32LE {
                    (combined as i32) as f64
                } else {
                    combined as f64
                }
            }
        },
    };
    Some(value * point.scale * point.sign + point.offset)
}

fn decode_points(points: &[Point], raw: &BTreeMap<u16, u16>) -> BTreeMap<String, f64> {
    let mut values = BTreeMap::new();
    for point in points {
        if let Some(value) = decode_point(point, raw) {
            values.insert(point.key.to_string(), value);
        }
    }
    values
}

fn high_addresses(points: &[Point]) -> Vec<u16> {
    let mut set: BTreeSet<u16> = BTreeSet::new();
    for point in points {
        if let Some(high) = point.high {
            set.insert(high);
        }
    }
    set.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Identiteit
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct DeyeIdentity {
    device_type: u16,
    protocol_version: i64,
    serial: String,
    rated_power_w: f64,
    mppt_count: i64,
    phases: i64,
    battery_inputs: i64,
    split_phase: bool,
    generation: i64,
    grid_standard: i64,
    allow_remote: Option<bool>,
    grid_relay_closed: Option<bool>,
    family: &'static str,
    model_label: String,
    byte_swap: bool,
    #[allow(dead_code)]
    raw: BTreeMap<u16, u16>,
}

impl DeyeIdentity {
    fn supports_remote(&self) -> bool {
        self.family == "deye_3ph_lv" || self.family == "deye_3ph_hv"
    }
    fn control_ready(&self) -> bool {
        self.supports_remote() && self.grid_relay_closed == Some(true)
    }
    fn as_json(&self) -> Value {
        json!({
            "device_type": format!("0x{:04X}", self.device_type),
            "family": self.family,
            "model": self.model_label,
            "protocol_version": self.protocol_version,
            "serial": self.serial,
            "rated_power_w": self.rated_power_w,
            "mppt_count": self.mppt_count,
            "phases": self.phases,
            "battery_inputs": self.battery_inputs,
            "split_phase": self.split_phase,
            "generation": self.generation,
            "grid_standard": self.grid_standard,
            "allow_remote": self.allow_remote,
            "grid_relay_closed": self.grid_relay_closed,
            "byte_swap": self.byte_swap,
            "control_ready": self.control_ready(),
        })
    }
}

fn family_for_device_type(device_type: u16) -> &'static str {
    match device_type {
        0x0300 => "deye_1ph_lv",
        0x0500 => "deye_3ph_lv",
        0x0600 | 0x0601 => "deye_3ph_hv",
        _ => "unsupported",
    }
}

fn derive_model_label(device_type: u16, generation: i64, rated_power_w: f64, mppt_count: i64, phases: i64, battery_inputs: i64) -> String {
    let kw_value = rated_power_w / 1000.0;
    let kw = if kw_value > 0.0 {
        if (kw_value - kw_value.round()).abs() < 0.05 {
            format!("{}", kw_value.round() as i64)
        } else {
            let text = format!("{kw_value:.1}");
            text.trim_end_matches('0').trim_end_matches('.').to_string()
        }
    } else {
        "?".to_string()
    };
    let generation_label = if (1..=9).contains(&generation) {
        format!("SG{generation:02}")
    } else {
        String::new()
    };
    let family = family_for_device_type(device_type);
    if family == "deye_3ph_lv" || family == "deye_3ph_hv" {
        let suffix = if generation_label.is_empty() {
            if family == "deye_3ph_lv" { "3-fase LV".to_string() } else { "3-fase HV".to_string() }
        } else if family == "deye_3ph_lv" {
            format!("{generation_label}LP3")
        } else {
            format!("{generation_label}HP3")
        };
        let label = if generation_label.is_empty() {
            format!("Deye {} {kw} kW", if family == "deye_3ph_lv" { "3-fase LV" } else { "3-fase HV" })
        } else {
            format!("SUN-{kw}K-{suffix}")
        };
        format!("{label} ({mppt_count} MPPT · {phases} fase · {battery_inputs} batterij-ingang)")
    } else if family == "deye_1ph_lv" {
        format!("Deye 1-fase LV {kw} kW ({mppt_count} MPPT · {battery_inputs} batterij-ingang)")
    } else if device_type != 0 {
        format!("Deye onbekend platform 0x{device_type:04X}")
    } else {
        "Deye onbekend".to_string()
    }
}

fn swap_word(value: u16) -> u16 {
    value.rotate_left(8)
}

// ---------------------------------------------------------------------------
// Transport: Modbus TCP en Solarman V5
// ---------------------------------------------------------------------------

enum DeyeTransport {
    Modbus(ModbusClient),
    Solarman(SolarmanV5),
}

/// Eén Deye-verbinding. `byte_swap` volgt Python's `ByteSwapTransport`:
/// gateways die elk 16-bit register byte-swappen worden na de identiteitslezing
/// op zowel lezen als schrijven gecorrigeerd.
struct DeyeLink {
    inner: DeyeTransport,
    byte_swap: bool,
}

impl DeyeLink {
    fn new(inner: DeyeTransport) -> Self {
        Self {
            inner,
            byte_swap: false,
        }
    }
    fn set_byte_swap(&mut self, byte_swap: bool) {
        self.byte_swap = byte_swap;
    }
    fn close(&mut self) {
        match &mut self.inner {
            DeyeTransport::Modbus(client) => client.close(),
            DeyeTransport::Solarman(client) => client.close(),
        }
    }
    async fn read_holding(&mut self, address: u16, count: u16) -> Result<Vec<u16>, String> {
        let mut values = match &mut self.inner {
            DeyeTransport::Modbus(client) => client
                .read_holding(address, count)
                .await
                .map_err(|err| err.to_string()),
            DeyeTransport::Solarman(client) => client
                .read_holding(address, count)
                .await
                .map_err(|err| err.to_string()),
        }?;
        if self.byte_swap {
            for value in &mut values {
                *value = swap_word(*value);
            }
        }
        Ok(values)
    }
    async fn write_registers(&mut self, address: u16, values: &[u16]) -> Result<(), String> {
        let payload: Vec<u16> = if self.byte_swap {
            values.iter().map(|value| swap_word(*value)).collect()
        } else {
            values.to_vec()
        };
        match &mut self.inner {
            DeyeTransport::Modbus(client) => client
                .write_registers(address, &payload)
                .await
                .map_err(|err| err.to_string()),
            DeyeTransport::Solarman(client) => client
                .write_registers(address, &payload)
                .await
                .map_err(|err| err.to_string()),
        }
    }
    async fn write_register(&mut self, address: u16, value: u16) -> Result<(), String> {
        let payload = if self.byte_swap {
            swap_word(value)
        } else {
            value
        };
        match &mut self.inner {
            DeyeTransport::Modbus(client) => client
                .write_register(address, payload)
                .await
                .map_err(|err| err.to_string()),
            DeyeTransport::Solarman(client) => client
                .write_register(address, payload)
                .await
                .map_err(|err| err.to_string()),
        }
    }
}

struct SolarmanV5 {
    host: String,
    port: u16,
    serial: u32,
    unit_id: u8,
    timeout: Duration,
    stream: Option<TcpStream>,
    sequence: u8,
}

impl SolarmanV5 {
    fn new(host: &str, port: u16, serial: u32, unit_id: u8, timeout_s: f64) -> Self {
        Self {
            host: host.trim().to_string(),
            port: port.max(1),
            serial,
            unit_id,
            timeout: Duration::from_secs_f64(timeout_s.clamp(1.0, 60.0)),
            stream: None,
            sequence: 0,
        }
    }
    fn close(&mut self) {
        self.stream = None;
    }
    async fn ensure(&mut self) -> Result<(), String> {
        if self.stream.is_some() {
            return Ok(());
        }
        if self.host.is_empty() {
            return Err("Solarman V5: host ontbreekt".into());
        }
        if self.serial == 0 {
            return Err("Solarman V5 vereist het serienummer van de logger (staat op de dongle)".into());
        }
        let address = format!("{}:{}", self.host, self.port);
        let stream = tokio::time::timeout(self.timeout, TcpStream::connect(&address))
            .await
            .map_err(|_| format!("Solarman V5 verbinden met {address} time-out"))?
            .map_err(|err| format!("Solarman V5 verbinden met {address} mislukt: {err}"))?;
        let _ = stream.set_nodelay(true);
        self.stream = Some(stream);
        Ok(())
    }
    fn rtu_request(&self, pdu: &[u8]) -> Vec<u8> {
        let mut frame = vec![self.unit_id];
        frame.extend_from_slice(pdu);
        let crc = crc16_modbus(&frame);
        frame.push((crc & 0xFF) as u8);
        frame.push((crc >> 8) as u8);
        frame
    }
    fn v5_frame(&mut self, modbus: &[u8]) -> Vec<u8> {
        self.sequence = if self.sequence == 0 { 1 } else { self.sequence.wrapping_add(1) };
        if self.sequence == 0 {
            self.sequence = 1;
        }
        let length = (15 + modbus.len()) as u16;
        let mut frame = Vec::with_capacity(28 + modbus.len());
        frame.push(0xA5);
        frame.extend_from_slice(&length.to_le_bytes());
        frame.push(0x10);
        frame.push(0x45); // request
        frame.extend_from_slice(&(self.sequence as u16).to_le_bytes());
        frame.extend_from_slice(&self.serial.to_le_bytes());
        frame.push(0x02); // frametype
        frame.extend_from_slice(&[0, 0]); // sensortype
        frame.extend_from_slice(&[0, 0, 0, 0]); // delivery time
        frame.extend_from_slice(&[0, 0, 0, 0]); // power-on time
        frame.extend_from_slice(&[0, 0, 0, 0]); // offset time
        frame.extend_from_slice(modbus);
        let checksum: u8 = frame[1..].iter().fold(0u8, |acc, byte| acc.wrapping_add(*byte));
        frame.push(checksum);
        frame.push(0x15);
        frame
    }

    fn parse_rtu(frame: &[u8], unit_id: u8, function: u8) -> Option<Result<Vec<u16>, String>> {
        if frame.len() < 5 || frame[0] != unit_id {
            return None;
        }
        let crc = crc16_modbus(&frame[..frame.len() - 2]);
        if frame[frame.len() - 2] != (crc & 0xFF) as u8 || frame[frame.len() - 1] != (crc >> 8) as u8 {
            return None;
        }
        let response_function = frame[1];
        if response_function == (function | 0x80) {
            let code = frame[2];
            return Some(Err(format!(
                "Solarman Modbus-exception op functie 0x{function:02X}: code {code}"
            )));
        }
        if response_function != function {
            return None;
        }
        match function {
            0x03 => {
                let byte_count = frame[2] as usize;
                if frame.len() != 3 + byte_count + 2 || byte_count % 2 != 0 {
                    return None;
                }
                let registers = frame[3..3 + byte_count]
                    .chunks_exact(2)
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                    .collect();
                Some(Ok(registers))
            }
            0x06 | 0x10 => {
                if frame.len() != 8 {
                    return None;
                }
                Some(Ok(Vec::new()))
            }
            _ => None,
        }
    }

    async fn exchange(&mut self, pdu: Vec<u8>, function: u8) -> Result<Vec<u16>, String> {
        self.ensure().await?;
        let rtu = self.rtu_request(&pdu);
        let request = self.v5_frame(&rtu);
        let timeout = self.timeout;
        let serial = self.serial;
        let unit_id = self.unit_id;
        let sequence = self.sequence;
        let stream = self.stream.as_mut().ok_or_else(|| "Solarman-verbinding ontbreekt".to_string())?;
        let result: Result<Vec<u16>, String> = tokio::time::timeout(timeout, async {
            stream
                .write_all(&request)
                .await
                .map_err(|err| format!("Solarman schrijven mislukt: {err}"))?;
            loop {
                let mut head = [0u8; 3];
                stream
                    .read_exact(&mut head)
                    .await
                    .map_err(|err| format!("Solarman lezen mislukt: {err}"))?;
                if head[0] != 0xA5 {
                    return Err("Solarman-antwoord begint niet met 0xA5".to_string());
                }
                let payload_len = u16::from_le_bytes([head[1], head[2]]) as usize;
                let total = 13 + payload_len;
                if !(28..=1024).contains(&total) {
                    return Err(format!("ongeldige Solarman-framelengte {total}"));
                }
                let mut frame = vec![0u8; total];
                frame[..3].copy_from_slice(&head);
                stream
                    .read_exact(&mut frame[3..])
                    .await
                    .map_err(|err| format!("Solarman frame lezen mislukt: {err}"))?;
                if frame[total - 1] != 0x15 {
                    return Err("Solarman-frame heeft ongeldig eindbyte".into());
                }
                let checksum: u8 = frame[1..total - 2]
                    .iter()
                    .fold(0u8, |acc, byte| acc.wrapping_add(*byte));
                if frame[total - 2] != checksum {
                    return Err("Solarman-frame heeft ongeldige checksum".into());
                }
                let frame_serial = u32::from_le_bytes([frame[7], frame[8], frame[9], frame[10]]);
                if frame_serial != serial {
                    return Err("Solarman-antwoord heeft ander logger-serienummer".into());
                }
                let control = frame[4];
                if control != 0x15 {
                    // Keep-alive/handshake-frame: negeren en verder lezen.
                    continue;
                }
                if frame[5] != sequence {
                    continue;
                }
                // De Modbus-RTU-payload begint in de praktijk op byte 25 of 26;
                // probeer beide (en een kleine marge) en valideer met CRC.
                let body = &frame[..total - 2];
                for start in [25usize, 26, 24, 27, 23, 22] {
                    if start < body.len() {
                        if let Some(parsed) = Self::parse_rtu(&body[start..], unit_id, function) {
                            return parsed;
                        }
                    }
                }
                return Err("Solarman-frame bevat geen geldige Modbus-RTU-respons".into());
            }
        })
        .await
        .map_err(|_| "Solarman-antwoord time-out".to_string())?;
        if result.is_err() {
            self.close();
        }
        result
    }

    async fn read_holding(&mut self, address: u16, count: u16) -> Result<Vec<u16>, String> {
        let mut pdu = Vec::with_capacity(5);
        pdu.push(0x03);
        pdu.extend_from_slice(&address.to_be_bytes());
        pdu.extend_from_slice(&count.to_be_bytes());
        let values = self.exchange(pdu, 0x03).await?;
        if values.len() != count as usize {
            return Err(format!("Solarman gaf {} registers, verwacht {count}", values.len()));
        }
        Ok(values)
    }

    #[allow(dead_code)]
    async fn write_registers(&mut self, address: u16, values: &[u16]) -> Result<(), String> {
        let mut pdu = Vec::with_capacity(6 + values.len() * 2);
        pdu.push(0x10);
        pdu.extend_from_slice(&address.to_be_bytes());
        pdu.extend_from_slice(&(values.len() as u16).to_be_bytes());
        pdu.push((values.len() * 2) as u8);
        for value in values {
            pdu.extend_from_slice(&value.to_be_bytes());
        }
        match self.exchange(pdu, 0x10).await {
            Ok(_) => Ok(()),
            Err(err) if err.contains("illegal function") || err.contains("code 1") => {
                self.write_register(address, values.first().copied().unwrap_or(0)).await
            }
            Err(err) => Err(err),
        }
    }

    async fn write_register(&mut self, address: u16, value: u16) -> Result<(), String> {
        let mut pdu = Vec::with_capacity(5);
        pdu.push(0x06);
        pdu.extend_from_slice(&address.to_be_bytes());
        pdu.extend_from_slice(&value.to_be_bytes());
        self.exchange(pdu, 0x06).await.map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// Identiteit lezen
// ---------------------------------------------------------------------------

async fn read_identity_raw(
    link: &mut DeyeLink,
    swap: bool,
) -> Result<DeyeIdentity, String> {
    let mut raw: BTreeMap<u16, u16> = BTreeMap::new();
    for (start, count) in [(0u16, 16u16), (16, 16), (32, 16), (48, 12)] {
        let values = link.read_holding(start, count).await?;
        if values.len() != count as usize {
            return Err(format!("identiteitsblok {start} gaf {} registers, verwacht {count}", values.len()));
        }
        for (index, value) in values.iter().enumerate() {
            let word = if swap { swap_word(*value) } else { *value };
            raw.insert(start + index as u16, word);
        }
    }
    let allow_remote = match link.read_holding(ALLOW_REMOTE_REGISTER, 1).await {
        Ok(values) if !values.is_empty() => {
            let word = if swap { swap_word(values[0]) } else { values[0] };
            raw.insert(ALLOW_REMOTE_REGISTER, word);
            Some(((word >> 14) & 0x3) == 0x3)
        }
        _ => None,
    };
    let grid_relay_closed = match link.read_holding(GRID_RELAY_REGISTER, 1).await {
        Ok(values) if !values.is_empty() => {
            let word = if swap { swap_word(values[0]) } else { values[0] };
            raw.insert(GRID_RELAY_REGISTER, word);
            Some(word & GRID_RELAY_MASK != 0)
        }
        _ => None,
    };
    let reg = |address: u16| *raw.get(&address).unwrap_or(&0);
    let device_type = reg(0);
    let generation = reg(28) as i64;
    let rated_power_w = (((reg(21) as u32) << 16) | reg(20) as u32) as f64 * 0.1;
    let mppt_phases = reg(22);
    let mppt_count = {
        let value = ((mppt_phases >> 8) & 0xFF) as i64;
        if value == 0 { 2 } else { value }
    };
    let phases = {
        let value = (mppt_phases & 0xFF) as i64;
        if value == 0 { 3 } else { value }
    };
    let battery_inputs = {
        let value = reg(24) as i64;
        if value == 0 { 1 } else { value }
    };
    let split_phase = reg(25) == 1;
    let mut serial_bytes = Vec::new();
    for address in 3..8u16 {
        let value = reg(address);
        serial_bytes.push((value >> 8) as u8);
        serial_bytes.push((value & 0xFF) as u8);
    }
    let serial = String::from_utf8_lossy(&serial_bytes)
        .trim_matches(|c: char| c == '\0' || c == ' ')
        .to_string();
    let protocol_version = {
        let value = reg(2);
        if value != 0 { value as i64 } else { reg(8) as i64 }
    };
    let family = family_for_device_type(device_type);
    let model_label = derive_model_label(device_type, generation, rated_power_w, mppt_count, phases, battery_inputs);
    Ok(DeyeIdentity {
        device_type,
        protocol_version,
        serial,
        rated_power_w,
        mppt_count,
        phases,
        battery_inputs,
        split_phase,
        generation,
        grid_standard: reg(26) as i64,
        allow_remote,
        grid_relay_closed,
        family,
        model_label,
        byte_swap: swap,
        raw,
    })
}

async fn read_identity_auto(link: &mut DeyeLink) -> Result<DeyeIdentity, String> {
    let direct = read_identity_raw(link, false).await?;
    if direct.family != "unsupported" {
        return Ok(direct);
    }
    let swapped = match read_identity_raw(link, true).await {
        Ok(identity) => identity,
        Err(_) => return Ok(direct),
    };
    if swapped.family == "unsupported" {
        return Ok(direct);
    }
    if (1000.0..=200_000.0).contains(&swapped.rated_power_w) {
        return Ok(swapped);
    }
    // Alleen het device type was byte-geswapt; herstel de familie en houd de
    // overige direct gelezen registers.
    let label = derive_model_label(
        swapped.device_type,
        direct.generation,
        direct.rated_power_w,
        direct.mppt_count,
        direct.phases,
        direct.battery_inputs,
    );
    Ok(DeyeIdentity {
        device_type: swapped.device_type,
        family: swapped.family,
        model_label: label,
        byte_swap: false,
        ..direct
    })
}

// ---------------------------------------------------------------------------
// Adapterstate en Remote Mode-controller
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ControllerState {
    remote_active: bool,
    degraded: bool,
    degraded_warned: bool,
    disabled_after_error: bool,
    last_pct: i32,
    requested_w: f64,
    applied_w: f64,
    watchdog_s: u32,
    heartbeat_s: u32,
    last_heartbeat: Option<DateTime<Utc>>,
    last_write: Option<DateTime<Utc>>,
    last_error: String,
    allow_grid_charge: bool,
    charge_limit_w: f64,
    target_until: Option<DateTime<Utc>>,
    pending_target: f64,
    pending_check_at: Option<DateTime<Utc>>,
    mismatch_count: i64,
    lost_count: i64,
    rearmed: bool,
    /// Laatst werkende schrijffunctie: FC16 (true) of FC06 (false).
    prefer_fc10: bool,
    last_written: HashMap<u16, u16>,
    import_streak: i64,
    export_streak: i64,
    zero_streak: i64,
    audit: Vec<Value>,
    /// Laatste richting zoals Python's `_last_direction`: "hold", "charge" of
    /// "discharge". Wordt in `/api/status.battery_control` getoond.
    direction: String,
}

impl Default for ControllerState {
    fn default() -> Self {
        Self {
            remote_active: false,
            degraded: false,
            degraded_warned: false,
            disabled_after_error: false,
            last_pct: 0,
            requested_w: 0.0,
            applied_w: 0.0,
            watchdog_s: 0,
            heartbeat_s: 0,
            last_heartbeat: None,
            last_write: None,
            last_error: String::new(),
            allow_grid_charge: false,
            charge_limit_w: 0.0,
            target_until: None,
            pending_target: 0.0,
            pending_check_at: None,
            mismatch_count: 0,
            lost_count: 0,
            rearmed: false,
            prefer_fc10: true,
            last_written: HashMap::new(),
            import_streak: 0,
            export_streak: 0,
            zero_streak: 0,
            audit: Vec::new(),
            direction: "hold".to_string(),
        }
    }
}

#[derive(Debug, Default)]
struct DeyeState {
    identity: Option<DeyeIdentity>,
    profile_id: String,
    control_available: bool,
    high_words_required: bool,
    points: Vec<Point>,
    blocks: Vec<ReadBlock>,
    values: BTreeMap<String, f64>,
    raw: BTreeMap<u16, u16>,
    last_ok: Option<DateTime<Utc>>,
    last_error: String,
    stale_remote_checked: bool,
    startup_notice: String,
    controller: ControllerState,
    consecutive_errors: i64,
    work_mode_raw: BTreeMap<u16, u16>,
    last_identity_at: Option<DateTime<Utc>>,
}

impl ControllerState {
    fn new(watchdog_s: u32) -> Self {
        let watchdog_s = watchdog_s.clamp(10, 18000);
        Self {
            watchdog_s,
            heartbeat_s: (watchdog_s / 4).clamp(5, watchdog_s.saturating_sub(5).max(5)),
            direction: "hold".to_string(),
            ..Default::default()
        }
    }
    fn degrade(&mut self, message: impl Into<String>) {
        self.degraded = true;
        self.remote_active = false;
        self.last_error = message.into();
        self.audit.push(json!({"kind": "degrade", "message": self.last_error.clone()}));
    }
}

pub struct DeyeAdapter {
    core: Arc<AdapterCore>,
    link: Arc<tokio::sync::Mutex<DeyeLink>>,
    state: Arc<tokio::sync::Mutex<DeyeState>>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<tokio::sync::Notify>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    transport_name: String,
    host: String,
    port: u16,
    logger_serial: u32,
    profile_id: String,
    ct_as_grid_meter: bool,
    control_enabled: bool,
    interval_s: f64,
    stale_after_s: f64,
    max_charge_w: f64,
    max_discharge_w: f64,
    min_soc_pct: f64,
    max_soc_pct: f64,
    reserve_soc_pct: f64,
}

impl DeyeAdapter {
    fn pv_assets(&self) -> Vec<AssetConfig> {
        self.core.assets.iter().filter(|a| a.kind == AssetKind::PvInverter).cloned().collect()
    }
    fn battery_assets(&self) -> Vec<AssetConfig> {
        self.core.assets.iter().filter(|a| a.kind == AssetKind::Battery).cloned().collect()
    }
    fn grid_assets(&self) -> Vec<AssetConfig> {
        self.core.assets.iter().filter(|a| a.kind == AssetKind::GridMeter).cloned().collect()
    }

    fn offline_snapshot(&self, now: DateTime<Utc>, detail: &str) -> AdapterSnapshot {
        let mut states = Vec::new();
        for asset in &self.core.assets {
            states.push(AssetState {
                asset_id: asset.id.clone(),
                kind: asset.kind,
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
                detail: detail.to_string(),
                extra: Map::new(),
            });
        }
        AdapterSnapshot {
            states,
            meter: None,
            warnings: self.core.warnings(),
        }
    }

    fn grid_meter(&self, state: &DeyeState, now: DateTime<Utc>) -> Option<MeterReading> {
        let values = &state.values;
        let mut total = values.get("grid_power").copied();
        let phase_powers: Vec<Option<f64>> = (1..=3)
            .map(|index| values.get(&format!("grid_l{index}_power")).copied())
            .collect();
        if total.is_none() && phase_powers.iter().any(Option::is_some) {
            total = Some(phase_powers.iter().filter_map(|v| *v).sum());
        }
        let total = total?;
        let voltages: Vec<f64> = (1..=3)
            .map(|index| values.get(&format!("grid_l{index}_voltage")).copied().unwrap_or(230.0))
            .collect();
        let mut currents = Vec::new();
        for (index, power) in phase_powers.iter().enumerate() {
            let voltage = voltages[index].max(1.0);
            currents.push(match power {
                Some(value) => value.abs() / voltage,
                None => total.abs() / 3.0 / voltage,
            });
        }
        let mut extra = Map::new();
        extra.insert("profile".into(), json!(state.profile_id));
        extra.insert(
            "values".into(),
            serde_json::to_value(&state.values).unwrap_or(Value::Null),
        );
        Some(MeterReading {
            ts: now,
            received_ts: Some(now),
            source_ts: state.last_ok,
            quality: MeasurementQuality::Good,
            sequence: 0,
            power_import_w: total.max(0.0),
            power_export_w: (-total).max(0.0),
            current_l1_a: currents[0],
            current_l2_a: currents[1],
            current_l3_a: currents[2],
            voltage_l1_v: voltages[0],
            voltage_l2_v: voltages[1],
            voltage_l3_v: voltages[2],
            import_energy_kwh: None,
            export_energy_kwh: None,
            gas_m3: None,
            tariff_indicator: None,
            phases: 3,
            source: "deye_ct".to_string(),
            extra,
        })
    }
}

async fn write_reg(
    link: &mut DeyeLink,
    controller: &mut ControllerState,
    address: u16,
    value: u16,
    always: bool,
) -> Result<(), String> {
    if !WRITE_WHITELIST.contains(&address) {
        return Err(format!("register {address} staat niet op de write-whitelist"));
    }
    if !always && controller.last_written.get(&address) == Some(&value) {
        return Ok(());
    }
    // Sommige Deye-gateways (zoals de Waveshare RS485-to-Ethernet module)
    // beantwoorden FC06 niet meer, terwijl FC16 (write multiple) wel werkt.
    // Andere gateways ondersteunen juist alleen FC06. Probeer daarom de
    // laatst werkende functie en val bij een fout één keer terug op de andere.
    let result = if controller.prefer_fc10 {
        match link.write_registers(address, &[value]).await {
            Ok(()) => Ok(()),
            Err(fc10_error) => match link.write_register(address, value).await {
                Ok(()) => {
                    controller.prefer_fc10 = false;
                    Ok(())
                }
                Err(fc06_error) => Err(format!(
                    "FC16 faalde ({fc10_error}); FC06 faalde ({fc06_error})"
                )),
            },
        }
    } else {
        match link.write_register(address, value).await {
            Ok(()) => Ok(()),
            Err(fc06_error) => match link.write_registers(address, &[value]).await {
                Ok(()) => {
                    controller.prefer_fc10 = true;
                    Ok(())
                }
                Err(fc10_error) => Err(format!(
                    "FC06 faalde ({fc06_error}); FC16 faalde ({fc10_error})"
                )),
            },
        }
    };
    result?;
    controller.last_written.insert(address, value);
    controller.last_write = Some(Utc::now());
    controller.audit.push(json!({"kind": "write", "message": format!("{address}={value}")}));
    if controller.audit.len() > 100 {
        controller.audit.remove(0);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    Ok(())
}

async fn release_remote(link: &mut DeyeLink, controller: &mut ControllerState) -> Result<(), String> {
    if !controller.remote_active {
        return Ok(());
    }
    if controller.last_pct != 0 {
        let _ = write_reg(link, controller, REG_POWER, 1, true).await;
    }
    let _ = write_reg(link, controller, REG_POWER, 0, true).await;
    write_reg(link, controller, REG_ENABLE, 0, true).await?;
    controller.remote_active = false;
    controller.last_pct = 0;
    controller.requested_w = 0.0;
    controller.applied_w = 0.0;
    controller.allow_grid_charge = false;
    controller.target_until = None;
    controller.direction = "hold".to_string();
    controller.audit.push(json!({"kind": "release"}));
    Ok(())
}

async fn arm_remote(link: &mut DeyeLink, controller: &mut ControllerState) -> Result<(), String> {
    if controller.remote_active {
        return Ok(());
    }
    controller.last_written.clear();
    let watchdog = controller.watchdog_s as u16;
    write_reg(link, controller, REG_WATCHDOG, watchdog, true).await?;
    write_reg(link, controller, REG_ENABLE, 1, true).await?;
    write_reg(link, controller, REG_WATCHDOG, watchdog, true).await?;
    write_reg(link, controller, REG_SIDE, SIDE_BATTERY, true).await?;
    write_reg(link, controller, REG_STRATEGY, STRATEGY_POWER, true).await?;
    write_reg(link, controller, REG_POWER, 1, true).await?;
    write_reg(link, controller, REG_POWER, 0, true).await?;
    controller.remote_active = true;
    controller.degraded = false;
    controller.degraded_warned = false;
    controller.last_pct = 0;
    controller.direction = "hold".to_string();
    controller.pending_target = 0.0;
    controller.pending_check_at = Some(Utc::now());
    controller.audit.push(json!({"kind": "arm", "message": "Remote Mode geactiveerd"}));
    Ok(())
}

fn power_pct(power_w: f64, rated_power_w: f64) -> i32 {
    if rated_power_w <= 1.0 {
        return 0;
    }
    ((-power_w / rated_power_w * POWER_FULL_SCALE).round() as i64).clamp(-1000, 1000) as i32
}

async fn set_hold(link: &mut DeyeLink, controller: &mut ControllerState, reason: &str) -> Result<(), String> {
    write_reg(link, controller, REG_SIDE, SIDE_BATTERY, false).await?;
    if controller.last_pct != 0 {
        let _ = write_reg(link, controller, REG_POWER, 1, false).await;
        write_reg(link, controller, REG_POWER, 0, false).await?;
    } else if controller.last_written.get(&REG_POWER).copied().unwrap_or(0) != 0 {
        write_reg(link, controller, REG_POWER, 0, false).await?;
    }
    write_reg(link, controller, REG_STRATEGY, STRATEGY_POWER, false).await?;
    controller.last_pct = 0;
    controller.applied_w = 0.0;
    controller.direction = "hold".to_string();
    controller.pending_target = 0.0;
    controller.pending_check_at = Some(Utc::now());
    controller.audit.push(json!({"kind": "hold", "reason": reason}));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn set_active(
    link: &mut DeyeLink,
    controller: &mut ControllerState,
    target_w: f64,
    rated_power_w: f64,
    charge: bool,
    soc_target_pct: f64,
) -> Result<(), String> {
    let pct = power_pct(target_w, rated_power_w);
    if pct == 0 {
        return set_hold(link, controller, "setpoint 0").await;
    }
    write_reg(link, controller, REG_SIDE, SIDE_BATTERY, false).await?;
    write_reg(link, controller, REG_STRATEGY, STRATEGY_POWER, false).await?;
    let soc_target = (soc_target_pct.clamp(0.0, 100.0) * 10.0).round() as i64;
    write_reg(link, controller, REG_SOC, soc_target.clamp(0, 1000) as u16, false).await?;
    write_reg(link, controller, REG_POWER, (pct as i16) as u16, false).await?;
    controller.last_pct = pct;
    controller.applied_w = target_w;
    controller.direction = if charge { "charge" } else { "discharge" }.to_string();
    controller.pending_target = target_w;
    controller.pending_check_at = Some(Utc::now());
    controller.audit.push(json!({
        "kind": if charge { "charge" } else { "discharge" },
        "power_w": target_w,
        "soc_target_pct": soc_target as f64 / 10.0,
    }));
    Ok(())
}

impl DeyeAdapter {
    fn controller_ready(&self, state: &DeyeState) -> Result<(), String> {
        if !self.control_enabled {
            return Err("Deye-besturing staat uit (control_enabled=false)".to_string());
        }
        let Some(identity) = state.identity.as_ref() else {
            return Err("Deye-identiteit nog niet gelezen".into());
        };
        if !identity.control_ready() {
            return Err(if identity.grid_relay_closed != Some(true) {
                "Netrelais open (off-grid) of onbekend; Remote Mode is niet beschikbaar".into()
            } else {
                "Dit Deye-model ondersteunt geen Remote Mode".into()
            });
        }
        if !state.control_available {
            return Err("Dit profiel ondersteunt geen Remote Mode".into());
        }
        if identity.rated_power_w <= 1.0 {
            return Err("Nominaal vermogen kon niet worden gelezen".into());
        }
        if state.controller.degraded || state.controller.disabled_after_error {
            let message = state.controller.last_error.clone();
            return Err(if message.is_empty() {
                "Deye-controller is gedeactiveerd na een fout".into()
            } else {
                message
            });
        }
        Ok(())
    }

    async fn set_power(
        &self,
        state: &mut DeyeState,
        power_w: f64,
        valid_until: Option<DateTime<Utc>>,
        allow_grid_charge: bool,
        max_soc_override: Option<f64>,
    ) -> Result<(bool, bool, String), String> {
        self.controller_ready(state)?;
        let rated = state.identity.as_ref().map(|i| i.rated_power_w).unwrap_or(0.0);
        let now = Utc::now();
        let mut requested = power_w;
        if let Some(until) = valid_until {
            if now > until {
                requested = 0.0;
            }
        }
        let soc = state.values.get("battery_soc").copied();
        let ceiling = max_soc_override.unwrap_or(self.max_soc_pct).clamp(0.0, 100.0);
        let mut target = if soc.is_none() || requested.abs() < (20.0_f64).max(rated / 1000.0) {
            0.0
        } else if requested > 0.0 {
            let limit = self.max_charge_w.min(rated).max(0.0);
            let mut value = requested.min(limit);
            if soc.map(|value| value >= ceiling - 0.5).unwrap_or(false) {
                value = 0.0;
            }
            value
        } else {
            let limit = self.min_soc_pct.max(0.0); // placeholder use below
            let _ = limit;
            let limit = self.max_discharge_w.min(rated).max(0.0);
            let mut value = requested.max(-limit);
            if soc.map(|value| value <= self.reserve_soc_pct + 0.5).unwrap_or(false) {
                value = 0.0;
            }
            value
        };
        state.controller.requested_w = requested;
        state.controller.target_until = valid_until;
        let grid_charge = allow_grid_charge && target > 0.0;
        state.controller.allow_grid_charge = grid_charge;
        if target > 0.0 {
            // Zonder toestemming voor netladen beginnen we conservatief (max
            // 300 W) en regel de limiter bij op basis van de netmeter.
            let initial = if grid_charge { target } else { target.min(300.0) };
            state.controller.charge_limit_w = initial;
            target = initial;
        } else {
            state.controller.charge_limit_w = 0.0;
        }
        let mut link = self.link.lock().await;
        if !state.controller.remote_active {
            arm_remote(&mut link, &mut state.controller).await?;
        }
        let outcome = if target.abs() < 1.0 {
            set_hold(&mut link, &mut state.controller, "setpoint 0").await
        } else if target > 0.0 {
            set_active(&mut link, &mut state.controller, target, rated, true, ceiling).await
        } else {
            set_active(&mut link, &mut state.controller, target, rated, false, self.reserve_soc_pct).await
        };
        match outcome {
            Ok(()) => {
                state.controller.last_error.clear();
                let message = if target.abs() < 1.0 {
                    "hold (0 W)".to_string()
                } else if (target - requested).abs() > 1.0 {
                    format!("setpoint begrensd van {requested:.0} W naar {target:.0} W")
                } else {
                    format!("{} {:.0} W", if target > 0.0 { "laden" } else { "ontladen" }, target.abs())
                };
                Ok((true, true, message))
            }
            Err(err) => {
                state.controller.last_error = err.clone();
                Err(err)
            }
        }
    }

    /// Port van `DeyePlugin.control_status` + `DeyeRemoteController.status`:
    /// de besturingsstatus voor `GET /api/status` (`battery_control`).
    ///
    /// Python gaf bij een ontbrekende controller alleen `enabled`, `ready`,
    /// `state`, `reason` en `remote_active` terug. Hier is de vorm altijd
    /// volledig; `control_enabled` staat er altijd in en `reason` is ook
    /// gevuld wanneer de controller wel bestaat. `state` volgt de
    /// Python-toestanden (disabled, not_started, offline, degraded, hold,
    /// active, idle).
    fn control_status_snapshot(&self) -> Option<Value> {
        let state = self.state.try_lock().ok()?;
        let controller = &state.controller;
        let identity_ok = state
            .identity
            .as_ref()
            .map(|identity| identity.control_ready())
            .unwrap_or(false);
        let rated = state
            .identity
            .as_ref()
            .map(|identity| identity.rated_power_w)
            .unwrap_or(0.0);
        // Python's `DeyeRemoteController.ready` kijkt naar besturing aan,
        // identiteit, profiel en nominaal vermogen; degraded/offline zijn
        // aparte toestanden en maken `ready` niet onwaar. Het uitvoeren van
        // setpoints gebruikt nog steeds de strikte `controller_ready`.
        let ready = self.control_enabled && identity_ok && state.control_available && rated > 1.0;
        let state_name = if !self.control_enabled {
            "disabled"
        } else if controller.degraded {
            if controller.last_error.starts_with("off-grid") {
                "offline"
            } else {
                "degraded"
            }
        } else if !identity_ok || !state.control_available || rated <= 1.0 {
            "not_started"
        } else if controller.remote_active {
            if controller.direction == "hold" {
                "hold"
            } else {
                "active"
            }
        } else {
            "idle"
        };
        let audit: Vec<Value> = controller
            .audit
            .iter()
            .rev()
            .take(20)
            .rev()
            .cloned()
            .collect();
        Some(json!({
            "enabled": self.control_enabled,
            "ready": ready,
            "reason": self.controller_ready(&state).err().unwrap_or_default(),
            "state": state_name,
            "remote_active": controller.remote_active,
            "requested_w": round_to(controller.requested_w, 1),
            "applied_w": round_to(controller.applied_w, 1),
            "last_pct": controller.last_pct,
            "direction": controller.direction,
            "watchdog_s": controller.watchdog_s,
            "heartbeat_s": controller.heartbeat_s,
            "last_heartbeat": controller.last_heartbeat.map(|t| t.to_rfc3339()),
            "last_write": controller.last_write.map(|t| t.to_rfc3339()),
            "charge_limit_w": round_to(controller.charge_limit_w, 1),
            "allow_grid_charge": controller.allow_grid_charge,
            "mismatch_count": controller.mismatch_count,
            "last_error": controller.last_error,
            "audit": audit,
            "control_enabled": self.control_enabled,
        }))
    }
}

async fn heartbeat_if_needed(link: &mut DeyeLink, controller: &mut ControllerState) -> Result<(), String> {
    if !controller.remote_active || controller.degraded {
        return Ok(());
    }
    let now = Utc::now();
    let due = controller
        .last_heartbeat
        .map(|last| (now - last).num_seconds() >= controller.heartbeat_s as i64)
        .unwrap_or(true);
    if !due {
        return Ok(());
    }
    match write_reg(link, controller, REG_WATCHDOG, controller.watchdog_s as u16, true).await {
        Ok(()) => {
            controller.last_heartbeat = Some(now);
            Ok(())
        }
        Err(err) => {
            controller.degrade(format!("heartbeat: {err}"));
            Err(err)
        }
    }
}

async fn observe_controller(
    link: &mut DeyeLink,
    controller: &mut ControllerState,
    values: &BTreeMap<String, f64>,
    rated_power_w: f64,
    max_charge_w: f64,
    max_soc_pct: f64,
    reserve_soc_pct: f64,
) -> Result<(), String> {
    if !controller.remote_active || controller.degraded || rated_power_w <= 1.0 {
        return Ok(());
    }
    let now = Utc::now();
    if let Some(relay) = values.get("grid_relay") {
        if (*relay as i64 & 0x04) == 0 {
            let _ = release_remote(link, controller).await;
            controller.degrade("off-grid: netrelais open");
            return Ok(());
        }
    }
    let remote_raw = values.get("remote_mode_raw").copied().unwrap_or(1.0);
    if remote_raw == 0.0 {
        controller.lost_count += 1;
        if controller.lost_count == 2 && !controller.rearmed {
            controller.rearmed = true;
            let _ = arm_remote(link, controller).await;
        } else if controller.lost_count >= 4 {
            controller.degrade("Remote Mode bleef uit na herarmen");
            return Ok(());
        }
    } else {
        controller.lost_count = 0;
        controller.rearmed = false;
    }
    if let Some(until) = controller.target_until {
        if now > until {
            controller.target_until = None;
            controller.requested_w = 0.0;
            let _ = set_hold(link, controller, "setpoint verlopen").await;
            return Ok(());
        }
    }
    let soc = values.get("battery_soc").copied();
    let charging = controller.requested_w > 0.0;
    if charging {
        if soc.map(|value| value >= max_soc_pct - 0.5).unwrap_or(false) {
            controller.requested_w = 0.0;
            controller.charge_limit_w = 0.0;
            let _ = set_hold(link, controller, "max. SOC bereikt").await;
            return Ok(());
        }
        if !controller.allow_grid_charge {
            // Zero-export laadlimiter: houd rekening met netimport/-export.
            if let Some(grid) = values.get("grid_power").copied() {
                let mut new_limit = controller.charge_limit_w;
                if grid > 100.0 {
                    controller.import_streak += 1;
                    controller.export_streak = 0;
                    controller.zero_streak = 0;
                    if controller.import_streak >= 2 {
                        new_limit = (new_limit - 500.0).max(0.0);
                    }
                } else if grid < -100.0 {
                    controller.export_streak += 1;
                    controller.import_streak = 0;
                    controller.zero_streak = 0;
                    if controller.export_streak >= 2 {
                        new_limit = (new_limit + 500.0).min(controller.requested_w);
                    }
                } else {
                    controller.zero_streak += 1;
                    controller.import_streak = 0;
                    controller.export_streak = 0;
                    if controller.zero_streak >= 3 {
                        new_limit = (new_limit + 250.0).min(controller.requested_w);
                    }
                }
                new_limit = new_limit.max(0.0).min(controller.requested_w).min(max_charge_w);
                if (new_limit - controller.charge_limit_w).abs() >= 100.0 || new_limit == 0.0 {
                    controller.charge_limit_w = new_limit;
                    if new_limit <= 1.0 {
                        let _ = set_hold(link, controller, "laadlimiter: geen PV-overschot").await;
                    } else {
                        let _ = set_active(link, controller, new_limit, rated_power_w, true, max_soc_pct).await;
                    }
                }
            }
        }
    } else if controller.requested_w < 0.0 {
        if soc.map(|value| value <= reserve_soc_pct + 0.5).unwrap_or(false) {
            controller.requested_w = 0.0;
            let _ = set_hold(link, controller, "reserve-SOC bereikt").await;
            return Ok(());
        }
    }
    // Effectiviteitscontrole: drie opeenvolgende afwijkingen -> degradeer.
    if let Some(check_at) = controller.pending_check_at {
        if (now - check_at).num_seconds() >= 10 {
            if let Some(measured) = values.get("battery_power").copied() {
                let tolerance = 60.0_f64.max(controller.pending_target.abs() * 0.30);
                if (measured - controller.pending_target).abs() > tolerance {
                    controller.mismatch_count += 1;
                } else {
                    controller.mismatch_count = 0;
                }
                if controller.mismatch_count >= 3 {
                    let message = format!(
                        "omvormer volgt setpoint niet (target {:.0} W, gemeten {:.0} W)",
                        controller.pending_target, measured
                    );
                    let _ = release_remote(link, controller).await;
                    controller.degrade(message);
                    return Ok(());
                }
                controller.pending_check_at = Some(now);
            }
        }
    }
    Ok(())
}

struct DeyeTaskHandle {
    core: Arc<AdapterCore>,
    link: Arc<tokio::sync::Mutex<DeyeLink>>,
    state: Arc<tokio::sync::Mutex<DeyeState>>,
    profile_id: String,
    control_enabled: bool,
    max_charge_w: f64,
    max_soc_pct: f64,
    reserve_soc_pct: f64,
}

impl DeyeTaskHandle {
    async fn poll_once(&self) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let mut link = self.link.lock().await;
        let now = Utc::now();
        let identity_due = state.identity.is_none()
            || state
                .last_identity_at
                .map(|last| (now - last).num_seconds() >= 60)
                .unwrap_or(true);
        if identity_due {
            link.set_byte_swap(false);
            let identity = read_identity_auto(&mut link).await?;
            link.set_byte_swap(identity.byte_swap);
            let mut chosen: Option<(&'static str, bool, Vec<Point>)> = None;
            if !self.profile_id.is_empty() && self.profile_id != "auto" {
                if let Some((id, device_type, hv, points)) = profile_for_id(&self.profile_id) {
                    let matches = identity.device_type == device_type
                        || (id == "deye_3ph_hv"
                            && (identity.device_type == 0x0600 || identity.device_type == 0x0601));
                    if matches {
                        chosen = Some((id, hv, points));
                    } else {
                        self.core.warning(&format!(
                            "Deye-profiel {} past niet bij device type 0x{:04X}; automatische detectie gebruikt",
                            id, identity.device_type
                        ));
                    }
                }
            }
            if chosen.is_none() {
                chosen = profile_for_device_type(identity.device_type);
            }
            state.identity = Some(identity.clone());
            state.last_identity_at = Some(now);
            match chosen {
                Some((profile_id, high_words_required, points)) => {
                    state.profile_id = profile_id.to_string();
                    state.high_words_required = high_words_required;
                    state.control_available = profile_id == "deye_3ph_lv" || profile_id == "deye_3ph_hv";
                    state.points = filtered_points(points, &identity);
                    state.blocks = build_read_blocks(&state.points, high_words_required);
                    if state.controller.watchdog_s == 0 {
                        state.controller.watchdog_s = 120;
                    }
                }
                None => {
                    let message = format!(
                        "geen Deye-profiel voor device type 0x{:04X}",
                        identity.device_type
                    );
                    state.profile_id.clear();
                    state.control_available = false;
                    state.points.clear();
                    state.blocks.clear();
                    state.last_error = message.clone();
                    drop(state);
                    self.core.set_health(DeviceHealth::Degraded, &message);
                    self.core.warning(&format!("Deye: {message}"));
                    return Err(message);
                }
            }
        }
        if !state.stale_remote_checked {
            // Port van Python `DeyeRemoteController.rearm("start na
            // herstart/update")`: na een HEMS-herstart of add-on-update valt
            // de Deye terug op zijn eigen lokale (CT-)regeling. Zonder
            // expliciete herarm blijft hij lokaal regelen tot de volgende
            // toevallige setpointopdracht en kan hij bijvoorbeeld de auto
            // laden terwijl het plan 0 W voorschrijft. Daarom zetten we de
            // batterij direct na het lezen van de identiteit expliciet op
            // hold (0 W), net als de Python-referentie.
            state.stale_remote_checked = true;
            let identity_ok = state
                .identity
                .as_ref()
                .map(|identity| identity.control_ready())
                .unwrap_or(false);
            let rated = state
                .identity
                .as_ref()
                .map(|identity| identity.rated_power_w)
                .unwrap_or(0.0);
            if !self.core.safe_mode()
                && self.control_enabled
                && state.control_available
                && identity_ok
                && rated > 1.0
            {
                let mut last_error: Option<String> = None;
                let mut rearmed = false;
                for attempt in 0..2 {
                    if attempt > 0 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    if let Err(err) =
                        arm_remote(&mut link, &mut state.controller).await
                    {
                        last_error = Some(err);
                        continue;
                    }
                    match set_hold(
                        &mut link,
                        &mut state.controller,
                        "start na herstart/update",
                    )
                    .await
                    {
                        Ok(()) => {
                            rearmed = true;
                            break;
                        }
                        Err(err) => last_error = Some(err),
                    }
                }
                if rearmed {
                    state.startup_notice =
                        "Deye Remote Mode hersteld; accu op hold (0 W) na herstart/update."
                            .to_string();
                } else {
                    let message = format!(
                        "Deye Remote Mode herstellen mislukt: {}",
                        last_error.unwrap_or_else(|| "onbekende fout".to_string())
                    );
                    state.startup_notice = message.clone();
                    self.core.warning(&message);
                }
            }
        }
        if state.points.is_empty() || state.blocks.is_empty() {
            return Err("geen bruikbare Deye-punten voor dit profiel".to_string());
        }
        let blocks = state.blocks.clone();
        let points = state.points.clone();
        let high_words_required = state.high_words_required;
        let mut raw: BTreeMap<u16, u16> = BTreeMap::new();
        for block in blocks {
            let values = link.read_holding(block.start, block.count).await?;
            if values.len() != block.count as usize {
                return Err(format!(
                    "blok {}+{} gaf {} registers",
                    block.start,
                    block.count,
                    values.len()
                ));
            }
            for (offset, value) in values.iter().enumerate() {
                raw.insert(block.start + offset as u16, *value);
            }
        }
        if !high_words_required {
            for high in high_addresses(&points) {
                if let Ok(values) = link.read_holding(high, 1).await {
                    if let Some(value) = values.first() {
                        raw.insert(high, *value);
                    }
                }
            }
        }
        for optional in [ALLOW_REMOTE_REGISTER, GRID_RELAY_REGISTER] {
            if let Ok(values) = link.read_holding(optional, 1).await {
                if let Some(value) = values.first() {
                    raw.insert(optional, *value);
                }
            }
        }
        let mut work_mode: BTreeMap<u16, u16> = BTreeMap::new();
        if let Ok(values) = link.read_holding(141, 6).await {
            for (offset, value) in values.iter().enumerate() {
                work_mode.insert(141 + offset as u16, *value);
            }
        }
        if self.control_enabled {
            if let Ok(values) = link.read_holding(REG_ENABLE, 11).await {
                for (offset, value) in values.iter().enumerate() {
                    raw.insert(REG_ENABLE + offset as u16, *value);
                }
            }
        }
        let mut values = decode_points(&points, &raw);
        if let Some(value) = raw.get(&ALLOW_REMOTE_REGISTER) {
            values.insert("allow_remote".to_string(), *value as f64);
        }
        if let Some(value) = raw.get(&GRID_RELAY_REGISTER) {
            values.insert("grid_relay".to_string(), *value as f64);
        }
        if let Some(value) = raw.get(&REG_ENABLE) {
            values.insert("remote_mode_raw".to_string(), *value as f64);
        }
        if let Some(value) = raw.get(&REG_WATCHDOG) {
            values.insert("watchdog_raw".to_string(), *value as f64);
        }
        if let Some(value) = raw.get(&REG_POWER) {
            values.insert("remote_power_raw".to_string(), *value as f64);
        }
        state.raw = raw;
        state.values = values;
        state.work_mode_raw = work_mode;
        state.last_ok = Some(now);
        state.last_error.clear();
        state.consecutive_errors = 0;
        let identity_ok = state
            .identity
            .as_ref()
            .map(|identity| identity.control_ready())
            .unwrap_or(false);
        if self.control_enabled && identity_ok && state.control_available {
            let rated = state
                .identity
                .as_ref()
                .map(|identity| identity.rated_power_w)
                .unwrap_or(0.0);
            if let Err(err) = heartbeat_if_needed(&mut link, &mut state.controller).await {
                state.last_error = err;
            }
            let DeyeState {
                controller,
                values,
                ..
            } = &mut *state;
            if let Err(err) = observe_controller(
                &mut link,
                controller,
                values,
                rated,
                self.max_charge_w,
                self.max_soc_pct,
                self.reserve_soc_pct,
            )
            .await
            {
                state.last_error = err;
            }
        } else if state.controller.remote_active {
            let _ = release_remote(&mut link, &mut state.controller).await;
        }
        if state.controller.degraded && !state.controller.degraded_warned {
            state.controller.degraded_warned = true;
            self.core.warning(&format!(
                "Deye-besturing gedeactiveerd: {}",
                state.controller.last_error
            ));
        }
        drop(state);
        let model = {
            let guard = self.state.lock().await;
            guard
                .identity
                .as_ref()
                .map(|identity| identity.model_label.clone())
                .unwrap_or_else(|| "Deye".to_string())
        };
        self.core
            .set_health(DeviceHealth::Online, &format!("{model} online"));
        Ok(())
    }
}

#[async_trait]
impl Adapter for DeyeAdapter {
    fn adapter_type(&self) -> &'static str {
        "deye"
    }

    fn core(&self) -> &AdapterCore {
        &self.core
    }

    fn meter_priority(&self) -> i32 {
        100
    }

    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        if self.host.is_empty() {
            self.core.set_health(DeviceHealth::Offline, "Deye-host ontbreekt");
            self.core.warning("Deye: host ontbreekt");
            return Ok(());
        }
        if self.transport_name.contains("solarman") && self.logger_serial == 0 {
            self.core
                .set_health(DeviceHealth::Offline, "Solarman-serienummer ontbreekt");
            self.core
                .warning("Deye: Solarman V5 vereist het serienummer van de logger");
            return Ok(());
        }
        if self.task.lock().await.is_some() {
            return Ok(());
        }
        self.stop.store(false, Ordering::Relaxed);
        let handle = DeyeTaskHandle {
            core: self.core.clone(),
            link: self.link.clone(),
            state: self.state.clone(),
            profile_id: self.profile_id.clone(),
            control_enabled: self.control_enabled,
            max_charge_w: self.max_charge_w,
            max_soc_pct: self.max_soc_pct,
            reserve_soc_pct: self.reserve_soc_pct,
        };
        let stop = self.stop.clone();
        let stop_notify = self.stop_notify.clone();
        let interval_s = self.interval_s;
        let link = self.link.clone();
        let state = self.state.clone();
        let core = self.core.clone();
        let task = tokio::spawn(async move {
            let mut backoff = 1.0_f64;
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let started = std::time::Instant::now();
                match handle.poll_once().await {
                    Ok(()) => {
                        backoff = 1.0;
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs_f64(interval_s.max(2.0))) => {}
                            _ = stop_notify.notified() => break,
                        }
                    }
                    Err(err) => {
                        {
                            let mut guard = state.lock().await;
                            guard.last_error = err.clone();
                            guard.consecutive_errors += 1;
                            if guard.controller.remote_active {
                                let mut link_guard = link.lock().await;
                                let _ = release_remote(&mut link_guard, &mut guard.controller).await;
                            }
                            guard.last_identity_at = None;
                        }
                        link.lock().await.close();
                        core.set_health(DeviceHealth::Offline, &err);
                        core.warning(&format!("Deye {}: {err}", core.adapter_id()));
                        let _ = started.elapsed();
                        let wait = backoff.max(interval_s);
                        backoff = (backoff * 2.0).min(30.0);
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => {}
                            _ = stop_notify.notified() => break,
                        }
                    }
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
            if state.controller.remote_active {
                let mut link = self.link.lock().await;
                let _ = release_remote(&mut link, &mut state.controller).await;
            }
        }
        self.stop.store(true, Ordering::Relaxed);
        self.stop_notify.notify_waiters();
        if let Some(task) = self.task.lock().await.take() {
            let _ = task.await;
        }
        self.link.lock().await.close();
        self.core.set_health(DeviceHealth::Offline, "gestopt");
        Ok(())
    }

    async fn read(&self) -> AdapterSnapshot {
        let now = Utc::now();
        let state = self.state.lock().await;
        let online = state
            .last_ok
            .map(|last| (now - last).num_seconds() <= self.stale_after_s as i64)
            .unwrap_or(false);
        let Some(identity) = state.identity.clone() else {
            drop(state);
            return self.offline_snapshot(now, "Deye-identiteit nog niet gelezen");
        };
        if !online {
            let profile = state.profile_id.clone();
            let last_ok = state.last_ok;
            drop(state);
            let detail = if last_ok.is_none() {
                "nog geen Deye-meting".to_string()
            } else {
                format!("Deye {profile} (meting verouderd)")
            };
            return self.offline_snapshot(now, &detail);
        }
        let profile = state.profile_id.clone();
        let values = state.values.clone();
        let read_only = !self.control_enabled;
        let control_state = if !self.control_enabled {
            "disabled"
        } else if state.controller.degraded {
            "degraded"
        } else if state.controller.remote_active {
            "active"
        } else {
            "idle"
        };
        let mut states: Vec<AssetState> = Vec::new();
        let values_json = serde_json::to_value(&values).unwrap_or(Value::Null);
        let pv_total: f64 = ["pv1_power", "pv2_power", "pv3_power", "pv4_power"]
            .iter()
            .map(|key| values.get(*key).copied().unwrap_or(0.0))
            .sum();
        for (index, asset) in self.pv_assets().iter().enumerate() {
            let mut extra = Map::new();
            extra.insert("values".into(), values_json.clone());
            extra.insert("profile".into(), json!(profile));
            extra.insert("read_only".into(), json!(read_only));
            states.push(AssetState {
                asset_id: asset.id.clone(),
                kind: AssetKind::PvInverter,
                ts: now,
                received_ts: Some(now),
                source_ts: None,
                quality: MeasurementQuality::Good,
                sequence: 0,
                online: true,
                power_w: if index == 0 { pv_total } else { 0.0 },
                soc_pct: None,
                energy_kwh: None,
                temperature_c: values.get("inverter_temperature").copied(),
                current_a: None,
                phases: Some(identity.phases),
                phase: None,
                health: DeviceHealth::Online,
                detail: format!("Deye {profile}"),
                extra,
            });
        }
        let battery_power = values.get("battery_power").copied().unwrap_or(0.0);
        let battery2_soc = values.get("battery2_soc").copied();
        let battery2_voltage = values.get("battery2_voltage").copied().unwrap_or(0.0);
        let battery2_power = values.get("battery2_power").copied().unwrap_or(0.0);
        let has_battery2 =
            battery2_voltage > 1.0 || battery2_soc.unwrap_or(0.0) > 0.0;
        let total_battery_power =
            battery_power + if has_battery2 { battery2_power } else { 0.0 };
        let mut socs: Vec<f64> = Vec::new();
        if let Some(soc) = values.get("battery_soc") {
            socs.push(*soc);
        }
        if has_battery2 {
            if let Some(soc) = battery2_soc {
                socs.push(soc);
            }
        }
        let soc = if socs.is_empty() {
            None
        } else {
            Some(socs.iter().sum::<f64>() / socs.len() as f64)
        };
        for (index, asset) in self.battery_assets().iter().enumerate() {
            let mut extra = Map::new();
            extra.insert("values".into(), values_json.clone());
            extra.insert("profile".into(), json!(profile));
            extra.insert("read_only".into(), json!(read_only));
            extra.insert("control_state".into(), json!(control_state));
            extra.insert(
                "battery_voltage_v".into(),
                json!(values.get("battery_voltage")),
            );
            extra.insert(
                "battery_current_a".into(),
                json!(values.get("battery_current")),
            );
            states.push(AssetState {
                asset_id: asset.id.clone(),
                kind: AssetKind::Battery,
                ts: now,
                received_ts: Some(now),
                source_ts: None,
                quality: MeasurementQuality::Good,
                sequence: 0,
                online: true,
                power_w: if index == 0 { total_battery_power } else { 0.0 },
                soc_pct: soc,
                energy_kwh: None,
                temperature_c: values.get("battery_temperature").copied(),
                current_a: values.get("battery_current").copied().map(f64::abs),
                phases: Some(1),
                phase: None,
                health: DeviceHealth::Online,
                detail: format!("Deye {profile}"),
                extra,
            });
        }
        let meter = if self.ct_as_grid_meter {
            self.grid_meter(&state, now)
        } else {
            None
        };
        if let Some(meter) = &meter {
            for asset in self.grid_assets() {
                let mut extra = Map::new();
                extra.insert("values".into(), values_json.clone());
                extra.insert("profile".into(), json!(profile));
                states.push(AssetState {
                    asset_id: asset.id,
                    kind: AssetKind::GridMeter,
                    ts: now,
                    received_ts: meter.received_ts,
                    source_ts: meter.source_ts,
                    quality: meter.quality,
                    sequence: meter.sequence,
                    online: true,
                    power_w: meter.net_power_w(),
                    soc_pct: None,
                    energy_kwh: None,
                    temperature_c: None,
                    current_a: Some(meter.max_current_a()),
                    phases: Some(meter.phases),
                    phase: None,
                    health: DeviceHealth::Online,
                    detail: format!("Deye CT {profile}"),
                    extra,
                });
            }
        }
        AdapterSnapshot {
            states,
            meter,
            warnings: Vec::new(),
        }
    }

    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        if !self.control_enabled {
            return self.core.result(
                command,
                false,
                false,
                "Deye staat read-only; zet control_enabled aan voor batterijsturing",
            );
        }
        if command.action != CommandAction::SetPower {
            return self.core.result(
                command,
                false,
                false,
                "Deye ondersteunt alleen SET_POWER voor de batterij",
            );
        }
        let Some(asset) = self.core.asset(&command.asset_id) else {
            return self.core.result(
                command,
                false,
                false,
                &format!("SET_POWER vereist een Deye-batterij, kreeg {:?}", command.asset_id),
            );
        };
        if asset.kind != AssetKind::Battery {
            return self.core.result(
                command,
                false,
                false,
                &format!("SET_POWER vereist een Deye-batterij, kreeg {:?}", command.asset_id),
            );
        }
        let mut state = self.state.lock().await;
        if state.last_ok.is_none() {
            return self.core.result(command, false, false, "Deye heeft nog geen telemetrie gelezen");
        }
        if command.mode == "self_consumption" {
            let was_active = state.controller.remote_active;
            let mut link = self.link.lock().await;
            return match release_remote(&mut link, &mut state.controller).await {
                Ok(()) => self.core.result(
                    command,
                    true,
                    was_active,
                    "Remote Mode uit; lokale regeling hervat",
                ),
                Err(err) => self.core.result(
                    command,
                    false,
                    false,
                    &format!("Remote Mode uitzetten mislukt: {err}"),
                ),
            };
        }
        let value = command.value.or_else(|| {
            command
                .payload
                .get("power_w")
                .and_then(|value| value.as_f64())
        });
        let Some(value) = value else {
            return self.core.result(command, false, false, "SET_POWER zonder vermogen");
        };
        let allow_grid_charge = command
            .payload
            .get("allow_grid_charge")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let max_soc = command
            .payload
            .get("max_soc_pct")
            .and_then(|value| value.as_f64());
        match self
            .set_power(&mut state, value, command.valid_until, allow_grid_charge, max_soc)
            .await
        {
            Ok((ok, applied, message)) => self.core.result(command, ok, applied, &message),
            Err(err) => {
                state.controller.last_error = err.clone();
                self.core.result(
                    command,
                    false,
                    false,
                    &format!("Deye SET_POWER mislukt: {err}"),
                )
            }
        }
    }

    async fn read_register_block(
        &self,
        address: u16,
        count: u16,
    ) -> Result<Vec<u16>, String> {
        if count == 0 || count > 125 {
            return Err("ongeldig registerbereik".to_string());
        }
        let mut link = self.link.lock().await;
        link.read_holding(address, count).await
    }

    fn diagnostics(&self) -> Value {
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(_) => {
                return self
                    .core
                    .diagnostics(self.adapter_type(), json!({"plugin": "deye", "busy": true}))
            }
        };
        let identity = state
            .identity
            .as_ref()
            .map(DeyeIdentity::as_json)
            .unwrap_or(Value::Null);
        let raw: Map<String, Value> = state
            .raw
            .iter()
            .map(|(address, value)| (address.to_string(), json!(value)))
            .collect();
        let work_mode = json!({
            "energy_management": state.work_mode_raw.get(&141),
            "limit_control": state.work_mode_raw.get(&142),
            "solar_sell": state.work_mode_raw.get(&145),
            "tou": state.work_mode_raw.get(&146),
            "limit_control_label": match state.work_mode_raw.get(&142).copied().unwrap_or(99) {
                0 => "sell",
                1 => "zero export to load",
                2 => "zero export to CT",
                _ => "onbekend",
            },
        });
        let controller = &state.controller;
        let control = json!({
            "enabled": self.control_enabled,
            "ready": self.controller_ready(&state).is_ok(),
            "reason": self.controller_ready(&state).err().unwrap_or_default(),
            "state": if !self.control_enabled { "disabled" } else if controller.degraded { "degraded" } else if controller.remote_active { "active" } else { "idle" },
            "remote_active": controller.remote_active,
            "requested_w": controller.requested_w,
            "applied_w": controller.applied_w,
            "last_pct": controller.last_pct,
            "direction": controller.direction,
            "watchdog_s": controller.watchdog_s,
            "heartbeat_s": controller.heartbeat_s,
            "last_heartbeat": controller.last_heartbeat.map(|t| t.to_rfc3339()),
            "last_write": controller.last_write.map(|t| t.to_rfc3339()),
            "charge_limit_w": controller.charge_limit_w,
            "allow_grid_charge": controller.allow_grid_charge,
            "mismatch_count": controller.mismatch_count,
            "last_error": controller.last_error,
            "audit": controller.audit.iter().rev().take(20).cloned().collect::<Vec<_>>(),
        });
        let blocks: Vec<Value> = state
            .blocks
            .iter()
            .map(|block| json!({"start": block.start, "count": block.count}))
            .collect();
        self.core.diagnostics(
            self.adapter_type(),
            json!({
                "plugin": "deye",
                "profile": state.profile_id,
                "model": state.identity.as_ref().map(|i| i.model_label.clone()).unwrap_or_default(),
                "transport": self.transport_name,
                "host": self.host,
                "port": self.port,
                "last_read_at": state.last_ok.map(|t| t.to_rfc3339()),
                "startup_notice": state.startup_notice,
                "read_only": !self.control_enabled,
                "stale_remote_checked": state.stale_remote_checked,
                "byte_swap": state.identity.as_ref().map(|i| i.byte_swap).unwrap_or(false),
                "identity": identity,
                "work_mode": work_mode,
                "control": control,
                "decoded": state.values,
                "raw": raw,
                "blocks": blocks,
            }),
        )
    }

    fn control_status(&self) -> Option<Value> {
        self.control_status_snapshot()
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

fn preview_float(options: &Map<String, Value>, key: &str, default: f64) -> f64 {
    match options.get(key) {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(default),
        Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(default),
        _ => default,
    }
}

fn preview_int(options: &Map<String, Value>, key: &str, default: i64) -> i64 {
    preview_float(options, key, default as f64).round() as i64
}

/// Lees de omvormer eenmalig uit voor de reviewstap van de wizard.
///
/// Port van `DeyePlugin.preview` in Python: identiteit, profielkeuze,
/// telemetrie en de Remote-Mode-status, zonder de adapter te starten.
pub async fn preview(options: &Map<String, Value>) -> Value {
    let Some(host) = preview_text(options, "host") else {
        return json!({"ok": false, "message": "Vul een IP-adres of host in"});
    };
    let transport_name = preview_text(options, "transport")
        .unwrap_or_else(|| "modbus_tcp".to_string());
    let solarman = transport_name.contains("solarman");
    let default_port = if solarman { 8899 } else { 502 };
    let port = match preview_int(options, "port", default_port) {
        value if value > 0 => value.min(u16::MAX as i64) as u16,
        _ => default_port as u16,
    };
    let unit_id = preview_int(options, "unit_id", 1).clamp(1, 247) as u8;
    let logger_serial = preview_int(options, "logger_serial", 0).max(0) as u32;
    let timeout_s = preview_float(options, "timeout_s", 5.0);
    let mut link = if solarman {
        DeyeLink::new(DeyeTransport::Solarman(SolarmanV5::new(
            &host,
            port,
            logger_serial,
            unit_id,
            timeout_s,
        )))
    } else {
        DeyeLink::new(DeyeTransport::Modbus(ModbusClient::new(
            &host, port, unit_id, timeout_s, false,
        )))
    };
    let result: Result<Value, String> = async {
        let identity = read_identity_auto(&mut link).await?;
        link.set_byte_swap(identity.byte_swap);
        let requested = preview_text(options, "profile")
            .or_else(|| preview_text(options, "model"))
            .unwrap_or_else(|| "auto".to_string());
        let mut chosen: Option<(&'static str, bool, Vec<Point>)> = None;
        if requested != "auto" {
            if let Some((id, device_type, hv, points)) = profile_for_id(&requested) {
                let matches = identity.device_type == device_type
                    || (id == "deye_3ph_hv"
                        && matches!(identity.device_type, 0x0600 | 0x0601));
                if matches {
                    chosen = Some((id, hv, points));
                }
            }
        }
        if chosen.is_none() {
            chosen = profile_for_device_type(identity.device_type);
        }
        let Some((profile_id, high_words_required, points)) = chosen else {
            return Ok(json!({
                "ok": false,
                "message": format!(
                    "Device type 0x{:04X} wordt nog niet ondersteund",
                    identity.device_type
                ),
                "identity": identity.as_json(),
            }));
        };
        let points = filtered_points(points, &identity);
        let blocks = build_read_blocks(&points, high_words_required);
        let mut raw: BTreeMap<u16, u16> = BTreeMap::new();
        for block in &blocks {
            let values = link.read_holding(block.start, block.count).await?;
            for (offset, value) in values.iter().enumerate() {
                raw.insert(block.start + offset as u16, *value);
            }
        }
        if !high_words_required {
            for high in high_addresses(&points) {
                if let Ok(values) = link.read_holding(high, 1).await {
                    if let Some(value) = values.first() {
                        raw.insert(high, *value);
                    }
                }
            }
        }
        for optional in [ALLOW_REMOTE_REGISTER, GRID_RELAY_REGISTER] {
            if let Ok(values) = link.read_holding(optional, 1).await {
                if let Some(value) = values.first() {
                    raw.insert(optional, *value);
                }
            }
        }
        let mut values = decode_points(&points, &raw);
        if let Some(value) = raw.get(&ALLOW_REMOTE_REGISTER) {
            values.insert("allow_remote".to_string(), *value as f64);
        }
        if let Some(value) = raw.get(&GRID_RELAY_REGISTER) {
            values.insert("grid_relay".to_string(), *value as f64);
        }
        let control_ready = identity.control_ready();
        let mut message = String::new();
        if !control_ready && identity.grid_relay_closed != Some(true) {
            message = "Netrelais open of onbekend; Remote Mode is niet beschikbaar.".to_string();
        }
        Ok(json!({
            "ok": true,
            "model": identity.model_label,
            "profile": profile_id,
            "family": identity.family,
            "identity": identity.as_json(),
            "values": values,
            "control_ready": control_ready,
            "message": message,
        }))
    }
    .await;
    link.close();
    match result {
        Ok(payload) => payload,
        Err(message) => json!({"ok": false, "message": format!("Deye-preview mislukt: {message}")}),
    }
}

pub fn build(
    adapter_config: &AdapterConfig,
    assets: Vec<AssetConfig>,
    _tz: chrono_tz::Tz,
) -> DeyeAdapter {
    let core = Arc::new(AdapterCore::new(&adapter_config.id, &adapter_config.options, assets));
    let host = core.option_str("host");
    let transport_name = {
        let value = core.option_str("transport");
        if value.is_empty() { "modbus_tcp".to_string() } else { value }
    };
    let solarman = transport_name.contains("solarman");
    let default_port = if solarman { 8899 } else { 502 };
    let port = {
        let value = core.option_int("port", default_port);
        if value <= 0 || value > u16::MAX as i64 {
            default_port as u16
        } else {
            value as u16
        }
    };
    let unit_id = core.option_int("unit_id", 1).clamp(1, 247) as u8;
    let logger_serial = core.option_int("logger_serial", 0).max(0) as u32;
    let profile_id = {
        let value = core.option_str("profile");
        if value.is_empty() {
            let model = core.option_str("model");
            if model.is_empty() { "auto".to_string() } else { model }
        } else {
            value
        }
    };
    let ct_as_grid_meter = core.option_bool("ct_as_grid_meter", false);
    let control_enabled = core.option_bool("control_enabled", false);
    let interval_s = core.option_float("interval_s", 5.0).max(2.0);
    let timeout_s = core.option_float("timeout_s", 5.0).max(2.0);
    let stale_after_s = core.option_float("stale_after_s", 30.0).max(interval_s * 3.0);
    let watchdog_s = core.option_int("watchdog_s", 120).clamp(10, 18000) as u32;
    let max_charge_w = core.option_float("battery_max_charge_w", 5000.0).max(0.0);
    let max_discharge_w = core.option_float("battery_max_discharge_w", 5000.0).max(0.0);
    let min_soc_pct = core.option_float("battery_min_soc_pct", 10.0).clamp(0.0, 100.0);
    let mut max_soc_pct = core.option_float("battery_max_soc_pct", 100.0).clamp(0.0, 100.0);
    if max_soc_pct < min_soc_pct {
        max_soc_pct = min_soc_pct;
    }
    let reserve_soc_pct = core
        .option_float("battery_reserve_soc_pct", min_soc_pct)
        .clamp(min_soc_pct, max_soc_pct);
    let link = if solarman {
        DeyeLink::new(DeyeTransport::Solarman(SolarmanV5::new(
            &host,
            port,
            logger_serial,
            unit_id,
            timeout_s,
        )))
    } else {
        DeyeLink::new(DeyeTransport::Modbus(ModbusClient::new(
            &host, port, unit_id, timeout_s, false,
        )))
    };
    let mut state = DeyeState::default();
    state.controller = ControllerState::new(watchdog_s);
    DeyeAdapter {
        core,
        link: Arc::new(tokio::sync::Mutex::new(link)),
        state: Arc::new(tokio::sync::Mutex::new(state)),
        stop: Arc::new(AtomicBool::new(false)),
        stop_notify: Arc::new(tokio::sync::Notify::new()),
        task: tokio::sync::Mutex::new(None),
        transport_name,
        host,
        port,
        logger_serial,
        profile_id,
        ct_as_grid_meter,
        control_enabled,
        interval_s,
        stale_after_s,
        max_charge_w,
        max_discharge_w,
        min_soc_pct,
        max_soc_pct,
        reserve_soc_pct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lv_profile_decodes_telemetry() {
        let mut raw: BTreeMap<u16, u16> = BTreeMap::new();
        // 10000 W / 0,1 = 100000 = 0x000186A0: laag word in 20, hoog in 21.
        raw.insert(20, 0x86A0);
        raw.insert(21, 0x0001);
        raw.insert(672, 1500);
        raw.insert(673, 800);
        raw.insert(625, (-500i16) as u16);
        raw.insert(588, 67);
        // battery_power is signed met sign=-1: register -300 => +300 W
        raw.insert(590, (-300i16) as u16);
        raw.insert(587, 5120); // 51.20 V
        raw.insert(586, 2500); // 250.0 - 100 = 150 °C? schaal 0.1 + offset -100
        let points = lv_points();
        let values = decode_points(&points, &raw);
        assert!((values["rated_power_w"] - 10000.0).abs() < 1e-6);
        assert!((values["pv1_power"] - 1500.0).abs() < 1e-6);
        assert!((values["pv2_power"] - 800.0).abs() < 1e-6);
        assert!((values["grid_power"] + 500.0).abs() < 1e-6);
        assert!((values["battery_soc"] - 67.0).abs() < 1e-6);
        assert!((values["battery_power"] - 300.0).abs() < 1e-6);
        assert!((values["battery_voltage"] - 51.2).abs() < 1e-6);
    }

    #[test]
    fn hv_profile_uses_high_words_for_int32() {
        let mut raw: BTreeMap<u16, u16> = BTreeMap::new();
        raw.insert(625, 0x0000);
        raw.insert(690, 0x0001); // high word -> 65536 W
        let points = hv_points();
        let values = decode_points(&points, &raw);
        assert!((values["grid_power"] - 65536.0).abs() < 1e-6);
        // Zonder high word: 16-bit fallback.
        raw.remove(&690);
        let values = decode_points(&points, &raw);
        assert_eq!(values["grid_power"], 0.0);
    }

    #[test]
    fn hv_battery_power_scale_and_sign() {
        let mut raw: BTreeMap<u16, u16> = BTreeMap::new();
        raw.insert(590, (-150i16) as u16); // -150 * 10 * -1 = +1500 W
        let values = decode_points(&hv_points(), &raw);
        assert!((values["battery_power"] - 1500.0).abs() < 1e-6);
    }

    #[test]
    fn profile_selection_by_device_type() {
        assert_eq!(profile_for_device_type(0x0500).unwrap().0, "deye_3ph_lv");
        assert_eq!(profile_for_device_type(0x0600).unwrap().0, "deye_3ph_hv");
        assert_eq!(profile_for_device_type(0x0601).unwrap().0, "deye_3ph_hv");
        assert!(profile_for_device_type(0x0300).is_none());
    }

    #[test]
    fn blocks_respect_gaps_and_size() {
        let points = lv_points();
        let blocks = build_read_blocks(&points, false);
        for block in &blocks {
            assert!(block.count <= 16);
        }
        // Alle punten moeten in een blok vallen.
        for point in &points {
            assert!(blocks.iter().any(|block| {
                point.address >= block.start
                    && point.address + point.count.max(1) as u16 <= block.start + block.count
            }));
        }
    }

    #[test]
    fn conditional_points_filtered_by_identity() {
        let mut identity = DeyeIdentity::default();
        identity.mppt_count = 2;
        identity.battery_inputs = 1;
        let points = filtered_points(lv_points(), &identity);
        assert!(points.iter().all(|p| p.key != "pv3_power" && p.key != "battery2_soc"));
        identity.mppt_count = 4;
        identity.battery_inputs = 2;
        let points = filtered_points(lv_points(), &identity);
        assert!(points.iter().any(|p| p.key == "pv4_power"));
        assert!(points.iter().any(|p| p.key == "battery2_soc"));
    }

    #[test]
    fn model_label_recognizable() {
        let label = derive_model_label(0x0500, 4, 12000.0, 2, 3, 2);
        assert!(label.contains("SUN-12K-SG04LP3"));
        assert!(derive_model_label(0x1234, 0, 0.0, 2, 3, 1).contains("0x1234"));
    }

    #[test]
    fn power_percentage_matches_inverter_convention() {
        // Positief vermogen = laden -> negatief percentage.
        assert_eq!(power_pct(1000.0, 10000.0), -100);
        assert_eq!(power_pct(-2500.0, 10000.0), 250);
        assert_eq!(power_pct(0.0, 10000.0), 0);
    }

    #[test]
    fn swap_word_roundtrips() {
        assert_eq!(swap_word(0x0005), 0x0500);
        assert_eq!(swap_word(0x1234), 0x3412);
    }

    #[test]
    fn build_defaults_to_modbus_tcp_502() {
        let mut adapter = AdapterConfig::default();
        adapter.id = "deye".into();
        adapter.adapter_type = "deye".into();
        adapter.options.insert("host".into(), json!("192.168.1.70"));
        let tz: chrono_tz::Tz = "Europe/Amsterdam".parse().unwrap();
        let built = build(&adapter, Vec::new(), tz);
        assert_eq!(built.port, 502);
        assert_eq!(built.transport_name, "modbus_tcp");
        assert!(!built.control_enabled);
        assert_eq!(built.profile_id, "auto");
    }

    #[tokio::test]
    async fn poll_reads_identity_and_telemetry_against_mock_modbus() {
        use std::collections::HashMap;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mut registers: HashMap<u16, u16> = HashMap::new();
        // Identiteit: LV 3-fase, 10 kW, 2 MPPT, 1 batterij-ingang, SG04.
        registers.insert(0, 0x0500);
        registers.insert(2, 50);
        registers.insert(3, 0x4142); // "AB"
        registers.insert(4, 0x4331); // "C1"
        registers.insert(5, 0x3233); // "23"
        registers.insert(20, 0x86A0);
        registers.insert(21, 0x0001);
        registers.insert(22, (2 << 8) | 3);
        registers.insert(24, 1);
        registers.insert(28, 4);
        registers.insert(228, 0xC000);
        registers.insert(552, 0x0004);
        // Telemetrie.
        registers.insert(672, 1500);
        registers.insert(673, 800);
        registers.insert(625, (-500i16) as u16);
        registers.insert(588, 67);
        registers.insert(590, (-300i16) as u16);
        registers.insert(587, 5120);
        registers.insert(591, 100);
        registers.insert(586, 2500);
        let registers = Arc::new(registers);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_registers = registers.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let regs = server_registers.clone();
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
                            0x06 => pdu.clone(),
                            0x10 => {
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
        adapter_config.id = "deye".into();
        adapter_config.adapter_type = "deye".into();
        adapter_config.enabled = true;
        adapter_config
            .options
            .insert("host".into(), json!("127.0.0.1"));
        adapter_config
            .options
            .insert("port".into(), json!(port));
        adapter_config
            .options
            .insert("transport".into(), json!("modbus_tcp"));
        adapter_config
            .options
            .insert("interval_s".into(), json!(2.0));
        let assets = crate::setup::default_assets("deye");
        let tz: chrono_tz::Tz = "Europe/Amsterdam".parse().unwrap();
        let adapter = Arc::new(build(&adapter_config, assets, tz));
        adapter.clone().start().await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        let snapshot = adapter.read().await;
        let pv = snapshot
            .states
            .iter()
            .find(|state| state.kind == AssetKind::PvInverter)
            .expect("pv-state");
        assert!((pv.power_w - 2300.0).abs() < 1e-6, "pv power {}", pv.power_w);
        let battery = snapshot
            .states
            .iter()
            .find(|state| state.kind == AssetKind::Battery)
            .expect("battery-state");
        assert!((battery.power_w - 300.0).abs() < 1e-6, "battery power {}", battery.power_w);
        assert_eq!(battery.soc_pct, Some(67.0));
        assert!(battery.detail.contains("deye_3ph_lv"), "detail {}", battery.detail);
        let diagnostics = adapter.diagnostics();
        assert_eq!(diagnostics["identity"]["family"], json!("deye_3ph_lv"));
        assert_eq!(diagnostics["model"].as_str().unwrap_or("").contains("SUN-10K-SG04LP3"), true);
        // Status-API-vorm voor battery_control, ook wanneer besturing uit staat.
        let control = adapter.control_status().expect("control_status");
        assert_eq!(control["enabled"], json!(false));
        assert_eq!(control["control_enabled"], json!(false));
        assert_eq!(control["state"], json!("disabled"));
        assert_eq!(control["ready"], json!(false));
        assert_eq!(control["direction"], json!("hold"));
        assert_eq!(control["remote_active"], json!(false));
        assert!(control["reason"].as_str().unwrap_or("").contains("control_enabled=false"));
        assert!(control["audit"].is_array());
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

    async fn spawn_write_mock(
        registers: std::collections::HashMap<u16, u16>,
        fc10_supported: bool,
    ) -> (
        u16,
        Arc<std::sync::Mutex<std::collections::HashMap<u16, u16>>>,
        Arc<std::sync::Mutex<Vec<(u16, u16)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let registers = Arc::new(std::sync::Mutex::new(registers));
        let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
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
                let log = server_writes.clone();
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
                                let guard = regs.lock().unwrap();
                                let mut response = vec![0x03, (count * 2) as u8];
                                for offset in 0..count {
                                    let value = *guard.get(&(address + offset)).unwrap_or(&0);
                                    response.extend_from_slice(&value.to_be_bytes());
                                }
                                response
                            }
                              0x06 => {
                                  let address = u16::from_be_bytes([pdu[1], pdu[2]]);
                                  let value = u16::from_be_bytes([pdu[3], pdu[4]]);
                                  regs.lock().unwrap().insert(address, value);
                                  log.lock().unwrap().push((address, value));
                                  pdu.clone()
                              }
                              0x10 if fc10_supported => {
                                  let address = u16::from_be_bytes([pdu[1], pdu[2]]);
                                  let count = u16::from_be_bytes([pdu[3], pdu[4]]);
                                  for offset in 0..count as usize {
                                      let value = u16::from_be_bytes([
                                          pdu[6 + offset * 2],
                                          pdu[7 + offset * 2],
                                      ]);
                                      regs.lock().unwrap().insert(address + offset as u16, value);
                                      log.lock().unwrap().push((address + offset as u16, value));
                                  }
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
        (port, registers, writes, server)
    }

    fn preview_registers() -> std::collections::HashMap<u16, u16> {
        let mut registers = std::collections::HashMap::new();
        registers.insert(0, 0x0500);
        registers.insert(2, 50);
        registers.insert(3, 0x4142);
        registers.insert(4, 0x4331);
        registers.insert(5, 0x3233);
        registers.insert(20, 0x86A0);
        registers.insert(21, 0x0001);
        registers.insert(22, (2 << 8) | 3);
        registers.insert(24, 1);
        registers.insert(28, 4);
        registers.insert(228, 0xC000);
        registers.insert(552, 0x0004);
        registers.insert(672, 1500);
        registers.insert(673, 800);
        registers.insert(625, (-500i16) as u16);
        registers.insert(588, 67);
        registers.insert(590, (-300i16) as u16);
        registers.insert(587, 5120);
        registers.insert(591, 100);
        registers.insert(586, 2500);
        registers
    }

    fn preview_options(port: u16) -> Map<String, Value> {
        let mut options = Map::new();
        options.insert("host".into(), json!("127.0.0.1"));
        options.insert("port".into(), json!(port));
        options.insert("transport".into(), json!("modbus_tcp"));
        options
    }

    #[tokio::test]
    async fn preview_decodes_identity_telemetry_and_remote_status() {
        let (port, server) = spawn_read_mock(preview_registers()).await;
        let payload = preview(&preview_options(port)).await;
        assert_eq!(payload["ok"], json!(true), "{payload}");
        assert_eq!(payload["profile"], json!("deye_3ph_lv"));
        assert_eq!(payload["family"], json!("deye_3ph_lv"));
        assert!(payload["model"]
            .as_str()
            .unwrap_or("")
            .contains("SUN-10K-SG04LP3"));
        assert_eq!(payload["identity"]["byte_swap"], json!(false));
        assert_eq!(payload["identity"]["control_ready"], json!(true));
        assert_eq!(payload["control_ready"], json!(true));
        assert_eq!(payload["values"]["pv1_power"], json!(1500.0));
        assert_eq!(payload["values"]["pv2_power"], json!(800.0));
        assert_eq!(payload["values"]["battery_soc"], json!(67.0));
        assert_eq!(payload["values"]["battery_power"], json!(300.0));
        assert_eq!(payload["values"]["allow_remote"], json!(49152.0));
        assert_eq!(payload["values"]["grid_relay"], json!(4.0));
        assert_eq!(payload["message"], json!(""));
        server.abort();
    }

    #[tokio::test]
    async fn startup_rearms_remote_mode_and_holds_the_battery() {
        let (port, _registers, writes, server) =
            spawn_write_mock(preview_registers(), true).await;
        let adapter_config = control_test_adapter_config(port);
        let assets = crate::setup::default_assets("deye");
        let tz: chrono_tz::Tz = "Europe/Amsterdam".parse().unwrap();
        let adapter = Arc::new(build(&adapter_config, assets, tz));
        adapter.clone().start().await.unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;

        let control = adapter.control_status().expect("control_status");
        assert_eq!(control["enabled"], json!(true));
        assert_eq!(control["ready"], json!(true));
        assert_eq!(control["remote_active"], json!(true), "{control}");
        assert_eq!(control["state"], json!("hold"), "{control}");
        assert_eq!(control["direction"], json!("hold"), "{control}");
        let writes = writes.lock().unwrap().clone();
        assert!(
            writes.iter().any(|(address, value)| *address == 1100 && *value == 1),
            "Remote Mode moet bij start geactiveerd worden: {writes:?}"
        );
        assert!(
            writes.iter().any(|(address, value)| *address == 1101),
            "watchdog moet geschreven worden: {writes:?}"
        );
        assert!(
            writes.iter().any(|(address, value)| *address == 1109 && *value == 0),
            "batterij moet expliciet op hold (0 W) gezet worden: {writes:?}"
        );
        let diagnostics = adapter.diagnostics();
        assert!(
            diagnostics["startup_notice"]
                .as_str()
                .unwrap_or("")
                .contains("hold"),
            "{diagnostics}"
        );
        adapter.clone().stop().await.unwrap();
        server.abort();
    }

    fn control_test_adapter_config(port: u16) -> AdapterConfig {
        let mut adapter_config = AdapterConfig::default();
        adapter_config.id = "deye".into();
        adapter_config.adapter_type = "deye".into();
        adapter_config.enabled = true;
        for (key, value) in [
            ("host", json!("127.0.0.1")),
            ("port", json!(port)),
            ("transport", json!("modbus_tcp")),
            ("interval_s", json!(2.0)),
            ("control_enabled", json!(true)),
            ("battery_capacity_kwh", json!(10.0)),
            ("battery_max_charge_w", json!(5000.0)),
            ("battery_max_discharge_w", json!(5000.0)),
            ("battery_min_soc_pct", json!(10.0)),
            ("battery_max_soc_pct", json!(100.0)),
            ("battery_reserve_soc_pct", json!(10.0)),
        ] {
            adapter_config.options.insert(key.into(), value);
        }
        adapter_config
    }

    #[tokio::test]
    async fn startup_rearm_falls_back_to_fc06_when_fc16_is_rejected() {
        let (port, _registers, writes, server) =
            spawn_write_mock(preview_registers(), false).await;
        let adapter_config = control_test_adapter_config(port);
        let assets = crate::setup::default_assets("deye");
        let tz: chrono_tz::Tz = "Europe/Amsterdam".parse().unwrap();
        let adapter = Arc::new(build(&adapter_config, assets, tz));
        adapter.clone().start().await.unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;

        let control = adapter.control_status().expect("control_status");
        assert_eq!(control["enabled"], json!(true));
        assert_eq!(control["ready"], json!(true));
        assert_eq!(control["remote_active"], json!(true), "{control}");
        assert_eq!(control["state"], json!("hold"), "{control}");
        assert_eq!(control["direction"], json!("hold"), "{control}");
        let writes = writes.lock().unwrap().clone();
        assert!(
            writes.iter().any(|(address, value)| *address == 1100 && *value == 1),
            "Remote Mode moet ook via FC06 geactiveerd worden: {writes:?}"
        );
        assert!(
            writes.iter().any(|(address, value)| *address == 1109 && *value == 0),
            "batterij moet expliciet op hold (0 W) gezet worden: {writes:?}"
        );
        adapter.clone().stop().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn preview_falls_back_to_detected_profile() {
        let (port, server) = spawn_read_mock(preview_registers()).await;
        let mut options = preview_options(port);
        options.insert("profile".into(), json!("deye_3ph_hv"));
        let payload = preview(&options).await;
        assert_eq!(payload["ok"], json!(true), "{payload}");
        assert_eq!(payload["profile"], json!("deye_3ph_lv"));
        server.abort();
    }

    #[tokio::test]
    async fn preview_corrects_byte_swapped_gateway() {
        let registers: std::collections::HashMap<u16, u16> = preview_registers()
            .into_iter()
            .map(|(address, value)| (address, swap_word(value)))
            .collect();
        let (port, server) = spawn_read_mock(registers).await;
        let payload = preview(&preview_options(port)).await;
        assert_eq!(payload["ok"], json!(true), "{payload}");
        assert_eq!(payload["profile"], json!("deye_3ph_lv"));
        assert_eq!(payload["identity"]["byte_swap"], json!(true));
        assert_eq!(payload["values"]["pv1_power"], json!(1500.0));
        assert_eq!(payload["values"]["pv2_power"], json!(800.0));
        assert_eq!(payload["values"]["battery_soc"], json!(67.0));
        assert_eq!(payload["values"]["battery_power"], json!(300.0));
        server.abort();
    }

    #[tokio::test]
    async fn preview_reports_missing_host_and_unsupported_device() {
        let payload = preview(&Map::new()).await;
        assert_eq!(payload["ok"], json!(false), "{payload}");
        assert!(payload["message"]
            .as_str()
            .unwrap_or("")
            .contains("IP-adres"));

        let mut registers = preview_registers();
        registers.insert(0, 0x0300); // 1-fase: geen profiel
        let (port, server) = spawn_read_mock(registers).await;
        let payload = preview(&preview_options(port)).await;
        assert_eq!(payload["ok"], json!(false), "{payload}");
        assert!(payload["message"]
            .as_str()
            .unwrap_or("")
            .contains("wordt nog niet ondersteund"));
        assert_eq!(payload["identity"]["family"], json!("deye_1ph_lv"));
        server.abort();

        let mut unreachable = Map::new();
        unreachable.insert("host".into(), json!("127.0.0.1"));
        unreachable.insert("port".into(), json!(1));
        let payload = preview(&unreachable).await;
        assert_eq!(payload["ok"], json!(false), "{payload}");
        assert!(payload["message"]
            .as_str()
            .unwrap_or("")
            .starts_with("Deye-preview mislukt:"));
    }
}
