pub mod protocol;

use async_trait::async_trait;
use chrono::{Local, Utc};
use openkkm_core::api::{CommandRequest, CommandResponse, ExecuteStatus, UnitListItem};
use openkkm_core::config::{DeviceConfig, InpasDeviceSettings};
use openkkm_core::driver::DeviceDriver;
use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use protocol::{ops, tags, SmartSaleMessage};
use std::time::Duration;

/// Pure-Rust INPAS SmartSale (DualConnector SA) acquiring terminal driver.
/// Works natively over TCP and COM/USB-serial on both Windows and Linux without DualConnector COM DLLs.
pub struct InpasDriver {
    config: DeviceConfig,
    settings: InpasDeviceSettings,
    transport: Box<dyn ByteTransport>,
}

impl InpasDriver {
    pub fn new(config: DeviceConfig, transport: Box<dyn ByteTransport>) -> Self {
        let settings = config.inpas.clone().unwrap_or_default();
        Self {
            config,
            settings,
            transport,
        }
    }

    fn base_message(&self, op_code: &str) -> SmartSaleMessage {
        let mut msg = SmartSaleMessage::new();
        msg.set_str(tags::OPERATION_CODE, op_code);
        msg.set_str(tags::CURRENCY_CODE, &self.settings.currency_code);
        msg.set_str(
            tags::TERMINAL_DATE_TIME,
            &Local::now().format("%Y%m%d%H%M%S").to_string(),
        );
        let tid = self.settings.terminal_id.trim();
        if !tid.is_empty() && tid != "00000001" {
            msg.set_str(tags::TERMINAL_ID, tid);
        }
        msg.set_str(tags::MODEL_NO, &self.settings.model_no);
        msg
    }

    fn format_diagnostic_tags(reply: &SmartSaleMessage) -> String {
        let mut parts = Vec::new();
        for (&tag, val) in &reply.fields {
            // Never log card PAN (tag 10) or full slip (tags 76/90)
            if matches!(tag, tags::PAN | tags::RECEIPT_DATA_76 | tags::RECEIPT_DATA_90) {
                continue;
            }
            if let Some(s) = reply.get_str(tag) {
                let clean: String = s
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .take(64)
                    .collect();
                parts.push(format!("{tag}={}", clean.trim()));
            } else {
                parts.push(format!("{tag}=<{}b>", val.len()));
            }
        }
        parts.join(", ")
    }

    fn format_kopecks(amount_rub: f64) -> String {
        let kop = (amount_rub.abs() * 100.0).round() as u64;
        kop.to_string()
    }

    async fn exchange(
        &mut self,
        msg: &SmartSaleMessage,
        cmd_timeout: Duration,
    ) -> Result<SmartSaleMessage> {
        self.transport.ensure_connected(3).await?;
        let io_timeout = Duration::from_secs(5);
        self.transport.purge_rx().await;

        if let Err(e) = protocol::send_frame(self.transport.as_mut(), msg, io_timeout).await {
            if e.is_retryable_transport() {
                self.transport.disconnect().await;
            }
            return Err(e);
        }

        let deadline = tokio::time::Instant::now() + cmd_timeout;
        let mut accumulated_slip = String::new();
        let mut final_reply: Option<SmartSaleMessage> = None;

        // INPAS SmartSale SA terminals without a built-in printer (PAX S300 / Q25)
        // emit intermediate service frames (display prompts, host-wait, print-slip callbacks)
        // WITHOUT Tag 39 (STATUS) and WITHOUT Tag 15 (RESPONSE_CODE_HOST) before the final frame.
        for _step in 0..32 {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return Err(OpenKkmError::Timeout {
                    timeout_ms: cmd_timeout.as_millis() as u64,
                    context: "Тайм-аут ожидания финального ответа терминала INPAS".to_string(),
                });
            }

            let reply = match protocol::receive_frame(self.transport.as_mut(), rem).await {
                Ok(r) => r,
                Err(e) => {
                    if e.is_retryable_transport() {
                        self.transport.disconnect().await;
                    }
                    return Err(e);
                }
            };

            // Accumulate any receipt slip chunk sent in intermediate or final frames
            if let Some(s) = reply
                .get_str(tags::RECEIPT_DATA_90)
                .or_else(|| reply.get_str(tags::RECEIPT_DATA_76))
            {
                if !s.trim().is_empty() {
                    if !accumulated_slip.is_empty() {
                        accumulated_slip.push('\n');
                    }
                    accumulated_slip.push_str(&s);
                }
            }

            let has_status = reply
                .get_str(tags::STATUS)
                .is_some_and(|s| !s.trim().is_empty());
            let has_host = reply
                .get_str(tags::RESPONSE_CODE_HOST)
                .is_some_and(|s| !s.trim().is_empty());

            if has_status || has_host {
                final_reply = Some(reply);
                break;
            }

            // Intermediate frame (no Tag 39 and no Tag 15): log and acknowledge service callback
            tracing::info!(
                tags = %Self::format_diagnostic_tags(&reply),
                "INPAS intermediate frame received; continuing to wait for final response"
            );

            let is_service_callback = reply.get_str(tags::OPERATION_CODE).as_deref()
                == Some(ops::SERVICE)
                || reply.fields.contains_key(&tags::COMMAND_MODE)
                || reply.fields.contains_key(&tags::COMMAND_MODE_2)
                || reply.fields.contains_key(&tags::RECEIPT_DATA_90)
                || reply.fields.contains_key(&tags::RECEIPT_DATA_76);

            if is_service_callback {
                let mut cb_ack = SmartSaleMessage::new();
                cb_ack.set_str(tags::OPERATION_CODE, ops::SERVICE);
                if let Some(m1) = reply.get_str(tags::COMMAND_MODE) {
                    cb_ack.set_str(tags::COMMAND_MODE, &m1);
                }
                if let Some(m2) = reply.get_str(tags::COMMAND_MODE_2) {
                    cb_ack.set_str(tags::COMMAND_MODE_2, &m2);
                }
                if let Some(tid) = reply.get_str(tags::TERMINAL_ID) {
                    cb_ack.set_str(tags::TERMINAL_ID, &tid);
                }
                cb_ack.set_str(tags::COMMAND_RESULT, "0");
                if let Err(e) =
                    protocol::send_frame(self.transport.as_mut(), &cb_ack, io_timeout).await
                {
                    tracing::warn!(error = %e, "Failed to send INPAS intermediate callback ACK");
                }
            }
        }

        let mut reply = final_reply.ok_or_else(|| OpenKkmError::Protocol {
            protocol: "INPAS-SA".to_string(),
            message: "Терминал INPAS прислал слишком много промежуточных кадров без финального статуса".to_string(),
        })?;

        if !accumulated_slip.is_empty()
            && reply.get_str(tags::RECEIPT_DATA_90).is_none()
            && reply.get_str(tags::RECEIPT_DATA_76).is_none()
        {
            reply.set_str(tags::RECEIPT_DATA_90, &accumulated_slip);
        }

        // For financial ops, if approved and still no slip was received, try requesting slip (Op 63 Mode2=16)
        let is_financial = matches!(
            msg.get_str(tags::OPERATION_CODE).as_deref(),
            Some(ops::SALE | ops::RETURN | ops::CANCEL | ops::PRE_AUTH | ops::EMERGENCY_REVERSAL)
        );
        let approved = matches!(reply.get_str(tags::STATUS).as_deref(), Some("1" | "00"))
            || reply.get_str(tags::RESPONSE_CODE_HOST).as_deref() == Some("00");

        if is_financial
            && approved
            && reply.get_str(tags::RECEIPT_DATA_90).is_none()
            && reply.get_str(tags::RECEIPT_DATA_76).is_none()
        {
            let mut slip_req = self.base_message(ops::SERVICE);
            slip_req.set_str(tags::COMMAND_MODE_2, "16");
            if let Ok(slip_reply) = protocol::run_command(
                self.transport.as_mut(),
                &slip_req,
                io_timeout,
                Duration::from_secs(5),
            )
            .await
            {
                if let Some(s) = slip_reply.fields.get(&tags::RECEIPT_DATA_90) {
                    reply.set_bytes(tags::RECEIPT_DATA_90, s.clone());
                }
            }
        }

        Ok(reply)
    }

    fn map_response(
        &self,
        request: &CommandRequest,
        reply: &SmartSaleMessage,
    ) -> CommandResponse {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        let status_code = reply.get_str(tags::STATUS).unwrap_or_default();
        let host_code = reply.get_str(tags::RESPONSE_CODE_HOST).unwrap_or_default();
        let text_resp = reply.get_str(tags::TEXT_RESPONSE).unwrap_or_default();

        // In INPAS SmartSale: Tag 39 ("1" = approved) or Tag 15 ("00" = approved)
        let approved = status_code == "1" || host_code == "00" || status_code == "00";

        let rrn = reply.get_str(tags::REFERENCE_NUMBER).unwrap_or_default();
        let auth = reply.get_str(tags::AUTHORIZATION_CODE).unwrap_or_default();
        let pan = reply.get_str(tags::PAN).unwrap_or_default();
        let trx_id = reply.get_str(tags::TERMINAL_TRX_ID).unwrap_or_default();
        let tid = reply
            .get_str(tags::TERMINAL_ID)
            .unwrap_or_else(|| self.settings.terminal_id.clone());
        let slip = reply
            .get_str(tags::RECEIPT_DATA_90)
            .or_else(|| reply.get_str(tags::RECEIPT_DATA_76))
            .unwrap_or_default();
        let receipt_num = reply
            .get_str(tags::SLIP_NUMBER)
            .or_else(|| reply.get_str(tags::SLIP_NUMBER_108))
            .unwrap_or_else(|| request.receipt_number.clone().unwrap_or_default());
        let trans_date = reply
            .get_str(tags::DATE_TIME_HOST)
            .or_else(|| reply.get_str(tags::TERMINAL_DATE_TIME))
            .unwrap_or_else(|| Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string());

        let universal_id = if !rrn.is_empty() && !auth.is_empty() {
            format!("{rrn};{auth};{trx_id}")
        } else if !rrn.is_empty() {
            rrn.clone()
        } else {
            trx_id
        };

        let mut resp = if approved {
            CommandResponse::ok(&request.command, id_cmd, num)
        } else {
            let diag = Self::format_diagnostic_tags(reply);
            let err_text = if !text_resp.is_empty() {
                format!("INPAS отказ (код {host_code}/{status_code}): {text_resp} [{diag}]")
            } else {
                format!(
                    "INPAS операция отклонена (status={status_code}, host={host_code}) [{diag}]"
                )
            };
            CommandResponse::error(&request.command, id_cmd, num, ExecuteStatus::Error, err_text)
        };

        resp.universal_id = Some(universal_id);
        resp.amount = request.amount;
        resp.card_number = Some(pan);
        resp.receipt_number = Some(receipt_num);
        resp.rrn_code = Some(rrn);
        resp.authorization_code = Some(auth);
        resp.slip = Some(slip);
        resp.print_slip_on_terminal = Some(self.settings.print_slip_on_terminal);
        resp.terminal_id = Some(tid);
        resp.trans_date = Some(trans_date);
        resp.message = text_resp;
        resp
    }

    fn apply_universal_id(msg: &mut SmartSaleMessage, req: &CommandRequest) {
        if let Some(ref uid) = req.universal_id {
            let parts: Vec<&str> = uid.split(';').collect();
            if let Some(rrn) = parts.first().filter(|s| !s.is_empty()) {
                msg.set_str(tags::REFERENCE_NUMBER, rrn);
            }
            if let Some(auth) = parts.get(1).filter(|s| !s.is_empty()) {
                msg.set_str(tags::AUTHORIZATION_CODE, auth);
            }
            if let Some(trx) = parts.get(2).filter(|s| !s.is_empty()) {
                msg.set_str(tags::TERMINAL_TRX_ID, trx);
            }
        }
        if let Some(ref rrn) = req.rrn_code {
            if !rrn.is_empty() {
                msg.set_str(tags::REFERENCE_NUMBER, rrn);
            }
        }
        if let Some(ref auth) = req.authorization_code {
            if !auth.is_empty() {
                msg.set_str(tags::AUTHORIZATION_CODE, auth);
            }
        }
    }
}

#[async_trait]
impl DeviceDriver for InpasDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        self.transport.ensure_connected(3).await
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let timeout_ms = request
            .timeout
            .map(|s| s * 1000)
            .unwrap_or(self.settings.command_timeout_ms)
            .max(5_000);
        let cmd_timeout = Duration::from_millis(timeout_ms);
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        match request.command.as_str() {
            "DeviceTest" | "GetDataKKT" => {
                // Standard INPAS SmartSale SA link test (OperationCode = 26)
                let mut msg = SmartSaleMessage::new();
                msg.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
                let tid = self.settings.terminal_id.trim();
                if !tid.is_empty() && tid != "00000001" {
                    msg.set_str(tags::TERMINAL_ID, tid);
                }
                msg.set_str(tags::MODEL_NO, &self.settings.model_no);
                let reply = self.exchange(&msg, Duration::from_secs(10)).await?;
                Ok(self.map_response(request, &reply))
            }
            "PrintSlipOnTerminal" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.print_slip_on_terminal = Some(self.settings.print_slip_on_terminal);
                resp.terminal_id = Some(self.settings.terminal_id.clone());
                Ok(resp)
            }
            "PayByPaymentCard" => {
                let amount = request.amount.ok_or_else(|| {
                    OpenKkmError::InvalidRequest("Не указана сумма Amount для PayByPaymentCard".into())
                })?;
                let mut msg = self.base_message(ops::SALE);
                msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount));
                if request.on_sbp == Some(true) {
                    // INPAS SmartSale SBP QR mode (tag 26 = "1" / SBP indicator)
                    msg.set_str(tags::COMMAND_MODE, "1");
                    msg.set_str(tags::COMMAND_MODE_2, "10");
                }
                if let Some(ref rn) = request.receipt_number {
                    msg.set_str(tags::SLIP_NUMBER, rn);
                }
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "ReturnPaymentByPaymentCard" => {
                let amount = request.amount.ok_or_else(|| {
                    OpenKkmError::InvalidRequest("Не указана сумма Amount для возврата".into())
                })?;
                let mut msg = self.base_message(ops::RETURN);
                msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount));
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "CancelPaymentByPaymentCard" => {
                let mut msg = self.base_message(ops::CANCEL);
                if let Some(amount) = request.amount {
                    msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount));
                }
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "AuthorisationByPaymentCard" => {
                let amount = request.amount.ok_or_else(|| {
                    OpenKkmError::InvalidRequest("Не указана сумма Amount для предавторизации".into())
                })?;
                let mut msg = self.base_message(ops::PRE_AUTH);
                msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount));
                msg.set_str(tags::COMMAND_MODE, "1");
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "AuthConfirmationByPaymentCard" => {
                let amount = request.amount.ok_or_else(|| {
                    OpenKkmError::InvalidRequest("Не указана сумма Amount для подтверждения".into())
                })?;
                let mut msg = self.base_message(ops::PRE_AUTH);
                msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount));
                msg.set_str(tags::COMMAND_MODE, "2");
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "CancelAuthorisationByPaymentCard" => {
                let mut msg = self.base_message(ops::CANCEL);
                if let Some(amount) = request.amount {
                    msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount));
                }
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "EmergencyReversal" => {
                let mut msg = self.base_message(ops::EMERGENCY_REVERSAL);
                if let Some(amount) = request.amount {
                    msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount));
                }
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "Settlement" => {
                let msg = self.base_message(ops::SETTLEMENT);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "TerminalReport" => {
                let mut msg = self.base_message(ops::SERVICE);
                let mode2 = if request.detailed.unwrap_or(false) { "21" } else { "20" };
                msg.set_str(tags::COMMAND_MODE_2, mode2);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "TransactionDetails" => {
                let mut msg = self.base_message(ops::SERVICE);
                msg.set_str(tags::COMMAND_MODE_2, "22");
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            other => Err(OpenKkmError::UnsupportedCommand(format!(
                "Терминал INPAS не поддерживает команду {other}"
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
            openkkm_core::TransportConfig::Virtual => (String::new(), "virtual".to_string()),
        };
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: "INPAS-SA-2.2".to_string(),
            ip,
            port,
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            kkt_number: self.settings.terminal_id.clone(),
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
    use openkkm_core::config::{DeviceKind, TransportConfig};
    use openkkm_transport::mock::{MockAction, MockTransport};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn handles_intermediate_display_and_slip_frames_before_final_approval() {
        let step = Arc::new(AtomicUsize::new(0));
        let step_c = Arc::clone(&step);

        let mock = MockTransport::with_responder("inpas-intermediate", move |written| {
            // Host ACK for a received frame -> no reply needed
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            let n = step_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Step 1: terminal sends intermediate slip/service frame WITHOUT tag 39 / tag 15
                let mut inter = SmartSaleMessage::new();
                inter.set_str(tags::OPERATION_CODE, ops::SERVICE);
                inter.set_str(tags::COMMAND_MODE_2, "16");
                inter.set_str(tags::TERMINAL_ID, "95039854");
                inter.set_str(tags::RECEIPT_DATA_90, "=== БАНКОВСКИЙ СЛИП ===\nОДОБРЕНО");
                let mut bytes = vec![protocol::ACK];
                bytes.extend_from_slice(&inter.encode_frame().unwrap_or_default());
                return vec![MockAction::Bytes(bytes)];
            }
            // Step 2: after host acknowledges callback (Op=63, Tag 67=0), terminal sends final approval
            let mut fin = SmartSaleMessage::new();
            fin.set_str(tags::STATUS, "1");
            fin.set_str(tags::RESPONSE_CODE_HOST, "00");
            fin.set_str(tags::REFERENCE_NUMBER, "987654321012");
            fin.set_str(tags::AUTHORIZATION_CODE, "A55555");
            fin.set_str(tags::TERMINAL_ID, "95039854");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&fin.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });

        let cfg = DeviceConfig {
            num_device: 2,
            id_device: "inpas-test".to_string(),
            name: "PAX S300".to_string(),
            kind: DeviceKind::InpasSmartSale,
            enabled: true,
            hardware_id: Some("inpas:95039854".to_string()),
            auto_managed: true,
            transport: TransportConfig::Virtual,
            atol: None,
            shtrih: None,
            inpas: Some(InpasDeviceSettings {
                terminal_id: "95039854".to_string(),
                ..Default::default()
            }),
            sberbank: None,
            scale: None,
        };

        let mut drv = InpasDriver::new(cfg, Box::new(mock));
        let req = CommandRequest {
            command: "PayByPaymentCard".to_string(),
            num_device: 2,
            amount: Some(1050.0),
            id_command: Some("bp-test-1050".to_string()),
            ..Default::default()
        };

        let resp = drv.execute(&req).await;
        assert!(resp.is_ok(), "unexpected error: {:?}", resp.err());
        if let Ok(r) = resp {
            assert_eq!(r.status, ExecuteStatus::Ok);
            assert_eq!(r.rrn_code.as_deref(), Some("987654321012"));
            assert_eq!(r.authorization_code.as_deref(), Some("A55555"));
            assert!(r.slip.as_deref().unwrap_or("").contains("БАНКОВСКИЙ СЛИП"));
        }
    }
}
