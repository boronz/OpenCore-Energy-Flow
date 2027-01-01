//! Netwerkdetectie voor HomeWizard P1-meters.
//!
//! Twee bronnen, net als in de Python-versie:
//! 1. **mDNS** — query `_homewizard._tcp.local.` (API v2) en
//!    `_hwenergy._tcp.local.` (API v1) en lees de PTR/SRV/TXT/A-records.
//!    De query wordt vanaf een efemere poort verstuurd; RFC 6762-responders
//!    antwoorden dan unicast naar die poort.
//! 2. **Subnetprobe** — HTTP `GET /api/v1/data` op poort 80 (v1, wanneer de
//!    lokale API aanstaat) en HTTPS `GET /api` op poort 443 (v2: een 401 met
//!    `user:unauthorized` verraadt een HomeWizard-apparaat). Zo vinden we ook
//!    meters die geen mDNS antwoorden.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const SERVICE_V2: &str = "_homewizard._tcp.local";
const SERVICE_V1: &str = "_hwenergy._tcp.local";

static LAST_SCAN: OnceLock<Mutex<Value>> = OnceLock::new();

pub fn last_scan() -> Value {
    LAST_SCAN
        .get_or_init(|| Mutex::new(json!({"devices": [], "scanned_at": null, "error": null})))
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_else(|_| json!({"devices": [], "scanned_at": null, "error": null}))
}

fn set_last_scan(devices: &[Value], error: Option<&str>) -> Value {
    let payload = json!({
        "devices": devices,
        "scanned_at": chrono::Utc::now().to_rfc3339(),
        "error": error,
    });
    if let Ok(mut guard) = LAST_SCAN.get_or_init(|| Mutex::new(Value::Null)).lock() {
        *guard = payload.clone();
    }
    payload
}

// ---------------------------------------------------------------------------
// DNS/mDNS-parsing
// ---------------------------------------------------------------------------

fn read_name(packet: &[u8], mut offset: usize) -> Option<(String, usize)> {
    let mut labels: Vec<String> = Vec::new();
    let mut jumped = false;
    let mut end_offset = offset;
    let mut guard = 0usize;
    loop {
        guard += 1;
        if guard > 64 || offset >= packet.len() {
            return None;
        }
        let len = packet[offset];
        if len == 0 {
            if !jumped {
                end_offset = offset + 1;
            }
            break;
        }
        if len & 0xC0 == 0xC0 {
            if offset + 1 >= packet.len() {
                return None;
            }
            let pointer = (((len & 0x3F) as usize) << 8) | packet[offset + 1] as usize;
            if !jumped {
                end_offset = offset + 2;
            }
            jumped = true;
            offset = pointer;
            continue;
        }
        let len = len as usize;
        if offset + 1 + len > packet.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&packet[offset + 1..offset + 1 + len]).to_string());
        offset += 1 + len;
    }
    Some((labels.join("."), end_offset))
}

#[derive(Debug, Clone)]
struct TxtEntry {
    key: String,
    value: String,
}

#[derive(Debug, Default, Clone)]
struct RecordSet {
    /// instance name -> (SRV target host, port)
    srv: HashMap<String, (String, u16)>,
    /// instance name -> TXT properties
    txt: HashMap<String, Vec<TxtEntry>>,
    /// hostname -> IPv4-adres
    addresses: HashMap<String, Ipv4Addr>,
    /// service instance-namen (PTR)
    instances: Vec<String>,
}

fn parse_txt(rdata: &[u8]) -> Vec<TxtEntry> {
    let mut entries = Vec::new();
    let mut offset = 0usize;
    while offset < rdata.len() {
        let len = rdata[offset] as usize;
        offset += 1;
        if offset + len > rdata.len() {
            break;
        }
        let text = String::from_utf8_lossy(&rdata[offset..offset + len]).to_string();
        offset += len;
        if text.is_empty() {
            continue;
        }
        match text.split_once('=') {
            Some((key, value)) => entries.push(TxtEntry {
                key: key.to_string(),
                value: value.to_string(),
            }),
            None => entries.push(TxtEntry {
                key: text,
                value: "1".to_string(),
            }),
        }
    }
    entries
}

fn parse_dns(packet: &[u8], records: &mut RecordSet) {
    if packet.len() < 12 {
        return;
    }
    let qd = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let an = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let ns = u16::from_be_bytes([packet[8], packet[9]]) as usize;
    let ar = u16::from_be_bytes([packet[10], packet[11]]) as usize;

    let mut offset = 12usize;
    for _ in 0..qd {
        let Some((_, next)) = read_name(packet, offset) else { return };
        offset = next + 4;
        if offset > packet.len() {
            return;
        }
    }
    for _ in 0..(an + ns + ar) {
        let Some((name, mut next)) = read_name(packet, offset) else { return };
        if next + 10 > packet.len() {
            return;
        }
        let rtype = u16::from_be_bytes([packet[next], packet[next + 1]]);
        let rdlen = u16::from_be_bytes([packet[next + 8], packet[next + 9]]) as usize;
        next += 10;
        if next + rdlen > packet.len() {
            return;
        }
        let rdata = &packet[next..next + rdlen];
        let lower_name = name.trim_end_matches('.').to_lowercase();
        match rtype {
            12 => {
                // PTR: service -> instance
                if let Some((instance, _)) = read_name(packet, next) {
                    let instance = instance.trim_end_matches('.').to_string();
                    if !instance.is_empty() && !records.instances.contains(&instance) {
                        records.instances.push(instance);
                    }
                }
            }
            33 => {
                // SRV: priority(2) weight(2) port(2) target
                if rdlen >= 7 {
                    let port = u16::from_be_bytes([rdata[4], rdata[5]]);
                    if let Some((target, _)) = read_name(packet, next + 6) {
                        records.srv.insert(lower_name, (target.trim_end_matches('.').to_string(), port));
                    }
                }
            }
            16 => {
                records.txt.insert(lower_name, parse_txt(rdata));
            }
            1 => {
                if rdlen == 4 {
                    records
                        .addresses
                        .insert(lower_name, Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]));
                }
            }
            _ => {}
        }
        offset = next + rdlen;
    }
}

fn encode_qname(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out
}

fn mdns_query(service: &str) -> Vec<u8> {
    let mut packet = vec![0u8; 12]; // header: standaardquery, geen antwoorden
    packet.extend_from_slice(&encode_qname(service));
    packet.extend_from_slice(&[0x00, 0x0c, 0x00, 0x01]); // PTR, IN
    packet
}

fn prop<'a>(props: &'a [TxtEntry], key: &str) -> &'a str {
    props
        .iter()
        .find(|entry| entry.key.eq_ignore_ascii_case(key))
        .map(|entry| entry.value.as_str())
        .unwrap_or("")
}

fn devices_from_records(records: &RecordSet, service: &str) -> Vec<Value> {
    let mut devices = Vec::new();
    for instance in &records.instances {
        let key = instance.trim_end_matches('.').to_lowercase();
        let props = records.txt.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        let product_type = prop(props, "product_type").to_lowercase();
        let product_name = prop(props, "product_name").to_string();
        let identifier = prop(props, "id").to_string();
        let mut serial = prop(props, "serial").to_string();
        let text = format!(
            "{} {} {}",
            product_type,
            product_name.to_lowercase(),
            identifier.to_lowercase()
        );
        if !text.contains("p1") {
            continue;
        }
        if serial.is_empty() && identifier.starts_with("appliance/") {
            if let Some(last) = identifier.rsplit('/').next() {
                serial = last.to_string();
            }
        }
        let (target, port) = records
            .srv
            .get(&key)
            .cloned()
            .unwrap_or_else(|| (String::new(), if service == SERVICE_V2 { 443 } else { 80 }));
        let target_key = target.trim_end_matches('.').to_lowercase();
        let mut host = records
            .addresses
            .get(&target_key)
            .map(|ip| ip.to_string())
            .unwrap_or_default();
        if host.is_empty() && !target.is_empty() {
            if let Ok(mut addrs) = std::net::ToSocketAddrs::to_socket_addrs(&(target.as_str(), port)) {
                if let Some(addr) = addrs.find(|addr| addr.is_ipv4()) {
                    host = addr.ip().to_string();
                }
            }
        }
        if host.is_empty() {
            // Geen A-record: gebruik het eerste label van de instance-naam
            // (bijv. "5c2fafaabbcc") niet als IP; sla over.
            continue;
        }
        let v2 = service == SERVICE_V2;
        let api_enabled = {
            let value = prop(props, "api_enabled");
            if value.is_empty() { "1".to_string() } else { value.to_string() }
        };
        let api_version_prop = prop(props, "api_version");
        let api_version = if api_version_prop.is_empty() {
            "2".to_string()
        } else {
            api_version_prop.to_string()
        };
        let path_prop = prop(props, "path");
        let path = if path_prop.is_empty() {
            "/api/v1".to_string()
        } else {
            path_prop.to_string()
        };
        let device = if v2 {
            json!({
                "plugin_id": "homewizard_p1",
                "device_id": if serial.is_empty() { identifier.clone() } else { serial.clone() },
                "host": host,
                "port": if port > 0 { port } else { 443 },
                "name": if product_name.is_empty() { "HomeWizard P1".to_string() } else { product_name },
                "product": "P1 Meter",
                "serial": serial,
                "api_version": api_version,
                "auth_required": true,
                "verified": true,
                "warnings": [],
                "metadata": {
                    "product_type": if product_type.is_empty() { "p1dongle".to_string() } else { product_type },
                    "mdns_id": identifier,
                    "tls_hostname": format!("appliance/p1dongle/{serial}"),
                    "source": "mdns",
                }
            })
        } else {
            json!({
                "plugin_id": "homewizard_p1",
                "device_id": if serial.is_empty() { host.clone() } else { serial.clone() },
                "host": host,
                "port": if port > 0 { port } else { 80 },
                "name": if product_name.is_empty() { "HomeWizard P1".to_string() } else { product_name },
                "product": "P1 Meter",
                "serial": serial,
                "api_version": "1",
                "auth_required": false,
                "verified": false,
                "warnings": if api_enabled == "0" { json!(["Lokale API v1 staat uit in de HomeWizard-app."]) } else { json!([]) },
                "metadata": {
                    "product_type": product_type,
                    "path": path,
                    "api_enabled": api_enabled,
                    "source": "mdns-v1",
                }
            })
        };
        devices.push(device);
    }
    devices
}

fn mdns_scan(timeout: Duration) -> Vec<Value> {
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
        return Vec::new();
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));
    let mut records = RecordSet::default();
    for service in [SERVICE_V2, SERVICE_V1] {
        let packet = mdns_query(service);
        let _ = socket.send_to(&packet, SocketAddr::V4(SocketAddrV4::new(MDNS_ADDR, MDNS_PORT)));
    }
    // Nog een keer na 300 ms (UDP is best-effort).
    let mut resent = false;
    let started = Instant::now();
    let mut buf = [0u8; 4096];
    while started.elapsed() < timeout {
        if !resent && started.elapsed() > Duration::from_millis(300) {
            resent = true;
            for service in [SERVICE_V2, SERVICE_V1] {
                let packet = mdns_query(service);
                let _ = socket.send_to(&packet, SocketAddr::V4(SocketAddrV4::new(MDNS_ADDR, MDNS_PORT)));
            }
        }
        match socket.recv_from(&mut buf) {
            Ok((len, _from)) => parse_dns(&buf[..len], &mut records),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }
    let mut devices = devices_from_records(&records, SERVICE_V2);
    for device in devices_from_records(&records, SERVICE_V1) {
        let enabled = device["metadata"]["api_enabled"] != "0";
        let serial_or_host = device["device_id"].as_str().unwrap_or("").to_string();
        let present = devices.iter().any(|existing| {
            existing["device_id"].as_str() == Some(serial_or_host.as_str())
        });
        if enabled || !present {
            devices.push(device);
        }
    }
    devices
}

// ---------------------------------------------------------------------------
// Subnetprobe
// ---------------------------------------------------------------------------

/// Bepaal het standaard-/24-subnet van deze machine. Faalt zacht: dan wordt
/// 192.168.1.0/24 gebruikt? Nee — zonder lokaal adres is er niets zinnigs;
/// retourneer None zodat de UI om een subnet vraagt.
fn local_subnet() -> Option<(Ipv4Addr, u8)> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?; // TEST-NET; UDP-connect verstuurt niets
    match socket.local_addr().ok()? {
        SocketAddr::V4(addr) => {
            let ip = *addr.ip();
            if ip.is_loopback() || ip.is_unspecified() {
                None
            } else {
                Some((ip, 24))
            }
        }
        _ => None,
    }
}

fn parse_subnet(raw: &str) -> Result<(Ipv4Addr, u8), String> {
    let raw = raw.trim();
    let (address, prefix) = match raw.split_once('/') {
        Some((address, prefix)) => {
            let prefix: u8 = prefix.trim().parse().map_err(|_| "ongeldige subnet-prefix")?;
            (address.trim(), prefix)
        }
        None => (raw, 24u8),
    };
    let ip: Ipv4Addr = address.parse().map_err(|_| "ongeldig IPv4-adres")?;
    if !(24..=30).contains(&prefix) {
        return Err("subnet moet tussen /24 en /30 liggen (maximaal 256 adressen)".to_string());
    }
    Ok((ip, prefix))
}

fn subnet_hosts(base: Ipv4Addr, prefix: u8) -> Vec<Ipv4Addr> {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    let network = u32::from(base) & mask;
    let size = 1u32 << (32 - prefix);
    let mut hosts = Vec::new();
    let mut current = network + 1;
    let end = network + size - 1;
    while current < end {
        hosts.push(Ipv4Addr::from(current));
        current += 1;
    }
    hosts
}

fn is_homewizard_v1_payload(payload: &Value) -> bool {
    payload.is_object()
        && payload.get("active_power_w").is_some()
        && (payload.get("total_power_import_kwh").is_some()
            || payload.get("meter_model").is_some()
            || payload.get("unique_id").is_some()
            || payload.get("smr_version").is_some())
}

async fn probe_host(client: &reqwest::Client, host: Ipv4Addr) -> Vec<Value> {
    let mut found = Vec::new();
    // API v1: HTTP poort 80, alleen als de lokale API in de HomeWizard-app aan staat.
    let v1_url = format!("http://{host}/api/v1/data");
    if let Ok(response) = client.get(&v1_url).send().await {
        if response.status().is_success() {
            if let Ok(payload) = response.json::<Value>().await {
                if is_homewizard_v1_payload(&payload) {
                    let serial = payload
                        .get("unique_id")
                        .or_else(|| payload.get("meter_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    found.push(json!({
                        "plugin_id": "homewizard_p1",
                        "device_id": if serial.is_empty() { host.to_string() } else { serial.clone() },
                        "host": host.to_string(),
                        "port": 80,
                        "name": "HomeWizard P1 (v1)",
                        "product": "P1 Meter",
                        "serial": serial,
                        "api_version": "1",
                        "auth_required": false,
                        "verified": false,
                        "warnings": ["Gevonden via subnet-scan (lokale API v1)."],
                        "metadata": {"source": "subnet-scan", "path": "/api/v1"},
                    }));
                }
            }
        }
    }
    // API v2: HTTPS poort 443. Zonder token antwoordt /api met 401
    // {"error":"user:unauthorized"}; dat verraadt een HomeWizard-apparaat.
    let v2_url = format!("https://{host}/api");
    if let Ok(response) = client.get(&v2_url).send().await {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if (status.as_u16() == 401 || status.as_u16() == 200) && text.contains("user:unauthorized")
            || status.is_success() && text.contains("product_name")
        {
            found.push(json!({
                "plugin_id": "homewizard_p1",
                "device_id": host.to_string(),
                "host": host.to_string(),
                "port": 443,
                "name": "HomeWizard P1",
                "product": "P1 Meter",
                "serial": "",
                "api_version": "2",
                "auth_required": true,
                "verified": false,
                "warnings": ["Gevonden via subnet-scan; certificaatketen wordt bij koppeling gevalideerd."],
                "metadata": {"source": "subnet-scan"},
            }));
        }
    }
    found
}

async fn subnet_scan(subnet: Option<&str>, timeout_ms: u64) -> Result<Vec<Value>, String> {
    let (base, prefix) = match subnet.filter(|value| !value.trim().is_empty()) {
        Some(raw) => parse_subnet(raw)?,
        None => local_subnet()
            .map(|(ip, prefix)| (ip, prefix))
            .ok_or_else(|| "Geen lokaal IPv4-subnet gevonden; vul een subnet in (bijv. 192.168.1.0/24).".to_string())?,
    };
    let hosts = subnet_hosts(base, prefix);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms.clamp(300, 2000)))
        .connect_timeout(Duration::from_millis(timeout_ms.clamp(300, 1500)))
        .danger_accept_invalid_certs(true)
        .user_agent("OpenCore-Energy-Flow/1.0")
        .build()
        .map_err(|err| format!("probeclient: {err}"))?;
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(32));
    let mut tasks = Vec::new();
    for host in hosts {
        let client = client.clone();
        let permit = semaphore.clone();
        tasks.push(tokio::spawn(async move {
            let _guard = permit.acquire().await.ok();
            probe_host(&client, host).await
        }));
    }
    let mut devices = Vec::new();
    for task in tasks {
        if let Ok(mut found) = task.await {
            devices.append(&mut found);
        }
    }
    Ok(devices)
}

/// `/api/discovery/scan` — mDNS + optionele subnetprobe.
pub async fn scan(subnet: Option<String>) -> Value {
    let mdns = tokio::task::spawn_blocking(|| mdns_scan(Duration::from_millis(2500)))
        .await
        .unwrap_or_default();
    let mut devices = mdns;
    let mut error: Option<String> = None;
    match subnet_scan(subnet.as_deref(), 700).await {
        Ok(found) => {
            for device in found {
                let host = device["host"].as_str().unwrap_or("").to_string();
                let serial = device["serial"].as_str().unwrap_or("").to_string();
                let duplicate = devices.iter().any(|existing| {
                    existing["host"].as_str() == Some(host.as_str())
                        && (serial.is_empty()
                            || existing["serial"].as_str() == Some(serial.as_str())
                            || existing["serial"].as_str() == Some(""))
                });
                if !duplicate {
                    devices.push(device);
                }
            }
        }
        Err(message) => error = Some(message),
    }
    set_last_scan(&devices, error.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_hosts_excludes_network_and_broadcast() {
        let hosts = subnet_hosts(Ipv4Addr::new(192, 168, 1, 0), 24);
        assert_eq!(hosts.len(), 254);
        assert_eq!(hosts[0], Ipv4Addr::new(192, 168, 1, 1));
        assert_eq!(hosts[253], Ipv4Addr::new(192, 168, 1, 254));
        assert!(!hosts.contains(&Ipv4Addr::new(192, 168, 1, 0)));
        assert!(!hosts.contains(&Ipv4Addr::new(192, 168, 1, 255)));
    }

    #[test]
    fn subnet_parsing_rejects_too_large_and_invalid() {
        assert!(parse_subnet("192.168.1.0/24").is_ok());
        assert!(parse_subnet("192.168.1.0/16").is_err());
        assert!(parse_subnet("niet-een-ip").is_err());
        assert!(parse_subnet("192.168.1.10").is_ok());
    }

    #[test]
    fn dns_name_supports_compression_pointers() {
        // "homewizard.local" op offset 12, gevolgd door een pointer ernaar.
        let mut packet = vec![0u8; 12];
        for label in ["homewizard", "local"] {
            packet.push(label.len() as u8);
            packet.extend_from_slice(label.as_bytes());
        }
        packet.push(0);
        let start = packet.len();
        packet.push(0xC0);
        packet.push(12);
        let (name, next) = read_name(&packet, start).unwrap();
        assert_eq!(name, "homewizard.local");
        assert_eq!(next, start + 2);
    }

    #[test]
    fn txt_record_parsing() {
        let rdata = b"\x0bserial=abc1\x0cproduct_name\x08api_type";
        // Laatste twee zijn ongeldige lengtes (opzettelijk): parser stopt netjes.
        let entries = parse_txt(rdata);
        assert!(entries.iter().any(|e| e.key == "serial" && e.value == "abc1"));
    }

    #[test]
    fn v1_payload_recognized() {
        let payload = json!({"active_power_w": 100.0, "total_power_import_kwh": 1000.0});
        assert!(is_homewizard_v1_payload(&payload));
        assert!(!is_homewizard_v1_payload(&json!({"power_w": 100.0})));
    }
}
