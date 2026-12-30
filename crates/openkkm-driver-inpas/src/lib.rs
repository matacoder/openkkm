pub mod dualconnector;
pub mod dualconnector_dll;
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

enum InpasBackend {
    /// Direct pure-Rust binary SmartSale SA transport (COM/USB-serial or TCP/LAN).
    DirectSa(Box<dyn ByteTransport>),
    /// Official INPAS DualConnector 2.0 (`DC Service` / `DCProxy`) HTTP XML gateway (`http://127.0.0.1:9015`).
    DualConnectorHttp(dualconnector::DualConnectorHttpClient),
    /// Official installed INPAS `DualConnector.dll` (.NET/COM library with built-in host-proxy).
    DualConnectorDll(dualconnector_dll::DualConnectorDllClient),
}

/// Вариант подключения терминала — для расчёта фактического тайм-аута.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendKind {
    DirectSa,
    Http,
    Dll,
}

/// Класс команды драйвера INPAS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandClass {
    /// Финансовая операция: оплата, возврат, отмена, преавторизация, аварийная отмена.
    Financial,
    /// Сверка итогов (закрытие банковской смены).
    Settlement,
    /// Тест связи с терминалом.
    LinkTest,
    /// Сервисная операция: отчёт терминала.
    Service,
    /// Информационная операция: сведения о транзакции.
    Information,
    /// Ответ формирует драйвер без обмена с терминалом.
    Local,
}

/// Запас HTTP-клиента DualConnector сверх тайм-аута команды (см. `dualconnector::exchange_raw`).
const HTTP_EXTRA: Duration = Duration::from_secs(5);
/// Запас моста DualConnector.dll сверх тайм-аута команды (см. `dualconnector_dll::exchange`).
const DLL_EXTRA: Duration = Duration::from_secs(12);
/// Запас прямого SA-канала: запрос слипа после одобрения (Op 63, Mode2 = 16).
const SA_EXTRA: Duration = Duration::from_secs(10);

/// Прежнее значение по умолчанию, сохранённое на действующих кассах.
pub const LEGACY_DEFAULT_TIMEOUT_MS: u64 = 60_000;
/// Минимальное ожидание карты при прежнем тайм-ауте.
pub const FINANCIAL_MIN_TIMEOUT_MS: u64 = 120_000;
/// Ожидание подтверждения в банковском приложении.
pub const SBP_MIN_TIMEOUT_MS: u64 = 180_000;

fn command_timeout(settings_ms: u64, req: &CommandRequest) -> Duration {
    let financial = matches!(
        req.command.as_str(),
        "PayByPaymentCard"
            | "ReturnPaymentByPaymentCard"
            | "CancelPaymentByPaymentCard"
            | "PreAuthByPaymentCard"
            | "AuthorisationByPaymentCard"
    );
    let explicit = req.timeout.filter(|&s| s > 0);
    let ms = explicit.map_or(settings_ms, |s| s.saturating_mul(1000));
    let ms = match (financial, req.on_sbp, ms) {
        (true, Some(true), LEGACY_DEFAULT_TIMEOUT_MS) => SBP_MIN_TIMEOUT_MS,
        (true, _, LEGACY_DEFAULT_TIMEOUT_MS) => FINANCIAL_MIN_TIMEOUT_MS,
        (true, Some(true), _) if explicit.is_none() && ms >= LEGACY_DEFAULT_TIMEOUT_MS => {
            ms.max(SBP_MIN_TIMEOUT_MS)
        }
        _ => ms,
    };
    Duration::from_millis(ms.clamp(5_000, protocol::MAX_TIMEOUT_SECS * 1000))
}

/// Сколько драйвер может выполнять команду до ответа: тайм-аут обмена плюс запас транспорта
/// и, для DualConnector.dll без проверенного терминала, предварительная проверка связи.
fn effective_timeout_for(
    kind: BackendKind,
    settings_ms: u64,
    dll_unverified: bool,
    req: &CommandRequest,
) -> Option<Duration> {
    let probe = (kind == BackendKind::Dll && dll_unverified)
        .then(|| Duration::from_millis(settings_ms.clamp(5_000, 45_000)) + DLL_EXTRA);
    let exchange = match req.command.as_str() {
        "GetDataKKT" | "PrintSlipOnTerminal" => None,
        "DeviceTest" => Some(command_timeout(settings_ms, req).min(Duration::from_secs(45))),
        _ => Some(command_timeout(settings_ms, req)),
    }
    .map(|t| match kind {
        BackendKind::Dll => t.clamp(Duration::from_secs(5), Duration::from_secs(300)) + DLL_EXTRA,
        BackendKind::Http => t.max(Duration::from_secs(5)) + HTTP_EXTRA,
        BackendKind::DirectSa => t + SA_EXTRA,
    });
    match (probe, exchange) {
        (None, None) => None,
        (p, e) => Some(p.unwrap_or_default() + e.unwrap_or_default()),
    }
}

/// Фактический тайм-аут, который драйвер INPAS применит к команде, по конфигурации устройства
/// (с учётом тайм-аута транспорта DualConnector.dll). Для сервера: столько ждать ответа драйвера.
pub fn effective_command_timeout(config: &DeviceConfig, req: &CommandRequest) -> Option<Duration> {
    let mut settings_ms = config.inpas.clone().unwrap_or_default().command_timeout_ms;
    let kind = match &config.transport {
        openkkm_core::TransportConfig::Http { .. } => BackendKind::Http,
        openkkm_core::TransportConfig::DualConnectorDll { timeout_ms, .. } => {
            if *timeout_ms > 0 {
                settings_ms = *timeout_ms;
            }
            BackendKind::Dll
        }
        _ => BackendKind::DirectSa,
    };
    effective_timeout_for(kind, settings_ms, true, req)
}

/// INPAS SmartSale acquiring terminal driver supporting both:
/// - pure-Rust direct SmartSale SA over COM/USB-serial & TCP/LAN (no external DLLs);
/// - INPAS DualConnector 2.0 HTTP XML proxy (`http://127.0.0.1:9015`) for USB-only terminals
///   that route banking host traffic through `DC Service` / `DCProxy`.
pub struct InpasDriver {
    config: DeviceConfig,
    settings: InpasDeviceSettings,
    backend: InpasBackend,
    dll_verified: bool,
    /// Причина, по которой перед новой финансовой операцией нужна сверка: последний финансовый
    /// обмен по прямому SA-каналу завершился с неизвестным исходом. SmartSale SA не даёт
    /// уникального идентификатора запроса в ответе, поэтому поздний ответ прошлой продажи с той же
    /// суммой невозможно отличить от ответа на новую — новую операцию не начинаем до сверки.
    reconcile_required: Option<String>,
}

impl InpasDriver {
    pub fn new(config: DeviceConfig, transport: Box<dyn ByteTransport>) -> Self {
        let settings = config.inpas.clone().unwrap_or_default();
        Self {
            config,
            settings,
            dll_verified: false,
            reconcile_required: None,
            backend: InpasBackend::DirectSa(transport),
        }
    }

    pub fn new_dualconnector_http(config: DeviceConfig, url: String) -> Result<Self> {
        let settings = config.inpas.clone().unwrap_or_default();
        let client = dualconnector::DualConnectorHttpClient::new(url)?;
        Ok(Self {
            config,
            settings,
            dll_verified: false,
            reconcile_required: None,
            backend: InpasBackend::DualConnectorHttp(client),
        })
    }

    pub fn new_dualconnector_dll(config: DeviceConfig, dll_path: Option<String>) -> Result<Self> {
        let mut settings = config.inpas.clone().unwrap_or_default();
        // Таймаут команды имеет приоритет над транспортом, затем настройкой устройства.
        if let openkkm_core::TransportConfig::DualConnectorDll { timeout_ms, .. } =
            &config.transport
        {
            if *timeout_ms > 0 {
                settings.command_timeout_ms = *timeout_ms;
            }
        }
        let client = dualconnector_dll::DualConnectorDllClient::new(dll_path)?;
        Ok(Self {
            config,
            settings,
            dll_verified: false,
            reconcile_required: None,
            backend: InpasBackend::DualConnectorDll(client),
        })
    }

    fn enrich_direct_transport_error(err: OpenKkmError) -> OpenKkmError {
        if let OpenKkmError::Transport { endpoint, message } = err {
            let lower = message.to_lowercase();
            let access_denied = lower.contains("отказано в доступе")
                || lower.contains("access is denied")
                || lower.contains("permission denied");
            if access_denied {
                let dc_port = dualconnector::detect_local_dualconnector_port();
                if dualconnector::is_local_dualconnector_listening(dc_port) {
                    return OpenKkmError::Transport {
                        endpoint,
                        message: format!(
                            "{message} — порт занят службой INPAS DualConnector 2.0 (http://127.0.0.1:{dc_port}). Нажмите «Найти оборудование» или добавьте терминал с адресом http://127.0.0.1:{dc_port}"
                        ),
                    };
                }
            }
            return OpenKkmError::Transport { endpoint, message };
        }
        err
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
        [tags::STATUS, tags::RESPONSE_CODE_HOST, tags::OPERATION_CODE]
            .into_iter()
            .filter_map(|tag| {
                reply
                    .get_str(tag)
                    .filter(|s| s.len() <= 4 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
                    .map(|s| format!("{tag}={s}"))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn redact(text: &str) -> String {
        let mut result = String::new();
        let mut run = String::new();
        let flush = |out: &mut String, run: &mut String| {
            let digits = run.bytes().filter(u8::is_ascii_digit).count();
            if digits >= 13 {
                out.push_str("****");
                out.extend(run.chars().filter(char::is_ascii_digit).skip(digits - 4));
                out.push_str(
                    &run[run
                        .trim_end_matches(|c: char| c.is_whitespace() || c == '-')
                        .len()..],
                );
            } else {
                out.push_str(run);
            }
            run.clear();
        };
        for c in text.chars() {
            if c.is_ascii_digit() || (!run.is_empty() && (c.is_whitespace() || c == '-')) {
                run.push(c);
            } else {
                flush(&mut result, &mut run);
                result.push(c);
            }
        }
        flush(&mut result, &mut run);
        result
    }

    /// Strip INPAS SmartSale printable-tag wrappers (`~0xDF^^...~0xDD^^/~`, `~0xDE^^`, etc.)
    /// from Tag 90 ReceiptData before printing on KKT.
    pub fn sanitize_receipt_slip(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        for line in raw.lines() {
            let trimmed = line.trim_start();
            let cleaned = if let Some(rest) = trimmed
                .strip_prefix("~0xDF^^")
                .or_else(|| trimmed.strip_prefix("0xDF^^"))
                .or_else(|| trimmed.strip_prefix("~0xDE^^"))
                .or_else(|| trimmed.strip_prefix("0xDE^^"))
                .or_else(|| trimmed.strip_prefix("~0xDA^^"))
                .or_else(|| trimmed.strip_prefix("0xDA^^"))
            {
                if let Some(idx) = rest.find("~0xDD^^") {
                    rest[..idx].trim_end()
                } else {
                    rest.trim_end()
                }
            } else {
                line.trim_end()
            };
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(cleaned);
        }
        Self::redact(out.trim())
    }

    /// Одобрен ли ответ операции `op_code`.
    ///
    /// Финансовые операции и сверка итогов — строго по единой классификации
    /// [`protocol::classify_operation_reply`] (одобрено ⇔ `Approved`), чтобы `/Execute`,
    /// снятие блокировки и проверка исхода не расходились.
    ///
    /// Тест связи (26) и сервисные команды (63) не классифицируются: статус (39) `1`/`17`
    /// при отсутствии или «одобряющем» коде хоста (15), иначе код хоста `00`, иначе
    /// результат команды (67) `0`, для теста связи — ещё и номер терминала (27).
    fn is_reply_approved(op_code: &str, reply: &SmartSaleMessage) -> bool {
        if let Some(outcome) = protocol::classify_operation_reply(op_code, reply) {
            return outcome == protocol::FinancialOutcome::Approved;
        }
        let host = reply
            .get_str(tags::RESPONSE_CODE_HOST)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let host_is_ok = |h: &str| matches!(h, "00" | "000" | "R00" | "r00");
        let is_service = matches!(op_code, ops::TEST_LINK | ops::SERVICE);
        // Ненулевой результат команды (67) при «успешных» статусе и коде хоста — не успех.
        if !is_service
            && reply
                .get_str(tags::COMMAND_RESULT)
                .is_some_and(|c| !c.trim().is_empty() && c.trim() != "0")
        {
            return false;
        }

        if let Some(st) = reply
            .get_str(tags::STATUS)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            if !matches!(st.as_str(), "1" | "17") {
                return false;
            }
            if let Some(ref h) = host {
                return host_is_ok(h);
            }
            return true;
        }
        if let Some(ref h) = host {
            return host_is_ok(h);
        }
        if is_service {
            if let Some(cr) = reply.get_str(tags::COMMAND_RESULT) {
                return cr.trim() == "0";
            }
            if op_code == ops::TEST_LINK
                && reply
                    .get_str(tags::TERMINAL_ID)
                    .is_some_and(|s| !s.trim().is_empty())
            {
                return true;
            }
        }
        false
    }

    fn status_description(code: &str) -> &'static str {
        match code.trim() {
            "1" => "Одобрено",
            "16" => "Отказано",
            "17" => "Выполнено в OFFLINE",
            "34" => "Нет соединения с хостом банка",
            "53" => "Операция прервана",
            "0" => "Неопределённый статус",
            _ => "",
        }
    }

    /// Сумма в копейках для тега 0. Отрицательная, нулевая, `NaN`/бесконечная сумма — ошибка
    /// запроса (никаких `abs()`: Amount=-1500 не должен превращаться в списание 1500).
    fn format_kopecks(amount_rub: f64) -> Result<String> {
        if !amount_rub.is_finite() || amount_rub <= 0.0 {
            return Err(OpenKkmError::InvalidRequest(format!(
                "Некорректная сумма Amount: {amount_rub} (должна быть положительным числом)"
            )));
        }
        let kop = (amount_rub * 100.0).round();
        if kop < 1.0 || kop > 1e15 {
            return Err(OpenKkmError::InvalidRequest(format!(
                "Сумма Amount вне допустимого диапазона: {amount_rub}"
            )));
        }
        Ok((kop as u64).to_string())
    }

    /// Класс команды драйвера: по нему выбираются правила классификации ответа.
    fn command_class(command: &str) -> Option<CommandClass> {
        Some(match command {
            "PayByPaymentCard"
            | "ReturnPaymentByPaymentCard"
            | "CancelPaymentByPaymentCard"
            | "AuthorisationByPaymentCard"
            | "AuthConfirmationByPaymentCard"
            | "CancelAuthorisationByPaymentCard"
            | "EmergencyReversal" => CommandClass::Financial,
            "Settlement" => CommandClass::Settlement,
            "DeviceTest" => CommandClass::LinkTest,
            "TerminalReport" => CommandClass::Service,
            "TransactionDetails" => CommandClass::Information,
            "GetDataKKT" | "PrintSlipOnTerminal" => CommandClass::Local,
            _ => return None,
        })
    }

    /// Код операции SmartSale (тег 25), с которым команда отправляется на терминал; `None` —
    /// команда выполняется без терминала или не поддерживается. Ответ классифицируется по
    /// этому коду ([`Self::is_reply_approved`]): финансовые операции и сверка — по единой
    /// классификации исхода; тест связи, сервисные и информационные операции (63) — по
    /// правилам сервисной операции.
    fn command_op_code(command: &str) -> Option<&'static str> {
        Some(match command {
            "PayByPaymentCard" => ops::SALE,
            "ReturnPaymentByPaymentCard" => ops::RETURN,
            "CancelPaymentByPaymentCard" | "CancelAuthorisationByPaymentCard" => ops::CANCEL,
            "AuthorisationByPaymentCard" | "AuthConfirmationByPaymentCard" => ops::PRE_AUTH,
            "EmergencyReversal" => ops::EMERGENCY_REVERSAL,
            "Settlement" => ops::SETTLEMENT,
            "DeviceTest" => ops::TEST_LINK,
            "TerminalReport" | "TransactionDetails" => ops::SERVICE,
            _ => return None,
        })
    }

    /// Команды, создающие новое списание/зачисление; до сверки после неизвестного исхода
    /// они блокируются. Корректирующие операции (отмена, аварийная отмена) разрешены — ответ
    /// на них сверяется по другому коду операции, и прошлая продажа за них не примется.
    fn is_new_money_command(command: &str) -> bool {
        matches!(
            command,
            "PayByPaymentCard"
                | "ReturnPaymentByPaymentCard"
                | "AuthorisationByPaymentCard"
                | "AuthConfirmationByPaymentCard"
        )
    }

    fn is_financial_command(command: &str) -> bool {
        Self::command_class(command) == Some(CommandClass::Financial)
    }

    /// Требуется ли сверка перед новой финансовой операцией (последний исход неизвестен).
    pub fn reconcile_required(&self) -> Option<&str> {
        self.reconcile_required.as_deref()
    }

    /// Нет ответа терминала по SA-протоколу (тайм-аут, обрыв связи, нет ACK): перезагрузить
    /// терминал командой нельзя, поэтому к ошибке добавляется порядок действий кассира.
    fn is_sa_no_answer(err: &OpenKkmError) -> bool {
        match err {
            OpenKkmError::Timeout { .. } | OpenKkmError::Transport { .. } => true,
            OpenKkmError::Indeterminate(text) => {
                text.contains("ожидания ACK")
                    || text.contains("нет подтверждённого ответа")
                    || text.contains("истекло время ожидания подтверждения")
            }
            _ => false,
        }
    }

    async fn exchange(
        &mut self,
        msg: &SmartSaleMessage,
        cmd_timeout: Duration,
    ) -> Result<SmartSaleMessage> {
        let direct = matches!(self.backend, InpasBackend::DirectSa(_));
        match self.exchange_backend(msg, cmd_timeout).await {
            Err(e) if direct && Self::is_sa_no_answer(&e) => {
                use openkkm_core::acquiring_actions::{
                    actions, attach_actions, FailureClass, TerminalFamily,
                };
                Err(attach_actions(
                    e,
                    actions(TerminalFamily::SmartSaleDirect, FailureClass::NoLink),
                ))
            }
            other => other,
        }
    }

    async fn exchange_backend(
        &mut self,
        msg: &SmartSaleMessage,
        cmd_timeout: Duration,
    ) -> Result<SmartSaleMessage> {
        let req_op = msg.get_str(tags::OPERATION_CODE).unwrap_or_default();
        let is_financial = protocol::is_financial_op(&req_op);
        // Сверка итогов тоже: после отправки её исход неизвестен, повтор — только после проверки.
        let outcome_sensitive = protocol::is_outcome_sensitive_op(&req_op);

        match &mut self.backend {
            InpasBackend::DualConnectorHttp(client) => {
                let mut reply = client.exchange(msg, cmd_timeout).await?;
                if let Some(s) = reply.get_str(tags::RECEIPT_DATA_90) {
                    let clean = Self::sanitize_receipt_slip(&s);
                    if !clean.is_empty() {
                        reply.set_str(tags::RECEIPT_DATA_90, &clean);
                    }
                }
                return Ok(reply);
            }
            InpasBackend::DualConnectorDll(client) => {
                let mut reply = client.exchange(msg, cmd_timeout).await?;
                if let Some(s) = reply.get_str(tags::RECEIPT_DATA_90) {
                    let clean = Self::sanitize_receipt_slip(&s);
                    if !clean.is_empty() {
                        reply.set_str(tags::RECEIPT_DATA_90, &clean);
                    }
                }
                return Ok(reply);
            }
            InpasBackend::DirectSa(_) => {}
        }

        let InpasBackend::DirectSa(transport) = &mut self.backend else {
            return Err(OpenKkmError::Internal(
                "Неожиданное состояние транспорта INPAS".to_string(),
            ));
        };

        transport
            .ensure_connected(3)
            .await
            .map_err(Self::enrich_direct_transport_error)?;
        let io_timeout = Duration::from_secs(5);
        transport.purge_rx().await;
        // `purge_rx` мог обнаружить EOF (терминал закрыл TCP) и разорвать соединение:
        // переподключаемся до записи, иначе первая запись упадёт, хотя ни байта не ушло.
        transport
            .ensure_connected(3)
            .await
            .map_err(Self::enrich_direct_transport_error)?;

        let send_outcome = match protocol::send_frame(transport.as_mut(), msg, io_timeout).await {
            Ok(o) => o,
            Err(e) => {
                transport.disconnect().await;
                return Err(Self::enrich_direct_transport_error(e));
            }
        };

        let deadline = protocol::deadline_after(cmd_timeout);
        let mut accumulated_slip = String::new();
        let mut final_reply: Option<SmartSaleMessage> = None;
        let mut first_inter_diag: Option<String> = None;
        let mut last_inter_diag = String::new();
        let mut saw_initial_stx = send_outcome == protocol::SendOutcome::IncomingStx;
        // Поля результата с противоречивыми повторами в любом кадре ответа этой операции.
        let mut conflict = std::collections::BTreeSet::new();

        // Receive frames until the terminal sends the final response frame or deadline expires.
        // Link-level ACK (0x06) is sent by `receive_frame_ex`; we NEVER send unsolicited Op=63
        // frames back during intermediate display/slip frames (which causes ENQ/ACK collisions).
        for _step in 0..64 {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                if outcome_sensitive {
                    return Err(OpenKkmError::Indeterminate(
                        "INPAS: истекло время ожидания подтверждения, требуется сверка".into(),
                    ));
                }
                return Err(OpenKkmError::Timeout {
                    timeout_ms: cmd_timeout.as_millis() as u64,
                    context: format!(
                        "Тайм-аут ожидания финального ответа терминала INPAS (кадр1=[{}], посл=[{}])",
                        first_inter_diag.as_deref().unwrap_or("нет"),
                        last_inter_diag
                    ),
                });
            }

            let reply = match protocol::receive_frame_ex(
                transport.as_mut(),
                io_timeout,
                rem,
                saw_initial_stx,
            )
            .await
            {
                Ok(r) => {
                    saw_initial_stx = false;
                    r
                }
                Err(e) => {
                    if e.is_retryable_transport() {
                        transport.disconnect().await;
                    }
                    if outcome_sensitive {
                        return Err(OpenKkmError::Indeterminate(format!("INPAS: нет подтверждённого ответа, не повторяйте операцию до сверки ({e})")));
                    }
                    if let (
                        OpenKkmError::Timeout {
                            timeout_ms,
                            context,
                        },
                        Some(ref first),
                    ) = (&e, &first_inter_diag)
                    {
                        return Err(OpenKkmError::Timeout {
                            timeout_ms: *timeout_ms,
                            context: format!(
                                "{context} (промежуточные кадры: кадр1=[{first}], посл=[{last_inter_diag}])"
                            ),
                        });
                    }
                    return Err(e);
                }
            };

            let reply_op = reply.get_str(tags::OPERATION_CODE).unwrap_or_default();
            // Drop stale late replies from a previously timed-out operation (e.g. Op=26 arriving during Op=59)
            if !reply_op.is_empty()
                && !req_op.is_empty()
                && reply_op != req_op
                && reply_op != ops::SERVICE
            {
                tracing::warn!(
                    expected_op = %req_op,
                    got_op = %reply_op,
                    tags = %Self::format_diagnostic_tags(&reply),
                    "Ignoring stale INPAS frame from a previous operation"
                );
                continue;
            }

            // Противоречие поля результата в любом кадре ответа финансовой операции (не
            // только в финальном) делает исход неизвестным: кадр, где 39 сначала «1», а затем
            // пустое, не должен пропускаться как промежуточный ради следующего отказа.
            if outcome_sensitive && conflict.is_empty() {
                conflict.clone_from(&reply.conflicting);
            }

            if is_financial
                && reply_op != req_op
                && (reply.fields.contains_key(&tags::STATUS)
                    || reply.fields.contains_key(&tags::RESPONSE_CODE_HOST))
            {
                continue;
            }

            // Accumulate any receipt slip chunk (Tag 90)
            if let Some(s) = reply.get_str(tags::RECEIPT_DATA_90) {
                let clean = Self::sanitize_receipt_slip(&s);
                if !clean.is_empty() {
                    if !accumulated_slip.is_empty() {
                        accumulated_slip.push('\n');
                    }
                    accumulated_slip.push_str(&clean);
                }
            }

            let has_status = reply
                .get_str(tags::STATUS)
                .is_some_and(|s| !s.trim().is_empty());
            let has_host = reply
                .get_str(tags::RESPONSE_CODE_HOST)
                .is_some_and(|s| !s.trim().is_empty());
            let has_cmd_result = reply
                .get_str(tags::COMMAND_RESULT)
                .is_some_and(|s| !s.trim().is_empty());
            let has_totals = reply.fields.contains_key(&tags::DEBIT_AMOUNT)
                || reply.fields.contains_key(&tags::DEBIT_COUNT)
                || reply.fields.contains_key(&tags::CREDIT_AMOUNT);

            let is_final = if is_financial {
                reply_op == req_op && (has_status || has_host)
            } else if req_op == ops::SETTLEMENT {
                has_status
                    || has_host
                    || has_totals
                    || (has_cmd_result && reply_op == ops::SETTLEMENT)
            } else {
                // Non-financial service / link test (Op=26, Op=63)
                has_status
                    || has_host
                    || has_cmd_result
                    || (reply_op == req_op
                        && (reply.fields.contains_key(&tags::TERMINAL_ID)
                            || reply.fields.contains_key(&tags::DEVICE_SER_NUMBER)
                            || reply.fields.contains_key(&tags::RECEIPT_DATA_90)))
            };

            if is_final {
                if !conflict.is_empty() {
                    let list = conflict
                        .iter()
                        .map(u8::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(OpenKkmError::Indeterminate(format!(
                        "в ответе INPAS поле ({list}) встречалось несколько раз с \
                         разными значениями — исход операции неизвестен, сверьте операцию на \
                         терминале"
                    )));
                }
                protocol::validate_reply(msg, &reply)?;
                final_reply = Some(reply);
                break;
            }

            // Detect INPAS DualConnector Host-Proxy tunnel request over direct COM:
            // [25=63, 64=1, 65=16, 70=<bank_ip>;<bank_port>;] — terminal has no direct
            // Ethernet/Wi-Fi to the bank and expects DC Service to proxy TCP packets.
            if reply_op == ops::SERVICE && reply.get_str(tags::COMMAND_MODE).as_deref() == Some("1")
            {
                if let Some(raw_host) = reply.get_str(70).map(|s| s.trim().to_string()) {
                    let host_display = raw_host.trim_end_matches(';').replace(';', ":");
                    tracing::warn!(
                        bank_host = %host_display,
                        tags = %Self::format_diagnostic_tags(&reply),
                        "INPAS terminal requested PC Host-Proxy TCP tunnel over COM"
                    );
                    let text = format!(
                        "Терминал INPAS работает в режиме хост-прокси через ПК (запрашивает связь с банком {host_display} по USB-COM). Запустите службу INPAS DualConnector 2.0 (DC Service) и подключите терминал через http://127.0.0.1:9015, либо переведите терминал на прямой Ethernet."
                    );
                    if outcome_sensitive {
                        return Err(OpenKkmError::Indeterminate(format!(
                            "{text} Операция прервана после начала обмена с банком — исход неизвестен, требуется сверка."
                        )));
                    }
                    return Err(OpenKkmError::Protocol {
                        protocol: "INPAS-SA".to_string(),
                        message: text,
                    });
                }
            }

            // Intermediate frame (display prompt / waiting for card / slip chunk): log diagnostic tags
            let diag = Self::format_diagnostic_tags(&reply);
            if first_inter_diag.is_none() {
                first_inter_diag = Some(diag.clone());
            }
            last_inter_diag = diag.clone();
            tracing::info!(
                tags = %diag,
                "INPAS intermediate frame received (ACKed on link layer); waiting for final response"
            );
        }

        let mut reply = final_reply.ok_or_else(|| {
            let text = format!(
                "Терминал INPAS не вернул финальный статус (кадр1=[{}], посл=[{}])",
                first_inter_diag.as_deref().unwrap_or("пусто"),
                last_inter_diag
            );
            if outcome_sensitive {
                OpenKkmError::Indeterminate(format!(
                    "{text}; исход операции неизвестен, требуется сверка"
                ))
            } else {
                OpenKkmError::Protocol {
                    protocol: "INPAS-SA".to_string(),
                    message: text,
                }
            }
        })?;

        if outcome_sensitive {
            dualconnector::require_explicit_outcome(msg, &reply)?;
        }

        if !accumulated_slip.is_empty() && reply.get_str(tags::RECEIPT_DATA_90).is_none() {
            reply.set_str(tags::RECEIPT_DATA_90, &accumulated_slip);
        }

        // For approved financial ops without a slip in Tag 90, request slip (Op 63 Mode2=16) without purge_rx
        let approved = Self::is_reply_approved(&req_op, &reply);
        if is_financial && approved && reply.get_str(tags::RECEIPT_DATA_90).is_none() {
            let mut slip_req = self.base_message(ops::SERVICE);
            slip_req.set_str(tags::COMMAND_MODE_2, "16");
            if let InpasBackend::DirectSa(transport) = &mut self.backend {
                if let Ok(outcome) =
                    protocol::send_frame(transport.as_mut(), &slip_req, io_timeout).await
                {
                    if let Ok(slip_reply) = protocol::receive_frame_ex(
                        transport.as_mut(),
                        io_timeout,
                        Duration::from_secs(5),
                        outcome == protocol::SendOutcome::IncomingStx,
                    )
                    .await
                    {
                        if let Some(s) = slip_reply.get_str(tags::RECEIPT_DATA_90) {
                            let clean = Self::sanitize_receipt_slip(&s);
                            if !clean.is_empty() {
                                reply.set_str(tags::RECEIPT_DATA_90, &clean);
                            }
                        }
                    }
                }
            }
        }

        Ok(reply)
    }

    fn map_response(&self, request: &CommandRequest, reply: &SmartSaleMessage) -> CommandResponse {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        // Ответ классифицируется по коду операции, с которым команда отправлена на
        // терминал; неизвестная команда — по самым строгим правилам (финансовая операция).
        let req_op = Self::command_op_code(&request.command).unwrap_or(ops::SALE);
        let status_code = reply.get_str(tags::STATUS).unwrap_or_default();
        let host_code = reply.get_str(tags::RESPONSE_CODE_HOST).unwrap_or_default();
        let text_resp = Self::redact(&reply.get_str(tags::TEXT_RESPONSE).unwrap_or_default());

        let approved = Self::is_reply_approved(req_op, reply);

        let rrn = reply.get_str(tags::REFERENCE_NUMBER).unwrap_or_default();
        let auth = reply.get_str(tags::AUTHORIZATION_CODE).unwrap_or_default();
        let raw_pan = reply.get_str(tags::PAN).unwrap_or_default();
        let digits: String = raw_pan.chars().filter(char::is_ascii_digit).collect();
        let pan = if digits.is_empty() {
            String::new()
        } else {
            format!("****{}", &digits[digits.len().saturating_sub(4)..])
        };
        let trx_id = reply.get_str(tags::TERMINAL_TRX_ID).unwrap_or_default();
        let tid = reply
            .get_str(tags::TERMINAL_ID)
            .unwrap_or_else(|| self.settings.terminal_id.clone());
        let slip = reply
            .get_str(tags::RECEIPT_DATA_90)
            .map(|s| Self::sanitize_receipt_slip(&s))
            .unwrap_or_default();
        let receipt_num = reply
            .get_str(tags::SLIP_NUMBER_108)
            .unwrap_or_else(|| request.receipt_number.clone().unwrap_or_default());
        let trans_date = reply
            .get_str(tags::DATE_TIME_HOST)
            .or_else(|| reply.get_str(tags::TERMINAL_DATE_TIME))
            .unwrap_or_else(|| Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string());

        // Исключаем повтор PAN в других ответных полях, сохраняя обычные RRN и даты.
        let safe_field = |v: String| {
            if digits.len() >= 12
                && v.chars()
                    .filter(char::is_ascii_digit)
                    .collect::<String>()
                    .contains(&digits)
            {
                String::new()
            } else {
                v
            }
        };
        let rrn = safe_field(rrn);
        let auth = safe_field(auth);
        let trx_id = safe_field(trx_id);
        let receipt_num = safe_field(receipt_num);
        let tid = safe_field(tid);
        let trans_date = safe_field(trans_date);
        let mut uid_parts = Vec::with_capacity(4);
        if !receipt_num.is_empty() {
            uid_parts.push(format!("RN:{receipt_num}"));
        }
        if !rrn.is_empty() {
            uid_parts.push(format!("RRN:{rrn}"));
        }
        if !auth.is_empty() {
            uid_parts.push(format!("AC:{auth}"));
        }
        if !trx_id.is_empty() {
            uid_parts.push(format!("TRX:{trx_id}"));
        }
        let universal_id = if !uid_parts.is_empty() {
            Some(uid_parts.join(";"))
        } else {
            None
        };

        let mut resp = if approved {
            CommandResponse::ok(&request.command, id_cmd, num)
        } else {
            let diag = Self::format_diagnostic_tags(reply);
            let status_desc = Self::status_description(&status_code);
            let host_hint = if status_code.trim() == "34"
                && matches!(self.backend, InpasBackend::DirectSa(_))
            {
                " — связь ПК↔терминал работает, но у терминала нет выхода к хосту банка (проверьте Ethernet-кабель терминала или установите INPAS DualConnector 2.0 с DC Service на http://127.0.0.1:9015)"
            } else {
                ""
            };
            let err_text = if !text_resp.is_empty() {
                format!(
                    "INPAS отказ (код {host_code}/{status_code}): {text_resp} [{diag}]{host_hint}"
                )
            } else if !status_desc.is_empty() {
                format!(
                    "Ошибка проведения транзакции: {status_code} - {status_desc} (host={host_code}) [{diag}]{host_hint}"
                )
            } else {
                format!(
                    "INPAS операция отклонена (status={status_code}, host={host_code}) [{diag}]{host_hint}"
                )
            };
            CommandResponse::error(
                &request.command,
                id_cmd,
                num,
                ExecuteStatus::Error,
                Self::redact(&err_text),
            )
        };

        resp.universal_id = universal_id;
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
            if uid.contains(':') {
                // Canonical KEY:VALUE format: "CN:...;RN:...;RRN:...;AC:..."
                for chunk in uid.split(';') {
                    if let Some((k, v)) = chunk.split_once(':') {
                        let val = v.trim();
                        if val.is_empty() {
                            continue;
                        }
                        match k.trim().to_ascii_uppercase().as_str() {
                            "RRN" => msg.set_str(tags::REFERENCE_NUMBER, val),
                            "AC" => msg.set_str(tags::AUTHORIZATION_CODE, val),
                            "RN" => msg.set_str(tags::SLIP_NUMBER_108, val),
                            "TRX" => msg.set_str(tags::TERMINAL_TRX_ID, val),
                            _ => {}
                        }
                    }
                }
            } else {
                // Legacy positional format: "RRN;AUTH;TRX"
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
        match &mut self.backend {
            InpasBackend::DirectSa(transport) => transport
                .ensure_connected(3)
                .await
                .map_err(Self::enrich_direct_transport_error),
            InpasBackend::DualConnectorHttp(client) => client.check_reachable().await,
            InpasBackend::DualConnectorDll(client) => {
                self.dll_verified = false;
                let tid = client
                    .probe_terminal(Duration::from_millis(
                        self.settings.command_timeout_ms.clamp(5000, 45000),
                    ))
                    .await?;
                let expected = self.settings.terminal_id.trim();
                if !expected.is_empty() && expected != "00000001" && expected != tid {
                    return Err(OpenKkmError::DeviceNotFound(
                        "Другой TerminalID INPAS".into(),
                    ));
                }
                self.settings.terminal_id = tid;
                self.dll_verified = true;
                Ok(())
            }
        }
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let direct = matches!(self.backend, InpasBackend::DirectSa(_));
        if direct && Self::is_new_money_command(&request.command) {
            if let Some(reason) = &self.reconcile_required {
                return Err(OpenKkmError::AcquiringDevice {
                    code: "RECONCILE".to_string(),
                    message: format!(
                        "Исход предыдущей финансовой операции на терминале INPAS неизвестен ({reason}). Новая операция не начата: выполните сверку итогов (Settlement) или отчёт терминала (TerminalReport), проверьте прошлую операцию и при необходимости отмените её."
                    ),
                });
            }
        }
        let res = self.execute_inner(request).await;
        if direct {
            match &res {
                Err(OpenKkmError::Indeterminate(msg))
                    if Self::is_financial_command(&request.command) =>
                {
                    tracing::warn!(
                        command = %request.command,
                        "INPAS: неизвестный исход финансовой операции — до сверки новые операции блокируются"
                    );
                    self.reconcile_required = Some(Self::redact(msg));
                }
                Ok(resp)
                    if resp.status == ExecuteStatus::Ok
                        && matches!(request.command.as_str(), "Settlement" | "TerminalReport") =>
                {
                    self.reconcile_required = None;
                }
                _ => {}
            }
        }
        res
    }

    fn list_item(&self, active: bool) -> UnitListItem {
        let (ip, port) = match &self.config.transport {
            openkkm_core::TransportConfig::Tcp { host, port, .. } => {
                (host.clone(), port.to_string())
            }
            openkkm_core::TransportConfig::Serial {
                port, baud_rate, ..
            } => (String::new(), format!("{port}@{baud_rate}")),
            openkkm_core::TransportConfig::UsbAuto => (String::new(), "USB (auto)".to_string()),
            openkkm_core::TransportConfig::Http { url, .. } => {
                (url.clone(), "DualConnector-HTTP".to_string())
            }
            openkkm_core::TransportConfig::DualConnectorDll { dll_path, .. } => (
                dll_path
                    .clone()
                    .unwrap_or_else(|| "DualConnector.dll".to_string()),
                "DualConnector-DLL".to_string(),
            ),
            openkkm_core::TransportConfig::Virtual => (String::new(), "virtual".to_string()),
        };
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: match &self.backend {
                InpasBackend::DirectSa(_) => "INPAS-SA-2.2".to_string(),
                InpasBackend::DualConnectorHttp(_) => "INPAS-DC-2.0-HTTP".to_string(),
                InpasBackend::DualConnectorDll(_) => "INPAS-DC-DLL".to_string(),
            },
            ip,
            port,
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            kkt_number: self.settings.terminal_id.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            ..Default::default()
        }
    }

    fn effective_command_timeout(&self, req: &CommandRequest) -> Option<Duration> {
        let kind = match self.backend {
            InpasBackend::DirectSa(_) => BackendKind::DirectSa,
            InpasBackend::DualConnectorHttp(_) => BackendKind::Http,
            InpasBackend::DualConnectorDll(_) => BackendKind::Dll,
        };
        effective_timeout_for(
            kind,
            self.settings.command_timeout_ms,
            !self.dll_verified,
            req,
        )
    }

    async fn reset_connection(&mut self) {
        self.dll_verified = false;
        if let InpasBackend::DirectSa(transport) = &mut self.backend {
            transport.disconnect().await;
        }
    }
}

impl InpasDriver {
    async fn execute_inner(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        if matches!(self.backend, InpasBackend::DualConnectorDll(_)) && !self.dll_verified {
            self.init().await?;
        }
        let cmd_timeout = command_timeout(self.settings.command_timeout_ms, request);
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        match request.command.as_str() {
            "GetDataKKT" => {
                // Return terminal metadata locally without hitting the banking host on every status poll
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.terminal_id = Some(self.settings.terminal_id.clone());
                resp.print_slip_on_terminal = Some(self.settings.print_slip_on_terminal);
                Ok(resp)
            }
            "DeviceTest" => {
                // Standard INPAS SmartSale SA link test (OperationCode = 26).
                // Allow up to 45s because PAX S300 banking-host timeouts commonly take ~34–35s.
                let mut msg = SmartSaleMessage::new();
                msg.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
                let tid = self.settings.terminal_id.trim();
                if !tid.is_empty() && tid != "00000001" {
                    msg.set_str(tags::TERMINAL_ID, tid);
                }
                msg.set_str(tags::MODEL_NO, &self.settings.model_no);
                let reply = self
                    .exchange(&msg, cmd_timeout.min(Duration::from_secs(45)))
                    .await?;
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
                    OpenKkmError::InvalidRequest(
                        "Не указана сумма Amount для PayByPaymentCard".into(),
                    )
                })?;
                let mut msg = self.base_message(ops::SALE);
                msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount)?);
                if request.on_sbp == Some(true) {
                    // INPAS SmartSale SBP QR mode (tag 26 = "1" / SBP indicator)
                    msg.set_str(tags::COMMAND_MODE, "1");
                    msg.set_str(tags::COMMAND_MODE_2, "10");
                }
                if let Some(ref rn) = request.receipt_number {
                    msg.set_str(tags::SLIP_NUMBER_108, rn);
                }
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "ReturnPaymentByPaymentCard" => {
                let amount = request.amount.ok_or_else(|| {
                    OpenKkmError::InvalidRequest("Не указана сумма Amount для возврата".into())
                })?;
                let mut msg = self.base_message(ops::RETURN);
                msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount)?);
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "CancelPaymentByPaymentCard" => {
                let mut msg = self.base_message(ops::CANCEL);
                if let Some(amount) = request.amount {
                    msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount)?);
                }
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "AuthorisationByPaymentCard" => {
                let amount = request.amount.ok_or_else(|| {
                    OpenKkmError::InvalidRequest(
                        "Не указана сумма Amount для предавторизации".into(),
                    )
                })?;
                let mut msg = self.base_message(ops::PRE_AUTH);
                msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount)?);
                msg.set_str(tags::COMMAND_MODE, "1");
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "AuthConfirmationByPaymentCard" => {
                let amount = request.amount.ok_or_else(|| {
                    OpenKkmError::InvalidRequest("Не указана сумма Amount для подтверждения".into())
                })?;
                let mut msg = self.base_message(ops::PRE_AUTH);
                msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount)?);
                msg.set_str(tags::COMMAND_MODE, "2");
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "CancelAuthorisationByPaymentCard" => {
                let mut msg = self.base_message(ops::CANCEL);
                if let Some(amount) = request.amount {
                    msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount)?);
                }
                Self::apply_universal_id(&mut msg, request);
                let reply = self.exchange(&msg, cmd_timeout).await?;
                Ok(self.map_response(request, &reply))
            }
            "EmergencyReversal" => {
                let mut msg = self.base_message(ops::EMERGENCY_REVERSAL);
                if let Some(amount) = request.amount {
                    msg.set_str(tags::AMOUNT, &Self::format_kopecks(amount)?);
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
                let mode2 = if request.detailed.unwrap_or(false) {
                    "21"
                } else {
                    "20"
                };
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::config::{DeviceKind, TransportConfig};
    use openkkm_transport::mock::{MockAction, MockTransport};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn test_inpas_cfg(tid: &str) -> DeviceConfig {
        DeviceConfig {
            num_device: 2,
            id_device: "inpas-test".to_string(),
            name: "PAX S300".to_string(),
            kind: DeviceKind::InpasSmartSale,
            enabled: true,
            hardware_id: Some(format!("inpas:{tid}")),
            auto_managed: true,
            transport: TransportConfig::Virtual,
            atol: None,
            dreamkas: None,
            shtrih: None,
            inpas: Some(InpasDeviceSettings {
                terminal_id: tid.to_string(),
                ..Default::default()
            }),
            sberbank: None,
            scale: None,
            atol_online: None,
        }
    }

    /// Терминал по SA-протоколу принял кадр, но не ответил: в ошибке — порядок действий.
    #[tokio::test]
    async fn sa_no_answer_error_carries_cashier_steps() {
        let mock = MockTransport::with_responder("inpas-silent", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            vec![MockAction::Bytes(vec![protocol::ACK])]
        });
        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let mut msg = SmartSaleMessage::new();
        msg.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
        let err = drv
            .exchange(&msg, Duration::from_secs(5))
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.starts_with("Тайм-аут операции"), "{err}");
        assert!(
            err.contains("Что сделать: 1) проверьте питание и кабель терминала"),
            "{err}"
        );
        assert!(err.contains("COM-порт или IP-адрес"), "{err}");
        assert!(!err.contains("DC Control"), "{err}");
    }

    /// Timeout = u64::MAX не должен приводить к панике (переполнение Instant + Duration).
    #[tokio::test]
    async fn huge_timeout_does_not_panic() {
        let mock = MockTransport::with_responder("inpas-huge-timeout", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            let mut fin = SmartSaleMessage::new();
            fin.set_str(tags::OPERATION_CODE, ops::SETTLEMENT);
            fin.set_str(tags::TERMINAL_ID, "95039854");
            fin.set_str(tags::STATUS, "1");
            fin.set_str(tags::RESPONSE_CODE_HOST, "00");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&fin.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let res = drv
            .execute(&CommandRequest {
                command: "Settlement".to_string(),
                num_device: 2,
                timeout: Some(u64::MAX),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(&res, Ok(r) if r.status == ExecuteStatus::Ok),
            "{res:?}"
        );
        assert!(protocol::deadline_after(Duration::MAX) > tokio::time::Instant::now());
    }

    #[tokio::test]
    async fn handles_intermediate_display_and_slip_frames_before_final_approval() {
        let acks_seen = Arc::new(AtomicUsize::new(0));
        let acks_c = Arc::clone(&acks_seen);
        let frames_from_host = Arc::new(AtomicUsize::new(0));
        let frames_c = Arc::clone(&frames_from_host);

        let mock = MockTransport::with_responder("inpas-intermediate", move |written| {
            // Host sends link-level ACK (0x06) after each received frame; NEVER sends Op=63!
            if written.len() == 1 && written[0] == protocol::ACK {
                let n = acks_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // After host ACKs slip chunk 1, send slip chunk 2
                    let mut inter2 = SmartSaleMessage::new();
                    inter2.set_str(tags::OPERATION_CODE, ops::SERVICE);
                    inter2.set_str(tags::RECEIPT_DATA_90, "~0xDF^^ОДОБРЕНО~0xDD^^/~");
                    return vec![MockAction::Bytes(inter2.encode_frame().unwrap_or_default())];
                }
                if n == 1 {
                    // After host ACKs slip chunk 2, send final approval frame
                    let mut fin = SmartSaleMessage::new();
                    fin.set_str(tags::OPERATION_CODE, ops::SALE);
                    fin.set_str(tags::AMOUNT, "105000");
                    fin.set_str(tags::TERMINAL_ID, "95039854");
                    fin.set_str(tags::STATUS, "1");
                    fin.set_str(tags::RESPONSE_CODE_HOST, "00");
                    fin.set_str(tags::REFERENCE_NUMBER, "987654321012");
                    fin.set_str(tags::AUTHORIZATION_CODE, "A55555");
                    fin.set_str(tags::TERMINAL_TRX_ID, "77");
                    return vec![MockAction::Bytes(fin.encode_frame().unwrap_or_default())];
                }
                return vec![];
            }
            frames_c.fetch_add(1, Ordering::SeqCst);
            // Step 1: terminal ACKs SALE and sends intermediate slip chunk 1 WITHOUT tag 39 / 15
            let mut inter = SmartSaleMessage::new();
            inter.set_str(tags::OPERATION_CODE, ops::SERVICE);
            inter.set_str(tags::TERMINAL_ID, "95039854");
            inter.set_str(
                tags::RECEIPT_DATA_90,
                "~0xDF^^=== БАНКОВСКИЙ СЛИП ===~0xDD^^/~",
            );
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&inter.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });

        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let req = CommandRequest {
            command: "PayByPaymentCard".to_string(),
            num_device: 2,
            amount: Some(1050.0),
            id_command: Some("bp-test-1050".to_string()),
            ..Default::default()
        };

        let resp = drv
            .execute(&req)
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(
            frames_from_host.load(Ordering::SeqCst),
            1,
            "must NOT send unsolicited Op=63 frames"
        );
        assert_eq!(resp.rrn_code.as_deref(), Some("987654321012"));
        assert_eq!(resp.authorization_code.as_deref(), Some("A55555"));
        assert_eq!(
            resp.universal_id.as_deref(),
            Some("RRN:987654321012;AC:A55555;TRX:77")
        );
        let slip = resp.slip.as_deref().unwrap_or("");
        assert!(slip.contains("БАНКОВСКИЙ СЛИП"));
        assert!(slip.contains("ОДОБРЕНО"));
        assert!(
            !slip.contains("0xDF"),
            "must sanitize ~0xDF^^ markers from slip: {slip}"
        );
    }

    #[tokio::test]
    async fn handles_enq_instead_of_ack_without_resending_sale() {
        let sale_frames = Arc::new(AtomicUsize::new(0));
        let sale_c = Arc::clone(&sale_frames);
        let acks_seen = Arc::new(AtomicUsize::new(0));
        let acks_c = Arc::clone(&acks_seen);

        let mock = MockTransport::with_responder("inpas-enq", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                let n = acks_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Host replied ACK to terminal's ENQ -> terminal sends final approved frame
                    let mut fin = SmartSaleMessage::new();
                    fin.set_str(tags::OPERATION_CODE, ops::SALE);
                    fin.set_str(tags::AMOUNT, "25000");
                    fin.set_str(tags::TERMINAL_ID, "95039854");
                    fin.set_str(tags::STATUS, "1");
                    fin.set_str(tags::RESPONSE_CODE_HOST, "00");
                    fin.set_str(tags::REFERENCE_NUMBER, "111222333444");
                    fin.set_str(tags::AUTHORIZATION_CODE, "A12345");
                    fin.set_str(tags::RECEIPT_DATA_90, "APPROVED SLIP");
                    return vec![MockAction::Bytes(fin.encode_frame().unwrap_or_default())];
                }
                return vec![];
            }
            sale_c.fetch_add(1, Ordering::SeqCst);
            // Terminal replies ENQ (0x05) instead of ACK (0x06) to SALE!
            vec![MockAction::Bytes(vec![protocol::ENQ])]
        });

        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let resp = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(250.0),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));

        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(
            sale_frames.load(Ordering::SeqCst),
            1,
            "SALE must NEVER be retransmitted when terminal sends ENQ (0x05)"
        );
        assert_eq!(resp.rrn_code.as_deref(), Some("111222333444"));
    }

    #[tokio::test]
    async fn handles_immediate_stx_without_ack_and_nak_single_retry() {
        // Case A: terminal starts response frame with STX immediately without leading ACK
        let mock_stx = MockTransport::with_responder("inpas-stx", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            let mut fin = SmartSaleMessage::new();
            fin.set_str(tags::OPERATION_CODE, ops::SALE);
            fin.set_str(tags::AMOUNT, "10000");
            fin.set_str(tags::TERMINAL_ID, "95039854");
            fin.set_str(tags::STATUS, "17"); // Approved OFFLINE
            fin.set_str(tags::REFERENCE_NUMBER, "555666777888");
            fin.set_str(tags::RECEIPT_DATA_90, "OFFLINE OK");
            vec![MockAction::Bytes(fin.encode_frame().unwrap_or_default())]
        });
        let mut drv_stx = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock_stx));
        let r_stx = drv_stx
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(100.0),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(
            r_stx.status,
            ExecuteStatus::Ok,
            "Status=17 (OFFLINE) must be approved"
        );

        // Case B: terminal replies NAK once, then ACK + final frame
        let attempts = Arc::new(AtomicUsize::new(0));
        let att_c = Arc::clone(&attempts);
        let mock_nak = MockTransport::with_responder("inpas-nak", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            let n = att_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return vec![MockAction::Bytes(vec![protocol::NAK])];
            }
            let mut fin = SmartSaleMessage::new();
            fin.set_str(tags::OPERATION_CODE, ops::SALE);
            fin.set_str(tags::AMOUNT, "10000");
            fin.set_str(tags::TERMINAL_ID, "95039854");
            fin.set_str(tags::STATUS, "1");
            fin.set_str(tags::RESPONSE_CODE_HOST, "00");
            fin.set_str(tags::RECEIPT_DATA_90, "OK AFTER NAK");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&fin.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        let mut drv_nak = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock_nak));
        let r_nak = drv_nak
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(100.0),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(r_nak.status, ExecuteStatus::Ok);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "must perform exactly one retry on NAK"
        );
    }

    #[tokio::test]
    async fn never_fabricates_approval_on_timeout_after_intermediate_slip() {
        let mock = MockTransport::with_responder("inpas-slip-timeout", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                // Terminal goes silent after intermediate slip!
                return vec![];
            }
            let mut inter = SmartSaleMessage::new();
            inter.set_str(tags::OPERATION_CODE, ops::SERVICE);
            inter.set_str(tags::RECEIPT_DATA_90, "ОТКАЗАНО НЕДОСТАТОЧНО СРЕДСТВ");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&inter.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });

        let mut cfg = test_inpas_cfg("95039854");
        if let Some(ref mut s) = cfg.inpas {
            s.command_timeout_ms = 500;
        }
        let mut drv = InpasDriver::new(cfg, Box::new(mock));
        let res = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(300.0),
                ..Default::default()
            })
            .await;
        assert!(
            res.is_err(),
            "timeout after intermediate slip must NEVER fabricate approval!"
        );
    }

    #[tokio::test]
    async fn evaluates_conflicting_status_aborted_and_device_test_without_tag39() {
        // 1. Conflicting Tag 39=1 + Tag 15=51 MUST be declined!
        let mut conflict = SmartSaleMessage::new();
        conflict.set_str(tags::STATUS, "1");
        conflict.set_str(tags::RESPONSE_CODE_HOST, "51");
        assert!(!InpasDriver::is_reply_approved(ops::SALE, &conflict));

        // 2. Tag 39=53 (aborted) even with Tag 15=00 MUST be declined!
        let mut aborted = SmartSaleMessage::new();
        aborted.set_str(tags::STATUS, "53");
        aborted.set_str(tags::RESPONSE_CODE_HOST, "00");
        assert!(!InpasDriver::is_reply_approved(ops::SALE, &aborted));

        // 3. DeviceTest (Op=26) returning Tag 67=0 + Tag 27=95039854 WITHOUT Tag 39/15 succeeds!
        let mock = MockTransport::with_responder("inpas-devtest", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            let mut reply = SmartSaleMessage::new();
            reply.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
            reply.set_str(tags::TERMINAL_ID, "95039854");
            reply.set_str(tags::COMMAND_RESULT, "0");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&reply.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let r = drv
            .execute(&CommandRequest {
                command: "DeviceTest".to_string(),
                num_device: 2,
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(r.status, ExecuteStatus::Ok);
        assert_eq!(r.terminal_id.as_deref(), Some("95039854"));
    }

    #[test]
    fn pax_sbp_cancellation_returns_terminal_error() -> Result<()> {
        let driver = InpasDriver::new(
            test_inpas_cfg("123"),
            Box::new(MockTransport::new("отмена СБП")),
        );
        let request = CommandRequest {
            command: "PayByPaymentCard".into(),
            ..Default::default()
        };
        let mut req = SmartSaleMessage::new();
        req.set_str(tags::OPERATION_CODE, ops::SALE);
        let mut reply = req.clone();
        reply.set_str(tags::STATUS, "0");
        reply.set_str(tags::RESPONSE_CODE_HOST, "ER3");
        reply.set_str(tags::TEXT_RESPONSE, "ПРЕРВАНА ПОЛЬЗОВАТЕЛЕМ");
        let out = dualconnector_dll::DualConnectorDllClient::parse_exchange_reply_for_test(
            &req, 0, &reply,
        )?;
        let resp = driver.map_response(&request, &out);
        assert_eq!(resp.status, ExecuteStatus::Error);
        assert!(!resp.is_indeterminate());
        assert!(resp
            .error
            .starts_with("INPAS отказ (код ER3/0): ПРЕРВАНА ПОЛЬЗОВАТЕЛЕМ"));
        Ok(())
    }

    #[test]
    fn offline_settlement_returns_clean_slip() {
        let driver = InpasDriver::new(
            test_inpas_cfg("123"),
            Box::new(MockTransport::new("сверка")),
        );
        let request = CommandRequest {
            command: "Settlement".into(),
            ..Default::default()
        };
        let mut reply = SmartSaleMessage::new();
        reply.set_str(tags::OPERATION_CODE, ops::SETTLEMENT);
        reply.set_str(tags::STATUS, "1");
        reply.set_str(tags::RESPONSE_CODE_HOST, "ER3");
        reply.set_str(
            tags::RECEIPT_DATA_90,
            "~0xDF^^ВЫПОЛНЕНА УСПЕШНО В OFFLINE~0xDD^^\r\nСВЕРКА ИТОГОВ ЗАКОНЧЕНА",
        );
        let resp = driver.map_response(&request, &reply);
        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(resp.print_slip_on_terminal, Some(false));
        assert_eq!(
            resp.slip.as_deref(),
            Some("ВЫПОЛНЕНА УСПЕШНО В OFFLINE\nСВЕРКА ИТОГОВ ЗАКОНЧЕНА")
        );
    }

    #[test]
    fn approval_redacts_pan_in_slip_message_and_persisted_identifiers() -> Result<()> {
        let driver = InpasDriver::new(
            test_inpas_cfg("123"),
            Box::new(MockTransport::new("redact")),
        );
        let mut reply = SmartSaleMessage::new();
        reply.set_str(tags::STATUS, "1");
        for t in [
            tags::PAN,
            tags::SLIP_NUMBER_108,
            tags::TEXT_RESPONSE,
            tags::RECEIPT_DATA_90,
        ] {
            reply.set_str(t, "4111111111111111");
        }
        reply.set_str(tags::REFERENCE_NUMBER, "123456789012");
        let result = driver.map_response(&CommandRequest::default(), &reply);
        assert_eq!(result.card_number.as_deref(), Some("****1111"));
        assert_eq!(result.universal_id.as_deref(), Some("RRN:123456789012"));
        assert!(!serde_json::to_string(&result)
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?
            .contains("4111111111111111"));
        Ok(())
    }

    #[tokio::test]
    async fn decline_includes_diagnostic_tags_and_never_leaks_pan() {
        let mock = MockTransport::with_responder("inpas-decline", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            let mut reply = SmartSaleMessage::new();
            reply.set_str(tags::OPERATION_CODE, ops::SALE);
            reply.set_str(tags::AMOUNT, "15000");
            reply.set_str(tags::STATUS, "16");
            reply.set_str(tags::RESPONSE_CODE_HOST, "51");
            reply.set_str(tags::TEXT_RESPONSE, "НЕДОСТАТОЧНО СРЕДСТВ");
            reply.set_str(tags::PAN, "4276111122223333");
            reply.set_str(tags::TERMINAL_ID, "95039854");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&reply.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        let mut drv = InpasDriver::new(test_inpas_cfg("00000001"), Box::new(mock));
        let resp = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(150.0),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Error);
        assert_eq!(resp.card_number.as_deref(), Some("****3333"));
        assert!(!serde_json::to_string(&resp)
            .unwrap_or_default()
            .contains("4276111122223333"));
        assert_eq!(
            InpasDriver::sanitize_receipt_slip("RRN ССЫЛКА: 636384025553"),
            "RRN ССЫЛКА: 636384025553"
        );
        assert_eq!(
            InpasDriver::sanitize_receipt_slip("PAN 4276-1111 2222 3333"),
            "PAN ****3333"
        );
        assert!(resp.error.contains("51"));
        assert!(resp.error.contains("НЕДОСТАТОЧНО СРЕДСТВ"));
        assert!(resp.error.contains("39=16"));
        assert!(
            !resp.error.contains("4276111122223333"),
            "PAN must never leak into error text"
        );
    }

    #[tokio::test]
    async fn sends_expected_sa_tags_for_device_test_sbp_return_and_settlement() {
        use std::sync::Mutex as StdMutex;
        let captured: Arc<StdMutex<Vec<SmartSaleMessage>>> = Arc::new(StdMutex::new(Vec::new()));
        let cap_c = Arc::clone(&captured);

        let mock = MockTransport::with_responder("inpas-ops", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            let mut reply = SmartSaleMessage::new();
            if written.len() >= 5 && written[0] == protocol::STX {
                let len = usize::from(u16::from_le_bytes([written[1], written[2]]));
                if written.len() >= 3 + len {
                    if let Ok(parsed) = SmartSaleMessage::decode_tlv(&written[3..3 + len]) {
                        reply.set_str(
                            tags::OPERATION_CODE,
                            &parsed.get_str(tags::OPERATION_CODE).unwrap_or_default(),
                        );
                        if let Some(amount) = parsed.get_str(tags::AMOUNT) {
                            reply.set_str(tags::AMOUNT, &amount);
                        }
                        if let Ok(mut g) = cap_c.lock() {
                            g.push(parsed);
                        }
                    }
                }
            }
            reply.set_str(tags::STATUS, "1");
            reply.set_str(tags::RESPONSE_CODE_HOST, "00");
            reply.set_str(tags::TERMINAL_ID, "95039854");
            reply.set_str(tags::RECEIPT_DATA_90, "OK SLIP");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&reply.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });

        let mut drv = InpasDriver::new(test_inpas_cfg("00000001"), Box::new(mock));

        // 1. DeviceTest -> Op 26, no currency tag, no placeholder TID
        let r1 = drv
            .execute(&CommandRequest {
                command: "DeviceTest".to_string(),
                num_device: 2,
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(r1.status, ExecuteStatus::Ok);

        // 2. SBP payment -> Op 1, Mode=1, Mode2=10, Amount in kopecks
        let r2 = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(123.45),
                on_sbp: Some(true),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(r2.status, ExecuteStatus::Ok);

        // 3. Return with canonical UniversalID ("CN:...;RN:...;RRN:...;AC:...;TRX:...") -> Op 29
        let r3 = drv
            .execute(&CommandRequest {
                command: "ReturnPaymentByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(50.0),
                universal_id: Some(
                    "CN:4276****1234;RN:26;RRN:111222333444;AC:A77777;TRX:99".to_string(),
                ),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(r3.status, ExecuteStatus::Ok);

        // 4. Settlement -> Op 59
        let r4 = drv
            .execute(&CommandRequest {
                command: "Settlement".to_string(),
                num_device: 2,
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(r4.status, ExecuteStatus::Ok);

        let msgs = captured.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].get_str(tags::OPERATION_CODE).as_deref(), Some("26"));
        assert!(msgs[0].get_str(tags::CURRENCY_CODE).is_none());
        assert!(msgs[0].get_str(tags::TERMINAL_ID).is_none());

        assert_eq!(msgs[1].get_str(tags::OPERATION_CODE).as_deref(), Some("1"));
        assert_eq!(msgs[1].get_str(tags::AMOUNT).as_deref(), Some("12345"));
        assert_eq!(msgs[1].get_str(tags::COMMAND_MODE).as_deref(), Some("1"));
        assert_eq!(msgs[1].get_str(tags::COMMAND_MODE_2).as_deref(), Some("10"));
        assert!(msgs[1].get_str(tags::TERMINAL_DATE_TIME).is_some());

        assert_eq!(msgs[2].get_str(tags::OPERATION_CODE).as_deref(), Some("29"));
        assert_eq!(
            msgs[2].get_str(tags::REFERENCE_NUMBER).as_deref(),
            Some("111222333444")
        );
        assert_eq!(
            msgs[2].get_str(tags::AUTHORIZATION_CODE).as_deref(),
            Some("A77777")
        );
        assert_eq!(
            msgs[2].get_str(tags::TERMINAL_TRX_ID).as_deref(),
            Some("99")
        );

        assert_eq!(msgs[3].get_str(tags::OPERATION_CODE).as_deref(), Some("59"));
    }

    #[tokio::test]
    async fn ignores_stale_reply_from_previous_operation_and_waits_for_matching_op() {
        let mut mock = MockTransport::with_responder("inpas-stale-op", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            // Send a stale late Op=26 (DeviceTest) frame followed by the real Op=59 (Settlement) frame
            let mut stale = SmartSaleMessage::new();
            stale.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
            stale.set_str(tags::STATUS, "34");
            stale.set_str(tags::TEXT_RESPONSE, "НЕТ ОТВЕТА ОТ ХОСТА");

            let mut real = SmartSaleMessage::new();
            real.set_str(tags::OPERATION_CODE, ops::SETTLEMENT);
            real.set_str(tags::TERMINAL_ID, "95039854");
            real.set_str(tags::STATUS, "1");
            real.set_str(tags::RESPONSE_CODE_HOST, "00");
            real.set_str(tags::TEXT_RESPONSE, "СВЕРКА ВЫПОЛНЕНА");
            real.set_str(tags::DEBIT_COUNT, "3");

            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&stale.encode_frame().unwrap_or_default());
            bytes.extend_from_slice(&real.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        let _ = mock.connect().await;

        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let resp = drv
            .execute(&CommandRequest {
                command: "Settlement".to_string(),
                num_device: 2,
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(resp.message, "СВЕРКА ВЫПОЛНЕНА");
    }

    #[tokio::test]
    async fn dualconnector_http_proxy_executes_sale_and_sanitizes_cp1251_slip() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| unreachable!("{e}"));

        let server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]).into_owned();
                assert!(
                    req_str.contains("<field id=\"00\">25000</field>"),
                    "req: {req_str}"
                );
                assert!(
                    req_str.contains("<field id=\"25\">1</field>"),
                    "req: {req_str}"
                );

                let body_utf8 = "<?xml version=\"1.0\" encoding=\"windows-1251\"?>\
<response>\
<field id=\"00\">25000</field>\
<field id=\"10\">4276****5678</field>\
<field id=\"13\">B98765</field>\
<field id=\"14\">999888777666</field>\
<field id=\"15\">00</field>\
<field id=\"19\">ОДОБРЕНО</field>\
<field id=\"25\">1</field>\
<field id=\"27\">95039854</field>\
<field id=\"39\">1</field>\
<field id=\"90\">~0xDF^^СЛИП ЧЕРЕЗ DUALCONNECTOR~0xDD^^/~\nОДОБРЕНО</field>\
</response>";
                let (body_cp1251, _, _) = encoding_rs::WINDOWS_1251.encode(body_utf8);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/xml;charset=windows-1251\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body_cp1251.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&body_cp1251).await;
            }
        });

        let url = format!("http://{addr}");
        let mut cfg = test_inpas_cfg("95039854");
        cfg.transport = TransportConfig::Http {
            url: url.clone(),
            timeout_ms: 15_000,
        };
        let mut drv =
            InpasDriver::new_dualconnector_http(cfg, url).unwrap_or_else(|e| unreachable!("{e}"));
        let resp = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(250.0),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));

        let _ = server.await;
        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(resp.rrn_code.as_deref(), Some("999888777666"));
        assert_eq!(resp.authorization_code.as_deref(), Some("B98765"));
        assert_eq!(
            resp.slip.as_deref(),
            Some("СЛИП ЧЕРЕЗ DUALCONNECTOR\nОДОБРЕНО")
        );
        assert_eq!(
            resp.universal_id.as_deref(),
            Some("RRN:999888777666;AC:B98765")
        );
    }

    async fn dc_http_server(body: &'static str, connections: usize) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| unreachable!("{e}"));
        tokio::spawn(async move {
            for _ in 0..connections {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = vec![0u8; 8192];
                    let _ = sock.read(&mut buf).await;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/xml;charset=windows-1251\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                }
            }
        });
        format!("http://{addr}")
    }

    fn dc_driver(url: String) -> InpasDriver {
        let mut cfg = test_inpas_cfg("95039854");
        cfg.transport = TransportConfig::Http {
            url: url.clone(),
            timeout_ms: 15_000,
        };
        InpasDriver::new_dualconnector_http(cfg, url).unwrap_or_else(|e| unreachable!("{e}"))
    }

    #[tokio::test]
    async fn dualconnector_timeout_system_and_connect_errors_are_indeterminate_for_sale() {
        for body in [
            "<response><errorcode>1</errorcode></response>",
            "<response><errorcode>3</errorcode></response>",
            "<response><errorcode>13</errorcode></response>",
            "<response><garbage/></response>",
        ] {
            let mut drv = dc_driver(dc_http_server(body, 1).await);
            let res = drv
                .execute(&CommandRequest {
                    command: "PayByPaymentCard".to_string(),
                    num_device: 2,
                    amount: Some(10.0),
                    ..Default::default()
                })
                .await;
            assert!(
                matches!(res, Err(OpenKkmError::Indeterminate(_))),
                "{body}: {res:?}"
            );
        }
    }

    /// Ответ с верными кодом операции, TID и суммой, но без статуса (39) и кода хоста (15)
    /// — не отказ, а неизвестный исход: банк мог провести операцию.
    #[tokio::test]
    async fn dualconnector_reply_without_status_and_host_code_is_indeterminate() {
        for (command, body) in [
            (
                "PayByPaymentCard",
                "<response><field id=\"00\">1000</field><field id=\"25\">1</field><field id=\"27\">95039854</field></response>",
            ),
            (
                "PayByPaymentCard",
                "<response><field id=\"00\">1000</field><field id=\"15\"> </field><field id=\"25\">1</field><field id=\"27\">95039854</field><field id=\"39\"></field></response>",
            ),
            (
                "ReturnPaymentByPaymentCard",
                "<response><field id=\"00\">1000</field><field id=\"25\">29</field><field id=\"27\">95039854</field></response>",
            ),
        ] {
            let mut drv = dc_driver(dc_http_server(body, 1).await);
            let res = drv
                .execute(&CommandRequest {
                    command: command.to_string(),
                    num_device: 2,
                    amount: Some(10.0),
                    ..Default::default()
                })
                .await;
            assert!(
                matches!(res, Err(OpenKkmError::Indeterminate(_))),
                "{body}: {res:?}"
            );
        }
        // Явный отказ со статусом по-прежнему окончательный.
        let mut drv = dc_driver(
            dc_http_server(
                "<response><field id=\"00\">1000</field><field id=\"15\">05</field><field id=\"25\">1</field><field id=\"27\">95039854</field><field id=\"39\">16</field></response>",
                1,
            )
            .await,
        );
        let res = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(10.0),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(&res, Ok(r) if r.status == ExecuteStatus::Error),
            "{res:?}"
        );
    }

    /// Противоречие статуса (39) и кода хоста (15) в ответе на оплату — не отказ и не
    /// одобрение, а неизвестный исход: и через DualConnector HTTP, и через SA-протокол.
    #[tokio::test]
    async fn conflicting_status_and_host_code_are_indeterminate() {
        for (status, host) in [("1", "51"), ("16", "00"), ("0", "51"), ("17", "05")] {
            let body: &'static str = Box::leak(
                format!(
                    "<response><field id=\"00\">1000</field><field id=\"15\">{host}</field><field id=\"25\">1</field><field id=\"27\">95039854</field><field id=\"39\">{status}</field></response>"
                )
                .into_boxed_str(),
            );
            let mut drv = dc_driver(dc_http_server(body, 1).await);
            let res = drv
                .execute(&CommandRequest {
                    command: "PayByPaymentCard".to_string(),
                    num_device: 2,
                    amount: Some(10.0),
                    ..Default::default()
                })
                .await;
            assert!(
                matches!(&res, Err(OpenKkmError::Indeterminate(m)) if m.contains(&format!("39={status}")) && m.contains(&format!("15={host}"))),
                "HTTP {status}/{host}: {res:?}"
            );

            let (st, hc) = (status.to_string(), host.to_string());
            let mock = MockTransport::with_responder("inpas-conflict", move |written| {
                if written.len() == 1 && written[0] == protocol::ACK {
                    return vec![];
                }
                let mut reply = SmartSaleMessage::new();
                reply.set_str(tags::OPERATION_CODE, ops::SALE);
                reply.set_str(tags::AMOUNT, "1000");
                reply.set_str(tags::STATUS, &st);
                reply.set_str(tags::RESPONSE_CODE_HOST, &hc);
                reply.set_str(tags::TERMINAL_ID, "95039854");
                reply.set_str(tags::RECEIPT_DATA_90, "СЛИП");
                let mut bytes = vec![protocol::ACK];
                bytes.extend_from_slice(&reply.encode_frame().unwrap_or_default());
                vec![MockAction::Bytes(bytes)]
            });
            let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
            let res = drv
                .execute(&CommandRequest {
                    command: "PayByPaymentCard".to_string(),
                    num_device: 2,
                    amount: Some(10.0),
                    ..Default::default()
                })
                .await;
            assert!(
                matches!(&res, Err(OpenKkmError::Indeterminate(_))),
                "SA {status}/{host}: {res:?}"
            );
        }
        // Согласованные признаки по-прежнему дают определённый исход.
        for (status, host, ok) in [("1", "00", true), ("16", "51", false), ("53", "", false)] {
            let mut reply = SmartSaleMessage::new();
            reply.set_str(tags::STATUS, status);
            if !host.is_empty() {
                reply.set_str(tags::RESPONSE_CODE_HOST, host);
            }
            let expected = if ok {
                protocol::FinancialOutcome::Approved
            } else {
                protocol::FinancialOutcome::Declined
            };
            assert_eq!(protocol::classify_financial_reply(&reply), expected);
        }
    }

    /// Ревью: в прямом SA-протоколе противоречие поля результата в промежуточном кадре
    /// (39=1, затем пустое 39, без 15) не должно пропускаться — следующий кадр с отказом
    /// не делает исход определённым: итог финансовой операции неизвестен.
    #[tokio::test]
    async fn conflict_in_intermediate_frame_makes_outcome_indeterminate() {
        let tlv = |tag: u8, v: &str| {
            let mut out = vec![tag, v.len() as u8, 0];
            out.extend_from_slice(v.as_bytes());
            out
        };
        let frame = |payload: Vec<u8>| {
            let mut f = vec![
                protocol::STX,
                payload.len() as u8,
                (payload.len() >> 8) as u8,
            ];
            f.extend_from_slice(&payload);
            let crc = protocol::crc16_inpas(&f);
            f.push((crc & 0xFF) as u8);
            f.push((crc >> 8) as u8);
            f
        };
        let mut intermediate = Vec::new();
        intermediate.extend(tlv(tags::OPERATION_CODE, ops::SALE));
        intermediate.extend(tlv(tags::STATUS, "1"));
        intermediate.extend(tlv(tags::STATUS, ""));
        let mut declined = SmartSaleMessage::new();
        declined.set_str(tags::OPERATION_CODE, ops::SALE);
        declined.set_str(tags::AMOUNT, "1000");
        declined.set_str(tags::STATUS, "16");
        declined.set_str(tags::RESPONSE_CODE_HOST, "51");
        declined.set_str(tags::TERMINAL_ID, "95039854");
        declined.set_str(tags::RECEIPT_DATA_90, "ОТКАЗ");
        let mut bytes = vec![protocol::ACK];
        bytes.extend(frame(intermediate));
        bytes.extend(declined.encode_frame().unwrap_or_default());
        let mock = MockTransport::with_responder("inpas-inter-conflict", move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            vec![MockAction::Bytes(bytes.clone())]
        });
        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let res = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(10.0),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(&res, Err(OpenKkmError::Indeterminate(m)) if m.contains("(39)")),
            "{res:?}"
        );
    }

    /// Ревью: противоречивые повторы обнаруживались только для полей результата (39/15/67);
    /// для суммы, валюты, кода операции, TerminalID, RRN и кода авторизации молча бралось
    /// последнее значение. Теперь любой тег, повторённый с другим значением в ответе
    /// финансовой операции, делает исход неизвестным.
    #[tokio::test]
    async fn any_repeated_tag_with_other_value_is_indeterminate() {
        let tlv = |tag: u8, v: &str| {
            let mut out = vec![tag, v.len() as u8, 0];
            out.extend_from_slice(v.as_bytes());
            out
        };
        let frame = |payload: Vec<u8>| {
            let mut f = vec![
                protocol::STX,
                payload.len() as u8,
                (payload.len() >> 8) as u8,
            ];
            f.extend_from_slice(&payload);
            let crc = protocol::crc16_inpas(&f);
            f.push((crc & 0xFF) as u8);
            f.push((crc >> 8) as u8);
            f
        };
        // Первое значение отличается, последнее — «правильное» (совпадает с запросом).
        for (tag, first) in [
            (tags::AMOUNT, "1"),
            (tags::CURRENCY_CODE, "840"),
            (tags::OPERATION_CODE, ops::CANCEL),
            (tags::TERMINAL_ID, "11111111"),
            (tags::REFERENCE_NUMBER, "000000000001"),
            (tags::AUTHORIZATION_CODE, "999999"),
        ] {
            let fields: [(u8, &str); 8] = [
                (tags::OPERATION_CODE, ops::SALE),
                (tags::AMOUNT, "1000"),
                (tags::CURRENCY_CODE, "643"),
                (tags::STATUS, "1"),
                (tags::RESPONSE_CODE_HOST, "00"),
                (tags::TERMINAL_ID, "95039854"),
                (tags::REFERENCE_NUMBER, "123456789012"),
                (tags::AUTHORIZATION_CODE, "A1B2C3"),
            ];
            let mut payload = tlv(tag, first);
            for (t, v) in fields {
                payload.extend(tlv(t, v));
            }
            payload.extend(tlv(tags::RECEIPT_DATA_90, "ОДОБРЕНО"));
            let mut bytes = vec![protocol::ACK];
            bytes.extend(frame(payload));
            let mock = MockTransport::with_responder("inpas-dup-tag", move |written| {
                if written.len() == 1 && written[0] == protocol::ACK {
                    return vec![];
                }
                vec![MockAction::Bytes(bytes.clone())]
            });
            let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
            let res = drv
                .execute(&CommandRequest {
                    command: "PayByPaymentCard".to_string(),
                    num_device: 2,
                    amount: Some(10.0),
                    ..Default::default()
                })
                .await;
            // Сумма, код операции и TerminalID в повторе отклоняются ещё при разборе кадра,
            // остальные теги — как противоречие поля ответа.
            let named = matches!(tag, tags::AMOUNT | tags::OPERATION_CODE | tags::TERMINAL_ID);
            assert!(
                matches!(&res, Err(OpenKkmError::Indeterminate(m))
                    if named || m.contains(&format!("({tag})"))),
                "tag={tag}: {res:?}"
            );
        }
    }

    #[test]
    fn financial_timeouts_for_existing_and_new_devices() {
        let default_ms = InpasDeviceSettings::default().command_timeout_ms;
        assert_eq!(default_ms, 180_000);
        for command in [
            "PayByPaymentCard",
            "ReturnPaymentByPaymentCard",
            "CancelPaymentByPaymentCard",
            "PreAuthByPaymentCard",
            "AuthorisationByPaymentCard",
        ] {
            for (settings, timeout, card, sbp) in [
                (60_000, None, 120, 180),
                (60_000, Some(0), 120, 180),
                (default_ms, None, 180, 180),
                (default_ms, Some(60), 120, 180),
                (60_000, Some(240), 240, 240),
                (default_ms, Some(90), 90, 90),
                (default_ms, Some(15), 15, 15),
                (15_000, None, 15, 15),
                (90_000, None, 90, 180),
                (240_000, None, 240, 240),
            ] {
                for (on_sbp, seconds) in [(None, card), (Some(false), card), (Some(true), sbp)] {
                    let req = CommandRequest {
                        command: command.into(),
                        timeout,
                        on_sbp,
                        ..Default::default()
                    };
                    assert_eq!(
                        command_timeout(settings, &req),
                        Duration::from_secs(seconds),
                        "{command}, {settings}, {timeout:?}, {on_sbp:?}"
                    );
                }
            }
        }
        let test = CommandRequest {
            command: "DeviceTest".into(),
            ..Default::default()
        };
        assert_eq!(command_timeout(60_000, &test), Duration::from_secs(60));
        assert_eq!(
            effective_timeout_for(BackendKind::DirectSa, default_ms, false, &test),
            Some(Duration::from_secs(45) + SA_EXTRA)
        );
    }

    /// Фактический тайм-аут учитывает тайм-аут транспорта DualConnector.dll (а не только
    /// command_timeout_ms настроек) и запас моста; для локальных команд — без тайм-аута.
    #[test]
    fn effective_command_timeout_accounts_for_transport() -> Result<()> {
        let mut cfg = test_inpas_cfg("95039854");
        cfg.transport = openkkm_core::TransportConfig::DualConnectorDll {
            dll_path: None,
            timeout_ms: 120_000,
        };
        let pay = CommandRequest {
            command: "PayByPaymentCard".into(),
            amount: Some(10.0),
            ..Default::default()
        };
        let probe = Duration::from_secs(45) + DLL_EXTRA;
        let expected = Duration::from_secs(120) + DLL_EXTRA + probe;
        assert_eq!(effective_command_timeout(&cfg, &pay), Some(expected));
        // После успешной проверки терминала (dll_verified) запас на проверку связи не нужен.
        assert_eq!(
            effective_timeout_for(BackendKind::Dll, 120_000, false, &pay),
            Some(Duration::from_secs(120) + DLL_EXTRA)
        );
        let mut short = pay.clone();
        short.timeout = Some(30);
        assert_eq!(
            effective_command_timeout(&cfg, &short),
            Some(Duration::from_secs(30) + DLL_EXTRA + probe)
        );

        let sa = test_inpas_cfg("95039854");
        let drv = InpasDriver::new(sa.clone(), Box::new(MockTransport::new("t")));
        let local = CommandRequest {
            command: "PrintSlipOnTerminal".into(),
            ..Default::default()
        };
        assert_eq!(drv.effective_command_timeout(&local), None);
        assert_eq!(
            drv.effective_command_timeout(&short),
            Some(Duration::from_secs(30) + SA_EXTRA)
        );
        assert_eq!(
            effective_command_timeout(&sa, &short),
            drv.effective_command_timeout(&short)
        );
        Ok(())
    }

    #[tokio::test]
    async fn dualconnector_errors_keep_device_error_for_info_ops_and_definite_codes() {
        let mut drv =
            dc_driver(dc_http_server("<response><errorcode>1</errorcode></response>", 1).await);
        let res = drv
            .execute(&CommandRequest {
                command: "DeviceTest".to_string(),
                num_device: 2,
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::AcquiringDevice { ref code, .. }) if code == "1"),
            "{res:?}"
        );
        // REQUEST_ERROR (4) — операция точно не начиналась.
        let mut drv =
            dc_driver(dc_http_server("<response><errorcode>4</errorcode></response>", 1).await);
        let res = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(10.0),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::AcquiringDevice { ref code, .. }) if code == "4"),
            "{res:?}"
        );
        // Ревью: REQUEST_ERROR (4) вместе с признаками одобрения — исход неизвестен.
        let mut drv = dc_driver(
            dc_http_server(
                r#"<response><errorcode>4</errorcode><field id="39">1</field><field id="15">00</field></response>"#,
                1,
            )
            .await,
        );
        let res = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(10.0),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
    }

    #[tokio::test]
    async fn negative_nan_and_infinite_amounts_are_rejected_without_sending() {
        let mock = MockTransport::with_responder("inpas-neg", |_| vec![]);
        let state = Arc::clone(&mock.state);
        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        for cmd in [
            "PayByPaymentCard",
            "ReturnPaymentByPaymentCard",
            "CancelPaymentByPaymentCard",
            "AuthorisationByPaymentCard",
            "AuthConfirmationByPaymentCard",
            "EmergencyReversal",
        ] {
            for amt in [-1500.0, f64::NAN, f64::INFINITY, 0.0] {
                let res = drv
                    .execute(&CommandRequest {
                        command: cmd.to_string(),
                        num_device: 2,
                        amount: Some(amt),
                        ..Default::default()
                    })
                    .await;
                assert!(
                    matches!(res, Err(OpenKkmError::InvalidRequest(_))),
                    "{cmd} {amt}: {res:?}"
                );
            }
        }
        let sent = state
            .lock()
            .map(|s| s.sent_frames.len())
            .unwrap_or(usize::MAX);
        assert_eq!(
            sent, 0,
            "ни один кадр не должен уйти при некорректной сумме"
        );
    }

    fn intermediate_frame() -> Vec<u8> {
        let mut inter = SmartSaleMessage::new();
        inter.set_str(tags::OPERATION_CODE, ops::SERVICE);
        inter.set_str(tags::TEXT_RESPONSE, "ПРИЛОЖИТЕ КАРТУ");
        inter.encode_frame().unwrap_or_default()
    }

    #[tokio::test]
    async fn too_many_intermediate_frames_during_sale_is_indeterminate() {
        let mock = MockTransport::with_responder("inpas-64", |written| {
            if written.len() == 1 {
                // ACK от кассы на очередной кадр — терминал шлёт следующий промежуточный.
                return vec![MockAction::Bytes(intermediate_frame())];
            }
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&intermediate_frame());
            vec![MockAction::Bytes(bytes)]
        });
        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let res = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(10.0),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
    }

    #[tokio::test]
    async fn host_proxy_request_during_sale_is_indeterminate() {
        let mock = MockTransport::with_responder("inpas-proxy", |written| {
            if written.len() == 1 {
                return vec![];
            }
            let mut proxy = SmartSaleMessage::new();
            proxy.set_str(tags::OPERATION_CODE, ops::SERVICE);
            proxy.set_str(tags::COMMAND_MODE, "1");
            proxy.set_str(tags::COMMAND_MODE_2, "16");
            proxy.set_str(tags::FILE_DATA, "10.0.0.1;443;");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&proxy.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let res = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(10.0),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
    }

    #[tokio::test]
    async fn after_indeterminate_sale_new_payment_requires_reconciliation() {
        let silent_after_ack = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = Arc::clone(&silent_after_ack);
        let mock = MockTransport::with_responder("inpas-reconcile", move |written| {
            if written.len() == 1 {
                return vec![];
            }
            if flag.load(Ordering::SeqCst) {
                // Терминал принял кадр и замолчал — исход неизвестен.
                return vec![MockAction::Bytes(vec![protocol::ACK])];
            }
            let mut resp = SmartSaleMessage::new();
            resp.set_str(tags::OPERATION_CODE, ops::SETTLEMENT);
            resp.set_str(tags::STATUS, "1");
            resp.set_str(tags::TERMINAL_ID, "95039854");
            resp.set_str(tags::RESPONSE_CODE_HOST, "00");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&resp.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        let state = Arc::clone(&mock.state);
        let mut cfg = test_inpas_cfg("95039854");
        if let Some(ref mut s) = cfg.inpas {
            s.command_timeout_ms = 300;
        }
        let mut drv = InpasDriver::new(cfg, Box::new(mock));
        let pay = CommandRequest {
            command: "PayByPaymentCard".to_string(),
            num_device: 2,
            amount: Some(15.0),
            ..Default::default()
        };
        let first = drv.execute(&pay).await;
        assert!(
            matches!(first, Err(OpenKkmError::Indeterminate(_))),
            "{first:?}"
        );
        assert!(drv.reconcile_required().is_some());

        let sent_before = state.lock().map(|s| s.sent_frames.len()).unwrap_or(0);
        let second = drv.execute(&pay).await;
        assert!(
            matches!(second, Err(OpenKkmError::AcquiringDevice { ref code, .. }) if code == "RECONCILE"),
            "{second:?}"
        );
        let sent_after = state.lock().map(|s| s.sent_frames.len()).unwrap_or(0);
        assert_eq!(
            sent_before, sent_after,
            "новая продажа не должна уходить на терминал"
        );

        silent_after_ack.store(false, Ordering::SeqCst);
        let settle = drv
            .execute(&CommandRequest {
                command: "Settlement".to_string(),
                num_device: 2,
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(settle.status, ExecuteStatus::Ok);
        assert!(drv.reconcile_required().is_none());
    }

    #[tokio::test]
    async fn sale_succeeds_when_purge_detects_eof_before_sending() {
        let mock = MockTransport::with_responder("inpas-eof", |written| {
            if written.len() == 1 {
                return vec![];
            }
            let mut resp = SmartSaleMessage::new();
            resp.set_str(tags::OPERATION_CODE, ops::SALE);
            resp.set_str(tags::AMOUNT, "1000");
            resp.set_str(tags::TERMINAL_ID, "95039854");
            resp.set_str(tags::STATUS, "1");
            resp.set_str(tags::RESPONSE_CODE_HOST, "00");
            resp.set_str(tags::RECEIPT_DATA_90, "ОДОБРЕНО");
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&resp.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        let _ = mock.state.lock().map(|mut s| s.connected = true);
        mock.set_disconnect_on_purge(true);
        let mut drv = InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock));
        let resp = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(10.0),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok);
    }

    fn settlement_req() -> CommandRequest {
        CommandRequest {
            command: "Settlement".to_string(),
            num_device: 2,
            ..Default::default()
        }
    }

    /// Ревью: сверка, после отправки которой терминал замолчал, — исход неизвестен
    /// (`Indeterminate`), а не обычная ошибка тайм-аута.
    #[tokio::test]
    async fn settlement_without_reply_after_send_is_indeterminate() {
        let mock = MockTransport::with_responder("inpas-settle-silent", |written| {
            if written.len() == 1 {
                return vec![];
            }
            vec![MockAction::Bytes(vec![protocol::ACK])]
        });
        let mut cfg = test_inpas_cfg("95039854");
        if let Some(ref mut s) = cfg.inpas {
            s.command_timeout_ms = 300;
        }
        let mut drv = InpasDriver::new(cfg, Box::new(mock));
        let res = drv.execute(&settlement_req()).await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
    }

    fn settlement_frame(status: &str, host: &str, cmd_res: Option<&str>) -> Vec<u8> {
        let mut resp = SmartSaleMessage::new();
        resp.set_str(tags::OPERATION_CODE, ops::SETTLEMENT);
        resp.set_str(tags::TERMINAL_ID, "95039854");
        resp.set_str(tags::STATUS, status);
        resp.set_str(tags::RESPONSE_CODE_HOST, host);
        if let Some(c) = cmd_res {
            resp.set_str(tags::COMMAND_RESULT, c);
        }
        let mut bytes = vec![protocol::ACK];
        bytes.extend_from_slice(&resp.encode_frame().unwrap_or_default());
        bytes
    }

    /// Ревью: ответ на сверку с успешными статусом и кодом хоста, но ненулевым результатом
    /// команды (67) — противоречие: `Indeterminate`, блокировка денежных операций не снимается.
    /// Согласованный ответ (67 = 0) снимает её.
    #[tokio::test]
    async fn contradictory_settlement_reply_is_indeterminate_and_keeps_reconcile_block() {
        // 0 — продажа без ответа, 1 — противоречивая сверка, 2 — согласованная сверка.
        let stage = Arc::new(AtomicUsize::new(0));
        let st = Arc::clone(&stage);
        let mock = MockTransport::with_responder("inpas-settle-conflict", move |written| {
            if written.len() == 1 {
                return vec![];
            }
            match st.load(Ordering::SeqCst) {
                0 => vec![MockAction::Bytes(vec![protocol::ACK])],
                1 => vec![MockAction::Bytes(settlement_frame("1", "00", Some("16")))],
                _ => vec![MockAction::Bytes(settlement_frame("1", "00", Some("0")))],
            }
        });
        let mut cfg = test_inpas_cfg("95039854");
        if let Some(ref mut s) = cfg.inpas {
            s.command_timeout_ms = 300;
        }
        let mut drv = InpasDriver::new(cfg, Box::new(mock));
        let pay = drv
            .execute(&CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: 2,
                amount: Some(15.0),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(pay, Err(OpenKkmError::Indeterminate(_))),
            "{pay:?}"
        );
        assert!(drv.reconcile_required().is_some());

        stage.store(1, Ordering::SeqCst);
        let res = drv.execute(&settlement_req()).await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
        assert!(drv.reconcile_required().is_some());

        stage.store(2, Ordering::SeqCst);
        let res = drv.execute(&settlement_req()).await;
        assert!(
            matches!(&res, Ok(r) if r.status == ExecuteStatus::Ok),
            "{res:?}"
        );
        assert!(drv.reconcile_required().is_none());
    }

    #[test]
    fn settlement_contradiction_and_approval_rules() {
        let msg = |st: Option<&str>, host: Option<&str>, cr: Option<&str>| {
            let mut m = SmartSaleMessage::new();
            m.set_str(tags::OPERATION_CODE, ops::SETTLEMENT);
            for (tag, v) in [
                (tags::STATUS, st),
                (tags::RESPONSE_CODE_HOST, host),
                (tags::COMMAND_RESULT, cr),
            ] {
                if let Some(v) = v {
                    m.set_str(tag, v);
                }
            }
            m
        };
        for (st, host, cr, contradictory) in [
            (Some("1"), Some("00"), Some("16"), true),
            (Some("1"), Some("51"), None, true),
            (Some("16"), Some("00"), None, true),
            (None, Some("00"), Some("3"), true),
            (Some("1"), Some("00"), Some("0"), false),
            (Some("1"), Some("00"), None, false),
            (Some("16"), Some("51"), Some("16"), false),
            (None, None, Some("0"), true),
        ] {
            let m = msg(st, host, cr);
            assert_eq!(
                protocol::settlement_reply_is_contradictory(&m),
                contradictory,
                "{st:?}/{host:?}/{cr:?}"
            );
        }
        assert!(!InpasDriver::is_reply_approved(
            ops::SETTLEMENT,
            &msg(Some("1"), Some("00"), Some("16"))
        ));
        assert!(InpasDriver::is_reply_approved(
            ops::SETTLEMENT,
            &msg(Some("1"), Some("00"), Some("0"))
        ));
    }

    /// Ревью: DualConnector HTTP — ошибка после отправки сверки (обрыв без ответа, errorcode
    /// SYSTEM_ERROR, противоречивый ответ) — `Indeterminate`.
    #[tokio::test]
    async fn dualconnector_settlement_errors_after_send_are_indeterminate() {
        for body in [
            "<response><errorcode>3</errorcode></response>",
            "<response><errorcode>1</errorcode></response>",
            "<response><garbage/></response>",
            "<response><field id=\"15\">00</field><field id=\"25\">59</field><field id=\"27\">95039854</field><field id=\"39\">1</field><field id=\"67\">16</field></response>",
        ] {
            let mut drv = dc_driver(dc_http_server(body, 1).await);
            let res = drv.execute(&settlement_req()).await;
            assert!(
                matches!(res, Err(OpenKkmError::Indeterminate(_))),
                "{body}: {res:?}"
            );
        }
        // Служба приняла запрос и закрыла соединение без ответа.
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| unreachable!("{e}"));
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
            }
        });
        let mut drv = dc_driver(format!("http://{addr}"));
        let res = drv.execute(&settlement_req()).await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
        // Согласованный успешный ответ — успех.
        let mut drv = dc_driver(
            dc_http_server(
                "<response><field id=\"15\">00</field><field id=\"25\">59</field><field id=\"27\">95039854</field><field id=\"39\">1</field><field id=\"67\">0</field></response>",
                1,
            )
            .await,
        );
        let res = drv.execute(&settlement_req()).await;
        assert!(
            matches!(&res, Ok(r) if r.status == ExecuteStatus::Ok),
            "{res:?}"
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Want {
        Approved,
        Declined,
        Indeterminate,
    }

    type ReplyCase = (&'static str, &'static str, &'static str, &'static str, Want);

    /// Набор ответов (операция, 39, 15, 67, ожидаемый исход) на оплату, возврат, отмену и
    /// сверку — общий для проверки трёх путей и согласованности классификаций.
    fn three_path_cases() -> Vec<ReplyCase> {
        use Want::*;
        let financial = [
            ("1", "00", "0", Approved),
            ("1", "00", "", Approved),
            ("17", "", "", Approved),
            ("16", "51", "", Declined),
            ("16", "51", "16", Declined),
            ("53", "", "", Declined),
            ("1", "51", "", Indeterminate),
            ("16", "00", "", Indeterminate),
            ("1", "00", "16", Indeterminate),
            ("0", "51", "", Indeterminate),
            ("", "00", "", Indeterminate),
            ("", "", "", Indeterminate),
        ];
        let settlement = [
            ("1", "ER3", "", Approved),
            ("1", "ER3", "16", Indeterminate),
            ("1", "00", "0", Approved),
            ("1", "00", "", Approved),
            ("17", "", "", Approved),
            ("", "00", "0", Approved),
            ("16", "51", "16", Declined),
            ("16", "", "", Declined),
            ("16", "51", "0", Indeterminate),
            ("1", "00", "16", Indeterminate),
            ("1", "51", "", Indeterminate),
            ("", "00", "3", Indeterminate),
            // Ревью: единственный 67 = 0 без статуса и кода хоста не подтверждает успех
            // сверки (признаки успеха по спецификации — 39 = 1/17 и 15 = 00).
            ("", "", "0", Indeterminate),
        ];
        let mut cases = Vec::new();
        for op in [ops::SALE, ops::RETURN, ops::CANCEL] {
            cases.extend(financial.iter().map(|&(st, h, cr, w)| (op, st, h, cr, w)));
        }
        cases.extend(
            settlement
                .iter()
                .map(|&(st, h, cr, w)| (ops::SETTLEMENT, st, h, cr, w)),
        );
        cases
    }

    /// Ревью: ответ на сверку с единственным 67 = 0 классифицировался как `Approved`, а
    /// `is_reply_approved` возвращал `false` — `/Execute` отдавал ошибку, блокировка денежных
    /// операций оставалась. Одобрение ответа и классификация исхода — одна истина для всех
    /// операций: `is_reply_approved` ⇔ `classify_operation_reply == Approved`, а ожидаемый
    /// исход из таблицы трёх путей совпадает с классификацией.
    #[test]
    fn is_reply_approved_matches_classify_operation_reply() {
        use protocol::FinancialOutcome as F;
        for (op, st, host, cr, want) in three_path_cases() {
            let mut reply = SmartSaleMessage::new();
            reply.set_str(tags::OPERATION_CODE, op);
            for (tag, v) in [
                (tags::STATUS, st),
                (tags::RESPONSE_CODE_HOST, host),
                (tags::COMMAND_RESULT, cr),
            ] {
                if !v.is_empty() {
                    reply.set_str(tag, v);
                }
            }
            let case = format!("op={op} 39={st:?} 15={host:?} 67={cr:?}");
            let outcome = protocol::classify_operation_reply(op, &reply);
            let expected = match want {
                Want::Approved => F::Approved,
                Want::Declined => F::Declined,
                Want::Indeterminate => F::Ambiguous,
            };
            assert_eq!(outcome, Some(expected), "{case}");
            assert_eq!(
                InpasDriver::is_reply_approved(op, &reply),
                outcome == Some(F::Approved),
                "{case}"
            );
        }
    }

    /// Ревью: путь DualConnector.dll классифицировал ответ на сверку по правилам оплаты —
    /// противоречивая сверка (39 = 16, 15 = 51, но 67 = 0) проходила как определённый отказ.
    /// Один и тот же набор ответов на оплату, возврат, отмену и сверку прогоняется через все
    /// три пути (SA-протокол, DualConnector HTTP, DualConnector.dll) с одинаковым исходом.
    #[tokio::test]
    async fn same_reply_gives_same_outcome_on_all_three_paths() {
        use Want::*;
        let cases = three_path_cases();

        let verdict = |op: &str, res: &Result<SmartSaleMessage>| match res {
            Ok(r) if InpasDriver::is_reply_approved(op, r) => Some(Approved),
            Ok(_) => Some(Declined),
            Err(OpenKkmError::Indeterminate(_)) => Some(Indeterminate),
            Err(_) => None,
        };
        for (op, st, host, cr, want) in cases {
            let financial_op = op != ops::SETTLEMENT;
            let mut reply = SmartSaleMessage::new();
            reply.set_str(tags::OPERATION_CODE, op);
            reply.set_str(tags::TERMINAL_ID, "95039854");
            if financial_op {
                reply.set_str(tags::AMOUNT, "1000");
                reply.set_str(tags::RECEIPT_DATA_90, "СЛИП");
            }
            for (tag, v) in [
                (tags::STATUS, st),
                (tags::RESPONSE_CODE_HOST, host),
                (tags::COMMAND_RESULT, cr),
            ] {
                if !v.is_empty() {
                    reply.set_str(tag, v);
                }
            }
            let case = format!("op={op} 39={st:?} 15={host:?} 67={cr:?}");
            let request = |drv: &InpasDriver| {
                let mut msg = drv.base_message(op);
                if financial_op {
                    msg.set_str(tags::AMOUNT, "1000");
                }
                msg
            };
            let timeout = Duration::from_millis(800);

            // SA-протокол (прямое подключение).
            let frame = reply.clone();
            let mock = MockTransport::with_responder("inpas-three-paths", move |written| {
                if written.len() == 1 && written[0] == protocol::ACK {
                    return vec![];
                }
                let mut bytes = vec![protocol::ACK];
                bytes.extend_from_slice(&frame.encode_frame().unwrap_or_default());
                vec![MockAction::Bytes(bytes)]
            });
            let mut cfg = test_inpas_cfg("95039854");
            if let Some(ref mut s) = cfg.inpas {
                s.command_timeout_ms = 800;
            }
            let mut sa = InpasDriver::new(cfg, Box::new(mock));
            let msg = request(&sa);
            let sa_res = sa.exchange(&msg, timeout).await;

            // DualConnector HTTP.
            let mut body = String::from("<response>");
            for &tag in reply.fields.keys() {
                if let Some(v) = reply.get_str(tag) {
                    body.push_str(&format!("<field id=\"{tag:02}\">{v}</field>"));
                }
            }
            body.push_str("</response>");
            let body: &'static str = Box::leak(body.into_boxed_str());
            let mut http = dc_driver(dc_http_server(body, 1).await);
            let msg = request(&http);
            let http_res = http.exchange(&msg, timeout).await;

            // DualConnector.dll (обмен завершён успешно, поля SAPacket — те же).
            let dll_res = dualconnector_dll::DualConnectorDllClient::parse_exchange_reply_for_test(
                &msg, 0, &reply,
            );

            for (path, res) in [("SA", &sa_res), ("HTTP", &http_res), ("DLL", &dll_res)] {
                assert_eq!(verdict(op, res), Some(want), "{path} {case}: {res:?}");
            }
        }
    }

    /// Драйвер на заглушке SA-канала: ответ — поля `fields` и код операции запроса (25);
    /// отправленные терминалу сообщения сохраняются в `captured`.
    fn echo_op_driver(
        name: &'static str,
        fields: &'static [(u8, &'static str)],
    ) -> (InpasDriver, Arc<std::sync::Mutex<Vec<SmartSaleMessage>>>) {
        let captured: Arc<std::sync::Mutex<Vec<SmartSaleMessage>>> = Arc::default();
        let cap = Arc::clone(&captured);
        let mock = MockTransport::with_responder(name, move |written| {
            if written.len() == 1 && written[0] == protocol::ACK {
                return vec![];
            }
            let mut reply = SmartSaleMessage::new();
            if written.len() >= 5 && written[0] == protocol::STX {
                let len = usize::from(u16::from_le_bytes([written[1], written[2]]));
                if written.len() >= 3 + len {
                    if let Ok(parsed) = SmartSaleMessage::decode_tlv(&written[3..3 + len]) {
                        if let Some(op) = parsed.get_str(tags::OPERATION_CODE) {
                            reply.set_str(tags::OPERATION_CODE, &op);
                        }
                        if let Some(amount) = parsed.get_str(tags::AMOUNT) {
                            reply.set_str(tags::AMOUNT, &amount);
                        }
                        if let Ok(mut g) = cap.lock() {
                            g.push(parsed);
                        }
                    }
                }
            }
            for &(tag, v) in fields {
                reply.set_str(tag, v);
            }
            let mut bytes = vec![protocol::ACK];
            bytes.extend_from_slice(&reply.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        (
            InpasDriver::new(test_inpas_cfg("95039854"), Box::new(mock)),
            captured,
        )
    }

    /// Ревью: TransactionDetails отправляется как сервисная операция (63, Mode2 = 22), а
    /// ответ классифицировался как оплата — ответ 15 = 00 без статуса 39 стал ошибкой.
    /// Информационная операция классифицируется по правилам сервисной: 15 = 00 — успех.
    #[tokio::test]
    async fn transaction_details_host_00_without_status_is_ok() {
        let (mut drv, captured) = echo_op_driver(
            "inpas-trx-details",
            &[
                (tags::RESPONSE_CODE_HOST, "00"),
                (tags::TERMINAL_ID, "95039854"),
            ],
        );
        let resp = drv
            .execute(&CommandRequest {
                command: "TransactionDetails".to_string(),
                num_device: 2,
                universal_id: Some("RRN:111222333444".to_string()),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok, "{}", resp.error);
        let sent = captured
            .lock()
            .map(|g| g.first().and_then(|m| m.get_str(tags::OPERATION_CODE)))
            .unwrap_or_default();
        assert_eq!(sent.as_deref(), Some(ops::SERVICE));
    }

    /// Все команды драйвера: класс команды и код операции, с которым она отправляется на
    /// терминал. Класс согласован с кодом операции (по нему классифицируется ответ) и с
    /// признаком финансовой команды (блокировка до сверки).
    #[test]
    fn every_command_has_its_class_and_op_code() {
        use CommandClass::*;
        let table: &[(&str, CommandClass, Option<&str>)] = &[
            ("PayByPaymentCard", Financial, Some(ops::SALE)),
            ("ReturnPaymentByPaymentCard", Financial, Some(ops::RETURN)),
            ("CancelPaymentByPaymentCard", Financial, Some(ops::CANCEL)),
            ("AuthorisationByPaymentCard", Financial, Some(ops::PRE_AUTH)),
            (
                "AuthConfirmationByPaymentCard",
                Financial,
                Some(ops::PRE_AUTH),
            ),
            (
                "CancelAuthorisationByPaymentCard",
                Financial,
                Some(ops::CANCEL),
            ),
            (
                "EmergencyReversal",
                Financial,
                Some(ops::EMERGENCY_REVERSAL),
            ),
            ("Settlement", Settlement, Some(ops::SETTLEMENT)),
            ("DeviceTest", LinkTest, Some(ops::TEST_LINK)),
            ("TerminalReport", Service, Some(ops::SERVICE)),
            ("TransactionDetails", Information, Some(ops::SERVICE)),
            ("GetDataKKT", Local, None),
            ("PrintSlipOnTerminal", Local, None),
        ];
        for &(cmd, class, op) in table {
            assert_eq!(InpasDriver::command_class(cmd), Some(class), "{cmd}");
            assert_eq!(InpasDriver::command_op_code(cmd), op, "{cmd}");
            let op = op.unwrap_or_default();
            assert_eq!(protocol::is_financial_op(op), class == Financial, "{cmd}");
            assert_eq!(op == ops::SETTLEMENT, class == Settlement, "{cmd}");
            assert_eq!(op == ops::TEST_LINK, class == LinkTest, "{cmd}");
            assert_eq!(
                op == ops::SERVICE,
                matches!(class, Service | Information),
                "{cmd}"
            );
            assert_eq!(
                InpasDriver::is_financial_command(cmd),
                class == Financial,
                "{cmd}"
            );
        }
        assert_eq!(InpasDriver::command_class("Unknown"), None);
        assert_eq!(InpasDriver::command_op_code("Unknown"), None);
    }

    /// Код операции из таблицы — тот, с которым команда действительно уходит на терминал
    /// (по нему классифицируется ответ): расхождение означало бы ответ, разобранный по
    /// правилам другой операции.
    #[tokio::test]
    async fn command_op_code_matches_sent_operation() {
        for cmd in [
            "PayByPaymentCard",
            "ReturnPaymentByPaymentCard",
            "CancelPaymentByPaymentCard",
            "AuthorisationByPaymentCard",
            "AuthConfirmationByPaymentCard",
            "CancelAuthorisationByPaymentCard",
            "EmergencyReversal",
            "Settlement",
            "DeviceTest",
            "TerminalReport",
            "TransactionDetails",
            "GetDataKKT",
            "PrintSlipOnTerminal",
        ] {
            let (mut drv, captured) = echo_op_driver(
                "inpas-op-table",
                &[
                    (tags::STATUS, "1"),
                    (tags::RESPONSE_CODE_HOST, "00"),
                    (tags::TERMINAL_ID, "95039854"),
                    (tags::RECEIPT_DATA_90, "СЛИП"),
                ],
            );
            let resp = drv
                .execute(&CommandRequest {
                    command: cmd.to_string(),
                    num_device: 2,
                    amount: Some(10.0),
                    universal_id: Some("RRN:111222333444".to_string()),
                    ..Default::default()
                })
                .await
                .unwrap_or_else(|e| unreachable!("{cmd}: {e}"));
            assert_eq!(resp.status, ExecuteStatus::Ok, "{cmd}: {}", resp.error);
            let sent = captured
                .lock()
                .map(|g| g.first().and_then(|m| m.get_str(tags::OPERATION_CODE)))
                .unwrap_or_default();
            assert_eq!(sent.as_deref(), InpasDriver::command_op_code(cmd), "{cmd}");
        }
    }
}
