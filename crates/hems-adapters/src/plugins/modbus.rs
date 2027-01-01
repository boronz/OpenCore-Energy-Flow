//! Generieke Modbus-adapter met configureerbare registermapping.
//!
//! Rust-port van `hems/adapters/modbus.py`: verbinden, cyclisch lezen, waarden
//! decoderen (`uint16`/`int16`/`uint32`/`int32`/`uint64`/`int64`/`float32`/
//! `float64`, met schaal en woordvolgorde), batterij-/PV-commando's schrijven en
//! die schrijfacties begrenzen met [`WriteGuard`]. Er worden geen registers
//! geraden: zonder geldige `read_points` (of SunSpec-punten) blijft de adapter
//! uit met een duidelijke waarschuwing.

use crate::base::{make_state, Adapter, AdapterCore, AdapterSnapshot};
use crate::modbus::{ModbusClient, ModbusError};
use crate::write_guard::WriteGuard;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hems_core::config::AdapterConfig;
use hems_core::domain::{
    AssetConfig, AssetKind, AssetState, CommandAction, CommandResult, ControlCommand, DeviceHealth,
    MeasurementQuality, MeterReading,
};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const SUNSPEC_MAGIC: (u16, u16) = (0x5375, 0x6E53);

const KIND_POWER: [&str; 6] = [
    "power",
    "battery_power",
    "pv_power",
    "grid_power",
    "ev_power",
    "active_power",
];
const KIND_ENERGY: [&str; 7] = [
    "energy",
    "energy_kwh",
    "battery_energy",
    "grid_import_energy",
    "grid_export_energy",
    "pv_energy",
    "battery_energy_kwh",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataType {
    U16,
    I16,
    U32,
    I32,
    U64,
    I64,
    F32,
    F64,
}

fn data_type_info(name: &str) -> Option<(DataType, usize)> {
    match name.trim().to_lowercase().as_str() {
        "uint16" | "uint" => Some((DataType::U16, 1)),
        "int16" | "int" => Some((DataType::I16, 1)),
        "uint32" => Some((DataType::U32, 2)),
        "int32" => Some((DataType::I32, 2)),
        "uint64" => Some((DataType::U64, 4)),
        "int64" => Some((DataType::I64, 4)),
        "float32" | "float" => Some((DataType::F32, 2)),
        "float64" | "double" => Some((DataType::F64, 4)),
        _ => None,
    }
}

/// Decodeer Modbus-registers naar een (geschaalde) float. Woordvolgorde
/// `little` wisselt de 16-bit woorden; binnen een woord blijft big-endian.
pub fn decode_registers(
    registers: &[u16],
    data_type: &str,
    scale: f64,
    word_order: &str,
) -> Result<f64, String> {
    let (kind, count) =
        data_type_info(data_type).ok_or_else(|| format!("onbekend data_type '{data_type}'"))?;
    if registers.len() != count {
        return Err(format!(
            "{data_type} verwacht {count} registers, kreeg {}",
            registers.len()
        ));
    }
    let mut words: Vec<u16> = registers.iter().map(|word| word & 0xFFFF).collect();
    if word_order.eq_ignore_ascii_case("little") && count > 1 {
        words.reverse();
    }
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
    let value = match kind {
        DataType::U16 => u16::from_be_bytes([bytes[0], bytes[1]]) as f64,
        DataType::I16 => i16::from_be_bytes([bytes[0], bytes[1]]) as f64,
        DataType::U32 => u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64,
        DataType::I32 => i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64,
        DataType::U64 => u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]) as f64,
        DataType::I64 => i64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]) as f64,
        DataType::F32 => f32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64,
        DataType::F64 => f64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]),
    };
    let factor = if scale == 0.0 { 1.0 } else { scale };
    Ok(value * factor)
}

/// Codeer een float naar Modbus-registers (inverse van [`decode_registers`]).
pub fn encode_value(
    value: f64,
    data_type: &str,
    scale: f64,
    word_order: &str,
) -> Result<Vec<u16>, String> {
    let (kind, count) =
        data_type_info(data_type).ok_or_else(|| format!("onbekend data_type '{data_type}'"))?;
    let factor = if scale == 0.0 { 1.0 } else { scale };
    let raw_value = value / factor;
    let bytes: Vec<u8> = match kind {
        DataType::F32 => {
            let raw = raw_value as f32;
            if raw_value.is_finite() && !raw.is_finite() {
                return Err(format!("{value} past niet in {data_type}"));
            }
            raw.to_be_bytes().to_vec()
        }
        DataType::F64 => raw_value.to_be_bytes().to_vec(),
        _ => {
            if !raw_value.is_finite() {
                return Err("registerwaarde is NaN of oneindig".to_string());
            }
            let rounded = raw_value.round();
            let out_of_range = || format!("{value} past niet in {data_type}");
            match kind {
                DataType::U16 => {
                    if !(0.0..=u16::MAX as f64).contains(&rounded) {
                        return Err(out_of_range());
                    }
                    (rounded as u16).to_be_bytes().to_vec()
                }
                DataType::I16 => {
                    if !(i16::MIN as f64..=i16::MAX as f64).contains(&rounded) {
                        return Err(out_of_range());
                    }
                    (rounded as i16).to_be_bytes().to_vec()
                }
                DataType::U32 => {
                    if !(0.0..=u32::MAX as f64).contains(&rounded) {
                        return Err(out_of_range());
                    }
                    (rounded as u32).to_be_bytes().to_vec()
                }
                DataType::I32 => {
                    if !(i32::MIN as f64..=i32::MAX as f64).contains(&rounded) {
                        return Err(out_of_range());
                    }
                    (rounded as i32).to_be_bytes().to_vec()
                }
                DataType::U64 => {
                    if !(0.0..=u64::MAX as f64).contains(&rounded) {
                        return Err(out_of_range());
                    }
                    (rounded as u64).to_be_bytes().to_vec()
                }
                DataType::I64 => {
                    if !(i64::MIN as f64..=i64::MAX as f64).contains(&rounded) {
                        return Err(out_of_range());
                    }
                    (rounded as i64).to_be_bytes().to_vec()
                }
                DataType::F32 | DataType::F64 => unreachable!(),
            }
        }
    };
    let mut words: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    if word_order.eq_ignore_ascii_case("little") && count > 1 {
        words.reverse();
    }
    Ok(words)
}

pub fn sunspec_header_valid(registers: &[u16]) -> bool {
    registers.len() >= 2 && (registers[0], registers[1]) == SUNSPEC_MAGIC
}

#[derive(Debug, Clone)]
pub struct ModbusPoint {
    pub name: String,
    pub address: i64,
    pub count: i64,
    pub data_type: String,
    pub scale: f64,
    pub unit: String,
    pub asset_id: String,
    pub kind: String,
    pub register_type: String,
    pub word_order: String,
    pub writable: bool,
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_string(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => String::new(),
    }
}

fn value_i64(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    if let Some(number) = value.as_f64() {
        return Some(number.round() as i64);
    }
    value
        .as_str()
        .and_then(|text| text.trim().parse::<i64>().ok())
}

fn value_f64(value: Option<&Value>, default: f64) -> f64 {
    let Some(value) = value else {
        return default;
    };
    value
        .as_f64()
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
        })
        .unwrap_or(default)
}

impl ModbusPoint {
    pub fn from_dict(
        raw: &Value,
        default_asset_id: &str,
        register_type: &str,
        writable: bool,
    ) -> Option<Self> {
        let raw = raw.as_object()?;
        let name = raw.get("name").map(value_text).unwrap_or_default();
        let address = value_i64(raw.get("address"))?;
        if name.is_empty() || address < 0 {
            return None;
        }
        let data_type = raw
            .get("data_type")
            .map(value_text)
            .unwrap_or_else(|| "uint16".to_string())
            .to_lowercase();
        let (_, default_count) = data_type_info(&data_type)?;
        let count = value_i64(raw.get("count"))
            .unwrap_or(default_count as i64)
            .max(1);
        let scale = value_f64(raw.get("scale"), 1.0);
        let asset_id = raw
            .get("asset_id")
            .map(value_text)
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| default_asset_id.to_string());
        Some(Self {
            name,
            address,
            count,
            data_type,
            scale,
            unit: raw.get("unit").map(value_text).unwrap_or_default(),
            asset_id,
            kind: raw.get("kind").map(value_text).unwrap_or_default(),
            register_type: raw
                .get("register_type")
                .map(value_text)
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| register_type.to_string())
                .to_lowercase(),
            word_order: raw
                .get("word_order")
                .map(value_text)
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "big".to_string())
                .to_lowercase(),
            writable: raw
                .get("writable")
                .and_then(Value::as_bool)
                .unwrap_or(writable),
        })
    }
}

pub fn parse_points(
    raw_points: Option<&Value>,
    default_asset_id: &str,
    register_type: &str,
    writable: bool,
) -> Vec<ModbusPoint> {
    let Some(items) = raw_points.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|raw| raw.is_object())
        .filter_map(|raw| ModbusPoint::from_dict(raw, default_asset_id, register_type, writable))
        .collect()
}

fn preferred_asset_id(assets: &[AssetConfig]) -> String {
    for kind in [
        AssetKind::Battery,
        AssetKind::PvInverter,
        AssetKind::GridMeter,
    ] {
        if let Some(asset) = assets.iter().find(|asset| asset.kind == kind) {
            return asset.id.clone();
        }
    }
    assets
        .first()
        .map(|asset| asset.id.clone())
        .unwrap_or_default()
}

fn legacy_sunspec_points(options: &Map<String, Value>, default_asset: &str) -> Vec<ModbusPoint> {
    let mut candidates: Vec<Value> = Vec::new();
    if let Some(address) = options.get("sunspec_power_address") {
        let mut point = Map::new();
        point.insert("name".into(), json!("sunspec_power"));
        point.insert("address".into(), address.clone());
        point.insert(
            "count".into(),
            json!(value_i64(options.get("sunspec_power_count")).unwrap_or(2)),
        );
        point.insert(
            "data_type".into(),
            json!(options
                .get("sunspec_power_type")
                .map(value_text)
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "int32".to_string())),
        );
        point.insert(
            "scale".into(),
            json!(value_f64(options.get("sunspec_power_scale"), 1.0)),
        );
        point.insert("unit".into(), json!("W"));
        point.insert("kind".into(), json!("power"));
        candidates.push(Value::Object(point));
    }
    if let Some(address) = options.get("sunspec_soc_address") {
        let mut point = Map::new();
        point.insert("name".into(), json!("sunspec_soc"));
        point.insert("address".into(), address.clone());
        point.insert(
            "count".into(),
            json!(value_i64(options.get("sunspec_soc_count")).unwrap_or(1)),
        );
        point.insert(
            "data_type".into(),
            json!(options
                .get("sunspec_soc_type")
                .map(value_text)
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "uint16".to_string())),
        );
        point.insert(
            "scale".into(),
            json!(value_f64(options.get("sunspec_soc_scale"), 0.1)),
        );
        point.insert("unit".into(), json!("%"));
        point.insert("kind".into(), json!("soc"));
        candidates.push(Value::Object(point));
    }
    parse_points(
        Some(&Value::Array(candidates)),
        default_asset,
        "holding",
        false,
    )
}

/// Bepaal de leesregisters op basis van `register_map` en opties.
pub fn build_read_points(options: &Map<String, Value>, assets: &[AssetConfig]) -> Vec<ModbusPoint> {
    let default_asset = options
        .get("asset_id")
        .map(value_text)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| preferred_asset_id(assets));
    let register_type = options
        .get("register_type")
        .map(value_text)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "holding".to_string());
    let mut points = parse_points(
        options.get("read_points"),
        &default_asset,
        &register_type,
        false,
    );
    if !points.is_empty() {
        return points;
    }
    let register_map = options
        .get("register_map")
        .map(value_text)
        .unwrap_or_else(|| "generic".to_string())
        .to_lowercase();
    if register_map == "sunspec" {
        if let Some(sunspec) = options.get("sunspec").and_then(Value::as_object) {
            let compact: Vec<Value> = sunspec
                .iter()
                .filter_map(|(name, value)| {
                    let value = value.as_object()?;
                    let mut item = value.clone();
                    item.entry("name".to_string())
                        .or_insert_with(|| json!(name));
                    Some(Value::Object(item))
                })
                .collect();
            points.extend(parse_points(
                Some(&Value::Array(compact)),
                &default_asset,
                "holding",
                false,
            ));
        }
        points.extend(parse_points(
            options.get("sunspec_points"),
            &default_asset,
            "holding",
            false,
        ));
        if points.is_empty() {
            points.extend(legacy_sunspec_points(options, &default_asset));
        }
    }
    points
}

pub fn build_write_points(
    options: &Map<String, Value>,
    assets: &[AssetConfig],
) -> Vec<ModbusPoint> {
    let default_asset = options
        .get("asset_id")
        .map(value_text)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| preferred_asset_id(assets));
    let register_type = options
        .get("write_register_type")
        .map(value_text)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "holding".to_string());
    parse_points(
        options.get("write_points"),
        &default_asset,
        &register_type,
        true,
    )
}

#[derive(Debug, Clone, Default)]
struct ModbusState {
    values: HashMap<String, f64>,
    values_by_point: HashMap<String, ModbusPoint>,
    states: Vec<AssetState>,
    meter: Option<MeterReading>,
    last_ok: Option<DateTime<Utc>>,
    last_error: String,
    common_model_ok: Option<bool>,
}

pub struct ModbusAdapter {
    core: Arc<AdapterCore>,
    client: tokio::sync::Mutex<Option<ModbusClient>>,
    read_points: Vec<ModbusPoint>,
    write_points: Vec<ModbusPoint>,
    write_guard: WriteGuard,
    host: String,
    port: u16,
    unit_id: u8,
    register_map: String,
    interval_s: f64,
    timeout_s: f64,
    stale_after_s: f64,
    state: tokio::sync::Mutex<ModbusState>,
    stop: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// Bouw de generieke Modbus-adapter uit de configuratie.
pub fn build(
    adapter_config: &AdapterConfig,
    assets: Vec<AssetConfig>,
    _tz: chrono_tz::Tz,
) -> ModbusAdapter {
    let core = Arc::new(AdapterCore::new(
        &adapter_config.id,
        &adapter_config.options,
        assets,
    ));
    let options = &adapter_config.options;
    let host = core.option_str("host");
    let port = core.option_int("port", 502).clamp(0, u16::MAX as i64) as u16;
    let unit_id = core.option_int("unit_id", 1).clamp(1, 247) as u8;
    let register_map = options
        .get("register_map")
        .map(value_text)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "generic".to_string())
        .to_lowercase();
    let interval_s = core.option_float("interval_s", 5.0).max(0.5);
    let timeout_s = core.option_float("timeout_s", 3.0).max(0.5);
    let stale_after_s = core
        .option_float("stale_after_s", 30.0)
        .max(interval_s * 3.0);
    let read_points = build_read_points(options, &core.assets);
    let write_points = build_write_points(options, &core.assets);
    let write_guard = WriteGuard::new(
        core.option_float("write_throttle_s", 30.0),
        core.option_float("write_hysteresis", 25.0),
        core.option_int("max_writes_per_hour", 120),
    );
    ModbusAdapter {
        core,
        client: tokio::sync::Mutex::new(None),
        read_points,
        write_points,
        write_guard,
        host,
        port,
        unit_id,
        register_map,
        interval_s,
        timeout_s,
        stale_after_s,
        state: tokio::sync::Mutex::new(ModbusState::default()),
        stop: Arc::new(AtomicBool::new(false)),
        notify: Arc::new(tokio::sync::Notify::new()),
        task: tokio::sync::Mutex::new(None),
    }
}

impl ModbusAdapter {
    fn failure(&self, command: &ControlCommand, message: &str) -> CommandResult {
        self.core.warning(message);
        self.core.result(command, false, false, message)
    }

    fn merged_warnings(&self, extra: Vec<String>) -> Vec<String> {
        let mut warnings = extra;
        for warning in self.core.warnings() {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        warnings
    }

    async fn ensure_connected(&self) -> Result<(), String> {
        let mut guard = self.client.lock().await;
        if guard.is_none() {
            *guard = Some(ModbusClient::new(
                &self.host,
                self.port,
                self.unit_id,
                self.timeout_s,
                false,
            ));
        }
        let Some(client) = guard.as_mut() else {
            return Err("Modbus-client ontbreekt".to_string());
        };
        if !client.is_connected() {
            client.connect().await.map_err(|error| {
                format!(
                    "geen Modbus-verbinding met {}:{} ({error})",
                    self.host, self.port
                )
            })?;
        }
        if self.register_map == "sunspec" {
            let need_check = self.state.lock().await.common_model_ok.is_none();
            if need_check {
                match client.read_holding(40000, 2).await {
                    Ok(registers) => {
                        let valid = sunspec_header_valid(&registers);
                        self.state.lock().await.common_model_ok = Some(valid);
                        if !valid {
                            self.core.warning(
                                "Modbus: geen 'SunS'-header op 40000; controleer de registermap",
                            );
                        }
                    }
                    Err(_) => {
                        self.state.lock().await.common_model_ok = Some(false);
                        self.core
                            .warning("Modbus: SunSpec Common Model op 40000 niet leesbaar");
                    }
                }
            }
        }
        Ok(())
    }

    async fn poll_once(&self) -> Result<(), String> {
        let mut guard = self.client.lock().await;
        let Some(client) = guard.as_mut() else {
            return Err("Modbus-client ontbreekt".to_string());
        };
        let mut values: HashMap<String, f64> = HashMap::new();
        let mut failed = 0usize;
        for point in &self.read_points {
            let Ok(address) = u16::try_from(point.address) else {
                failed += 1;
                self.core.warning(&format!(
                    "Modbus: punt {} heeft een ongeldig adres",
                    point.name
                ));
                continue;
            };
            let Ok(count) = u16::try_from(point.count).map(|count| count.max(1)) else {
                failed += 1;
                self.core.warning(&format!(
                    "Modbus: punt {} heeft een ongeldig aantal",
                    point.name
                ));
                continue;
            };
            let result = if point.register_type == "input" {
                client.read_input(address, count).await
            } else {
                client.read_holding(address, count).await
            };
            match result {
                Ok(registers) => match decode_registers(
                    &registers,
                    &point.data_type,
                    point.scale,
                    &point.word_order,
                ) {
                    Ok(value) => {
                        values.insert(point.name.clone(), value);
                    }
                    Err(error) => {
                        failed += 1;
                        self.core
                            .warning(&format!("Modbus: punt {} faalde: {error}", point.name));
                    }
                },
                Err(_) => {
                    failed += 1;
                    self.core.warning(&format!(
                        "Modbus: punt {} op {} gaf een fout",
                        point.name, point.address
                    ));
                }
            }
        }
        if !self.read_points.is_empty() && failed == self.read_points.len() {
            return Err("alle Modbus-registers faalden".to_string());
        }
        let values_by_point: HashMap<String, ModbusPoint> = self
            .read_points
            .iter()
            .map(|point| (point.name.clone(), point.clone()))
            .collect();
        let (states, meter) = self.build_snapshot(&values, &values_by_point);
        drop(guard);
        {
            let mut state = self.state.lock().await;
            state.values = values;
            state.values_by_point = values_by_point;
            state.states = states;
            state.meter = meter;
            state.last_ok = Some(Utc::now());
            state.last_error.clear();
        }
        self.core.set_health(DeviceHealth::Online, "Modbus: online");
        Ok(())
    }

    fn build_snapshot(
        &self,
        values: &HashMap<String, f64>,
        values_by_point: &HashMap<String, ModbusPoint>,
    ) -> (Vec<AssetState>, Option<MeterReading>) {
        let now = Utc::now();
        let mut per_asset: HashMap<String, Map<String, Value>> = HashMap::new();
        for (name, value) in values {
            let Some(point) = values_by_point.get(name) else {
                continue;
            };
            let key = if point.kind.is_empty() {
                point.name.clone()
            } else {
                point.kind.clone()
            };
            per_asset
                .entry(point.asset_id.clone())
                .or_default()
                .insert(key, json!(value));
        }
        let mut states = Vec::new();
        for asset in &self.core.assets {
            let data = per_asset.get(&asset.id).cloned().unwrap_or_default();
            let number = |key: &str| data.get(key).and_then(Value::as_f64);
            let power = KIND_POWER
                .iter()
                .find_map(|kind| number(kind))
                .unwrap_or(0.0);
            let soc = number("soc").or_else(|| number("soc_pct"));
            let energy = KIND_ENERGY.iter().find_map(|kind| number(kind));
            let temperature = number("temperature").or_else(|| number("temperature_c"));
            let current = number("current").or_else(|| number("current_a"));
            let detail = if data.is_empty() {
                "Modbus (deels uitgelezen)".to_string()
            } else {
                "Modbus".to_string()
            };
            states.push(make_state(
                &self.core,
                asset,
                power,
                soc,
                energy,
                temperature,
                current,
                Some(asset.limits.phases),
                asset.phase,
                None,
                &detail,
                json!({"points": data}),
            ));
        }
        let meter = self.build_meter(now, values, values_by_point);
        (states, meter)
    }

    fn build_meter(
        &self,
        now: DateTime<Utc>,
        values: &HashMap<String, f64>,
        values_by_point: &HashMap<String, ModbusPoint>,
    ) -> Option<MeterReading> {
        let grid_asset = self.core.first_asset_of_kind(AssetKind::GridMeter)?;
        let grid_asset_ids: HashSet<&str> = self
            .core
            .assets
            .iter()
            .filter(|asset| asset.kind == AssetKind::GridMeter)
            .map(|asset| asset.id.as_str())
            .collect();
        let mut grid_power = 0.0;
        let mut energy_import: Option<f64> = None;
        let mut energy_export: Option<f64> = None;
        for (name, point) in values_by_point {
            let Some(value) = values.get(name) else {
                continue;
            };
            if point.kind == "grid_power"
                || (point.kind == "power" && grid_asset_ids.contains(point.asset_id.as_str()))
            {
                grid_power = *value;
            } else if point.kind == "grid_import_energy" {
                energy_import = Some(*value);
            } else if point.kind == "grid_export_energy" {
                energy_export = Some(*value);
            }
        }
        let voltage = if grid_asset.limits.voltage_v > 0.0 {
            grid_asset.limits.voltage_v
        } else {
            230.0
        };
        let phases = if grid_asset.limits.phases > 0 {
            grid_asset.limits.phases
        } else {
            3
        };
        let per_phase = grid_power.abs() / (phases.max(1) as f64 * voltage);
        Some(MeterReading {
            ts: now,
            received_ts: Some(now),
            source_ts: None,
            quality: MeasurementQuality::Good,
            sequence: 0,
            power_import_w: grid_power.max(0.0),
            power_export_w: (-grid_power).max(0.0),
            current_l1_a: per_phase,
            current_l2_a: if phases >= 2 { per_phase } else { 0.0 },
            current_l3_a: if phases >= 3 { per_phase } else { 0.0 },
            voltage_l1_v: voltage,
            voltage_l2_v: voltage,
            voltage_l3_v: voltage,
            import_energy_kwh: energy_import,
            export_energy_kwh: energy_export,
            gas_m3: None,
            tariff_indicator: None,
            phases,
            source: "modbus".to_string(),
            extra: json!({"grid_power_w": grid_power})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        })
    }

    async fn sleep(&self, seconds: f64) {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs_f64(seconds.max(0.0))) => {},
            _ = self.notify.notified() => {},
        }
    }

    async fn run_loop(self: Arc<Self>) {
        let mut backoff = 1.0f64;
        while !self.stop.load(Ordering::Relaxed) {
            let outcome = async {
                self.ensure_connected().await?;
                self.poll_once().await
            }
            .await;
            match outcome {
                Ok(()) => {
                    backoff = 1.0;
                    self.sleep(self.interval_s).await;
                }
                Err(error) => {
                    {
                        let mut state = self.state.lock().await;
                        state.last_error = error.clone();
                    }
                    self.core
                        .set_health(DeviceHealth::Offline, &format!("Modbus-fout: {error}"));
                    self.core
                        .warning(&format!("Modbus {}: {error}", self.core.adapter_id()));
                    self.client.lock().await.take();
                    self.sleep(backoff).await;
                    backoff = (backoff * 2.0).min(30.0);
                }
            }
        }
    }

    fn clamp_battery_power(value: f64, asset: &AssetConfig) -> f64 {
        let maximum_charge = asset
            .limits
            .max_charge_w
            .filter(|value| *value > 0.0)
            .unwrap_or(5000.0);
        let maximum_discharge = asset
            .limits
            .max_discharge_w
            .filter(|value| *value > 0.0)
            .unwrap_or(5000.0);
        value.clamp(-maximum_discharge, maximum_charge)
    }

    fn find_write_point(&self, asset_id: &str, kinds: &[&str]) -> Option<&ModbusPoint> {
        self.write_points.iter().find(|point| {
            (point.asset_id.is_empty() || point.asset_id == asset_id)
                && (kinds.contains(&point.kind.as_str()) || kinds.contains(&point.name.as_str()))
        })
    }

    async fn write_point(
        &self,
        command: &ControlCommand,
        point: &ModbusPoint,
        value: f64,
    ) -> CommandResult {
        let Ok(address) = u16::try_from(point.address) else {
            return self.failure(command, "ongeldig Modbus-adres in write_points");
        };
        if let Err(error) = self.ensure_connected().await {
            return self.core.result(
                command,
                false,
                false,
                &format!("geen Modbus-verbinding: {error}"),
            );
        }
        let point_key = if point.kind.is_empty() {
            point.name.clone()
        } else {
            point.kind.clone()
        };
        let key = format!("{}:{}", point.asset_id, point_key);
        let now = Utc::now();
        let now_s = now.timestamp() as f64;
        if !self.write_guard.should_write(&key, value, Some(now_s)) {
            let reason = self.write_guard.last_reason();
            return self.core.result(
                command,
                true,
                false,
                &format!("schrijfactie overgeslagen ({reason})"),
            );
        }
        let registers = match encode_value(value, &point.data_type, point.scale, &point.word_order)
        {
            Ok(registers) => registers,
            Err(error) => {
                return self.failure(
                    command,
                    &format!("waarde {value} kon niet worden gecodeerd: {error}"),
                )
            }
        };
        let mut guard = self.client.lock().await;
        let Some(client) = guard.as_mut() else {
            return self.core.result(
                command,
                false,
                false,
                "geen Modbus-verbinding: client ontbreekt",
            );
        };
        let result: Result<(), ModbusError> = if point.register_type == "coil" {
            client.write_coil(address, value != 0.0).await
        } else if registers.len() == 1 {
            client.write_register(address, registers[0]).await
        } else {
            client.write_registers(address, &registers).await
        };
        match result {
            Ok(()) => {
                self.write_guard
                    .record(&key, value, Some(Utc::now().timestamp() as f64));
                self.core.result(
                    command,
                    true,
                    true,
                    &format!(
                        "{} = {} geschreven ({} register(s))",
                        point.name,
                        format_number(value),
                        registers.len()
                    ),
                )
            }
            Err(error @ ModbusError::Protocol(_)) => {
                self.core.warning(&format!(
                    "Modbus: schrijven naar {} gaf een fout",
                    point.name
                ));
                let _ = error;
                self.core
                    .result(command, false, false, "Modbus gaf een fout bij schrijven")
            }
            Err(error) => self.core.result(
                command,
                false,
                false,
                &format!("Modbus-write faalde: {error}"),
            ),
        }
    }
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

#[async_trait]
impl Adapter for ModbusAdapter {
    fn adapter_type(&self) -> &'static str {
        "modbus"
    }

    fn core(&self) -> &AdapterCore {
        &self.core
    }

    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        if self.task.lock().await.is_some() {
            return Ok(());
        }
        if self.host.is_empty() {
            self.core
                .set_health(DeviceHealth::Unknown, "Modbus-host niet geconfigureerd");
            self.core
                .warning("Modbus: host ontbreekt; adapter blijft uit");
            return Ok(());
        }
        if self.read_points.is_empty() {
            self.core.set_health(
                DeviceHealth::Unknown,
                "geen Modbus-registers geconfigureerd (vul read_points of sunspec in)",
            );
            self.core.warning(
                "Modbus: geen leesregisters geconfigureerd; merkregisters moeten per installatie worden ingevuld",
            );
            return Ok(());
        }
        self.stop.store(false, Ordering::Relaxed);
        self.core
            .set_health(DeviceHealth::Offline, "Modbus: verbinden");
        let this = Arc::clone(&self);
        let handle = tokio::spawn(async move {
            this.run_loop().await;
        });
        *self.task.lock().await = Some(handle);
        Ok(())
    }

    async fn stop(self: Arc<Self>) -> anyhow::Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.notify.notify_waiters();
        if let Some(handle) = self.task.lock().await.take() {
            handle.abort();
        }
        self.client.lock().await.take();
        self.core
            .set_health(DeviceHealth::Offline, "Modbus gestopt");
        Ok(())
    }

    async fn read(&self) -> AdapterSnapshot {
        let (states, meter, last_ok, last_error) = {
            let state = self.state.lock().await;
            (
                state.states.clone(),
                state.meter.clone(),
                state.last_ok,
                state.last_error.clone(),
            )
        };
        let Some(last_ok) = last_ok else {
            let warning = if last_error.is_empty() {
                "Modbus: nog geen meting".to_string()
            } else {
                last_error
            };
            let mut placeholder: Vec<AssetState> = self
                .core
                .assets
                .iter()
                .map(|asset| {
                    let mut state = make_state(
                        &self.core,
                        asset,
                        0.0,
                        None,
                        None,
                        None,
                        None,
                        None,
                        asset.phase,
                        Some(false),
                        &warning,
                        json!({}),
                    );
                    state.health = DeviceHealth::Offline;
                    state.online = false;
                    state
                })
                .collect();
            placeholder.shrink_to_fit();
            return AdapterSnapshot {
                states: placeholder,
                meter: None,
                warnings: self.merged_warnings(vec![format!(
                    "Modbus {}: {warning}",
                    self.core.adapter_id()
                )]),
            };
        };
        let age = (Utc::now() - last_ok).num_milliseconds() as f64 / 1000.0;
        if age > self.stale_after_s {
            self.core.set_health(
                DeviceHealth::Offline,
                &format!("Modbus: meting {age:.0} s oud"),
            );
            return AdapterSnapshot {
                states,
                meter,
                warnings: self.merged_warnings(vec![format!(
                    "Modbus {}: meting is {age:.0} s oud",
                    self.core.adapter_id()
                )]),
            };
        }
        AdapterSnapshot {
            states,
            meter,
            warnings: self.merged_warnings(Vec::new()),
        }
    }

    async fn apply(&self, command: &ControlCommand) -> CommandResult {
        let Some(asset) = self.core.asset(&command.asset_id) else {
            return self.failure(command, &format!("onbekend asset '{}'", command.asset_id));
        };
        match command.action {
            CommandAction::SetPower if asset.kind == AssetKind::Battery => {
                let raw = command
                    .value
                    .or_else(|| command.payload.get("power_w").and_then(Value::as_f64));
                let Some(raw) = raw else {
                    return self.failure(command, "SET_POWER zonder waarde");
                };
                let battery_value = Self::clamp_battery_power(raw, asset);
                let Some(point) =
                    self.find_write_point(&asset.id, &["power", "battery_power", "setpoint"])
                else {
                    return self.core.result(
                        command,
                        false,
                        false,
                        "geen schrijfregister voor batterijvermogen geconfigureerd (write_points)",
                    );
                };
                self.write_point(command, point, battery_value).await
            }
            CommandAction::Curtail if asset.kind == AssetKind::PvInverter => {
                let value = command
                    .value
                    .or_else(|| command.payload.get("limit_w").and_then(Value::as_f64));
                let Some(value) = value else {
                    return self.failure(command, "CURTAIL zonder vermogenslimiet");
                };
                let Some(point) =
                    self.find_write_point(&asset.id, &["curtail", "power_limit", "power"])
                else {
                    return self.core.result(
                        command,
                        false,
                        false,
                        "geen schrijfregister voor PV-curtailment geconfigureerd",
                    );
                };
                self.write_point(command, point, value.max(0.0)).await
            }
            CommandAction::SetOnOff if asset.kind == AssetKind::Battery => self.core.result(
                command,
                false,
                false,
                "Modbus-batterij gebruikt SET_POWER (0 W = stoppen), niet SET_ON_OFF",
            ),
            other => self.failure(
                command,
                &format!(
                    "Modbus ondersteunt actie '{}' niet voor dit asset",
                    other.as_str()
                ),
            ),
        }
    }

    fn diagnostics(&self) -> Value {
        let state = self
            .state
            .try_lock()
            .map(|state| {
                (
                    state.last_ok.map(|value| value.to_rfc3339()),
                    state.last_error.clone(),
                    state.common_model_ok,
                    state.values.clone(),
                )
            })
            .unwrap_or((None, String::new(), None, HashMap::new()));
        let audit: Vec<Value> = self
            .write_guard
            .snapshot()
            .iter()
            .map(|entry| entry.as_dict())
            .collect();
        self.core.diagnostics(
            self.adapter_type(),
            json!({
                "last_ok": state.0,
                "last_error": state.1,
                "common_model_ok": state.2,
                "values": state.3,
                "read_points": self.read_points.len(),
                "write_points": self.write_points.len(),
                "write_guard": audit,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hems_core::domain::ControlSource;

    #[test]
    fn decode_and_encode_round_trip() {
        assert_eq!(
            decode_registers(&[0x1234], "uint16", 1.0, "big").unwrap(),
            0x1234 as f64
        );
        assert_eq!(
            decode_registers(&[0xFFFF], "int16", 1.0, "big").unwrap(),
            -1.0
        );
        assert_eq!(
            decode_registers(&[0x0000, 0x03E8], "uint32", 1.0, "big").unwrap(),
            1000.0
        );
        assert_eq!(
            decode_registers(&[0xFFFF, 0xFFFE], "int32", 1.0, "big").unwrap(),
            -2.0
        );
        // 12,5 kWh als uint32 met schaal 0,1; woordvolgorde little wisselt de
        // twee 16-bit woorden.
        let big = encode_value(12.5, "uint32", 0.1, "big").unwrap();
        assert_eq!(big, vec![0x0000, 0x007D]);
        let little = encode_value(12.5, "uint32", 0.1, "little").unwrap();
        assert_eq!(little, vec![0x007D, 0x0000]);
        assert_eq!(
            decode_registers(&little, "uint32", 0.1, "little").unwrap(),
            12.5
        );
        // float32 / float64.
        let words = encode_value(3.25, "float32", 1.0, "big").unwrap();
        assert_eq!(
            decode_registers(&words, "float32", 1.0, "big").unwrap(),
            3.25
        );
        let words = encode_value(-1234.5, "float64", 1.0, "big").unwrap();
        assert_eq!(words.len(), 4);
        assert_eq!(
            decode_registers(&words, "float64", 1.0, "big").unwrap(),
            -1234.5
        );
        // int64.
        let words = encode_value(-123456789.0, "int64", 1.0, "big").unwrap();
        assert_eq!(words.len(), 4);
        assert_eq!(
            decode_registers(&words, "int64", 1.0, "big").unwrap(),
            -123456789.0
        );
        // Schaal 0 betekent factor 1.
        assert_eq!(decode_registers(&[5], "uint16", 0.0, "big").unwrap(), 5.0);
    }

    #[test]
    fn decode_and_encode_errors() {
        assert!(decode_registers(&[1], "uint32", 1.0, "big")
            .unwrap_err()
            .contains("verwacht 2 registers"));
        assert!(decode_registers(&[1], "onbekend", 1.0, "big")
            .unwrap_err()
            .contains("onbekend data_type"));
        assert!(encode_value(70_000.0, "uint16", 1.0, "big")
            .unwrap_err()
            .contains("past niet in uint16"));
        assert!(encode_value(f64::NAN, "uint32", 1.0, "big")
            .unwrap_err()
            .contains("NaN"));
        assert!(encode_value(1.0, "onbekend", 1.0, "big")
            .unwrap_err()
            .contains("onbekend data_type"));
    }

    #[test]
    fn sunspec_header_and_point_builders() {
        assert!(sunspec_header_valid(&[0x5375, 0x6E53]));
        assert!(!sunspec_header_valid(&[0x5375, 0x0000]));
        assert!(!sunspec_header_valid(&[0x5375]));
        let assets: Vec<AssetConfig> = serde_json::from_value(json!([
            {"id": "battery", "name": "Accu", "kind": "battery", "adapter": "mb", "capabilities": ["set_power"]},
            {"id": "pv", "name": "PV", "kind": "pv_inverter", "adapter": "mb", "capabilities": ["curtail"]}
        ]))
        .unwrap();
        let mut options = Map::new();
        options.insert("read_points".into(), json!([
            {"name": "battery_power", "address": 40084, "count": 2, "data_type": "int32", "scale": 1, "kind": "power"},
            {"name": "battery_soc", "address": 40090, "data_type": "uint16", "scale": 0.1, "kind": "soc"},
            {"name": "kapot", "address": -1}
        ]));
        options.insert("write_points".into(), json!([
            {"name": "battery_setpoint", "address": 40100, "data_type": "int16", "kind": "power"},
            {"name": "curtail", "address": 40200, "data_type": "uint16", "kind": "curtail"}
        ]));
        let read = build_read_points(&options, &assets);
        assert_eq!(read.len(), 2);
        assert!(read.iter().all(|point| point.asset_id == "battery"));
        assert_eq!(read[1].count, 1);
        assert_eq!(read[1].scale, 0.1);
        let write = build_write_points(&options, &assets);
        assert_eq!(write.len(), 2);
        assert!(write.iter().all(|point| point.writable));

        // SunSpec compact: {power: {...}, soc: {...}} en legacy adressen.
        let mut sunspec = Map::new();
        sunspec.insert("register_map".into(), json!("sunspec"));
        sunspec.insert(
            "sunspec".into(),
            json!({"power": {"address": 40084, "count": 2, "data_type": "int32", "scale": 1}, "soc": {"address": 40090, "scale": 0.1}}),
        );
        let read = build_read_points(&sunspec, &assets);
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].name, "power");
        assert_eq!(read[0].register_type, "holding");
        let mut legacy = Map::new();
        legacy.insert("register_map".into(), json!("sunspec"));
        legacy.insert("sunspec_power_address".into(), json!(40084));
        legacy.insert("sunspec_soc_address".into(), json!(40090));
        let read = build_read_points(&legacy, &assets);
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].name, "sunspec_power");
        assert_eq!(read[0].data_type, "int32");
        assert_eq!(read[0].scale, 1.0);
        assert_eq!(read[1].name, "sunspec_soc");
        assert_eq!(read[1].scale, 0.1);
        // Generic zonder punten levert niets op (niets raden).
        assert!(build_read_points(&Map::new(), &assets).is_empty());
    }

    fn adapter_config(port: u16) -> AdapterConfig {
        let mut config = AdapterConfig::default();
        config.id = "mb".into();
        config.adapter_type = "modbus".into();
        config.enabled = true;
        config.options.insert("host".into(), json!("127.0.0.1"));
        config.options.insert("port".into(), json!(port));
        config.options.insert("unit_id".into(), json!(1));
        config.options.insert("interval_s".into(), json!(0.5));
        config.options.insert("write_throttle_s".into(), json!(0.0));
        config
            .options
            .insert("write_hysteresis".into(), json!(25.0));
        config.options.insert(
            "read_points".into(),
            json!([
                {"name": "battery_power", "address": 0, "count": 2, "data_type": "int32", "scale": 1, "kind": "power"},
                {"name": "battery_soc", "address": 2, "data_type": "uint16", "scale": 0.1, "kind": "soc"},
                {"name": "input_value", "address": 3, "data_type": "uint16", "scale": 0.1, "register_type": "input", "kind": "temperature"}
            ]),
        );
        config.options.insert(
            "write_points".into(),
            json!([
                {"name": "battery_setpoint", "address": 10, "data_type": "int16", "kind": "power"},
                {"name": "coil", "address": 20, "register_type": "coil", "kind": "curtail"}
            ]),
        );
        config
    }

    fn battery_asset() -> AssetConfig {
        serde_json::from_value(json!({
            "id": "battery",
            "name": "Accu",
            "kind": "battery",
            "adapter": "mb",
            "capabilities": ["measure_power", "read_soc", "set_power"],
            "limits": {"max_charge_w": 3000.0, "max_discharge_w": 4000.0}
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn modbus_adapter_polls_and_writes_against_mock_server() {
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let writes: Arc<Mutex<Vec<(u8, u16, Vec<u16>)>>> = Arc::new(Mutex::new(Vec::new()));
        let server_writes = writes.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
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
                            0x03 | 0x04 => {
                                let address = u16::from_be_bytes([pdu[1], pdu[2]]);
                                let count = u16::from_be_bytes([pdu[3], pdu[4]]);
                                let mut response = vec![pdu[0], (count * 2) as u8];
                                for offset in 0..count {
                                    let index = address + offset;
                                    let value: u16 = match index {
                                        0 => 0,
                                        1 => 2000, // int32 2000 W
                                        2 => 456,  // 45,6 %
                                        3 => 215,  // 21,5 °C
                                        _ => 0,
                                    };
                                    response.extend_from_slice(&value.to_be_bytes());
                                }
                                response
                            }
                            0x05 => {
                                let address = u16::from_be_bytes([pdu[1], pdu[2]]);
                                let value = u16::from_be_bytes([pdu[3], pdu[4]]);
                                writes.lock().unwrap().push((5, address, vec![value]));
                                pdu.clone()
                            }
                            0x06 => {
                                let address = u16::from_be_bytes([pdu[1], pdu[2]]);
                                let value = u16::from_be_bytes([pdu[3], pdu[4]]);
                                writes.lock().unwrap().push((6, address, vec![value]));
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
                                writes.lock().unwrap().push((16, address, values));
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

        let adapter = Arc::new(build(
            &adapter_config(port),
            vec![battery_asset()],
            "Europe/Amsterdam".parse().unwrap(),
        ));
        Arc::clone(&adapter).start().await.unwrap();
        // Wacht tot de eerste meting binnen is.
        let mut snapshot = AdapterSnapshot::default();
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            snapshot = adapter.read().await;
            if snapshot
                .states
                .first()
                .map(|state| state.power_w == 2000.0 && state.online)
                .unwrap_or(false)
            {
                break;
            }
        }
        assert_eq!(snapshot.states.len(), 1);
        let state = &snapshot.states[0];
        assert_eq!(state.power_w, 2000.0);
        assert_eq!(state.soc_pct, Some(45.6));
        assert_eq!(state.temperature_c, Some(21.5));
        assert_eq!(state.extra["points"]["power"], json!(2000.0));
        assert!(state.online);
        assert_eq!(adapter.health(), DeviceHealth::Online);

        // SET_POWER: begrensd tot max_charge_w (3000 W) en weggeschreven via FC06.
        let command = |value: Option<f64>, action: CommandAction| ControlCommand {
            asset_id: "battery".into(),
            action,
            value,
            mode: "setpoint".into(),
            payload: Default::default(),
            source: ControlSource::Optimizer,
            reason: "test".into(),
            valid_until: None,
            created_at: Utc::now(),
            command_id: String::new(),
        };
        let result = adapter
            .apply(&command(Some(9000.0), CommandAction::SetPower))
            .await;
        assert!(result.ok, "{}", result.message);
        assert!(result.applied);
        assert_eq!(
            result.message,
            "battery_setpoint = 3000 geschreven (1 register(s))"
        );
        {
            let writes = writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].0, 6);
            assert_eq!(writes[0].1, 10);
            assert_eq!(writes[0].2, vec![3000]);
        }
        // Tweede keer dezelfde waarde: overgeslagen door de WriteGuard.
        let result = adapter
            .apply(&command(Some(9000.0), CommandAction::SetPower))
            .await;
        assert!(result.ok && !result.applied);
        assert!(
            result.message.contains("waarde ongewijzigd") || result.message.contains("opgeslagen")
        );
        assert_eq!(writes.lock().unwrap().len(), 1);
        // Binnen de dode band (25 W) van 3000 W: 3020 W wordt overgeslagen.
        let result = adapter
            .apply(&command(Some(3020.0), CommandAction::SetPower))
            .await;
        assert!(result.ok && !result.applied);
        assert_eq!(writes.lock().unwrap().len(), 1);
        // Grote wijziging wordt geschreven.
        let result = adapter
            .apply(&command(Some(-5000.0), CommandAction::SetPower))
            .await;
        assert!(result.ok && result.applied);
        assert_eq!(
            result.message,
            "battery_setpoint = -4000 geschreven (1 register(s))"
        );
        assert_eq!(writes.lock().unwrap()[1].2, vec![(-4000i16) as u16]);
        // SET_ON_OFF op een batterij wordt met uitleg geweigerd.
        let result = adapter
            .apply(&command(Some(1.0), CommandAction::SetOnOff))
            .await;
        assert!(!result.ok);
        assert!(result.message.contains("SET_POWER (0 W = stoppen)"));
        // Onbekend actie/asset.
        let result = adapter
            .apply(&command(Some(1.0), CommandAction::Curtail))
            .await;
        assert!(!result.ok);
        assert!(result.message.contains("ondersteunt actie 'curtail' niet"));

        // Coil-schrijven via FC05 (PV-curtailment).
        let mut coil_config = adapter_config(port);
        coil_config.options.insert("asset_id".into(), json!("pv"));
        coil_config.options.insert(
            "write_points".into(),
            json!([{"name": "coil", "address": 20, "register_type": "coil", "kind": "curtail"}]),
        );
        let pv: AssetConfig = serde_json::from_value(json!({
            "id": "pv", "name": "PV", "kind": "pv_inverter", "adapter": "mb", "capabilities": ["curtail"]
        }))
        .unwrap();
        let coil_adapter = Arc::new(build(
            &coil_config,
            vec![pv],
            "Europe/Amsterdam".parse().unwrap(),
        ));
        Arc::clone(&coil_adapter).start().await.unwrap();
        let curtail = ControlCommand {
            asset_id: "pv".into(),
            action: CommandAction::Curtail,
            value: Some(1.0),
            mode: "setpoint".into(),
            payload: Default::default(),
            source: ControlSource::Optimizer,
            reason: "test".into(),
            valid_until: None,
            created_at: Utc::now(),
            command_id: String::new(),
        };
        let result = coil_adapter.apply(&curtail).await;
        assert!(result.ok, "{}", result.message);
        assert!(result.applied);
        assert_eq!(result.message, "coil = 1 geschreven (1 register(s))");
        {
            let writes = writes.lock().unwrap();
            let last = writes.last().unwrap();
            assert_eq!(last.0, 5);
            assert_eq!(last.1, 20);
            assert_eq!(last.2, vec![0xFF00]);
        }
        Arc::clone(&coil_adapter).stop().await.unwrap();

        Arc::clone(&adapter).stop().await.unwrap();
        server.abort();
    }
}
