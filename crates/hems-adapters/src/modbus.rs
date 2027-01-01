//! Kleine Modbus-client voor de RAEDIAN- en Deye-adapters.
//!
//! Ondersteunt **Modbus TCP** (MBAP, functiecodes 03/06/16) en **Modbus RTU
//! over TCP** (een RS485-naar-TCP-gateway). Echte seriële poorten (COM/tty)
//! worden nog niet ondersteund; daarvoor geeft [`ModbusClient::connect`] een
//! duidelijke foutmelding.

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const FC_READ_HOLDING: u8 = 0x03;
const FC_READ_INPUT: u8 = 0x04;
const FC_WRITE_COIL: u8 = 0x05;
const FC_WRITE_SINGLE: u8 = 0x06;
const FC_WRITE_MULTIPLE: u8 = 0x10;

#[derive(Debug, thiserror::Error)]
pub enum ModbusError {
    #[error("{0}")]
    Connect(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Io(String),
}

pub fn crc16_modbus(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for byte in data {
        crc ^= *byte as u16;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

fn push_crc(frame: &mut Vec<u8>) {
    let crc = crc16_modbus(frame);
    frame.push((crc & 0xFF) as u8);
    frame.push((crc >> 8) as u8);
}

fn exception_error(unit: u8, function: u8, code: u8) -> ModbusError {
    let meaning = match code {
        1 => "illegal function",
        2 => "illegal data address",
        3 => "illegal data value",
        4 => "slave device failure",
        6 => "slave device busy",
        10 => "gateway path unavailable",
        11 => "gateway target device failed to respond",
        _ => "onbekende Modbus-exception",
    };
    ModbusError::Protocol(format!(
        "Modbus-exception van unit {unit} op functie 0x{function:02X}: code {code} ({meaning})"
    ))
}

/// Eén Modbus-verbinding. De client hergebruikt de TCP-verbinding; bij een
/// fout sluit de aanroeper hem (of roept `close` aan) en verbindt opnieuw.
pub struct ModbusClient {
    host: String,
    port: u16,
    unit_id: u8,
    rtu: bool,
    timeout: Duration,
    stream: Option<TcpStream>,
    transaction_id: u16,
}

impl ModbusClient {
    pub fn new(host: &str, port: u16, unit_id: u8, timeout_s: f64, rtu: bool) -> Self {
        Self {
            host: host.trim().to_string(),
            port: port.max(1),
            unit_id,
            rtu,
            timeout: Duration::from_secs_f64(timeout_s.clamp(0.5, 30.0)),
            stream: None,
            transaction_id: 0,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    pub async fn connect(&mut self) -> Result<(), ModbusError> {
        if self.host.is_empty() {
            return Err(ModbusError::Connect("host ontbreekt".to_string()));
        }
        let address = format!("{}:{}", self.host, self.port);
        let stream = tokio::time::timeout(self.timeout, TcpStream::connect(&address))
            .await
            .map_err(|_| ModbusError::Timeout(format!("verbinden met {address} time-out")))?
            .map_err(|err| ModbusError::Connect(format!("verbinden met {address} mislukt: {err}")))?;
        let _ = stream.set_nodelay(true);
        self.stream = Some(stream);
        Ok(())
    }

    pub fn close(&mut self) {
        self.stream = None;
    }

    async fn ensure_connected(&mut self) -> Result<(), ModbusError> {
        if self.stream.is_none() {
            self.connect().await?;
        }
        Ok(())
    }

    async fn send_pdu(&mut self, pdu: &[u8]) -> Result<Vec<u8>, ModbusError> {
        self.ensure_connected().await?;
        let unit = self.unit_id;
        let timeout = self.timeout;
        let transaction_id = if self.rtu {
            0
        } else {
            self.transaction_id = self.transaction_id.wrapping_add(1);
            self.transaction_id
        };
        let mut frame = Vec::with_capacity(pdu.len() + 8);
        if self.rtu {
            frame.push(unit);
            frame.extend_from_slice(pdu);
            push_crc(&mut frame);
        } else {
            frame.extend_from_slice(&transaction_id.to_be_bytes());
            frame.extend_from_slice(&[0, 0]);
            let length = (pdu.len() + 1) as u16;
            frame.extend_from_slice(&length.to_be_bytes());
            frame.push(unit);
            frame.extend_from_slice(pdu);
        }
        let Some(stream) = self.stream.as_mut() else {
            return Err(ModbusError::Protocol("verbinding niet beschikbaar".into()));
        };
        let result: Result<Vec<u8>, ModbusError> = tokio::time::timeout(timeout, async {
            stream
                .write_all(&frame)
                .await
                .map_err(|err| ModbusError::Io(format!("schrijven mislukt: {err}")))?;
            stream
                .flush()
                .await
                .map_err(|err| ModbusError::Io(format!("flush mislukt: {err}")))?;
            if self.rtu {
                let mut head = [0u8; 2];
                stream
                    .read_exact(&mut head)
                    .await
                    .map_err(|err| ModbusError::Io(format!("lezen mislukt: {err}")))?;
                let function = head[1];
                let mut rest = Vec::new();
                if function & 0x80 != 0 {
                    let mut buf = [0u8; 3];
                    stream
                        .read_exact(&mut buf)
                        .await
                        .map_err(|err| ModbusError::Io(format!("lezen mislukt: {err}")))?;
                    rest.extend_from_slice(&buf);
                } else if function == FC_READ_HOLDING {
                    let mut count = [0u8; 1];
                    stream
                        .read_exact(&mut count)
                        .await
                        .map_err(|err| ModbusError::Io(format!("lezen mislukt: {err}")))?;
                    let total = count[0] as usize + 2; // data + CRC
                    let mut buf = vec![0u8; total];
                    stream
                        .read_exact(&mut buf)
                        .await
                        .map_err(|err| ModbusError::Io(format!("lezen mislukt: {err}")))?;
                    rest.push(count[0]);
                    rest.extend_from_slice(&buf);
                } else {
                    let mut buf = [0u8; 6];
                    stream
                        .read_exact(&mut buf)
                        .await
                        .map_err(|err| ModbusError::Io(format!("lezen mislukt: {err}")))?;
                    rest.extend_from_slice(&buf);
                }
                let mut full = head.to_vec();
                full.extend_from_slice(&rest);
                let (body, crc_bytes) = full.split_at(full.len() - 2);
                let expected = u16::from_le_bytes([crc_bytes[0], crc_bytes[1]]);
                if crc16_modbus(body) != expected {
                    return Err(ModbusError::Protocol("ongeldige Modbus RTU CRC in antwoord".into()));
                }
                if body[0] != unit {
                    return Err(ModbusError::Protocol(format!(
                        "antwoord van onverwachte unit {} (verwacht {unit})",
                        body[0]
                    )));
                }
                Ok(body[1..].to_vec())
            } else {
                let mut header = [0u8; 7];
                stream
                    .read_exact(&mut header)
                    .await
                    .map_err(|err| ModbusError::Io(format!("lezen mislukt: {err}")))?;
                let response_tid = u16::from_be_bytes([header[0], header[1]]);
                if response_tid != transaction_id {
                    return Err(ModbusError::Protocol(format!(
                        "Modbus TCP-transactie-id mismatch ({} i.p.v. {transaction_id})",
                        response_tid
                    )));
                }
                let length = u16::from_be_bytes([header[4], header[5]]) as usize;
                if !(2..=254).contains(&length) {
                    return Err(ModbusError::Protocol(format!("ongeldige Modbus TCP-lengte {length}")));
                }
                let mut payload = vec![0u8; length - 1];
                stream
                    .read_exact(&mut payload)
                    .await
                    .map_err(|err| ModbusError::Io(format!("lezen mislukt: {err}")))?;
                let response_unit = header[6];
                if response_unit != unit {
                    return Err(ModbusError::Protocol(format!(
                        "antwoord van onverwachte unit {response_unit} (verwacht {unit})"
                    )));
                }
                Ok(payload)
            }
        })
        .await
        .map_err(|_| ModbusError::Timeout("Modbus-antwoord time-out".to_string()))?;
        if result.is_err() {
            // Een halve/verkeerde transactie maakt de stroom onbetrouwbaar.
            self.stream = None;
        }
        result
    }

    fn check_function(request: u8, response: &[u8]) -> Result<(), ModbusError> {
        let Some((&function, rest)) = response.split_first() else {
            return Err(ModbusError::Protocol("leeg Modbus-antwoord".into()));
        };
        if function == (request | 0x80) {
            let code = *rest.first().unwrap_or(&0);
            return Err(exception_error(0, function & 0x7F, code));
        }
        if function != request {
            return Err(ModbusError::Protocol(format!(
                "onverwachte functiecode 0x{function:02X} (verwacht 0x{request:02X})"
            )));
        }
        Ok(())
    }

    pub async fn read_holding(&mut self, address: u16, count: u16) -> Result<Vec<u16>, ModbusError> {
        self.read_registers(FC_READ_HOLDING, address, count).await
    }

    /// Lees ingangsregisters (functiecode 04); gebruikt door de generieke
    /// Modbus-adapter voor omvormers die metingen in input-registers zetten.
    pub async fn read_input(&mut self, address: u16, count: u16) -> Result<Vec<u16>, ModbusError> {
        self.read_registers(FC_READ_INPUT, address, count).await
    }

    async fn read_registers(
        &mut self,
        function: u8,
        address: u16,
        count: u16,
    ) -> Result<Vec<u16>, ModbusError> {
        if count == 0 || count > 125 {
            return Err(ModbusError::Protocol(format!("ongeldig registeraantal {count}")));
        }
        let mut pdu = Vec::with_capacity(5);
        pdu.push(function);
        pdu.extend_from_slice(&address.to_be_bytes());
        pdu.extend_from_slice(&count.to_be_bytes());
        let response = self.send_pdu(&pdu).await?;
        Self::check_function(function, &response)?;
        let byte_count = *response.get(1).ok_or_else(|| ModbusError::Protocol("antwoord zonder bytecount".into()))? as usize;
        if byte_count != count as usize * 2 {
            return Err(ModbusError::Protocol(format!(
                "bytecount {byte_count} komt niet overeen met {count} registers"
            )));
        }
        let data = response.get(2..2 + byte_count).ok_or_else(|| {
            ModbusError::Protocol("Modbus-antwoord korter dan de opgegeven bytecount".into())
        })?;
        Ok(data
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect())
    }

    /// Schrijf één coil (functiecode 05). De Modbus-standaard echoot adres en
    /// waarde; die controle vangt een verkeerd antwoord af.
    pub async fn write_coil(&mut self, address: u16, on: bool) -> Result<(), ModbusError> {
        let value: u16 = if on { 0xFF00 } else { 0x0000 };
        let mut pdu = Vec::with_capacity(5);
        pdu.push(FC_WRITE_COIL);
        pdu.extend_from_slice(&address.to_be_bytes());
        pdu.extend_from_slice(&value.to_be_bytes());
        let response = self.send_pdu(&pdu).await?;
        Self::check_function(FC_WRITE_COIL, &response)?;
        if response.len() < 5 {
            return Err(ModbusError::Protocol("kort antwoord op FC05".into()));
        }
        let echo_address = u16::from_be_bytes([response[1], response[2]]);
        let echo_value = u16::from_be_bytes([response[3], response[4]]);
        if echo_address != address || echo_value != value {
            return Err(ModbusError::Protocol(
                "FC05-antwoord is geen echo van het verzoek".into(),
            ));
        }
        Ok(())
    }

    pub async fn write_registers(&mut self, address: u16, values: &[u16]) -> Result<(), ModbusError> {
        if values.is_empty() || values.len() > 123 {
            return Err(ModbusError::Protocol("ongeldig registeraantal voor schrijven".into()));
        }
        let mut pdu = Vec::with_capacity(6 + values.len() * 2);
        pdu.push(FC_WRITE_MULTIPLE);
        pdu.extend_from_slice(&address.to_be_bytes());
        pdu.extend_from_slice(&(values.len() as u16).to_be_bytes());
        pdu.push((values.len() * 2) as u8);
        for value in values {
            pdu.extend_from_slice(&value.to_be_bytes());
        }
        let response = match self.send_pdu(&pdu).await {
            Ok(response) => response,
            Err(ModbusError::Protocol(message)) if message.contains("illegal function") || message.contains("code 1 ") => {
                // Alleen bij een echte 'illegal function' terugvallen op FC06.
                self.write_register(address, values[0]).await?;
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        Self::check_function(FC_WRITE_MULTIPLE, &response)?;
        if response.len() < 5 {
            return Err(ModbusError::Protocol("kort antwoord op FC16".into()));
        }
        let response_address = u16::from_be_bytes([response[1], response[2]]);
        let response_count = u16::from_be_bytes([response[3], response[4]]);
        if response_address != address || response_count != values.len() as u16 {
            return Err(ModbusError::Protocol("FC16-antwoord bevestigt ander bereik".into()));
        }
        Ok(())
    }

    pub async fn write_register(&mut self, address: u16, value: u16) -> Result<(), ModbusError> {
        let mut pdu = Vec::with_capacity(5);
        pdu.push(FC_WRITE_SINGLE);
        pdu.extend_from_slice(&address.to_be_bytes());
        pdu.extend_from_slice(&value.to_be_bytes());
        let response = self.send_pdu(&pdu).await?;
        Self::check_function(FC_WRITE_SINGLE, &response)?;
        if response.len() < 5 {
            return Err(ModbusError::Protocol("kort antwoord op FC06".into()));
        }
        let echo_address = u16::from_be_bytes([response[1], response[2]]);
        let echo_value = u16::from_be_bytes([response[3], response[4]]);
        if echo_address != address || echo_value != value {
            return Err(ModbusError::Protocol("FC06-antwoord is geen echo van het verzoek".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_known_modbus_example() {
        // 01 03 00 00 00 0A -> CRC 0xCDC5 (bytes C5 CD)
        assert_eq!(crc16_modbus(&[0x01, 0x03, 0x00, 0x00, 0x00, 0x0A]), 0xCDC5);
    }

    #[tokio::test]
    async fn modbus_tcp_reads_and_writes_against_local_server() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Lees twee verzoeken: FC03 read en FC06 write.
            for _ in 0..2 {
                let mut header = [0u8; 7];
                socket.read_exact(&mut header).await.unwrap();
                let length = u16::from_be_bytes([header[4], header[5]]) as usize;
                let mut pdu = vec![0u8; length - 1];
                socket.read_exact(&mut pdu).await.unwrap();
                let tid = [header[0], header[1]];
                if pdu[0] == 0x03 {
                    let response = vec![tid[0], tid[1], 0, 0, 0, 7, header[6], 0x03, 4, 0x12, 0x34, 0x56, 0x78];
                    socket.write_all(&response).await.unwrap();
                } else {
                    let response = vec![tid[0], tid[1], 0, 0, 0, 6, header[6], pdu[0], pdu[1], pdu[2], pdu[3], pdu[4]];
                    socket.write_all(&response).await.unwrap();
                }
            }
        });
        let mut client = ModbusClient::new("127.0.0.1", port, 1, 2.0, false);
        let values = client.read_holding(0x0000, 2).await.unwrap();
        assert_eq!(values, vec![0x1234, 0x5678]);
        client.write_register(0x0010, 0x00FF).await.unwrap();
        server.await.unwrap();
    }
}
