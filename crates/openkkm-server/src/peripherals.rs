//! Retail peripherals & live browser event bus (SSE):
//! - Electronic scales driver (`ScaleDriver`) supporting **Масса-К (протокол 100)** and **Штрих-Принт**.
//! - Serial COM barcode scanner driver (`BarcodeScannerDriver`) with real-time broadcast over SSE (`/api/events/stream`).

use async_trait::async_trait;
use chrono::Utc;
use openkkm_core::api::{BarcodeEvent, CommandRequest, CommandResponse, UnitListItem};
use openkkm_core::config::{DeviceConfig, ScaleDeviceSettings};
use openkkm_core::driver::DeviceDriver;
use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::sync::broadcast;

/// Real-time server event broadcast to browser/POS clients via `GET /api/events/stream` (SSE).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveServerEvent {
    SbpQrCreated {
        qr_id: String,
        payload: String,
        amount: f64,
        svg: String,
        expires_at: i64,
    },
    SbpQrPaid {
        qr_id: String,
    },
    SbpQrCancelled {
        qr_id: String,
    },
    Barcode {
        num_device: u32,
        device_name: String,
        bar_code: String,
        timestamp: String,
    },
    DeviceStatus {
        num_device: u32,
        device_name: String,
        health: String,
        last_error: Option<String>,
        timestamp: String,
    },
    UpdateStatus {
        update_available: bool,
        latest_version: Option<String>,
        deferred_until_shift_closed: bool,
    },
}

/// CRC-16 CCITT (0x1021, init 0x0000) used by Massa-K Protocol 100.
pub fn crc16_massa_k(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Build Massa-K Protocol 100 "Get Weight" (`0xA0`) request frame.
pub fn encode_massa_k_get_weight() -> Vec<u8> {
    let body = [0xA0u8];
    let len = (body.len() as u16).to_le_bytes();
    let crc = crc16_massa_k(&body).to_le_bytes();
    vec![0xF8, 0x55, 0xCE, len[0], len[1], body[0], crc[0], crc[1]]
}

/// Parse Massa-K Protocol 100 weight response payload (4-byte signed weight + division byte).
/// Returns weight in kilograms.
pub fn parse_massa_k_weight_payload(payload: &[u8]) -> Result<f64> {
    // Expected payload after header: [0x10 (CMD_ACK_MASSA), weight_i32_le(4), division_u8, stable_u8]
    if payload.len() < 6 {
        return Err(OpenKkmError::Protocol {
            protocol: "MassaK".to_string(),
            message: "Слишком короткий ответ весов Масса-К".into(),
        });
    }
    let raw = i32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
    let div = payload[5];
    // Division code: 0=100mg (0.0001kg), 1=1g (0.001kg), 2=10g (0.01kg), 3=100g (0.1kg), 4=1kg
    let scale = match div {
        0 => 0.0001,
        1 => 0.001,
        2 => 0.01,
        3 => 0.1,
        4 => 1.0,
        _ => 0.001,
    };
    Ok((f64::from(raw) * scale * 1000.0).round() / 1000.0)
}

/// Build Shtrih-Print / Shtrih-Slim "Get Weight" (`0x3A`) request frame.
pub fn encode_shtrih_scale_get_weight(password: u32) -> Vec<u8> {
    let pwd = password.to_le_bytes();
    let payload = [0x3A, pwd[0], pwd[1], pwd[2], pwd[3]];
    let len = payload.len() as u8;
    let mut lrc = len;
    for &b in &payload {
        lrc ^= b;
    }
    let mut frame = Vec::with_capacity(8);
    frame.push(0x02);
    frame.push(len);
    frame.extend_from_slice(&payload);
    frame.push(lrc);
    frame
}

/// Electronic Scales Driver (Масса-К 100 / Штрих-Принт).
pub struct ScaleDriver {
    config: DeviceConfig,
    settings: ScaleDeviceSettings,
    transport: Box<dyn ByteTransport>,
}

impl ScaleDriver {
    pub fn new(config: DeviceConfig, transport: Box<dyn ByteTransport>) -> Self {
        let settings = config.scale.clone().unwrap_or_default();
        Self {
            config,
            settings,
            transport,
        }
    }

    async fn read_weight_kg(&mut self, timeout: Duration) -> Result<f64> {
        self.transport.ensure_connected(3).await?;
        self.transport.purge_rx().await;

        if self.settings.protocol.eq_ignore_ascii_case("shtrih_print") {
            let req = encode_shtrih_scale_get_weight(self.settings.password);
            self.transport.write_all(&req, timeout).await?;
            // Skip leading ACK/STX until 0x02
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    return Err(OpenKkmError::Timeout {
                        timeout_ms: timeout.as_millis() as u64,
                        context: "Ожидание ответа весов Штрих-Принт".into(),
                    });
                }
                if self.transport.read_byte(rem).await? == 0x02 {
                    break;
                }
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let len = self.transport.read_byte(rem).await?;
            let mut body = vec![0u8; usize::from(len)];
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            self.transport.read_exact(&mut body, rem).await?;
            let _ = self.transport.read_byte(Duration::from_millis(200)).await; // LRC
            if body.len() < 8 {
                return Err(OpenKkmError::Protocol {
                    protocol: "ShtrihScale".into(),
                    message: "Недостаточно байт веса от весов Штрих-Принт".into(),
                });
            }
            let grams = i32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            Ok((f64::from(grams) / 1000.0 * 1000.0).round() / 1000.0)
        } else {
            let req = encode_massa_k_get_weight();
            self.transport.write_all(&req, timeout).await?;
            let deadline = tokio::time::Instant::now() + timeout;
            // Sync on Massa-K header 0xF8 0x55 0xCE
            let mut hdr = [0u8; 3];
            loop {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    return Err(OpenKkmError::Timeout {
                        timeout_ms: timeout.as_millis() as u64,
                        context: "Ожидание заголовка весов Масса-К".into(),
                    });
                }
                let b = self.transport.read_byte(rem).await?;
                hdr[0] = hdr[1];
                hdr[1] = hdr[2];
                hdr[2] = b;
                if hdr == [0xF8, 0x55, 0xCE] {
                    break;
                }
            }
            let mut len_bytes = [0u8; 2];
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            self.transport.read_exact(&mut len_bytes, rem).await?;
            let len = usize::from(u16::from_le_bytes(len_bytes)).min(64);
            let mut payload = vec![0u8; len];
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            self.transport.read_exact(&mut payload, rem).await?;
            let mut crc_bytes = [0u8; 2];
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let _ = self.transport.read_exact(&mut crc_bytes, rem).await;
            parse_massa_k_weight_payload(&payload)
        }
    }
}

#[async_trait]
impl DeviceDriver for ScaleDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        self.transport.ensure_connected(3).await
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let timeout = Duration::from_secs(request.timeout.unwrap_or(5).clamp(2, 15));
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        match request.command.as_str() {
            "GetWeight" | "GetDataWeight" | "DeviceTest" | "GetDataKKT" => {
                let weight = self.read_weight_kg(timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.weight = Some(weight);
                resp.message = format!("Вес: {weight:.3} кг");
                Ok(resp)
            }
            other => Err(OpenKkmError::UnsupportedCommand(format!(
                "Весы не поддерживают команду {other}"
            ))),
        }
    }

    fn list_item(&self, active: bool) -> UnitListItem {
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: format!("Scale-{}", self.settings.protocol),
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            ..Default::default()
        }
    }

    async fn reset_connection(&mut self) {
        self.transport.disconnect().await;
    }
}

/// Serial COM Barcode Scanner driver with live SSE event broadcasting.
pub struct BarcodeScannerDriver {
    config: DeviceConfig,
    transport: Box<dyn ByteTransport>,
    events_tx: broadcast::Sender<LiveServerEvent>,
    last_barcode: Option<String>,
}

impl BarcodeScannerDriver {
    pub fn new(
        config: DeviceConfig,
        transport: Box<dyn ByteTransport>,
        events_tx: broadcast::Sender<LiveServerEvent>,
    ) -> Self {
        Self {
            config,
            transport,
            events_tx,
            last_barcode: None,
        }
    }

    async fn read_one_barcode(&mut self, timeout: Duration) -> Result<String> {
        self.transport.ensure_connected(3).await?;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut buf = Vec::with_capacity(128);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            match self.transport.read_byte(rem).await {
                Ok(b'\r') | Ok(b'\n') => {
                    if !buf.is_empty() {
                        break;
                    }
                }
                Ok(b) => {
                    buf.push(b);
                    if buf.len() >= 256 {
                        break;
                    }
                }
                Err(_) if !buf.is_empty() => break,
                Err(e) => return Err(e),
            }
        }
        let code = String::from_utf8_lossy(&buf).trim().to_string();
        if code.is_empty() {
            return Err(OpenKkmError::Timeout {
                timeout_ms: timeout.as_millis() as u64,
                context: "Штрихкод не считан за отведённое время".into(),
            });
        }
        self.last_barcode = Some(code.clone());
        let _ = self.events_tx.send(LiveServerEvent::Barcode {
            num_device: self.config.num_device,
            device_name: self.config.name.clone(),
            bar_code: code.clone(),
            timestamp: Utc::now().to_rfc3339(),
        });
        Ok(code)
    }
}

#[async_trait]
impl DeviceDriver for BarcodeScannerDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        self.transport.ensure_connected(3).await
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let timeout = Duration::from_secs(request.timeout.unwrap_or(10).clamp(1, 60));
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        match request.command.as_str() {
            "DeviceTest" | "GetDataKKT" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.message = "Сканер штрихкодов готов".to_string();
                Ok(resp)
            }
            "ReadBarcode" | "GetBarcode" => {
                let code = self.read_one_barcode(timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.event = Some(BarcodeEvent {
                    data: code.clone(),
                    source: self.config.name.clone(),
                    message: format!("Считан штрихкод (устройство №{num})"),
                });
                resp.message = format!("Считан штрихкод: {code}");
                Ok(resp)
            }
            other => Err(OpenKkmError::UnsupportedCommand(format!(
                "Сканер штрихкодов не поддерживает команду {other}"
            ))),
        }
    }

    fn list_item(&self, active: bool) -> UnitListItem {
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: "Serial-BarcodeScanner".to_string(),
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            ..Default::default()
        }
    }

    async fn reset_connection(&mut self) {
        self.transport.disconnect().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_parses_massa_k_weight() {
        let req = encode_massa_k_get_weight();
        assert_eq!(&req[..3], &[0xF8, 0x55, 0xCE]);

        // 1250 grams (division=1 -> 1g) = 1.250 kg
        let mut payload = vec![0x10];
        payload.extend_from_slice(&1250i32.to_le_bytes());
        payload.push(1);
        payload.push(1);
        let kg = parse_massa_k_weight_payload(&payload).unwrap_or(0.0);
        assert!((kg - 1.250).abs() < 0.0001);
    }

    #[test]
    fn encodes_shtrih_scale_frame_with_lrc() {
        let f = encode_shtrih_scale_get_weight(30);
        assert_eq!(f[0], 0x02);
        assert_eq!(f[1], 5);
        assert_eq!(f[2], 0x3A);
    }
}
