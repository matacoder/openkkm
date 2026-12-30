use async_trait::async_trait;
use chrono::Utc;
use openkkm_core::api::{CommandRequest, CommandResponse, ExecuteStatus, UnitListItem};
use openkkm_core::config::DeviceConfig;
use openkkm_core::driver::DeviceDriver;
use openkkm_core::{OpenKkmError, Result};
use std::collections::VecDeque;

/// Максимальное число транзакций, хранимых эмулятором в памяти (старые вытесняются).
pub const MAX_EMULATED_TRANSACTIONS: usize = 1000;

const OP_SALE: &str = "ОПЛАТА";
const OP_PRE_AUTH: &str = "ПРЕДАВТОРИЗАЦИЯ";

#[derive(Debug, Clone)]
struct EmulatedTx {
    universal_id: String,
    rrn: String,
    auth_code: String,
    receipt_number: String,
    card_number: String,
    amount: f64,
    operation: String,
    timestamp: String,
    slip: String,
    reversed: bool,
}

/// Stateful Acquiring Terminal Emulator (compatible with INPAS SmartSale workflows).
pub struct GateEmulatorDriver {
    config: DeviceConfig,
    terminal_id: String,
    seq: u64,
    transactions: VecDeque<EmulatedTx>,
}

impl GateEmulatorDriver {
    pub fn new(config: DeviceConfig) -> Self {
        let terminal_id = config
            .inpas
            .as_ref()
            .map(|i| i.terminal_id.clone())
            .unwrap_or_else(|| format!("EMU{:05}", config.num_device));
        Self {
            config,
            terminal_id,
            seq: 1000,
            transactions: VecDeque::new(),
        }
    }

    fn format_slip(&self, op: &str, amount: f64, rrn: &str, auth: &str, card: &str) -> String {
        let dt = Utc::now().format("%d.%m.%Y %H:%M:%S");
        format!(
            "================================\r\n\
             БАНКОВСКИЙ ЧЕК (ЭМУЛЯТОР INPAS)\r\n\
             Терминал: {tid}\r\n\
             Дата: {dt}\r\n\
             Операция: {op}\r\n\
             Карта: {card}\r\n\
             Сумма: {amount:.2} RUB\r\n\
             RRN: {rrn}\r\n\
             Код авт.: {auth}\r\n\
             Статус: ОДОБРЕНО\r\n\
             ================================\r\n",
            tid = self.terminal_id
        )
    }

    fn record(&mut self, tx: EmulatedTx) {
        while self.transactions.len() >= MAX_EMULATED_TRANSACTIONS {
            self.transactions.pop_front();
        }
        self.transactions.push_back(tx);
    }

    /// Поиск исходной операции `operation` по UniversalID (приоритетно) или RRN.
    fn find_original(&self, req: &CommandRequest, operation: &str) -> Option<usize> {
        let uid = req
            .universal_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let rrn = req
            .rrn_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        self.transactions.iter().rposition(|t| {
            t.operation == operation
                && !t.reversed
                && match (uid, rrn) {
                    (Some(u), _) => t.universal_id == u,
                    (None, Some(r)) => t.rrn == r,
                    (None, None) => false,
                }
        })
    }

    fn build_tx_response(&self, req: &CommandRequest, tx: &EmulatedTx) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let mut resp = CommandResponse::ok(&req.command, id_cmd, self.config.num_device);
        resp.universal_id = Some(tx.universal_id.clone());
        resp.amount = Some(tx.amount);
        resp.card_number = Some(tx.card_number.clone());
        resp.receipt_number = Some(tx.receipt_number.clone());
        resp.rrn_code = Some(tx.rrn.clone());
        resp.authorization_code = Some(tx.auth_code.clone());
        resp.slip = Some(tx.slip.clone());
        resp.print_slip_on_terminal = Some(false);
        resp.terminal_id = Some(self.terminal_id.clone());
        resp.trans_date = Some(tx.timestamp.clone());
        resp.message = "ОДОБРЕНО".to_string();
        resp
    }
}

#[async_trait]
impl DeviceDriver for GateEmulatorDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        Ok(())
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        match request.command.as_str() {
            "DeviceTest" | "GetDataKKT" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.terminal_id = Some(self.terminal_id.clone());
                resp.message = "Терминал (эмулятор) готов".to_string();
                Ok(resp)
            }
            "PrintSlipOnTerminal" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.print_slip_on_terminal = Some(false);
                resp.terminal_id = Some(self.terminal_id.clone());
                Ok(resp)
            }
            "PayByPaymentCard" | "AuthorisationByPaymentCard" => {
                let amount = request.amount.unwrap_or(0.0);
                if !amount.is_finite() || amount <= 0.0 {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        "Сумма операции должна быть больше 0",
                    ));
                }
                self.seq += 1;
                let rrn = format!("{:012}", self.seq);
                let auth = format!("A{:05}", self.seq % 100_000);
                let uid = format!("{rrn};{auth};{}", self.seq);
                let card = request
                    .card_number
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "2202****4321".to_string());
                let receipt_number = request
                    .receipt_number
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("{}", self.seq));
                let op_label = if request.command == "PayByPaymentCard" {
                    OP_SALE
                } else {
                    OP_PRE_AUTH
                };
                let slip = self.format_slip(op_label, amount, &rrn, &auth, &card);
                let tx = EmulatedTx {
                    universal_id: uid,
                    rrn,
                    auth_code: auth,
                    receipt_number,
                    card_number: card,
                    amount,
                    operation: op_label.to_string(),
                    timestamp: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
                    slip,
                    reversed: false,
                };
                let resp = self.build_tx_response(request, &tx);
                self.record(tx);
                Ok(resp)
            }
            "ReturnPaymentByPaymentCard"
            | "CancelPaymentByPaymentCard"
            | "AuthConfirmationByPaymentCard"
            | "CancelAuthorisationByPaymentCard" => {
                let original_op = match request.command.as_str() {
                    "ReturnPaymentByPaymentCard" | "CancelPaymentByPaymentCard" => OP_SALE,
                    _ => OP_PRE_AUTH,
                };
                let Some(orig_idx) = self.find_original(request, original_op) else {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        "Исходная операция не найдена (проверьте UniversalID / RRN) — операция отклонена",
                    ));
                };
                let orig_amount = self.transactions.get(orig_idx).map_or(0.0, |t| t.amount);
                let amount = request.amount.unwrap_or(orig_amount);
                if !amount.is_finite() || amount <= 0.0 || amount > orig_amount + 0.000_1 {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        format!(
                            "Сумма операции {amount:.2} должна быть больше 0 и не больше суммы исходной операции {orig_amount:.2}"
                        ),
                    ));
                }
                // Отмена и подтверждение «закрывают» исходную операцию: повторно её использовать нельзя.
                if request.command != "ReturnPaymentByPaymentCard" {
                    if let Some(orig) = self.transactions.get_mut(orig_idx) {
                        orig.reversed = true;
                    }
                }
                self.seq += 1;
                let rrn = request
                    .rrn_code
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("{:012}", self.seq));
                let auth = request
                    .authorization_code
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("R{:05}", self.seq % 100_000));
                let uid = request
                    .universal_id
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("{rrn};{auth};{}", self.seq));
                let card = "2202****4321".to_string();
                let op_label = match request.command.as_str() {
                    "ReturnPaymentByPaymentCard" => "ВОЗВРАТ",
                    "CancelPaymentByPaymentCard" => "ОТМЕНА",
                    "AuthConfirmationByPaymentCard" => "ПОДТВЕРЖДЕНИЕ",
                    _ => "ОТМЕНА ПРЕДАВТОРИЗАЦИИ",
                };
                let slip = self.format_slip(op_label, amount, &rrn, &auth, &card);
                let tx = EmulatedTx {
                    universal_id: uid,
                    rrn,
                    auth_code: auth,
                    receipt_number: format!("{}", self.seq),
                    card_number: card,
                    amount,
                    operation: op_label.to_string(),
                    timestamp: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
                    slip,
                    reversed: false,
                };
                let resp = self.build_tx_response(request, &tx);
                self.record(tx);
                Ok(resp)
            }
            "EmergencyReversal" => {
                if let Some(last) = self.transactions.iter_mut().rev().find(|t| !t.reversed) {
                    last.reversed = true;
                    let clone = last.clone();
                    let mut resp = self.build_tx_response(request, &clone);
                    resp.message = "АВАРИЙНАЯ ОТМЕНА ВЫПОЛНЕНА".to_string();
                    Ok(resp)
                } else {
                    Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::NotFound,
                        "Нет транзакции для аварийной отмены",
                    ))
                }
            }
            "Settlement" | "TerminalReport" => {
                let count = self.transactions.iter().filter(|t| !t.reversed).count();
                let total: f64 = self
                    .transactions
                    .iter()
                    .filter(|t| !t.reversed && t.operation == OP_SALE)
                    .map(|t| t.amount)
                    .sum();
                let mut slip = format!(
                    "=== СВЕРКА ИТОГОВ (ЭМУЛЯТОР) ===\r\nТерминал: {}\r\nОпераций: {count}\r\nИтого продаж: {total:.2} RUB\r\n",
                    self.terminal_id
                );
                if request.detailed.unwrap_or(false) {
                    for tx in &self.transactions {
                        slip.push_str(&format!(
                            "  {} | {} | {:.2} | RRN {}\r\n",
                            tx.timestamp, tx.operation, tx.amount, tx.rrn
                        ));
                    }
                }
                if request.command == "Settlement" {
                    self.transactions.clear();
                }
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.slip = Some(slip);
                resp.terminal_id = Some(self.terminal_id.clone());
                Ok(resp)
            }
            "TransactionDetails" => {
                let uid = request.universal_id.as_deref().unwrap_or("");
                let found = if uid.is_empty() {
                    self.transactions.back()
                } else {
                    self.transactions
                        .iter()
                        .rev()
                        .find(|t| t.universal_id == uid)
                };
                if let Some(tx) = found {
                    Ok(self.build_tx_response(request, tx))
                } else {
                    Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::NotFound,
                        format!("Транзакция {uid} не найдена"),
                    ))
                }
            }
            other => Err(OpenKkmError::UnsupportedCommand(format!(
                "Эмулятор эквайринга не поддерживает команду {other}"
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
            firmware_version: "OpenKKM-GateEmu-1.0".to_string(),
            ip: String::new(),
            port: "virtual".to_string(),
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            kkt_number: self.terminal_id.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            ..Default::default()
        }
    }

    async fn reset_connection(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::config::DeviceKind;

    fn driver() -> GateEmulatorDriver {
        GateEmulatorDriver::new(DeviceConfig {
            num_device: 2,
            id_device: "emu-gate".into(),
            name: "Эмулятор эквайринга".into(),
            kind: DeviceKind::GateEmulator,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: openkkm_core::config::TransportConfig::Virtual,
            atol: None,
            dreamkas: None,
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
            atol_online: None,
        })
    }

    fn req(command: &str, amount: Option<f64>, uid: Option<&str>) -> CommandRequest {
        CommandRequest {
            command: command.into(),
            num_device: 2,
            amount,
            universal_id: uid.map(String::from),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn return_and_cancel_without_original_are_declined() -> Result<()> {
        let mut drv = driver();
        for cmd in [
            "ReturnPaymentByPaymentCard",
            "CancelPaymentByPaymentCard",
            "AuthConfirmationByPaymentCard",
            "CancelAuthorisationByPaymentCard",
        ] {
            let resp = drv.execute(&req(cmd, Some(100.0), None)).await?;
            assert_eq!(resp.status, ExecuteStatus::Error, "{cmd} без исходной");
            let resp = drv
                .execute(&req(cmd, Some(100.0), Some("000000009999;A0;9")))
                .await?;
            assert_eq!(
                resp.status,
                ExecuteStatus::Error,
                "{cmd} с чужим UniversalID"
            );
        }
        assert!(drv.transactions.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn return_of_existing_sale_is_approved_and_limited_by_amount() -> Result<()> {
        let mut drv = driver();
        let sale = drv
            .execute(&req("PayByPaymentCard", Some(150.0), None))
            .await?;
        assert_eq!(sale.status, ExecuteStatus::Ok);
        let uid = sale.universal_id.clone().unwrap_or_default();

        let too_much = drv
            .execute(&req("ReturnPaymentByPaymentCard", Some(200.0), Some(&uid)))
            .await?;
        assert_eq!(too_much.status, ExecuteStatus::Error);

        let ret = drv
            .execute(&req("ReturnPaymentByPaymentCard", Some(50.0), Some(&uid)))
            .await?;
        assert_eq!(ret.status, ExecuteStatus::Ok);

        let cancel = drv
            .execute(&req("CancelPaymentByPaymentCard", Some(150.0), Some(&uid)))
            .await?;
        assert_eq!(cancel.status, ExecuteStatus::Ok);
        // Повторная отмена той же операции недопустима.
        let again = drv
            .execute(&req("CancelPaymentByPaymentCard", Some(150.0), Some(&uid)))
            .await?;
        assert_eq!(again.status, ExecuteStatus::Error);
        Ok(())
    }

    #[tokio::test]
    async fn nan_amount_is_declined() -> Result<()> {
        let mut drv = driver();
        let resp = drv
            .execute(&req("PayByPaymentCard", Some(f64::NAN), None))
            .await?;
        assert_eq!(resp.status, ExecuteStatus::Error);
        Ok(())
    }

    #[tokio::test]
    async fn transaction_history_is_bounded() -> Result<()> {
        let mut drv = driver();
        for _ in 0..(MAX_EMULATED_TRANSACTIONS + 25) {
            drv.execute(&req("PayByPaymentCard", Some(1.0), None))
                .await?;
        }
        assert_eq!(drv.transactions.len(), MAX_EMULATED_TRANSACTIONS);
        Ok(())
    }
}
