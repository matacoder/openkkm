//! Pure-Rust fiscal driver for Shtrih-M / Retail-01F / Elves-MF / Yarus (FFD 1.2).
//!
//! Works over Serial (USB-COM / RS-232) and TCP/IP without any external proprietary DLLs.

pub mod protocol;

use async_trait::async_trait;
use chrono::Utc;
use openkkm_core::api::{CommandRequest, CommandResponse, KktInfo, UnitListItem};
use openkkm_core::config::{DeviceConfig, ShtrihDeviceSettings};
use openkkm_core::driver::DeviceDriver;
use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use protocol::{decode_cp1251, describe_shtrih_error, encode_cp1251_fixed, exchange_command};
use std::time::Duration;

pub struct ShtrihDriver {
    config: DeviceConfig,
    settings: ShtrihDeviceSettings,
    transport: Box<dyn ByteTransport>,
    cached_info: KktInfo,
    model_name: String,
}

impl ShtrihDriver {
    pub fn new(config: DeviceConfig, transport: Box<dyn ByteTransport>) -> Self {
        let settings = config.shtrih.clone().unwrap_or_default();
        Self {
            config,
            settings,
            transport,
            cached_info: KktInfo {
                ffd_version: "1.2".to_string(),
                ffd_version_fn: "1.2".to_string(),
                ffd_version_kkt: "1.2".to_string(),
                ..Default::default()
            },
            model_name: "Штрих-М / Ритейл-01Ф".to_string(),
        }
    }

    fn pwd_le(&self) -> [u8; 4] {
        self.settings.operator_password.to_le_bytes()
    }

    fn admin_pwd_le(&self) -> [u8; 4] {
        self.settings.admin_password.to_le_bytes()
    }

    fn push_le_u40(buf: &mut Vec<u8>, val: u64) {
        let bytes = val.to_le_bytes();
        buf.extend_from_slice(&bytes[..5]);
    }

    fn push_le_u48(buf: &mut Vec<u8>, val: u64) {
        let bytes = val.to_le_bytes();
        buf.extend_from_slice(&bytes[..6]);
    }

    fn rubles_to_kopecks(v: f64) -> u64 {
        (v.max(0.0) * 100.0).round() as u64
    }

    /// Map OpenKKM VAT rate code to Shtrih-M FFD 1.2 tax table index.
    fn map_tax_code(tax: Option<i32>) -> u8 {
        match tax.unwrap_or(-1) {
            18 | 20 => 1,   // НДС 20%
            10 => 2,        // НДС 10%
            0 => 3,         // НДС 0%
            -1 => 4,        // Без НДС
            118 | 120 => 5, // НДС 20/120
            110 => 6,       // НДС 10/110
            5 => 7,         // НДС 5% (2025/2026)
            7 => 8,         // НДС 7% (2025/2026)
            105 => 9,       // НДС 5/105
            107 => 10,      // НДС 7/107
            22 => 11,       // НДС 22% (2026)
            122 => 12,      // НДС 22/122 (2026)
            _ => 4,
        }
    }

    /// Execute a single-byte or two-byte (`0xFF <subcmd>`) Shtrih-M command and verify status byte == 0.
    async fn run_cmd(&mut self, payload: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        self.transport.ensure_connected(3).await?;
        let resp = exchange_command(self.transport.as_mut(), payload, timeout).await?;
        let err_offset = if payload.first() == Some(&0xFF) { 2 } else { 1 };
        let err_code = resp.get(err_offset).copied().unwrap_or(0xFF);
        if err_code != 0 {
            return Err(OpenKkmError::FiscalDevice {
                code: i32::from(err_code),
                message: format!(
                    "Штрих-М (0x{err_code:02X}): {}",
                    describe_shtrih_error(err_code)
                ),
            });
        }
        Ok(resp)
    }

    async fn refresh_short_status(&mut self, timeout: Duration) -> Result<()> {
        let mut cmd = Vec::with_capacity(5);
        cmd.push(0x11); // GetShortStatus
        cmd.extend_from_slice(&self.pwd_le());
        let resp = self.run_cmd(&cmd, timeout).await?;

        // Byte 3 = ECR mode (low nibble): 2 = open shift (<24h), 3 = open shift (>24h expired), 4 = closed shift
        if let Some(&mode_byte) = resp.get(4) {
            let mode = mode_byte & 0x0F;
            self.cached_info.session_state = match mode {
                2 => 2,
                3 => 3,
                4 => 1,
                _ => self.cached_info.session_state,
            };
        }
        // Flags byte 6..7 bit 6 = receipt paper sensor (0 = paper over on older models; keep conservative)
        if let Some(&flags_lo) = resp.get(6) {
            self.cached_info.paper_over = (flags_lo & 0x40) == 0 && (flags_lo & 0x80) == 0;
        }
        self.cached_info.fn_is_fiscal = true;

        // Also query device type name (`0xFC`) best-effort
        if let Ok(dt) = self.run_cmd(&[0xFC], Duration::from_secs(2)).await {
            if dt.len() > 7 {
                let name = decode_cp1251(&dt[7..]);
                if !name.is_empty() {
                    self.model_name = name;
                }
            }
        }
        Ok(())
    }

    async fn query_ofd_status(&mut self, timeout: Duration) -> Result<()> {
        let mut cmd = vec![0xFF, 0x39]; // FNGetOFDExchangeStatus
        cmd.extend_from_slice(&self.admin_pwd_le());
        let resp = self.run_cmd(&cmd, timeout).await?;
        // Bytes 5..7 = number of queued OFD messages (u16 LE)
        if resp.len() >= 7 {
            let pending = u16::from_le_bytes([resp[5], resp[6]]);
            self.cached_info.ofd_num_error_doc = u64::from(pending);
            self.cached_info.ofd_error = if pending > 0 {
                format!("Не отправлено документов в ОФД: {pending}")
            } else {
                String::new()
            };
        }
        Ok(())
    }

    async fn send_fn_tlv_str(&mut self, tag: u16, value: &str, timeout: Duration) {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return;
        }
        let (encoded, _, _) = encoding_rs::WINDOWS_1251.encode(trimmed);
        let len = encoded.len().min(200) as u16;
        let mut cmd = vec![0xFF, 0x0C]; // FNSendTLVOperation
        cmd.extend_from_slice(&self.pwd_le());
        cmd.extend_from_slice(&tag.to_le_bytes());
        cmd.extend_from_slice(&len.to_le_bytes());
        cmd.extend_from_slice(&encoded[..usize::from(len)]);
        let _ = self.run_cmd(&cmd, timeout).await;
    }

    async fn execute_register_check(
        &mut self,
        request: &CommandRequest,
        timeout: Duration,
    ) -> Result<CommandResponse> {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;
        let is_fiscal = request.is_fiscal_check.unwrap_or(true) && request.command == "RegisterCheck";

        if !is_fiscal {
            // Non-fiscal text lines (`0x17`) + cut (`0x25`)
            let copies = request.number_copies.unwrap_or(1).clamp(1, 5);
            for _ in 0..copies {
                if let Some(ref lines) = request.check_strings {
                    for line in lines {
                        if let Some(ref pt) = line.print_text {
                            let mut cmd = vec![0x17]; // PrintString
                            cmd.extend_from_slice(&self.pwd_le());
                            cmd.push(0x02); // receipt tape flag
                            cmd.extend_from_slice(&encode_cp1251_fixed(&pt.text, 40));
                            let _ = self.run_cmd(&cmd, timeout).await;
                        }
                        if line.end_page.unwrap_or(false) {
                            let mut cut = vec![0x25];
                            cut.extend_from_slice(&self.pwd_le());
                            cut.push(1); // partial cut
                            let _ = self.run_cmd(&cut, timeout).await;
                        }
                    }
                }
            }
            return Ok(CommandResponse::ok(&request.command, id_cmd, num));
        }

        // Cancel stale opened receipt if configured
        if request
            .cancel_opened_check
            .unwrap_or(self.settings.auto_cancel_opened_check)
        {
            let mut cancel = vec![0x88];
            cancel.extend_from_slice(&self.pwd_le());
            let _ = self.run_cmd(&cancel, Duration::from_secs(2)).await;
        }

        // Open fiscal receipt (`0x8D`): 0=sell, 1=buy, 2=sellReturn, 3=buyReturn
        let op_type: u8 = match request.type_check.unwrap_or(0) {
            0 | 2 => 0,
            1 | 3 => 2,
            10 | 12 => 1,
            11 | 13 => 3,
            _ => 0,
        };
        let mut open_cmd = vec![0x8D];
        open_cmd.extend_from_slice(&self.pwd_le());
        open_cmd.push(op_type);

        if let Err(OpenKkmError::FiscalDevice { code, .. }) =
            self.run_cmd(&open_cmd, timeout).await
        {
            if self.settings.auto_open_shift && (code == 0x73 || code == 0xC4) {
                let mut open_shift = vec![0xE0];
                open_shift.extend_from_slice(&self.pwd_le());
                self.run_cmd(&open_shift, timeout).await?;
                self.cached_info.session_state = 2;
                self.run_cmd(&open_cmd, timeout).await?;
            } else {
                return Err(OpenKkmError::FiscalDevice {
                    code,
                    message: format!(
                        "Штрих-М (0x{code:02X}): {}",
                        describe_shtrih_error(code as u8)
                    ),
                });
            }
        }

        // Optional receipt-level FFD 1.2 TLV tags (1008, 1227/1228, 1187, 1125, 1011, 2040, correction 1173/1177/1178/1179)
        if let Some(ref addr) = request.client_address {
            self.send_fn_tlv_str(1008, addr, timeout).await;
        }
        if let Some(ref info) = request.client_info {
            self.send_fn_tlv_str(1227, info, timeout).await;
        }
        if let Some(ref inn) = request.client_inn {
            self.send_fn_tlv_str(1228, inn, timeout).await;
        }
        if let Some(ref place) = request.place_market {
            self.send_fn_tlv_str(1187, place, timeout).await;
        }
        if request.internet_mode == Some(true) {
            self.send_fn_tlv_str(1125, "1", timeout).await;
        }
        if let Some(tz) = request.time_zone.or(self.settings.timezone_zone) {
            self.send_fn_tlv_str(1011, &tz.clamp(1, 11).to_string(), timeout).await;
        }
        if let Some(fd_ref) = request.fiscal_doc_number_ref.filter(|&n| n > 0) {
            self.send_fn_tlv_str(2040, &fd_ref.to_string(), timeout).await;
        }
        let is_correction = matches!(request.type_check.unwrap_or(0), 2 | 3 | 12 | 13);
        if is_correction {
            let corr_type = if request.correction_type.unwrap_or(0) == 1 { "1" } else { "0" };
            self.send_fn_tlv_str(1173, corr_type, timeout).await;
            if let Some(ref desc) = request.correction_description {
                self.send_fn_tlv_str(1177, desc, timeout).await;
            }
            if let Some(ref dt) = request.correction_base_date {
                self.send_fn_tlv_str(1178, dt, timeout).await;
            }
            if let Some(ref num_doc) = request.correction_base_number {
                self.send_fn_tlv_str(1179, num_doc, timeout).await;
            }
        }

        // Register each position using FFD 1.2 `0xFF 0x46` (FNRegisterOperationV2)
        let mut registered_any = false;
        if let Some(ref lines) = request.check_strings {
            for line in lines {
                if let Some(ref reg) = line.register {
                    registered_any = true;
                    let mut pos = vec![0xFF, 0x46];
                    pos.extend_from_slice(&self.pwd_le());
                    pos.push(op_type + 1); // 1=income, 2=incomeReturn, 3=outcome, 4=outcomeReturn
                    let qty = if reg.quantity > 0.0 { reg.quantity } else { 1.0 };
                    let amt = if reg.amount > 0.0 {
                        reg.amount
                    } else {
                        ((reg.price * qty) * 100.0).round() / 100.0
                    };
                    let qty_scaled = (qty * 1_000_000.0).round() as u64;
                    Self::push_le_u48(&mut pos, qty_scaled);
                    Self::push_le_u40(&mut pos, Self::rubles_to_kopecks(reg.price));
                    Self::push_le_u40(&mut pos, Self::rubles_to_kopecks(amt));
                    Self::push_le_u40(&mut pos, 0x00FF_FFFF_FFFF); // auto tax amount
                    pos.push(Self::map_tax_code(reg.tax));
                    pos.push(reg.department.unwrap_or(1).clamp(1, 16) as u8);
                    pos.push(reg.sign_method_calculation.unwrap_or(4));
                    pos.push(reg.sign_calculation_object.unwrap_or(1));
                    pos.extend_from_slice(&encode_cp1251_fixed(&reg.name, 64));
                    self.run_cmd(&pos, timeout).await?;
                }
            }
        }

        // Synthesize correction positions from `SumTax*` when client sent a correction check without items
        if is_correction && !registered_any {
            let tax_buckets: &[(Option<f64>, Option<i32>, &str)] = &[
                (request.sum_tax22, Some(22), "Коррекция (НДС 22%)"),
                (request.sum_tax20, Some(20), "Коррекция (НДС 20%)"),
                (request.sum_tax10, Some(10), "Коррекция (НДС 10%)"),
                (request.sum_tax7, Some(7), "Коррекция (НДС 7%)"),
                (request.sum_tax5, Some(5), "Коррекция (НДС 5%)"),
                (request.sum_tax0, Some(0), "Коррекция (НДС 0%)"),
                (request.sum_tax_none, Some(-1), "Коррекция (без НДС)"),
            ];
            for &(maybe_sum, tax_code, label) in tax_buckets {
                if let Some(sum) = maybe_sum.filter(|v| *v > 0.0) {
                    let mut pos = vec![0xFF, 0x46];
                    pos.extend_from_slice(&self.pwd_le());
                    pos.push(op_type + 1);
                    Self::push_le_u48(&mut pos, 1_000_000);
                    Self::push_le_u40(&mut pos, Self::rubles_to_kopecks(sum));
                    Self::push_le_u40(&mut pos, Self::rubles_to_kopecks(sum));
                    Self::push_le_u40(&mut pos, 0x00FF_FFFF_FFFF);
                    pos.push(Self::map_tax_code(tax_code));
                    pos.push(1);
                    pos.push(4);
                    pos.push(1);
                    let name = request
                        .correction_description
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(label);
                    pos.extend_from_slice(&encode_cp1251_fixed(name, 64));
                    self.run_cmd(&pos, timeout).await?;
                }
            }
        }

        // Close check using FFD 1.2 `0xFF 0x45` (FNCloseCheckEx)
        let elec_total = request.electronic_payment.filter(|v| *v > 0.0).unwrap_or(0.0)
            + request.cash_less_type1.filter(|v| *v > 0.0).unwrap_or(0.0)
            + request.cash_less_type2.filter(|v| *v > 0.0).unwrap_or(0.0)
            + request.cash_less_type3.filter(|v| *v > 0.0).unwrap_or(0.0);
        let mut close = vec![0xFF, 0x45];
        close.extend_from_slice(&self.pwd_le());
        Self::push_le_u40(&mut close, Self::rubles_to_kopecks(request.cash.unwrap_or(0.0)));
        Self::push_le_u40(&mut close, Self::rubles_to_kopecks(elec_total));
        Self::push_le_u40(&mut close, 0); // payment type 3
        Self::push_le_u40(&mut close, 0); // payment type 4
        Self::push_le_u40(&mut close, 0); // payment type 5
        Self::push_le_u40(&mut close, 0); // payment type 6
        Self::push_le_u40(&mut close, 0); // payment type 7
        Self::push_le_u40(&mut close, 0); // payment type 8
        Self::push_le_u40(&mut close, 0); // payment type 9
        Self::push_le_u40(&mut close, 0); // payment type 10
        Self::push_le_u40(&mut close, 0); // payment type 11
        Self::push_le_u40(&mut close, 0); // payment type 12
        Self::push_le_u40(&mut close, 0); // payment type 13
        Self::push_le_u40(
            &mut close,
            Self::rubles_to_kopecks(request.advance_payment.unwrap_or(0.0)),
        );
        Self::push_le_u40(&mut close, Self::rubles_to_kopecks(request.credit.unwrap_or(0.0)));
        Self::push_le_u40(
            &mut close,
            Self::rubles_to_kopecks(request.cash_provision.unwrap_or(0.0)),
        );
        close.push(0); // rounding
        for _ in 0..6 {
            Self::push_le_u40(&mut close, 0); // tax sums auto
        }
        let tax_sys: u8 = request
            .tax_variant
            .as_deref()
            .and_then(|s| s.parse::<u8>().ok())
            .map(|bit| 1u8 << bit.min(5))
            .unwrap_or(0);
        close.push(tax_sys);
        close.extend_from_slice(&encode_cp1251_fixed("", 40));

        let close_resp = self.run_cmd(&close, timeout).await?;

        let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
        resp.cash = request.cash;
        resp.electronic_payment = request.electronic_payment;
        resp.advance_payment = request.advance_payment;
        resp.credit = request.credit;
        resp.cash_provision = request.cash_provision;
        // Bytes 8..12 = Fiscal document number (u32 LE) when present
        if close_resp.len() >= 12 {
            let fd = u32::from_le_bytes([close_resp[8], close_resp[9], close_resp[10], close_resp[11]]);
            resp.check_number = Some(u64::from(fd));
        }
        Ok(resp)
    }
}

#[async_trait]
impl DeviceDriver for ShtrihDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        self.transport.ensure_connected(3).await?;
        let _ = self.refresh_short_status(Duration::from_secs(3)).await;
        let _ = self.query_ofd_status(Duration::from_secs(3)).await;
        Ok(())
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let timeout = Duration::from_secs(request.timeout.unwrap_or(30).max(5));
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        match request.command.as_str() {
            "DeviceTest" | "GetDataKKT" => {
                self.refresh_short_status(timeout).await?;
                let _ = self.query_ofd_status(Duration::from_secs(3)).await;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.info = Some(self.cached_info.clone());
                resp.message = format!("{} на связи", self.model_name);
                Ok(resp)
            }
            "GetLineLength" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.line_length = Some(self.settings.line_length);
                Ok(resp)
            }
            "OpenShift" => {
                let mut cmd = vec![0xE0];
                cmd.extend_from_slice(&self.pwd_le());
                self.run_cmd(&cmd, timeout).await?;
                self.cached_info.session_state = 2;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "CloseShift" => {
                let mut cmd = vec![0x41];
                cmd.extend_from_slice(&self.admin_pwd_le());
                self.run_cmd(&cmd, timeout).await?;
                self.cached_info.session_state = 1;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "XReport" | "ReportX" => {
                let mut cmd = vec![0x40];
                cmd.extend_from_slice(&self.admin_pwd_le());
                self.run_cmd(&cmd, timeout).await?;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "OfdReport" => {
                self.query_ofd_status(timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.info = Some(self.cached_info.clone());
                resp.message = if self.cached_info.ofd_num_error_doc > 0 {
                    format!(
                        "Не отправлено документов в ОФД: {}",
                        self.cached_info.ofd_num_error_doc
                    )
                } else {
                    "Все документы отправлены в ОФД".to_string()
                };
                Ok(resp)
            }
            "OpenCashDrawer" | "PrintOpenCashDrawer" => {
                let mut cmd = vec![0x28];
                cmd.extend_from_slice(&self.pwd_le());
                cmd.push(0); // drawer #0
                self.run_cmd(&cmd, timeout).await?;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "DepositingCash" => {
                let amount = request.amount.unwrap_or(0.0);
                let mut cmd = vec![0x50];
                cmd.extend_from_slice(&self.pwd_le());
                Self::push_le_u40(&mut cmd, Self::rubles_to_kopecks(amount));
                self.run_cmd(&cmd, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.cash = Some(amount);
                Ok(resp)
            }
            "PaymentCash" => {
                let amount = request.amount.unwrap_or(0.0);
                let mut cmd = vec![0x51];
                cmd.extend_from_slice(&self.pwd_le());
                Self::push_le_u40(&mut cmd, Self::rubles_to_kopecks(amount));
                self.run_cmd(&cmd, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.cash = Some(amount);
                Ok(resp)
            }
            "RegisterCheck" | "PrintDocument" => self.execute_register_check(request, timeout).await,
            other => Err(OpenKkmError::UnsupportedCommand(format!(
                "ККТ Штрих-М не поддерживает команду {other}"
            ))),
        }
    }

    fn list_item(&self, active: bool) -> UnitListItem {
        let (ip, port) = match &self.config.transport {
            openkkm_core::TransportConfig::Tcp { host, port, .. } => {
                (host.clone(), port.to_string())
            }
            openkkm_core::TransportConfig::Serial { port, baud_rate, .. } => {
                (String::new(), format!("{port}@{baud_rate}"))
            }
            openkkm_core::TransportConfig::UsbAuto => (String::new(), "USB (auto)".to_string()),
            openkkm_core::TransportConfig::Http { url, .. } => (url.clone(), "HTTP".to_string()),
            openkkm_core::TransportConfig::Virtual
            | openkkm_core::TransportConfig::DualConnectorDll { .. } => {
                (String::new(), "virtual".to_string())
            }
        };
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: self.model_name.clone(),
            ip,
            port,
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            ofd_error: self.cached_info.ofd_error.clone(),
            ofd_num_error_doc: self.cached_info.ofd_num_error_doc,
            fn_is_fiscal: self.cached_info.fn_is_fiscal,
            paper_over: self.cached_info.paper_over,
            ffd_version: "1.2".to_string(),
            ffd_version_fn: "1.2".to_string(),
            ffd_version_kkt: "1.2".to_string(),
            is_register_check: true,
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
    use openkkm_core::api::{CheckString, ExecuteStatus, RegisterItem};
    use openkkm_core::config::{DeviceKind, TransportConfig};
    use openkkm_transport::mock::{MockAction, MockTransport};

    #[tokio::test]
    async fn shtrih_driver_executes_register_check_and_status() {
        let mock = MockTransport::with_responder("shtrih-mock", |written| {
            if written == [protocol::ENQ] {
                return vec![MockAction::Bytes(vec![protocol::NAK])];
            }
            if written.first() == Some(&protocol::STX) && written.len() >= 3 {
                let cmd = written[2];
                let payload = if cmd == 0xFF && written.len() >= 4 {
                    let sub = written[3];
                    if sub == 0x45 {
                        // FNCloseCheckEx response with FD=77 at bytes 8..12
                        let mut p = vec![0xFF, 0x45, 0x00, 30, 0, 0, 0, 0];
                        p.extend_from_slice(&77u32.to_le_bytes());
                        p
                    } else {
                        vec![0xFF, sub, 0x00, 30, 0, 0, 0]
                    }
                } else if cmd == 0x11 {
                    vec![0x11, 0x00, 30, 0, 0x02, 0, 0x40, 0]
                } else {
                    vec![cmd, 0x00, 30]
                };
                let mut out = vec![protocol::ACK];
                out.extend_from_slice(&protocol::encode_frame(&payload).unwrap_or_default());
                return vec![MockAction::Bytes(out)];
            }
            vec![]
        });

        let cfg = DeviceConfig {
            num_device: 1,
            id_device: "shtrih-1".to_string(),
            name: "Ритейл-01Ф".to_string(),
            kind: DeviceKind::ShtrihM,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: None,
            shtrih: Some(ShtrihDeviceSettings::default()),
            inpas: None,
            sberbank: None,
            scale: None,
        };
        let mut drv = ShtrihDriver::new(cfg, Box::new(mock));
        assert!(drv.init().await.is_ok());

        let req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(0),
            electronic_payment: Some(250.0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Яблоки 1 кг".to_string(),
                    quantity: 1.0,
                    price: 250.0,
                    amount: 250.0,
                    tax: Some(22),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let resp = drv.execute(&req).await.unwrap_or_else(|_| unreachable!());
        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(resp.check_number, Some(77));
    }

    #[tokio::test]
    async fn shtrih_driver_auto_opens_shift_and_sends_correction_tlv_tags() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex as StdMutex};

        let shift_open = Arc::new(AtomicBool::new(false));
        let shift_c = Arc::clone(&shift_open);
        let tlv_tags_seen: Arc<StdMutex<Vec<u16>>> = Arc::new(StdMutex::new(Vec::new()));
        let tags_c = Arc::clone(&tlv_tags_seen);

        let mock = MockTransport::with_responder("shtrih-corr", move |written| {
            if written == [protocol::ENQ] {
                return vec![MockAction::Bytes(vec![protocol::NAK])];
            }
            if written.first() == Some(&protocol::STX) && written.len() >= 3 {
                let cmd = written[2];
                let payload = if cmd == 0x8D && !shift_c.load(Ordering::SeqCst) {
                    // Return 0x73 (shift closed) so driver auto-opens shift via 0xE0
                    vec![0x8D, 0x73, 30]
                } else if cmd == 0xE0 {
                    shift_c.store(true, Ordering::SeqCst);
                    vec![0xE0, 0x00, 30]
                } else if cmd == 0xFF && written.len() >= 4 {
                    let sub = written[3];
                    if sub == 0x0C && written.len() >= 10 {
                        let tag_id = u16::from_le_bytes([written[8], written[9]]);
                        if let Ok(mut g) = tags_c.lock() {
                            g.push(tag_id);
                        }
                    }
                    if sub == 0x45 {
                        let mut p = vec![0xFF, 0x45, 0x00, 30, 0, 0, 0, 0];
                        p.extend_from_slice(&88u32.to_le_bytes());
                        p
                    } else {
                        vec![0xFF, sub, 0x00, 30, 0, 0, 0]
                    }
                } else {
                    vec![cmd, 0x00, 30]
                };
                let mut out = vec![protocol::ACK];
                out.extend_from_slice(&protocol::encode_frame(&payload).unwrap_or_default());
                return vec![MockAction::Bytes(out)];
            }
            vec![]
        });

        let cfg = DeviceConfig {
            num_device: 1,
            id_device: "shtrih-corr".to_string(),
            name: "Ритейл-01Ф".to_string(),
            kind: DeviceKind::ShtrihM,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: None,
            shtrih: Some(ShtrihDeviceSettings::default()),
            inpas: None,
            sberbank: None,
            scale: None,
        };
        let mut drv = ShtrihDriver::new(cfg, Box::new(mock));
        let corr_req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(2), // sellCorrection
            time_zone: Some(2),
            internet_mode: Some(true),
            fiscal_doc_number_ref: Some(500),
            correction_type: Some(0),
            correction_description: Some("Акт коррекции".to_string()),
            correction_base_date: Some("2026-12-22".to_string()),
            correction_base_number: Some("АКТ-9".to_string()),
            sum_tax22: Some(122.0),
            cash_less_type1: Some(122.0),
            ..Default::default()
        };
        let resp = drv.execute(&corr_req).await.unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(resp.check_number, Some(88));
        assert!(shift_open.load(Ordering::SeqCst));

        let tags = tlv_tags_seen.lock().map(|g| g.clone()).unwrap_or_default();
        for expected in [1125u16, 1011, 2040, 1173, 1177, 1178, 1179] {
            assert!(tags.contains(&expected), "expected TLV tag {expected} in {tags:?}");
        }
    }
}
