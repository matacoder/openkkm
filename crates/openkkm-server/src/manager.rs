use crate::audit_log::AuditLogger;
use crate::peripherals::{BarcodeScannerDriver, LiveServerEvent, ScaleDriver};
use crate::telemetry::TelemetryReporter;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use openkkm_core::api::{
    CheckString, CommandRequest, CommandResponse, ExecuteStatus, NonCashPaymentDetail,
    PrintBarcode, PrintString, ProcessingResult, ServerData, UnitListItem,
};
use openkkm_core::config::{AppConfig, DeviceConfig, DeviceKind, TransportConfig, UpdateConfig};
use openkkm_core::driver::{DeviceDriver, DeviceHealth, DeviceStatusSnapshot};
use openkkm_core::idempotency::{
    command_fingerprint, command_fingerprint_v1, BeginOptions, CommandRecord, CommandStage,
    CommandStore, LegacyKey,
};
use openkkm_core::marking::{extract_unified_marking_code, parse_marking_code, PermitRegimClient};
use openkkm_core::{OpenKkmError, Result};
use openkkm_discovery::DiscoveredDevice;
use openkkm_driver_atol::Atol5Driver;
use openkkm_driver_atol_online::AtolOnlineDriver;
use openkkm_driver_emulator::{GateEmulatorDriver, KktEmulatorDriver};
use openkkm_driver_inpas::InpasDriver;
use openkkm_driver_sberbank::SberbankDriver;
use openkkm_driver_shtrih::ShtrihDriver;
use openkkm_transport::build_transport;
use std::path::PathBuf;
use std::sync::{atomic::Ordering, Arc};
use std::time::Duration;
use sysinfo::System;
use tokio::sync::{broadcast, mpsc, oneshot, watch, RwLock};

fn kopecks(value: f64) -> Result<i64> {
    openkkm_core::money::to_kopecks(value)
        .ok_or_else(|| OpenKkmError::InvalidRequest("Недопустимая денежная сумма".into()))
}

/// Сколько ждать ответа актора устройства на запрос позднего результата (GetRezult не должен
/// зависать, пока устройство выполняет другую команду).
const LATE_RESULT_POLL_TIMEOUT: Duration = Duration::from_millis(500);
/// Сколько поздних результатов, не востребованных GetRezult, хранит актор устройства.
const LATE_RESULT_STASH_LIMIT: usize = 32;
/// Сколько держится защита от повтора команды без IdCommand, пока предыдущая выполняется
/// или её исход неизвестен (по истечении окна `auto_id_dedup_window_secs`).
const AUTO_ID_UNRESOLVED_RETENTION: Duration = Duration::from_secs(24 * 3600);
/// Сколько повтор без IdCommand ждёт записи в журнал зарезервированной исходной команды,
/// чтобы зарегистрировать свой IdCommand как её псевдоним.
const AUTO_ID_REGISTRATION_WAIT: Duration = Duration::from_secs(10);
/// Верхний предел `Timeout`/`WaitTimeout` запроса, с: большие значения (вплоть до u64::MAX)
/// переполняют вычисление крайнего срока в драйверах.
pub const MAX_COMMAND_TIMEOUT_SECS: u64 = 3600;
/// Предельное время ответа `execute_command`, с: не меньше максимального ожидания результата
/// команды плюс запас на ожидание блокировки слота и регистрацию в журнале. По истечении
/// клиент получает Status=1 «выполняется — опросите GetRezult», а команда продолжается.
pub const EXECUTE_RESPONSE_DEADLINE_SECS: u64 = MAX_COMMAND_TIMEOUT_SECS + 60;
const _: () = assert!(EXECUTE_RESPONSE_DEADLINE_SECS > MAX_COMMAND_TIMEOUT_SECS);

/// Все имена команд `/Execute`, которые обрабатывает сервер или хотя бы один драйвер
/// (совпадает с дискриминатором `ExecuteRequest` в docs/openapi/openkkm-v1.yaml — это
/// проверяет контрактный тест). Команда не из списка отклоняется до обращения к устройству:
/// `Status = 2`, `ErrorKind = InvalidRequest`.
pub const KNOWN_COMMANDS: &[&str] = &[
    // Команды сервера.
    "List",
    "GetServerData",
    "GetRezult",
    "GetGoodCodeData",
    "ValidationMarkingCode",
    // Составные и обрабатываемые сервером команды устройств.
    "CloseShiftWithSettlement",
    "PrintSlip",
    "CreateSbpQr",
    "GetSbpStatus",
    "CancelSbpQr",
    "PayBySbp",
    "PrintSbpQr",
    "OnOffUnut",
    // ККТ.
    "GetDataKKT",
    "DeviceTest",
    "GetLineLength",
    "PrintLineLength",
    "GetCounters",
    "RestartKKT",
    "XReport",
    "ReportX",
    "OfdReport",
    "OpenCashDrawer",
    "PrintOpenCashDrawer",
    "OpenShift",
    "CloseShift",
    "DepositingCash",
    "PaymentCash",
    "RegisterCheck",
    "CancelCheck",
    "PrintDocument",
    "GetDataCheck",
    "KkmRegOfd",
    "DoAdditionalAction",
    // Эквайринг.
    "PayByPaymentCard",
    "AuthorisationByPaymentCard",
    "ReturnPaymentByPaymentCard",
    "CancelPaymentByPaymentCard",
    "AuthConfirmationByPaymentCard",
    "CancelAuthorisationByPaymentCard",
    "EmergencyReversal",
    "Settlement",
    "TerminalReport",
    "TransactionDetails",
    "PrintSlipOnTerminal",
    // Весы и сканер.
    "GetWeight",
    "GetDataWeight",
    "ReadBarcode",
    "GetBarcode",
];

/// Команду знает сервер или хотя бы один драйвер.
pub fn is_known_command(command: &str) -> bool {
    KNOWN_COMMANDS.contains(&command)
}

fn should_trace_command(command: &str, status: ExecuteStatus) -> bool {
    !matches!(
        (command, status),
        ("GetRezult" | "List", ExecuteStatus::Ok | ExecuteStatus::Run)
            | ("GetRezult", ExecuteStatus::NotFound)
    )
}

/// Ответ «запрос выполняется, исход пока неизвестен»: внешний тайм-аут ожидания ответа
/// сработал раньше, чем завершилась команда. Status=1 с IdCommand — клиент опрашивает GetRezult
/// и не повторяет операцию вслепую.
pub fn still_running_response(
    command: impl Into<String>,
    id_command: impl Into<String>,
    num_device: u32,
) -> CommandResponse {
    let id_command = id_command.into();
    let mut resp = CommandResponse::ok(command, id_command.clone(), num_device);
    resp.status = ExecuteStatus::Run;
    resp.indeterminate = true;
    resp.message = if id_command.is_empty() {
        "Запрос выполняется, исход пока неизвестен: опросите GetRezult. Передавайте IdCommand, \
         чтобы результат можно было запросить"
            .into()
    } else {
        format!(
            "Запрос выполняется, исход пока неизвестен: опросите GetRezult с IdCommand={id_command}"
        )
    };
    resp
}

/// Исход команды ещё не определён: выполняется, не подтверждён или требует сверки.
pub(crate) fn is_unresolved(r: &CommandRecord) -> bool {
    matches!(r.status, ExecuteStatus::Run | ExecuteStatus::NotRun)
        || r.response.indeterminate
        || r.response.requires_reconciliation
}

/// Команда успешно завершена и её исход определён.
fn is_completed_ok(r: &CommandRecord) -> bool {
    !is_unresolved(r) && matches!(r.status, ExecuteStatus::Ok | ExecuteStatus::AlreadyDone)
}

/// Денежная операция по карте: оплата/возврат/отмена на терминале или чек с оплатой картой
/// (`PayByProcessing`). Для них действует `server.dedup_completed_without_id`.
fn is_card_money_request(req: &CommandRequest) -> bool {
    match req.command.as_str() {
        "PayByPaymentCard"
        | "ReturnPaymentByPaymentCard"
        | "CancelPaymentByPaymentCard"
        | "AuthorisationByPaymentCard"
        | "AuthConfirmationByPaymentCard"
        | "CancelAuthorisationByPaymentCard"
        | "EmergencyReversal" => true,
        "RegisterCheck" => {
            req.pay_by_processing.unwrap_or(false) && req.electronic_payment.unwrap_or(0.0) > 0.0
        }
        _ => false,
    }
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hash = [0; 32];
    hash.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
    hash
}

/// Реквизиты запроса для сверки с записью журнала прежней версии отпечатка.
fn legacy_key(req: &CommandRequest, body: &serde_json::Value, device: u32) -> LegacyKey {
    LegacyKey::from_request(req, command_fingerprint_v1(body, device, sha256).ok())
}

/// Восстанавливает после перезапуска связь «отпечаток запроса без IdCommand → IdCommand»:
/// незавершённые и «исход неизвестен» (не старше суток) и завершённые в окне дедупликации.
/// Завершённые восстанавливаются всегда, как и в работающем сервере: при
/// `dedup_completed_without_id` успешная операция не повторяется, иначе повтор выполняется
/// с предупреждением о возможном дубле (решение — в `dedup_without_id`).
fn restore_auto_ids(store: &CommandStore, window: Duration) -> DashMap<String, AutoIdSlot> {
    let now_utc = Utc::now();
    let now = std::time::Instant::now();
    let mut best: std::collections::HashMap<String, CommandRecord> = Default::default();
    for item in store.auto_id_records() {
        let rec = item.record;
        let age = now_utc
            .signed_duration_since(rec.updated_at)
            .to_std()
            .unwrap_or_default();
        let keep = if is_unresolved(&rec) {
            age < AUTO_ID_UNRESOLVED_RETENTION
        } else {
            age < window
        };
        if !keep {
            continue;
        }
        let better = |old: &CommandRecord| {
            (is_unresolved(&rec), rec.updated_at) > (is_unresolved(old), old.updated_at)
        };
        let key = item.fingerprint;
        if best.get(&key).is_none_or(better) {
            best.insert(key, rec);
        }
    }
    let map = DashMap::new();
    for (fingerprint, rec) in best {
        let age = now_utc
            .signed_duration_since(rec.updated_at)
            .to_std()
            .unwrap_or_default();
        let at = now.checked_sub(age).unwrap_or(now);
        map.insert(
            fingerprint,
            AutoIdSlot {
                id: rec.id_command,
                at,
                registered: true,
            },
        );
    }
    if !map.is_empty() {
        tracing::info!(
            count = map.len(),
            "Восстановлена защита от повтора команд без IdCommand из журнала"
        );
    }
    map
}

/// Резерв «отпечаток запроса без IdCommand → автоматический IdCommand».
#[derive(Clone)]
struct AutoIdSlot {
    id: String,
    /// Момент резервирования (для восстановленных из журнала — момент последнего изменения).
    at: std::time::Instant,
    /// Команда уже зарегистрирована в журнале. Пока `false`, записи журнала ещё нет
    /// и резерв по окну не удаляется: иначе одновременный повтор запустил бы вторую операцию.
    registered: bool,
}

/// Сколько прошло с момента завершения команды (по времени последнего изменения записи).
fn completed_age(r: &CommandRecord) -> Duration {
    Utc::now()
        .signed_duration_since(r.updated_at)
        .to_std()
        .unwrap_or_default()
}

/// Счётчик выполняющихся команд; уменьшается при любом завершении (в том числе при отмене).
struct CounterGuard(Arc<std::sync::atomic::AtomicUsize>);

impl CounterGuard {
    fn new(counter: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for CounterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Отметка «устройство выполняет команду» для конкретного слота.
struct DeviceBusyGuard {
    map: Arc<DashMap<u32, usize>>,
    num: u32,
}

impl DeviceBusyGuard {
    fn new(map: &Arc<DashMap<u32, usize>>, num: u32) -> Self {
        *map.entry(num).or_insert(0) += 1;
        Self {
            map: Arc::clone(map),
            num,
        }
    }
}

impl Drop for DeviceBusyGuard {
    fn drop(&mut self) {
        if let Some(mut n) = self.map.get_mut(&self.num) {
            *n = n.saturating_sub(1);
        }
        self.map.remove_if(&self.num, |_, n| *n == 0);
    }
}

/// Слоты, занятые перезапуском связи с терминалом.
type LinkRestartSet = Arc<std::sync::Mutex<std::collections::BTreeSet<u32>>>;

fn lock_link_set(
    set: &LinkRestartSet,
) -> std::sync::MutexGuard<'_, std::collections::BTreeSet<u32>> {
    set.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Слоты заняты перезапуском связи с терминалом (освобождаются при удалении). Пока слот
/// занят, набор устройств не меняется (см. [`DeviceManager::lock_devices`]).
pub(crate) struct LinkRestartGuard {
    set: LinkRestartSet,
    nums: Vec<u32>,
}

impl LinkRestartGuard {
    /// Занять ещё слоты `nums` (все или ни одного); `Err(n)` — слот `n` уже занят другим
    /// перезапуском.
    pub(crate) fn extend(&mut self, nums: &[u32]) -> std::result::Result<(), u32> {
        let mut set = lock_link_set(&self.set);
        let fresh: Vec<u32> = nums
            .iter()
            .copied()
            .filter(|n| !self.nums.contains(n))
            .collect();
        if let Some(n) = fresh.iter().find(|n| set.contains(n)) {
            return Err(*n);
        }
        for n in fresh {
            set.insert(n);
            self.nums.push(n);
        }
        Ok(())
    }
}

impl Drop for LinkRestartGuard {
    fn drop(&mut self) {
        let mut set = lock_link_set(&self.set);
        for n in &self.nums {
            set.remove(n);
        }
    }
}

/// Приостановка связи с конкретным экземпляром актора (слот `num`, поколение
/// `generation`). Пока значение живо, актор не открывает соединение и отклоняет команды;
/// удаление значения (тайм-аут, отмена задачи, ошибка) само снимает приостановку —
/// актор переподключается. Явное снятие — [`DeviceManager::resume_device_link`].
pub(crate) struct LinkSuspension {
    num: u32,
    generation: u64,
    lease_id: u64,
    /// Закрытие канала (удаление значения) — сигнал актору снять приостановку.
    _alive: oneshot::Sender<()>,
}

impl LinkSuspension {
    pub(crate) fn num(&self) -> u32 {
        self.num
    }
}

/// Следующий номер поколения актора / приостановки (уникален в пределах процесса).
static NEXT_LINK_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_link_id() -> u64 {
    NEXT_LINK_ID.fetch_add(1, Ordering::Relaxed)
}

/// Данные банковской операции из ответа терминала для `RezultProcessing`.
fn processing_from_response(command: &str, r: &CommandResponse) -> ProcessingResult {
    ProcessingResult {
        command: command.to_string(),
        status: r.status,
        error: r.error.clone(),
        universal_id: r.universal_id.clone().unwrap_or_default(),
        amount: r.amount.unwrap_or_default(),
        card_number: r.card_number.clone().unwrap_or_default(),
        receipt_number: r.receipt_number.clone().unwrap_or_default(),
        rrn_code: r.rrn_code.clone().unwrap_or_default(),
        authorization_code: r.authorization_code.clone().unwrap_or_default(),
        id_processing: r.id_processing.clone().unwrap_or_default(),
        slip: r.slip.clone().unwrap_or_default(),
        print_slip_on_terminal: r.print_slip_on_terminal.unwrap_or(false),
        terminal_id: r.terminal_id.clone().unwrap_or_default(),
        trans_date: r.trans_date.clone().unwrap_or_default(),
    }
}

/// Идентификатор, с которым банковская часть `RegisterCheck` (`PayByProcessing`)
/// передаётся терминалу.
fn acquiring_id_for(id_cmd: &str) -> String {
    sub_command_id(id_cmd, "acq")
}

/// Разделитель внутреннего идентификатора части составной команды. Управляющий символ
/// недопустим в клиентском IdCommand ([`validate_client_id_command`]), поэтому внутренний
/// идентификатор (`X␟acq`) не совпадёт ни с одной самостоятельной командой (`X-acq`).
const SUB_ID_SEPARATOR: char = '\u{1F}';

/// Внутренний идентификатор части составной команды (оплата в чеке, сверка итогов).
fn sub_command_id(id_cmd: &str, part: &str) -> String {
    format!("{id_cmd}{SUB_ID_SEPARATOR}{part}")
}

/// Клиентский IdCommand не может содержать управляющие символы (в том числе служебный
/// разделитель [`SUB_ID_SEPARATOR`]).
fn validate_client_id_command(id_cmd: &str) -> Result<()> {
    if id_cmd.chars().any(char::is_control) {
        return Err(OpenKkmError::InvalidRequest(
            "IdCommand не должен содержать управляющие символы".into(),
        ));
    }
    Ok(())
}

/// Части составных команд, чей поздний результат относится к родительской команде:
/// суффикс внутреннего идентификатора части и имя родительской команды.
const COMPOSITE_PARTS: [(&str, &str); 2] = [
    ("acq", "RegisterCheck"),
    ("settlement", "CloseShiftWithSettlement"),
];

/// IdCommand записи журнала, к которой относится поздний результат с идентификатором
/// `late_id`, и имя родительской команды (`None` — самостоятельная банковская команда).
fn late_result_target(late_id: &str) -> (&str, Option<&'static str>) {
    for (part, parent) in COMPOSITE_PARTS {
        if let Some(id) = late_id.strip_suffix(sub_command_id("", part).as_str()) {
            return (id, Some(parent));
        }
    }
    (late_id, None)
}

/// Начало текста «исход неизвестен» составной команды закрытия смены, когда смена на ККТ
/// закрыта и неизвестен только исход сверки итогов: лишь такую запись поздний результат
/// сверки делает завершённой.
const SHIFT_CLOSED_SETTLEMENT_UNKNOWN: &str =
    "Смена на ККТ закрыта, исход сверки итогов на банковском терминале неизвестен";

/// Объединяет запись «исход неизвестен» `CloseShiftWithSettlement` с поздним результатом
/// сверки итогов. Если исход закрытия смены не подтверждён, запись остаётся «требуется
/// сверка» — поздний результат лишь дописывается в предупреждение.
fn merge_late_settlement(current: &CommandResponse, late: &CommandResponse) -> CommandResponse {
    let mut resp = current.clone();
    let late_text = if late.status == ExecuteStatus::Ok {
        "сверка итогов выполнена".to_owned()
    } else {
        format!("сверка итогов: {}", late.error)
    };
    if late.indeterminate || !current.error.starts_with(SHIFT_CLOSED_SETTLEMENT_UNKNOWN) {
        resp.warning = format!(
            "Поздний результат терминала: {late_text}. {}",
            current.warning
        )
        .trim()
        .to_owned();
        return resp;
    }
    resp.status = ExecuteStatus::Ok;
    resp.indeterminate = false;
    resp.requires_reconciliation = false;
    resp.error_kind = None;
    resp.error = String::new();
    resp.terminal_id = late.terminal_id.clone().or(resp.terminal_id);
    if late.status == ExecuteStatus::Ok {
        resp.message = "Смена закрыта на ККТ и выполнена сверка итогов на банковском терминале \
                        (результат сверки получен после тайм-аута)"
            .into();
        resp.warning = String::new();
        if let Some(slip) = late.slip.clone().filter(|s| !s.trim().is_empty()) {
            resp.slip = Some(slip);
            resp.warning =
                "Слип сверки итогов получен после тайм-аута и на ККТ не напечатан — он есть в ответе (Slip)"
                    .into();
        }
    } else {
        resp.message = "Смена на ККТ закрыта, но сверка итогов на терминале не удалась".into();
        resp.warning = format!("Ошибка сверки итогов на терминале: {}", late.error);
    }
    resp
}

/// Точный ключ позднего результата: идентификатор операции у драйвера и, для самостоятельной
/// банковской команды, её имя. Устройство задаётся выбором актора в `collect_late_result`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LateResultKey {
    id_command: String,
    command: Option<String>,
}

impl LateResultKey {
    fn matches(&self, late: &CommandResponse) -> bool {
        late.id_command == self.id_command
            && self.command.as_ref().is_none_or(|c| *c == late.command)
    }
}

/// Объединяет запись «исход неизвестен» с поздним результатом терминала.
///
/// Самостоятельная банковская команда (`standalone`) получает фактический ответ терминала.
/// Для `RegisterCheck` с оплатой чек не печатался: одобрение после тайм-аута оставляет
/// «требуется сверка» (деньги списаны, чека нет), явный отказ банка делает исход известным
/// (не списано и не пробито).
fn merge_late_result(
    id_cmd: &str,
    current: &CommandResponse,
    late: CommandResponse,
    standalone: bool,
) -> CommandResponse {
    if standalone {
        let mut resp = late;
        resp.id_command = id_cmd.to_owned();
        if resp.amount.is_none() {
            resp.amount = current.amount;
        }
        // Поздний результат облачной кассы для чека с оплатой картой (`PayByProcessing`):
        // сведения об оплате из записи сохраняются, а отказ в регистрации чека после
        // одобренной оплаты остаётся «требуется сверка» — деньги списаны, чека нет.
        if let Some(proc_res) = current
            .rezult_processing
            .as_deref()
            .filter(|_| current.command == "RegisterCheck" && resp.command == "RegisterCheck")
            .filter(|_| resp.rezult_processing.is_none())
        {
            mirror_processing(&mut resp, proc_res);
            if resp.status != ExecuteStatus::Ok && proc_res.status == ExecuteStatus::Ok {
                resp.requires_reconciliation = true;
                resp.error_kind =
                    Some(openkkm_core::api::ERROR_KIND_RECONCILIATION_REQUIRED.into());
                resp.warning = format!(
                    "ВНИМАНИЕ: оплата по карте прошла (RRN: {}, UniversalID: {}), чек не \
                     зарегистрирован. Выполните возврат или отмену оплаты либо пробейте чек \
                     заново. {}",
                    proc_res.rrn_code, proc_res.universal_id, resp.warning
                )
                .trim()
                .to_owned();
            }
            resp.rezult_processing = Some(Box::new(proc_res.clone()));
        }
        return resp;
    }
    if current.command == "CloseShiftWithSettlement" {
        return merge_late_settlement(current, &late);
    }
    let mut resp = current.clone();
    let proc_res = processing_from_response(&late.command, &late);
    if late.status == ExecuteStatus::Ok {
        resp.mark_indeterminate(format!(
            "Оплата одобрена терминалом после тайм-аута (RRN: {}), чек не пробит — требуется \
             сверка: пробейте чек на эту сумму или выполните отмену оплаты",
            proc_res.rrn_code
        ));
        mirror_processing(&mut resp, &proc_res);
        resp.warning = format!(
            "ВНИМАНИЕ: оплата по карте прошла после тайм-аута (RRN: {}, UniversalID: {}), чек не пробит. \
             Не повторяйте оплату до сверки с терминалом! {}",
            proc_res.rrn_code, proc_res.universal_id, late.warning
        );
    } else if !late.indeterminate {
        resp.status = ExecuteStatus::Error;
        resp.indeterminate = false;
        resp.requires_reconciliation = false;
        resp.error_kind = None;
        resp.error = format!(
            "Эквайринг перед печатью чека: {}. Оплата не прошла, чек не пробит",
            late.error
        );
        resp.message = String::new();
        resp.warning = late.warning.clone();
    } else {
        resp.warning = format!("{} {}", late.warning, late.error).trim().to_owned();
    }
    resp.rezult_processing = Some(Box::new(proc_res));
    resp
}

/// Команды, повтор которых без IdCommand может дать второй чек или второе списание.
fn is_money_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "RegisterCheck"
            | "PayBySbp"
            | "CreateSbpQr"
            | "PayByPaymentCard"
            | "ReturnPaymentByPaymentCard"
            | "CancelPaymentByPaymentCard"
            | "AuthorisationByPaymentCard"
            | "AuthConfirmationByPaymentCard"
            | "CancelAuthorisationByPaymentCard"
            | "EmergencyReversal"
            | "DepositingCash"
            | "PaymentCash"
    )
}

/// Временный (не аппаратный) идентификатор: ещё не прочитан серийный номер/TID/MAC,
/// а в идентификаторе — адрес подключения (`inpas:serial:COM6`, `atol:serial://COM3`,
/// `atol:usb-auto`, `inpas:dualconnector-http-…`). Такой слот можно уточнить на том же транспорте.
fn is_provisional_hardware_id(id: Option<&str>) -> bool {
    let Some(id) = id.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let rest = id.split_once(':').map_or(id, |(_, r)| r);
    rest.contains("://")
        || rest.starts_with("serial:")
        || rest.starts_with("tcp:")
        || rest == "usb-auto"
        || rest.starts_with("dualconnector-http")
}

/// Команды, не меняющие состояние ККТ/терминала: их повтор безопасен.
fn is_read_only_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "DeviceTest"
            | "GetDataKKT"
            | "GetLineLength"
            | "GetCounters"
            | "GetDataCheck"
            | "TransactionDetails"
            | "GetWeight"
            | "GetDataWeight"
            | "ReadBarcode"
            | "GetBarcode"
    )
}

/// Сумма в прямых эквайринговых командах: не NaN, не отрицательная, для оплаты/возврата > 0.
fn validate_acquiring_amount(req: &mut CommandRequest) -> Result<()> {
    let positive_required = matches!(
        req.command.as_str(),
        "PayByPaymentCard"
            | "ReturnPaymentByPaymentCard"
            | "AuthorisationByPaymentCard"
            | "AuthConfirmationByPaymentCard"
    );
    let acquiring = positive_required
        || matches!(
            req.command.as_str(),
            "CancelPaymentByPaymentCard" | "CancelAuthorisationByPaymentCard" | "EmergencyReversal"
        );
    if !acquiring {
        return Ok(());
    }
    match req.amount {
        Some(v) => {
            let k = openkkm_core::money::to_kopecks(v).ok_or_else(|| {
                OpenKkmError::InvalidRequest(
                    "Amount: недопустимая сумма (отрицательная, NaN или бесконечность)".into(),
                )
            })?;
            if positive_required && k == 0 {
                return Err(OpenKkmError::InvalidRequest(
                    "Amount: сумма операции должна быть больше нуля".into(),
                ));
            }
            req.amount = Some(openkkm_core::money::kopecks_to_rub(k));
            Ok(())
        }
        None if positive_required => Err(OpenKkmError::InvalidRequest(
            "Amount: не указана сумма операции".into(),
        )),
        None => Ok(()),
    }
}

/// Ответ «оплата одобрена банком, чек не пробит»: исход операции требует сверки,
/// повтор с новым IdCommand запрещён (второе списание). Данные оплаты возвращаются
/// и в `RezultProcessing`, и в полях верхнего уровня.
fn approved_without_check(
    command: &str,
    id_cmd: &str,
    num_device: u32,
    reason: String,
    proc_res: ProcessingResult,
) -> CommandResponse {
    let mut resp = CommandResponse::error(command, id_cmd, num_device, ExecuteStatus::Error, "");
    resp.mark_indeterminate(reason);
    mirror_processing(&mut resp, &proc_res);
    resp.rezult_processing = Some(Box::new(proc_res));
    resp
}

fn mirror_processing(resp: &mut CommandResponse, proc_res: &ProcessingResult) {
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_owned());
    resp.universal_id = non_empty(&proc_res.universal_id).or(resp.universal_id.take());
    resp.rrn_code = non_empty(&proc_res.rrn_code).or(resp.rrn_code.take());
    resp.authorization_code =
        non_empty(&proc_res.authorization_code).or(resp.authorization_code.take());
    resp.card_number = non_empty(&proc_res.card_number).or(resp.card_number.take());
    resp.receipt_number = non_empty(&proc_res.receipt_number).or(resp.receipt_number.take());
    resp.terminal_id = non_empty(&proc_res.terminal_id).or(resp.terminal_id.take());
    resp.slip = non_empty(&proc_res.slip).or(resp.slip.take());
}

/// Предельная длина (в байтах UTF-8) идентификатора безналичной оплаты (тег 1237: RRN,
/// идентификатор операции СБП), подставляемого из одобренной оплаты.
const NON_CASH_ID_MAX: usize = 64;
/// Предельные длины кода авторизации и идентификатора терминала в теге 1238.
const NON_CASH_AUTH_MAX: usize = 32;
const NON_CASH_TID_MAX: usize = 32;

/// Значение реквизита оплаты для документа: без управляющих символов, кавычек и обратной
/// косой черты (их сериализация длиннее самого символа), не длиннее `max` байт UTF-8.
fn clip_payment_field(value: &str, max: usize) -> String {
    let mut out = String::new();
    for c in value
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\\'))
    {
        if out.len() + c.len_utf8() > max {
            tracing::warn!(
                max,
                "Реквизит одобренной оплаты длиннее допустимого — урезан"
            );
            break;
        }
        out.push(c);
    }
    out
}

/// Детализация безналичной оплаты (теги 1234–1238) из одобренной оплаты. Длина реквизитов
/// ограничена, поэтому заглушка максимального размера ([`reserved_non_cash_detail`]) при
/// проверке чека до оплаты не меньше фактической детализации после одобрения.
fn approved_non_cash_detail(proc_res: &ProcessingResult, sbp: bool) -> NonCashPaymentDetail {
    let rrn = clip_payment_field(&proc_res.rrn_code, NON_CASH_ID_MAX);
    let auth = clip_payment_field(&proc_res.authorization_code, NON_CASH_AUTH_MAX);
    let tid = clip_payment_field(&proc_res.terminal_id, NON_CASH_TID_MAX);
    let mut add_parts = Vec::new();
    if !auth.is_empty() {
        add_parts.push(format!("AUTH={auth}"));
    }
    if !tid.is_empty() {
        add_parts.push(format!("TID={tid}"));
    }
    NonCashPaymentDetail {
        sum: proc_res.amount,
        method: if sbp { 2 } else { 1 },
        id: (!rrn.is_empty()).then_some(rrn),
        additional_info: (!add_parts.is_empty()).then(|| add_parts.join(" ")),
    }
}

/// Заглушка детализации оплаты максимального размера для проверки чека драйвером ККТ до
/// оплаты: те же поля, что подставляются после одобрения, с предельными длинами.
fn reserved_non_cash_detail(amount: f64, sbp: bool) -> NonCashPaymentDetail {
    let filler = |n: usize| "9".repeat(n);
    approved_non_cash_detail(
        &ProcessingResult {
            amount,
            rrn_code: filler(NON_CASH_ID_MAX),
            authorization_code: filler(NON_CASH_AUTH_MAX),
            terminal_id: filler(NON_CASH_TID_MAX),
            ..Default::default()
        },
        sbp,
    )
}

/// Варианты чека для проверки драйвером ККТ до эквайринга — те, что могут быть отправлены
/// после одобрения. Состав тега 1234 собирается
/// [`openkkm_core::digital_ruble::finalize_details`] — той же функцией, что и после оплаты, —
/// с заглушкой записи терминала максимального размера и в строгом режиме: чек с цифровым
/// рублём и неполным составом (нет записи об оплате, нет тега 1237) отклоняется до списания
/// денег. При оплате через терминал проверяется и вариант без тега 1234: терминал может
/// одобрить оплату без RRN, и тогда сведения не передаются (тег 1237 обязателен).
fn receipt_probes(
    req: &CommandRequest,
    will_acquire: bool,
    electronic_total: f64,
) -> Result<Vec<CommandRequest>> {
    let mut probe = req.clone();
    let terminal = will_acquire.then(|| {
        reserved_non_cash_detail(
            req.electronic_payment.unwrap_or_default(),
            req.on_sbp == Some(true),
        )
    });
    openkkm_core::digital_ruble::finalize_details(
        &mut probe,
        terminal,
        kopecks(electronic_total)?,
        true,
    )?;
    probe.electronic_payment = Some(electronic_total);
    probe.cash_less_type1 = None;
    probe.cash_less_type2 = None;
    probe.cash_less_type3 = None;
    let mut probes = Vec::with_capacity(2);
    if will_acquire && probe.non_cash_payments.is_some() {
        let mut without = probe.clone();
        without.non_cash_payments = None;
        probes.push(without);
    }
    probes.push(probe);
    Ok(probes)
}

/// Текст блокировки разрешительным режимом для телеметрии: без названия товара.
fn permit_block_telemetry_message(reason: &str) -> String {
    format!("Разрешительный режим ЧЗ заблокировал продажу позиции: {reason}")
}

fn add_amount(a: i64, b: i64) -> Result<i64> {
    a.checked_add(b)
        .ok_or_else(|| OpenKkmError::InvalidRequest("Переполнение суммы чека".into()))
}

fn sum_amounts(values: &[Option<f64>]) -> Result<i64> {
    values
        .iter()
        .flatten()
        .try_fold(0, |sum, &v| add_amount(sum, kopecks(v)?))
}

/// Возвращает общую безналичную сумму для ККТ. Терминал проводит только ElectronicPayment.
fn validate_receipt(req: &mut CommandRequest) -> Result<f64> {
    let kind = req.type_check.unwrap_or_default();
    if !matches!(kind, 0..=3 | 10..=13) {
        return Err(OpenKkmError::InvalidRequest("Неизвестный TypeCheck".into()));
    }
    if req
        .check_props
        .iter()
        .flatten()
        .any(|p| p.teg == 1125 && matches!(p.prop.trim(), "1" | "true"))
    {
        req.internet_mode = Some(true);
    }
    if req.internet_mode == Some(true)
        && [&req.place_market, &req.client_address]
            .iter()
            .any(|v| v.as_deref().is_none_or(|s| s.trim().is_empty()))
    {
        return Err(OpenKkmError::InvalidRequest(
            "Для интернет-чека обязательны PlaceMarket (1187) и ClientAddress (1008)".into(),
        ));
    }
    let mut total = 0;
    let mut has_items = false;
    for item in req
        .check_strings
        .iter_mut()
        .flatten()
        .filter_map(|line| line.register.as_mut())
    {
        has_items = true;
        if !item.quantity.is_finite() || item.quantity <= 0.0 {
            return Err(OpenKkmError::InvalidRequest(
                "Количество должно быть положительным".into(),
            ));
        }
        if !matches!(
            item.tax.unwrap_or(-1),
            -1 | 0 | 5 | 7 | 10 | 18 | 20 | 22 | 105 | 107 | 110 | 118 | 120 | 122
        ) {
            return Err(OpenKkmError::InvalidRequest(
                "Неизвестная ставка НДС".into(),
            ));
        }
        kopecks(item.price)?;
        let amount = if item.amount == 0.0 {
            let gross = openkkm_core::money::line_kopecks(item.quantity, item.price)
                .ok_or_else(|| OpenKkmError::InvalidRequest("Недопустимая сумма позиции".into()))?;
            let discount = kopecks(item.skidka.unwrap_or_default())?;
            if discount > gross {
                return Err(OpenKkmError::InvalidRequest(
                    "Скидка превышает сумму позиции".into(),
                ));
            }
            gross - discount
        } else {
            kopecks(item.amount)?
        };
        item.amount = amount as f64 / 100.0;
        total = add_amount(total, amount)?;
    }
    if !has_items {
        if matches!(kind, 2 | 3 | 12 | 13) {
            total = sum_amounts(&[
                req.sum_tax_none,
                req.sum_tax0,
                req.sum_tax5,
                req.sum_tax7,
                req.sum_tax10,
                req.sum_tax18,
                req.sum_tax20,
                req.sum_tax22,
                req.sum_tax105,
                req.sum_tax107,
                req.sum_tax110,
                req.sum_tax118,
                req.sum_tax120,
                req.sum_tax122,
            ])?;
        }
        if total == 0 {
            return Err(OpenKkmError::InvalidRequest(
                "Нет позиций чека или сумм коррекции".into(),
            ));
        }
    }
    let electronic = sum_amounts(&[
        req.electronic_payment,
        req.cash_less_type1,
        req.cash_less_type2,
        req.cash_less_type3,
        req.digital_ruble,
    ])?;
    let non_cash = add_amount(
        electronic,
        sum_amounts(&[req.advance_payment, req.credit, req.cash_provision])?,
    )?;
    if non_cash > total {
        return Err(OpenKkmError::InvalidRequest(
            "Сумма безналичных оплат и зачётов превышает сумму чека".into(),
        ));
    }
    if add_amount(non_cash, kopecks(req.cash.unwrap_or_default())?)? < total {
        return Err(OpenKkmError::InvalidRequest(
            "Недостаточная сумма оплаты".into(),
        ));
    }
    if let Some(value) = &mut req.electronic_payment {
        *value = kopecks(*value)? as f64 / 100.0;
    }
    // PAY-02: цифровой рубль входит в тег 1081; сведения 1234/1235 и тег 1212 проверяются
    // до эквайринга и до обращения к ККТ.
    openkkm_core::digital_ruble::validate(req, electronic)?;
    openkkm_core::requirements_2027::validate(req)?;
    Ok(electronic as f64 / 100.0)
}

enum ActorMsg {
    Execute {
        request: Box<CommandRequest>,
        reply: oneshot::Sender<Result<CommandResponse>>,
    },
    SetEnabled {
        enabled: bool,
        reply: oneshot::Sender<()>,
    },
    /// Проверка готовности к фискальному документу драйвером (до эквайринга): сборка
    /// документа и проверки устройства, которые драйвер выполнил бы перед его отправкой.
    Validate {
        request: Box<CommandRequest>,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Force-close stale connection and re-run `driver.init()`, returning the real result.
    Reconnect(oneshot::Sender<Result<()>>),
    /// Перезапуск связи с терминалом: закрыть соединение и не открывать его, пока не придёт
    /// [`ActorMsg::Resume`] с тем же `lease_id` или не закроется `lease` (команды в это время
    /// отклоняются). Отказ, если на устройстве идёт операция, уже идёт другая приостановка
    /// или `lease` уже закрыт (вызывающий не дождался ответа).
    Suspend {
        lease_id: u64,
        lease: oneshot::Receiver<()>,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Завершение перезапуска связи: снять приостановку `lease_id` и переподключиться
    /// (как `Reconnect`). Повтор и чужой `lease_id` ничего не делают (ответ `Ok`).
    Resume {
        lease_id: u64,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Приостановка `lease_id` больше никем не удерживается (сообщение отправляет сам
    /// актор): снять её, если она ещё действует.
    LeaseEnded { lease_id: u64 },
    /// Переподключение внутри актора (из `Reconnect`/`Resume`/`LeaseEnded`).
    Relink(Option<oneshot::Sender<Result<()>>>),
    /// Поздний результат операции с точным ключом (см.
    /// [`DeviceDriver::take_late_result`]); прочие поздние результаты остаются у актора.
    TakeLateResult {
        key: LateResultKey,
        reply: oneshot::Sender<Option<CommandResponse>>,
    },
    /// Остановка актора: `started` — актор взялся за остановку (текущая команда завершена),
    /// `done` — соединение закрыто.
    Shutdown {
        started: oneshot::Sender<()>,
        done: oneshot::Sender<()>,
    },
}

/// Сколько ждать подтверждения остановки после того, как актор за неё взялся (сверх ожидания
/// фоновой операции на устройстве): зависший драйвер (например, `Done()` библиотеки терминала)
/// не должен останавливать сервер навсегда.
const SHUTDOWN_ACK_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(1500)
} else {
    Duration::from_secs(15)
};
/// Предел закрытия соединения драйвером при остановке актора.
const SHUTDOWN_RESET_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(10)
};

async fn stop_actor_and_wait(tx: &mpsc::Sender<ActorMsg>) -> Result<()> {
    stop_actor_within(tx, IN_FLIGHT_SHUTDOWN_WAIT + SHUTDOWN_ACK_TIMEOUT).await
}

/// Останавливает актор и ждёт подтверждения. Ожидание очереди (актор дорабатывает текущую
/// команду) не ограничивается: команда ограничена своим тайм-аутом, а прерывать её нельзя.
/// После того как актор взялся за остановку, подтверждение ждём не дольше `limit`.
async fn stop_actor_within(tx: &mpsc::Sender<ActorMsg>, limit: Duration) -> Result<()> {
    let (started_tx, started_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    let msg = ActorMsg::Shutdown {
        started: started_tx,
        done: done_tx,
    };
    if tx.send(msg).await.is_err() {
        return Ok(());
    }
    if started_rx.await.is_err() {
        // Актор завершился, не взявшись за остановку.
        tx.closed().await;
        return Ok(());
    }
    let wait = async {
        done_rx
            .await
            .map_err(|_| OpenKkmError::DeviceInactive("Не подтверждено закрытие порта".into()))?;
        tx.closed().await;
        Ok(())
    };
    match tokio::time::timeout(limit, wait).await {
        Ok(res) => res,
        Err(_) => {
            tracing::error!(
                limit_secs = limit.as_secs_f64(),
                "Устройство не подтвердило остановку в срок (драйвер завис при закрытии соединения) — продолжаем без него"
            );
            Err(OpenKkmError::DeviceInactive(format!(
                "Устройство не подтвердило закрытие соединения за {} с",
                limit.as_secs()
            )))
        }
    }
}

/// Останавливает актор при завершении сервера: отправка `Shutdown`, ожидание `started`
/// (актор дорабатывает текущую команду) и `done` ограничены общим крайним сроком.
/// Зависшая или долгая команда не блокирует остановку сервера: по истечении срока —
/// запись в журнал и остановка продолжается без этого устройства (незавершённая команда
/// после перезапуска восстановится из журнала как «исход неизвестен»).
async fn stop_actor_until(
    tx: &mpsc::Sender<ActorMsg>,
    num: u32,
    deadline: tokio::time::Instant,
) -> Result<()> {
    let stop = async {
        let (started_tx, started_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        let msg = ActorMsg::Shutdown {
            started: started_tx,
            done: done_tx,
        };
        if tx.send(msg).await.is_err() {
            return Ok(());
        }
        if started_rx.await.is_err() {
            tx.closed().await;
            return Ok(());
        }
        done_rx
            .await
            .map_err(|_| OpenKkmError::DeviceInactive("Не подтверждено закрытие порта".into()))?;
        tx.closed().await;
        Ok(())
    };
    match tokio::time::timeout_at(deadline, stop).await {
        Ok(res) => res,
        Err(_) => {
            tracing::error!(
                num_device = num,
                "Устройство не остановилось в срок остановки сервера (команда выполняется или драйвер завис) — остановка продолжается без него"
            );
            Err(OpenKkmError::DeviceInactive(format!(
                "Устройство №{num} не остановилось в срок остановки сервера"
            )))
        }
    }
}

struct DeviceHandle {
    config: DeviceConfig,
    /// Поколение экземпляра актора: замена устройства в слоте даёт новое значение.
    generation: u64,
    tx: mpsc::Sender<ActorMsg>,
    shift_closed: Arc<std::sync::atomic::AtomicBool>,
    status_rx: watch::Receiver<DeviceStatusSnapshot>,
    /// На устройстве идёт операция, которую сервер уже не ждёт
    /// ([`DeviceDriver::operation_in_flight`]), например оплата на PIN-pad после тайм-аута.
    in_flight: Arc<std::sync::atomic::AtomicBool>,
}

/// Период опроса драйвера, пока на устройстве идёт фоновая операция.
const IN_FLIGHT_POLL: Duration = Duration::from_secs(1);

/// Сколько перезапуск связи ждёт ответа актора на приостановку (закрытие соединения).
/// Не дождался — приостановка удаляется, актор её игнорирует или сразу снимает.
const LINK_SUSPEND_REPLY_LIMIT: Duration = Duration::from_secs(20);
/// Сколько ждать переподключения устройства после перезапуска связи.
const LINK_RESUME_REPLY_LIMIT: Duration = Duration::from_secs(90);

/// Сколько остановка сервера ждёт завершения фоновых операций на устройствах.
const IN_FLIGHT_SHUTDOWN_WAIT: Duration = Duration::from_secs(10);
/// Сколько штатная остановка сервера ждёт завершения уже принятых команд (оплата на
/// PIN-pad с вводом ПИН-кода и последующий чек). Юнит systemd даёт процессу больше
/// (`TimeoutStopSec=330`), чтобы остановка не прерывалась принудительно.
pub const SHUTDOWN_DRAIN_LIMIT: Duration = Duration::from_secs(300);
/// Как часто остановка пишет в журнал, чего она ждёт.
pub const SHUTDOWN_DRAIN_LOG_EVERY: Duration = Duration::from_secs(10);
/// Период проверки завершения команд при остановке.
const SHUTDOWN_DRAIN_POLL: Duration = Duration::from_millis(50);

/// Незавершённая работа, которой ждёт остановка сервера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingWork {
    /// Команды, прошедшие барьер приёма.
    entered: usize,
    /// Меняющие состояние команды (включая асинхронные).
    active: usize,
    /// Команды, переданные акторам устройств.
    on_devices: usize,
    /// Устройства с фоновой операцией.
    in_flight: usize,
}

impl PendingWork {
    fn is_idle(&self) -> bool {
        self.entered == 0 && self.active == 0 && self.on_devices == 0 && self.in_flight == 0
    }
}

impl std::fmt::Display for PendingWork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "принято команд: {}, меняющих состояние: {}, у устройств: {}, фоновых операций: {}",
            self.entered, self.active, self.on_devices, self.in_flight
        )
    }
}

/// Период проверки операции на устройстве, пока актор ждёт её завершения перед остановкой.
const SHUTDOWN_IN_FLIGHT_POLL: Duration = Duration::from_millis(100);

/// Записывает поздний результат в журнал команд, объединяя его с записью «исход неизвестен»
/// (так же, как это делает GetRezult). Возвращает итоговый ответ.
async fn apply_late_result(
    store: &CommandStore,
    audit: &AuditLogger,
    id_cmd: &str,
    current: &CommandResponse,
    late: CommandResponse,
    standalone: bool,
) -> CommandResponse {
    let mut merged = merge_late_result(id_cmd, current, late, standalone);
    audit.log_system(
        "WARN",
        &format!(
            "Получен поздний результат операции IdCommand={id_cmd} (статус {:?})",
            merged.status
        ),
    );
    if let Err(e) = store.update(id_cmd, merged.clone()).await {
        merged.requires_reconciliation = true;
        merged.warning = format!(
            "Не удалось сохранить поздний результат в журнале. Требуется сверка: {e}. {}",
            merged.warning
        );
        if let Err(e) = store.publish_unpersisted(id_cmd, merged.clone()).await {
            tracing::error!(%e, "Не удалось опубликовать поздний результат в памяти");
        }
    }
    merged
}

/// Итог попытки записать поздний результат в журнал команд.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LatePersist {
    /// Записан в журнал.
    Applied,
    /// Запись команды есть, но ещё в состоянии «выполняется» (исход «неизвестен» ещё не
    /// записан): результат остаётся у актора, попытка повторяется при следующем опросе.
    Pending,
    /// Подходящей записи нет.
    NoRecord,
}

/// Поздний результат, собранный актором устройства `num`, сразу записывается в журнал
/// команды, к которой он относится (оплата в составе чека — `X␟acq` → запись `X`), если её
/// исход ещё неизвестен.
#[cfg(test)]
async fn persist_late_result(
    store: &CommandStore,
    audit: &AuditLogger,
    num: u32,
    late: &CommandResponse,
) -> bool {
    try_persist_late_result(store, audit, num, late).await == LatePersist::Applied
}

async fn try_persist_late_result(
    store: &CommandStore,
    audit: &AuditLogger,
    num: u32,
    late: &CommandResponse,
) -> LatePersist {
    let (id_cmd, parent) = late_result_target(&late.id_command);
    let standalone = parent.is_none();
    let Some(rec) = store.get(id_cmd) else {
        return LatePersist::NoRecord;
    };
    let current = rec.response;
    let same_command = match parent {
        None => current.command == late.command && current.num_device == num,
        Some(parent) => current.command == parent,
    };
    if !same_command {
        return LatePersist::NoRecord;
    }
    if !current.indeterminate {
        // Терминал завершил операцию раньше, чем в журнал записан «исход неизвестен»:
        // запись ещё «выполняется» — повторим, когда исполнитель запишет итог.
        return if matches!(rec.status, ExecuteStatus::Run | ExecuteStatus::NotRun) {
            LatePersist::Pending
        } else {
            LatePersist::NoRecord
        };
    }
    apply_late_result(store, audit, id_cmd, &current, late.clone(), standalone).await;
    LatePersist::Applied
}

/// Переносит поздние результаты драйвера в хранилище актора и сразу записывает в журнал
/// команд те, чья запись уже есть: результат не теряется при остановке или замене устройства.
/// `true` — есть результаты, ждущие записи «исход неизвестен» (актор повторит попытку).
async fn stash_late_results(
    num: u32,
    driver: &mut dyn DeviceDriver,
    late_stash: &mut Vec<CommandResponse>,
    store: &CommandStore,
    audit: &AuditLogger,
) -> bool {
    while let Some(late) = driver.take_late_result() {
        tracing::warn!(
            num_device = num,
            cmd = %late.command,
            id_command = %late.id_command,
            status = ?late.status,
            "Поздний результат операции после тайм-аута"
        );
        late_stash.push(late);
    }
    let mut pending = false;
    for late in std::mem::take(late_stash) {
        match try_persist_late_result(store, audit, num, &late).await {
            LatePersist::Applied => {}
            LatePersist::Pending => {
                pending = true;
                late_stash.push(late);
            }
            LatePersist::NoRecord => late_stash.push(late),
        }
    }
    if late_stash.len() > LATE_RESULT_STASH_LIMIT {
        let extra = late_stash.len() - LATE_RESULT_STASH_LIMIT;
        late_stash.drain(..extra);
    }
    pending
}

/// Включён ли автозапуск по записи, прочитанной из ОС (как в `autostart::check_autostart`):
/// включённый юнит systemd; на Windows — значение HKCU Run, все файлы которого на месте
/// (неисправная запись — «отключён», включение её восстанавливает) и которое не отключено в
/// Диспетчере задач; на Linux — файл XDG Autostart.
fn autostart_active(s: &crate::autostart::AutostartSnapshot) -> bool {
    autostart_active_on(s, cfg!(windows))
}

fn autostart_active_on(s: &crate::autostart::AutostartSnapshot, windows: bool) -> bool {
    s.systemd_enabled == Some(true)
        || if windows {
            s.entry.is_some() && s.launches && !s.disabled_by_windows
        } else {
            s.file.is_some()
        }
}

/// Central supervisor coordinating per-device actors, idempotency journal,
/// Permit Mode (Честный ЗНАК), and dynamic configuration persistence.
pub struct DeviceManager {
    sbp: tokio::sync::Mutex<sbp::Sessions>,
    config_path: Option<PathBuf>,
    config: RwLock<AppConfig>,
    lifecycle: Arc<RwLock<()>>,
    allow_emulator: bool,
    actors: DashMap<u32, DeviceHandle>,
    store: Arc<CommandStore>,
    permit_client: PermitRegimClient,
    telemetry: TelemetryReporter,
    audit: Arc<AuditLogger>,
    events_tx: broadcast::Sender<LiveServerEvent>,
    /// Сервер останавливается: длительные HTTP-потоки (SSE) завершаются по этому сигналу,
    /// чтобы graceful shutdown дошёл до остановки устройств.
    stopping_tx: watch::Sender<bool>,
    discovery_lock: tokio::sync::Mutex<()>,
    /// Отпечаток запроса без IdCommand → резерв сгенерированного IdCommand.
    auto_ids: DashMap<String, AutoIdSlot>,
    /// Окно распознавания повтора денежной команды без IdCommand (`server.auto_id_dedup_window_secs`).
    auto_id_dedup_window: Duration,
    /// Повтор завершённой денежной операции по карте без IdCommand в окне возвращает
    /// сохранённый результат (`server.dedup_completed_without_id`).
    dedup_completed_without_id: bool,
    /// Ожидание завершения команд перед OnOffUnut (`server.lifecycle_lock_timeout_ms`).
    lifecycle_lock_timeout: Duration,
    /// Предельное время ответа `execute_command`, мс (`EXECUTE_RESPONSE_DEADLINE_SECS`;
    /// в тестах уменьшается).
    execute_deadline_ms: std::sync::atomic::AtomicU64,
    /// Сохранение и применение настроек разрешительного режима выполняются по одному:
    /// иначе параллельные сохранения применились бы в обратном порядке.
    permit_save_lock: tokio::sync::Mutex<()>,
    /// Число выполняющихся команд, меняющих состояние ККТ/терминала.
    active_commands: Arc<std::sync::atomic::AtomicUsize>,
    /// Слот → число команд, переданных актору и ещё не завершённых.
    busy_devices: Arc<DashMap<u32, usize>>,
    /// Слоты, на которых сейчас выполняется перезапуск связи с терминалом.
    link_restarts: LinkRestartSet,
    /// Настройки безопасности сохранены через Web UI в этом сеансе: пара логин/пароль
    /// конфигурации (в том числе пустая) действует вместо стартовой.
    security_updated: std::sync::atomic::AtomicBool,
    started_at: DateTime<Utc>,
    /// Токен, которым новый экземпляр просит этот освободить порт (`X-OpenKKM-Takeover`).
    takeover_token: std::sync::OnceLock<crate::service::TakeoverToken>,
    /// Работающее автообновление: сохранённые настройки `[updater]` применяются к нему
    /// сразу после записи конфигурации (единый источник истины — конфигурация).
    updater: std::sync::OnceLock<Arc<crate::updater::AutoUpdater>>,
    /// Отправка «пульса» на сервер парка (FLT-01), если сервер запущен.
    /// Сменяется при изменении настроек из веб-интерфейса ([`DeviceManager::save_fleet`]).
    fleet: std::sync::Mutex<Option<Arc<crate::fleet::FleetAgent>>>,
    /// Сигнал остановки сервера для задачи отправки «пульса» (задаётся при запуске).
    fleet_shutdown: std::sync::OnceLock<watch::Receiver<bool>>,
    /// Сериализует изменения `[fleet]`: сохранение и перезапуск отправки — одной операцией.
    fleet_lock: tokio::sync::Mutex<()>,
    /// Подмена операций автозапуска (тесты); не задана — автозапуск системы.
    autostart_ops: std::sync::OnceLock<Arc<dyn crate::autostart::AutostartOps>>,
    /// Сериализует изменения автозапуска целиком: снимок → изменение ОС → сохранение
    /// конфигурации → откат. Берётся первым, до блокировки конфигурации.
    autostart_lock: tokio::sync::Mutex<()>,
    /// Ссылка на себя: изменение набора устройств выполняется в отдельной задаче
    /// (см. [`DeviceManager::run_detached`]).
    /// Каталог данных (`server.data_dir`), `None` — данные не сохраняются (тесты).
    data_dir: Option<PathBuf>,
    /// Идентификатор установки для `external_id` облачной кассы АТОЛ Онлайн: читается
    /// из каталога данных (или создаётся) при первом запуске такого устройства.
    atol_online_installation: std::sync::Mutex<Option<String>>,
    self_ref: std::sync::Weak<DeviceManager>,
    /// Правила и ограничение частоты диагностических снимков телеметрии.
    diag_limiter: std::sync::Mutex<crate::diag_snapshot::DiagRateLimiter>,
    /// Проверка COM-порта ручной диагностикой (подменяется в тестах).
    com_probe: std::sync::OnceLock<crate::diagnostics::ComProbe>,
}

impl DeviceManager {
    pub fn new(config: AppConfig, config_path: Option<PathBuf>) -> Result<Arc<Self>> {
        let wal_path = if config.server.data_dir.is_empty() {
            None
        } else {
            Some(PathBuf::from(&config.server.data_dir).join("commands_wal.jsonl"))
        };
        let history = config.server.max_command_history;
        let store = Arc::new(CommandStore::open_with_retention(
            wal_path,
            history,
            history.max(config.server.min_dedup_retention),
        )?);
        let permit_client = PermitRegimClient::new(config.permit_regim.clone());
        let telemetry = TelemetryReporter::new(&config.telemetry);
        let audit = Arc::new(AuditLogger::open(&config.server.data_dir));
        let (events_tx, _) = broadcast::channel(128);
        let auto_id_dedup_window = Duration::from_secs(config.server.auto_id_dedup_window_secs);
        let dedup_completed_without_id = config.server.dedup_completed_without_id;
        let auto_ids = restore_auto_ids(&store, auto_id_dedup_window);

        let data_dir =
            (!config.server.data_dir.is_empty()).then(|| PathBuf::from(&config.server.data_dir));
        let mgr = Arc::new_cyclic(|self_ref| Self {
            data_dir,
            atol_online_installation: std::sync::Mutex::new(None),
            self_ref: self_ref.clone(),
            diag_limiter: std::sync::Mutex::new(Default::default()),
            com_probe: std::sync::OnceLock::new(),
            config_path,
            config: RwLock::new(config.clone()),
            lifecycle: Arc::new(RwLock::new(())),
            allow_emulator: config.server.allow_emulator,
            actors: DashMap::new(),
            store,
            permit_client,
            telemetry,
            audit,
            sbp: Default::default(),
            events_tx,
            stopping_tx: watch::channel(false).0,
            discovery_lock: tokio::sync::Mutex::new(()),
            auto_ids,
            auto_id_dedup_window,
            dedup_completed_without_id,
            lifecycle_lock_timeout: Duration::from_millis(config.server.lifecycle_lock_timeout_ms),
            execute_deadline_ms: std::sync::atomic::AtomicU64::new(
                EXECUTE_RESPONSE_DEADLINE_SECS * 1000,
            ),
            permit_save_lock: tokio::sync::Mutex::new(()),
            active_commands: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            busy_devices: Arc::new(DashMap::new()),
            link_restarts: Arc::default(),
            security_updated: std::sync::atomic::AtomicBool::new(false),
            started_at: Utc::now(),
            takeover_token: std::sync::OnceLock::new(),
            updater: std::sync::OnceLock::new(),
            fleet: std::sync::Mutex::new(None),
            fleet_shutdown: std::sync::OnceLock::new(),
            fleet_lock: tokio::sync::Mutex::new(()),
            autostart_ops: std::sync::OnceLock::new(),
            autostart_lock: tokio::sync::Mutex::new(()),
        });

        for dev in config.devices {
            if let Err(e) = mgr.spawn_device_actor(dev.clone()) {
                tracing::error!(
                    num_device = dev.num_device,
                    name = %dev.name,
                    error = %e,
                    "Failed to spawn device actor"
                );
            }
        }
        mgr.telemetry.attach_manager(Arc::downgrade(&mgr));
        Ok(mgr)
    }

    /// Постоянный идентификатор установки для облачной кассы АТОЛ Онлайн
    /// (`<data_dir>/atol_online_installation_id`, рядом с журналом команд).
    fn atol_online_installation_id(&self) -> Result<String> {
        let mut slot = self
            .atol_online_installation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(id) = slot.as_ref() {
            return Ok(id.clone());
        }
        let id = match &self.data_dir {
            Some(dir) => openkkm_driver_atol_online::installation::load_or_create(dir)?,
            None => {
                tracing::warn!(
                    "Каталог данных не задан: идентификатор установки для АТОЛ Онлайн действует \
                     только до перезапуска"
                );
                openkkm_driver_atol_online::installation::ephemeral()?
            }
        };
        *slot = Some(id.clone());
        Ok(id)
    }

    fn build_driver(&self, cfg: DeviceConfig) -> Result<Box<dyn DeviceDriver>> {
        match cfg.kind {
            DeviceKind::KktEmulator => Ok(Box::new(KktEmulatorDriver::new(cfg))),
            DeviceKind::GateEmulator => Ok(Box::new(GateEmulatorDriver::new(cfg))),
            DeviceKind::Atol5 => Ok(Box::new(Atol5Driver::auto(cfg)?)),
            DeviceKind::AtolOnline => {
                let installation = self.atol_online_installation_id()?;
                Ok(Box::new(AtolOnlineDriver::new(cfg, &installation)?))
            }
            DeviceKind::DreamkasPirit => {
                let mut cfg = cfg;
                match &mut cfg.transport {
                    TransportConfig::Serial { baud_rate, .. } => {
                        if let Some(settings) = &cfg.dreamkas {
                            *baud_rate = settings.baud_rate;
                        } else if *baud_rate == 115_200 {
                            // Общее значение по умолчанию для COM отличается от Пирит.
                            *baud_rate = openkkm_core::config::DreamkasConfig::default().baud_rate;
                        }
                    }
                    TransportConfig::Tcp { .. } => {}
                    _ => {
                        return Err(OpenKkmError::InvalidRequest(
                            "Пирит требует COM или TCP".into(),
                        ))
                    }
                }
                let transport = build_transport(&cfg.transport)?;
                Ok(Box::new(openkkm_driver_dreamkas::DreamkasDriver::new(
                    cfg, transport,
                )))
            }
            DeviceKind::ShtrihM => {
                let transport = build_transport(&cfg.transport)?;
                Ok(Box::new(ShtrihDriver::new(cfg, transport)))
            }
            DeviceKind::InpasSmartSale => match &cfg.transport {
                TransportConfig::Http { url, .. } => {
                    let url_clone = url.clone();
                    Ok(Box::new(InpasDriver::new_dualconnector_http(
                        cfg, url_clone,
                    )?))
                }
                TransportConfig::DualConnectorDll { dll_path, .. } => {
                    let path_clone = dll_path.clone();
                    Ok(Box::new(InpasDriver::new_dualconnector_dll(
                        cfg, path_clone,
                    )?))
                }
                _ => {
                    let transport = build_transport(&cfg.transport)?;
                    Ok(Box::new(InpasDriver::new(cfg, transport)))
                }
            },
            DeviceKind::SberbankPilot => Ok(Box::new(SberbankDriver::new(cfg))),
            DeviceKind::Scale => {
                let transport = build_transport(&cfg.transport)?;
                Ok(Box::new(ScaleDriver::new(cfg, transport)))
            }
            DeviceKind::BarcodeScanner => {
                let transport = build_transport(&cfg.transport)?;
                Ok(Box::new(BarcodeScannerDriver::new(
                    cfg,
                    transport,
                    self.events_tx.clone(),
                )))
            }
        }
    }

    fn spawn_device_actor(&self, cfg: DeviceConfig) -> Result<()> {
        if self.actors.contains_key(&cfg.num_device) {
            return Err(OpenKkmError::Conflict("Номер устройства уже занят".into()));
        }
        let driver = self.build_driver(cfg.clone())?;
        self.spawn_actor_with_driver(cfg, driver)
    }

    pub(crate) fn spawn_actor_with_driver(
        &self,
        cfg: DeviceConfig,
        mut driver: Box<dyn DeviceDriver>,
    ) -> Result<()> {
        if self.actors.contains_key(&cfg.num_device) {
            return Err(OpenKkmError::Conflict("Номер устройства уже занят".into()));
        }
        let shift_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed = shift_closed.clone();
        let initial_health = if cfg.enabled {
            DeviceHealth::Offline
        } else {
            DeviceHealth::Disabled
        };
        let initial_snap = DeviceStatusSnapshot {
            num_device: cfg.num_device,
            id_device: cfg.id_device.clone(),
            name: cfg.name.clone(),
            health: initial_health,
            last_error: None,
            last_ok_at: None,
            total_commands: 0,
            failed_commands: 0,
            unit_info: driver.list_item(false),
        };

        let (tx, mut rx) = mpsc::channel::<ActorMsg>(256);
        // Слабая ссылка: снятие приостановки по закрытию аренды не держит актор живым.
        let self_tx = tx.downgrade();
        let generation = next_link_id();
        let (status_tx, status_rx) = watch::channel(initial_snap);
        let in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let busy_flag = Arc::clone(&in_flight);

        let num = cfg.num_device;
        let kind_label = format!("{:?}", cfg.kind);
        let idle_close_secs = cfg.atol.as_ref().map(|a| a.idle_close_secs).unwrap_or(0);
        let mut enabled = cfg.enabled;
        let telemetry = self.telemetry.clone();
        let mgr_weak = self.self_ref.clone();
        let store = Arc::clone(&self.store);
        let audit = Arc::clone(&self.audit);
        let shutdown_wait = IN_FLIGHT_SHUTDOWN_WAIT;

        tokio::spawn(async move {
            let mut total_commands = 0u64;
            let mut failed_commands = 0u64;
            let mut last_error: Option<String> = None;
            let mut last_ok_at: Option<DateTime<Utc>> = None;
            let mut health = initial_health;
            let mut late_stash: Vec<CommandResponse> = Vec::new();
            // В хранилище есть поздние результаты, ждущие записи «исход неизвестен» в журнал.
            let mut late_pending = false;
            // Идёт перезапуск связи с терминалом: соединение закрыто и не открывается.
            // Значение — номер действующей приостановки (аренды).
            let mut suspended: Option<u64> = None;
            let suspended_error = move || {
                OpenKkmError::DeviceInactive(format!(
                    "Идёт перезапуск связи с терминалом №{num} — повторите команду через минуту"
                ))
            };
            let mut in_flight_tick = tokio::time::interval(IN_FLIGHT_POLL);
            in_flight_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            // Открытие COM выполняется в блокирующей задаче. Дожидаемся его до Shutdown.
            if enabled {
                let init_res = driver.init().await;
                busy_flag.store(driver.operation_in_flight(), Ordering::SeqCst);
                match init_res {
                    Ok(()) => {
                        health = DeviceHealth::Online;
                        last_ok_at = Some(Utc::now());
                        last_error = None;
                    }
                    Err(e) => {
                        health = DeviceHealth::Offline;
                        let err_str = e.to_string();
                        last_error = Some(err_str.clone());
                        tracing::warn!(num_device = num, error = %e, "Initial device probe failed; will auto-reconnect on demand");
                        telemetry.report_event(
                            "init_error",
                            Some(kind_label.clone()),
                            Some("init".to_string()),
                            Some("device_init".to_string()),
                            None,
                            Some(&err_str),
                            None,
                        );
                        if let Some(mgr) = mgr_weak.upgrade() {
                            mgr.observe_for_diag(
                                num,
                                &kind_label,
                                "init",
                                crate::diag_snapshot::Observation::InitError,
                                &err_str,
                            );
                        }
                    }
                }
                let _ = status_tx.send(DeviceStatusSnapshot {
                    num_device: num,
                    id_device: driver.config().id_device.clone(),
                    name: driver.config().name.clone(),
                    health,
                    last_error: last_error.clone(),
                    last_ok_at,
                    total_commands,
                    failed_commands,
                    unit_info: driver.list_item(enabled && health == DeviceHealth::Online),
                });
            }

            loop {
                let maybe_msg = if busy_flag.load(Ordering::SeqCst)
                    || late_pending
                    || driver.has_pending_late_results()
                {
                    // Фоновая операция: актор сам следит за её завершением, не дожидаясь
                    // GetRezult, и в это время не закрывает соединение по простою.
                    // Поздний результат, пришедший раньше записи «исход неизвестен»,
                    // повторно применяется к журналу на каждом такте. Несобранные поздние
                    // результаты драйвера забираются независимо от признака операции:
                    // его могла сбросить следующая команда, завершившаяся раньше.
                    tokio::select! {
                        m = rx.recv() => m,
                        _ = in_flight_tick.tick() => {
                            let busy = busy_flag.load(Ordering::SeqCst);
                            if busy && !driver.operation_in_flight() {
                                busy_flag.store(false, Ordering::SeqCst);
                                tracing::info!(
                                    num_device = num,
                                    "Фоновая операция на устройстве завершилась"
                                );
                            }
                            if !busy_flag.load(Ordering::SeqCst)
                                || driver.has_pending_late_results()
                            {
                                late_pending = stash_late_results(
                                    num,
                                    driver.as_mut(),
                                    &mut late_stash,
                                    &store,
                                    &audit,
                                )
                                .await;
                            }
                            continue;
                        }
                    }
                } else if idle_close_secs > 0 {
                    match tokio::time::timeout(Duration::from_secs(idle_close_secs), rx.recv())
                        .await
                    {
                        Ok(m) => m,
                        Err(_) => {
                            driver.reset_connection().await;
                            continue;
                        }
                    }
                } else {
                    rx.recv().await
                };
                let Some(msg) = maybe_msg else {
                    break;
                };
                // Снятие приостановки привязано к аренде: явный Resume или закрытие аренды
                // (тайм-аут, отмена задачи, ошибка вызывающего) переподключают устройство;
                // повтор и чужая аренда ничего не меняют.
                let msg = match msg {
                    ActorMsg::Reconnect(reply) if suspended.is_none() => {
                        ActorMsg::Relink(Some(reply))
                    }
                    ActorMsg::Resume { lease_id, reply } => {
                        if suspended != Some(lease_id) {
                            let _ = reply.send(Ok(()));
                            continue;
                        }
                        suspended = None;
                        ActorMsg::Relink(Some(reply))
                    }
                    ActorMsg::LeaseEnded { lease_id } => {
                        if suspended != Some(lease_id) {
                            continue;
                        }
                        suspended = None;
                        tracing::warn!(
                            num_device = num,
                            "Перезапуск связи с терминалом не снял приостановку сам — соединение восстанавливается автоматически"
                        );
                        ActorMsg::Relink(None)
                    }
                    other => other,
                };
                let suspended_now = suspended.is_some();
                match msg {
                    ActorMsg::Resume { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                    ActorMsg::LeaseEnded { .. } => {}
                    ActorMsg::Validate { reply, .. } if suspended_now => {
                        let _ = reply.send(Err(suspended_error()));
                    }
                    ActorMsg::Validate { request, reply } => {
                        let _ = reply.send(driver.prepare_check(&request).await);
                    }
                    ActorMsg::TakeLateResult { key, reply } => {
                        late_pending = stash_late_results(
                            num,
                            driver.as_mut(),
                            &mut late_stash,
                            &store,
                            &audit,
                        )
                        .await;
                        let found = late_stash
                            .iter()
                            .position(|r| key.matches(r))
                            .map(|i| late_stash.remove(i));
                        // Запрос мог устареть (GetRezult не дождался ответа) — результат не теряем.
                        if let Err(Some(unclaimed)) = reply.send(found) {
                            late_stash.push(unclaimed);
                        }
                    }
                    ActorMsg::Shutdown { started, done } => {
                        let _ = started.send(());
                        // Shutdown мог встать в очередь, пока драйвер ещё выполнял команду
                        // (признак фоновой операции тогда ещё не выставлен). Если операция
                        // продолжается — ждём её завершения, забираем поздний результат и
                        // только потом закрываем соединение.
                        if driver.operation_in_flight() {
                            busy_flag.store(true, Ordering::SeqCst);
                            tracing::warn!(
                                num_device = num,
                                "Остановка устройства во время фоновой операции: ожидание её завершения"
                            );
                            let deadline = tokio::time::Instant::now() + shutdown_wait;
                            while driver.operation_in_flight()
                                && tokio::time::Instant::now() < deadline
                            {
                                tokio::time::sleep(SHUTDOWN_IN_FLIGHT_POLL).await;
                            }
                            if driver.operation_in_flight() {
                                tracing::warn!(
                                    num_device = num,
                                    "Операция на устройстве не завершилась — соединение с устройством не закрывается. Проверьте результат операции на устройстве"
                                );
                                // Остановка не подтверждается: вызывающий получит ошибку,
                                // актор продолжает следить за операцией.
                                drop(done);
                                continue;
                            }
                            busy_flag.store(false, Ordering::SeqCst);
                        }
                        stash_late_results(num, driver.as_mut(), &mut late_stash, &store, &audit)
                            .await;
                        if !late_stash.is_empty() {
                            tracing::warn!(
                                num_device = num,
                                count = late_stash.len(),
                                "Остановка устройства: поздние результаты без записи в журнале команд не сохранены"
                            );
                        }
                        if tokio::time::timeout(SHUTDOWN_RESET_TIMEOUT, driver.reset_connection())
                            .await
                            .is_err()
                        {
                            tracing::error!(
                                num_device = num,
                                "Остановка устройства: драйвер не закрыл соединение в срок, актор завершается без ожидания"
                            );
                        }
                        drop(driver);
                        let _ = done.send(());
                        break;
                    }
                    ActorMsg::Reconnect(reply) => {
                        let _ = reply.send(Err(suspended_error()));
                    }
                    ActorMsg::Suspend {
                        lease_id,
                        mut lease,
                        reply,
                    } => {
                        // Вызывающий уже ушёл (не дождался ответа) — приостановка не нужна.
                        if !matches!(lease.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                            let _ = reply.send(Err(OpenKkmError::DeviceInactive(format!(
                                "Перезапуск связи с устройством №{num} отменён"
                            ))));
                            continue;
                        }
                        if suspended.is_some() {
                            let _ = reply.send(Err(OpenKkmError::DeviceInactive(format!(
                                "Связь с устройством №{num} уже приостановлена другим перезапуском"
                            ))));
                            continue;
                        }
                        if driver.operation_in_flight() {
                            busy_flag.store(true, Ordering::SeqCst);
                            let _ = reply.send(Err(OpenKkmError::DeviceInactive(format!(
                                "На устройстве №{num} идёт операция — перезапуск связи отменён"
                            ))));
                            continue;
                        }
                        driver.reset_connection().await;
                        suspended = Some(lease_id);
                        let weak = self_tx.clone();
                        tokio::spawn(async move {
                            // Ждём закрытия аренды (удаление LinkSuspension).
                            let _ = lease.await;
                            if let Some(tx) = weak.upgrade() {
                                let _ = tx.send(ActorMsg::LeaseEnded { lease_id }).await;
                            }
                        });
                        if enabled {
                            health = DeviceHealth::Offline;
                        }
                        let _ = status_tx.send(DeviceStatusSnapshot {
                            num_device: num,
                            id_device: driver.config().id_device.clone(),
                            name: driver.config().name.clone(),
                            health,
                            last_error: Some("Идёт перезапуск связи с терминалом".to_string()),
                            last_ok_at,
                            total_commands,
                            failed_commands,
                            unit_info: driver.list_item(false),
                        });
                        let _ = reply.send(Ok(()));
                    }
                    ActorMsg::Relink(reply) => {
                        closed.store(false, Ordering::Release);
                        let answer = |res: Result<()>| {
                            if let Some(reply) = reply {
                                let _ = reply.send(res);
                            }
                        };
                        if !enabled {
                            answer(Err(OpenKkmError::DeviceInactive(format!(
                                "Устройство №{num} отключено"
                            ))));
                            continue;
                        }
                        if driver.operation_in_flight() {
                            busy_flag.store(true, Ordering::SeqCst);
                            answer(Err(OpenKkmError::DeviceInactive(format!(
                                "На устройстве №{num} ещё идёт операция — переподключение отложено"
                            ))));
                            continue;
                        }
                        driver.reset_connection().await;
                        let init_res = driver.init().await;
                        busy_flag.store(driver.operation_in_flight(), Ordering::SeqCst);
                        match &init_res {
                            Ok(()) => {
                                health = DeviceHealth::Online;
                                last_ok_at = Some(Utc::now());
                                last_error = None;
                            }
                            Err(e) => {
                                health = DeviceHealth::Offline;
                                last_error = Some(e.to_string());
                            }
                        }
                        let _ = status_tx.send(DeviceStatusSnapshot {
                            num_device: num,
                            id_device: driver.config().id_device.clone(),
                            name: driver.config().name.clone(),
                            health,
                            last_error: last_error.clone(),
                            last_ok_at,
                            total_commands,
                            failed_commands,
                            unit_info: driver.list_item(enabled && health == DeviceHealth::Online),
                        });
                        answer(init_res);
                    }
                    ActorMsg::SetEnabled {
                        enabled: flag,
                        reply,
                    } => {
                        closed.store(false, Ordering::Release);
                        enabled = flag;
                        if !enabled {
                            if driver.operation_in_flight() {
                                tracing::warn!(
                                    num_device = num,
                                    "Устройство отключено во время фоновой операции — соединение не закрывается до её завершения"
                                );
                            } else {
                                driver.reset_connection().await;
                            }
                            health = DeviceHealth::Disabled;
                        } else if suspended_now {
                            // Соединение откроет завершение перезапуска связи.
                            health = DeviceHealth::Offline;
                        } else {
                            let init_res = driver.init().await;
                            busy_flag.store(driver.operation_in_flight(), Ordering::SeqCst);
                            health = match init_res {
                                Ok(()) => {
                                    last_ok_at = Some(Utc::now());
                                    last_error = None;
                                    DeviceHealth::Online
                                }
                                Err(e) => {
                                    last_error = Some(e.to_string());
                                    DeviceHealth::Offline
                                }
                            };
                        }
                        let _ = status_tx.send(DeviceStatusSnapshot {
                            num_device: num,
                            id_device: driver.config().id_device.clone(),
                            name: driver.config().name.clone(),
                            health,
                            last_error: last_error.clone(),
                            last_ok_at,
                            total_commands,
                            failed_commands,
                            unit_info: driver.list_item(enabled && health == DeviceHealth::Online),
                        });
                        let _ = reply.send(());
                    }
                    ActorMsg::Execute { reply, .. } if suspended_now => {
                        let _ = reply.send(Err(suspended_error()));
                    }
                    ActorMsg::Execute { request, reply } => {
                        if !enabled {
                            let _ = reply.send(Err(OpenKkmError::DeviceInactive(format!(
                                "Устройство №{num} отключено"
                            ))));
                            continue;
                        }

                        total_commands += 1;
                        let is_read_only = matches!(
                            request.command.as_str(),
                            "DeviceTest"
                                | "GetDataKKT"
                                | "GetLineLength"
                                | "GetCounters"
                                | "GetDataCheck"
                        );

                        if matches!(
                            request.command.as_str(),
                            "OpenShift"
                                | "CloseShift"
                                | "GetDataKKT"
                                | "RegisterCheck"
                                | "CorrectionCheck"
                                | "RestartKKT"
                                | "DepositingCash"
                                | "PaymentCash"
                        ) {
                            closed.store(false, Ordering::Release);
                        }
                        let mut res = driver.execute(&request).await;
                        // Automatic single reconnect + retry ONLY for safe read-only probes
                        if let Err(ref err) = res {
                            if is_read_only && err.is_retryable_transport() {
                                tracing::warn!(
                                    num_device = num,
                                    cmd = %request.command,
                                    error = %err,
                                    "Transient transport error on read-only command; resetting port and retrying once"
                                );
                                driver.reset_connection().await;
                                res = driver.execute(&request).await;
                            }
                        }
                        let busy_now = driver.operation_in_flight();
                        busy_flag.store(busy_now, Ordering::SeqCst);
                        if busy_now {
                            in_flight_tick.reset();
                        }
                        // Поздний результат прежней операции, завершившейся до этой команды или
                        // во время неё, забирается сразу: признак операции эта команда уже
                        // сбросила, и иначе результат остался бы в очереди драйвера.
                        if driver.has_pending_late_results() {
                            late_pending = stash_late_results(
                                num,
                                driver.as_mut(),
                                &mut late_stash,
                                &store,
                                &audit,
                            )
                            .await;
                        }

                        match &res {
                            Ok(resp) if resp.status == ExecuteStatus::Ok => {
                                match request.command.as_str() {
                                    "CloseShift" => closed.store(true, Ordering::Release),
                                    "GetDataKKT" => closed.store(
                                        resp.info.as_ref().is_some_and(|i| i.session_state == 1),
                                        Ordering::Release,
                                    ),
                                    _ => {}
                                }
                                health = DeviceHealth::Online;
                                last_ok_at = Some(Utc::now());
                                last_error = None;
                            }
                            Ok(resp) => {
                                failed_commands += 1;
                                last_error = Some(resp.error.clone());
                            }
                            Err(e) => {
                                failed_commands += 1;
                                last_error = Some(e.to_string());
                                if e.is_retryable_transport() && !busy_now {
                                    driver.reset_connection().await;
                                    health = DeviceHealth::Offline;
                                } else {
                                    health = DeviceHealth::Degraded;
                                }
                            }
                        }

                        let _ = status_tx.send(DeviceStatusSnapshot {
                            num_device: num,
                            id_device: driver.config().id_device.clone(),
                            name: driver.config().name.clone(),
                            health,
                            last_error: last_error.clone(),
                            last_ok_at,
                            total_commands,
                            failed_commands,
                            unit_info: driver.list_item(enabled && health == DeviceHealth::Online),
                        });

                        if !matches!(&res, Ok(r) if r.status == ExecuteStatus::Ok) {
                            closed.store(false, Ordering::Release);
                        }
                        let _ = reply.send(res);
                    }
                }
            }
        });

        self.actors.insert(
            num,
            DeviceHandle {
                config: cfg,
                generation,
                tx,
                status_rx,
                shift_closed,
                in_flight,
            },
        );
        Ok(())
    }

    pub async fn shutdown_all(&self) {
        self.begin_shutdown();
        self.shutdown_all_within(IN_FLIGHT_SHUTDOWN_WAIT).await;
    }

    /// Что ещё выполняется: команды, прошедшие барьер `gate`, меняющие состояние команды
    /// (в том числе асинхронные, ответившие `Status=1`), команды у акторов и фоновые
    /// операции на устройствах (оплата на PIN-pad после тайм-аута ответа).
    fn pending_work(&self, gate: &crate::updater::InstallGate) -> PendingWork {
        PendingWork {
            entered: gate.entered(),
            active: self.active_commands.load(Ordering::SeqCst),
            on_devices: self.busy_devices.iter().map(|e| *e.value()).sum(),
            in_flight: self
                .actors
                .iter()
                .filter(|e| e.in_flight.load(Ordering::SeqCst))
                .count(),
        }
    }

    /// Первый шаг штатной остановки сервера — общий для всех путей (сигнал SIGTERM/Ctrl+C,
    /// остановка службы Windows, `/api/shutdown`, «Выход» в трее, установка обновления):
    /// закрыть приём новых команд (они получают отказ `DeviceBusy` «сервер
    /// останавливается») и дождаться завершения всех уже принятых, включая асинхронные и
    /// фоновые операции на устройствах. Только после этого останавливаются акторы
    /// ([`Self::shutdown_all`]): например, чек с оплатой картой, ждущий одобрения на
    /// терминале, после оплаты будет пробит на ККТ, а не потерян.
    ///
    /// Ожидание ограничено `limit`, ход ожидания пишется в журнал каждые `log_every`.
    /// `false` — предел истёк: незавершённые команды остаются в журнале команд (WAL) в
    /// состоянии «выполняется», и при следующем запуске восстанавливаются как «исход
    /// неизвестен» (с данными оплаты, если она была одобрена).
    pub async fn drain_for_shutdown(
        &self,
        gate: &crate::updater::InstallGate,
        limit: Duration,
        log_every: Duration,
    ) -> bool {
        gate.close_for_exit();
        let start = tokio::time::Instant::now();
        let mut next_log = start + log_every;
        loop {
            let pending = self.pending_work(gate);
            if pending.is_idle() {
                if start.elapsed() >= SHUTDOWN_DRAIN_POLL {
                    tracing::info!("Остановка: все принятые команды завершены");
                }
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= start + limit {
                let msg = format!(
                    "Остановка: команды не завершились за {} с ({pending}) — сервер останавливается без них. \
                     После запуска их исход будет «неизвестен»: выполните сверку (GetRezult, GetDataKKT)",
                    limit.as_secs()
                );
                tracing::error!("{msg}");
                self.audit.log_system("ERROR", &msg);
                return false;
            }
            if now >= next_log {
                tracing::warn!(
                    waited_secs = (now - start).as_secs(),
                    limit_secs = limit.as_secs(),
                    "Остановка: ожидание завершения принятых команд ({pending})"
                );
                next_log += log_every;
            }
            tokio::time::sleep(SHUTDOWN_DRAIN_POLL).await;
        }
    }

    /// Остановка акторов. Устройство с фоновой операцией ждём не дольше `wait`;
    /// если операция так и не завершилась, соединение с ним не закрывается (закрытие
    /// прервало бы оплату на PIN-pad), а в журнал пишется предупреждение.
    ///
    /// Общий срок остановки — `wait` + [`SHUTDOWN_ACK_TIMEOUT`] от начала: устройства
    /// останавливаются одновременно, и долгая или зависшая команда на одном из них не
    /// задерживает остановку сервера сверх этого срока.
    async fn shutdown_all_within(&self, wait: Duration) {
        let start = tokio::time::Instant::now();
        let in_flight_deadline = start + wait;
        let deadline = in_flight_deadline + SHUTDOWN_ACK_TIMEOUT;
        while self.any_in_flight() && tokio::time::Instant::now() < in_flight_deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let targets: Vec<(u32, mpsc::Sender<ActorMsg>, bool)> = self
            .actors
            .iter()
            .map(|e| (*e.key(), e.tx.clone(), e.in_flight.load(Ordering::SeqCst)))
            .collect();
        let mut stops = tokio::task::JoinSet::new();
        for (num, tx, busy) in targets {
            if busy {
                tracing::warn!(
                    num_device = num,
                    "Остановка сервера: на устройстве ещё идёт операция, соединение не закрывается. Проверьте результат операции на устройстве"
                );
                continue;
            }
            stops.spawn(async move {
                let _ = stop_actor_until(&tx, num, deadline).await;
            });
        }
        // Каждая остановка ограничена `deadline`; запас — на завершение самих задач.
        if tokio::time::timeout_at(deadline + Duration::from_millis(100), stops.join_all())
            .await
            .is_err()
        {
            tracing::error!(
                "Остановка устройств не завершилась в срок — сервер завершает работу без них"
            );
        }
    }

    /// Хотя бы на одном устройстве идёт фоновая операция.
    fn any_in_flight(&self) -> bool {
        self.actors
            .iter()
            .any(|e| e.in_flight.load(Ordering::SeqCst))
    }

    fn slot_in_flight(&self, num: u32) -> bool {
        self.actors
            .get(&num)
            .is_some_and(|h| h.in_flight.load(Ordering::SeqCst))
    }

    pub fn telemetry(&self) -> &TelemetryReporter {
        &self.telemetry
    }

    /// Сохраняет изменение `patch` на диск и только после успешной записи применяет его в
    /// памяти: при ошибке записи настройки не меняются (ни в памяти, ни на диске).
    async fn save_config_with<F>(&self, patch: F) -> Result<AppConfig>
    where
        F: Fn(&mut AppConfig),
    {
        let mut app_cfg = self.config.write().await;
        let candidate = self.patch_and_save(&app_cfg, patch)?;
        if app_cfg.telemetry.enabled != candidate.telemetry.enabled {
            self.telemetry.set_enabled(candidate.telemetry.enabled);
        }
        *app_cfg = candidate.clone();
        // Сохранённые настройки автообновления сразу действуют в работающем экземпляре:
        // иначе мастер или другая страница сохранили бы `enabled`, а автообновление
        // продолжило бы работать по прежнему.
        if let Some(updater) = self.updater.get() {
            updater.update_config(candidate.updater.clone()).await;
        }
        Ok(candidate)
    }

    /// Применить `patch` к конфигурации с диска (чтение-изменение-запись под блокировкой
    /// файла, [`AppConfig::save_with`]) и к снимку `current` из памяти; возвращает новый
    /// снимок для памяти. Поля, которые задаёт `patch`, записываются всегда, остальные на
    /// диске остаются как есть (их могли изменить в обход сервера, например CLI). Память
    /// обновляется применением того же `patch`: в ней есть параметры запуска (`--port`,
    /// вычисленный каталог данных), которых нет в файле.
    fn patch_and_save<F>(&self, current: &AppConfig, patch: F) -> Result<AppConfig>
    where
        F: Fn(&mut AppConfig),
    {
        if let Some(ref path) = self.config_path {
            AppConfig::save_with(path, current, &patch)?;
        }
        let mut candidate = current.clone();
        patch(&mut candidate);
        Ok(candidate)
    }

    /// Связать менеджер с работающим автообновлением (один раз при запуске сервера).
    pub fn attach_updater(&self, updater: Arc<crate::updater::AutoUpdater>) {
        let _ = self.updater.set(updater);
    }

    /// Связать менеджер с отправкой «пульса» парка. Прежняя отправка останавливается.
    pub fn attach_fleet(&self, fleet: Arc<crate::fleet::FleetAgent>) {
        let previous = match self.fleet.lock() {
            Ok(mut g) => g.replace(fleet),
            Err(e) => e.into_inner().replace(fleet),
        };
        if let Some(old) = previous {
            old.stop();
        }
    }

    fn fleet_agent(&self) -> Option<Arc<crate::fleet::FleetAgent>> {
        match self.fleet.lock() {
            Ok(g) => g.clone(),
            Err(e) => e.into_inner().clone(),
        }
    }

    /// Запустить мониторинг парка по настройкам запуска (один раз при запуске сервера,
    /// после [`Self::attach_updater`]). `shutdown_rx` — сигнал остановки сервера; он же
    /// действует для отправки, перезапущенной после изменения настроек.
    pub async fn start_fleet(&self, shutdown_rx: watch::Receiver<bool>) {
        let _ = self.fleet_shutdown.set(shutdown_rx);
        let _guard = self.fleet_lock.lock().await;
        let cfg = self.config.read().await.fleet.clone();
        self.apply_fleet(&cfg, None).await;
    }

    /// Остановить прежнюю отправку, согласовать с новыми настройками окно автоустановки и
    /// запустить отправку по `cfg`. Вызывается под `fleet_lock`: две отправки одновременно
    /// не работают.
    async fn apply_fleet(
        &self,
        cfg: &openkkm_core::config::FleetConfig,
        previous: Option<&openkkm_core::config::FleetConfig>,
    ) {
        // Сначала остановка: окно обновлений прежней отправки после этого не применяется.
        let old_status = self.fleet_agent().map(|old| {
            old.stop();
            old.status()
        });
        let valid = |c: &openkkm_core::config::FleetConfig| {
            matches!(crate::fleet::validate(c), Ok(Some(_)))
        };
        let same_target = previous
            .is_some_and(|p| valid(p) && valid(cfg) && crate::fleet::same_destination(p, cfg));
        let gated = cfg.respect_update_window && valid(cfg);
        let start = if !gated {
            // Мониторинг выключен, не соблюдает окно или настроен неверно —
            // автоустановка окном сервера парка не ограничивается.
            crate::updater::FleetWindowStart::Release
        } else if same_target && previous.is_some_and(|p| p.respect_update_window) {
            crate::updater::FleetWindowStart::Keep
        } else {
            // Новый сервер или точка: автоустановка ждёт первого ответа.
            crate::updater::FleetWindowStart::AwaitFirst
        };
        let mut sink: Option<crate::fleet::WindowSink> = None;
        if let Some(updater) = self.updater.get().cloned() {
            // Новое поколение задаётся атомарно с начальным окном: прежняя отправка, даже
            // если её ответ пришёл уже после остановки, окно не перезапишет.
            let generation = updater.begin_fleet_window(start).await;
            sink = Some(Arc::new(move |w| {
                updater.set_fleet_update_window(generation, w);
            }));
        }
        let shutdown = self
            .fleet_shutdown
            .get()
            .cloned()
            .unwrap_or_else(|| self.subscribe_stopping());
        let Some(me) = self.self_ref.upgrade() else {
            return;
        };
        let source: Arc<dyn crate::fleet::FleetSource> = me;
        let agent = if previous.is_some() {
            crate::fleet::spawn_reconfigured(cfg, source, sink, shutdown)
        } else {
            crate::fleet::spawn(cfg, source, sink, shutdown)
        };
        if same_target {
            if let Some(old) = &old_status {
                agent.carry_over(old);
            }
        }
        self.attach_fleet(agent);
    }

    /// Сохранить изменение `[fleet]` из веб-интерфейса и применить без перезапуска.
    /// Включённый мониторинг с неверными настройками не сохраняется.
    pub async fn save_fleet(
        &self,
        update: &crate::fleet::FleetSettingsUpdate,
    ) -> std::result::Result<crate::fleet::FleetStatus, crate::fleet::FleetSaveError> {
        use crate::fleet::FleetSaveError;
        let _guard = self.fleet_lock.lock().await;
        let mut app_cfg = self.config.write().await;
        // Настройки, по которым работает текущая отправка.
        let current = app_cfg.fleet.clone();
        // Изменение — к разделу `[fleet]` с диска, под блокировкой файла: правки файла в
        // обход сервера (например, новый токен) не затираются значениями из памяти.
        let merge = |base: &openkkm_core::config::FleetConfig| {
            let next =
                crate::fleet::merge_settings(base, update).map_err(FleetSaveError::Invalid)?;
            crate::fleet::validate(&next).map_err(FleetSaveError::Invalid)?;
            Ok::<_, FleetSaveError>(next)
        };
        let save_err = |e: openkkm_core::OpenKkmError| FleetSaveError::Save(e.to_string());
        let next = match self.config_path.as_deref() {
            Some(path) => openkkm_core::config::with_config_lock(path, |guard| {
                let disk = if path.is_file() {
                    guard.load().map_err(save_err)?
                } else {
                    app_cfg.clone()
                };
                let next = merge(&disk.fleet)?;
                guard
                    .save_with(&app_cfg, |c| c.fleet = next.clone())
                    .map_err(save_err)?;
                Ok(next)
            })
            .map_err(save_err)??,
            None => merge(&current)?,
        };
        app_cfg.fleet = next.clone();
        drop(app_cfg);
        // Отправка запускается по тому, что действительно сохранено.
        self.apply_fleet(&next, Some(&current)).await;
        let point = if next.point_id.is_empty() {
            "не задана".to_string()
        } else {
            next.point_id.clone()
        };
        let server = crate::fleet::display_server(next.server_url.trim());
        self.audit.log_system(
            "INFO",
            &if next.enabled {
                format!("Мониторинг парка включён в веб-интерфейсе: сервер {server}, точка {point}")
            } else {
                "Мониторинг парка выключен в веб-интерфейсе".to_string()
            },
        );
        Ok(self.fleet_status().await)
    }

    /// Проверка связи с сервером парка: один «пульс» сейчас по сохранённым настройкам с
    /// изменениями `update` (не сохраняются).
    pub async fn test_fleet(
        &self,
        update: &crate::fleet::FleetSettingsUpdate,
    ) -> crate::fleet::FleetTestResult {
        let current = self.config.read().await.fleet.clone();
        let cfg = match crate::fleet::merge_settings(&current, update) {
            Ok(c) => c,
            Err(e) => {
                return crate::fleet::FleetTestResult {
                    ok: false,
                    server: crate::fleet::display_server(current.server_url.trim()),
                    error: Some(e),
                    update_window: None,
                    elapsed_ms: 0,
                }
            }
        };
        crate::fleet::test_once(&cfg, self).await
    }

    /// Состояние мониторинга парка для веб-интерфейса (без токена).
    pub async fn fleet_status(&self) -> crate::fleet::FleetStatus {
        match self.fleet_agent() {
            Some(agent) => agent.status(),
            None => crate::fleet::configured_status(&self.config.read().await.fleet),
        }
    }

    fn autostart_ops(&self) -> &dyn crate::autostart::AutostartOps {
        match self.autostart_ops.get() {
            Some(ops) => ops.as_ref(),
            None => &crate::autostart::SystemAutostart,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_autostart_ops(&self, ops: Arc<dyn crate::autostart::AutostartOps>) {
        let _ = self.autostart_ops.set(ops);
    }

    pub async fn set_telemetry_enabled(&self, enabled: bool) -> Result<()> {
        self.set_telemetry_settings(enabled, None, None).await
    }

    pub async fn set_telemetry_settings(
        &self,
        enabled: bool,
        verbose_diagnostics: Option<bool>,
        diagnostic_label: Option<String>,
    ) -> Result<()> {
        let mut cfg = self.config.write().await;
        let next = self.patch_and_save(&cfg, |app| {
            let tel = &mut app.telemetry;
            tel.enabled = enabled;
            tel.instance_id = Some(self.telemetry.instance_id().to_owned());
            if let Some(value) = verbose_diagnostics {
                tel.verbose_diagnostics = value;
            }
            if let Some(label) = &diagnostic_label {
                tel.diagnostic_label = label.trim().to_owned();
            }
        })?;
        *cfg = next;
        if !enabled {
            self.telemetry.set_enabled(false);
        }
        if !cfg.telemetry.verbose_diagnostics {
            self.telemetry.set_verbose(false);
        }
        self.telemetry
            .set_diagnostic_label(cfg.telemetry.diagnostic_label.clone());
        self.telemetry
            .set_verbose(cfg.telemetry.verbose_diagnostics);
        self.telemetry.set_enabled(enabled);
        Ok(())
    }

    pub(crate) fn device_diagnostics(&self, full: bool) -> String {
        self.snapshots()
            .into_iter()
            .map(|d| {
                let mut line = format!("№{} {} — {:?}", d.num_device, d.name, d.health);
                if full {
                    line.push_str(&format!(
                        ", всего {}, ошибок {}, последняя ошибка — {}",
                        d.total_commands,
                        d.failed_commands,
                        d.last_error.as_deref().unwrap_or("—")
                    ));
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub async fn send_full_diagnostic_snapshot(&self) -> Result<()> {
        if !self.telemetry.is_enabled() || self.telemetry.endpoint().is_empty() {
            return Err(OpenKkmError::InvalidRequest(
                "Сначала включите телеметрию и задайте адрес сервера".into(),
            ));
        }
        let mut detail = format!(
            "Касса {}\nOpenKKM {}\nУстройства\n{}",
            self.telemetry.effective_label().unwrap_or_default(),
            env!("CARGO_PKG_VERSION"),
            self.device_diagnostics(true)
        );
        let audit = self.audit.clone();
        let detail = tokio::task::spawn_blocking(move || {
            if let Some(log) = crate::telemetry::read_recent_dualconnector_log(4096) {
                detail.push_str("\nDualConnector.log\n");
                detail.push_str(&log);
            }
            detail.push_str("\nЖурнал операций\n");
            detail.push_str(&audit.read_snapshot(None, "", 40).lines.join("\n"));
            detail
        })
        .await
        .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        if !self.telemetry.record_full_diag(detail) {
            return Err(OpenKkmError::Internal(
                "Не удалось поставить снимок в очередь телеметрии".into(),
            ));
        }
        Ok(())
    }

    /// Фактическое состояние автозапуска в ОС (а не флаг `auto_start` конфигурации).
    pub fn autostart_actual(&self) -> Result<bool> {
        self.autostart_ops()
            .snapshot()
            .map(|s| autostart_active(&s))
    }

    pub async fn set_autostart_enabled(
        &self,
        enabled: bool,
    ) -> Result<crate::autostart::AutostartStatus> {
        self.change_autostart_and_save(enabled, |_| {}).await
    }

    /// Изменить автозапуск в системе и сохранить `auto_start = enabled` (и `patch`) в
    /// конфигурации — одной операцией. Исходная запись автозапуска читается целиком до
    /// изменения (без неё откат невозможен — ничего не меняется). Отказ ОС изменить
    /// автозапуск — ошибка, конфигурация не сохраняется; ошибка сохранения — автозапуск
    /// возвращается к исходной записи (флаг и цель запуска).
    ///
    /// Автозапуск в ОС меняется, только если запрошенное состояние отличается от
    /// фактического: сохранение мастера без изменений не трогает автозапуск (на Linux
    /// непривилегированная служба не может выполнить `systemctl disable`, и из-за этого не
    /// сохранились бы остальные настройки). Вся операция выполняется под блокировкой
    /// автозапуска: параллельные включение и отключение не расходятся.
    ///
    /// Операция выполняется отвязанной задачей ([`Self::run_detached`]): отмена вызывающего
    /// future (обрыв HTTP-соединения, тайм-аут) после изменения автозапуска в ОС не
    /// пропускает сохранение конфигурации и откат.
    async fn change_autostart_and_save<F>(
        &self,
        enabled: bool,
        patch: F,
    ) -> Result<crate::autostart::AutostartStatus>
    where
        F: Fn(&mut AppConfig) + Send + Sync + 'static,
    {
        self.run_detached(move |mgr| async move {
            mgr.change_autostart_and_save_inner(enabled, patch).await
        })
        .await
    }

    async fn change_autostart_and_save_inner<F>(
        &self,
        enabled: bool,
        patch: F,
    ) -> Result<crate::autostart::AutostartStatus>
    where
        F: Fn(&mut AppConfig),
    {
        let _autostart = self.autostart_lock.lock().await;
        let ops = self.autostart_ops();
        let original = ops.snapshot().map_err(|e| {
            OpenKkmError::Storage(format!(
                "Не удалось прочитать текущую запись автозапуска, настройки не изменены: {e}"
            ))
        })?;
        // Неисправная запись не работает, но Windows показывает из-за неё ошибку при входе:
        // выключение должно её удалить.
        let drop_broken = !enabled && original.is_broken();
        if autostart_active(&original) == enabled && !drop_broken {
            self.save_config_with(|cfg| {
                cfg.server.auto_start = enabled;
                patch(cfg);
            })
            .await?;
            // Исправная запись, отключённая в Диспетчере задач, остаётся: ответ называет причину.
            let problem = (original.entry.is_some() && original.disabled_by_windows)
                .then_some(crate::autostart::AutostartProblem::DisabledByWindows);
            return Ok(crate::autostart::AutostartStatus {
                enabled,
                method: "Автозапуск уже в запрошенном состоянии — система не изменялась".into(),
                target: original.entry.unwrap_or_default(),
                problem,
            });
        }
        let restore = |reason: &str| {
            if let Err(e) = ops.restore(&original) {
                tracing::error!(error = %e, reason, "Не удалось вернуть исходную запись автозапуска");
            }
        };
        let changed = if enabled {
            ops.enable(self.config_path.as_deref())
        } else {
            ops.disable()
        };
        let status = match changed {
            Ok(status) => status,
            Err(e) => {
                // Изменение могло пройти частично (например, записан скрипт, но не реестр).
                restore("отказ изменения автозапуска");
                return Err(OpenKkmError::Storage(format!(
                    "Не удалось {} автозапуск: {e}. Настройки не сохранены",
                    if enabled {
                        "включить"
                    } else {
                        "отключить"
                    }
                )));
            }
        };
        if let Err(e) = self
            .save_config_with(|cfg| {
                cfg.server.auto_start = enabled;
                patch(cfg);
            })
            .await
        {
            restore("ошибка сохранения конфигурации");
            return Err(e);
        }
        Ok(status)
    }

    /// Scan USB/COM and LAN hardware for the onboarding wizard without immediately mutating config,
    /// returning candidates with pre-checked selection and editable labels.
    pub async fn scan_wizard_candidates(&self) -> Vec<WizardDeviceCandidate> {
        let _guard = self.discovery_lock.lock().await;
        let app_cfg = self.config.read().await.clone();
        let busy = self.discovery_busy_endpoints();
        let opts = self.scan_options(&app_cfg.discovery, true);
        let found = openkkm_discovery::scan_all_with(&app_cfg.discovery, &busy, &opts).await;

        let mut candidates = Vec::new();
        let mut seen_hw: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut next_slot = 1u32;

        // First include already configured real devices (preserving user labels & slots)
        for dev in &app_cfg.devices {
            if matches!(dev.kind, DeviceKind::KktEmulator | DeviceKind::GateEmulator) {
                continue;
            }
            if let Some(ref hw) = dev.hardware_id {
                seen_hw.insert(hw.clone());
            }
            next_slot = next_slot.max(dev.num_device + 1);
            candidates.push(WizardDeviceCandidate::from_device_config(dev, true));
        }

        // Next add newly discovered physical devices from USB/COM/LAN
        for dev in found {
            if seen_hw.contains(&dev.hardware_id) {
                continue;
            }
            seen_hw.insert(dev.hardware_id.clone());
            let preferred = if dev.kind.is_fiscal() { 1 } else { 2 };
            let slot = if candidates.iter().any(|c| c.num_device == preferred) {
                let s = next_slot;
                next_slot += 1;
                s
            } else {
                next_slot = next_slot.max(preferred + 1);
                preferred
            };
            let cfg = dev.to_device_config(slot, None);
            candidates.push(WizardDeviceCandidate::from_device_config(&cfg, true));
        }

        // If no real hardware was discovered yet, show configured emulators so user can test X-report immediately
        if candidates.is_empty() {
            for dev in &app_cfg.devices {
                candidates.push(WizardDeviceCandidate::from_device_config(dev, true));
            }
        }

        candidates.sort_by_key(|c| c.num_device);
        candidates
    }

    /// Apply the exact set of wizard-selected devices (with user labels) and persist `openkkm.toml`.
    pub async fn apply_wizard_devices(
        &self,
        selected: Vec<WizardDeviceCandidate>,
    ) -> Result<usize> {
        let mut new_configs = Vec::new();
        for (idx, item) in selected.into_iter().enumerate() {
            let num = if item.num_device > 0 {
                item.num_device
            } else {
                (idx as u32) + 1
            };
            let mut cfg = item.config;
            cfg.num_device = num;
            cfg.enabled = true;
            if !item.label.trim().is_empty() {
                cfg.name = item.label.trim().to_string();
            }
            if cfg.id_device.trim().is_empty() {
                cfg.id_device = uuid::Uuid::new_v4().to_string();
            }
            new_configs.push(cfg);
        }

        let mut slots = std::collections::HashSet::new();
        for cfg in &new_configs {
            if !slots.insert(cfg.num_device) {
                return Err(OpenKkmError::InvalidRequest(
                    "Повтор номера устройства".into(),
                ));
            }
        }
        let count = new_configs.len();
        self.run_detached(move |mgr| async move {
            let _guard = mgr.lock_devices().await?;
            mgr.replace_slots(new_configs, None).await
        })
        .await?;
        Ok(count)
    }

    /// Apply system preferences from wizard Step 3 (autostart, updater, telemetry).
    ///
    /// Одна операция: если ОС отказала в изменении автозапуска, мастер получает ошибку и
    /// ничего не сохраняется (в конфигурации не появляется `auto_start`, которого нет в
    /// системе); при ошибке сохранения автозапуск возвращается к исходной записи.
    pub async fn apply_wizard_system(
        &self,
        auto_start: bool,
        updater_enabled: bool,
        telemetry_enabled: bool,
    ) -> Result<()> {
        let instance_id = self.telemetry.instance_id().to_string();
        self.change_autostart_and_save(auto_start, move |cfg| {
            cfg.updater.enabled = updater_enabled;
            cfg.telemetry.enabled = telemetry_enabled;
            cfg.telemetry.instance_id = Some(instance_id.clone());
        })
        .await?;

        Ok(())
    }

    /// Mark first-run onboarding wizard as completed and persist `openkkm.toml`.
    pub async fn mark_onboarding_completed(&self) -> Result<()> {
        self.save_config_with(|cfg| cfg.server.onboarding_completed = true)
            .await?;
        Ok(())
    }

    pub async fn permit_regim_config(&self) -> openkkm_core::config::PermitRegimConfig {
        self.permit_client.config_snapshot().await
    }

    pub async fn update_permit_regim(
        &self,
        next: openkkm_core::config::PermitRegimConfig,
    ) -> Result<()> {
        self.patch_permit_regim(move |_| next).await
    }

    /// Изменение настроек разрешительного режима патчем: текущие настройки читаются
    /// (в том числе для восстановления замаскированных секретов) и патч применяется под той
    /// же блокировкой, что и сохранение, — параллельные изменения разных полей не теряются.
    pub async fn patch_permit_regim<F>(&self, patch: F) -> Result<()>
    where
        F: FnOnce(
            &openkkm_core::config::PermitRegimConfig,
        ) -> openkkm_core::config::PermitRegimConfig,
    {
        // Сохранение и применение — одна операция: параллельные сохранения не применятся
        // клиенту разрешительного режима в обратном порядке.
        let _save = self.permit_save_lock.lock().await;
        let current = self.permit_client.config_snapshot().await;
        let next = patch(&current);
        // Сначала на диск, потом в память: при ошибке записи настройки не меняются.
        let mut app_cfg = self.config.write().await;
        *app_cfg = self.patch_and_save(&app_cfg, |c| c.permit_regim = next.clone())?;
        drop(app_cfg);
        self.permit_client.update_config(next).await;
        Ok(())
    }

    pub async fn init_lm_chz(&self) -> std::result::Result<String, String> {
        let res = self.permit_client.init_lm_chz().await;
        match &res {
            Ok(msg) => self.audit.log_system("INFO", msg),
            Err(err) => self.audit.log_system("WARN", err),
        }
        res
    }

    /// Логин/пароль сохранены через Web UI в этом сеансе (см. `http::AppState`).
    pub fn security_updated_at_runtime(&self) -> bool {
        self.security_updated.load(Ordering::Acquire)
    }

    pub async fn update_security(
        &self,
        auth_user: String,
        auth_password: String,
        allowed_origins: Vec<String>,
        https_port: Option<u16>,
    ) -> Result<()> {
        // Сначала запись на диск, затем применение: при ошибке записи сервер продолжает
        // работать со старыми логином/паролем, а не остаётся без защиты.
        let mut app_cfg = self.config.write().await;
        *app_cfg = self.patch_and_save(&app_cfg, |c| {
            c.server.auth_user = auth_user.clone();
            c.server.auth_password = auth_password.clone();
            c.server.allowed_origins = allowed_origins.clone();
            c.server.https_port = https_port;
        })?;
        self.security_updated.store(true, Ordering::Release);
        Ok(())
    }

    pub async fn install_trusted_https_cert(
        &self,
        https_port: u16,
    ) -> Result<crate::tls::TlsInstallResult> {
        let data_dir = {
            let cfg = self.config.read().await;
            if cfg.server.data_dir.is_empty() {
                PathBuf::from("data")
            } else {
                PathBuf::from(&cfg.server.data_dir)
            }
        };
        let res = crate::tls::install_trusted_localhost_cert(&data_dir, https_port)?;
        self.save_config_with(|cfg| {
            cfg.server.https_port = Some(https_port);
            cfg.server.tls_cert_path = Some(res.cert_path.clone());
            cfg.server.tls_key_path = Some(res.key_path.clone());
        })
        .await?;
        Ok(res)
    }

    /// Inspect live device snapshots for operational warnings (OFD queue stuck, FN expiring/full, paper out).
    pub fn ofd_fn_alerts(&self) -> Vec<DeviceAlert> {
        let mut alerts = Vec::new();
        let mut kkts = Vec::new();
        let now = Utc::now().date_naive();
        let snapshots = self.snapshots();
        for snap in &snapshots {
            let u = &snap.unit_info;
            if u.ofd_num_error_doc > 0 || !u.ofd_error.trim().is_empty() {
                let is_severe = !u.ofd_error.trim().is_empty() || u.ofd_num_error_doc >= 5;
                alerts.push(DeviceAlert {
                    num_device: snap.num_device,
                    device_name: snap.name.clone(),
                    severity: if is_severe { "error" } else { "warn" }.to_string(),
                    kind: "ofd".to_string(),
                    message: format!(
                        "Неотправленных документов в ОФД: {}. {}",
                        u.ofd_num_error_doc,
                        if u.ofd_error.is_empty() {
                            if is_severe {
                                "Проверьте связь с ОФД (службу EoU / интернет)."
                            } else {
                                "Обычно уходят за 1–2 мин; если число растёт, проверьте EoU / интернет."
                            }
                        } else {
                            u.ofd_error.as_str()
                        }
                    ),
                    ..Default::default()
                });
            }
            if u.fn_mem_overflowl {
                alerts.push(DeviceAlert {
                    num_device: snap.num_device,
                    device_name: snap.name.clone(),
                    severity: "error".to_string(),
                    kind: "fn_memory".to_string(),
                    message: "Память фискального накопителя (ФН) почти заполнена (>95%). Требуется замена ФН.".to_string(),
                    ..Default::default()
                });
            }
            if u.paper_over {
                alerts.push(DeviceAlert {
                    num_device: snap.num_device,
                    device_name: snap.name.clone(),
                    severity: "warn".to_string(),
                    kind: "paper".to_string(),
                    message: "Закончилась чековая лента.".to_string(),
                    ..Default::default()
                });
            }
            if let Some(date_str) = u.fn_date_end.get(..10) {
                if let Ok(end_date) = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
                    let days = (end_date - now).num_days();
                    if days <= 14 {
                        alerts.push(DeviceAlert {
                            num_device: snap.num_device,
                            device_name: snap.name.clone(),
                            severity: if days <= 3 { "error" } else { "warn" }.to_string(),
                            kind: "fn_expiry".to_string(),
                            message: format!(
                                "Срок действия ФН истекает через {days} дн. ({date_str}). Запланируйте замену ФН."
                            ),
                            ..Default::default()
                        });
                    }
                }
            }
            // STD-05/STD-06: устаревшие ФФД и прошивка, требования 2027 года.
            let fiscal_kind = self
                .actors
                .get(&snap.num_device)
                .filter(|h| h.config.enabled && h.config.kind.is_fiscal())
                .map(|h| h.config.kind);
            if let Some(kind) = fiscal_kind.filter(|_| snap.health == DeviceHealth::Online) {
                kkts.push(crate::requirements_alerts::KktState {
                    num_device: snap.num_device,
                    name: &snap.name,
                    kind,
                    ffd_version: &u.ffd_version,
                    firmware_version: &u.firmware_version,
                });
            }
        }
        // Требования закона — после сбоев, которые мешают пробивать чеки сейчас.
        alerts.extend(crate::requirements_alerts::alerts(&kkts, now));
        alerts
    }

    pub async fn config_snapshot(&self) -> AppConfig {
        self.config.read().await.clone()
    }

    /// Устройства для «пульса» парка: тип из конфигурации и последний снимок состояния.
    /// Не ждёт устройств и не берёт блокировок команд.
    pub fn fleet_devices(&self) -> Vec<crate::fleet::FleetDeviceInput> {
        let mut out: Vec<crate::fleet::FleetDeviceInput> = self
            .actors
            .iter()
            .map(|e| crate::fleet::FleetDeviceInput {
                kind: e.config.kind,
                snapshot: e.status_rx.borrow().clone(),
            })
            .collect();
        out.sort_by_key(|d| d.snapshot.num_device);
        out
    }

    pub fn snapshots(&self) -> Vec<DeviceStatusSnapshot> {
        let mut out: Vec<DeviceStatusSnapshot> = self
            .actors
            .iter()
            .map(|e| e.status_rx.borrow().clone())
            .collect();
        out.sort_by_key(|s| s.num_device);
        out
    }

    pub fn recent_commands(&self, limit: usize) -> Vec<CommandRecord> {
        self.store.recent(limit)
    }

    /// Журнал команд — для сводки диагностического архива (только чтение).
    pub fn command_store(&self) -> Arc<CommandStore> {
        Arc::clone(&self.store)
    }

    /// Время запуска сервера (аптайм в диагностическом архиве).
    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }

    /// Ошибка «идёт перезапуск связи», если какой-либо слот занят перезапуском.
    fn link_restart_conflict(&self) -> Option<OpenKkmError> {
        let set = lock_link_set(&self.link_restarts);
        let nums: Vec<String> = set.iter().map(|n| format!("№{n}")).collect();
        (!nums.is_empty()).then(|| {
            OpenKkmError::DeviceInactive(format!(
                "Идёт перезапуск связи с терминалом (устройства {}) — изменить или удалить устройство можно после его завершения",
                nums.join(", ")
            ))
        })
    }

    async fn lock_devices(&self) -> Result<tokio::sync::RwLockWriteGuard<'_, ()>> {
        // Перезапуск связи держит набор устройств (чтение `lifecycle`) — понятный отказ
        // сразу, без ожидания.
        if let Some(e) = self.link_restart_conflict() {
            return Err(e);
        }
        tokio::time::timeout(Duration::from_secs(2), self.lifecycle.write())
            .await
            .map_err(|_| {
                self.link_restart_conflict().unwrap_or_else(|| {
                    OpenKkmError::DeviceInactive(
                        "Выполняется команда, замена устройства отложена".into(),
                    )
                })
            })
    }

    /// Удерживать набор устройств неизменным (на время перезапуска связи): замена и
    /// удаление устройств ждут освобождения. `None` — набор сейчас меняется.
    pub(crate) async fn hold_device_set(&self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        tokio::time::timeout(Duration::from_secs(2), self.lifecycle.clone().read_owned())
            .await
            .ok()
    }

    pub(crate) async fn stop_slot(&self, num: u32) -> Result<bool> {
        let Some(tx) = self.actors.get(&num).map(|h| h.tx.clone()) else {
            return Ok(false);
        };
        if self.slot_in_flight(num) {
            return Err(OpenKkmError::DeviceInactive(format!(
                "На устройстве №{num} ещё идёт операция — дождитесь её завершения"
            )));
        }
        stop_actor_and_wait(&tx).await?;
        self.actors.remove(&num);
        Ok(true)
    }

    /// Выполняет изменение набора устройств в отдельной задаче: отмена вызывающего future
    /// (тайм-аут или обрыв HTTP-запроса) не прерывает замену посередине — после остановки
    /// прежних акторов новые запускаются или выполняется откат.
    async fn run_detached<T, F, Fut>(&self, f: F) -> Result<T>
    where
        F: FnOnce(Arc<Self>) -> Fut,
        Fut: std::future::Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let mgr = self
            .self_ref
            .upgrade()
            .ok_or_else(|| OpenKkmError::Internal("Менеджер устройств остановлен".into()))?;
        tokio::spawn(f(mgr)).await.map_err(|e| {
            OpenKkmError::Internal(format!("Задача изменения устройств прервана: {e}"))
        })?
    }

    pub async fn upsert_device(&self, cfg: DeviceConfig) -> Result<()> {
        self.run_detached(move |mgr| async move {
            let _guard = mgr.lock_devices().await?;
            mgr.upsert_locked(cfg).await
        })
        .await
    }

    async fn upsert_locked(&self, cfg: DeviceConfig) -> Result<()> {
        let num = cfg.num_device;
        self.replace_slots(vec![cfg], Some(&[num])).await
    }

    /// Перенос устройства в другой слот одной операцией [`Self::replace_slots`]: при ошибке
    /// запуска на новом номере прежнее устройство возвращается на старый.
    async fn move_slot_locked(
        &self,
        old_num: u32,
        mut cfg: DeviceConfig,
        new_num: u32,
    ) -> Result<()> {
        cfg.num_device = new_num;
        self.replace_slots(vec![cfg], Some(&[old_num, new_num]))
            .await
    }

    /// Заменяет устройства слотов `slots` (все слоты — `None`) на `devices` с откатом
    /// при ошибке.
    async fn replace_slots(
        &self,
        mut devices: Vec<DeviceConfig>,
        slots: Option<&[u32]>,
    ) -> Result<()> {
        let previous = self.config.read().await.devices.clone();
        let affected = |num: u32| slots.is_none_or(|s| s.contains(&num));
        for cfg in &mut devices {
            // Пути к нативным библиотекам (ДТО 10 АТОЛ, pilot_nt Сбербанка) принимаются только из
            // доверенных системных каталогов: иначе через API можно загрузить чужую DLL.
            {
                use crate::library_paths::{
                    validate_optional_native_library_path, NativeLibraryKind,
                };
                if let Some(atol) = cfg.atol.as_ref() {
                    validate_optional_native_library_path(
                        NativeLibraryKind::AtolFptr10,
                        atol.dto10_library_path.as_deref(),
                    )?;
                }
                if let Some(sb) = cfg.sberbank.as_ref() {
                    validate_optional_native_library_path(
                        NativeLibraryKind::SberbankPilotNt,
                        sb.pilot_library_path.as_deref(),
                    )?;
                }
            }
            // Пароль облачной кассы уходит по адресу API: только https (http — лишь для
            // адреса на этом компьютере).
            if let Some(s) = cfg
                .atol_online
                .as_ref()
                .filter(|_| cfg.kind == DeviceKind::AtolOnline)
            {
                s.checked_base_url()?;
            }
            if let TransportConfig::DualConnectorDll { dll_path, .. } = &cfg.transport {
                use openkkm_driver_inpas::dualconnector_dll::DualConnectorDllClient;
                if cfg.kind != DeviceKind::InpasSmartSale {
                    return Err(OpenKkmError::InvalidRequest(
                        "DLL предназначена только для INPAS".into(),
                    ));
                }
                DualConnectorDllClient::new(dll_path.clone())?;
                if let Some(old) = previous.iter().find(|d| {
                    d.num_device == cfg.num_device
                        && d.kind == DeviceKind::InpasSmartSale
                        && matches!(d.transport, TransportConfig::Serial { .. })
                }) {
                    let tid = Self::known_tid(old).ok_or_else(|| {
                        OpenKkmError::InvalidRequest(
                            "Для переключения укажите TerminalID в настройках COM-терминала".into(),
                        )
                    })?;
                    if Self::known_tid(cfg).is_some_and(|id| id != tid) {
                        return Err(OpenKkmError::Conflict("TerminalID не совпадает".into()));
                    }
                    cfg.inpas.get_or_insert_with(Default::default).terminal_id = tid.into();
                    cfg.hardware_id = Some(format!("inpas:{tid}"));
                }
            }
        }
        let mut old_nums: Vec<_> = self
            .actors
            .iter()
            .map(|h| *h.key())
            .filter(|n| affected(*n))
            .collect();
        old_nums.sort_unstable();
        // Фоновая операция на любом из затрагиваемых слотов — ничего не останавливаем:
        // иначе свободные слоты были бы остановлены, а конфигурация осталась прежней.
        if let Some(busy) = old_nums.iter().find(|n| self.slot_in_flight(**n)) {
            return Err(OpenKkmError::DeviceInactive(format!(
                "На устройстве №{busy} ещё идёт операция — дождитесь её завершения"
            )));
        }
        let mut stopped = Vec::new();
        for n in old_nums {
            if let Err(e) = self.stop_slot(n).await {
                // Откат: уже остановленные слоты запускаются с прежними настройками.
                for num in stopped {
                    if let Some(old) = previous.iter().find(|d| d.num_device == num) {
                        if let Err(err) = self.spawn_device_actor(old.clone()) {
                            tracing::error!(num_device = num, %err, "Не удалось вернуть устройство после ошибки замены");
                        }
                    }
                }
                return Err(e);
            }
            stopped.push(n);
        }
        let result = async {
            for cfg in &devices {
                self.spawn_device_actor(cfg.clone())?;
                if cfg.enabled && matches!(cfg.transport, TransportConfig::DualConnectorDll { .. })
                {
                    let invalid =
                        || OpenKkmError::DeviceInactive("Нет ответа при проверке INPAS".into());
                    let mut rx = self
                        .actors
                        .get(&cfg.num_device)
                        .ok_or_else(invalid)?
                        .status_rx
                        .clone();
                    let snap = rx
                        .wait_for(|s| s.health == DeviceHealth::Online || s.last_error.is_some())
                        .await
                        .map_err(|_| invalid())?;
                    if let Some(err) = &snap.last_error {
                        return Err(OpenKkmError::DeviceInactive(err.clone()));
                    }
                }
            }
            let mut config = self.config.write().await;
            *config = self.patch_and_save(&config, |next| {
                next.devices.retain(|d| !affected(d.num_device));
                next.devices.extend(devices.iter().cloned());
                next.devices.sort_by_key(|d| d.num_device);
            })?;
            Ok(())
        }
        .await;
        if result.is_err() {
            // Откат выполняется полностью: ошибка на одном слоте не прерывает остальные.
            for d in devices {
                if let Err(err) = self.stop_slot(d.num_device).await {
                    tracing::error!(num_device = d.num_device, %err, "Откат замены: не удалось остановить новое устройство");
                }
            }
            for old in previous.into_iter().filter(|d| affected(d.num_device)) {
                let num = old.num_device;
                if let Err(err) = self.spawn_device_actor(old) {
                    tracing::error!(num_device = num, %err, "Откат замены: не удалось вернуть устройство");
                }
            }
        }
        result
    }

    pub async fn remove_device(&self, num_device: u32) -> Result<bool> {
        self.run_detached(move |mgr| async move {
            let _guard = mgr.lock_devices().await?;
            mgr.remove_locked(num_device).await
        })
        .await
    }

    async fn remove_locked(&self, num_device: u32) -> Result<bool> {
        let previous = self
            .config
            .read()
            .await
            .devices
            .iter()
            .find(|d| d.num_device == num_device)
            .cloned();
        let existed = self.stop_slot(num_device).await?;
        if let Err(e) = self
            .save_config_with(|cfg| cfg.devices.retain(|d| d.num_device != num_device))
            .await
        {
            // Удаление не сохранено — устройство возвращается в работу, как в конфигурации.
            if let Some(old) = previous.filter(|_| existed) {
                if let Err(err) = self.spawn_device_actor(old) {
                    tracing::error!(num_device, %err, "Откат удаления: не удалось вернуть устройство");
                }
            }
            return Err(e);
        }
        Ok(existed)
    }

    /// Force-reconnect all enabled devices in parallel (returns `(online_ok, total_enabled)`).
    pub async fn reconnect_all_devices(&self) -> (usize, usize) {
        self.reconnect_devices_filtered(false).await
    }

    /// Force-reconnect only currently Offline enabled devices (returns `(online_ok, attempted)`).
    pub async fn reconnect_offline_devices(&self) -> (usize, usize) {
        self.reconnect_devices_filtered(true).await
    }

    async fn reconnect_devices_filtered(&self, only_offline: bool) -> (usize, usize) {
        let targets: Vec<mpsc::Sender<ActorMsg>> = self
            .actors
            .iter()
            .filter(|e| {
                e.config.enabled
                    && !e.in_flight.load(Ordering::SeqCst)
                    && (!only_offline || e.status_rx.borrow().health == DeviceHealth::Offline)
            })
            .map(|e| e.tx.clone())
            .collect();
        let total = targets.len();
        let mut tasks = Vec::with_capacity(total);
        for tx in targets {
            tasks.push(tokio::spawn(async move {
                let (rtx, rrx) = oneshot::channel();
                let res = tokio::time::timeout(Duration::from_secs(5), async {
                    tx.send(ActorMsg::Reconnect(rtx)).await.ok()?;
                    rrx.await.ok()
                })
                .await;
                matches!(res, Ok(Some(Ok(()))))
            }));
        }
        let mut ok_count = 0usize;
        for t in tasks {
            if matches!(t.await, Ok(true)) {
                ok_count += 1;
            }
        }
        (ok_count, total)
    }

    /// На устройстве идёт операция: команда передана актору и не завершена или драйвер
    /// ведёт фоновую операцию (например, оплату на PIN-pad после тайм-аута).
    pub(crate) fn device_has_operation(&self, num: u32) -> bool {
        self.busy_devices.get(&num).is_some_and(|n| *n > 0) || self.slot_in_flight(num)
    }

    /// Настройки и поколение актора слота `num`.
    pub(crate) fn device_slot(&self, num: u32) -> Option<(DeviceConfig, u64)> {
        self.actors
            .get(&num)
            .map(|h| (h.config.clone(), h.generation))
    }

    /// Все работающие слоты: (настройки, поколение актора).
    pub(crate) fn device_slots(&self) -> Vec<(DeviceConfig, u64)> {
        let mut v: Vec<(DeviceConfig, u64)> = self
            .actors
            .iter()
            .map(|h| (h.config.clone(), h.generation))
            .collect();
        v.sort_by_key(|(c, _)| c.num_device);
        v
    }

    /// Занять слоты `nums` для перезапуска связи (все или ни одного); `None` — на одном из
    /// них перезапуск уже выполняется.
    pub(crate) fn begin_link_restart(&self, nums: &[u32]) -> Option<LinkRestartGuard> {
        let mut guard = LinkRestartGuard {
            set: Arc::clone(&self.link_restarts),
            nums: Vec::new(),
        };
        guard.extend(nums).ok()?;
        Some(guard)
    }

    /// Отправитель сообщений актору слота `num` именно поколения `generation`: слот мог
    /// быть заменён другим экземпляром.
    fn actor_tx(&self, num: u32, generation: u64) -> Result<mpsc::Sender<ActorMsg>> {
        let h = self
            .actors
            .get(&num)
            .ok_or_else(|| OpenKkmError::DeviceNotFound(format!("Устройство №{num} не найдено")))?;
        if h.generation != generation {
            return Err(OpenKkmError::Conflict(format!(
                "Устройство №{num} было заменено во время перезапуска связи"
            )));
        }
        Ok(h.tx.clone())
    }

    async fn ask_actor(
        num: u32,
        tx: mpsc::Sender<ActorMsg>,
        msg: ActorMsg,
        rrx: oneshot::Receiver<Result<()>>,
        limit: Duration,
    ) -> Result<()> {
        let answer = tokio::time::timeout(limit, async {
            tx.send(msg).await.ok()?;
            rrx.await.ok()
        })
        .await;
        match answer {
            Ok(Some(res)) => res,
            Ok(None) => Err(OpenKkmError::DeviceInactive(format!(
                "Устройство №{num} не ответило"
            ))),
            Err(_) => Err(OpenKkmError::DeviceInactive(format!(
                "Устройство №{num} не ответило вовремя"
            ))),
        }
    }

    /// Закрыть соединение с устройством (экземпляр `generation`) до
    /// [`Self::resume_device_link`] или удаления возвращённой приостановки: COM-порт и
    /// библиотека терминала освобождаются, команды отклоняются.
    pub(crate) async fn suspend_device_link(
        &self,
        num: u32,
        generation: u64,
    ) -> Result<LinkSuspension> {
        self.suspend_device_link_within(num, generation, LINK_SUSPEND_REPLY_LIMIT)
            .await
    }

    pub(crate) async fn suspend_device_link_within(
        &self,
        num: u32,
        generation: u64,
        limit: Duration,
    ) -> Result<LinkSuspension> {
        let tx = self.actor_tx(num, generation)?;
        let (alive, lease) = oneshot::channel();
        // Приостановка создаётся до отправки: если ответ не дождались, она удаляется
        // здесь же, и актор либо проигнорирует запрос, либо сразу снимет приостановку.
        let suspension = LinkSuspension {
            num,
            generation,
            lease_id: next_link_id(),
            _alive: alive,
        };
        let (rtx, rrx) = oneshot::channel();
        let msg = ActorMsg::Suspend {
            lease_id: suspension.lease_id,
            lease,
            reply: rtx,
        };
        Self::ask_actor(num, tx, msg, rrx, limit).await?;
        Ok(suspension)
    }

    /// Снять приостановку `suspension` и переподключиться к устройству (повтор безопасен:
    /// актор с другой или снятой приостановкой ничего не делает).
    pub(crate) async fn resume_device_link(&self, suspension: LinkSuspension) -> Result<()> {
        let tx = self.actor_tx(suspension.num, suspension.generation)?;
        let (rtx, rrx) = oneshot::channel();
        let msg = ActorMsg::Resume {
            lease_id: suspension.lease_id,
            reply: rtx,
        };
        let res = Self::ask_actor(suspension.num, tx, msg, rrx, LINK_RESUME_REPLY_LIMIT).await;
        // Удаление после ответа: закрытие аренды уже ничего не меняет.
        drop(suspension);
        res
    }

    /// Выполнить команду только чтения (проверку связи после перезапуска) именно на
    /// экземпляре актора `generation`: если слот заменён, команда не отправляется (ошибка),
    /// и отчёт не подтвердит связь с другим устройством. Ответ — не позже `limit`.
    pub(crate) async fn execute_on_generation(
        &self,
        num: u32,
        generation: u64,
        req: CommandRequest,
        limit: Duration,
    ) -> Result<CommandResponse> {
        if !is_read_only_command(&req.command) {
            return Err(OpenKkmError::InvalidRequest(format!(
                "Команда {} не может выполняться в обход журнала команд",
                req.command
            )));
        }
        let tx = self.actor_tx(num, generation)?;
        let _busy = DeviceBusyGuard::new(&self.busy_devices, num);
        let (reply_tx, reply_rx) = oneshot::channel();
        let answer = tokio::time::timeout(limit, async {
            tx.send(ActorMsg::Execute {
                request: Box::new(req),
                reply: reply_tx,
            })
            .await
            .ok()?;
            reply_rx.await.ok()
        })
        .await;
        match answer {
            Ok(Some(res)) => res,
            Ok(None) => Err(OpenKkmError::DeviceInactive(format!(
                "Устройство №{num} не ответило"
            ))),
            Err(_) => Err(OpenKkmError::DeviceInactive(format!(
                "Устройство №{num} не ответило за {} с",
                limit.as_secs()
            ))),
        }
    }

    async fn confirm_dc(url: &str) -> Result<Option<String>> {
        use openkkm_driver_inpas::{
            dualconnector::DualConnectorHttpClient,
            protocol::{ops, tags, SmartSaleMessage},
        };
        let client = DualConnectorHttpClient::new(url.into())?;
        let mut ping = SmartSaleMessage::new();
        ping.set_str(tags::OPERATION_CODE, ops::SERVICE);
        ping.set_str(tags::COMMAND_MODE, "1");
        let limit = Duration::from_secs(3);
        let invalid = || OpenKkmError::DeviceNotFound("Сервис DualConnector не подтверждён".into());
        let reply = tokio::time::timeout(limit, client.exchange(&ping, limit))
            .await
            .map_err(|_| invalid())??;
        if reply.get_str(tags::OPERATION_CODE).as_deref() != Some(ops::SERVICE)
            || ![
                tags::TERMINAL_ID,
                tags::STATUS,
                tags::COMMAND_RESULT,
                tags::DEVICE_SER_NUMBER,
            ]
            .iter()
            .any(|&tag| reply.get_str(tag).is_some_and(|s| !s.trim().is_empty()))
        {
            return Err(invalid());
        }
        Ok(reply
            .get_str(tags::TERMINAL_ID)
            .filter(|s| !s.trim().is_empty()))
    }

    fn known_tid(d: &DeviceConfig) -> Option<&str> {
        d.inpas
            .as_ref()
            .map(|i| i.terminal_id.trim())
            .filter(|s| !s.is_empty() && *s != "00000001")
    }
    fn terminal_matches(d: &DeviceConfig, tid: Option<&str>) -> bool {
        tid.is_some() && Self::known_tid(d) == tid
    }

    fn unique_terminal(devices: &[DeviceConfig], tid: Option<&str>) -> Option<DeviceConfig> {
        let mut candidates = devices
            .iter()
            .filter(|d| d.kind == DeviceKind::InpasSmartSale && Self::terminal_matches(d, tid));
        let first = candidates.next()?;
        candidates.next().is_none().then(|| first.clone())
    }

    pub async fn switch_inpas_to_dualconnector_http(&self, url: String) -> Result<u32> {
        let tid = Self::confirm_dc(&url).await?;
        self.run_detached(move |mgr| async move { mgr.switch_inpas_http_locked(url, tid).await })
            .await
    }

    async fn switch_inpas_http_locked(&self, url: String, tid: Option<String>) -> Result<u32> {
        let _guard = self.lock_devices().await?;
        let mut dev = Self::unique_terminal(&self.config.read().await.devices, tid.as_deref())
            .filter(|d| {
                d.enabled && d.auto_managed && matches!(d.transport, TransportConfig::Serial { .. })
            })
            .ok_or_else(|| {
                OpenKkmError::DeviceNotFound(
                    "Нет подходящего автоматического слота INPAS с совпадающим TerminalID".into(),
                )
            })?;
        dev.transport = TransportConfig::Http {
            url,
            timeout_ms: 60_000,
        };
        if let Some(id) = tid {
            dev.inpas.get_or_insert_with(Default::default).terminal_id = id;
        }
        let slot = dev.num_device;
        self.upsert_locked(dev).await?;
        Ok(slot)
    }

    /// Switch an existing Serial INPAS slot to the installed official `DualConnector.dll`
    /// (releases COM port immediately and uses the bank-configured PC Host-Proxy automatically).
    pub async fn switch_inpas_to_dualconnector_dll(&self, num_device: u32) -> Result<u32> {
        self.run_detached(move |mgr| async move { mgr.switch_inpas_dll_locked(num_device).await })
            .await
    }

    async fn switch_inpas_dll_locked(&self, num_device: u32) -> Result<u32> {
        let _guard = self.lock_devices().await?;
        let mut dev = self
            .config
            .read()
            .await
            .devices
            .iter()
            .find(|d| {
                d.enabled
                    && d.num_device == num_device
                    && d.kind == DeviceKind::InpasSmartSale
                    && matches!(d.transport, TransportConfig::Serial { .. })
            })
            .cloned()
            .ok_or_else(|| {
                OpenKkmError::DeviceNotFound(
                    "Нет активного слота INPAS на COM-порте для переключения".into(),
                )
            })?;

        dev.transport = TransportConfig::DualConnectorDll {
            dll_path: None,
            timeout_ms: 60_000,
        };
        let slot = dev.num_device;
        self.upsert_locked(dev).await?;
        Ok(slot)
    }

    /// Normalize standard POS slot numbers when a sole real KKT drifted off slot 1
    /// or a sole real acquiring terminal drifted off slot 2 (e.g. onto slot 3).
    pub async fn normalize_standard_slots(&self) -> usize {
        self.run_detached(|mgr| async move { Ok(mgr.normalize_standard_slots_inner().await) })
            .await
            .unwrap_or(0)
    }

    async fn normalize_standard_slots_inner(&self) -> usize {
        let Ok(_guard) = self.lock_devices().await else {
            return 0;
        };
        let mut moved = 0usize;
        let snapshot = self.config.read().await.devices.clone();

        let real_fiscals: Vec<&DeviceConfig> = snapshot
            .iter()
            .filter(|d| d.enabled && d.kind.is_fiscal() && d.kind != DeviceKind::KktEmulator)
            .collect();
        if real_fiscals.len() == 1 && real_fiscals[0].num_device != 1 {
            let slot_1_free = !snapshot.iter().any(|d| d.num_device == 1);
            if slot_1_free {
                let old_num = real_fiscals[0].num_device;
                let moved_cfg = real_fiscals[0].clone();
                if self.move_slot_locked(old_num, moved_cfg, 1).await.is_ok() {
                    moved += 1;
                }
            }
        }

        let snapshot2 = self.config.read().await.devices.clone();
        let real_acqs: Vec<&DeviceConfig> = snapshot2
            .iter()
            .filter(|d| d.enabled && d.kind.is_acquiring() && d.kind != DeviceKind::GateEmulator)
            .collect();
        if real_acqs.len() == 1 && real_acqs[0].num_device != 2 {
            let slot_2_free = !snapshot2.iter().any(|d| d.num_device == 2);
            if slot_2_free {
                let old_num = real_acqs[0].num_device;
                let moved_cfg = real_acqs[0].clone();
                if self.move_slot_locked(old_num, moved_cfg, 2).await.is_ok() {
                    moved += 1;
                }
            }
        }
        moved
    }

    /// Collect transport endpoints currently held by `Online` devices.
    pub fn busy_online_endpoints(&self) -> std::collections::HashSet<String> {
        self.actors
            .iter()
            .filter(|h| h.config.enabled && h.status_rx.borrow().health == DeviceHealth::Online)
            .filter_map(|h| Self::endpoint(&h.config.transport))
            .collect()
    }

    fn endpoint(transport: &TransportConfig) -> Option<String> {
        match transport {
            TransportConfig::UsbAuto => Some("usb://atol".into()),
            TransportConfig::Serial { port, .. } => Some(format!(
                "serial://{}",
                openkkm_transport::serial::canonical_port_name(port)
            )),
            TransportConfig::Tcp { host, port, .. } => Some(format!("tcp://{host}:{port}")),
            TransportConfig::Http { url, .. } => Some(url.trim_end_matches('/').to_owned()),
            TransportConfig::DualConnectorDll { dll_path, .. } => Some(format!(
                "dualconnector-dll://{}",
                dll_path.as_deref().unwrap_or("auto")
            )),
            TransportConfig::Virtual => None,
        }
    }

    /// Порт остаётся за устройством даже при неудачном создании драйвера.
    pub fn discovery_busy_endpoints(&self) -> std::collections::HashSet<String> {
        let mut busy: std::collections::HashSet<_> = self
            .actors
            .iter()
            .filter(|h| h.config.enabled)
            .filter_map(|h| Self::endpoint(&h.config.transport))
            .collect();
        if let Ok(cfg) = self.config.try_read() {
            busy.extend(
                cfg.devices
                    .iter()
                    .filter(|d| d.enabled)
                    .filter_map(|d| Self::endpoint(&d.transport)),
            );
        }
        busy
    }

    /// Apply a list of discovered physical devices using true Plug-and-Play rules:
    /// 1. If a device with the same `hardware_id` already exists (e.g. Windows moved ATOL from
    ///    COM3 -> COM7 or DHCP changed PAX Q25 IP), hot-rebind that exact `NumDevice` slot!
    /// 2. Otherwise, auto-assign `NumDevice = 1` for the first real KKT and `NumDevice = 2`
    ///    for the first real acquiring terminal (replacing auto-managed emulators if enabled).
    ///
    /// Применение выполняется отвязанной задачей ([`Self::run_detached`]): отмена вызывающего
    /// future (тайм-аут или обрыв ручного `/api/discover`) не прерывает замену актора
    /// посередине — после остановки прежнего новый запускается или выполняется откат.
    pub async fn apply_discovered_devices(&self, discovered: &[DiscoveredDevice]) -> Vec<u32> {
        let discovered = discovered.to_vec();
        self.run_detached(move |mgr| async move {
            Ok(mgr.apply_discovered_devices_inner(&discovered).await)
        })
        .await
        .unwrap_or_default()
    }

    async fn apply_discovered_devices_inner(&self, discovered: &[DiscoveredDevice]) -> Vec<u32> {
        let mut updated_slots = Vec::new();
        let replace_emu = self
            .config
            .read()
            .await
            .discovery
            .replace_emulators_with_real;

        for discovered_device in discovered {
            let mut candidate = discovered_device.clone();
            let dc = candidate.kind == DeviceKind::InpasSmartSale
                && matches!(candidate.transport, TransportConfig::Http { .. });
            if dc {
                if let TransportConfig::Http { url, .. } = &candidate.transport {
                    let Ok(tid) = Self::confirm_dc(url).await else {
                        continue;
                    };
                    if candidate.terminal_id.is_some() && candidate.terminal_id != tid {
                        continue;
                    }
                    candidate.terminal_id = tid;
                }
            }
            let dev = &candidate;
            let Ok(_guard) = self.lock_devices().await else {
                continue;
            };
            let current_devices = self.config.read().await.devices.clone();

            let connector = dc || matches!(dev.transport, TransportConfig::DualConnectorDll { .. });
            if connector
                && current_devices
                    .iter()
                    .any(|d| d.kind == DeviceKind::InpasSmartSale)
            {
                let Some(old) = Self::unique_terminal(&current_devices, dev.terminal_id.as_deref())
                else {
                    continue;
                };
                if !old.enabled
                    || !old.auto_managed
                    || !matches!(old.transport, TransportConfig::Serial { .. })
                    || self.actors.get(&old.num_device).is_none_or(|h| {
                        let snap = h.status_rx.borrow();
                        snap.health != DeviceHealth::Offline || snap.last_error.is_none()
                    })
                {
                    continue;
                }
                let mut replacement = old.clone();
                replacement.transport = dev.transport.clone();
                if self.upsert_locked(replacement).await.is_ok() {
                    updated_slots.push(old.num_device);
                }
                continue;
            }

            // Case 1: Match existing device by stable hardware_id (COM/IP drift self-healing!)
            if let Some(existing) = current_devices
                .iter()
                .find(|d| d.hardware_id.as_deref() == Some(dev.hardware_id.as_str()))
            {
                if !existing.enabled
                    || !existing.auto_managed
                    || (dc && !Self::terminal_matches(existing, dev.terminal_id.as_deref()))
                {
                    continue;
                }
                let same_transport = serde_json::to_string(&existing.transport).ok()
                    == serde_json::to_string(&dev.transport).ok();
                if same_transport {
                    // Never restart an actor onto the exact same COM/IP transport it already owns;
                    // reconnecting an Offline actor is handled directly via ActorMsg::Reconnect.
                    continue;
                }
                let mut rebound =
                    dev.to_device_config(existing.num_device, Some(existing.id_device.clone()));
                // Preserve user custom label and device settings while updating transport
                if !existing.name.trim().is_empty() {
                    rebound.name = existing.name.clone();
                }
                if existing.atol.is_some() {
                    rebound.atol = existing.atol.clone();
                }
                if existing.inpas.is_some() {
                    let mut inp = existing.inpas.clone().unwrap_or_default();
                    if let Some(ref tid) = dev.terminal_id {
                        if !tid.is_empty() {
                            inp.terminal_id = tid.clone();
                        }
                    }
                    rebound.inpas = Some(inp);
                }
                tracing::info!(
                    num_device = rebound.num_device,
                    hw_id = %dev.hardware_id,
                    transport = ?rebound.transport,
                    "Plug-and-Play auto-rebound existing device to new port/IP"
                );
                if self.upsert_locked(rebound.clone()).await.is_ok() {
                    updated_slots.push(rebound.num_device);
                }
                continue;
            }

            // Case 1c: Match existing device of the SAME kind on the SAME transport whose hardware_id
            // is still provisional (e.g. COM6 upgraded from unknown TID "inpas:serial:COM6" to real
            // "inpas:95039854"). A slot with a KNOWN different serial/TID/MAC is never taken over:
            // иначе оплата для слота ушла бы на чужой терминал (другой TID — другой мерчант).
            let dev_tr_json = serde_json::to_string(&dev.transport).ok();
            let preferred_slot = if dev.kind.is_fiscal() { 1 } else { 2 };
            let same_transport = |d: &DeviceConfig| {
                d.kind == dev.kind && serde_json::to_string(&d.transport).ok() == dev_tr_json
            };
            if let Some(foreign) = current_devices.iter().find(|d| {
                same_transport(d) && !is_provisional_hardware_id(d.hardware_id.as_deref())
            }) {
                tracing::warn!(
                    num_device = foreign.num_device,
                    slot_hw_id = ?foreign.hardware_id,
                    found_hw_id = %dev.hardware_id,
                    "На транспорте слота найдено другое устройство (другой серийный номер/TID); \
                     автоматическая перепривязка запрещена, проверьте настройки"
                );
                continue;
            }
            if let Some(existing_same) = current_devices
                .iter()
                .find(|d| same_transport(d) && is_provisional_hardware_id(d.hardware_id.as_deref()))
            {
                if !existing_same.enabled || !existing_same.auto_managed {
                    continue;
                }
                let mut rebound = dev.to_device_config(
                    existing_same.num_device,
                    Some(existing_same.id_device.clone()),
                );
                if !existing_same.name.trim().is_empty() {
                    rebound.name = existing_same.name.clone();
                }
                if existing_same.atol.is_some() {
                    rebound.atol = existing_same.atol.clone();
                }
                if existing_same.inpas.is_some() {
                    let mut inp = existing_same.inpas.clone().unwrap_or_default();
                    if let Some(ref tid) = dev.terminal_id {
                        if !tid.is_empty() {
                            inp.terminal_id = tid.clone();
                        }
                    }
                    rebound.inpas = Some(inp);
                }
                tracing::info!(
                    num_device = rebound.num_device,
                    old_hw_id = ?existing_same.hardware_id,
                    new_hw_id = %dev.hardware_id,
                    "Plug-and-Play upgraded existing slot in-place without creating duplicate"
                );
                if self.upsert_locked(rebound.clone()).await.is_ok() {
                    updated_slots.push(rebound.num_device);
                }
                continue;
            }

            // Case 2: Brand-new physical device — pick preferred default slot
            // Slot 1 = first KKT, Slot 2 = first Acquiring terminal
            let target_slot = match current_devices
                .iter()
                .find(|d| d.num_device == preferred_slot)
            {
                None => preferred_slot,
                Some(occ)
                    if replace_emu
                        && occ.auto_managed
                        && matches!(
                            occ.kind,
                            DeviceKind::KktEmulator | DeviceKind::GateEmulator
                        ) =>
                {
                    preferred_slot
                }
                Some(_) => {
                    let max_num = current_devices
                        .iter()
                        .map(|d| d.num_device)
                        .max()
                        .unwrap_or(2);
                    max_num + 1
                }
            };

            let new_cfg = dev.to_device_config(target_slot, None);
            tracing::info!(
                num_device = target_slot,
                name = %new_cfg.name,
                hw_id = %dev.hardware_id,
                transport = ?new_cfg.transport,
                "Plug-and-Play auto-provisioned new device"
            );
            if self.upsert_locked(new_cfg).await.is_ok() {
                updated_slots.push(target_slot);
            }
        }
        updated_slots
    }

    /// Run an on-demand Plug-and-Play hardware scan and auto-configure discovered devices.
    /// Serialized behind `discovery_lock` so watcher, UI and wizard never probe the same port simultaneously.
    pub async fn run_discovery_once(&self) -> Vec<DiscoveredDevice> {
        self.run_discovery(false).await
    }

    /// Скан, запрошенный пользователем (кнопка в Web UI или меню трея): зонд DualConnector
    /// выполняется сразу, без минимального интервала фонового скана.
    pub async fn run_discovery_manual(&self) -> Vec<DiscoveredDevice> {
        self.run_discovery(true).await
    }

    /// Параметры активного зондирования: флаги из `[discovery]`, запрет зонда DualConnector,
    /// пока эквайринговое устройство выполняет операцию, и интервал зонда DLL
    /// (для ручного скана — без ограничения).
    fn scan_options(
        &self,
        disc: &openkkm_core::config::DiscoveryConfig,
        manual: bool,
    ) -> openkkm_discovery::ScanOptions {
        let mut opts = openkkm_discovery::ScanOptions {
            probe_unknown_serial: disc.probe_unknown_serial,
            probe_unknown_lan: disc.probe_unknown_lan,
            acquiring_busy: self.acquiring_busy(),
            ..Default::default()
        };
        if manual {
            opts.dll_probe_min_interval = Duration::ZERO;
        }
        opts
    }

    /// Эквайринговое устройство сейчас выполняет команду.
    pub fn acquiring_busy(&self) -> bool {
        self.busy_devices.iter().any(|e| {
            *e.value() > 0
                && self
                    .actors
                    .get(e.key())
                    .is_some_and(|h| h.config.kind.is_acquiring())
        }) || self
            .actors
            .iter()
            .any(|h| h.config.kind.is_acquiring() && h.in_flight.load(Ordering::SeqCst))
    }

    /// Выполняется фискальная, банковская или иная меняющая состояние команда: штатная
    /// остановка сервера в этот момент оставила бы операцию с неизвестным исходом.
    pub fn has_active_command(&self) -> bool {
        self.active_commands.load(Ordering::SeqCst) > 0 || self.any_in_flight()
    }

    /// Устройству передана команда (любая, в том числе только чтения — например,
    /// асинхронная проверка связи с терминалом): штатная остановка ждёт её завершения.
    pub fn has_device_work(&self) -> bool {
        self.busy_devices.iter().any(|e| *e.value() > 0)
    }

    async fn run_discovery(&self, manual: bool) -> Vec<DiscoveredDevice> {
        let _guard = self.discovery_lock.lock().await;
        let disc_cfg = self.config.read().await.discovery.clone();
        let busy = self.discovery_busy_endpoints();
        let opts = self.scan_options(&disc_cfg, manual);
        let found = openkkm_discovery::scan_all_with(&disc_cfg, &busy, &opts).await;
        if !found.is_empty() {
            let _ = self.apply_discovered_devices(&found).await;
            let summary: Vec<String> = found.iter().map(|d| format!("{:?}", d.kind)).collect();
            let msg = format!("Plug & Play found {}: {}", found.len(), summary.join(", "));
            self.audit.log_system("INFO", &msg);
            self.telemetry.report_event(
                "discovery",
                None,
                Some("PlugAndPlay".to_string()),
                None,
                None,
                Some(&msg),
                None,
            );
        }
        found
    }

    /// Spawn continuous background Plug-and-Play hot-plug watcher (USB/COM + LAN self-healing).
    pub fn spawn_plug_and_play_watcher(self: &Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let disc_cfg = mgr.config.read().await.discovery.clone();
            if !disc_cfg.enabled {
                tracing::info!("Plug-and-Play auto-discovery disabled in config");
                return;
            }
            let interval = Duration::from_secs(disc_cfg.scan_interval_secs.max(2));
            tracing::info!(
                interval_secs = interval.as_secs(),
                scan_lan = disc_cfg.scan_lan,
                "Plug-and-Play hot-plug watcher started"
            );

            // Initial startup scan (USB + LAN)
            let _ = mgr.run_discovery_once().await;
            let mut last_sig = openkkm_discovery::serial_port_signature_async().await;
            let mut ticks_since_lan = 0u32;

            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            tracing::info!("Plug-and-Play watcher stopped");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(interval) => {
                        let cur_sig = openkkm_discovery::serial_port_signature_async().await;
                        let any_offline = mgr.snapshots().iter().any(|s| {
                            s.health == DeviceHealth::Offline
                        });
                        ticks_since_lan = ticks_since_lan.saturating_add(1);

                        // Probe immediately when USB topology changes, or reconnect Offline actors every ~30s
                        if cur_sig != last_sig {
                            tracing::info!("USB topology changed — triggering Plug-and-Play rescan");
                            let _ = mgr.run_discovery_once().await;
                            let _ = mgr.reconnect_offline_devices().await;
                            last_sig = cur_sig;
                            ticks_since_lan = 0;
                        } else if any_offline && ticks_since_lan >= 10 {
                            tracing::info!("Offline devices present — retrying reconnect and LAN discovery");
                            let _ = mgr.reconnect_offline_devices().await;
                            let _ = mgr.run_discovery_once().await;
                            ticks_since_lan = 0;
                        }
                    }
                }
            }
        });
    }

    pub fn audit(&self) -> &Arc<AuditLogger> {
        &self.audit
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<LiveServerEvent> {
        self.events_tx.subscribe()
    }

    /// Токен захвата порта этого экземпляра (опубликован в каталоге данных при запуске).
    pub fn set_takeover_token(&self, token: crate::service::TakeoverToken) {
        let _ = self.takeover_token.set(token);
    }

    /// Предъявлен ли верный токен захвата порта; без опубликованного токена — нет.
    pub fn takeover_token_matches(&self, presented: &str) -> bool {
        self.takeover_token
            .get()
            .is_some_and(|t| t.matches(presented))
    }

    /// Сигнал остановки сервера: завершает потоки событий (SSE).
    pub fn begin_shutdown(&self) {
        self.stopping_tx.send_replace(true);
    }

    /// Подписка на сигнал остановки сервера (`true` — сервер останавливается).
    pub fn subscribe_stopping(&self) -> watch::Receiver<bool> {
        self.stopping_tx.subscribe()
    }

    /// Обновление безопасно только при подтверждённом закрытии всех смен.
    pub fn is_any_shift_open(&self) -> bool {
        let Ok(_idle) = self.lifecycle.try_write() else {
            return true;
        };
        let Ok(config) = self.config.try_read() else {
            return true;
        };
        config.devices.iter().any(|d| {
            // У облачной кассы нет смены на рабочем месте: её ведёт сервис.
            d.enabled
                && d.kind.is_fiscal()
                && !d.kind.is_cloud()
                && self.permitted(d)
                && self.actors.get(&d.num_device).is_none_or(|h| {
                    h.tx.is_closed()
                        || h.status_rx.borrow().health != DeviceHealth::Online
                        || !h.shift_closed.load(Ordering::Acquire)
                })
        })
    }

    fn permitted(&self, d: &DeviceConfig) -> bool {
        self.allow_emulator || !matches!(d.kind, DeviceKind::KktEmulator | DeviceKind::GateEmulator)
    }

    /// Сохраняет настройки автообновления (сначала на диск, затем в память). Применять их
    /// к модулю обновления можно только после успешного сохранения.
    pub async fn update_updater_config(&self, next: UpdateConfig) -> Result<()> {
        self.save_config_with(|cfg| cfg.updater = next.clone())
            .await?;
        Ok(())
    }

    /// Изменить настройки автообновления относительно сохранённой конфигурации (а не
    /// снимка работающего автообновления) и сохранить; возвращает сохранённые настройки.
    pub async fn patch_updater_config<F>(&self, patch: F) -> Result<UpdateConfig>
    where
        F: Fn(&mut UpdateConfig),
    {
        Ok(self
            .save_config_with(|cfg| patch(&mut cfg.updater))
            .await?
            .updater)
    }

    /// Main entry point for `POST /Execute` and Native Messaging AddIn commands.
    ///
    /// Ответ возвращается не позже `EXECUTE_RESPONSE_DEADLINE_SECS`: если к этому времени
    /// команда не завершилась, клиент получает Status=1 с IdCommand («выполняется — опросите
    /// GetRezult»), а выполнение продолжается в фоновой задаче.
    pub async fn execute_command(self: &Arc<Self>, req: CommandRequest) -> CommandResponse {
        self.execute_command_with(req, false).await
    }

    /// Как [`Self::execute_command`]; `client_auto_id` — IdCommand запроса сгенерирован
    /// посредником (Native Messaging хостом OpenKKM, заголовок [`openkkm_core::api::AUTO_ID_HEADER`]), а не
    /// учётной системой. К такому запросу применяется та же защита от повтора по отпечатку
    /// тела, что и к запросу без IdCommand: повтор из учётной системы после потери ответа
    /// получает новый сгенерированный IdCommand, но не запускает вторую операцию.
    pub async fn execute_command_with(
        self: &Arc<Self>,
        mut req: CommandRequest,
        client_auto_id: bool,
    ) -> CommandResponse {
        let auto_id = Self::assign_auto_id(&mut req, client_auto_id);
        let (cmd, id, num) = (
            req.command.clone(),
            req.id_command.clone().unwrap_or_default(),
            req.num_device,
        );
        let started = std::time::Instant::now();
        let payment = (req.amount, req.cash, req.electronic_payment);
        let response = match tokio::time::timeout(
            self.execute_deadline(),
            self.execute_command_inner(req, auto_id),
        )
        .await
        {
            Ok(resp) => resp,
            Err(_) => {
                tracing::warn!(
                    command = %cmd,
                    id_command = %id,
                    "Ответ на команду не получен за предельное время ожидания: клиенту возвращено «выполняется»"
                );
                still_running_response(cmd, id, num)
            }
        };
        if self.telemetry.is_enabled()
            && self.telemetry.is_verbose()
            && should_trace_command(&response.command, response.status)
        {
            let latency = started.elapsed().as_millis() as u64;
            let (kind, name) = self
                .actors
                .get(&response.num_device)
                .map(|h| (format!("{:?}", h.config.kind), h.config.name.clone()))
                .unwrap_or_else(|| ("Other".into(), "Сервер".into()));
            let summary = format!(
                "{} — {:?} {}",
                response.command, response.status, response.error
            );
            let money =
                |v: Option<f64>| v.map_or_else(|| "—".to_owned(), |sum| format!("{sum:.2}"));
            let mut detail = format!(
                "Устройство №{} {name} ({kind})\nДлительность {latency} мс\nСумма {}, наличные {}, электронные {}\n{}",
                response.num_device, money(payment.0), money(payment.1), money(payment.2),
                serde_json::to_string_pretty(&response).unwrap_or_default()
            );
            if matches!(kind.as_str(), "InpasSmartSale" | "Acquiring")
                && (response.is_indeterminate()
                    || !matches!(
                        response.status,
                        ExecuteStatus::Ok | ExecuteStatus::Run | ExecuteStatus::AlreadyDone
                    ))
            {
                let telemetry = self.telemetry.clone();
                let command = response.command.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(log) = crate::telemetry::read_recent_dualconnector_log(4096) {
                        detail.push_str("\nDualConnector.log\n");
                        detail.push_str(&log);
                    }
                    telemetry.record_verbose_command(&kind, &command, latency, &summary, detail);
                });
            } else {
                self.telemetry.record_verbose_command(
                    &kind,
                    &response.command,
                    latency,
                    &summary,
                    detail,
                );
            }
        }
        response
    }

    /// Предельное время ответа `execute_command`.
    pub fn execute_deadline(&self) -> Duration {
        Duration::from_millis(self.execute_deadline_ms.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn set_execute_deadline(&self, limit: Duration) {
        let ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
        self.execute_deadline_ms.store(ms, Ordering::Relaxed);
    }

    /// Присваивает IdCommand запросу без него (кроме серверных команд). `true` — IdCommand
    /// автоматический: присвоен сервером или (`client_auto_id`) сгенерирован посредником.
    fn assign_auto_id(req: &mut CommandRequest, client_auto_id: bool) -> bool {
        let server_command = matches!(
            req.command.as_str(),
            "List" | "GetServerData" | "GetRezult" | "GetGoodCodeData" | "ValidationMarkingCode"
        );
        if server_command {
            return false;
        }
        let missing = req
            .id_command
            .as_deref()
            .is_none_or(|s| s.trim().is_empty());
        if missing {
            req.id_command = Some(uuid::Uuid::new_v4().to_string());
        }
        missing || client_auto_id
    }

    async fn execute_command_inner(
        self: &Arc<Self>,
        req: CommandRequest,
        auto_id: bool,
    ) -> CommandResponse {
        let mut req = req;
        let cmd_name = req.command.clone();
        let id_cmd = req.id_command.clone().unwrap_or_default();
        if let Err(e) = validate_client_id_command(&id_cmd) {
            return CommandResponse::from_error(cmd_name, id_cmd, req.num_device, &e);
        }
        // Огромный Timeout/WaitTimeout (вплоть до u64::MAX) переполнил бы вычисление
        // крайнего срока в драйверах — ограничиваем разумным максимумом.
        req.timeout = req.timeout.map(|t| t.min(MAX_COMMAND_TIMEOUT_SECS));
        req.wait_timeout = req.wait_timeout.map(|t| t.min(MAX_COMMAND_TIMEOUT_SECS));

        // 1. Server-level commands (do not target a single hardware actor)
        match cmd_name.as_str() {
            "List" => return self.handle_list(&req),
            "GetServerData" => return self.handle_server_data(&id_cmd),
            "GetRezult" => {
                let resp = self.handle_get_rezult(&id_cmd).await;
                self.audit.log_command("Сервер", &req, &resp, 0);
                return resp;
            }
            "GetGoodCodeData" => return self.handle_get_good_code_data(&req).await,
            "ValidationMarkingCode" => return self.handle_validation_marking_code(&req).await,
            _ => {}
        }

        // Слот не может сменить владельца между списанием и фискализацией.
        // OnOffUnut ждёт завершения выполняющихся команд не дольше `lifecycle_lock_timeout`:
        // честный RwLock иначе остановил бы все устройства на время оплаты.
        let exclusive = cmd_name == "OnOffUnut";
        let lease = if exclusive {
            match tokio::time::timeout(
                self.lifecycle_lock_timeout,
                self.lifecycle.clone().write_owned(),
            )
            .await
            {
                Ok(guard) => (Some(guard), None),
                Err(_) => {
                    let mut resp = CommandResponse::error(
                        cmd_name,
                        id_cmd,
                        req.num_device,
                        ExecuteStatus::Error,
                        "Устройство занято: выполняется другая команда (например, оплата). \
                         Повторите OnOffUnut после её завершения",
                    );
                    resp.error_kind = Some(openkkm_core::api::ERROR_KIND_BUSY.into());
                    return resp;
                }
            }
        } else {
            (None, Some(self.lifecycle.clone().read_owned().await))
        };
        let standalone = matches!(cmd_name.as_str(), "GetSbpStatus" | "CancelSbpQr")
            || (matches!(cmd_name.as_str(), "CreateSbpQr" | "PayBySbp")
                && req.check_strings.is_none()
                && req.type_check.is_none()
                && !req
                    .print_qr
                    .unwrap_or(self.config.read().await.sbp.auto_print_qr));
        let Some(target_num) = (if standalone {
            Some(req.num_device)
        } else {
            self.resolve_device(&req)
        }) else {
            let err_msg = format!(
                "Подходящее устройство не найдено (NumDevice={}, InnKkm={:?}, KktNumber={:?})",
                req.num_device, req.inn_kkm, req.kkt_number
            );
            let resp = CommandResponse::error(
                cmd_name.clone(),
                id_cmd,
                req.num_device,
                ExecuteStatus::NotFound,
                err_msg.clone(),
            );
            self.audit.log_command("Не найдено", &req, &resp, 0);
            self.telemetry
                .report_error(None, &cmd_name, "device_not_found", &err_msg, 0);
            return resp;
        };
        // Имя команды не знает ни один драйвер: отказ до обращения к устройству (раньше
        // устройство отвечало тем же Status=2 «не поддерживается»). Проверка — после выбора
        // устройства, чтобы при неверном адресе по-прежнему приходил Status=3.
        if !is_known_command(&cmd_name) {
            let mut resp = CommandResponse::from_error(
                cmd_name.clone(),
                id_cmd,
                target_num,
                &OpenKkmError::UnsupportedCommand(format!("неизвестная команда {cmd_name}")),
            );
            resp.error_kind = Some(openkkm_core::api::ERROR_KIND_INVALID.into());
            self.audit.log_command("Отклонено", &req, &resp, 0);
            return resp;
        }

        let default_timeout = self.config.read().await.server.default_timeout_secs;
        let fingerprinted = serde_json::to_value(&req)
            .map_err(|e| OpenKkmError::InvalidRequest(e.to_string()))
            .and_then(|body| {
                // Адрес устройства в отпечатке — как в запросе (NumDevice/IdDevice), а не
                // разрешённый слот: перенос устройства между слотами не меняет отпечаток.
                let hash = command_fingerprint(&body, sha256)?;
                Ok((hash, legacy_key(&req, &body, target_num)))
            });
        let (fingerprint, legacy) = match fingerprinted {
            Ok(v) => v,
            Err(e) => return CommandResponse::from_error(cmd_name, id_cmd, target_num, &e),
        };

        let mut auto_warning = String::new();
        if auto_id && is_money_command(&cmd_name) {
            let repeat_completed = self.dedup_completed_without_id && is_card_money_request(&req);
            match self.dedup_without_id(
                &cmd_name,
                &id_cmd,
                target_num,
                &fingerprint,
                repeat_completed,
            ) {
                Ok(warning) => auto_warning = warning,
                Err(previous) => return self.alias_repeat(&id_cmd, &fingerprint, *previous).await,
            }
        }

        // Без Timeout в запросе драйвер берёт тайм-аут из настроек устройства (у терминала
        // Сбербанка — 180 с); ожидание ответа HTTP-клиенту — не меньше этого тайм-аута.
        let caller_timeout = req.timeout.filter(|v| *v > 0);
        req.timeout = caller_timeout;
        let wait_secs = if cmd_name == "PayBySbp" {
            // Оставляем время на регистрацию, последний опрос, отмену и отправку чека.
            let ttl = self.config.read().await.sbp.qr_ttl_secs;
            caller_timeout
                .unwrap_or(ttl)
                .min(ttl)
                .min(MAX_COMMAND_TIMEOUT_SECS)
                + 45
        } else {
            self.response_wait_secs(&req, target_num, default_timeout)
        };
        let mgr = Arc::clone(self);
        let req_clone = req.clone();
        let id_for_task = id_cmd.clone();
        let cmd_for_task = cmd_name.clone();

        let (begin_tx, begin_rx) = oneshot::channel::<Option<CommandResponse>>();
        let (done_tx, done_rx) = oneshot::channel::<CommandResponse>();
        // Отметка держится до завершения задачи выполнения, даже если HTTP-клиент отключился.
        let active =
            (!is_read_only_command(&cmd_name)).then(|| CounterGuard::new(&self.active_commands));

        // Регистрация и выполнение идут в отдельной задаче: обрыв HTTP-соединения (отмена
        // future обработчика) не может оставить запись «выполняется» без выполнения.
        tokio::spawn(async move {
            let reserved = auto_id && is_money_command(&cmd_for_task);
            let reserved_fp = reserved.then(|| fingerprint.clone());
            let opts = BeginOptions {
                fingerprint: Some(fingerprint),
                // Защита от повтора без IdCommand действует только для денежных команд.
                auto_id: reserved,
                legacy,
            };
            let begin = mgr
                .store
                .try_begin_with(&id_for_task, &cmd_for_task, target_num, opts)
                .await;
            if let Some(fp) = reserved_fp {
                mgr.finish_auto_id_registration(&fp, &id_for_task, matches!(begin, Ok(None)));
            }
            match begin {
                Ok(Some(record)) => {
                    let _ = begin_tx.send(Some(record.response));
                    return;
                }
                Err(e) => {
                    let _ = begin_tx.send(Some(CommandResponse::from_error(
                        &cmd_for_task,
                        &id_for_task,
                        target_num,
                        &e,
                    )));
                    return;
                }
                Ok(None) => {
                    let _ = begin_tx.send(None);
                }
            }

            let t0 = std::time::Instant::now();
            let dev_name = mgr
                .actors
                .get(&target_num)
                .map(|h| h.config.name.clone())
                .unwrap_or_else(|| format!("Устройство №{target_num}"));
            let mut resp = mgr
                .execute_on_device(target_num, req_clone.clone(), caller_timeout)
                .await;
            resp.id_command.clone_from(&id_for_task);
            if !auto_warning.is_empty() {
                resp.warning = if resp.warning.is_empty() {
                    auto_warning
                } else {
                    format!("{auto_warning}. {}", resp.warning)
                };
            }
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            mgr.audit
                .log_command(&dev_name, &req_clone, &resp, elapsed_ms);

            if let Err(e) = mgr.store.update(&id_for_task, resp.clone()).await {
                // Фактический результат известен — возвращаем его, но помечаем сверку:
                // после перезапуска запись восстановится как «исход неизвестен».
                resp.requires_reconciliation = true;
                let note =
                    format!("Не удалось сохранить результат в журнале. Требуется сверка: {e}");
                resp.warning = if resp.warning.is_empty() {
                    note
                } else {
                    format!("{note}. {}", resp.warning)
                };
                tracing::error!("{}", resp.warning);
                if let Err(e) = mgr
                    .store
                    .publish_unpersisted(&id_for_task, resp.clone())
                    .await
                {
                    tracing::error!(%e, "Не удалось опубликовать результат команды в памяти");
                }
            }
            drop(lease);
            drop(active);
            let _ = done_tx.send(resp);
        });

        match begin_rx.await {
            Ok(Some(resp)) => return resp,
            Ok(None) => {}
            Err(_) => {
                return CommandResponse::from_error(
                    cmd_name,
                    id_cmd,
                    target_num,
                    &OpenKkmError::Indeterminate(
                        "внутренний канал регистрации команды закрыт".into(),
                    ),
                )
            }
        }

        let effective_wait = Duration::from_secs(req.wait_timeout.unwrap_or(wait_secs));
        if effective_wait.is_zero() {
            let mut running = CommandResponse::ok(cmd_name, id_cmd, target_num);
            running.status = ExecuteStatus::Run;
            return running;
        }
        match tokio::time::timeout(effective_wait, done_rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => CommandResponse::from_error(
                cmd_name,
                id_cmd,
                target_num,
                &OpenKkmError::Indeterminate("внутренний канал выполнения команды закрыт".into()),
            ),
            Err(_) => {
                // Command is STILL safely running in the actor; client can poll `GetRezult(IdCommand)`!
                let mut running = CommandResponse::ok(cmd_name, id_cmd, target_num);
                running.status = ExecuteStatus::Run;
                running.message =
                    "Команда выполняется асинхронно; запросите результат через GetRezult"
                        .to_string();
                running
            }
        }
    }

    /// Защита от повтора денежной команды, пришедшей без IdCommand.
    ///
    /// Решение: ответ из прошлого НЕ подставляется для завершённой команды, потому что два
    /// одинаковых чека подряд — нормальная продажа (два одинаковых кофе), и подмена ответа
    /// оставила бы покупку без чека. Но если идентичная команда без IdCommand пришла в
    /// течение `server.auto_id_dedup_window_secs` и предыдущая ещё выполняется (или её исход неизвестен),
    /// новая операция не запускается: возвращается статус предыдущей с её IdCommand —
    /// это типичный повтор после обрыва связи, а параллельная одинаковая продажа на одной ККТ
    /// невозможна. Для завершённой предыдущей команды операция выполняется, а в `Warning`
    /// добавляется предупреждение о возможном дубле.
    ///
    /// `repeat_completed` (`server.dedup_completed_without_id` для оплат/возвратов по карте и
    /// чеков с оплатой картой): успешно завершённая идентичная операция в окне не повторяется —
    /// возвращается её сохранённый результат (при потере HTTP-ответа повтор учётной системы
    /// не приводит ко второму списанию), но два одинаковых чека подряд без IdCommand невозможны.
    ///
    /// `Ok(warning)` — выполнять (возможно, с предупреждением); `Err(resp)` — вернуть ответ.
    fn dedup_without_id(
        &self,
        cmd_name: &str,
        id_cmd: &str,
        target_num: u32,
        fingerprint: &str,
        repeat_completed: bool,
    ) -> std::result::Result<String, Box<CommandResponse>> {
        tracing::warn!(
            command = %cmd_name,
            num_device = target_num,
            "Денежная команда без IdCommand: повтор после обрыва связи распознаётся только в окне {} с",
            self.auto_id_dedup_window.as_secs()
        );
        // По окну удаляются только записи с определённым исходом, и окно отсчитывается от
        // момента завершения. Регистрирующиеся, выполняющиеся и требующие сверки держатся до
        // разрешения (не дольше суток), иначе долгая операция, «исход неизвестен» или
        // одновременный повтор (в том числе при окне 0) привели бы к повторному списанию.
        self.auto_ids
            .retain(|fp, slot| fp == fingerprint || self.auto_id_retained(slot).is_some());
        let now = std::time::Instant::now();
        let mut warning = String::new();
        let fresh = AutoIdSlot {
            id: id_cmd.to_owned(),
            at: now,
            registered: false,
        };
        match self.auto_ids.entry(fingerprint.to_owned()) {
            dashmap::mapref::entry::Entry::Occupied(mut e) => {
                // Решение принимается под блокировкой записи этого отпечатка.
                let Some(prev) = self.auto_id_retained(e.get()) else {
                    e.insert(fresh);
                    return Ok(warning);
                };
                let prev_id = e.get().id.clone();
                let secs = prev
                    .as_ref()
                    .filter(|r| !is_unresolved(r))
                    .map_or_else(|| e.get().at.elapsed(), completed_age)
                    .as_secs();
                let in_flight = prev.as_ref().is_none_or(is_unresolved);
                if in_flight {
                    let mut resp = prev.map(|r| r.response).unwrap_or_else(|| {
                        let mut r = CommandResponse::ok(cmd_name, &prev_id, target_num);
                        r.status = ExecuteStatus::Run;
                        r
                    });
                    resp.warning = format!(
                        "Повтор идентичного запроса без IdCommand через {secs} с: команда IdCommand={prev_id} \
                         ещё выполняется или требует сверки, новая операция не запущена. \
                         Запросите GetRezult с этим IdCommand; передавайте IdCommand в запросах"
                    );
                    return Err(Box::new(resp));
                }
                if let Some(done) = prev.filter(|r| repeat_completed && is_completed_ok(r)) {
                    let mut resp = done.response;
                    let note = format!(
                        "Повтор распознан, операция не выполнялась повторно: идентичный запрос \
                         без IdCommand уже выполнен {secs} с назад (IdCommand={prev_id}), возвращён \
                         его результат. Если нужна новая операция — передайте IdCommand"
                    );
                    resp.warning = if resp.warning.is_empty() {
                        note
                    } else {
                        format!("{note}. {}", resp.warning)
                    };
                    return Err(Box::new(resp));
                }
                warning = format!(
                    "Идентичный запрос без IdCommand уже выполнялся {secs} с назад (IdCommand={prev_id}). \
                     Если это повтор после обрыва связи — возможен дубль, выполните сверку. \
                     Передавайте IdCommand, чтобы повторы распознавались надёжно"
                );
                e.insert(fresh);
            }
            dashmap::mapref::entry::Entry::Vacant(e) => {
                e.insert(fresh);
            }
        }
        Ok(warning)
    }

    /// Повтор без IdCommand распознан как повтор команды `previous`: новая операция не
    /// запускалась. IdCommand повтора (его присвоили расширение или сервер, и учётная
    /// система могла получить именно его при обрыве связи) регистрируется в журнале как
    /// псевдоним исходной команды — GetRezult по нему возвращает результат исходной.
    /// Исходная команда могла быть зарезервирована, но ещё не записана в журнал (запросы
    /// пришли одновременно): псевдоним регистрируется после её записи.
    ///
    /// Ожидание и регистрация идут в отдельной задаче: обрыв HTTP-соединения повтора
    /// (отмена future обработчика) не отменяет регистрацию псевдонима — иначе GetRezult по
    /// IdCommand повтора вернул бы «не найдено», а повтор с этим IdCommand запустил бы
    /// вторую операцию.
    async fn alias_repeat(
        self: &Arc<Self>,
        repeat_id: &str,
        fingerprint: &str,
        mut previous: CommandResponse,
    ) -> CommandResponse {
        let original = previous.id_command.clone();
        if repeat_id.is_empty() || original.is_empty() || repeat_id == original {
            return previous;
        }
        let mgr = Arc::clone(self);
        let (alias, target, fp) = (
            repeat_id.to_owned(),
            original.clone(),
            fingerprint.to_owned(),
        );
        let registration = tokio::spawn(async move {
            let deadline = std::time::Instant::now() + AUTO_ID_REGISTRATION_WAIT;
            while mgr.store.get(&target).is_none()
                && std::time::Instant::now() < deadline
                && mgr
                    .auto_ids
                    .get(&fp)
                    .is_some_and(|slot| slot.id == target && !slot.registered)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            mgr.store.register_alias(&alias, &target).await
        });
        let registered = registration.await.unwrap_or_else(|e| {
            Err(OpenKkmError::Internal(format!(
                "Сбой задачи регистрации псевдонима IdCommand: {e}"
            )))
        });
        match registered {
            Ok(()) => {
                previous.warning = format!(
                    "{}. IdCommand повтора ({repeat_id}) связан с исходной командой: \
                     GetRezult по нему вернёт её результат",
                    previous.warning
                );
            }
            Err(e) => {
                tracing::warn!(%e, repeat_id, original, "Не удалось связать IdCommand повтора с исходной командой");
                previous.warning = format!(
                    "{}. IdCommand повтора ({repeat_id}) не связан с исходной командой ({e}). \
                     Используйте для GetRezult IdCommand={original}",
                    previous.warning
                );
            }
        }
        previous
    }

    /// Действует ли ещё резерв: `Some(запись журнала)` — держать, `None` — снять.
    ///
    /// Резерв, ещё не зарегистрированный в журнале, и незавершённая команда держатся до
    /// суток независимо от окна. Завершённая — пока с момента её завершения прошло меньше
    /// `auto_id_dedup_window` (окно 0 — только защита от одновременных и незавершённых).
    fn auto_id_retained(&self, slot: &AutoIdSlot) -> Option<Option<CommandRecord>> {
        let rec = self.store.get(&slot.id);
        let keep = match &rec {
            // Запись журнала ещё создаётся (или вытеснена из журнала после регистрации).
            None => !slot.registered && slot.at.elapsed() < AUTO_ID_UNRESOLVED_RETENTION,
            Some(r) if is_unresolved(r) => slot.at.elapsed() < AUTO_ID_UNRESOLVED_RETENTION,
            Some(r) => completed_age(r) < self.auto_id_dedup_window,
        };
        keep.then_some(rec)
    }

    /// Итог регистрации зарезервированного IdCommand: при успехе резерв помечается
    /// зарегистрированным, при ошибке снимается (операция не запускалась).
    fn finish_auto_id_registration(&self, fingerprint: &str, id_cmd: &str, ok: bool) {
        if ok {
            if let Some(mut slot) = self.auto_ids.get_mut(fingerprint) {
                if slot.id == id_cmd {
                    slot.registered = true;
                }
            }
        } else {
            self.auto_ids
                .remove_if(fingerprint, |_, slot| slot.id == id_cmd);
        }
    }

    async fn execute_on_device(
        &self,
        target_num: u32,
        mut req: CommandRequest,
        caller_timeout: Option<u64>,
    ) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();

        req.num_device = target_num;
        match req.command.as_str() {
            "PrintDocument" => req.is_fiscal_check = Some(false),
            "CloseShiftWithSettlement" => {
                return self.handle_close_shift_with_settlement(&req).await
            }
            "PrintSlip" => return self.handle_print_slip(&req).await,
            "PrintSbpQr" => return self.handle_print_sbp_qr(&req).await,
            "OnOffUnut" => return self.handle_on_off_unit(&req).await,
            _ => {}
        }

        let pay = req.command == "PayBySbp";
        if matches!(
            req.command.as_str(),
            "GetSbpStatus" | "CancelSbpQr" | "CreateSbpQr"
        ) || pay && req.check_strings.is_none() && req.type_check.is_none()
        {
            return self.run_sbp(&req, pay).await;
        }
        if pay {
            if let Err(e) = sbp::prepare(&mut req) {
                return CommandResponse::error(
                    "PayBySbp",
                    id_cmd,
                    target_num,
                    ExecuteStatus::Error,
                    e,
                );
            }
        }
        let mut resp = self
            .execute_prepared(target_num, req, pay, caller_timeout)
            .await;
        if pay {
            resp.command = "PayBySbp".into()
        }
        resp
    }
    async fn execute_prepared(
        &self,
        target_num: u32,
        mut req: CommandRequest,
        pay: bool,
        caller_timeout: Option<u64>,
    ) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        if let Err(e) = validate_acquiring_amount(&mut req) {
            return CommandResponse::from_error(&req.command, &id_cmd, target_num, &e);
        }
        let fiscal = req.command == "RegisterCheck" && req.is_fiscal_check.unwrap_or(true);
        let electronic_total = if fiscal {
            match validate_receipt(&mut req) {
                Ok(sum) => sum,
                Err(e) => {
                    return CommandResponse::from_error(&req.command, &id_cmd, target_num, &e)
                }
            }
        } else {
            0.0
        };
        // Банковская часть чека: только приход (0), возврат прихода (1) и возврат расхода
        // (11) — никогда для коррекции (2/3/12/13) и расхода (10).
        let acq_cmd_for_type = match req.type_check.unwrap_or(0) {
            0 | 11 => Some("PayByPaymentCard"),
            1 => Some("ReturnPaymentByPaymentCard"),
            _ => None,
        };
        let will_acquire = fiscal
            && req.pay_by_processing.unwrap_or(false)
            && req.electronic_payment.unwrap_or(0.0) > 0.0
            && acq_cmd_for_type.is_some();
        // Проверка чека драйвером ККТ до эквайринга: ошибки сборки документа (признак
        // агента, длина TLV, лимит кадра, состав тега 1234 и т. п.) не должны обнаруживаться
        // после списания денег с карты. Состав сведений о безналичных оплатах собирается той
        // же функцией, что и после одобрения (см. [`receipt_probes`]).
        if fiscal {
            if let Err(e) = self
                .validate_probes(target_num, &req, will_acquire, electronic_total)
                .await
            {
                return CommandResponse::from_error(&req.command, &id_cmd, target_num, &e);
            }
        }
        let is_return = matches!(req.type_check, Some(1 | 3 | 11 | 13));
        let mut pr_results = Vec::new();
        if fiscal {
            if let Some(ref mut lines) = req.check_strings {
                for line in lines.iter_mut() {
                    if let Some(ref mut reg) = line.register {
                        if let Some(ref mut gc) = reg.good_code_data {
                            let code = match extract_unified_marking_code(gc) {
                                Ok(code) => code,
                                Err(e) => {
                                    return CommandResponse::error(
                                        &req.command,
                                        &id_cmd,
                                        target_num,
                                        ExecuteStatus::Error,
                                        e.to_string(),
                                    )
                                }
                            };
                            if let Some(raw) = code {
                                gc.try_bar_code = Some(raw.clone());
                                gc.bar_code = Some(raw.clone());
                                gc.marking_code_base64 = None;
                                let parsed = parse_marking_code(&raw);
                                let pr = self
                                    .permit_client
                                    .check_code_for_operation(&parsed, is_return)
                                    .await;
                                if !pr.validation_disabled && pr.validation_result {
                                    gc.industry_props.clone_from(&pr.industry_props);
                                }
                                let blocked = !pr.validation_disabled && !pr.validation_result;
                                pr_results.push((reg.name.clone(), raw, pr.clone()));
                                if blocked {
                                    let err_msg = format!(
                                        "Разрешительный режим ЧЗ заблокировал продажу '{}': {}",
                                        reg.name, pr.decryption_result
                                    );
                                    // В телеметрию — без названия товара (коммерческие данные точки).
                                    self.telemetry.report_error(
                                        None,
                                        &req.command,
                                        "permit_regim_blocked",
                                        &permit_block_telemetry_message(&pr.decryption_result),
                                        0,
                                    );
                                    return CommandResponse::error(
                                        &req.command,
                                        id_cmd,
                                        target_num,
                                        ExecuteStatus::Error,
                                        err_msg,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        if fiscal && !pr_results.is_empty() {
            // Коды маркировки и реквизиты разрешительного режима (тег 1265) изменили документ —
            // повторная проверка до эквайринга (у ККТ ограничена длина TLV реквизитов).
            if let Err(e) = self
                .validate_probes(target_num, &req, will_acquire, electronic_total)
                .await
            {
                return CommandResponse::from_error(&req.command, &id_cmd, target_num, &e);
            }
        }

        let sbp_payment = if pay {
            let result = self.run_sbp(&req, true).await;
            if result.sbp_status != Some(openkkm_core::sbp::SbpPaymentStatus::Paid) {
                return result;
            }
            if let Some(row) = req.non_cash_payments.as_mut().and_then(|v| v.first_mut()) {
                row.id = result
                    .sbp_trx_id
                    .clone()
                    .or_else(|| result.sbp_qr_id.clone())
            }
            Some(result)
        } else {
            None
        };
        // Optional coordinated acquiring (`PayByProcessing = true` + `ElectronicPayment > 0`).
        // Only run terminal payment/refund for Sale (0), SaleReturn (1), or BuyReturn (11) —
        // NEVER trigger a bank charge for correction receipts (2/3/12/13) or Buy (10).
        let mut processing_result: Option<ProcessingResult> = None;
        let mut terminal_detail: Option<NonCashPaymentDetail> = None;
        if will_acquire {
            let acq_cmd = acq_cmd_for_type.unwrap_or("PayByPaymentCard");
            let acq_num = self.resolve_acquiring_slot(req.num_device_by_processing);
            let Some(acq_num) = acq_num else {
                let err_msg = "Не найден эквайринговый терминал для PayByProcessing";
                self.telemetry
                    .report_error(None, &req.command, "acquiring_not_found", err_msg, 0);
                return CommandResponse::error(
                    &req.command,
                    id_cmd,
                    target_num,
                    ExecuteStatus::NotFound,
                    err_msg,
                );
            };
            let acq_req = CommandRequest {
                command: acq_cmd.to_string(),
                num_device: acq_num,
                amount: req.electronic_payment,
                on_sbp: req.on_sbp,
                receipt_number: req.receipt_number.clone(),
                universal_id: req.universal_id.clone(),
                rrn_code: req.rrn_code.clone(),
                authorization_code: req.authorization_code.clone(),
                id_command: Some(acquiring_id_for(&id_cmd)),
                timeout: caller_timeout,
                ..Default::default()
            };
            let acq_resp = self.send_to_actor(acq_num, acq_req).await;
            if acq_resp.status != ExecuteStatus::Ok {
                let err_msg = format!("Эквайринг перед печатью чека: {}", acq_resp.error);
                self.telemetry.report_error(
                    Some("Acquiring".to_string()),
                    &req.command,
                    "acquiring_error",
                    &err_msg,
                    0,
                );
                let acq_unknown = acq_resp.indeterminate;
                let mut err = CommandResponse::error(
                    &req.command,
                    id_cmd,
                    target_num,
                    ExecuteStatus::Error,
                    err_msg.clone(),
                );
                if acq_unknown {
                    // Исход оплаты неизвестен — деньги могли списаться, чек не печатался.
                    err.mark_indeterminate(format!("{err_msg}. Чек не пробит"));
                } else if acq_resp.error_kind.is_some() {
                    // «Терминал занят» / «требуется сверка»: понятная подсказка кассиру.
                    err.error_kind.clone_from(&acq_resp.error_kind);
                    err.message.clone_from(&acq_resp.message);
                }
                err.rezult_processing = Some(Box::new(ProcessingResult {
                    command: acq_cmd.to_string(),
                    status: acq_resp.status,
                    error: acq_resp.error.clone(),
                    universal_id: acq_resp.universal_id.unwrap_or_default(),
                    amount: acq_resp.amount.unwrap_or_default(),
                    card_number: acq_resp.card_number.unwrap_or_default(),
                    receipt_number: acq_resp.receipt_number.unwrap_or_default(),
                    rrn_code: acq_resp.rrn_code.unwrap_or_default(),
                    authorization_code: acq_resp.authorization_code.unwrap_or_default(),
                    id_processing: acq_resp.id_processing.unwrap_or_default(),
                    slip: acq_resp.slip.unwrap_or_default(),
                    print_slip_on_terminal: acq_resp.print_slip_on_terminal.unwrap_or(false),
                    terminal_id: acq_resp.terminal_id.unwrap_or_default(),
                    trans_date: acq_resp.trans_date.unwrap_or_default(),
                }));
                return err;
            }
            let proc_res = ProcessingResult {
                command: acq_cmd.to_string(),
                status: ExecuteStatus::Ok,
                error: String::new(),
                universal_id: acq_resp.universal_id.unwrap_or_default(),
                amount: acq_resp
                    .amount
                    .or(req.electronic_payment)
                    .unwrap_or_default(),
                card_number: acq_resp.card_number.unwrap_or_default(),
                receipt_number: acq_resp.receipt_number.unwrap_or_default(),
                rrn_code: acq_resp.rrn_code.unwrap_or_default(),
                authorization_code: acq_resp.authorization_code.unwrap_or_default(),
                id_processing: acq_resp.id_processing.unwrap_or_default(),
                slip: acq_resp.slip.unwrap_or_default(),
                print_slip_on_terminal: acq_resp.print_slip_on_terminal.unwrap_or(false),
                terminal_id: acq_resp.terminal_id.unwrap_or_default(),
                trans_date: acq_resp.trans_date.unwrap_or_default(),
            };
            let stage =
                serde_json::to_value(&proc_res).map_err(|e| OpenKkmError::Storage(e.to_string()));
            let saved = match stage {
                Ok(value) => {
                    self.store
                        .record_stage(&id_cmd, CommandStage::AcquiringApproved(value))
                        .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = saved {
                return approved_without_check(
                    &req.command,
                    &id_cmd,
                    target_num,
                    format!("Оплата одобрена, запись в журнал не удалась. Чек не отправлен, требуется сверка: {e}"),
                    proc_res,
                );
            }
            if kopecks(proc_res.amount).ok() != req.electronic_payment.and_then(|v| kopecks(v).ok())
            {
                return approved_without_check(
                    &req.command,
                    &id_cmd,
                    target_num,
                    "Сумма одобрения терминала отличается от запрошенной. Чек не отправлен, требуется сверка".into(),
                    proc_res,
                );
            }
            // STD-02 (FNS Order ЕД-7-20/236@): automatically populate non-cash payment tags 1234-1238
            // from the approved acquiring transaction (bank card = 1, SBP = 2, RRN in tag 1237).
            // Длины реквизитов ограничены так же, как в заглушке проверки до оплаты.
            terminal_detail = Some(approved_non_cash_detail(
                &proc_res,
                req.on_sbp == Some(true),
            ));
            processing_result = Some(proc_res);
        }

        if fiscal {
            // PAY-02: окончательный состав тега 1234 (запись терминала, если клиент не передал
            // запись этого способа оплаты, и запись цифрового рубля) — той же функцией, что и
            // при проверке до оплаты. После списания денег чек не отклоняется: неполный состав
            // (например, терминал не вернул RRN — тег 1237) не передаётся, сумма — в теге 1081.
            let finalized = kopecks(electronic_total).and_then(|total| {
                openkkm_core::digital_ruble::finalize_details(
                    &mut req,
                    terminal_detail,
                    total,
                    false,
                )
            });
            if let Err(e) = finalized {
                tracing::warn!(error = %e, "Сведения об оплатах безналичными (тег 1234) не переданы");
                req.non_cash_payments = None;
            }
            // Для ККТ объединяем все безналичные оплаты ровно один раз.
            req.electronic_payment = Some(electronic_total);
            req.cash_less_type1 = None;
            req.cash_less_type2 = None;
            req.cash_less_type3 = None;
        }

        let started = std::time::Instant::now();
        let dev_kind = self
            .actors
            .get(&target_num)
            .map(|h| format!("{:?}", h.config.kind));
        let is_acquiring_target = self
            .actors
            .get(&target_num)
            .is_some_and(|h| h.config.kind.is_acquiring());
        let auto_print_slip_cfg = self
            .actors
            .get(&target_num)
            .and_then(|h| h.config.inpas.as_ref().map(|i| i.auto_print_slip_on_kkt))
            .unwrap_or(true);
        let cmd_for_tel = req.command.clone();
        let want_slip_after = req.print_slip_after_check;
        let want_cashier_slip = req.print_slip_for_cashier.unwrap_or(false);
        let req_copies = req.number_copies;
        let digital_ruble = req.digital_ruble.filter(|v| *v > 0.0);
        req.num_device = target_num;
        let mut resp = self.send_to_actor(target_num, req).await;
        if let Some(payment) = sbp_payment {
            resp.sbp_qr_id = payment.sbp_qr_id;
            resp.sbp_status = payment.sbp_status;
            resp.sbp_trx_id = payment.sbp_trx_id;
            if resp.qr_code.is_none() {
                resp.qr_code = payment.qr_code
            }
            if !payment.warning.is_empty() {
                resp.warning.push_str(&payment.warning)
            }
            if resp.status != ExecuteStatus::Ok {
                resp.mark_indeterminate(
                    "Оплата СБП получена, чек не подтверждён. Сверьте результат на ККТ до повтора",
                )
            }
        }
        if !matches!(
            resp.status,
            ExecuteStatus::Ok | ExecuteStatus::AlreadyDone | ExecuteStatus::Run
        ) {
            let msg = if resp.error.is_empty() {
                format!("Команда завершилась со статусом {:?}", resp.status)
            } else {
                resp.error.clone()
            };
            self.telemetry.report_error(
                dev_kind,
                &cmd_for_tel,
                "device_command",
                &msg,
                started.elapsed().as_millis() as u64,
            );
        }

        // Auto-print banking slip on connected ATOL KKT for standalone acquiring commands
        // when the terminal has no built-in printer (PAX S300 / Q25)
        if is_acquiring_target
            && resp.status == ExecuteStatus::Ok
            && !resp.print_slip_on_terminal.unwrap_or(false)
            && want_slip_after.unwrap_or(auto_print_slip_cfg)
        {
            if let Some(ref slip) = resp.slip {
                if !slip.trim().is_empty() {
                    if let Some(kkt_num) = self.find_first_fiscal() {
                        let copies = req_copies
                            .unwrap_or(if want_cashier_slip { 2 } else { 1 })
                            .clamp(1, 3);
                        self.print_slip_on_kkt(kkt_num, slip, copies).await;
                    }
                }
            }
        }

        // Attach Permit Mode validation results to KKT marking validation output
        if !pr_results.is_empty() {
            if let Some(ref mut list) = resp.marking_code_validation {
                for item in list.iter_mut() {
                    if let Some((_, _, pr)) =
                        pr_results.iter().find(|(_, bc, _)| *bc == item.bar_code)
                    {
                        item.validation_pr = Some(pr.clone());
                    }
                }
            }
        }

        if let Some(proc_res) = processing_result {
            // Mirror acquiring details to top-level fields for both success and charged-no-check recovery
            if !proc_res.universal_id.is_empty() {
                resp.universal_id = Some(proc_res.universal_id.clone());
            }
            if !proc_res.rrn_code.is_empty() {
                resp.rrn_code = Some(proc_res.rrn_code.clone());
            }
            if !proc_res.authorization_code.is_empty() {
                resp.authorization_code = Some(proc_res.authorization_code.clone());
            }
            if !proc_res.card_number.is_empty() {
                resp.card_number = Some(proc_res.card_number.clone());
            }
            if !proc_res.receipt_number.is_empty() {
                resp.receipt_number = Some(proc_res.receipt_number.clone());
            }
            if !proc_res.terminal_id.is_empty() {
                resp.terminal_id = Some(proc_res.terminal_id.clone());
            }
            if !proc_res.slip.is_empty() {
                resp.slip = Some(proc_res.slip.clone());
            }
            if resp.status != ExecuteStatus::Ok {
                // Деньги списаны, чек не подтверждён. Автоматическую отмену оплаты не делаем:
                // ККТ могла пробить чек, а отмена при пробитом чеке хуже, чем ручная сверка.
                let device_error = if resp.error.is_empty() {
                    format!("ККТ вернула статус {:?}", resp.status)
                } else {
                    resp.error.clone()
                };
                resp.mark_indeterminate(format!(
                    "Оплата одобрена банком, чек не пробит или не подтверждён ({device_error}) — \
                     требуется сверка с ККТ/терминалом или аварийная отмена оплаты"
                ));
                resp.warning = format!(
                    "ВНИМАНИЕ: Оплата по карте прошла (RRN: {}, UniversalID: {}), фискализация не подтверждена. Не повторяйте оплату до сверки с терминалом!",
                    proc_res.rrn_code, proc_res.universal_id
                );
            } else if !proc_res.slip.trim().is_empty()
                && !proc_res.print_slip_on_terminal
                && want_slip_after.unwrap_or(true)
            {
                let copies = req_copies
                    .unwrap_or(if want_cashier_slip { 2 } else { 1 })
                    .clamp(1, 3);
                self.print_slip_on_kkt(target_num, &proc_res.slip, copies)
                    .await;
            }
            resp.rezult_processing = Some(Box::new(proc_res));
        }

        if fiscal && resp.status == ExecuteStatus::Ok {
            resp.electronic_payment = Some(electronic_total);
            resp.digital_ruble = digital_ruble;
        }
        resp
    }

    /// Сколько ждать ответа драйвера перед ответом HTTP-клиенту: `Timeout` клиента (или
    /// тайм-аут сервера по умолчанию), но не меньше фактического тайм-аута эквайрингового
    /// драйвера — и для самого терминала, и для оплаты в составе чека (`PayByProcessing`).
    /// Иначе клиент получил бы «исход неизвестен», пока драйвер ещё законно ждёт PIN-pad.
    fn response_wait_secs(&self, req: &CommandRequest, target_num: u32, default: u64) -> u64 {
        let mut wait_secs = req.timeout.filter(|v| *v > 0).unwrap_or(default);
        if let Some(secs) = self.acquiring_timeout_secs(target_num, req) {
            wait_secs = wait_secs.max(secs);
        }
        let acq_slot = req
            .pay_by_processing
            .unwrap_or(false)
            .then(|| self.resolve_acquiring_slot(req.num_device_by_processing))
            .flatten();
        if let Some(acq_num) = acq_slot {
            // Для расчёта ожидания учитываем и способ оплаты, и тайм-аут клиента.
            let pay = CommandRequest {
                command: "PayByPaymentCard".to_string(),
                num_device: acq_num,
                on_sbp: req.on_sbp,
                timeout: req.timeout,
                ..Default::default()
            };
            if let Some(secs) = self.acquiring_timeout_secs(acq_num, &pay) {
                wait_secs = wait_secs.max(secs);
            }
        }
        wait_secs.min(MAX_COMMAND_TIMEOUT_SECS)
    }

    /// Фактический тайм-аут, который эквайринговый драйвер применит к `req` (по настройкам
    /// устройства и минимумам драйвера), в секундах с округлением вверх. `None` — устройство
    /// не терминал или команда выполняется без обращения к нему.
    fn acquiring_timeout_secs(&self, num_device: u32, req: &CommandRequest) -> Option<u64> {
        let h = self.actors.get(&num_device)?;
        let cfg = &h.config;
        let effective = match cfg.kind {
            DeviceKind::SberbankPilot => openkkm_driver_sberbank::effective_command_timeout(
                &cfg.sberbank.clone().unwrap_or_default(),
                req,
            ),
            DeviceKind::InpasSmartSale => openkkm_driver_inpas::effective_command_timeout(cfg, req),
            _ => None,
        }?;
        let ms = u64::try_from(effective.as_millis()).unwrap_or(u64::MAX);
        Some(ms.div_ceil(1000).min(MAX_COMMAND_TIMEOUT_SECS))
    }

    async fn send_to_actor(&self, num_device: u32, mut req: CommandRequest) -> CommandResponse {
        req.timeout = req
            .timeout
            .filter(|t| *t > 0)
            .map(|t| t.min(MAX_COMMAND_TIMEOUT_SECS));
        // Эквайринговый драйвер без Timeout берёт тайм-аут из настроек устройства.
        let acquiring = self
            .actors
            .get(&num_device)
            .is_some_and(|h| h.config.kind.is_acquiring());
        if req.timeout.is_none() && !acquiring {
            req.timeout = Some(self.config.read().await.server.default_timeout_secs);
        }
        let cmd = req.command.clone();
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let Some(handle) = self.actors.get(&num_device) else {
            return CommandResponse::error(
                cmd,
                id_cmd,
                num_device,
                ExecuteStatus::NotFound,
                format!("Устройство №{num_device} не найдено"),
            );
        };
        let tx = handle.tx.clone();
        drop(handle);
        let _busy = DeviceBusyGuard::new(&self.busy_devices, num_device);

        let (reply_tx, reply_rx) = oneshot::channel();
        if tx
            .send(ActorMsg::Execute {
                request: Box::new(req),
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return CommandResponse::error(
                cmd,
                id_cmd,
                num_device,
                ExecuteStatus::Error,
                format!("Актор устройства №{num_device} недоступен"),
            );
        }

        let resp = match reply_rx.await {
            Ok(Ok(resp)) => resp,
            Ok(Err(e)) => {
                // Драйверы сами возвращают Indeterminate, когда запрос мог дойти до устройства:
                // АТОЛ — для фискальных заданий, Штрих-М — после отправки кадра, INPAS и
                // Сбербанк — для финансовых операций. `Transport` означает, что соединение
                // не установлено или закрыто ДО отправки: команда не выполнялась, это обычная
                // ошибка (Status=2), иначе касса не сможет повторить заведомо не начатую
                // операцию. Тайм-аут остаётся неоднозначным для любой меняющей состояние
                // команды (не финансовые команды терминала, нефискальная печать), поэтому
                // для неё по-прежнему «исход неизвестен». Для команд только чтения тайм-аут —
                // обычная ошибка (повтор безопасен).
                let e = if matches!(e, OpenKkmError::Indeterminate(_))
                    || (matches!(e, OpenKkmError::Timeout { .. }) && !is_read_only_command(&cmd))
                {
                    OpenKkmError::Indeterminate(format!("требуется сверка перед повтором. {e}"))
                } else {
                    e
                };
                CommandResponse::from_error(cmd, id_cmd, num_device, &e)
            }
            Err(_) if is_read_only_command(&cmd) => CommandResponse::error(
                cmd,
                id_cmd,
                num_device,
                ExecuteStatus::Error,
                "Устройство не вернуло ответ",
            ),
            Err(_) => CommandResponse::from_error(
                cmd,
                id_cmd,
                num_device,
                &OpenKkmError::Indeterminate(
                    "требуется сверка: устройство не вернуло ответ".into(),
                ),
            ),
        };
        self.observe_response_for_diag(num_device, &resp);
        resp
    }

    /// Функция проверки COM-порта для ручной диагностики.
    pub(crate) fn com_probe(&self) -> crate::diagnostics::ComProbe {
        self.com_probe
            .get()
            .copied()
            .unwrap_or(crate::diagnostics::is_com_port_access_denied)
    }

    /// Подмена проверки COM-порта (тесты).
    #[cfg(test)]
    pub(crate) fn set_com_probe(&self, probe: crate::diagnostics::ComProbe) {
        let _ = self.com_probe.set(probe);
    }

    /// Учёт исхода команды правилами диагностического снимка телеметрии.
    fn observe_response_for_diag(&self, num_device: u32, resp: &CommandResponse) {
        if !self.telemetry.is_enabled() {
            return;
        }
        let Some(obs) = crate::diag_snapshot::observation_for(resp) else {
            return;
        };
        let kind = self
            .actors
            .get(&num_device)
            .map(|h| format!("{:?}", h.config.kind))
            .unwrap_or_default();
        self.observe_for_diag(num_device, &kind, &resp.command, obs, &resp.error);
    }

    /// Правила диагностического снимка: при срабатывании снимок собирается в фоновой
    /// задаче с ограничением времени и не задерживает команды. Только при включённой
    /// телеметрии.
    pub(crate) fn observe_for_diag(
        &self,
        num_device: u32,
        device_kind: &str,
        command: &str,
        obs: crate::diag_snapshot::Observation,
        error_text: &str,
    ) {
        use crate::diag_snapshot::{self as ds, Observation};
        if !self.telemetry.is_enabled() {
            return;
        }
        let failure = match obs {
            Observation::Success => None,
            Observation::InitError => Some(ds::FailureCategory::Init),
            Observation::Indeterminate => Some(ds::FailureCategory::Indeterminate),
            Observation::Failure(ds::FailureCategory::Other) => None,
            Observation::Failure(cat) => Some(cat),
        };
        let signature = failure
            .map(|cat| ds::error_signature(device_kind, cat, error_text))
            .unwrap_or_default();
        let fire = self
            .diag_limiter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .observe(num_device, obs, &signature, Utc::now());
        let Some(fire) = fire else {
            return;
        };
        let Some(mgr) = self.self_ref.upgrade() else {
            return;
        };
        let kind = device_kind.to_string();
        let command = crate::telemetry::sanitize_command_name(command);
        let text = error_text.to_string();
        tokio::spawn(async move {
            let collected = tokio::time::timeout(
                ds::COLLECT_BUDGET,
                ds::collect_facts(&mgr, num_device, fire, kind.clone(), text.clone()),
            )
            .await;
            match collected {
                Ok(Some(facts)) => {
                    let snapshot = ds::build_snapshot(&facts);
                    mgr.telemetry.report_diag(&kind, Some(&command), snapshot);
                }
                Ok(None) => tracing::debug!(num_device, "Диагностический снимок не собран"),
                Err(_) => tracing::debug!(
                    num_device,
                    "Диагностический снимок не собран за отведённое время"
                ),
            }
        });
    }

    /// Проверка драйвером ККТ всех вариантов чека, которые могут быть отправлены после
    /// эквайринга (см. [`receipt_probes`]).
    async fn validate_probes(
        &self,
        num_device: u32,
        req: &CommandRequest,
        will_acquire: bool,
        electronic_total: f64,
    ) -> Result<()> {
        for probe in receipt_probes(req, will_acquire, electronic_total)? {
            self.validate_on_actor(num_device, probe).await?;
        }
        Ok(())
    }

    /// Проверка готовности к фискальному документу драйвером (`prepare_check`) до эквайринга.
    async fn validate_on_actor(&self, num_device: u32, req: CommandRequest) -> Result<()> {
        let Some(tx) = self.actors.get(&num_device).map(|h| h.tx.clone()) else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if tx
            .send(ActorMsg::Validate {
                request: Box::new(req),
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Err(OpenKkmError::DeviceInactive(format!(
                "Актор устройства №{num_device} недоступен"
            )));
        }
        reply_rx.await.map_err(|_| {
            OpenKkmError::DeviceInactive(format!(
                "Устройство №{num_device} не ответило на проверку чека"
            ))
        })?
    }

    fn resolve_device(&self, req: &CommandRequest) -> Option<u32> {
        let wants_scale = matches!(req.command.as_str(), "GetWeight" | "GetDataWeight");
        let wants_scanner = matches!(req.command.as_str(), "ReadBarcode" | "GetBarcode");
        let wants_acquiring = matches!(
            req.command.as_str(),
            "PayByPaymentCard"
                | "ReturnPaymentByPaymentCard"
                | "CancelPaymentByPaymentCard"
                | "AuthorisationByPaymentCard"
                | "AuthConfirmationByPaymentCard"
                | "CancelAuthorisationByPaymentCard"
                | "EmergencyReversal"
                | "Settlement"
                | "TerminalReport"
                | "TransactionDetails"
                | "PrintSlipOnTerminal"
        );

        self.actors
            .iter()
            .filter(|e| {
                let d = &e.config;
                let snap = e.status_rx.borrow();
                let matches_id = |expected: &Option<String>, actual: &str| {
                    expected
                        .as_deref()
                        .is_none_or(|v| v.is_empty() || v == actual)
                };
                self.permitted(d)
                    && (req.num_device == 0 || req.num_device == d.num_device)
                    && matches_id(&req.id_device, &d.id_device)
                    && matches_id(&req.inn_kkm, &snap.unit_info.inn)
                    && matches_id(&req.kkt_number, &snap.unit_info.kkt_number)
                    && match req.command.as_str() {
                        "OnOffUnut" => req.num_device > 0,
                        _ if !d.enabled => false,
                        // Состояние устройства по явному адресу — у любого устройства
                        // (терминалы, весы и сканер тоже отвечают на GetDataKKT); без адреса
                        // GetDataKKT, как и прежде, выбирает ККТ.
                        "DeviceTest" | "GetDataKKT"
                            if req.num_device > 0
                                || req.id_device.as_ref().is_some_and(|v| !v.is_empty()) =>
                        {
                            true
                        }
                        _ if wants_scale => d.kind == DeviceKind::Scale,
                        _ if wants_scanner => d.kind == DeviceKind::BarcodeScanner,
                        _ if wants_acquiring => d.kind.is_acquiring(),
                        _ => d.kind.is_fiscal(),
                    }
            })
            .map(|e| e.config.num_device)
            .min()
    }

    fn resolve_acquiring_slot(&self, requested: Option<u32>) -> Option<u32> {
        self.resolve_device(&CommandRequest {
            command: "PayByPaymentCard".into(),
            num_device: requested.unwrap_or_default(),
            ..Default::default()
        })
    }

    fn find_first_fiscal(&self) -> Option<u32> {
        self.resolve_device(&CommandRequest::default())
    }

    /// Print a banking/settlement slip text on the specified fiscal printer as a non-fiscal receipt.
    async fn print_slip_on_kkt(&self, kkt_num: u32, slip: &str, copies: u32) {
        let mut lines: Vec<CheckString> = slip
            .lines()
            .map(|line| CheckString {
                print_text: Some(PrintString {
                    text: line.trim_end().to_string(),
                    font: Some(0),
                    intensity: None,
                }),
                ..Default::default()
            })
            .collect();
        lines.push(CheckString {
            end_page: Some(true),
            ..Default::default()
        });
        let doc_req = CommandRequest {
            command: "PrintDocument".to_string(),
            num_device: kkt_num,
            is_fiscal_check: Some(false),
            number_copies: Some(copies.clamp(1, 3)),
            check_strings: Some(lines),
            ..Default::default()
        };
        let res = self.send_to_actor(kkt_num, doc_req).await;
        if res.status != ExecuteStatus::Ok {
            tracing::warn!(
                kkt_num,
                error = %res.error,
                "Failed to auto-print acquiring slip on KKT"
            );
        }
    }

    async fn handle_print_sbp_qr(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let kkt_num = req.num_device;
        let qr = req.code_qr.as_deref().unwrap_or("").trim();
        if qr.is_empty() {
            return CommandResponse::error(
                "PrintSbpQr",
                id_cmd,
                kkt_num,
                ExecuteStatus::Error,
                "Не указана ссылка QR-кода СБП (поле CodeQR)",
            );
        }
        let mut lines = Vec::new();
        let header = req
            .top_string
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("ОПЛАТА ПО СБП (QR-КОД)");
        lines.push(CheckString {
            print_text: Some(PrintString {
                text: header.to_string(),
                font: Some(0),
                intensity: Some(15),
            }),
            ..Default::default()
        });
        if let Some(amt) = req.amount.filter(|v| *v > 0.0) {
            lines.push(CheckString {
                print_text: Some(PrintString {
                    text: format!("Сумма к оплате: {amt:.2} RUB"),
                    font: Some(0),
                    intensity: None,
                }),
                ..Default::default()
            });
        }
        lines.push(CheckString {
            bar_code: Some(PrintBarcode {
                barcode_type: "QR".to_string(),
                barcode: qr.to_string(),
            }),
            ..Default::default()
        });
        let footer = req
            .bottom_string
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Отсканируйте QR в приложении банка");
        lines.push(CheckString {
            print_text: Some(PrintString {
                text: footer.to_string(),
                font: Some(0),
                intensity: None,
            }),
            ..Default::default()
        });
        lines.push(CheckString {
            end_page: Some(true),
            ..Default::default()
        });

        let doc_req = CommandRequest {
            command: "PrintDocument".to_string(),
            num_device: kkt_num,
            is_fiscal_check: Some(false),
            check_strings: Some(lines),
            ..Default::default()
        };
        let mut resp = self.send_to_actor(kkt_num, doc_req).await;
        resp.command = "PrintSbpQr".to_string();
        resp.id_command = id_cmd;
        if resp.status == ExecuteStatus::Ok {
            resp.qr_code = Some(qr.to_string());
            resp.message = "QR-код СБП отправлен на печать".to_string();
        }
        resp
    }

    async fn handle_print_slip(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let kkt_num = req.num_device;
        let text = req
            .top_string
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                req.check_strings.as_ref().map(|cs| {
                    cs.iter()
                        .filter_map(|l| l.print_text.as_ref().map(|p| p.text.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
            })
            .unwrap_or_default();
        if text.trim().is_empty() {
            return CommandResponse::error(
                "PrintSlip",
                id_cmd,
                kkt_num,
                ExecuteStatus::Error,
                "Не передан текст слипа (TopString или CheckStrings)",
            );
        }
        let copies = req.number_copies.unwrap_or(1).clamp(1, 3);
        self.print_slip_on_kkt(kkt_num, &text, copies).await;
        let mut resp = CommandResponse::ok("PrintSlip", id_cmd, kkt_num);
        resp.message = format!("Слип отправлен на печать ({copies} экз.)");
        resp
    }

    /// Coordinated end-of-day operation: closes the fiscal shift on KKT (Z-report) AND runs
    /// acquiring `Settlement` on INPAS, printing the settlement slip on KKT if needed.
    async fn handle_close_shift_with_settlement(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let kkt_num = req.num_device;

        let t0 = std::time::Instant::now();
        let close_req = CommandRequest {
            command: "CloseShift".to_string(),
            num_device: kkt_num,
            cashier_name: req.cashier_name.clone(),
            cashier_vatin: req.cashier_vatin.clone(),
            not_print: req.not_print,
            id_command: (!id_cmd.is_empty()).then(|| sub_command_id(&id_cmd, "kkt")),
            ..Default::default()
        };
        let mut kkt_resp = self.send_to_actor(kkt_num, close_req.clone()).await;
        let kkt_name = self
            .actors
            .get(&kkt_num)
            .map(|h| h.config.name.clone())
            .unwrap_or_else(|| format!("Устройство №{kkt_num}"));
        self.audit.log_command(
            &kkt_name,
            &close_req,
            &kkt_resp,
            t0.elapsed().as_millis() as u64,
        );

        let acq_num = self.resolve_acquiring_slot(req.num_device_by_processing);

        kkt_resp.command = "CloseShiftWithSettlement".to_string();
        kkt_resp.id_command = id_cmd.clone();

        let Some(acq_num) = acq_num else {
            if kkt_resp.status == ExecuteStatus::Ok {
                kkt_resp.message = "Смена закрыта (банковский терминал не подключён)".to_string();
            }
            return kkt_resp;
        };

        let t1 = std::time::Instant::now();
        let set_req = CommandRequest {
            command: "Settlement".to_string(),
            num_device: acq_num,
            detailed: req.detailed,
            id_command: (!id_cmd.is_empty()).then(|| sub_command_id(&id_cmd, "settlement")),
            timeout: req.timeout,
            ..Default::default()
        };
        let set_resp = self.send_to_actor(acq_num, set_req.clone()).await;
        let acq_name = self
            .actors
            .get(&acq_num)
            .map(|h| h.config.name.clone())
            .unwrap_or_else(|| format!("Устройство №{acq_num}"));
        self.audit.log_command(
            &acq_name,
            &set_req,
            &set_resp,
            t1.elapsed().as_millis() as u64,
        );

        // Исход сверки неизвестен — неизвестен исход всей команды: Status=1 «требуется
        // сверка», поздний результат терминала привязывается к этой команде.
        if set_resp.indeterminate {
            let reason = if kkt_resp.status == ExecuteStatus::Ok && !kkt_resp.indeterminate {
                format!("{SHIFT_CLOSED_SETTLEMENT_UNKNOWN}: {}", set_resp.error)
            } else if kkt_resp.indeterminate {
                format!(
                    "Исход закрытия смены на ККТ и сверки итогов на банковском терминале неизвестен: {} | {}",
                    kkt_resp.error, set_resp.error
                )
            } else {
                format!(
                    "Смена на ККТ не закрыта: {}. Исход сверки итогов на банковском терминале неизвестен: {}",
                    kkt_resp.error, set_resp.error
                )
            };
            kkt_resp.terminal_id = set_resp.terminal_id.or(kkt_resp.terminal_id);
            kkt_resp.mark_indeterminate(reason);
            kkt_resp.warning = "Не повторяйте сверку итогов до проверки терминала: запросите \
                                GetRezult по этому IdCommand"
                .into();
            return kkt_resp;
        }

        if set_resp.status == ExecuteStatus::Ok {
            if let Some(ref slip) = set_resp.slip {
                if !slip.trim().is_empty()
                    && !set_resp.print_slip_on_terminal.unwrap_or(false)
                    && !req.not_print.unwrap_or(false)
                {
                    self.print_slip_on_kkt(kkt_num, slip, 1).await;
                }
                kkt_resp.slip = Some(slip.clone());
            }
            kkt_resp.terminal_id = set_resp.terminal_id;
            if kkt_resp.status == ExecuteStatus::Ok {
                kkt_resp.message =
                    "Смена закрыта на ККТ и выполнена сверка итогов на банковском терминале"
                        .to_string();
            } else {
                kkt_resp.warning =
                    "Сверка итогов на терминале прошла успешно, но закрытие смены на ККТ вернуло ошибку"
                        .to_string();
            }
        } else {
            let warn = format!("Ошибка сверки итогов на терминале: {}", set_resp.error);
            self.telemetry.report_error(
                Some("Acquiring".to_string()),
                "Settlement",
                "settlement_error",
                &warn,
                t1.elapsed().as_millis() as u64,
            );
            if kkt_resp.status == ExecuteStatus::Ok {
                kkt_resp.warning = warn;
                kkt_resp.message =
                    "Смена на ККТ закрыта, но сверка итогов на терминале не удалась".to_string();
            } else {
                kkt_resp.error = format!("{} | {}", kkt_resp.error, warn);
            }
        }

        kkt_resp
    }

    fn handle_list(&self, req: &CommandRequest) -> CommandResponse {
        let mut units: Vec<UnitListItem> = self
            .actors
            .iter()
            .filter(|h| self.permitted(&h.config))
            .map(|h| h.status_rx.borrow().unit_info.clone())
            .filter(|u| req.num_device == 0 || u.num_device == req.num_device)
            .filter(|u| {
                req.inn_kkm
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .is_none_or(|inn| u.inn == inn)
            })
            .filter(|u| req.active.is_none_or(|a| u.active == a))
            .filter(|u| req.on_off.is_none_or(|o| u.on_off == o))
            .filter(|u| req.fn_is_fiscal.is_none_or(|f| u.fn_is_fiscal == f))
            .filter(|u| req.fn_mem_overflowl.is_none_or(|f| u.fn_mem_overflowl == f))
            .collect();
        for u in &mut units {
            if u.inn_kkm.is_empty() && !u.inn.is_empty() {
                u.inn_kkm = u.inn.clone();
            }
        }
        units.sort_by_key(|u| u.num_device);

        let mut resp = CommandResponse::ok(
            "List",
            req.id_command.clone().unwrap_or_default(),
            req.num_device,
        );
        resp.version_prog = Some(format!("OpenKKM {}", env!("CARGO_PKG_VERSION")));
        resp.list_unit = Some(units);
        resp
    }

    fn handle_server_data(&self, id_cmd: &str) -> CommandResponse {
        let mut sys = System::new();
        sys.refresh_memory();
        let uptime_secs = (Utc::now() - self.started_at).num_seconds().max(0);
        let hours = uptime_secs / 3600;
        let mins = (uptime_secs % 3600) / 60;
        let secs = uptime_secs % 60;

        let mut resp = CommandResponse::ok("GetServerData", id_cmd, 0);
        resp.server_data = Some(ServerData {
            server_name: "OpenKKM (Rust)".to_string(),
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            server_date_start: self.started_at.format("%Y-%m-%dT%H:%M:%S").to_string(),
            server_up_time: format!("{hours:02}:{mins:02}:{secs:02}"),
            os_version: System::os_version().unwrap_or_default(),
            os_platform: std::env::consts::OS.to_string(),
            os_name: System::name().unwrap_or_else(|| std::env::consts::OS.to_string()),
            os_cur_date_time: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            pc_server_name: System::host_name().unwrap_or_default(),
            pc_physical_memory: sys.total_memory(),
            pc_free_physical_memory: sys.available_memory(),
            pc_number_of_cores: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
        });
        resp
    }

    /// Поздний результат операции с ключом `key` от эквайринговых устройств
    /// (только от устройства `device`, если оно задано).
    async fn collect_late_result(
        &self,
        key: &LateResultKey,
        device: Option<u32>,
    ) -> Option<CommandResponse> {
        let txs: Vec<mpsc::Sender<ActorMsg>> = self
            .actors
            .iter()
            .filter(|h| h.config.kind.is_acquiring())
            .filter(|h| device.is_none_or(|n| *h.key() == n))
            .map(|h| h.tx.clone())
            .collect();
        for tx in txs {
            let (reply_tx, reply_rx) = oneshot::channel();
            let msg = ActorMsg::TakeLateResult {
                key: key.clone(),
                reply: reply_tx,
            };
            if tx.try_send(msg).is_err() {
                continue;
            }
            if let Ok(Ok(Some(late))) =
                tokio::time::timeout(LATE_RESULT_POLL_TIMEOUT, reply_rx).await
            {
                return Some(late);
            }
        }
        None
    }

    /// Для записи «исход неизвестен» запрашивает у терминала поздний результат этой операции
    /// и, если он есть, обновляет журнал команд.
    async fn reconcile_with_late_result(
        &self,
        id_cmd: &str,
        current: &CommandResponse,
    ) -> Option<CommandResponse> {
        // Оплата в составе чека ищется по внутреннему идентификатору на любом терминале
        // (номер терминала в записи чека не хранится); самостоятельная банковская команда —
        // по своему IdCommand и имени команды только на своём устройстве.
        // Сверка итогов в составе закрытия смены — так же, по внутреннему идентификатору.
        let part = COMPOSITE_PARTS
            .iter()
            .find(|(_, parent)| *parent == current.command)
            .map(|(part, _)| *part);
        let standalone = part.is_none();
        let (key, device) = match part {
            None => {
                let key = LateResultKey {
                    id_command: id_cmd.to_owned(),
                    command: Some(current.command.clone()),
                };
                (key, Some(current.num_device))
            }
            Some(part) => {
                let key = LateResultKey {
                    id_command: sub_command_id(id_cmd, part),
                    command: None,
                };
                (key, None)
            }
        };
        let Some(late) = self.collect_late_result(&key, device).await else {
            // Актор мог только что записать поздний результат в журнал сам — берём
            // актуальную запись журнала.
            return self.store.get(id_cmd).map(|r| r.response);
        };
        Some(apply_late_result(&self.store, &self.audit, id_cmd, current, late, standalone).await)
    }

    async fn handle_get_rezult(&self, id_cmd: &str) -> CommandResponse {
        if id_cmd.is_empty() {
            // Status=3 сохранён для совместимости; вид ошибки — запрос отклонён до выполнения.
            let mut resp = CommandResponse::error(
                "GetRezult",
                "",
                0,
                ExecuteStatus::NotFound,
                "Не указан IdCommand для GetRezult",
            );
            resp.error_kind = Some(openkkm_core::api::ERROR_KIND_INVALID.into());
            return resp;
        }
        match self.store.get(id_cmd) {
            Some(mut rec) => {
                if rec.response.indeterminate {
                    // По IdCommand записи (для псевдонима — исходной команды).
                    let own_id = rec.id_command.clone();
                    if let Some(updated) = self
                        .reconcile_with_late_result(&own_id, &rec.response)
                        .await
                    {
                        rec.response = updated;
                    }
                }
                // Canonical GetRezult envelope: outer Status=0 / Command="GetRezult",
                // inner Rezult carries the actual command's Command, Status (0/1/2/4), and payload.
                let mut env = CommandResponse::ok("GetRezult", id_cmd, rec.response.num_device);
                env.rezult = Some(Box::new(rec.response));
                env
            }
            None => CommandResponse::error(
                "GetRezult",
                id_cmd,
                0,
                ExecuteStatus::NotFound,
                format!("Команда с IdCommand={id_cmd} не найдена"),
            ),
        }
    }

    async fn handle_get_good_code_data(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let bc = req.bar_code.as_deref().unwrap_or("");
        let parsed = parse_marking_code(bc);
        let pr = self.permit_client.validate_code(&parsed).await;

        let mut resp = CommandResponse::ok("GetGoodCodeData", id_cmd, req.num_device);
        if !parsed.is_parsed {
            resp.warning = parsed.errors.clone();
        }
        resp.data_product_code = Some(parsed);
        resp.validation_pr = Some(pr);
        resp
    }

    async fn handle_validation_marking_code(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let mut results = Vec::new();
        if let Some(ref list) = req.good_code_datas {
            for item in list {
                let good = openkkm_core::api::GoodCodeData {
                    try_bar_code: item.try_bar_code.clone(),
                    bar_code: item.bar_code.clone(),
                    marking_code_base64: item.marking_code_base64.clone(),
                    ..Default::default()
                };
                let raw = match extract_unified_marking_code(&good) {
                    Ok(Some(code)) => code,
                    Ok(None) => {
                        return CommandResponse::error(
                            &req.command,
                            id_cmd,
                            req.num_device,
                            ExecuteStatus::Error,
                            "Не указан код маркировки",
                        )
                    }
                    Err(e) => {
                        return CommandResponse::error(
                            &req.command,
                            id_cmd,
                            req.num_device,
                            ExecuteStatus::Error,
                            e.to_string(),
                        )
                    }
                };
                let parsed = parse_marking_code(&raw);
                let pr = self
                    .permit_client
                    .check_code_for_operation(
                        &parsed,
                        matches!(req.type_check, Some(1 | 3 | 11 | 13)),
                    )
                    .await;
                results.push(openkkm_core::api::MarkingCodeValidationItem {
                    name: item.name.clone().unwrap_or_default(),
                    bar_code: raw.to_string(),
                    try_bar_code: parsed.try_bar_code.clone(),
                    cis: parsed.cis.clone(),
                    industry_props: pr
                        .industry_props
                        .clone()
                        .or_else(|| item.industry_props.clone()),
                    validation_pr: Some(pr),
                    validation_kkt: None,
                });
            }
        }
        let mut resp = CommandResponse::ok("ValidationMarkingCode", id_cmd, req.num_device);
        resp.marking_code_validation = Some(results);
        resp
    }

    async fn handle_on_off_unit(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let num = req.num_device;
        let enabled = req.active.or(req.on_off).unwrap_or(true);
        let Some(handle) = self.actors.get(&num) else {
            return CommandResponse::error(
                "OnOffUnut",
                id_cmd,
                num,
                ExecuteStatus::NotFound,
                format!("Устройство №{num} не найдено"),
            );
        };
        let tx = handle.tx.clone();
        let busy = handle.in_flight.load(Ordering::SeqCst);
        drop(handle);
        if busy && !enabled {
            return CommandResponse::error(
                "OnOffUnut",
                id_cmd,
                num,
                ExecuteStatus::Error,
                format!("На устройстве №{num} ещё идёт операция — дождитесь её завершения"),
            );
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = tx
            .send(ActorMsg::SetEnabled {
                enabled,
                reply: reply_tx,
            })
            .await;
        if reply_rx.await.is_err() {
            return CommandResponse::error(
                "OnOffUnut",
                id_cmd,
                num,
                ExecuteStatus::Error,
                "Устройство не подтвердило смену состояния",
            );
        }
        if let Some(mut handle) = self.actors.get_mut(&num) {
            handle.config.enabled = enabled;
        }

        // Состояние устройства уже изменено — оно отражается в памяти, даже если запись
        // на диск не удалась; ошибка записи не скрывается.
        let mut saved = Ok(());
        {
            let mut app_cfg = self.config.write().await;
            let set_enabled = |cfg: &mut AppConfig| {
                if let Some(d) = cfg.devices.iter_mut().find(|d| d.num_device == num) {
                    d.enabled = enabled;
                }
            };
            if let Some(ref path) = self.config_path {
                saved = AppConfig::save_with(path, &app_cfg, set_enabled).map(|_| ());
            }
            set_enabled(&mut app_cfg);
        }
        let mut resp = CommandResponse::ok("OnOffUnut", id_cmd, num);
        if let Err(e) = saved {
            tracing::error!(num_device = num, error = %e, "Состояние устройства не сохранено в конфигурации");
            resp.warning = format!(
                "Состояние устройства изменено, но не сохранено в конфигурации и сбросится после перезапуска: {e}"
            );
        }
        resp
    }
}

/// Предупреждение об устройстве: сбой в работе (очередь ОФД, ФН, бумага) или требование
/// закона со сроком (см. [`crate::requirements_alerts`]).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DeviceAlert {
    pub num_device: u32,
    pub device_name: String,
    pub severity: String, // "warn" | "error"
    /// "ofd" | "fn_expiry" | "fn_memory" | "paper" | "firmware_outdated" | "ffd_outdated" |
    /// "requirements_2027"
    pub kind: String,
    pub message: String,
    /// Заголовок требования; у сбоев не заполняется.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Срок требования: «С 1 марта 2027» или «Уже действует».
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// Короткая метка для карточки устройства.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    /// Что сделать, по порядку.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
}

/// Device candidate shown in Step 2 of the interactive onboarding wizard.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WizardDeviceCandidate {
    pub num_device: u32,
    pub selected: bool,
    pub label: String,
    pub kind_label: String,
    pub is_network: bool,
    pub is_emulator: bool,
    pub transport_summary: String,
    pub details: String,
    pub config: DeviceConfig,
}

impl WizardDeviceCandidate {
    pub fn from_device_config(cfg: &DeviceConfig, selected: bool) -> Self {
        let (kind_label, is_emulator) = match cfg.kind {
            DeviceKind::Atol5 => ("ККТ АТОЛ (Платформа 5.0 / ФФД 1.2)", false),
            DeviceKind::DreamkasPirit => ("Дримкас Вики Принт / Пирит (ФФД 1.2)", false),
            DeviceKind::ShtrihM => ("ККТ Штрих-М / Ритейл-01Ф (ФФД 1.2)", false),
            DeviceKind::InpasSmartSale => ("Терминал INPAS SmartSale (PAX / Verifone)", false),
            DeviceKind::SberbankPilot => ("Терминал Сбербанк (UPOS / pilot_nt)", false),
            DeviceKind::Scale => ("Электронные весы (Масса-К / Штрих-Принт)", false),
            DeviceKind::BarcodeScanner => ("Сканер штрихкодов (COM)", false),
            DeviceKind::KktEmulator => ("Эмулятор ККТ (для теста без кассы)", true),
            DeviceKind::GateEmulator => ("Эмулятор Эквайринга (для теста)", true),
            DeviceKind::AtolOnline => ("Облачная касса АТОЛ Онлайн (v5, ФФД 1.2)", false),
        };
        let (is_network, transport_summary) = match &cfg.transport {
            TransportConfig::UsbAuto => (false, "USB Auto (ДТО 10)".to_string()),
            TransportConfig::Serial {
                port, baud_rate, ..
            } => (false, format!("{port} @ {baud_rate}")),
            TransportConfig::Tcp { host, port, .. } => (true, format!("TCP {host}:{port}")),
            TransportConfig::Http { url, .. } => (false, format!("DualConnector HTTP ({url})")),
            TransportConfig::DualConnectorDll { dll_path, .. } => (
                false,
                format!(
                    "INPAS DualConnector.dll ({})",
                    dll_path.as_deref().unwrap_or("авто")
                ),
            ),
            TransportConfig::Virtual => (false, "Виртуальный драйвер".to_string()),
        };
        let mut details_parts = Vec::new();
        if let Some(ref hw) = cfg.hardware_id {
            details_parts.push(format!("ID: {hw}"));
        }
        if let Some(ref inp) = cfg.inpas {
            if !inp.terminal_id.is_empty() {
                details_parts.push(format!("TerminalID: {}", inp.terminal_id));
            }
        }
        if details_parts.is_empty() {
            details_parts.push(if is_emulator {
                "Готов к мгновенной проверке X-отчёта и чеков ФФД 1.2".to_string()
            } else {
                "Готов к подключению".to_string()
            });
        }
        Self {
            num_device: cfg.num_device,
            selected,
            label: cfg.name.clone(),
            kind_label: kind_label.to_string(),
            is_network,
            is_emulator,
            transport_summary,
            details: details_parts.join(" • "),
            config: cfg.clone(),
        }
    }
}

#[cfg(test)]
mod fiscal_math_tests {
    use super::*;
    use openkkm_core::api::RegisterItem;

    fn check(items: &[(f64, f64)], cash: f64) -> CommandRequest {
        CommandRequest {
            command: "RegisterCheck".into(),
            cash: Some(cash),
            check_strings: Some(
                items
                    .iter()
                    .map(|&(quantity, price)| CheckString {
                        register: Some(RegisterItem {
                            name: "Товар".into(),
                            quantity,
                            price,
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn amounts(req: &CommandRequest) -> Vec<f64> {
        req.check_strings
            .iter()
            .flatten()
            .filter_map(|l| l.register.as_ref().map(|r| r.amount))
            .collect()
    }

    // П.6: 0.3×0.95 = 0.285 → 0.29 (половина вверх), а не 0.28 из-за погрешности f64.
    #[test]
    fn line_amounts_use_integer_kopecks() -> Result<()> {
        let mut req = check(&[(0.3, 0.95), (0.5, 0.57), (3.0, 33.33)], 200.0);
        validate_receipt(&mut req)?;
        assert_eq!(amounts(&req), vec![0.29, 0.29, 99.99]);
        // Оплата ровно на сумму чека (100.57) принимается.
        let mut exact = check(&[(0.3, 0.95), (0.5, 0.57), (3.0, 33.33)], 100.57);
        validate_receipt(&mut exact)?;
        let mut short = check(&[(0.3, 0.95)], 0.28);
        assert!(validate_receipt(&mut short).is_err());
        Ok(())
    }

    // П.15: в телеметрию не уходит название товара.
    #[test]
    fn permit_block_telemetry_has_no_product_name() {
        let msg = permit_block_telemetry_message("sold=true");
        assert!(msg.contains("sold=true"));
        assert!(!msg.contains("Товар"));
    }

    // П.12: временные идентификаторы распознаются, аппаратные — нет.
    #[test]
    fn provisional_hardware_ids() {
        for id in [
            None,
            Some(""),
            Some("inpas:serial:COM6"),
            Some("atol:serial://COM3"),
            Some("inpas:tcp://10.0.0.1:5555"),
            Some("atol:usb-auto"),
            Some("inpas:dualconnector-http-8080"),
        ] {
            assert!(is_provisional_hardware_id(id), "{id:?}");
        }
        for id in [
            "inpas:95039854",
            "atol:00106225250011",
            "inpas:mac:C8:40:52:E4:7E:C5",
        ] {
            assert!(!is_provisional_hardware_id(Some(id)), "{id}");
        }
    }

    // П.8: сумма прямой эквайринговой команды.
    #[test]
    fn acquiring_amount_validation() {
        let req = |cmd: &str, amount: Option<f64>| CommandRequest {
            command: cmd.into(),
            amount,
            ..Default::default()
        };
        for bad in [
            req("PayByPaymentCard", Some(-1.0)),
            req("PayByPaymentCard", Some(f64::NAN)),
            req("PayByPaymentCard", Some(f64::INFINITY)),
            req("PayByPaymentCard", Some(0.0)),
            req("PayByPaymentCard", None),
            req("EmergencyReversal", Some(-0.5)),
        ] {
            let mut r = bad;
            assert!(validate_acquiring_amount(&mut r).is_err(), "{:?}", r.amount);
        }
        let mut ok = req("PayByPaymentCard", Some(0.285));
        assert!(validate_acquiring_amount(&mut ok).is_ok());
        assert_eq!(ok.amount, Some(0.29));
        assert!(validate_acquiring_amount(&mut req("Settlement", None)).is_ok());
    }
}

#[cfg(test)]
mod connector_tests {
    use super::*;
    #[test]
    fn only_unique_non_placeholder_terminal_can_be_rebound() {
        let mut devices = AppConfig::default().devices;
        for dev in &mut devices {
            dev.kind = DeviceKind::InpasSmartSale;
            dev.inpas = Some(Default::default());
        }
        assert!(DeviceManager::unique_terminal(&devices, None).is_none());
        assert!(DeviceManager::unique_terminal(&devices, Some("00000001")).is_none());
        if let Some(last) = devices.last_mut() {
            last.inpas.get_or_insert_with(Default::default).terminal_id = "123".into();
        }
        assert_eq!(
            DeviceManager::unique_terminal(&devices, Some("123")).map(|d| d.num_device),
            Some(2)
        );
        if let Some(first) = devices.first_mut() {
            first.inpas.get_or_insert_with(Default::default).terminal_id = "123".into();
        }
        assert!(DeviceManager::unique_terminal(&devices, Some("123")).is_none());
    }

    #[tokio::test]
    async fn untrusted_dll_does_not_replace_active_slot() -> Result<()> {
        let mut cfg = AppConfig::default();
        cfg.telemetry.enabled = false;
        cfg.server.allow_emulator = true;
        cfg.server.data_dir.clear();
        let mut replacement = cfg
            .devices
            .last()
            .cloned()
            .ok_or_else(|| OpenKkmError::Internal("Нет тестового слота".into()))?;
        let manager = DeviceManager::new(cfg, None)?;
        replacement.kind = DeviceKind::InpasSmartSale;
        replacement.transport = TransportConfig::DualConnectorDll {
            dll_path: Some("untrusted.dll".into()),
            timeout_ms: 5000,
        };
        assert!(manager.upsert_device(replacement).await.is_err());
        assert!(manager
            .actors
            .get(&2)
            .is_some_and(|h| h.config.kind == DeviceKind::GateEmulator && !h.tx.is_closed()));
        assert!(manager
            .config_snapshot()
            .await
            .devices
            .iter()
            .any(|d| d.num_device == 2 && d.kind == DeviceKind::GateEmulator));
        manager.shutdown_all().await;
        Ok(())
    }
}

#[cfg(test)]
mod late_result_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[test]
    fn polling_trace_keeps_errors() {
        for status in [
            ExecuteStatus::Ok,
            ExecuteStatus::Run,
            ExecuteStatus::NotFound,
        ] {
            assert!(!should_trace_command("GetRezult", status));
        }
        assert!(should_trace_command("GetRezult", ExecuteStatus::Error));
        assert!(should_trace_command("List", ExecuteStatus::NotFound));
    }

    // Поздний результат облачной кассы для чека с оплатой картой: сведения об оплате
    // сохраняются, отказ в регистрации после одобренной оплаты требует сверки.
    #[test]
    fn late_cloud_check_keeps_card_payment_details() {
        let mut current = CommandResponse::ok("RegisterCheck", "chk", 1);
        current.mark_indeterminate("исход чека неизвестен".to_string());
        current.rezult_processing = Some(Box::new(ProcessingResult {
            status: ExecuteStatus::Ok,
            rrn_code: "123456789012".into(),
            universal_id: "U-1".into(),
            ..Default::default()
        }));

        let mut ok = CommandResponse::ok("RegisterCheck", "chk", 1);
        ok.check_number = Some(10);
        let merged = merge_late_result("chk", &current, ok, true);
        assert_eq!(merged.status, ExecuteStatus::Ok);
        assert!(!merged.requires_reconciliation && !merged.indeterminate);
        assert_eq!(merged.rrn_code.as_deref(), Some("123456789012"));
        assert!(merged.rezult_processing.is_some());

        let failed =
            CommandResponse::error("RegisterCheck", "chk", 1, ExecuteStatus::Error, "отклонён");
        let merged = merge_late_result("chk", &current, failed, true);
        assert_eq!(merged.status, ExecuteStatus::Error);
        assert!(merged.requires_reconciliation, "{merged:?}");
        assert!(
            merged.warning.contains("оплата по карте прошла"),
            "{}",
            merged.warning
        );
    }

    type Script = Arc<Mutex<VecDeque<Result<CommandResponse>>>>;
    /// Проверка готовности к чеку драйвером (`DeviceDriver::prepare_check`), задаётся тестом.
    type Validator = Arc<Mutex<Option<fn(&CommandRequest) -> Result<()>>>>;

    /// Драйвер-заглушка: ответы по очереди из `script`, поздние результаты из `late`,
    /// необязательная задержка выполнения до сигнала `gate`.
    struct MockDriver {
        cfg: DeviceConfig,
        script: Script,
        late: Arc<Mutex<VecDeque<CommandResponse>>>,
        gate: Option<Arc<tokio::sync::Notify>>,
        seen: Arc<Mutex<Vec<CommandRequest>>>,
        validator: Validator,
        /// Значение `operation_in_flight`, задаётся тестом.
        busy: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl DeviceDriver for MockDriver {
        fn config(&self) -> &DeviceConfig {
            &self.cfg
        }
        async fn init(&mut self) -> Result<()> {
            Ok(())
        }
        async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
            if let Ok(mut seen) = self.seen.lock() {
                seen.push(request.clone());
            }
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            let next = self.script.lock().ok().and_then(|mut q| q.pop_front());
            next.unwrap_or_else(|| {
                Ok(CommandResponse::ok(
                    &request.command,
                    request.id_command.clone().unwrap_or_default(),
                    self.cfg.num_device,
                ))
            })
        }
        async fn prepare_check(&mut self, request: &CommandRequest) -> Result<()> {
            match self.validator.lock().ok().and_then(|v| *v) {
                Some(check) => check(request),
                None => Ok(()),
            }
        }
        fn list_item(&self, _active: bool) -> UnitListItem {
            UnitListItem::default()
        }
        async fn reset_connection(&mut self) {}
        fn take_late_result(&mut self) -> Option<CommandResponse> {
            self.late.lock().ok().and_then(|mut q| q.pop_front())
        }
        fn operation_in_flight(&self) -> bool {
            self.busy.load(Ordering::SeqCst)
        }
        fn has_pending_late_results(&self) -> bool {
            self.late.lock().map(|q| !q.is_empty()).unwrap_or(false)
        }
    }

    struct Harness {
        mgr: Arc<DeviceManager>,
        script: Script,
        late: Arc<Mutex<VecDeque<CommandResponse>>>,
        /// Запросы, дошедшие до драйвера.
        seen: Arc<Mutex<Vec<CommandRequest>>>,
        validator: Validator,
        /// Фоновая операция на устройстве (`operation_in_flight` заглушки).
        busy: Arc<std::sync::atomic::AtomicBool>,
    }

    fn mock_cfg(num: u32, kind: DeviceKind) -> DeviceConfig {
        DeviceConfig {
            num_device: num,
            id_device: format!("mock-{num}"),
            name: "Заглушка".into(),
            kind,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: None,
            dreamkas: None,
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
            atol_online: None,
        }
    }

    fn harness(
        num: u32,
        kind: DeviceKind,
        gate: Option<Arc<tokio::sync::Notify>>,
    ) -> Result<Harness> {
        harness_with(num, kind, gate, |_| {}, |_| {})
    }

    fn harness_with(
        num: u32,
        kind: DeviceKind,
        gate: Option<Arc<tokio::sync::Notify>>,
        tune_app: impl FnOnce(&mut AppConfig),
        tune_dev: impl FnOnce(&mut DeviceConfig),
    ) -> Result<Harness> {
        let mut cfg = AppConfig::default();
        cfg.server.allow_emulator = true;
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        tune_app(&mut cfg);
        let mgr = DeviceManager::new(cfg, None)?;
        let script: Script = Arc::default();
        let late: Arc<Mutex<VecDeque<CommandResponse>>> = Arc::default();
        let seen: Arc<Mutex<Vec<CommandRequest>>> = Arc::default();
        let validator: Validator = Arc::default();
        let busy: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let mut dcfg = mock_cfg(num, kind);
        tune_dev(&mut dcfg);
        mgr.spawn_actor_with_driver(
            dcfg.clone(),
            Box::new(MockDriver {
                cfg: dcfg,
                script: Arc::clone(&script),
                late: Arc::clone(&late),
                gate,
                seen: Arc::clone(&seen),
                validator: Arc::clone(&validator),
                busy: Arc::clone(&busy),
            }),
        )?;
        Ok(Harness {
            mgr,
            script,
            late,
            seen,
            validator,
            busy,
        })
    }

    fn push(q: &Script, r: Result<CommandResponse>) {
        if let Ok(mut q) = q.lock() {
            q.push_back(r);
        }
    }

    fn push_late(q: &Arc<Mutex<VecDeque<CommandResponse>>>, r: CommandResponse) {
        if let Ok(mut q) = q.lock() {
            q.push_back(r);
        }
    }

    fn request(v: serde_json::Value) -> Result<CommandRequest> {
        serde_json::from_value(v).map_err(|e| OpenKkmError::InvalidRequest(e.to_string()))
    }

    fn approved(id: &str, num: u32) -> CommandResponse {
        let mut r = CommandResponse::ok("PayByPaymentCard", id, num);
        r.rrn_code = Some("RRN-777".into());
        r.authorization_code = Some("AUTH1".into());
        r.amount = Some(10.0);
        r.warning = "Результат операции получен после тайм-аута ответа кассе".into();
        r
    }

    async fn get_rezult(mgr: &Arc<DeviceManager>, id: &str) -> Result<CommandResponse> {
        let env = mgr
            .execute_command(request(
                serde_json::json!({"Command":"GetRezult","IdCommand":id}),
            )?)
            .await;
        env.rezult
            .map(|b| *b)
            .ok_or_else(|| OpenKkmError::Internal(format!("нет Rezult: {}", env.error)))
    }

    // П.2: Transport (соединение закрыто до отправки) — обычная ошибка, тайм-аут — неизвестный исход.
    #[tokio::test]
    async fn transport_error_is_not_indeterminate_but_timeout_is() -> Result<()> {
        let h = harness(7, DeviceKind::KktEmulator, None)?;
        push(
            &h.script,
            Err(OpenKkmError::Transport {
                endpoint: "tcp://127.0.0.1:1".into(),
                message: "соединение не установлено".into(),
            }),
        );
        let cmd = |id: &str| CommandRequest {
            command: "OpenShift".into(),
            id_command: Some(id.into()),
            ..Default::default()
        };
        let r = h.mgr.send_to_actor(7, cmd("t-1")).await;
        assert_eq!(r.status, ExecuteStatus::Error, "{r:?}");
        assert!(!r.indeterminate && !r.requires_reconciliation);

        push(
            &h.script,
            Err(OpenKkmError::Timeout {
                timeout_ms: 10,
                context: "нет ответа".into(),
            }),
        );
        let r = h.mgr.send_to_actor(7, cmd("t-2")).await;
        assert_eq!(r.status, ExecuteStatus::Run, "{r:?}");
        assert!(r.indeterminate);

        // Indeterminate от драйвера передаётся как есть.
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("кадр отправлен".into())),
        );
        let r = h.mgr.send_to_actor(7, cmd("t-3")).await;
        assert!(r.indeterminate && r.status == ExecuteStatus::Run);

        // Команда только чтения: тайм-аут — обычная ошибка (повтор безопасен).
        for _ in 0..2 {
            push(
                &h.script,
                Err(OpenKkmError::Timeout {
                    timeout_ms: 10,
                    context: "нет ответа".into(),
                }),
            );
        }
        let ro = CommandRequest {
            command: "GetDataKKT".into(),
            id_command: Some("t-4".into()),
            ..Default::default()
        };
        let r = h.mgr.send_to_actor(7, ro).await;
        assert_eq!(r.status, ExecuteStatus::Error);
        assert!(!r.indeterminate);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // П.3: GetRezult по операции с неизвестным исходом забирает поздний результат терминала.
    #[tokio::test]
    async fn get_rezult_picks_up_late_terminal_result() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"late-1"
            }))?)
            .await;
        assert!(
            first.indeterminate && first.status == ExecuteStatus::Run,
            "{first:?}"
        );

        // Позднего результата ещё нет — запись остаётся «исход неизвестен».
        let still = get_rezult(&h.mgr, "late-1").await?;
        assert!(still.indeterminate);

        // Чужой поздний результат не применяется к этой команде и не теряется.
        push_late(&h.late, approved("other-op", 7));
        let still = get_rezult(&h.mgr, "late-1").await?;
        assert!(still.indeterminate, "{still:?}");
        let other_key = LateResultKey {
            id_command: "other-op".into(),
            command: Some("PayByPaymentCard".into()),
        };
        let other = h.mgr.collect_late_result(&other_key, Some(7)).await;
        assert!(other.is_some_and(|r| r.id_command == "other-op"));

        push_late(&h.late, approved("late-1", 7));
        let done = get_rezult(&h.mgr, "late-1").await?;
        assert_eq!(done.status, ExecuteStatus::Ok, "{done:?}");
        assert!(!done.indeterminate);
        assert_eq!(done.rrn_code.as_deref(), Some("RRN-777"));
        assert!(done.warning.contains("после тайм-аута"));
        // Результат сохранён в журнале: повторный GetRezult возвращает его же.
        let again = get_rezult(&h.mgr, "late-1").await?;
        assert_eq!(again.status, ExecuteStatus::Ok);
        assert_eq!(
            h.mgr.store.get("late-1").map(|r| r.status),
            Some(ExecuteStatus::Ok)
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }

    fn sale(id: &str) -> Result<CommandRequest> {
        request(serde_json::json!({
            "Command":"RegisterCheck","NumDevice":1,"IdCommand":id,
            "PayByProcessing":true,"NumDeviceByProcessing":7,"TaxVariant":0,
            "ElectronicPayment":10.0,"PrintSlipAfterCheck":false,
            "CheckStrings":[{"Register":{"Name":"Товар","Quantity":2,"Price":5,"Tax":22}}]
        }))
    }

    // П.3: оплата в составе чека одобрена после тайм-аута — чек не пробит, остаётся «сверка».
    #[tokio::test]
    async fn late_approval_of_check_payment_keeps_reconciliation() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h.mgr.execute_command(sale("sale-1")?).await;
        assert!(first.indeterminate, "{first:?}");
        push_late(&h.late, approved(&acquiring_id_for("sale-1"), 7));
        let r = get_rezult(&h.mgr, "sale-1").await?;
        assert_eq!(r.command, "RegisterCheck");
        assert!(r.indeterminate && r.requires_reconciliation, "{r:?}");
        assert_eq!(r.rrn_code.as_deref(), Some("RRN-777"));
        assert!(r.warning.contains("после тайм-аута"), "{}", r.warning);
        assert!(r
            .rezult_processing
            .as_ref()
            .is_some_and(|p| p.rrn_code == "RRN-777" && p.status == ExecuteStatus::Ok));
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // П.3: явный поздний отказ банка — исход известен: не списано, чек не пробит.
    #[tokio::test]
    async fn late_decline_of_check_payment_resolves_outcome() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h.mgr.execute_command(sale("sale-2")?).await;
        assert!(first.indeterminate);
        let declined = CommandResponse::error(
            "PayByPaymentCard",
            acquiring_id_for("sale-2"),
            7,
            ExecuteStatus::Error,
            "Отказ банка",
        );
        push_late(&h.late, declined);
        let r = get_rezult(&h.mgr, "sale-2").await?;
        assert_eq!(r.status, ExecuteStatus::Error, "{r:?}");
        assert!(!r.indeterminate && !r.requires_reconciliation);
        assert!(r.error.contains("Отказ банка") && r.error.contains("чек не пробит"));
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // П.6: BUSY/RECONCILE терминала — ErrorKind и подсказка о сверке итогов, в т.ч. внутри чека.
    #[tokio::test]
    async fn terminal_busy_and_reconcile_codes_reach_client() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        push(
            &h.script,
            Err(OpenKkmError::AcquiringDevice {
                code: "BUSY".into(),
                message: "PIN-pad занят".into(),
            }),
        );
        let r = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":5.0,"IdCommand":"busy-1"
            }))?)
            .await;
        assert_eq!(r.status, ExecuteStatus::Error);
        assert_eq!(
            r.error_kind.as_deref(),
            Some(openkkm_core::api::ERROR_KIND_BUSY)
        );
        assert!(r.message.contains("сверку итогов"), "{}", r.message);

        push(
            &h.script,
            Err(OpenKkmError::AcquiringDevice {
                code: "RECONCILE".into(),
                message: "нужна сверка".into(),
            }),
        );
        let r = h.mgr.execute_command(sale("busy-2")?).await;
        assert_eq!(r.status, ExecuteStatus::Error, "{r:?}");
        assert!(!r.indeterminate);
        assert_eq!(
            r.error_kind.as_deref(),
            Some(openkkm_core::api::ERROR_KIND_RECONCILIATION_REQUIRED)
        );
        assert!(r.message.contains("сверку итогов"), "{}", r.message);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // П.7 и п.4: флаги «выполняется команда» и «эквайринг занят» на время операции.
    #[tokio::test]
    async fn active_command_and_acquiring_busy_flags_follow_execution() -> Result<()> {
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness(7, DeviceKind::SberbankPilot, Some(Arc::clone(&gate)))?;
        assert!(!h.mgr.has_active_command() && !h.mgr.acquiring_busy());
        let disc = openkkm_core::config::DiscoveryConfig {
            probe_unknown_serial: true,
            ..Default::default()
        };
        let idle = h.mgr.scan_options(&disc, true);
        assert!(!idle.acquiring_busy && idle.probe_unknown_serial && !idle.probe_unknown_lan);
        assert_eq!(idle.dll_probe_min_interval, Duration::ZERO);
        let background = h.mgr.scan_options(&disc, false);
        assert!(background.dll_probe_min_interval > Duration::ZERO);

        let mgr = Arc::clone(&h.mgr);
        let pay = request(serde_json::json!({
            "Command":"PayByPaymentCard","NumDevice":7,"Amount":5.0,"IdCommand":"hold-1"
        }))?;
        let task = tokio::spawn(async move { mgr.execute_command(pay).await });
        let mut seen = false;
        for _ in 0..100 {
            if h.mgr.has_active_command() && h.mgr.acquiring_busy() {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(seen, "флаги активной команды не выставлены");
        assert!(h.mgr.scan_options(&disc, false).acquiring_busy);

        gate.notify_one();
        let r = task
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        assert_eq!(r.status, ExecuteStatus::Ok);
        assert!(!h.mgr.has_active_command() && !h.mgr.acquiring_busy());

        // Команда только чтения занимает терминал, но не считается активной операцией.
        let mgr = Arc::clone(&h.mgr);
        let read = request(serde_json::json!({
            "Command":"TransactionDetails","NumDevice":7,"IdCommand":"hold-2"
        }))?;
        let task = tokio::spawn(async move { mgr.execute_command(read).await });
        let mut busy = false;
        for _ in 0..100 {
            if h.mgr.acquiring_busy() {
                busy = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(busy && !h.mgr.has_active_command());
        gate.notify_one();
        let _ = task.await;
        assert!(!h.mgr.acquiring_busy());
        h.mgr.shutdown_all().await;
        Ok(())
    }

    /// Ревью: проверка «можно ли обновляться» не учитывала команды только чтения у
    /// устройства — асинхронная проверка связи с терминалом (до 45 с), которой ждёт
    /// штатная остановка; обновление в этот момент оставляло сервер остановленным.
    #[tokio::test]
    async fn update_safety_counts_read_only_command_on_device() -> Result<()> {
        use crate::updater::UpdateSafety;
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness(7, DeviceKind::SberbankPilot, Some(Arc::clone(&gate)))?;
        assert!(!UpdateSafety::operation_active(h.mgr.as_ref()));
        let mgr = Arc::clone(&h.mgr);
        let test = request(serde_json::json!({
            "Command":"DeviceTest","NumDevice":7,"IdCommand":"test-1"
        }))?;
        let task = tokio::spawn(async move { mgr.execute_command(test).await });
        let mut active = false;
        for _ in 0..100 {
            if h.mgr.acquiring_busy() {
                active = UpdateSafety::operation_active(h.mgr.as_ref());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(active, "команда у устройства не мешает обновлению");
        gate.notify_one();
        let _ = task.await;
        assert!(!UpdateSafety::operation_active(h.mgr.as_ref()));
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // П.10: окна безопасности берутся из [server].
    #[tokio::test]
    async fn safety_windows_come_from_server_config() -> Result<()> {
        let mut cfg = AppConfig::default();
        cfg.server.allow_emulator = true;
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        cfg.server.auto_id_dedup_window_secs = 7;
        cfg.server.lifecycle_lock_timeout_ms = 250;
        let mgr = DeviceManager::new(cfg, None)?;
        assert_eq!(mgr.auto_id_dedup_window, Duration::from_secs(7));
        assert_eq!(mgr.lifecycle_lock_timeout, Duration::from_millis(250));
        let defaults = DeviceManager::new(
            {
                let mut c = AppConfig::default();
                c.server.data_dir.clear();
                c.telemetry.enabled = false;
                c
            },
            None,
        )?;
        assert_eq!(defaults.auto_id_dedup_window, Duration::from_secs(120));
        assert_eq!(defaults.lifecycle_lock_timeout, Duration::from_secs(2));
        mgr.shutdown_all().await;
        defaults.shutdown_all().await;
        Ok(())
    }

    // П.10: min_dedup_retention ограничивает вытеснение записей дедупликации.
    #[tokio::test]
    async fn min_dedup_retention_is_configurable() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-ret-{}", uuid::Uuid::new_v4()));
        let mut cfg = AppConfig::default();
        cfg.server.allow_emulator = true;
        cfg.server.data_dir = dir.to_string_lossy().into_owned();
        cfg.telemetry.enabled = false;
        cfg.server.max_command_history = 1;
        cfg.server.min_dedup_retention = 2;
        let mgr = DeviceManager::new(cfg, None)?;
        for id in ["r-1", "r-2", "r-3"] {
            mgr.store.try_begin(id, "OpenShift", 1).await?;
            mgr.store
                .update(id, CommandResponse::ok("OpenShift", id, 1))
                .await?;
        }
        assert_eq!(mgr.store.len(), 2);
        assert!(mgr.store.get("r-1").is_none() && mgr.store.get("r-3").is_some());
        mgr.shutdown_all().await;
        drop(mgr);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    fn window_1s(cfg: &mut AppConfig) {
        cfg.server.auto_id_dedup_window_secs = 1;
    }

    fn pay_without_id(extra: serde_json::Value) -> Result<CommandRequest> {
        let mut v = serde_json::json!({"Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0});
        if let (Some(obj), Some(more)) = (v.as_object_mut(), extra.as_object()) {
            obj.extend(more.clone());
        }
        request(v)
    }

    // Ревью п.2: операция без IdCommand дольше окна дедупликации по-прежнему защищает от повтора.
    #[tokio::test]
    async fn auto_id_dedup_keeps_running_operation_beyond_window() -> Result<()> {
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness_with(
            7,
            DeviceKind::SberbankPilot,
            Some(Arc::clone(&gate)),
            window_1s,
            |_| {},
        )?;
        let first = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({"WaitTimeout":0}))?)
            .await;
        assert_eq!(first.status, ExecuteStatus::Run, "{first:?}");
        tokio::time::sleep(Duration::from_millis(1300)).await;
        let repeat = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({"WaitTimeout":0}))?)
            .await;
        assert_eq!(repeat.id_command, first.id_command, "{repeat:?}");
        assert!(
            repeat.warning.contains("новая операция не запущена"),
            "{}",
            repeat.warning
        );
        gate.notify_one();
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью п.2: «исход неизвестен» без IdCommand держит защиту от повтора и после окна,
    // а завершённая операция по истечении окна защиту снимает.
    #[tokio::test]
    async fn auto_id_dedup_keeps_indeterminate_and_releases_completed() -> Result<()> {
        let h = harness_with(7, DeviceKind::SberbankPilot, None, window_1s, |_| {})?;
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert!(first.indeterminate, "{first:?}");
        tokio::time::sleep(Duration::from_millis(1300)).await;
        let repeat = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(repeat.id_command, first.id_command, "{repeat:?}");
        assert!(repeat.warning.contains("новая операция не запущена"));
        assert_eq!(h.seen.lock().map(|s| s.len()).unwrap_or_default(), 1);

        // Завершённая операция другой суммы: после окна повтор выполняется как новая продажа.
        let other = || pay_without_id(serde_json::json!({"Amount":20.0}));
        let done = h.mgr.execute_command(other()?).await;
        assert_eq!(done.status, ExecuteStatus::Ok, "{done:?}");
        tokio::time::sleep(Duration::from_millis(1300)).await;
        let again = h.mgr.execute_command(other()?).await;
        assert_eq!(again.status, ExecuteStatus::Ok, "{again:?}");
        assert_ne!(again.id_command, done.id_command);
        assert!(again.warning.is_empty(), "{}", again.warning);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью: отпечаток включал номер слота, разрешённый из NumDevice=0. После переноса
    // терминала в другой слот идентичный повтор получал другой отпечаток и выполнялся
    // второй раз (без IdCommand) или получал конфликт вместо результата (с IdCommand).
    #[tokio::test]
    async fn repeat_after_slot_move_is_recognized() -> Result<()> {
        let h = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            |cfg| cfg.devices.clear(),
            |_| {},
        )?;
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let auto = || request(serde_json::json!({"Command":"PayByPaymentCard","Amount":10.0}));
        let with_id = || {
            request(serde_json::json!({
                "Command":"PayByPaymentCard","Amount":30.0,"IdCommand":"mv-1"
            }))
        };
        let first = h.mgr.execute_command(auto()?).await;
        assert!(first.indeterminate, "{first:?}");
        assert_eq!(first.num_device, 7);
        let paid = h.mgr.execute_command(with_id()?).await;
        assert_eq!(paid.status, ExecuteStatus::Ok, "{paid:?}");

        // Терминал перенесён из слота 7 в слот 8.
        assert!(h.mgr.stop_slot(7).await?);
        let seen8: Arc<Mutex<Vec<CommandRequest>>> = Arc::default();
        let cfg8 = mock_cfg(8, DeviceKind::SberbankPilot);
        h.mgr.spawn_actor_with_driver(
            cfg8.clone(),
            Box::new(MockDriver {
                cfg: cfg8,
                script: Arc::default(),
                late: Arc::default(),
                gate: None,
                seen: Arc::clone(&seen8),
                validator: Arc::default(),
                busy: Arc::default(),
            }),
        )?;

        let repeat = h.mgr.execute_command(auto()?).await;
        assert_eq!(repeat.id_command, first.id_command, "{repeat:?}");
        assert!(
            repeat.warning.contains("новая операция не запущена"),
            "{}",
            repeat.warning
        );
        let replay = h.mgr.execute_command(with_id()?).await;
        assert_eq!(replay.status, ExecuteStatus::Ok, "{replay:?}");
        assert_eq!(replay.id_command, "mv-1");
        assert_eq!(
            seen8.lock().map(|s| s.len()).unwrap_or_default(),
            0,
            "повтор выполнен на терминале второй раз"
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью: IdCommand, сгенерированный Native Messaging хостом (заголовок
    // X-OpenKKM-Auto-Id), — автоматический: повтор с другим сгенерированным IdCommand
    // распознаётся по отпечатку тела и не выполняется второй раз.
    #[tokio::test]
    async fn addin_generated_id_gets_body_dedup() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let pay = |id: &str| pay_without_id(serde_json::json!({ "IdCommand": id }));
        let first = h.mgr.execute_command_with(pay("addin-1")?, true).await;
        assert!(first.indeterminate, "{first:?}");
        assert_eq!(first.id_command, "addin-1");
        let repeat = h.mgr.execute_command_with(pay("addin-2")?, true).await;
        assert_eq!(repeat.id_command, "addin-1", "{repeat:?}");
        assert_eq!(h.seen.lock().map(|s| s.len()).unwrap_or_default(), 1);
        // IdCommand учётной системы (без заголовка) — по-прежнему отдельная операция.
        let client = h.mgr.execute_command(pay("client-1")?).await;
        assert_eq!(client.id_command, "client-1", "{client:?}");
        assert_eq!(h.seen.lock().map(|s| s.len()).unwrap_or_default(), 2);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью п.3: самостоятельная оплата с IdCommand `X-acq` не смешивается с оплатой
    // в составе чека `X`, поздний результат одной не применяется к другой.
    #[tokio::test]
    async fn late_results_do_not_cross_between_check_and_standalone_payment() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        for _ in 0..2 {
            push(
                &h.script,
                Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
            );
        }
        let check = h.mgr.execute_command(sale("sale-3")?).await;
        assert!(check.indeterminate, "{check:?}");
        let standalone = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"sale-3-acq"
            }))?)
            .await;
        assert!(standalone.indeterminate, "{standalone:?}");

        // Поздний отказ самостоятельной операции не снимает неопределённость с чека.
        let declined = CommandResponse::error(
            "PayByPaymentCard",
            "sale-3-acq",
            7,
            ExecuteStatus::Error,
            "Отказ банка",
        );
        push_late(&h.late, declined);
        let r = get_rezult(&h.mgr, "sale-3").await?;
        assert!(r.indeterminate && r.command == "RegisterCheck", "{r:?}");
        let s = get_rezult(&h.mgr, "sale-3-acq").await?;
        assert_eq!(s.status, ExecuteStatus::Error, "{s:?}");
        assert!(!s.indeterminate);

        // Поздний результат оплаты в составе чека не попадает в чужую самостоятельную команду.
        push_late(&h.late, approved(&acquiring_id_for("sale-3"), 7));
        let r = get_rezult(&h.mgr, "sale-3").await?;
        assert!(r.requires_reconciliation, "{r:?}");
        assert_eq!(r.rrn_code.as_deref(), Some("RRN-777"));
        h.mgr.shutdown_all().await;
        Ok(())
    }

    fn close_with_settlement(id: &str) -> Result<CommandRequest> {
        request(serde_json::json!({
            "Command":"CloseShiftWithSettlement","NumDevice":1,
            "NumDeviceByProcessing":7,"IdCommand":id
        }))
    }

    // Ревью: смена закрыта, а сверка итогов не ответила — исход всей команды неизвестен
    // (Status=1, «требуется сверка»), а не Status=0. Поздний результат сверки (внутренний
    // идентификатор `X␟settlement`) привязывается к родительской команде — и через
    // GetRezult, и при сборе актором.
    #[tokio::test]
    async fn close_shift_with_unknown_settlement_is_indeterminate_and_late_result_binds(
    ) -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        for _ in 0..2 {
            push(
                &h.script,
                Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
            );
        }
        let open = |id: &str| {
            request(serde_json::json!({"Command":"OpenShift","NumDevice":1,"IdCommand":id}))
        };
        let opened = h.mgr.execute_command(open("eod-open-1")?).await;
        assert_eq!(opened.status, ExecuteStatus::Ok, "{opened:?}");
        let r = h.mgr.execute_command(close_with_settlement("eod-1")?).await;
        assert_eq!(r.status, ExecuteStatus::Run, "{r:?}");
        assert!(r.indeterminate && r.requires_reconciliation, "{r:?}");
        assert!(
            r.error.starts_with(SHIFT_CLOSED_SETTLEMENT_UNKNOWN),
            "{}",
            r.error
        );
        assert_eq!(r.command, "CloseShiftWithSettlement");

        let mut done = CommandResponse::ok("Settlement", sub_command_id("eod-1", "settlement"), 7);
        done.slip = Some("СВЕРКА ИТОГОВ".into());
        push_late(&h.late, done);
        let r = get_rezult(&h.mgr, "eod-1").await?;
        assert_eq!(r.status, ExecuteStatus::Ok, "{r:?}");
        assert!(!r.indeterminate && !r.requires_reconciliation, "{r:?}");
        assert_eq!(r.slip.as_deref(), Some("СВЕРКА ИТОГОВ"));

        // Сбор позднего результата актором: запись обновляется без GetRezult.
        let opened = h.mgr.execute_command(open("eod-open-2")?).await;
        assert_eq!(opened.status, ExecuteStatus::Ok, "{opened:?}");
        let r = h.mgr.execute_command(close_with_settlement("eod-2")?).await;
        assert!(r.indeterminate, "{r:?}");
        let failed = CommandResponse::error(
            "Settlement",
            sub_command_id("eod-2", "settlement"),
            7,
            ExecuteStatus::Error,
            "нет связи с банком",
        );
        assert!(persist_late_result(&h.mgr.store, &h.mgr.audit, 7, &failed).await);
        let rec = h.mgr.store.get("eod-2").map(|r| r.response);
        assert!(
            rec.as_ref().is_some_and(|r| r.status == ExecuteStatus::Ok
                && !r.indeterminate
                && r.warning.contains("нет связи с банком")),
            "{rec:?}"
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью п.3: поздний результат другой команды с тем же IdCommand не применяется.
    #[tokio::test]
    async fn late_result_of_other_command_is_not_applied() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"cmd-1"
            }))?)
            .await;
        assert!(first.indeterminate);
        let mut foreign = approved("cmd-1", 7);
        foreign.command = "CancelPaymentByPaymentCard".into();
        push_late(&h.late, foreign);
        let r = get_rezult(&h.mgr, "cmd-1").await?;
        assert!(r.indeterminate, "{r:?}");
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью п.3: служебный разделитель (управляющий символ) недопустим в клиентском IdCommand.
    #[tokio::test]
    async fn control_characters_in_id_command_are_rejected() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        let r = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,
                "IdCommand": acquiring_id_for("x")
            }))?)
            .await;
        assert_eq!(r.status, ExecuteStatus::Error, "{r:?}");
        assert!(r.error.contains("управляющие символы"), "{}", r.error);
        assert!(h.seen.lock().map(|s| s.is_empty()).unwrap_or_default());
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью п.4: без Timeout в запросе эквайринговый драйвер получает None и берёт тайм-аут
    // из настроек устройства (а не подставленные сервером 60 с) — и сам, и в составе чека.
    #[tokio::test]
    async fn acquiring_without_timeout_uses_device_settings() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        let r = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"to-1"
            }))?)
            .await;
        assert_eq!(r.status, ExecuteStatus::Ok, "{r:?}");
        let _ = h.mgr.execute_command(sale("to-2")?).await;
        let explicit = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"to-3",
                "Timeout": 25
            }))?)
            .await;
        assert_eq!(explicit.status, ExecuteStatus::Ok);
        let seen = h.seen.lock().map(|s| s.clone()).unwrap_or_default();
        let by_id = |id: &str| seen.iter().find(|r| r.id_command.as_deref() == Some(id));
        assert_eq!(by_id("to-1").map(|r| r.timeout), Some(None));
        assert_eq!(
            by_id(&acquiring_id_for("to-2")).map(|r| r.timeout),
            Some(None),
            "{seen:?}"
        );
        assert_eq!(by_id("to-3").map(|r| r.timeout), Some(Some(25)));
        let pay = CommandRequest {
            command: "PayByPaymentCard".into(),
            ..Default::default()
        };
        assert_eq!(h.mgr.acquiring_timeout_secs(7, &pay), Some(180));
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью п.8: Timeout/WaitTimeout = u64::MAX ограничиваются до MAX_COMMAND_TIMEOUT_SECS.
    #[tokio::test]
    async fn huge_timeout_is_clamped() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        let r = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"huge-1",
                "Timeout": 18446744073709551615u64, "WaitTimeout": 18446744073709551615u64
            }))?)
            .await;
        assert_eq!(r.status, ExecuteStatus::Ok, "{r:?}");
        let seen = h.seen.lock().map(|s| s.clone()).unwrap_or_default();
        assert_eq!(
            seen.first().and_then(|r| r.timeout),
            Some(MAX_COMMAND_TIMEOUT_SECS)
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }

    fn dedup_completed(cfg: &mut AppConfig) {
        cfg.server.dedup_completed_without_id = true;
    }

    fn seen_count(h: &Harness) -> usize {
        h.seen.lock().map(|s| s.len()).unwrap_or_default()
    }

    // Повторное ревью п.1: по умолчанию завершённая идентичная оплата без IdCommand
    // выполняется снова (с предупреждением о возможном дубле).
    #[tokio::test]
    async fn completed_repeat_without_id_runs_again_by_default() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        let first = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(first.status, ExecuteStatus::Ok, "{first:?}");
        let again = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(again.status, ExecuteStatus::Ok, "{again:?}");
        assert_ne!(again.id_command, first.id_command);
        assert!(
            again.warning.contains("возможен дубль"),
            "{}",
            again.warning
        );
        assert_eq!(seen_count(&h), 2);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Повторное ревью п.1: при `dedup_completed_without_id = true` повтор завершённой оплаты
    // в окне возвращает сохранённый результат, терминал второй раз не вызывается.
    #[tokio::test]
    async fn completed_repeat_without_id_returns_saved_result_when_enabled() -> Result<()> {
        let h = harness_with(7, DeviceKind::SberbankPilot, None, dedup_completed, |_| {})?;
        let mut paid = CommandResponse::ok("PayByPaymentCard", "", 7);
        paid.rrn_code = Some("RRN-1".into());
        push(&h.script, Ok(paid));
        let first = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(first.status, ExecuteStatus::Ok, "{first:?}");
        let again = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({"Timeout":30}))?)
            .await;
        assert_eq!(again.status, ExecuteStatus::Ok, "{again:?}");
        assert_eq!(again.id_command, first.id_command);
        assert_eq!(again.rrn_code.as_deref(), Some("RRN-1"));
        assert!(
            again
                .warning
                .contains("Повтор распознан, операция не выполнялась повторно"),
            "{}",
            again.warning
        );
        assert!(again.warning.contains("передайте IdCommand"));
        assert_eq!(seen_count(&h), 1);
        // Операция на другую сумму — новая, выполняется.
        let other = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({"Amount":20.0}))?)
            .await;
        assert_ne!(other.id_command, first.id_command);
        assert_eq!(seen_count(&h), 2);
        // Отказ не запоминается как результат: повтор после отказа выполняется снова.
        push(
            &h.script,
            Ok(CommandResponse::error(
                "PayByPaymentCard",
                "",
                7,
                ExecuteStatus::Error,
                "Отказ банка",
            )),
        );
        let declined = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({"Amount":30.0}))?)
            .await;
        assert_eq!(declined.status, ExecuteStatus::Error, "{declined:?}");
        let retry = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({"Amount":30.0}))?)
            .await;
        assert_ne!(retry.id_command, declined.id_command);
        assert_eq!(seen_count(&h), 4);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    fn temp_data_dir(dir: &std::path::Path) -> impl FnOnce(&mut AppConfig) + '_ {
        move |cfg| cfg.server.data_dir = dir.to_string_lossy().into_owned()
    }

    // Повторное ревью п.2: связь «отпечаток → автоматический IdCommand» восстанавливается
    // из журнала: повтор операции с неизвестным исходом после перезапуска не запускает новую.
    #[tokio::test]
    async fn auto_id_dedup_survives_restart_for_indeterminate() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-autoid-{}", uuid::Uuid::new_v4()));
        let h = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            temp_data_dir(&dir),
            |_| {},
        )?;
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert!(first.indeterminate, "{first:?}");
        h.mgr.shutdown_all().await;
        drop(h);

        let restarted = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            temp_data_dir(&dir),
            |_| {},
        )?;
        let repeat = restarted
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(repeat.id_command, first.id_command, "{repeat:?}");
        assert!(
            repeat.warning.contains("новая операция не запущена"),
            "{}",
            repeat.warning
        );
        assert_eq!(seen_count(&restarted), 0);
        restarted.mgr.shutdown_all().await;
        drop(restarted);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    // Повторное ревью п.1+2: при `dedup_completed_without_id = true` завершённая в окне
    // операция восстанавливается после перезапуска и не выполняется повторно.
    #[tokio::test]
    async fn completed_auto_id_survives_restart_when_enabled() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-autoid-{}", uuid::Uuid::new_v4()));
        let tune = |dir: &std::path::Path| {
            let dir = dir.to_string_lossy().into_owned();
            move |cfg: &mut AppConfig| {
                cfg.server.data_dir = dir;
                cfg.server.dedup_completed_without_id = true;
            }
        };
        let h = harness_with(7, DeviceKind::SberbankPilot, None, tune(&dir), |_| {})?;
        let first = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(first.status, ExecuteStatus::Ok, "{first:?}");
        h.mgr.shutdown_all().await;
        drop(h);

        let restarted = harness_with(7, DeviceKind::SberbankPilot, None, tune(&dir), |_| {})?;
        let repeat = restarted
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(repeat.id_command, first.id_command, "{repeat:?}");
        assert!(repeat.warning.contains("операция не выполнялась повторно"));
        assert_eq!(seen_count(&restarted), 0);
        restarted.mgr.shutdown_all().await;
        drop(restarted);

        // Без настройки завершённая операция после перезапуска выполняется как новая.
        let plain = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            temp_data_dir(&dir),
            |_| {},
        )?;
        let fresh = plain
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_ne!(fresh.id_command, first.id_command);
        assert_eq!(seen_count(&plain), 1);
        plain.mgr.shutdown_all().await;
        drop(plain);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    // Ревью п.4: при `dedup_completed_without_id = false` повтор завершённой операции без
    // IdCommand после перезапуска (в окне) по-прежнему выполняется, но с предупреждением
    // о возможном дубле — как и без перезапуска.
    #[tokio::test]
    async fn completed_repeat_after_restart_keeps_duplicate_warning() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-autoid-{}", uuid::Uuid::new_v4()));
        let h = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            temp_data_dir(&dir),
            |_| {},
        )?;
        let first = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(first.status, ExecuteStatus::Ok, "{first:?}");
        h.mgr.shutdown_all().await;
        drop(h);

        let restarted = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            temp_data_dir(&dir),
            |_| {},
        )?;
        let repeat = restarted
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(repeat.status, ExecuteStatus::Ok, "{repeat:?}");
        assert_ne!(repeat.id_command, first.id_command);
        assert_eq!(seen_count(&restarted), 1, "повтор выполняется");
        assert!(
            repeat.warning.contains("возможен дубль") && repeat.warning.contains(&first.id_command),
            "{}",
            repeat.warning
        );
        restarted.mgr.shutdown_all().await;
        drop(restarted);

        // За пределами окна предупреждения нет.
        let late = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            |cfg: &mut AppConfig| {
                cfg.server.data_dir = dir.to_string_lossy().into_owned();
                cfg.server.auto_id_dedup_window_secs = 0;
            },
            |_| {},
        )?;
        let fresh = late
            .mgr
            .execute_command(pay_without_id(serde_json::json!({"Amount":10.0}))?)
            .await;
        assert_eq!(fresh.status, ExecuteStatus::Ok, "{fresh:?}");
        assert!(
            !fresh.warning.contains("возможен дубль"),
            "{}",
            fresh.warning
        );
        late.mgr.shutdown_all().await;
        drop(late);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    fn reject_industry_props(req: &CommandRequest) -> Result<()> {
        let with_props = req.check_strings.iter().flatten().any(|line| {
            line.register
                .as_ref()
                .and_then(|r| r.good_code_data.as_ref())
                .is_some_and(|gc| gc.industry_props.is_some())
        });
        if with_props {
            return Err(OpenKkmError::InvalidRequest(
                "Реквизит 1265 не помещается в TLV ККТ".into(),
            ));
        }
        Ok(())
    }

    fn kkt_not_identified(_: &CommandRequest) -> Result<()> {
        Err(OpenKkmError::DeviceInactive(
            "АТОЛ: не удалось определить ККТ (заводской номер не получен)".into(),
        ))
    }

    // Ревью: проверка готовности ККТ (определение ККТ, сверка) выполняется драйвером до
    // оплаты по карте (`prepare_check`): при отказе терминал не вызывается, деньги не
    // списываются.
    #[tokio::test]
    async fn kkt_readiness_is_checked_before_card_payment() -> Result<()> {
        let h = harness_with(
            1,
            DeviceKind::KktEmulator,
            None,
            |cfg| cfg.devices.clear(),
            |_| {},
        )?;
        let acquiring: Arc<Mutex<Vec<CommandRequest>>> = Arc::default();
        let cfg7 = mock_cfg(7, DeviceKind::SberbankPilot);
        h.mgr.spawn_actor_with_driver(
            cfg7.clone(),
            Box::new(MockDriver {
                cfg: cfg7,
                script: Arc::default(),
                late: Arc::default(),
                gate: None,
                seen: Arc::clone(&acquiring),
                validator: Arc::default(),
                busy: Arc::default(),
            }),
        )?;
        if let Ok(mut v) = h.validator.lock() {
            *v = Some(kkt_not_identified);
        }
        let resp = h.mgr.execute_command(sale("prep-1")?).await;
        assert_eq!(resp.status, ExecuteStatus::Error, "{resp:?}");
        assert!(
            resp.error.contains("не удалось определить ККТ"),
            "{}",
            resp.error
        );
        assert!(!resp.indeterminate);
        assert_eq!(
            acquiring.lock().map(|s| s.len()).unwrap_or(usize::MAX),
            0,
            "оплата по карте не запускалась"
        );
        assert_eq!(seen_count(&h), 0, "чек не отправлялся");
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Оплата одобрена, проверка готовности ККТ пройдена, но ККТ не пробила чек — Indeterminate
    // с данными оплаты, а не «ошибка» (раньше сценарий воспроизводился АТОЛ без связи, теперь
    // такая ККТ отклоняется до оплаты).
    #[tokio::test]
    async fn fiscal_failure_after_approval_requires_reconciliation() -> Result<()> {
        let h = harness_with(
            1,
            DeviceKind::KktEmulator,
            None,
            |cfg| cfg.devices.clear(),
            |_| {},
        )?;
        let acquiring: Script = Arc::default();
        let acquiring_seen: Arc<Mutex<Vec<CommandRequest>>> = Arc::default();
        let cfg7 = mock_cfg(7, DeviceKind::SberbankPilot);
        h.mgr.spawn_actor_with_driver(
            cfg7.clone(),
            Box::new(MockDriver {
                cfg: cfg7,
                script: Arc::clone(&acquiring),
                late: Arc::default(),
                gate: None,
                seen: Arc::clone(&acquiring_seen),
                validator: Arc::default(),
                busy: Arc::default(),
            }),
        )?;
        push(
            &acquiring,
            Ok(approved(&acquiring_id_for("paid-no-check"), 7)),
        );
        push(
            &h.script,
            Err(OpenKkmError::DeviceInactive("ККТ не отвечает".into())),
        );
        let resp = h.mgr.execute_command(sale("paid-no-check")?).await;
        assert_eq!(
            acquiring_seen.lock().map(|s| s.len()).unwrap_or_default(),
            1
        );
        assert_eq!(resp.status, ExecuteStatus::Run, "{resp:?}");
        assert!(resp.indeterminate && resp.requires_reconciliation);
        assert!(resp.rezult_processing.is_some());
        assert_eq!(resp.rrn_code.as_deref(), Some("RRN-777"));
        h.mgr.shutdown_all().await;
        Ok(())
    }

    /// Проверка чека драйвером АТОЛ прямого протокола (сборка задания и лимит кадра).
    fn atol_frame_check(req: &CommandRequest) -> Result<()> {
        let drv = openkkm_driver_atol::Atol5Driver::new(
            mock_cfg(1, DeviceKind::Atol5),
            Box::new(openkkm_transport::mock::MockTransport::new("frame-probe")),
        );
        drv.validate_check(req)
    }

    /// Размер JSON-задания АТОЛ из сообщения об отказе по лимиту кадра.
    fn atol_task_len(req: &CommandRequest) -> Option<usize> {
        let msg = atol_frame_check(req).err()?.to_string();
        let start = msg.find("задание (")? + "задание (".len();
        msg[start..].split(' ').next()?.parse().ok()
    }

    // Ревью: лимит кадра проверялся до оплаты без детализации оплаты (теги 1234–1238), которая
    // добавляется после одобрения: чек у границы лимита проходил проверку, деньги списывались,
    // затем задание не помещалось в кадр. Теперь проверка до оплаты учитывает заглушку
    // детализации максимального размера — такой чек отклоняется до оплаты.
    #[tokio::test]
    async fn receipt_at_frame_limit_is_rejected_before_card_payment() -> Result<()> {
        let pad = 20_000;
        let with_text = |n: usize| -> Result<CommandRequest> {
            let mut req = sale("frame-limit")?;
            if let Some(lines) = req.check_strings.as_mut() {
                lines.insert(
                    0,
                    CheckString {
                        print_text: Some(PrintString {
                            text: "x".repeat(n),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
            }
            Ok(req)
        };
        // Запрос, каким его проверял драйвер до оплаты прежде (без детализации оплаты).
        let probe_without_details = |mut req: CommandRequest| {
            req.pay_by_processing = None;
            req
        };
        let base = atol_task_len(&probe_without_details(with_text(pad)?))
            .map(|len| len - pad)
            .ok_or_else(|| OpenKkmError::Internal("нет размера задания".into()))?;
        // Чек ровно по лимиту кадра без детализации оплаты.
        let fit = openkkm_driver_atol::protocol::MAX_TASK_LEN - base;
        assert!(atol_frame_check(&probe_without_details(with_text(fit)?)).is_ok());
        // После одобрения детализация оплаты не поместилась бы в кадр.
        let mut paid = probe_without_details(with_text(fit)?);
        paid.non_cash_payments = Some(vec![approved_non_cash_detail(
            &processing_from_response("PayByPaymentCard", &approved("x", 7)),
            false,
        )]);
        assert!(atol_frame_check(&paid).is_err());

        let h = harness_with(
            1,
            DeviceKind::KktEmulator,
            None,
            |cfg| cfg.devices.clear(),
            |_| {},
        )?;
        let acquiring: Arc<Mutex<Vec<CommandRequest>>> = Arc::default();
        let cfg7 = mock_cfg(7, DeviceKind::SberbankPilot);
        h.mgr.spawn_actor_with_driver(
            cfg7.clone(),
            Box::new(MockDriver {
                cfg: cfg7,
                script: Arc::default(),
                late: Arc::default(),
                gate: None,
                seen: Arc::clone(&acquiring),
                validator: Arc::default(),
                busy: Arc::default(),
            }),
        )?;
        if let Ok(mut v) = h.validator.lock() {
            *v = Some(atol_frame_check);
        }
        let resp = h.mgr.execute_command(with_text(fit)?).await;
        assert_eq!(resp.status, ExecuteStatus::Error, "{resp:?}");
        assert!(resp.error.contains("лимит кадра"), "{}", resp.error);
        assert!(!resp.indeterminate);
        assert_eq!(
            acquiring.lock().map(|s| s.len()).unwrap_or(usize::MAX),
            0,
            "оплата по карте не запускалась"
        );
        assert_eq!(seen_count(&h), 0, "чек не отправлялся");
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Детализация оплаты после одобрения не длиннее заглушки, с которой чек проверялся до
    // оплаты, даже при чрезмерно длинных реквизитах от терминала.
    #[test]
    fn approved_payment_details_fit_reserved_placeholder() -> Result<()> {
        let size = |d: &NonCashPaymentDetail| {
            serde_json::to_vec(&serde_json::json!({
                "sum": d.sum, "method": d.method, "id": d.id, "additionalInfo": d.additional_info
            }))
            .map(|v| v.len())
            .map_err(|e| OpenKkmError::Internal(e.to_string()))
        };
        let reserved = size(&reserved_non_cash_detail(12345.67, true))?;
        let huge = ProcessingResult {
            amount: 12345.67,
            rrn_code: format!("{}\"\\\u{1}", "Ж".repeat(200)),
            authorization_code: "A".repeat(500),
            terminal_id: "Т\"".repeat(100),
            ..Default::default()
        };
        let actual = approved_non_cash_detail(&huge, true);
        assert!(size(&actual)? <= reserved, "{actual:?}");
        let normal = approved_non_cash_detail(
            &processing_from_response("PayByPaymentCard", &approved("x", 7)),
            false,
        );
        assert_eq!(normal.id.as_deref(), Some("RRN-777"));
        assert_eq!(normal.additional_info.as_deref(), Some("AUTH=AUTH1"));
        Ok(())
    }

    /// Проверка ККТ, как у ФН: тег 1234 полон (сумма 1082 = 1081) и в каждой 1235 есть 1237.
    fn strict_tag_1234_check(req: &CommandRequest) -> Result<()> {
        let Some(list) = req.non_cash_payments.as_deref() else {
            return Ok(());
        };
        let total = kopecks(req.electronic_payment.unwrap_or_default())?;
        match openkkm_core::digital_ruble::composition_problem(list, total) {
            Some(p) => Err(OpenKkmError::InvalidRequest(p)),
            None => Ok(()),
        }
    }

    /// ККТ-заглушка №1 со строгой проверкой тега 1234 и терминал-заглушка №7 с ответом
    /// `terminal` (по умолчанию — одобрение без RRN).
    fn kkt_with_terminal(
        terminal: Option<CommandResponse>,
    ) -> Result<(Harness, Arc<Mutex<Vec<CommandRequest>>>)> {
        let h = harness_with(
            1,
            DeviceKind::KktEmulator,
            None,
            |cfg| cfg.devices.clear(),
            |_| {},
        )?;
        let acquiring: Arc<Mutex<Vec<CommandRequest>>> = Arc::default();
        let script: Script = Arc::default();
        if let Some(r) = terminal {
            push(&script, Ok(r));
        }
        let cfg7 = mock_cfg(7, DeviceKind::SberbankPilot);
        h.mgr.spawn_actor_with_driver(
            cfg7.clone(),
            Box::new(MockDriver {
                cfg: cfg7,
                script,
                late: Arc::default(),
                gate: None,
                seen: Arc::clone(&acquiring),
                validator: Arc::default(),
                busy: Arc::default(),
            }),
        )?;
        if let Ok(mut v) = h.validator.lock() {
            *v = Some(strict_tag_1234_check);
        }
        Ok((h, acquiring))
    }

    /// Чек 300 ₽: карта 100 через терминал №7 и цифровой рубль 200 (+ `extra`).
    fn mixed_digital_ruble_check(id: &str, extra: serde_json::Value) -> Result<CommandRequest> {
        let mut v = serde_json::json!({
            "Command":"RegisterCheck","NumDevice":1,"IdCommand":id,
            "PayByProcessing":true,"NumDeviceByProcessing":7,"TaxVariant":0,
            "ElectronicPayment":100.0,"DigitalRuble":200.0,"PrintSlipAfterCheck":false,
            "CheckStrings":[{"Register":{"Name":"Товар","Quantity":1,"Price":300,"Tax":22}}]
        });
        if let (Some(obj), Some(add)) = (v.as_object_mut(), extra.as_object()) {
            obj.extend(add.clone());
        }
        request(v)
    }

    fn card_approval(rrn: Option<&str>) -> CommandResponse {
        let mut r = CommandResponse::ok("PayByPaymentCard", "x", 7);
        r.rrn_code = rrn.map(str::to_string);
        r.authorization_code = Some("AUTH1".into());
        r.amount = Some(100.0);
        r
    }

    #[tokio::test]
    async fn sbp_fiscal_once_after_confirmation() -> Result<()> {
        let h = harness_with(
            1,
            DeviceKind::KktEmulator,
            None,
            |c| {
                c.devices.clear();
                c.sbp.enabled = true;
                c.sbp.poll_interval_ms = 500
            },
            |_| {},
        )?;
        let mut req = sale("sbp-bad")?;
        req.command = "PayBySbp".into();
        req.pay_by_processing = None;
        req.electronic_payment = None;
        req.amount = Some(9.0);
        req.timeout = Some(3);
        let mut events = h.mgr.subscribe_events();
        assert_eq!(
            h.mgr.execute_command(req.clone()).await.status,
            ExecuteStatus::Error
        );
        assert!(events.try_recv().is_err());
        for cancel in [true, false] {
            req.id_command = Some(format!("sbp-{cancel}"));
            req.amount = Some(10.);
            let pay = h.mgr.execute_command(req.clone());
            let action = async {
                let event = tokio::time::timeout(Duration::from_secs(2), events.recv()).await;
                let Ok(Ok(LiveServerEvent::SbpQrCreated { qr_id, .. })) = event else {
                    return false;
                };
                h.mgr.emulate_sbp(&qr_id, cancel).await.is_ok()
            };
            let (out, done) = tokio::join!(pay, action);
            assert!(done, "{out:?}");
            assert!(events.try_recv().is_ok());
            assert!(h.mgr.active_sbp().await.is_null());
            if cancel {
                assert_eq!(out.status, ExecuteStatus::Error);
                assert!(sent_check(&h).is_none());
                continue;
            }
            assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
            let check =
                sent_check(&h).ok_or_else(|| OpenKkmError::InvalidRequest("Нет чека".into()))?;
            assert_eq!(methods(&check), vec![(2, 10.)]);
            assert_eq!(check.electronic_payment, Some(10.));
            assert!(out.sbp_trx_id.is_some());
            assert_eq!(
                check
                    .non_cash_payments
                    .and_then(|rows| rows.into_iter().next()?.id),
                out.sbp_trx_id
            );
            let replay = h.mgr.execute_command(req.clone()).await;
            assert_eq!(replay.sbp_qr_id, out.sbp_qr_id);
            assert_eq!(h.seen.lock().ok().map(|rows| rows.len()), Some(1));
        }
        Ok(())
    }
    fn sent_check(h: &Harness) -> Option<CommandRequest> {
        h.seen
            .lock()
            .ok()?
            .iter()
            .rev()
            .find(|r| r.command == "RegisterCheck")
            .cloned()
    }

    fn methods(req: &CommandRequest) -> Vec<(u8, f64)> {
        req.non_cash_payments
            .iter()
            .flatten()
            .map(|d| (d.method, d.sum))
            .collect()
    }

    // Ревью п.4: клиент передал в NonCashPayments только запись цифрового рубля, карта
    // проведена через терминал — запись карты добавляется, тег 1234 = тегу 1081 = 300.
    #[tokio::test]
    async fn terminal_card_record_is_added_next_to_client_digital_ruble_record() -> Result<()> {
        let (h, acquiring) = kkt_with_terminal(Some(card_approval(Some("RRN-1"))))?;
        let req = mixed_digital_ruble_check(
            "dr-mixed-1",
            serde_json::json!({"NonCashPayments":[{"Sum":200,"Method":3,"Id":"DR-1"}]}),
        )?;
        let resp = h.mgr.execute_command(req).await;
        assert_eq!(resp.status, ExecuteStatus::Ok, "{}", resp.error);
        assert_eq!(acquiring.lock().map(|s| s.len()).unwrap_or_default(), 1);
        let sent = sent_check(&h).ok_or_else(|| OpenKkmError::Internal("нет чека".into()))?;
        assert_eq!(sent.electronic_payment, Some(300.0));
        assert_eq!(methods(&sent), vec![(3, 200.0), (1, 100.0)]);
        assert_eq!(
            sent.non_cash_payments
                .as_ref()
                .and_then(|l| l[1].id.as_deref()),
            Some("RRN-1")
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью п.4: неполный тег 1234 с цифровым рублём (CashLessType1 без записи) отклоняется
    // до оплаты по карте и до ККТ.
    #[tokio::test]
    async fn incomplete_tag_1234_is_rejected_before_card_payment() -> Result<()> {
        let (h, acquiring) = kkt_with_terminal(Some(card_approval(Some("RRN-1"))))?;
        let req = mixed_digital_ruble_check(
            "dr-mixed-2",
            serde_json::json!({"DigitalRubleId":"DR-2","CashLessType1":50.0,
                "CheckStrings":[{"Register":{"Name":"Товар","Quantity":1,"Price":350,"Tax":22}}]}),
        )?;
        let resp = h.mgr.execute_command(req).await;
        assert_eq!(resp.status, ExecuteStatus::Error, "{resp:?}");
        assert!(resp.error.contains("тег 1081"), "{}", resp.error);
        assert!(resp.rezult_processing.is_none());
        assert_eq!(acquiring.lock().map(|s| s.len()).unwrap_or(usize::MAX), 0);
        assert_eq!(seen_count(&h), 0);
        // Запись карты от клиента без RRN (тег 1237) — тоже до оплаты.
        let req = mixed_digital_ruble_check(
            "dr-mixed-3",
            serde_json::json!({"DigitalRubleId":"DR-3",
                "NonCashPayments":[{"Sum":100,"Method":1}]}),
        )?;
        let resp = h.mgr.execute_command(req).await;
        assert_eq!(resp.status, ExecuteStatus::Error, "{resp:?}");
        assert!(resp.error.contains("1237"), "{}", resp.error);
        assert_eq!(acquiring.lock().map(|s| s.len()).unwrap_or(usize::MAX), 0);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью п.5: терминал одобрил оплату без RRN — запись 1235 без 1237 не отправляется,
    // весь тег 1234 не передаётся (сумма — в теге 1081), ККТ принимает чек.
    #[tokio::test]
    async fn approval_without_rrn_sends_check_without_tag_1234() -> Result<()> {
        let (h, acquiring) = kkt_with_terminal(Some(card_approval(None)))?;
        let req =
            mixed_digital_ruble_check("dr-mixed-4", serde_json::json!({"DigitalRubleId":"DR-4"}))?;
        let resp = h.mgr.execute_command(req).await;
        assert_eq!(resp.status, ExecuteStatus::Ok, "{}", resp.error);
        assert_eq!(acquiring.lock().map(|s| s.len()).unwrap_or_default(), 1);
        let sent = sent_check(&h).ok_or_else(|| OpenKkmError::Internal("нет чека".into()))?;
        assert_eq!(sent.electronic_payment, Some(300.0));
        assert!(
            sent.non_cash_payments.is_none(),
            "{:?}",
            sent.non_cash_payments
        );
        assert!(strict_tag_1234_check(&sent).is_ok());
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью п.5: до оплаты проверяется и вариант чека без тега 1234 (если терминал не вернёт
    // RRN): ККТ, не принимающая такой вариант, отклоняет чек до списания денег.
    #[tokio::test]
    async fn check_without_tag_1234_is_validated_before_card_payment() -> Result<()> {
        let (h, acquiring) = kkt_with_terminal(Some(card_approval(Some("RRN-1"))))?;
        if let Ok(mut v) = h.validator.lock() {
            *v = Some(|r: &CommandRequest| match r.non_cash_payments {
                None => Err(OpenKkmError::InvalidRequest("вариант без тега 1234".into())),
                Some(_) => Ok(()),
            });
        }
        let req =
            mixed_digital_ruble_check("dr-mixed-5", serde_json::json!({"DigitalRubleId":"DR-5"}))?;
        let resp = h.mgr.execute_command(req).await;
        assert_eq!(resp.status, ExecuteStatus::Error, "{resp:?}");
        assert!(resp.error.contains("без тега 1234"), "{}", resp.error);
        assert_eq!(acquiring.lock().map(|s| s.len()).unwrap_or(usize::MAX), 0);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Повторное ревью п.4: реквизиты разрешительного режима меняют документ — чек
    // проверяется драйвером повторно и не уходит в ККТ, если проверка не пройдена.
    #[tokio::test]
    async fn check_is_revalidated_after_permit_mode_props() -> Result<()> {
        const CODE: &str = "010463010678999621OKCODE1";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let endpoint = format!(
            "http://{}",
            listener
                .local_addr()
                .map_err(|e| OpenKkmError::Internal(e.to_string()))?
        );
        let lm = axum::Router::new().route(
            "/api/v1/cis/outCheck",
            axum::routing::post(
                |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    axum::Json(serde_json::json!({"reqId":"req-1","reqTimestamp":123,"inst":"lm",
                    "results":[{"cis":body["cis_list"][0],"isBlocked":false,"sold":false,"valid":true}]}))
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, lm).await });
        let h = harness_with(
            1,
            DeviceKind::KktEmulator,
            None,
            |cfg| {
                cfg.devices.clear();
                cfg.permit_regim.enabled = true;
                cfg.permit_regim.lm_chz_enabled = true;
                cfg.permit_regim.lm_chz_url = endpoint;
            },
            |_| {},
        )?;
        if let Ok(mut v) = h.validator.lock() {
            *v = Some(reject_industry_props);
        }
        use base64::Engine;
        let req = request(serde_json::json!({
            "Command":"RegisterCheck","NumDevice":1,"IdCommand":"pr-1","TaxVariant":0,"Cash":10.0,
            "CheckStrings":[{"Register":{"Name":"Товар","Quantity":1,"Price":10,"Tax":22,
                "GoodCodeData":{"MarkingCodeBase64":
                    base64::engine::general_purpose::STANDARD.encode(CODE)}}}]
        }))?;
        let resp = h.mgr.execute_command(req).await;
        server.abort();
        assert_eq!(resp.status, ExecuteStatus::Error, "{resp:?}");
        assert!(resp.error.contains("1265"), "{}", resp.error);
        assert_eq!(seen_count(&h), 0, "чек ушёл в ККТ без повторной проверки");
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Повторное ревью п.5: при ошибке записи конфигурации настройки безопасности не
    // применяются — сервер не остаётся без пароля.
    #[tokio::test]
    async fn security_settings_are_not_applied_when_save_fails() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-sec-{}", uuid::Uuid::new_v4()));
        // Путь конфигурации — каталог: запись файла на его место невозможна.
        let cfg_path = dir.join("openkkm.toml");
        std::fs::create_dir_all(&cfg_path).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        cfg.server.auth_user = "admin".into();
        cfg.server.auth_password = "secret".into();
        let mgr = DeviceManager::new(cfg, Some(cfg_path))?;
        let res = mgr
            .update_security(String::new(), String::new(), Vec::new(), None)
            .await;
        assert!(res.is_err(), "запись в каталог должна завершиться ошибкой");
        let snap = mgr.config_snapshot().await;
        assert_eq!(snap.server.auth_user, "admin");
        assert_eq!(snap.server.auth_password, "secret");
        assert!(!mgr.security_updated_at_runtime());
        mgr.shutdown_all().await;
        drop(mgr);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[tokio::test]
    async fn permit_settings_are_not_applied_when_save_fails() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-permit-{}", uuid::Uuid::new_v4()));
        let cfg_path = dir.join("openkkm.toml");
        std::fs::create_dir_all(&cfg_path).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        let before = cfg.permit_regim.enabled;
        let mgr = DeviceManager::new(cfg, Some(cfg_path))?;
        let mut next = mgr.config_snapshot().await.permit_regim;
        next.enabled = !before;
        let res = mgr.update_permit_regim(next).await;
        assert!(res.is_err(), "запись в каталог должна завершиться ошибкой");
        assert_eq!(mgr.config_snapshot().await.permit_regim.enabled, before);
        mgr.shutdown_all().await;
        drop(mgr);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    /// Ревью: обработчики сохранения настроек меняли конфигурацию в памяти (и применяли её)
    /// до записи на диск — при ошибке записи сервер работал с несохранёнными настройками.
    #[tokio::test]
    async fn settings_are_not_applied_when_save_fails() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-settings-{}", uuid::Uuid::new_v4()));
        let cfg_path = dir.join("openkkm.toml");
        std::fs::create_dir_all(&cfg_path).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let mut cfg = AppConfig::default();
        cfg.server.allow_emulator = true;
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        cfg.updater.auto_apply = false;
        let mut emu = mock_cfg(4, DeviceKind::KktEmulator);
        emu.id_device = "emu-4".into();
        cfg.devices = vec![emu];
        let mgr = DeviceManager::new(cfg, Some(cfg_path))?;

        assert!(mgr.set_telemetry_enabled(true).await.is_err());
        assert!(!mgr.config_snapshot().await.telemetry.enabled);
        assert!(!mgr.telemetry().is_enabled());

        assert!(mgr.mark_onboarding_completed().await.is_err());
        assert!(!mgr.config_snapshot().await.server.onboarding_completed);

        let mut upd = mgr.config_snapshot().await.updater;
        upd.auto_apply = true;
        assert!(mgr.update_updater_config(upd).await.is_err());
        assert!(!mgr.config_snapshot().await.updater.auto_apply);

        // Удаление устройства не сохранено — устройство остаётся в конфигурации и в работе.
        assert!(mgr.actors.contains_key(&4));
        assert!(mgr.remove_device(4).await.is_err());
        assert!(mgr
            .config_snapshot()
            .await
            .devices
            .iter()
            .any(|d| d.num_device == 4));
        assert!(
            mgr.actors.get(&4).is_some_and(|a| !a.tx.is_closed()),
            "устройство не возвращено в работу"
        );
        mgr.shutdown_all().await;
        drop(mgr);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
    async fn wait_until(mut cond: impl FnMut() -> bool, secs: u64) -> bool {
        for _ in 0..secs * 20 {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cond()
    }

    async fn post_execute(
        app: &axum::Router,
        path: &str,
        body: serde_json::Value,
    ) -> Result<CommandResponse> {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let resp = match app.clone().oneshot(req).await {
            Ok(resp) => resp,
            Err(never) => match never {},
        };
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        serde_json::from_slice(&bytes).map_err(|e| OpenKkmError::Internal(e.to_string()))
    }

    // Ревью п.1 (критично): остановка по SIGTERM/Ctrl+C/systemctl stop шла в обход барьера
    // приёма команд — свободный актор ККТ сразу получал Shutdown, пока терминал ждал оплату
    // асинхронного чека, и после одобрения чек пробить было некому. Теперь общая процедура
    // остановки закрывает приём, дожидается принятой команды (чек пробит) и только потом
    // останавливает устройства; новые команды во время остановки получают DeviceBusy.
    #[tokio::test]
    async fn sigterm_stop_waits_for_async_card_check_and_refuses_new_commands() -> Result<()> {
        let h = harness_with(
            1,
            DeviceKind::KktEmulator,
            None,
            |cfg| cfg.devices.clear(),
            |_| {},
        )?;
        let pinpad = Arc::new(tokio::sync::Notify::new());
        let terminal_seen: Arc<Mutex<Vec<CommandRequest>>> = Arc::default();
        let cfg7 = mock_cfg(7, DeviceKind::SberbankPilot);
        h.mgr.spawn_actor_with_driver(
            cfg7.clone(),
            Box::new(MockDriver {
                cfg: cfg7,
                script: Arc::default(),
                late: Arc::default(),
                gate: Some(Arc::clone(&pinpad)),
                seen: Arc::clone(&terminal_seen),
                validator: Arc::default(),
                busy: Arc::default(),
            }),
        )?;
        let updater = crate::updater::AutoUpdater::new(Default::default());
        let app = crate::http::build_router(crate::http::AppState {
            manager: Arc::clone(&h.mgr),
            updater: Arc::clone(&updater),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: None,
        });
        let mut body = serde_json::to_value(sale("async-sale")?)
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        body["Timeout"] = serde_json::json!(60);
        let accepted = post_execute(&app, "/Execute/async", body).await?;
        assert_eq!(accepted.status, ExecuteStatus::Run, "{accepted:?}");
        let seen = Arc::clone(&terminal_seen);
        assert!(
            wait_until(|| seen.lock().map(|s| s.len()).unwrap_or(0) == 1, 10).await,
            "терминал ждёт оплату"
        );

        // Сигнал остановки: та же функция, что вызывается по SIGTERM.
        let (http_stop_tx, http_stop_rx) = watch::channel(false);
        let stop = {
            let mgr = Arc::clone(&h.mgr);
            let gate = updater.gate().clone();
            tokio::spawn(async move {
                crate::service::stop_gracefully(
                    &mgr,
                    &gate,
                    Duration::from_secs(60),
                    &http_stop_tx,
                )
                .await;
            })
        };
        let gate = updater.gate().clone();
        assert!(
            wait_until(|| gate.enter().is_none(), 10).await,
            "приём команд закрыт"
        );
        // Новая команда во время остановки — DeviceBusy, до устройства не доходит.
        let refused = post_execute(
            &app,
            "/Execute",
            serde_json::json!({"Command":"XReport","NumDevice":1,"IdCommand":"during-stop"}),
        )
        .await?;
        assert_eq!(refused.status, ExecuteStatus::Error, "{refused:?}");
        assert_eq!(
            refused.error_kind.as_deref(),
            Some(openkkm_core::api::ERROR_KIND_BUSY)
        );
        assert_eq!(refused.error, crate::updater::SHUTDOWN_IN_PROGRESS_MESSAGE);
        // Результат принятой команды можно запросить, пока остановка ждёт.
        let polled = post_execute(
            &app,
            "/Execute",
            serde_json::json!({"Command":"GetRezult","IdCommand":"async-sale"}),
        )
        .await?;
        assert_ne!(
            polled.error_kind.as_deref(),
            Some(openkkm_core::api::ERROR_KIND_BUSY)
        );
        // Пока терминал ждёт ПИН-код, ни устройства, ни HTTP не останавливаются.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!stop.is_finished(), "остановка ждёт принятую команду");
        assert!(!*http_stop_rx.borrow());
        let kkt_alive = h.mgr.actors.get(&1).map(|a| !a.tx.is_closed());
        assert_eq!(kkt_alive, Some(true), "актор ККТ не получил Shutdown");

        // Покупатель ввёл ПИН-код: оплата одобрена, чек пробивается, затем остановка.
        pinpad.notify_one();
        tokio::time::timeout(Duration::from_secs(30), stop)
            .await
            .map_err(|_| OpenKkmError::Internal("остановка не завершилась".into()))?
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let fiscal: Vec<String> = h
            .seen
            .lock()
            .map(|s| s.iter().map(|r| r.command.clone()).collect())
            .unwrap_or_default();
        assert_eq!(fiscal, vec!["RegisterCheck".to_string()], "чек пробит");
        let record = h.mgr.store.get("async-sale");
        assert!(
            record
                .as_ref()
                .is_some_and(|r| r.status == ExecuteStatus::Ok && !r.response.indeterminate),
            "{record:?}"
        );
        assert!(*http_stop_rx.borrow(), "HTTP останавливается после команд");
        let all_stopped = h.mgr.actors.iter().all(|a| a.tx.is_closed());
        assert!(all_stopped, "устройства остановлены после чека");
        Ok(())
    }

    async fn shutdown_status(app: &axum::Router) -> Result<axum::http::StatusCode> {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/shutdown")
            .body(axum::body::Body::empty())
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        match app.clone().oneshot(req).await {
            Ok(resp) => Ok(resp.status()),
            Err(never) => match never {},
        }
    }

    // Фоновая операция на терминале (operation_in_flight): остановка сервера — 409,
    // терминал занят, слот нельзя остановить; после завершения поздний результат забирается
    // актором сам (без GetRezult), остановка разрешена, GetRezult возвращает результат.
    #[tokio::test]
    async fn in_flight_operation_blocks_shutdown_and_late_result_is_collected() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let app = crate::http::build_router(crate::http::AppState {
            manager: Arc::clone(&h.mgr),
            updater: crate::updater::AutoUpdater::new(Default::default()),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: Some(shutdown_tx),
        });

        h.busy.store(true, Ordering::SeqCst);
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"bg-1"
            }))?)
            .await;
        assert!(first.indeterminate, "{first:?}");
        assert!(h.mgr.has_active_command() && h.mgr.acquiring_busy());
        assert_eq!(
            shutdown_status(&app).await?,
            axum::http::StatusCode::CONFLICT
        );
        assert!(!*shutdown_rx.borrow());
        // Слот с фоновой операцией не останавливается и не переподключается.
        assert!(h.mgr.remove_device(7).await.is_err());
        let others = h.mgr.actors.len() - 1;
        assert_eq!(h.mgr.reconnect_all_devices().await.1, others);
        // Остановка сервера ждёт ограниченное время и не закрывает соединение с терминалом.
        h.mgr.shutdown_all_within(Duration::from_millis(200)).await;
        let tx = h.mgr.actors.get(&7).map(|a| a.tx.clone());
        assert!(tx.is_some_and(|tx| !tx.is_closed()));

        // Операция завершилась на терминале: актор сам забирает поздний результат.
        push_late(&h.late, approved("bg-1", 7));
        h.busy.store(false, Ordering::SeqCst);
        let late = Arc::clone(&h.late);
        let collected = wait_until(|| late.lock().map(|q| q.is_empty()).unwrap_or(false), 5).await;
        assert!(collected, "поздний результат не забран актором");
        assert!(wait_until(|| !h.mgr.has_active_command(), 5).await);
        assert!(!h.mgr.acquiring_busy());
        assert_eq!(shutdown_status(&app).await?, axum::http::StatusCode::OK);

        let done = get_rezult(&h.mgr, "bg-1").await?;
        assert_eq!(done.status, ExecuteStatus::Ok, "{done:?}");
        assert_eq!(done.rrn_code.as_deref(), Some("RRN-777"));
        h.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn register_check_preserves_inpas_timeout_and_sbp_wait() -> Result<()> {
        let h = harness_with(
            7,
            DeviceKind::InpasSmartSale,
            None,
            |_| {},
            |d| {
                d.transport = TransportConfig::DualConnectorDll {
                    dll_path: None,
                    timeout_ms: 60_000,
                };
            },
        )?;
        for (id, timeout, on_sbp, seconds) in [
            ("inpas-card", None, None, 120),
            ("inpas-sbp", Some(60), Some(true), 180),
            ("inpas-long", Some(240), None, 240),
        ] {
            let mut check = sale(id)?;
            check.timeout = timeout;
            check.on_sbp = on_sbp;
            // Первичная проверка связи и два запаса времени на обмен с мостом.
            let expected = seconds + 45 + 2 * 12;
            assert_eq!(h.mgr.response_wait_secs(&check, 1, 60), expected);
            let _ = h.mgr.execute_command(check).await;
            let seen = h.seen.lock().map(|s| s.clone()).unwrap_or_default();
            let acq_id = acquiring_id_for(id);
            let pay = seen
                .iter()
                .find(|r| r.id_command.as_deref() == Some(&acq_id))
                .ok_or_else(|| OpenKkmError::Internal(format!("Нет оплаты для {id}")))?;
            assert_eq!(pay.command, "PayByPaymentCard");
            assert_eq!(pay.timeout, timeout);
            assert_eq!(pay.on_sbp, on_sbp);
            assert_eq!(h.mgr.acquiring_timeout_secs(7, pay), Some(expected));
        }
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ожидание ответа клиенту — не меньше фактического тайм-аута эквайрингового драйвера:
    // без Timeout, с Timeout клиента и для оплаты в составе чека.
    #[tokio::test]
    async fn response_wait_covers_driver_effective_timeout() -> Result<()> {
        let h = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            |_| {},
            |d| {
                d.sberbank = Some(openkkm_core::config::SberbankDeviceSettings {
                    command_timeout_ms: 60_000,
                    ..Default::default()
                })
            },
        )?;
        let pay = |timeout: Option<u64>| CommandRequest {
            command: "PayByPaymentCard".into(),
            num_device: 7,
            timeout,
            ..Default::default()
        };
        // Финансовая операция Сбербанка без Timeout: минимум драйвера 180 с.
        assert_eq!(h.mgr.acquiring_timeout_secs(7, &pay(None)), Some(180));
        assert_eq!(h.mgr.response_wait_secs(&pay(None), 7, 60), 180);
        // Timeout клиента не уменьшает ожидание ниже тайм-аута драйвера.
        assert_eq!(h.mgr.response_wait_secs(&pay(Some(5)), 7, 60), 10);
        assert_eq!(h.mgr.response_wait_secs(&pay(Some(300)), 7, 60), 300);
        // Чек с PayByProcessing: учитывается тайм-аут команды оплаты на терминале.
        let check = sale("w-1")?;
        assert_eq!(h.mgr.response_wait_secs(&check, 1, 60), 180);
        // Не терминал / команда без PIN-pad — тайм-аут сервера.
        let slip = CommandRequest {
            command: "PrintSlipOnTerminal".into(),
            ..Default::default()
        };
        assert_eq!(h.mgr.acquiring_timeout_secs(7, &slip), None);
        assert_eq!(h.mgr.response_wait_secs(&slip, 7, 60), 60);
        h.mgr.shutdown_all().await;

        // INPAS через DualConnector HTTP: к тайм-ауту добавляется запас транспорта.
        let h = harness_with(
            8,
            DeviceKind::InpasSmartSale,
            None,
            |_| {},
            |d| {
                d.transport = TransportConfig::Http {
                    url: "http://127.0.0.1:9015".into(),
                    timeout_ms: 0,
                }
            },
        )?;
        let cfg = h
            .mgr
            .actors
            .get(&8)
            .map(|a| a.config.clone())
            .ok_or_else(|| OpenKkmError::Internal("нет слота".into()))?;
        let mut req = pay(Some(25));
        req.num_device = 8;
        let expected = openkkm_driver_inpas::effective_command_timeout(&cfg, &req)
            .map(|d| d.as_millis().div_ceil(1000) as u64)
            .ok_or_else(|| OpenKkmError::Internal("нет тайм-аута".into()))?;
        assert!(expected > 25);
        assert_eq!(h.mgr.response_wait_secs(&req, 8, 60), expected);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // NOT_STARTED (операция на PIN-pad не начиналась) — определённая ошибка: Status=2, без
    // «исход неизвестен» и сверки, повтор (в том числе без IdCommand) разрешён.
    #[tokio::test]
    async fn not_started_is_definite_error() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        let not_started = || {
            Err(OpenKkmError::AcquiringDevice {
                code: "NOT_STARTED".into(),
                message: "операция не начиналась".into(),
            })
        };
        push(&h.script, not_started());
        let r = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"ns-1"
            }))?)
            .await;
        assert_eq!(r.status, ExecuteStatus::Error, "{r:?}");
        assert!(!r.indeterminate && !r.requires_reconciliation, "{r:?}");
        assert!(h
            .mgr
            .store
            .get("ns-1")
            .is_some_and(|rec| !is_unresolved(&rec)));

        // Без IdCommand: повтор той же оплаты доходит до терминала.
        push(&h.script, not_started());
        let first = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(first.status, ExecuteStatus::Error, "{first:?}");
        assert!(!first.indeterminate);
        let before = seen_count(&h);
        let again = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_eq!(again.status, ExecuteStatus::Ok, "{again:?}");
        assert_eq!(seen_count(&h), before + 1);

        // В составе чека: чек не пробит, но это не «исход неизвестен».
        push(&h.script, not_started());
        let check = h.mgr.execute_command(sale("ns-2")?).await;
        assert_eq!(check.status, ExecuteStatus::Error, "{check:?}");
        assert!(!check.indeterminate && !check.requires_reconciliation);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    async fn wait_completed(mgr: &Arc<DeviceManager>, id: &str) -> bool {
        wait_until(|| mgr.store.get(id).is_some_and(|r| !is_unresolved(&r)), 10).await
    }

    // Ревью 4 п.1: окно дедупликации без IdCommand отсчитывается от завершения операции,
    // а не от её начала: оплата дольше окна, ответ потерян, немедленный повтор не списывает
    // второй раз.
    #[tokio::test]
    async fn auto_id_window_counts_from_completion() -> Result<()> {
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness_with(
            7,
            DeviceKind::SberbankPilot,
            Some(Arc::clone(&gate)),
            |cfg| {
                window_1s(cfg);
                dedup_completed(cfg);
            },
            |_| {},
        )?;
        let first = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({"WaitTimeout":0}))?)
            .await;
        assert_eq!(first.status, ExecuteStatus::Run, "{first:?}");
        // Операция длится дольше окна.
        tokio::time::sleep(Duration::from_millis(1300)).await;
        gate.notify_one();
        assert!(wait_completed(&h.mgr, &first.id_command).await);
        let again = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({"WaitTimeout":0}))?)
            .await;
        assert_eq!(again.id_command, first.id_command, "{again:?}");
        assert_eq!(again.status, ExecuteStatus::Ok, "{again:?}");
        assert_eq!(seen_count(&h), 1);
        // По истечении окна от момента завершения защита снимается.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        gate.notify_one();
        let later = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_ne!(later.id_command, first.id_command, "{later:?}");
        assert_eq!(seen_count(&h), 2);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 4 п.2: резерв, ещё не зарегистрированный в журнале, не снимается по окну —
    // даже при окне 0 одновременный повтор не запускает вторую операцию.
    #[tokio::test]
    async fn auto_id_reservation_survives_zero_window_before_registration() -> Result<()> {
        let h = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            |cfg| cfg.server.auto_id_dedup_window_secs = 0,
            |_| {},
        )?;
        let first = h
            .mgr
            .dedup_without_id("PayByPaymentCard", "res-1", 7, "fp-1", false);
        assert!(matches!(first, Ok(ref w) if w.is_empty()), "{first:?}");
        // Запись журнала для res-1 ещё не создана (регистрация идёт в фоне).
        let second = h
            .mgr
            .dedup_without_id("PayByPaymentCard", "res-2", 7, "fp-1", false);
        let resp = second.err().map(|r| *r);
        assert!(
            resp.as_ref().is_some_and(
                |r| r.id_command == "res-1" && r.warning.contains("новая операция не запущена")
            ),
            "{resp:?}"
        );
        // Ошибка регистрации снимает резерв.
        h.mgr.finish_auto_id_registration("fp-1", "res-1", false);
        let third = h
            .mgr
            .dedup_without_id("PayByPaymentCard", "res-3", 7, "fp-1", false);
        assert!(third.is_ok(), "{third:?}");
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 4 п.2: параллельные одинаковые оплаты без IdCommand при окне 0 — до терминала
    // доходит одна, остальные получают её IdCommand; завершённая снимает защиту сразу.
    #[tokio::test]
    async fn concurrent_repeats_without_id_with_zero_window_run_once() -> Result<()> {
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness_with(
            7,
            DeviceKind::SberbankPilot,
            Some(Arc::clone(&gate)),
            |cfg| cfg.server.auto_id_dedup_window_secs = 0,
            |_| {},
        )?;
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let mgr = Arc::clone(&h.mgr);
            let req = pay_without_id(serde_json::json!({"WaitTimeout":0}))?;
            tasks.push(tokio::spawn(async move { mgr.execute_command(req).await }));
        }
        let mut ids = std::collections::HashSet::new();
        for t in tasks {
            let r = t.await.map_err(|e| OpenKkmError::Internal(e.to_string()))?;
            ids.insert(r.id_command);
        }
        assert_eq!(ids.len(), 1, "{ids:?}");
        gate.notify_one();
        let id = ids.into_iter().next().unwrap_or_default();
        assert!(wait_completed(&h.mgr, &id).await);
        assert_eq!(seen_count(&h), 1);
        // Окно 0: завершённая операция не защищает, повтор — новая продажа.
        gate.notify_one();
        let next = h
            .mgr
            .execute_command(pay_without_id(serde_json::json!({}))?)
            .await;
        assert_ne!(next.id_command, id, "{next:?}");
        assert_eq!(seen_count(&h), 2);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 4 п.3: внешний предел ожидания ответа короче выполнения команды — клиент получает
    // Status=1 с IdCommand и «опросите GetRezult» (а не Status=2 с пустым IdCommand), команда
    // продолжается и её результат доступен через GetRezult. Проверяется и через POST /Execute.
    #[tokio::test]
    async fn execute_deadline_returns_running_with_id_command() -> Result<()> {
        use tower::ServiceExt;
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness(7, DeviceKind::SberbankPilot, Some(Arc::clone(&gate)))?;
        h.mgr.set_execute_deadline(Duration::from_millis(300));
        let first = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,
                "IdCommand":"dl-1","WaitTimeout":3600
            }))?)
            .await;
        assert_eq!(first.status, ExecuteStatus::Run, "{first:?}");
        assert_eq!(first.id_command, "dl-1");
        assert!(first.indeterminate, "{first:?}");
        assert!(first.message.contains("GetRezult"), "{}", first.message);

        // Без IdCommand клиент получает сгенерированный IdCommand, по которому можно опросить.
        let app = crate::http::build_router(crate::http::AppState {
            manager: Arc::clone(&h.mgr),
            updater: crate::updater::AutoUpdater::new(Default::default()),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: None,
        });
        let body = serde_json::json!({
            "Command":"PayByPaymentCard","NumDevice":7,"Amount":20.0,"WaitTimeout":3600
        });
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/Execute")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let resp = match app.oneshot(req).await {
            Ok(r) => r,
            Err(never) => match never {},
        };
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        assert_eq!(json["Status"], 1, "{json}");
        let auto = json["IdCommand"].as_str().unwrap_or_default().to_owned();
        assert!(!auto.is_empty(), "{json}");

        gate.notify_one();
        assert!(wait_completed(&h.mgr, "dl-1").await);
        let done = get_rezult(&h.mgr, "dl-1").await?;
        assert_eq!(done.status, ExecuteStatus::Ok, "{done:?}");
        gate.notify_one();
        assert!(wait_completed(&h.mgr, &auto).await);
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 4 п.3: предел ответа менеджера и HTTP-тайм-аут /Execute не короче
    // максимального ожидания команды.
    #[test]
    fn execute_timeouts_cover_max_command_wait() {
        for path in ["/Execute", "/execute", "/Execute/sync", "/Execute/async"] {
            assert!(
                crate::http::request_timeout(path)
                    > Duration::from_secs(EXECUTE_RESPONSE_DEADLINE_SECS),
                "{path}"
            );
        }
        assert_eq!(
            crate::http::request_timeout("/api/devices"),
            Duration::from_secs(330)
        );
    }

    // Ревью 5 п.5: два параллельных изменения разных полей разрешительного режима через API
    // не теряют друг друга, замаскированный ключ восстанавливается из актуальных настроек.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_permit_patches_of_different_fields_are_not_lost() -> Result<()> {
        use tower::ServiceExt;
        let h = harness(7, DeviceKind::KktEmulator, None)?;
        let mut initial = h.mgr.permit_regim_config().await;
        initial.api_key = Some("secret-key".into());
        initial.lm_chz_url = "http://lm-old:5995".into();
        initial.timeout_ms = 3000;
        h.mgr.update_permit_regim(initial).await?;
        let app = crate::http::build_router(crate::http::AppState {
            manager: Arc::clone(&h.mgr),
            updater: crate::updater::AutoUpdater::new(Default::default()),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: None,
        });
        let post = |body: serde_json::Value| {
            let app = app.clone();
            tokio::spawn(async move {
                let req = axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/permit-regim")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
                match app.oneshot(req).await {
                    Ok(r) => Ok::<_, OpenKkmError>(r.status()),
                    Err(never) => match never {},
                }
            })
        };
        // Другое сохранение ещё идёт: оба запроса ждут блокировку.
        let held = h.mgr.permit_save_lock.lock().await;
        let a = post(serde_json::json!({
            "enabled": false, "sandbox": false, "api_key": "••••••••",
            "lm_chz_url": "http://lm-new:5995"
        }));
        tokio::time::sleep(Duration::from_millis(150)).await;
        let b = post(serde_json::json!({
            "enabled": false, "sandbox": false, "api_key": "••••••••",
            "timeout_ms": 7777
        }));
        tokio::time::sleep(Duration::from_millis(150)).await;
        drop(held);
        for t in [a, b] {
            let status = t
                .await
                .map_err(|e| OpenKkmError::Internal(e.to_string()))??;
            assert_eq!(status, axum::http::StatusCode::OK);
        }
        let cfg = h.mgr.permit_regim_config().await;
        assert_eq!(cfg.lm_chz_url, "http://lm-new:5995", "{cfg:?}");
        assert_eq!(cfg.timeout_ms, 7777, "{cfg:?}");
        assert_eq!(cfg.api_key.as_deref(), Some("secret-key"));
        assert_eq!(
            h.mgr.config_snapshot().await.permit_regim.lm_chz_url,
            "http://lm-new:5995"
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 4 п.7: сохранение и применение настроек разрешительного режима — одна операция
    // под отдельной блокировкой: параллельные сохранения применяются в порядке записи,
    // итоговые настройки клиента совпадают с конфигурацией.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn permit_settings_saves_are_serialized() -> Result<()> {
        let h = harness(7, DeviceKind::KktEmulator, None)?;
        // Пока идёт другое сохранение, новое не применяется ни к конфигурации, ни к клиенту.
        let held = h.mgr.permit_save_lock.lock().await;
        let mgr = Arc::clone(&h.mgr);
        let mut next = mgr.permit_regim_config().await;
        next.timeout_ms = 4242;
        let pending = tokio::spawn(async move { mgr.update_permit_regim(next).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!pending.is_finished());
        assert_ne!(h.mgr.config_snapshot().await.permit_regim.timeout_ms, 4242);
        drop(held);
        pending
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))??;
        assert_eq!(h.mgr.permit_regim_config().await.timeout_ms, 4242);

        for round in 0..20u64 {
            let mut tasks = Vec::new();
            for i in 0..4u64 {
                let mgr = Arc::clone(&h.mgr);
                tasks.push(tokio::spawn(async move {
                    let mut next = mgr.config_snapshot().await.permit_regim;
                    next.timeout_ms = 1000 + round * 10 + i;
                    mgr.update_permit_regim(next).await
                }));
            }
            for t in tasks {
                t.await
                    .map_err(|e| OpenKkmError::Internal(e.to_string()))??;
            }
            assert_eq!(
                h.mgr.permit_regim_config().await.timeout_ms,
                h.mgr.config_snapshot().await.permit_regim.timeout_ms,
                "раунд {round}"
            );
        }
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 4 п.4: Shutdown встал в очередь актора, пока драйвер выполнял оплату; драйвер
    // вернул тайм-аут с продолжающейся операцией — актор не уничтожает драйвер, а ждёт
    // завершения операции, забирает поздний результат (с записью в журнал) и только потом
    // останавливается.
    #[tokio::test]
    async fn shutdown_queued_during_execute_waits_for_in_flight_operation() -> Result<()> {
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness(7, DeviceKind::SberbankPilot, Some(Arc::clone(&gate)))?;
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let mgr = Arc::clone(&h.mgr);
        let req = request(serde_json::json!({
            "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"sd-1"
        }))?;
        let pay = tokio::spawn(async move { mgr.execute_command(req).await });
        assert!(wait_until(|| seen_count(&h) == 1, 5).await);
        // Остановка: фоновой операции ещё нет, Shutdown встаёт в очередь за Execute.
        let mgr = Arc::clone(&h.mgr);
        let stop = tokio::spawn(async move { mgr.shutdown_all().await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Драйвер вернул тайм-аут, операция на PIN-pad продолжается.
        h.busy.store(true, Ordering::SeqCst);
        gate.notify_one();
        let first = pay
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        assert!(first.indeterminate, "{first:?}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !stop.is_finished(),
            "актор остановлен во время банковской операции"
        );
        let tx = h.mgr.actors.get(&7).map(|a| a.tx.clone());
        assert!(tx.is_some_and(|tx| !tx.is_closed()));

        // Операция завершилась: поздний результат забран, актор остановился.
        push_late(&h.late, approved("sd-1", 7));
        h.busy.store(false, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), stop)
            .await
            .map_err(|_| OpenKkmError::Internal("остановка не завершилась".into()))?
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        assert!(h.late.lock().map(|q| q.is_empty()).unwrap_or(false));
        let rec = h
            .mgr
            .store
            .get("sd-1")
            .ok_or_else(|| OpenKkmError::Internal("нет записи".into()))?;
        assert_eq!(rec.response.status, ExecuteStatus::Ok, "{rec:?}");
        assert_eq!(rec.response.rrn_code.as_deref(), Some("RRN-777"));
        Ok(())
    }

    // Ревью: тайм-аут остановки начинался только после `started` — команда, зависшая
    // в драйвере, блокировала shutdown_all навсегда (Shutdown стоял в очереди актора).
    // Теперь общий срок остановки ограничен, а остальные устройства останавливаются.
    #[tokio::test]
    async fn shutdown_is_bounded_when_driver_hangs_in_execute() -> Result<()> {
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness(7, DeviceKind::SberbankPilot, Some(Arc::clone(&gate)))?;
        let first = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,
                "IdCommand":"hang-1","WaitTimeout":0
            }))?)
            .await;
        assert_eq!(first.status, ExecuteStatus::Run, "{first:?}");
        assert!(wait_until(|| seen_count(&h) == 1, 5).await);
        let other = h
            .mgr
            .actors
            .iter()
            .find(|e| *e.key() != 7)
            .map(|e| e.tx.clone())
            .ok_or_else(|| OpenKkmError::Internal("нет второго устройства".into()))?;
        let t0 = std::time::Instant::now();
        let stopped = tokio::time::timeout(
            Duration::from_secs(10),
            h.mgr.shutdown_all_within(Duration::from_millis(200)),
        )
        .await;
        assert!(stopped.is_ok(), "остановка зависла на команде драйвера");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        // Свободное устройство остановлено, несмотря на зависшее.
        assert!(other.is_closed());
        gate.notify_one();
        Ok(())
    }

    // Ревью: после того как актор увидел фоновую операцию, пришла и завершилась следующая
    // команда (PrintSlipOnTerminal) — она сбросила признак операции. Поздний результат
    // прежней операции всё равно забирается из очереди драйвера и пишется в журнал.
    #[tokio::test]
    async fn late_result_is_collected_after_next_command_clears_busy_flag() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        h.busy.store(true, Ordering::SeqCst);
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"nx-1"
            }))?)
            .await;
        assert!(first.indeterminate, "{first:?}");
        // Операция завершилась на терминале, и сразу выполнена следующая команда.
        push_late(&h.late, approved("nx-1", 7));
        h.busy.store(false, Ordering::SeqCst);
        let slip = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PrintSlipOnTerminal","NumDevice":7,"IdCommand":"nx-2"
            }))?)
            .await;
        assert_eq!(slip.status, ExecuteStatus::Ok, "{slip:?}");
        let late = Arc::clone(&h.late);
        assert!(
            wait_until(|| late.lock().map(|q| q.is_empty()).unwrap_or(false), 4).await,
            "поздний результат остался в очереди драйвера"
        );
        let store = Arc::clone(&h.mgr.store);
        let persisted = wait_until(
            || {
                store
                    .get("nx-1")
                    .is_some_and(|r| r.response.rrn_code.as_deref() == Some("RRN-777"))
            },
            4,
        )
        .await;
        assert!(persisted, "поздний результат не записан в журнал");
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 4 п.5: поздний результат, собранный актором без GetRezult, сразу пишется в журнал:
    // после остановки и перезапуска GetRezult возвращает RRN.
    #[tokio::test]
    async fn late_result_collected_by_actor_survives_restart() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-late-{}", uuid::Uuid::new_v4()));
        let h = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            temp_data_dir(&dir),
            |_| {},
        )?;
        h.busy.store(true, Ordering::SeqCst);
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"lr-1"
            }))?)
            .await;
        assert!(first.indeterminate, "{first:?}");
        push_late(&h.late, approved("lr-1", 7));
        h.busy.store(false, Ordering::SeqCst);
        let store = Arc::clone(&h.mgr.store);
        let persisted = wait_until(
            || {
                store
                    .get("lr-1")
                    .is_some_and(|r| r.response.rrn_code.as_deref() == Some("RRN-777"))
            },
            5,
        )
        .await;
        assert!(persisted, "поздний результат не записан в журнал");
        h.mgr.shutdown_all().await;
        drop(store);
        drop(h);

        let restarted = harness_with(
            7,
            DeviceKind::SberbankPilot,
            None,
            temp_data_dir(&dir),
            |_| {},
        )?;
        let done = get_rezult(&restarted.mgr, "lr-1").await?;
        assert_eq!(done.status, ExecuteStatus::Ok, "{done:?}");
        assert_eq!(done.rrn_code.as_deref(), Some("RRN-777"));
        assert!(!done.indeterminate);
        restarted.mgr.shutdown_all().await;
        drop(restarted);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    // Ревью 4 п.5: поздняя оплата в составе чека тоже пишется в журнал записи чека.
    #[tokio::test]
    async fn late_check_payment_is_persisted_without_get_rezult() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        let late = approved(&acquiring_id_for("chk-1"), 7);
        assert!(!persist_late_result(&h.mgr.store, &h.mgr.audit, 7, &late).await);
        let mut indeterminate = CommandResponse::ok("RegisterCheck", "chk-1", 1);
        indeterminate.mark_indeterminate("тайм-аут оплаты".to_string());
        h.mgr.store.try_begin("chk-1", "RegisterCheck", 1).await?;
        h.mgr.store.update("chk-1", indeterminate).await?;
        assert!(persist_late_result(&h.mgr.store, &h.mgr.audit, 7, &late).await);
        let rec = h
            .mgr
            .store
            .get("chk-1")
            .ok_or_else(|| OpenKkmError::Internal("нет записи".into()))?;
        assert!(rec.response.requires_reconciliation || rec.response.indeterminate);
        assert!(rec.response.warning.contains("RRN-777"), "{rec:?}");
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 5 п.2: терминал завершил операцию раньше, чем в журнал записан «исход
    // неизвестен» (запись ещё «выполняется»). Актор не бросает результат в хранилище,
    // а повторяет попытку и записывает его в журнал сразу после записи Indeterminate.
    #[tokio::test]
    async fn late_result_before_indeterminate_record_is_persisted() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        // Фоновая операция на устройстве: актор следит за её завершением.
        h.busy.store(true, Ordering::SeqCst);
        push(
            &h.script,
            Err(OpenKkmError::Indeterminate("тайм-аут PIN-pad".into())),
        );
        let first = h
            .mgr
            .execute_command(request(serde_json::json!({
                "Command":"PayByPaymentCard","NumDevice":7,"Amount":10.0,"IdCommand":"lr-0"
            }))?)
            .await;
        assert!(first.indeterminate, "{first:?}");
        // Запись lr-2 зарегистрирована, но итог «исход неизвестен» ещё не записан.
        h.mgr.store.try_begin("lr-2", "PayByPaymentCard", 7).await?;
        push_late(&h.late, approved("lr-2", 7));
        h.busy.store(false, Ordering::SeqCst);
        tokio::time::sleep(IN_FLIGHT_POLL * 2 + Duration::from_millis(300)).await;
        let rec = h
            .mgr
            .store
            .get("lr-2")
            .ok_or_else(|| OpenKkmError::Internal("нет записи".into()))?;
        assert_eq!(rec.status, ExecuteStatus::Run, "{rec:?}");

        let mut indeterminate = CommandResponse::ok("PayByPaymentCard", "lr-2", 7);
        indeterminate.mark_indeterminate("тайм-аут PIN-pad".to_string());
        h.mgr.store.update("lr-2", indeterminate).await?;
        let store = Arc::clone(&h.mgr.store);
        let persisted = wait_until(
            || {
                store
                    .get("lr-2")
                    .is_some_and(|r| r.response.rrn_code.as_deref() == Some("RRN-777"))
            },
            5,
        )
        .await;
        assert!(
            persisted,
            "поздний результат не записан в журнал без GetRezult"
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }

    /// Драйвер, зависающий при закрытии соединения: асинхронно навсегда или блокируя поток.
    struct HangingResetDriver {
        cfg: DeviceConfig,
        block_thread: Option<Duration>,
    }

    #[async_trait::async_trait]
    impl DeviceDriver for HangingResetDriver {
        fn config(&self) -> &DeviceConfig {
            &self.cfg
        }
        async fn init(&mut self) -> Result<()> {
            Ok(())
        }
        async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
            Ok(CommandResponse::ok(
                &request.command,
                "",
                self.cfg.num_device,
            ))
        }
        fn list_item(&self, _active: bool) -> UnitListItem {
            UnitListItem::default()
        }
        async fn reset_connection(&mut self) {
            match self.block_thread {
                Some(d) => std::thread::sleep(d),
                None => std::future::pending::<()>().await,
            }
        }
    }

    // Ревью 5 п.3: драйвер завис в закрытии соединения (например, Done() библиотеки
    // терминала) — остановка сервера всё равно завершается в ограниченное время.
    #[tokio::test]
    async fn shutdown_does_not_hang_on_stuck_driver_reset() -> Result<()> {
        let mut cfg = AppConfig::default();
        cfg.server.allow_emulator = true;
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        let mgr = DeviceManager::new(cfg, None)?;
        let dcfg = mock_cfg(9, DeviceKind::SberbankPilot);
        mgr.spawn_actor_with_driver(
            dcfg.clone(),
            Box::new(HangingResetDriver {
                cfg: dcfg,
                block_thread: None,
            }),
        )?;
        let t0 = std::time::Instant::now();
        let done = tokio::time::timeout(Duration::from_secs(10), mgr.shutdown_all()).await;
        assert!(done.is_ok(), "остановка зависла на драйвере");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        Ok(())
    }

    // Ревью 5 п.3: драйвер заблокировал поток в закрытии соединения — ожидание
    // подтверждения остановки ограничено, вызывающий получает ошибку и продолжает.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_ack_wait_is_bounded_when_driver_blocks_thread() -> Result<()> {
        let mut cfg = AppConfig::default();
        cfg.server.allow_emulator = true;
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        let mgr = DeviceManager::new(cfg, None)?;
        let dcfg = mock_cfg(9, DeviceKind::SberbankPilot);
        mgr.spawn_actor_with_driver(
            dcfg.clone(),
            Box::new(HangingResetDriver {
                cfg: dcfg,
                block_thread: Some(Duration::from_secs(3)),
            }),
        )?;
        let tx = mgr
            .actors
            .get(&9)
            .map(|h| h.tx.clone())
            .ok_or_else(|| OpenKkmError::Internal("нет актора".into()))?;
        let t0 = std::time::Instant::now();
        let res = stop_actor_within(&tx, Duration::from_millis(300)).await;
        assert!(res.is_err(), "зависание драйвера должно вернуть ошибку");
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        Ok(())
    }

    fn spawn_mock(mgr: &Arc<DeviceManager>, num: u32, kind: DeviceKind) -> Result<()> {
        let cfg = mock_cfg(num, kind);
        mgr.spawn_actor_with_driver(
            cfg.clone(),
            Box::new(MockDriver {
                cfg,
                script: Arc::default(),
                late: Arc::default(),
                gate: None,
                seen: Arc::default(),
                validator: Arc::default(),
                busy: Arc::default(),
            }),
        )
    }

    // Ревью 4 п.6: замена слотов при банковской операции на одном из них не останавливает
    // ни один слот (свободные ККТ не пропадают при прежней конфигурации).
    #[tokio::test]
    async fn replace_slots_checks_in_flight_before_stopping_any() -> Result<()> {
        let h = harness(7, DeviceKind::SberbankPilot, None)?;
        for num in 11..=15 {
            spawn_mock(&h.mgr, num, DeviceKind::KktEmulator)?;
        }
        h.busy.store(true, Ordering::SeqCst);
        if let Some(a) = h.mgr.actors.get(&7) {
            a.in_flight.store(true, Ordering::SeqCst);
        }
        let res = h.mgr.replace_slots(Vec::new(), None).await;
        assert!(res.is_err(), "{res:?}");
        for num in [11, 12, 13, 14, 15, 7] {
            let tx = h.mgr.actors.get(&num).map(|a| a.tx.clone());
            assert!(
                tx.is_some_and(|tx| !tx.is_closed()),
                "слот {num} остановлен"
            );
        }
        h.busy.store(false, Ordering::SeqCst);
        if let Some(a) = h.mgr.actors.get(&7) {
            a.in_flight.store(false, Ordering::SeqCst);
        }
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 5 п.4: отмена вызывающего future (тайм-аут или обрыв HTTP-запроса) после остановки
    // прежнего актора не оставляет слот без устройства: замена доводится до конца.
    #[tokio::test]
    async fn cancelled_upsert_still_leaves_devices_consistent_with_config() -> Result<()> {
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness(7, DeviceKind::SberbankPilot, Some(Arc::clone(&gate)))?;
        // Актор занят командой (драйвер ждёт сигнала): остановка встаёт в очередь за ней.
        let tx = h
            .mgr
            .actors
            .get(&7)
            .map(|a| a.tx.clone())
            .ok_or_else(|| OpenKkmError::Internal("нет актора".into()))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let busy_cmd = request(serde_json::json!({"Command":"GetDataKKT","NumDevice":7}))?;
        tx.send(ActorMsg::Execute {
            request: Box::new(busy_cmd),
            reply: reply_tx,
        })
        .await
        .map_err(|_| OpenKkmError::Internal("актор закрыт".into()))?;
        let replacement = mock_cfg(7, DeviceKind::KktEmulator);
        let cancelled =
            tokio::time::timeout(Duration::from_millis(400), h.mgr.upsert_device(replacement))
                .await;
        assert!(
            cancelled.is_err(),
            "замена должна была ждать остановки актора: {cancelled:?}"
        );
        // Команда завершилась — актор берётся за остановку уже после отмены запроса.
        gate.notify_one();
        let _ = reply_rx.await;
        let mgr = Arc::clone(&h.mgr);
        let replaced = wait_until(
            || {
                mgr.actors
                    .get(&7)
                    .is_some_and(|a| a.config.kind == DeviceKind::KktEmulator && !a.tx.is_closed())
            },
            5,
        )
        .await;
        assert!(
            replaced,
            "после отмены запроса слот 7 остался без устройства"
        );
        let cfg = h.mgr.config_snapshot().await;
        assert!(
            cfg.devices
                .iter()
                .any(|d| d.num_device == 7 && d.kind == DeviceKind::KktEmulator),
            "конфигурация не соответствует запущенному устройству"
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }

    // Ревью 22 п.1: отмена ручного /api/discover (тайм-аут или обрыв HTTP-запроса) во время
    // перепривязки устройства не прерывает замену актора: после остановки прежнего новый
    // всё равно запускается.
    #[tokio::test]
    async fn cancelled_discovery_rebind_still_replaces_actor() -> Result<()> {
        let gate = Arc::new(tokio::sync::Notify::new());
        let h = harness(7, DeviceKind::SberbankPilot, Some(Arc::clone(&gate)))?;
        {
            let mut existing = mock_cfg(7, DeviceKind::SberbankPilot);
            existing.hardware_id = Some("test:rebind-7".into());
            existing.auto_managed = true;
            h.mgr.config.write().await.devices = vec![existing];
        }
        let tx = h
            .mgr
            .actors
            .get(&7)
            .map(|a| a.tx.clone())
            .ok_or_else(|| OpenKkmError::Internal("нет актора".into()))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let busy_cmd = request(serde_json::json!({"Command":"GetDataKKT","NumDevice":7}))?;
        tx.send(ActorMsg::Execute {
            request: Box::new(busy_cmd),
            reply: reply_tx,
        })
        .await
        .map_err(|_| OpenKkmError::Internal("актор закрыт".into()))?;
        let found = vec![DiscoveredDevice {
            kind: DeviceKind::KktEmulator,
            display_name: "Эмулятор".into(),
            hardware_id: "test:rebind-7".into(),
            transport: TransportConfig::Tcp {
                host: "127.0.0.1".into(),
                port: 9,
                timeout_ms: 1000,
            },
            serial_number: None,
            terminal_id: None,
            mac_address: None,
            usb_vid_pid: None,
            firmware_version: None,
        }];
        let cancelled = tokio::time::timeout(
            Duration::from_millis(400),
            h.mgr.apply_discovered_devices(&found),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "перепривязка должна была ждать остановки актора: {cancelled:?}"
        );
        gate.notify_one();
        let _ = reply_rx.await;
        let mgr = Arc::clone(&h.mgr);
        let replaced = wait_until(
            || {
                mgr.actors
                    .get(&7)
                    .is_some_and(|a| a.config.kind == DeviceKind::KktEmulator && !a.tx.is_closed())
            },
            5,
        )
        .await;
        assert!(
            replaced,
            "после отмены поиска устройств слот 7 остался без устройства"
        );
        let cfg = h.mgr.config_snapshot().await;
        assert!(
            cfg.devices
                .iter()
                .any(|d| d.num_device == 7 && d.kind == DeviceKind::KktEmulator),
            "конфигурация не соответствует запущенному устройству"
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }

    /// Автозапуск в памяти: запись (значение «реестра» и файл запуска), журнал вызовов и
    /// отказ ОС по запросу.
    struct FakeAutostart {
        state: std::sync::Mutex<crate::autostart::AutostartSnapshot>,
        calls: std::sync::Mutex<Vec<&'static str>>,
        refuse: std::sync::atomic::AtomicBool,
    }

    /// Исходная запись, которую установил не этот экземпляр: другой путь и аргументы.
    const FOREIGN_TARGET: &str = r#"wscript.exe "C:\Users\cashier\OpenKKM\openkkm-autostart.vbs""#;

    impl FakeAutostart {
        fn new(enabled: bool) -> Arc<Self> {
            Arc::new(Self {
                state: std::sync::Mutex::new(crate::autostart::AutostartSnapshot {
                    entry: enabled.then(|| FOREIGN_TARGET.to_string()),
                    file: enabled.then(|| b"--config C:\\old\\openkkm.toml".to_vec()),
                    systemd_enabled: None,
                    launches: enabled,
                    disabled_by_windows: false,
                }),
                calls: std::sync::Mutex::new(Vec::new()),
                refuse: std::sync::atomic::AtomicBool::new(false),
            })
        }
        fn refusing(enabled: bool) -> Arc<Self> {
            let fake = Self::new(enabled);
            fake.refuse.store(true, Ordering::SeqCst);
            fake
        }
        fn log(&self, call: &'static str) {
            if let Ok(mut c) = self.calls.lock() {
                c.push(call);
            }
        }
        fn state(&self) -> crate::autostart::AutostartSnapshot {
            self.state.lock().map(|s| s.clone()).unwrap_or_default()
        }
        fn set(
            &self,
            call: &'static str,
            entry: Option<String>,
        ) -> Result<crate::autostart::AutostartStatus> {
            self.log(call);
            if let Ok(mut s) = self.state.lock() {
                // Отказ ОС после частичного изменения: файл запуска уже перезаписан.
                s.file = entry.as_ref().map(|e| e.as_bytes().to_vec());
                if self.refuse.load(Ordering::SeqCst) {
                    return Err(OpenKkmError::Storage("Отказано в доступе".into()));
                }
                s.launches = entry.is_some();
                s.entry = entry;
            }
            let state = self.state();
            Ok(crate::autostart::AutostartStatus {
                enabled: state.entry.is_some(),
                method: "тест".into(),
                target: state.entry.unwrap_or_default(),
                problem: None,
            })
        }
        fn is_enabled(&self) -> bool {
            self.state().entry.is_some()
        }
    }

    impl crate::autostart::AutostartOps for FakeAutostart {
        fn enable(
            &self,
            config: Option<&std::path::Path>,
        ) -> Result<crate::autostart::AutostartStatus> {
            let target = format!(
                "wscript.exe \"новый.vbs\" {}",
                config.map(|p| p.display().to_string()).unwrap_or_default()
            );
            self.set("enable", Some(target))
        }
        fn disable(&self) -> Result<crate::autostart::AutostartStatus> {
            self.set("disable", None)
        }
        fn snapshot(&self) -> Result<crate::autostart::AutostartSnapshot> {
            Ok(self.state())
        }
        fn restore(&self, snapshot: &crate::autostart::AutostartSnapshot) -> Result<()> {
            self.log("restore");
            if let Ok(mut s) = self.state.lock() {
                *s = snapshot.clone();
            }
            Ok(())
        }
    }

    // Ревью: `autostart off` из командной строки сохранял auto_start = false, а работающий
    // сервер при следующем сохранении любой настройки записывал целиком снимок из памяти
    // со старым auto_start = true. Теперь сохраняются только изменённые поля.
    #[tokio::test]
    async fn cli_autostart_change_survives_server_save() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-cfg-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let cfg_path = dir.join("openkkm.toml");
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.server.auto_start = true;
        cfg.telemetry.enabled = false;
        cfg.telemetry.endpoint.clear();
        cfg.devices.clear();
        cfg.save(&cfg_path)?;
        let mgr = DeviceManager::new(cfg, Some(cfg_path.clone()))?;
        // `autostart off` из командной строки — в обход работающего сервера.
        let fake = FakeAutostart::new(true);
        crate::autostart::change_autostart_in_config(fake.as_ref(), &cfg_path, false)?;
        assert!(!AppConfig::load_or_default(&cfg_path)?.server.auto_start);

        mgr.set_telemetry_settings(false, Some(true), Some("Тверь".into()))
            .await?;
        mgr.set_telemetry_enabled(true).await?;
        mgr.mark_onboarding_completed().await?;
        let saved = AppConfig::load_or_default(&cfg_path)?;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(saved.telemetry.enabled, "изменение телеметрии не сохранено");
        assert!(saved.telemetry.verbose_diagnostics);
        assert_eq!(saved.telemetry.diagnostic_label, "Тверь");
        assert!(saved.server.onboarding_completed);
        assert!(
            !saved.server.auto_start,
            "сервер перезаписал auto_start, изменённый из командной строки"
        );
        Ok(())
    }

    // Ревью: сохранение сравнивало кандидата со снимком в памяти. CLI включил auto_start
    // в файле, а сервер (в памяти auto_start = false) выставляет false: значение совпадало
    // со снимком, поле пропускалось, и на диске оставалось true. Явно заданное операцией
    // поле теперь записывается всегда.
    #[tokio::test]
    async fn explicit_autostart_off_overrides_external_on() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("openkkm-cfg-explicit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let cfg_path = dir.join("openkkm.toml");
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.server.auto_start = false;
        cfg.telemetry.enabled = false;
        cfg.devices.clear();
        cfg.save(&cfg_path)?;
        let fake = FakeAutostart::new(false);
        let mgr = DeviceManager::new(cfg, Some(cfg_path.clone()))?;
        mgr.set_autostart_ops(fake.clone());
        // CLI включил auto_start в файле в обход сервера (автозапуск в ОС не включён).
        let mut external = AppConfig::load_or_default(&cfg_path)?;
        external.server.auto_start = true;
        external.server.auth_user = "из-cli".into();
        external.save(&cfg_path)?;

        mgr.set_autostart_enabled(false).await?;
        let saved = AppConfig::load_or_default(&cfg_path)?;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !saved.server.auto_start,
            "auto_start = false не записан: на диске осталось значение из CLI"
        );
        assert_eq!(
            saved.server.auth_user, "из-cli",
            "внешнее изменение затёрто"
        );
        assert!(!mgr.config.read().await.server.auto_start);
        Ok(())
    }

    // Ревью: изменение автозапуска отдельным HTTP-запросом было отменяемым — при обрыве
    // соединения после изменения в ОС сохранение конфигурации и откат пропускались
    // (автозапуск включён, а в конфигурации auto_start = false). Теперь операция
    // выполняется отвязанной задачей и завершается и после отмены вызывающего future.
    #[tokio::test]
    async fn cancelled_autostart_change_still_saves_config() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-autostart-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let cfg_path = dir.join("openkkm.toml");
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.server.auto_start = false;
        cfg.telemetry.enabled = false;
        cfg.devices.clear();
        let fake = FakeAutostart::new(false);
        let mgr = DeviceManager::new(cfg, Some(cfg_path.clone()))?;
        mgr.set_autostart_ops(fake.clone());
        // Сохранение конфигурации ждёт блокировку: вызывающий future отменяется после
        // изменения автозапуска в ОС, но до сохранения.
        let guard = mgr.config.write().await;
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            mgr.set_autostart_enabled(true),
        )
        .await;
        assert!(cancelled.is_err(), "операция должна была ждать сохранения");
        assert!(fake.is_enabled());
        drop(guard);
        let mut saved = false;
        for _ in 0..100 {
            if mgr.config.read().await.server.auto_start {
                saved = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(saved, "после отмены запроса конфигурация не сохранена");
        let on_disk = AppConfig::load_or_default(&cfg_path)?;
        assert!(on_disk.server.auto_start);
        assert!(fake.is_enabled());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    // Ревью: при ошибке сохранения откат автозапуска ставил состояние, противоположное
    // запрошенному, а не исходное: включённый автозапуск после повторного «включить» и
    // сбоя записи конфигурации оказывался выключен. Ревью 2: откат восстанавливал только
    // флаг — включённый автозапуск указывал уже на другой путь и аргументы; теперь
    // возвращается исходная запись целиком.
    #[tokio::test]
    async fn autostart_revert_restores_original_state() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-autostart-{}", uuid::Uuid::new_v4()));
        let cfg_path = dir.join("openkkm.toml");
        // Путь конфигурации — каталог: сохранение завершится ошибкой.
        std::fs::create_dir_all(&cfg_path).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        cfg.devices.clear();
        for (original, requested) in [(true, true), (false, false), (true, false), (false, true)] {
            let fake = FakeAutostart::new(original);
            let before = fake.state();
            let mgr = DeviceManager::new(cfg.clone(), Some(cfg_path.clone()))?;
            mgr.set_autostart_ops(fake.clone());
            assert!(mgr.set_autostart_enabled(requested).await.is_err());
            assert_eq!(
                fake.is_enabled(),
                original,
                "исходное {original}, запрошено {requested}"
            );
            assert_eq!(
                fake.state(),
                before,
                "запись автозапуска не восстановлена целиком: исходное {original}, \
                 запрошено {requested}"
            );
            // Мастер откатывает так же.
            assert!(mgr
                .apply_wizard_system(requested, true, false)
                .await
                .is_err());
            assert_eq!(fake.state(), before, "мастер: исходное {original}");
        }
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    // Ревью: мастер сообщал успех, когда ОС отказала изменить автозапуск (ошибка — только
    // в журнал), а `auto_start` сохранялся в конфигурации. Теперь — ошибка, конфигурация
    // не меняется, частичное изменение автозапуска откатывается.
    #[tokio::test]
    async fn wizard_reports_autostart_refusal_and_keeps_config() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-autostart-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let cfg_path = dir.join("openkkm.toml");
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        cfg.updater.enabled = true;
        cfg.devices.clear();
        for original in [false, true] {
            cfg.server.auto_start = original;
            cfg.save(&cfg_path)?;
            let fake = FakeAutostart::refusing(original);
            let before = fake.state();
            let mgr = DeviceManager::new(cfg.clone(), Some(cfg_path.clone()))?;
            mgr.set_autostart_ops(fake.clone());
            let err = mgr
                .apply_wizard_system(!original, false, false)
                .await
                .err()
                .map(|e| e.to_string())
                .ok_or_else(|| OpenKkmError::Internal("мастер сообщил успех".into()))?;
            assert!(err.contains("автозапуск"), "{err}");
            assert_eq!(fake.state(), before, "частичное изменение не откачено");
            let saved = AppConfig::load_or_default(&cfg_path)?;
            assert_eq!(saved.server.auto_start, original);
            assert!(saved.updater.enabled, "настройки шага сохранены частично");
            assert_eq!(mgr.config_snapshot().await.server.auto_start, original);
            // Отдельный переключатель автозапуска — так же.
            assert!(mgr.set_autostart_enabled(!original).await.is_err());
            assert_eq!(fake.state(), before);
            assert_eq!(
                AppConfig::load_or_default(&cfg_path)?.server.auto_start,
                original
            );
        }
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    // Ревью 22 п.6: на Windows запись HKCU Run без VBS-скрипта (или со скриптом без
    // исполняемого файла) считалась включённым автозапуском. Теперь это «отключён», и
    // включение восстанавливает запись.
    #[test]
    fn windows_run_entry_without_launcher_is_not_active() {
        let broken = crate::autostart::AutostartSnapshot {
            entry: Some(FOREIGN_TARGET.into()),
            file: None,
            systemd_enabled: None,
            launches: false,
            disabled_by_windows: false,
        };
        assert!(!autostart_active_on(&broken, true));
        let intact = crate::autostart::AutostartSnapshot {
            launches: true,
            ..broken.clone()
        };
        assert!(autostart_active_on(&intact, true));
        let switched_off = crate::autostart::AutostartSnapshot {
            disabled_by_windows: true,
            ..intact
        };
        assert!(!autostart_active_on(&switched_off, true));
        // Linux: по-прежнему по файлу XDG Autostart или юниту systemd.
        assert!(!autostart_active_on(&broken, false));
    }

    // Выключение при неисправной записи удаляет её, а не завершается как «уже выключено»:
    // иначе окно с ошибкой при входе в Windows осталось бы. Исправную запись, отключённую в
    // Диспетчере задач, сохранение мастера без изменений не трогает.
    #[tokio::test]
    async fn turning_off_drops_broken_entry_and_keeps_one_disabled_by_windows() -> Result<()> {
        for (launches, disabled_by_windows, expected) in
            [(false, false, vec!["disable"]), (true, true, Vec::new())]
        {
            let (dir, cfg) = autostart_test_config("autostart-drop")?;
            let cfg_path = dir.join("openkkm.toml");
            cfg.save(&cfg_path)?;
            let fake = FakeAutostart::new(true);
            if let Ok(mut s) = fake.state.lock() {
                s.file = None;
                s.launches = launches;
                s.disabled_by_windows = disabled_by_windows;
            }
            let mgr = DeviceManager::new(cfg, Some(cfg_path.clone()))?;
            mgr.set_autostart_ops(fake.clone());
            assert!(!mgr.autostart_actual()?);
            mgr.apply_wizard_system(false, true, false).await?;
            let calls = fake.calls.lock().map(|c| c.clone()).unwrap_or_default();
            assert_eq!(calls, expected);
            assert_eq!(fake.is_enabled(), launches, "запись: {:?}", fake.state());
            // Повторное выключение ничего не меняет, но ответ называет запрет Windows.
            let status = mgr.set_autostart_enabled(false).await?;
            assert!(!status.enabled);
            let blocked = crate::autostart::AutostartProblem::DisabledByWindows;
            assert_eq!(status.problem, disabled_by_windows.then_some(blocked));
            let repeated = fake.calls.lock().map(|c| c.clone()).unwrap_or_default();
            assert_eq!(repeated, expected);
            assert!(!AppConfig::load_or_default(&cfg_path)?.server.auto_start);
            let _ = std::fs::remove_dir_all(dir);
        }
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn enabling_repairs_run_entry_whose_vbs_is_missing() -> Result<()> {
        let (dir, cfg) = autostart_test_config("autostart-repair")?;
        let cfg_path = dir.join("openkkm.toml");
        cfg.save(&cfg_path)?;
        let fake = FakeAutostart::new(true);
        if let Ok(mut s) = fake.state.lock() {
            // VBS удалён: запись Run осталась, но ничего не запустит.
            s.file = None;
            s.launches = false;
        }
        let mgr = DeviceManager::new(cfg, Some(cfg_path.clone()))?;
        mgr.set_autostart_ops(fake.clone());
        assert!(
            !mgr.autostart_actual()?,
            "повреждённая запись показана включённой"
        );
        let status = mgr.set_autostart_enabled(true).await?;
        assert!(status.enabled);
        let calls = fake.calls.lock().map(|c| c.clone()).unwrap_or_default();
        assert!(
            calls.contains(&"enable"),
            "запись не восстановлена: {calls:?}"
        );
        assert!(mgr.autostart_actual()?);
        assert!(AppConfig::load_or_default(&cfg_path)?.server.auto_start);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    fn autostart_test_config(tag: &str) -> Result<(std::path::PathBuf, AppConfig)> {
        let dir = std::env::temp_dir().join(format!("openkkm-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.server.auto_start = false;
        cfg.telemetry.enabled = false;
        cfg.updater.enabled = false;
        cfg.devices.clear();
        Ok((dir, cfg))
    }

    // Ревью: на Linux штатная установка включает юнит systemd, а в конфигурации
    // `auto_start = false`. Мастер показывал флаг конфигурации и при сохранении без
    // изменений выполнял `systemctl disable` от непривилегированной службы — отказ ОС, и
    // остальные настройки шага не сохранялись. Теперь мастер показывает состояние ОС и
    // меняет автозапуск, только если запрошено не то, что уже есть.
    #[tokio::test]
    async fn wizard_shows_os_autostart_and_does_not_touch_it_without_change() -> Result<()> {
        use tower::ServiceExt;
        let (dir, cfg) = autostart_test_config("autostart-same")?;
        let cfg_path = dir.join("openkkm.toml");
        cfg.save(&cfg_path)?;
        // Автозапуск в ОС включён, изменить его служба не может.
        let fake = FakeAutostart::refusing(true);
        let before = fake.state();
        let mgr = DeviceManager::new(cfg.clone(), Some(cfg_path.clone()))?;
        mgr.set_autostart_ops(fake.clone());
        let app = crate::http::build_router(crate::http::AppState {
            manager: Arc::clone(&mgr),
            updater: crate::updater::AutoUpdater::new(cfg.updater.clone()),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: None,
        });
        let req = axum::http::Request::builder()
            .uri("/api/wizard/status")
            .body(axum::body::Body::empty())
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let resp = match app.oneshot(req).await {
            Ok(r) => r,
            Err(never) => match never {},
        };
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let status: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        assert_eq!(
            status["auto_start"], true,
            "мастер показал флаг конфигурации"
        );

        mgr.apply_wizard_system(true, true, false).await?;
        assert!(
            fake.calls.lock().map(|c| c.is_empty()).unwrap_or(false),
            "автозапуск в ОС изменялся без запроса"
        );
        assert_eq!(fake.state(), before);
        let saved = AppConfig::load_or_default(&cfg_path)?;
        assert!(
            saved.server.auto_start && saved.updater.enabled,
            "настройки не сохранены"
        );
        mgr.set_autostart_enabled(true).await?;
        assert!(fake.calls.lock().map(|c| c.is_empty()).unwrap_or(false));
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    // Ревью: снимок автозапуска и изменение ОС выполнялись до блокировки конфигурации —
    // параллельные включение и отключение перемешивали снимки, изменения ОС и откаты.
    // Теперь вся операция идёт под блокировкой автозапуска: второй запрос не трогает ОС,
    // пока первый не сохранил конфигурацию.
    #[tokio::test]
    async fn parallel_autostart_changes_are_serialized() -> Result<()> {
        let (dir, cfg) = autostart_test_config("autostart-race")?;
        let cfg_path = dir.join("openkkm.toml");
        let fake = FakeAutostart::new(false);
        let mgr = DeviceManager::new(cfg, Some(cfg_path.clone()))?;
        mgr.set_autostart_ops(fake.clone());
        let held = mgr.config.write().await;
        let on = tokio::spawn({
            let mgr = Arc::clone(&mgr);
            async move { mgr.set_autostart_enabled(true).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let off = tokio::spawn({
            let mgr = Arc::clone(&mgr);
            async move { mgr.set_autostart_enabled(false).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let calls = fake.calls.lock().map(|c| c.clone()).unwrap_or_default();
        assert_eq!(
            calls,
            vec!["enable"],
            "второй запрос изменил автозапуск, пока первый не сохранён"
        );
        drop(held);
        on.await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))??;
        off.await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))??;
        assert!(!fake.is_enabled());
        assert!(!AppConfig::load_or_default(&cfg_path)?.server.auto_start);
        assert!(!mgr.config_snapshot().await.server.auto_start);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    // Ревью: мастер сохранял updater.enabled, но работающее автообновление об этом не знало,
    // а последующее изменение интервала через API записывало прежнее enabled из снимка
    // автообновления. Конфигурация — единый источник истины для обоих путей.
    #[tokio::test]
    async fn wizard_updater_setting_reaches_running_updater_and_survives_interval_change(
    ) -> Result<()> {
        use tower::ServiceExt;
        let dir = std::env::temp_dir().join(format!("openkkm-upd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let cfg_path = dir.join("openkkm.toml");
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        cfg.updater.enabled = true;
        cfg.devices.clear();
        let mgr = DeviceManager::new(cfg.clone(), Some(cfg_path.clone()))?;
        mgr.set_autostart_ops(FakeAutostart::new(false));
        let updater = crate::updater::AutoUpdater::new(cfg.updater.clone());
        let app = crate::http::build_router(crate::http::AppState {
            manager: Arc::clone(&mgr),
            updater: Arc::clone(&updater),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: None,
        });
        let post = |uri: &str, body: serde_json::Value| {
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .map_err(|e| OpenKkmError::Internal(e.to_string()))
        };
        let resp = match app
            .clone()
            .oneshot(post(
                "/api/wizard/apply-system",
                serde_json::json!({"auto_start": false, "updater_enabled": false, "telemetry_enabled": false}),
            )?)
            .await
        {
            Ok(r) => r,
            Err(never) => match never {},
        };
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert!(!mgr.config_snapshot().await.updater.enabled);
        assert!(
            !updater.config_snapshot().await.enabled,
            "работающее автообновление не получило настройку мастера"
        );
        let resp = match app
            .oneshot(post(
                "/api/update/config",
                serde_json::json!({"auto_apply": false, "check_interval_hours": 12}),
            )?)
            .await
        {
            Ok(r) => r,
            Err(never) => match never {},
        };
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let saved = AppConfig::load_or_default(&cfg_path)?;
        assert!(!saved.updater.enabled, "интервал записал прежнее enabled");
        assert_eq!(saved.updater.check_interval_hours, 12);
        let running = updater.config_snapshot().await;
        assert!(!running.enabled);
        assert_eq!(running.check_interval_hours, 12);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    // Ревью 5 п.6: перенос устройства в стандартный слот — одна операция с откатом:
    // ошибка на втором шаге (здесь — сохранение конфигурации) не теряет исходное устройство.
    #[tokio::test]
    async fn failed_slot_normalization_keeps_original_device() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-norm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let mut cfg = AppConfig::default();
        cfg.server.allow_emulator = true;
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        let mut acq = mock_cfg(5, DeviceKind::SberbankPilot);
        acq.id_device = "sber-5".into();
        cfg.devices = vec![acq];
        // Путь конфигурации — каталог: сохранение завершится ошибкой.
        let mgr = DeviceManager::new(cfg, Some(dir.clone()))?;
        assert!(mgr.actors.contains_key(&5));
        let moved = mgr.normalize_standard_slots().await;
        assert_eq!(moved, 0);
        let snapshot = mgr.config_snapshot().await;
        assert!(
            snapshot.devices.iter().any(|d| d.num_device == 5),
            "исходное устройство пропало из конфигурации: {:?}",
            snapshot.devices
        );
        assert!(!snapshot.devices.iter().any(|d| d.num_device == 2));
        assert!(
            mgr.actors.get(&5).is_some_and(|a| !a.tx.is_closed()),
            "исходное устройство не запущено"
        );
        assert!(!mgr.actors.contains_key(&2));
        mgr.shutdown_all().await;
        drop(mgr);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    // Ревью 4 п.8: поток событий /api/events/stream завершается по сигналу остановки сервера,
    // иначе graceful shutdown не дошёл бы до остановки устройств.
    #[tokio::test]
    async fn sse_stream_ends_on_shutdown_signal() -> Result<()> {
        use tower::ServiceExt;
        let h = harness(7, DeviceKind::KktEmulator, None)?;
        let app = crate::http::build_router(crate::http::AppState {
            manager: Arc::clone(&h.mgr),
            updater: crate::updater::AutoUpdater::new(Default::default()),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: None,
        });
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/events/stream")
            .body(axum::body::Body::empty())
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let resp = match app.oneshot(req).await {
            Ok(r) => r,
            Err(never) => match never {},
        };
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = tokio::spawn(axum::body::to_bytes(resp.into_body(), 1 << 20));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!body.is_finished(), "поток событий завершился без сигнала");
        h.mgr.begin_shutdown();
        let ended = tokio::time::timeout(Duration::from_secs(3), body).await;
        assert!(
            matches!(ended, Ok(Ok(Ok(_)))),
            "поток событий не завершился по сигналу остановки"
        );
        h.mgr.shutdown_all().await;
        Ok(())
    }
}

#[cfg(test)]
mod alias_repeat_tests {
    use super::*;

    // Ревью: ожидание записи исходной команды A и регистрация псевдонима повтора B шли в
    // future HTTP-обработчика; обрыв соединения повтора отменял их до регистрации —
    // GetRezult(B) возвращал «не найдено», повтор с явным B запускал вторую операцию.
    #[tokio::test]
    async fn alias_registration_survives_handler_cancellation() -> Result<()> {
        let mut cfg = AppConfig::default();
        cfg.telemetry.enabled = false;
        cfg.server.allow_emulator = true;
        cfg.server.data_dir.clear();
        let mgr = DeviceManager::new(cfg, None)?;
        let fp = "fp-cancel".to_string();
        mgr.auto_ids.insert(
            fp.clone(),
            AutoIdSlot {
                id: "cmd-a".into(),
                at: std::time::Instant::now(),
                registered: false,
            },
        );
        let previous = CommandResponse::error(
            "RegisterCheck",
            "cmd-a",
            1,
            ExecuteStatus::Error,
            "Команда выполняется",
        );
        // Обработчик повтора отменяется, пока исходная команда ещё не записана в журнал.
        let handler = mgr.alias_repeat("cmd-b", &fp, previous);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), handler)
                .await
                .is_err(),
            "обработчик должен ждать записи исходной команды"
        );
        // Исходная команда записывается в журнал.
        let opts = BeginOptions {
            fingerprint: Some(fp.clone()),
            auto_id: true,
            legacy: Default::default(),
        };
        let begin = mgr
            .store
            .try_begin_with("cmd-a", "RegisterCheck", 1, opts.clone())
            .await?;
        assert!(begin.is_none());
        mgr.finish_auto_id_registration(&fp, "cmd-a", true);
        // Псевдоним регистрируется отвязанной задачей и после отмены обработчика.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mgr.store.get("cmd-b").is_none() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let rec = mgr.store.get("cmd-b").ok_or_else(|| {
            OpenKkmError::Internal("GetRezult(B) не находит исходную команду".into())
        })?;
        assert_eq!(rec.response.id_command, "cmd-a");
        // Повтор с явным IdCommand повтора — запись исходной команды, а не новая операция.
        let explicit = mgr
            .store
            .try_begin_with("cmd-b", "RegisterCheck", 1, opts)
            .await?;
        assert_eq!(
            explicit.map(|r| r.response.id_command).as_deref(),
            Some("cmd-a")
        );
        mgr.shutdown_all().await;
        Ok(())
    }
}

#[path = "sbp.rs"]
mod sbp;
