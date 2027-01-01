pub mod dto10;
pub mod marking_diag;
pub mod native_path;
pub mod protocol;

use async_trait::async_trait;
use base64::Engine;
use chrono::{Local, Utc};
use dto10::AtolDto10Session;
use openkkm_core::api::{
    AgentData, CommandRequest, CommandResponse, CounterEntry, ExecuteStatus, KktInfo,
    MarkingCodeValidationItem, PurveyorData, RegisterItem, UnitListItem, ValidationKktResult,
};
use openkkm_core::config::{AtolDeviceSettings, DeviceConfig};
use openkkm_core::driver::DeviceDriver;
use openkkm_core::marking::parse_marking_code;
use openkkm_core::marking_check::{self, CheckOutcome};
use openkkm_core::money;
use openkkm_core::reboot::{
    self, RebootSchedule, RebootVerdict, RebootWaiter, MANUAL_REBOOT_STEPS,
};
use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc, OnceLock,
};
use std::time::Duration;
use tokio::sync::Mutex;

/// Наибольшая длительность вызова ДТО 10 «статус + перезагрузка».
const REBOOT_CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// Тайм-аут одного запроса состояния ККТ при ожидании связи после перезагрузки.
const REBOOT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Проверка связи после перезагрузки не прошла из-за сбоя связи (перерыв связи), а не из-за
/// ответа ККТ с кодом ошибки: общие ошибки связи ([`OpenKkmError::is_link_failure`]) и коды
/// ДТО 10 «соединение не установлено», «нет связи», «порт занят», «порт недоступен».
fn reboot_link_failure(e: &OpenKkmError) -> bool {
    e.is_link_failure()
        || matches!(e, OpenKkmError::FiscalDevice { code, .. } if dto10::is_link_error_code(*code))
}

/// Код ошибки: сверка показала, что предыдущая операция пробита, новая не выполнялась.
pub const RECONCILED_PRINTED_CODE: i32 = -1001;
/// Код ошибки: ККТ ответила без реквизитов, номер ФД не изменился — чек не пробит.
pub const NOT_PRINTED_CODE: i32 = -1002;

enum Reconciled {
    /// Документ пробит: номер ФД вырос ровно на 1, реквизиты совпали с операцией.
    Printed(u64, Value),
    NotPrinted,
    /// Номер ФД изменился, но подтвердить, что это документ нашей операции, нельзя.
    /// Блокировка сохраняется до ручной сверки и ConfirmFiscalReconciled.
    Unverified {
        fd: u64,
        reason: String,
    },
}

/// Состояние ФН для сверки: номер последнего ФД и заводской номер ФН (если известен).
struct FnState {
    fd: u64,
    serial: Option<String>,
}

/// Неподтверждённая фискальная операция: тип задания и ожидаемая сумма документа.
#[derive(Debug, Clone)]
struct PendingOp {
    kind: String,
    total_kopecks: Option<i64>,
}

/// Сессия драйвера ККТ v10: вызовы выполняются в блокирующем потоке.
trait DtoSession: Send {
    fn is_opened(&self) -> bool;
    fn close(&self);
    fn process_json(&self, task: &Value) -> Result<Value>;
    /// Тип открытого чека из статуса ККТ (`LIBFPTR_RT_CLOSED` = 0 — чек закрыт).
    fn open_receipt_type(&self) -> Result<u32>;
    /// Перезагрузка ККТ (`libfptr_device_reboot`).
    fn device_reboot(&self) -> Result<()>;
}

impl DtoSession for AtolDto10Session {
    fn is_opened(&self) -> bool {
        AtolDto10Session::is_opened(self)
    }
    fn close(&self) {
        AtolDto10Session::close(self);
    }
    fn process_json(&self, task: &Value) -> Result<Value> {
        AtolDto10Session::process_json(self, task)
    }
    fn open_receipt_type(&self) -> Result<u32> {
        AtolDto10Session::open_receipt_type(self)
    }
    fn device_reboot(&self) -> Result<()> {
        AtolDto10Session::device_reboot(self)
    }
}

type DtoHandle = Arc<Mutex<Box<dyn DtoSession>>>;

enum AtolBackend {
    /// Isolated ATOL Driver v10 (`fptr10.dll` / `libfptr10.so`) running on a timeout-guarded blocking thread.
    Dto10(DtoHandle),
    /// Direct pure-Rust Atol Protocol v5 framing over `ByteTransport` (COM/TCP/Mock).
    Native(Box<dyn ByteTransport>),
}

/// ATOL Platform 5.0 driver supporting both isolated dynamic `fptr10` (for full USB-HID/CDC/COM/TCP
/// real-hardware compatibility on ATOL 55Ф / 22Ф / 30Ф / 77Ф / Sigma) and pure-Rust Protocol v5
/// framing for direct transports and fault-injection tests.
pub struct Atol5Driver {
    config: DeviceConfig,
    settings: AtolDeviceSettings,
    backend: AtolBackend,
    indeterminate_fiscal_op: AtomicBool,
    /// Номер последнего ФД перед неподтверждённой фискальной операцией.
    fd_before_pending: Option<u64>,
    /// Заводской номер ФН перед неподтверждённой операцией (если ККТ его сообщила).
    fn_serial_before_pending: Option<String>,
    /// Тип и сумма неподтверждённой операции — для сверки реквизитов последнего документа.
    pending_op: Option<PendingOp>,
    /// Номер ФД, пробитого неподтверждённой операцией (по результату сверки), и заводской
    /// номер ККТ, на которой он пробит. Сообщается только для той же ККТ.
    last_reconciled: Option<(Option<String>, u64)>,
    next_tid: u8,
    cached_info: KktInfo,
    /// Идёт ли блокирующий вызов DTO10. Сбрасывается только по завершении вызова DLL
    /// (тайм-аут ответа кассе вызов не прерывает).
    dll_busy: Arc<AtomicBool>,
    /// Блокировка ККТ, которой владеет текущая операция драйвера: каждый вызов DLL получает
    /// её копию и держит до своего фактического завершения (см. [`KktLease`]).
    kkt_hold: HoldSlot,
    /// Ключ транспорта в процессном реестре несверенных операций. `None` — драйвер не
    /// участвует в реестре (явный транспорт, тесты).
    ///
    /// Инвариант реестра: несверенная операция принадлежит конкретной ККТ (заводскому
    /// номеру); транспортный ключ — лишь подсказка, какая ККТ была на этом порту. Без
    /// подтверждённого в текущем соединении заводского номера ККТ драйвер с реестром не
    /// выполняет фискальных операций, не сверяет и не снимает блокировку.
    pending_key: Option<String>,
    /// Заводской номер ККТ, которой принадлежит несверенная операция в памяти драйвера.
    pending_serial: Option<String>,
    /// Заводской номер ККТ, подтверждённый в соединении поколения `epoch`. Действителен,
    /// только пока поколение соединения не изменилось (см. [`Self::current_kkt`]).
    session_kkt: Option<IdentifiedKkt>,
    /// Поколение соединения: увеличивается при каждом открытии, переподключении и закрытии
    /// порта и при ошибке транспорта. Подтверждённый заводской номер привязан к поколению:
    /// на том же порту после переподключения может оказаться другая ККТ.
    conn_epoch: u64,
    /// Идёт внешняя команда: при `close_port_after_command` порт держится открытым до её
    /// конца (идентификация ККТ, проверки и фискальное задание — в одном соединении).
    holding: bool,
    /// Заводской номер ККТ, ожидаемый текущей командой (KktNumber запроса или заводской
    /// номер из настроек устройства). Подключена другая ККТ — операция не выполняется.
    expected_kkt: Option<String>,
    /// График ожидания связи после перезагрузки ККТ (`RestartKKT`).
    reboot_schedule: RebootSchedule,
}

/// События соединения во время одного задания.
#[derive(Default)]
struct LinkEvents {
    /// Соединение открыто заново, переподключено или закрыто.
    reconnected: bool,
    /// Заводской номер ККТ, повторно подтверждённый в новом соединении перед повтором.
    reidentified: Option<String>,
}

/// Заводской номер ККТ, подтверждённый в соединении определённого поколения.
#[derive(Debug, Clone)]
struct IdentifiedKkt {
    serial: String,
    epoch: u64,
}

/// Несверенная фискальная операция ККТ — сохраняется в процессном реестре.
#[derive(Debug, Clone)]
struct PendingSnapshot {
    fd_before: Option<u64>,
    fn_serial_before: Option<String>,
    op: Option<PendingOp>,
}

/// Процессный реестр несверенных фискальных операций.
#[derive(Default)]
struct PendingRegistry {
    /// Несверенная операция по заводскому номеру ККТ — единственный источник блокировки.
    by_kkt: HashMap<String, PendingSnapshot>,
    /// Подсказка: транспорт → заводской номер ККТ с несверенной операцией на этом порту.
    hints: HashMap<String, String>,
}

fn pending_registry() -> std::sync::MutexGuard<'static, PendingRegistry> {
    static REGISTRY: OnceLock<std::sync::Mutex<PendingRegistry>> = OnceLock::new();
    match REGISTRY.get_or_init(Default::default).lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// Блокировка фискальных операций ККТ до ручной сверки (для диагностики, только чтение).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReconciliation {
    /// Заводской номер ККТ.
    pub kkt_serial: String,
    /// Тип неподтверждённого задания (если известен), без реквизитов документа.
    pub operation: Option<String>,
    /// Известен ли номер последнего ФД до операции (без него нужна ConfirmFiscalReconciled).
    pub fd_before_known: bool,
}

/// Текущие блокировки фискальных операций до сверки, по заводскому номеру ККТ.
pub fn pending_reconciliations() -> Vec<PendingReconciliation> {
    let reg = pending_registry();
    let mut out: Vec<PendingReconciliation> = reg
        .by_kkt
        .iter()
        .map(|(serial, snap)| PendingReconciliation {
            kkt_serial: serial.clone(),
            operation: snap.op.as_ref().map(|op| op.kind.clone()),
            fd_before_known: snap.fd_before.is_some(),
        })
        .collect();
    out.sort_by(|a, b| a.kkt_serial.cmp(&b.kkt_serial));
    out
}

/// Процессный реестр взаимного исключения фискальных операций по заводскому номеру ККТ:
/// несколько экземпляров драйвера одной ККТ (разные NumDevice, перенос порта) не выполняют
/// «проверка реестра → отправка → запись результата» одновременно.
fn kkt_lock(serial: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut g = match LOCKS.get_or_init(Default::default).lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    Arc::clone(g.entry(serial.to_string()).or_default())
}

/// Сколько фискальная операция ждёт завершения операции другого экземпляра драйвера той же
/// ККТ (сверх тайм-аута самой операции).
const KKT_LOCK_EXTRA_WAIT: Duration = Duration::from_secs(30);

/// `SessionState` «состояние смены неизвестно» (не прочитано из ККТ). Коды 1/2/3 —
/// закрыта/открыта/истекла; неизвестное состояние не считается закрытой сменой.
const SHIFT_UNKNOWN: u8 = 0;

/// Код `SessionState` по состоянию смены ККТ (`closed`/`opened`/`expired`).
fn shift_state_code(state: &str) -> u8 {
    match state {
        "closed" => 1,
        "opened" => 2,
        "expired" => 3,
        _ => SHIFT_UNKNOWN,
    }
}

/// Владение блокировкой ККТ по заводскому номеру. Блокировка освобождается, только когда
/// отпущены все копии: операцией драйвера и каждым вызовом DLL, начатым под ней. Вызов DLL
/// после тайм-аута ответа кассе продолжается и держит ККТ до своего фактического возврата —
/// другой экземпляр драйвера той же ККТ не сверит и не пробьёт документ, пока ККТ ещё
/// выполняет прежнее задание.
struct KktLease {
    serial: String,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

type KktHold = Arc<KktLease>;
type HoldSlot = Arc<std::sync::Mutex<Option<KktHold>>>;

fn lock_slot(slot: &HoldSlot) -> std::sync::MutexGuard<'_, Option<KktHold>> {
    match slot.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// Блокировка ККТ на время операции драйвера: при выходе из операции (в том числе при
/// отмене future) копия операции отпускается; копии незавершённых вызовов DLL остаются.
struct HoldScope {
    slot: HoldSlot,
}

impl Drop for HoldScope {
    fn drop(&mut self) {
        *lock_slot(&self.slot) = None;
    }
}

/// Процессный реестр ККТ, на которых вызов DLL продолжается после тайм-аута ответа:
/// заводской номер → число таких вызовов.
fn abandoned_calls() -> std::sync::MutexGuard<'static, HashMap<String, usize>> {
    static CALLS: OnceLock<std::sync::Mutex<HashMap<String, usize>>> = OnceLock::new();
    match CALLS.get_or_init(Default::default).lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// Продолжается ли на ККТ `serial` вызов DLL, брошенный по тайм-ауту.
fn kkt_call_abandoned(serial: &str) -> bool {
    abandoned_calls().get(serial).is_some_and(|n| *n > 0)
}

/// Состояние одного вызова DLL: завершён ли он и брошен ли по тайм-ауту.
#[derive(Default)]
struct CallState {
    done: bool,
    abandoned: bool,
}

fn lock_state(state: &std::sync::Mutex<CallState>) -> std::sync::MutexGuard<'_, CallState> {
    match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// Снимает признак «идёт вызов DLL» до освобождения сессии — и при завершении вызова, и
/// если задача так и не была запущена (отмена до старта). Блокировка ККТ (`hold`)
/// отпускается вместе с сессией — только после возврата DLL.
struct DllCallGuard<G> {
    busy: Arc<AtomicBool>,
    state: Arc<std::sync::Mutex<CallState>>,
    _session: G,
    hold: Option<KktHold>,
}

impl<G> Drop for DllCallGuard<G> {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::SeqCst);
        let mut st = lock_state(&self.state);
        st.done = true;
        if st.abandoned {
            if let Some(hold) = &self.hold {
                let mut calls = abandoned_calls();
                if let Some(n) = calls.get_mut(&hold.serial) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        calls.remove(&hold.serial);
                    }
                }
            }
        }
    }
}

impl Atol5Driver {
    /// Create a driver backed by an explicit `ByteTransport` (used for pure-Rust protocol & mock tests).
    pub fn new(config: DeviceConfig, transport: Box<dyn ByteTransport>) -> Self {
        Self::build(config, AtolBackend::Native(transport), None)
    }

    /// Драйвер с явным транспортом, разделяющий блокировку несверенной операции с другими
    /// экземплярами драйвера для того же устройства (реестр процесса).
    pub fn new_shared(config: DeviceConfig, transport: Box<dyn ByteTransport>) -> Self {
        let key = Self::device_key(&config);
        Self::build(config, AtolBackend::Native(transport), Some(key))
    }

    fn build(config: DeviceConfig, backend: AtolBackend, pending_key: Option<String>) -> Self {
        let settings = config.atol.clone().unwrap_or_default();
        let cached_info = Self::initial_info(&settings);
        let mut drv = Self {
            config,
            settings,
            backend,
            indeterminate_fiscal_op: AtomicBool::new(false),
            fd_before_pending: None,
            fn_serial_before_pending: None,
            pending_op: None,
            last_reconciled: None,
            next_tid: Self::next_initial_tid(),
            cached_info,
            dll_busy: Arc::new(AtomicBool::new(false)),
            kkt_hold: HoldSlot::default(),
            pending_key,
            pending_serial: None,
            session_kkt: None,
            conn_epoch: 0,
            holding: false,
            expected_kkt: None,
            reboot_schedule: RebootSchedule::VENDOR,
        };
        // Подсказка по транспорту блокирует операции до определения ККТ; после получения
        // заводского номера запись другой ККТ к этой не применяется.
        if let Some(key) = drv.pending_key.clone() {
            let hinted = {
                let g = pending_registry();
                g.hints
                    .get(&key)
                    .and_then(|sn| g.by_kkt.get(sn).map(|s| (sn.clone(), s.clone())))
            };
            if let Some((serial, snap)) = hinted {
                tracing::warn!(
                    key,
                    kkt = serial,
                    "АТОЛ: на этом порту была ККТ с несверенной фискальной операцией — операции \
                     заблокированы до определения ККТ"
                );
                drv.apply_snapshot(serial, snap);
            }
        }
        drv
    }

    /// Ключ устройства в реестре: транспорт (для виртуального — с идентификатором устройства).
    fn device_key(config: &DeviceConfig) -> String {
        let transport = serde_json::to_string(&config.transport).unwrap_or_default();
        match config.transport {
            openkkm_core::TransportConfig::Virtual => {
                format!("atol:{}:{transport}", config.id_device)
            }
            _ => format!("atol:{transport}"),
        }
    }

    /// Применяет несверенную операцию ККТ `serial` из реестра к памяти драйвера.
    fn apply_snapshot(&mut self, serial: String, snap: PendingSnapshot) {
        self.fd_before_pending = snap.fd_before;
        self.fn_serial_before_pending = snap.fn_serial_before;
        self.pending_op = snap.op;
        self.pending_serial = Some(serial);
        self.indeterminate_fiscal_op.store(true, Ordering::SeqCst);
    }

    /// Снимает несверенную операцию только из памяти драйвера (реестр не меняется).
    fn forget_local_pending(&mut self) {
        self.indeterminate_fiscal_op.store(false, Ordering::SeqCst);
        self.fd_before_pending = None;
        self.fn_serial_before_pending = None;
        self.pending_op = None;
        self.pending_serial = None;
    }

    /// Соединение открыто заново, переподключено, закрыто или прервано: начинается новое
    /// поколение соединения. На том же порту может оказаться другая ККТ — её заводской номер
    /// нужно подтвердить заново.
    fn connection_changed(&mut self) {
        self.conn_epoch = self.conn_epoch.wrapping_add(1);
        self.session_kkt = None;
    }

    /// Заводской номер ККТ, подтверждённый в текущем соединении (поколение не изменилось).
    fn current_kkt(&self) -> Option<&str> {
        self.session_kkt
            .as_ref()
            .filter(|id| id.epoch == self.conn_epoch)
            .map(|id| id.serial.as_str())
    }

    /// Ожидаемый заводской номер ККТ: KktNumber запроса, иначе заводской номер из настроек
    /// устройства (аппаратный идентификатор `atol:<номер>`, если он не временный).
    fn expected_kkt_of(config: &DeviceConfig, request: Option<&CommandRequest>) -> Option<String> {
        let requested = request
            .and_then(|r| r.kkt_number.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(sn) = requested {
            return Some(sn.to_string());
        }
        let hw = config.hardware_id.as_deref()?.trim();
        let sn = hw.strip_prefix("atol:")?.trim();
        let provisional = sn.is_empty()
            || sn.contains("://")
            || sn.starts_with("serial:")
            || sn.starts_with("tcp:")
            || sn == "usb-auto";
        (!provisional).then(|| sn.to_string())
    }

    /// Сохраняет несверенную операцию в реестре процесса под заводским номером ККТ-владельца
    /// и ставит подсказку для транспорта.
    fn publish_pending(&self) {
        let (Some(key), Some(serial)) = (&self.pending_key, &self.pending_serial) else {
            return;
        };
        let mut g = pending_registry();
        g.by_kkt.insert(
            serial.clone(),
            PendingSnapshot {
                fd_before: self.fd_before_pending,
                fn_serial_before: self.fn_serial_before_pending.clone(),
                op: self.pending_op.clone(),
            },
        );
        g.hints.insert(key.clone(), serial.clone());
    }

    /// Запоминает заводской номер ККТ текущего соединения и сверяет его с реестром.
    /// Несверенная операция в памяти, принадлежащая другой ККТ (подсказка по транспорту),
    /// к этой ККТ не применяется и из реестра не снимается.
    fn learn_kkt_serial(&mut self, serial: &str) {
        let serial = serial.trim();
        if serial.is_empty() {
            return;
        }
        self.cached_info.kkt_number = serial.to_string();
        self.session_kkt = Some(IdentifiedKkt {
            serial: serial.to_string(),
            epoch: self.conn_epoch,
        });
        // Сообщение о сверке относится к ККТ, на которой она выполнена.
        if self
            .last_reconciled
            .as_ref()
            .is_some_and(|(owner, _)| owner.as_deref().is_some_and(|o| o != serial))
        {
            self.last_reconciled = None;
        }
        let Some(key) = self.pending_key.clone() else {
            return;
        };
        if self.indeterminate_fiscal_op.load(Ordering::SeqCst) {
            match self.pending_serial.as_deref() {
                Some(owner) if owner == serial => return,
                Some(owner) => {
                    tracing::warn!(
                        kkt = serial,
                        other = owner,
                        "АТОЛ: несверенная операция по подсказке транспорта принадлежит другой ККТ — к этой ККТ не применяется"
                    );
                    self.forget_local_pending();
                }
                None => {
                    // Операция без владельца (не должна возникать в режиме реестра) —
                    // считается операцией этой ККТ: блокировка сохраняется.
                    self.pending_serial = Some(serial.to_string());
                    self.publish_pending();
                    return;
                }
            }
        }
        let mut g = pending_registry();
        if let Some(snap) = g.by_kkt.get(serial).cloned() {
            g.hints.insert(key.clone(), serial.to_string());
            drop(g);
            tracing::warn!(
                key,
                kkt = serial,
                "АТОЛ: восстановлена несверенная фискальная операция этой ККТ"
            );
            self.apply_snapshot(serial.to_string(), snap);
        } else if g.hints.get(&key).is_some_and(|sn| sn != serial) {
            // Подсказка устарела: на порту другая ККТ. Запись прежней ККТ остаётся в реестре.
            g.hints.remove(&key);
        }
    }

    /// Состояние несверенной операции ККТ `serial` читается из реестра процесса заново (без
    /// кеша памяти драйвера): её мог записать или сверить другой экземпляр драйвера этой ККТ.
    /// Вызывается под блокировкой ККТ ([`Self::hold_kkt`]).
    fn refresh_pending_from_registry(&mut self, serial: &str) {
        if self.pending_key.is_none() {
            return;
        }
        let snap = pending_registry().by_kkt.get(serial).cloned();
        match snap {
            Some(snap) => self.apply_snapshot(serial.to_string(), snap),
            None if self.pending_serial.as_deref() == Some(serial) => {
                // Операция сверена другим экземпляром драйвера этой ККТ.
                self.forget_local_pending();
            }
            None => {}
        }
    }

    /// ККТ занята вызовом DLL, который продолжается после тайм-аута ответа.
    fn kkt_stuck(serial: &str) -> OpenKkmError {
        OpenKkmError::DeviceInactive(format!(
            "АТОЛ: ККТ №{serial} занята незавершённой операцией (вызов драйвера ККТ после \
             тайм-аута ещё не завершился) — сверка и новая фискальная операция не выполнялись. \
             Дождитесь завершения операции и повторите"
        ))
    }

    /// Блокировка ККТ `serial` в процессе: фискальная операция, сверка и снятие блокировки
    /// выполняются от проверки реестра до записи результата без участия других экземпляров
    /// драйвера той же ККТ. Единственный способ взять блокировку ККТ: она становится
    /// доступна вызовам DLL этой операции (каждый держит свою копию до фактического
    /// возврата, брошенный по тайм-ауту вызов отмечается в реестре зависших).
    async fn hold_kkt(slot: &HoldSlot, serial: &str, wait: Duration) -> Result<HoldScope> {
        if kkt_call_abandoned(serial) {
            return Err(Self::kkt_stuck(serial));
        }
        let lock = kkt_lock(serial);
        let wait = wait.saturating_add(KKT_LOCK_EXTRA_WAIT);
        let guard = tokio::time::timeout(wait, lock.lock_owned())
            .await
            .map_err(|_| {
                if kkt_call_abandoned(serial) {
                    return Self::kkt_stuck(serial);
                }
                OpenKkmError::DeviceInactive(format!(
                    "АТОЛ: ККТ №{serial} занята операцией другого подключения — фискальная \
                     операция не выполнялась. Повторите позже"
                ))
            })?;
        *lock_slot(slot) = Some(Arc::new(KktLease {
            serial: serial.to_string(),
            _guard: guard,
        }));
        Ok(HoldScope {
            slot: Arc::clone(slot),
        })
    }

    /// Перед фискальной операцией, сверкой или снятием блокировки драйвер с реестром (или
    /// команда с ожидаемым заводским номером) должен знать заводской номер ККТ текущего
    /// соединения. Номер запрашивается у ККТ; не получен или не совпал с ожидаемым —
    /// операция не выполняется. Возвращает номер ККТ (`None` — драйвер не участвует в
    /// реестре и номер не ожидается).
    async fn ensure_kkt_identified(&mut self) -> Result<Option<String>> {
        if self.pending_key.is_none() && self.expected_kkt.is_none() {
            return Ok(None);
        }
        let serial = match self.current_kkt() {
            Some(sn) => Some(sn.to_string()),
            None => self.identify_connection().await,
        };
        let Some(serial) = serial else {
            return Err(OpenKkmError::DeviceInactive(
                "АТОЛ: не удалось определить ККТ (заводской номер не получен) — фискальная \
                 операция не выполнялась. Проверьте связь с ККТ и повторите"
                    .into(),
            ));
        };
        if let Some(expected) = self.expected_kkt.as_deref() {
            if expected != serial {
                return Err(OpenKkmError::DeviceInactive(format!(
                    "АТОЛ: подключена ККТ с заводским номером {serial}, а ожидается {expected} — \
                     фискальная операция не выполнялась. Проверьте подключение ККТ"
                )));
            }
        }
        Ok(Some(serial))
    }

    /// Запрашивает у ККТ текущего соединения заводской номер и запоминает его.
    async fn identify_connection(&mut self) -> Option<String> {
        for (kind, secs) in [("getDeviceInfo", 5), ("getDeviceStatus", 10)] {
            if let Ok(reply) = self
                .dispatch_json(&json!({ "type": kind }), Duration::from_secs(secs))
                .await
            {
                if let Some(sn) = Self::serial_of(&reply) {
                    self.learn_kkt_serial(&sn);
                    if let Some(sn) = self.current_kkt() {
                        return Some(sn.to_string());
                    }
                }
            }
        }
        None
    }

    /// ККТ-владелец операции подтверждена в текущем соединении. После переподключения
    /// (например, DLL закрыла сессию после ошибки «смена закрыта») ККТ определяется заново:
    /// та же ККТ — операция продолжается, другая или не определена — не выполняется.
    async fn confirm_owner(&mut self, owner: &str) -> Result<()> {
        if self.current_kkt() == Some(owner) {
            return Ok(());
        }
        match self.identify_connection().await {
            Some(sn) if sn == owner => Ok(()),
            Some(sn) => Err(OpenKkmError::DeviceInactive(format!(
                "АТОЛ: после переподключения к порту подключена ККТ №{sn}, а операция начата на \
                 ККТ №{owner} — фискальная операция не выполнялась. Проверьте подключение ККТ"
            ))),
            None => Err(OpenKkmError::DeviceInactive(format!(
                "АТОЛ: после переподключения не удалось подтвердить ККТ №{owner} (заводской номер \
                 не получен) — фискальная операция не выполнялась. Проверьте связь с ККТ и повторите"
            ))),
        }
    }

    /// Готовность к фискальной операции: ККТ определена, предыдущая операция сверена.
    /// Одна и та же проверка — перед оплатой по карте и перед отправкой документа в ККТ.
    async fn ensure_fiscal_ready(&mut self) -> Result<Option<String>> {
        let owner = self.ensure_kkt_identified().await?;
        let _hold = match owner.as_deref() {
            Some(sn) => Some(Self::hold_kkt(&self.kkt_hold, sn, Duration::ZERO).await?),
            None => None,
        };
        self.ensure_fiscal_ready_locked(owner.as_deref()).await?;
        Ok(owner)
    }

    /// Часть [`Self::ensure_fiscal_ready`] под уже взятой блокировкой ККТ `owner`: реестр
    /// перечитывается, предыдущая операция сверяется.
    async fn ensure_fiscal_ready_locked(&mut self, owner: Option<&str>) -> Result<()> {
        if let Some(sn) = owner {
            self.refresh_pending_from_registry(sn);
        }
        self.ensure_reconciled().await
    }

    /// Начало внешней команды. При `close_port_after_command` порт держится открытым до
    /// [`Self::end_command`]: идентификация ККТ, проверки и фискальное задание выполняются в
    /// одном соединении.
    async fn begin_command(&mut self, request: Option<&CommandRequest>) {
        if self.holding && self.settings.close_port_after_command {
            // Предыдущая команда прервана до завершения — её соединение закрывается.
            self.close_connection().await;
        }
        self.holding = true;
        self.expected_kkt = Self::expected_kkt_of(&self.config, request);
    }

    /// Конец внешней команды: при `close_port_after_command` порт закрывается.
    async fn end_command(&mut self) {
        self.holding = false;
        self.expected_kkt = None;
        if self.settings.close_port_after_command {
            self.close_connection().await;
        }
    }

    /// Закрывает соединение с ККТ (новое поколение соединения).
    async fn close_connection(&mut self) {
        self.connection_changed();
        match &mut self.backend {
            AtolBackend::Dto10(sess) => {
                let busy = Arc::clone(&self.dll_busy);
                let closed = Self::run_dto_call(sess, &busy, None, Duration::from_secs(5), |s| {
                    s.close();
                    Ok(Value::Null)
                })
                .await;
                if let Err(e) = closed {
                    tracing::warn!(%e, "АТОЛ: не удалось закрыть сессию DTO10 после команды");
                }
            }
            AtolBackend::Native(transport) => transport.disconnect().await,
        }
    }

    /// Заводской номер ККТ из ответа getDeviceStatus/getDeviceInfo.
    fn serial_of(reply: &Value) -> Option<String> {
        let root = reply.get("deviceInfo").unwrap_or(reply);
        root.get("serial")
            .or_else(|| root.get("serialNumber"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Create a driver automatically preferring dynamic `fptr10.dll` / `libfptr10.so` when installed
    /// on the host OS, with automatic fallback to pure-Rust transport.
    pub fn auto(config: DeviceConfig) -> Result<Self> {
        let settings = config.atol.clone().unwrap_or_default();
        if let Some(session) = AtolDto10Session::try_create(
            config.transport.clone(),
            settings.dto10_library_path.as_deref(),
        ) {
            let key = Self::device_key(&config);
            return Ok(Self::build(
                config,
                AtolBackend::Dto10(Arc::new(Mutex::new(Box::new(session)))),
                Some(key),
            ));
        }
        let transport = openkkm_transport::build_transport(&config.transport)?;
        Ok(Self::new_shared(config, transport))
    }

    fn initial_info(settings: &AtolDeviceSettings) -> KktInfo {
        KktInfo {
            ffd_version: settings.ffd_version.clone(),
            ffd_version_fn: settings.ffd_version.clone(),
            ffd_version_kkt: settings.ffd_version.clone(),
            tax_variant: settings.default_tax_variant.clone(),
            // Состояние смены неизвестно, пока не прочитано из ККТ (0 — не «закрыта»).
            session_state: SHIFT_UNKNOWN,
            firmware_version: "5.x".to_string(),
            ..Default::default()
        }
    }

    /// Задания, создающие фискальный документ или меняющие регистрацию/ФН: перед ними ККТ
    /// должна быть определена, а предыдущая операция — сверена.
    fn is_fiscal_kind(kind: &str) -> bool {
        Self::is_receipt_kind(kind)
            || matches!(
                kind,
                "openShift" | "closeShift" | "cashIn" | "cashOut" | "registration" | "fnChange"
            )
    }

    async fn run_json_task(&mut self, task: &Value, total_timeout: Duration) -> Result<Value> {
        let kind = task["type"].as_str().unwrap_or_default();
        if !Self::is_fiscal_kind(kind) {
            return self.dispatch_json(task, total_timeout).await;
        }
        let owner = self.ensure_kkt_identified().await?;
        // Блокировка ККТ — на всё время «проверка реестра → отправка → запись результата»:
        // другой экземпляр драйвера той же ККТ не начнёт операцию, пока исход этой не записан.
        let _hold = match owner.as_deref() {
            Some(sn) => Some(Self::hold_kkt(&self.kkt_hold, sn, total_timeout).await?),
            None => None,
        };
        self.run_fiscal_task_locked(task, total_timeout, owner)
            .await
    }

    /// Фискальное задание под блокировкой ККТ `owner`. Задание отправляется в том же
    /// соединении, в котором подтверждён заводской номер ККТ; соединение сменилось —
    /// задание не отправляется.
    async fn run_fiscal_task_locked(
        &mut self,
        task: &Value,
        total_timeout: Duration,
        owner: Option<String>,
    ) -> Result<Value> {
        let kind = task["type"].as_str().unwrap_or_default();
        let receipt = Self::is_receipt_kind(kind);
        if let Some(sn) = owner.as_deref() {
            self.confirm_owner(sn).await?;
        }
        self.ensure_fiscal_ready_locked(owner.as_deref()).await?;
        // Номер последнего ФД до операции — основа последующей сверки. Он читается только
        // в этой же операции: ранее известный номер мог устареть (другой клиент пробил
        // документ), и рост номера ложно «подтвердил» бы чужой ФД. Не прочитан — сверка
        // невозможна, при потере ответа операция блокируется до ручного подтверждения.
        let state_before = self.query_fn_state().await;
        // Заводской номер ФН читается в той же операции (кэш сведений о ФН мог устареть).
        // Смена ФН между операцией и сверкой — не доказательство исхода. getFnStatus может не
        // содержать номер ФН — тогда он читается из getFnInfo; без него «не пробит» не
        // подтверждается.
        let serial_before = match &state_before {
            Some(FnState {
                serial: Some(serial),
                ..
            }) => Some(serial.clone()),
            Some(_) => self.query_fn_serial().await,
            None => None,
        };
        // Соединение сменилось при подготовке (переподключение, ошибка транспорта): на порту
        // уже может быть другая ККТ — документ не отправляется.
        if owner.is_some() && (self.current_kkt() != owner.as_deref() || !self.connection_open()) {
            return Err(OpenKkmError::DeviceInactive(
                "АТОЛ: связь с ККТ прервалась при подготовке операции — фискальная операция не \
                 выполнялась. Проверьте связь с ККТ и повторите"
                    .into(),
            ));
        }
        // Флаг остаётся установленным и при внешней отмене будущего во время вызова DLL.
        self.indeterminate_fiscal_op.store(true, Ordering::SeqCst);
        self.fd_before_pending = state_before.as_ref().map(|s| s.fd);
        self.fn_serial_before_pending = serial_before;
        self.pending_serial = owner.clone();
        self.pending_op = Some(PendingOp {
            kind: kind.to_string(),
            total_kopecks: if receipt {
                Self::expected_total(task)
            } else {
                None
            },
        });
        self.publish_pending();
        let result = match owner.as_deref() {
            Some(sn) => self.dispatch_fiscal(task, total_timeout, sn).await,
            None => self.dispatch_json(task, total_timeout).await,
        };
        match result {
            // Проверка единая для DTO10 и прямого протокола: rc == 0 без реквизитов чека
            // не означает, что чек пробит.
            Ok(out) if receipt && !Self::has_fiscal_params(&out) => {
                match self.reconcile_pending().await {
                    Ok(Reconciled::Printed(_, params)) => Ok(Self::with_params(out, params)),
                    Ok(Reconciled::Unverified { fd, reason }) => {
                        Err(Self::unverified_indeterminate(fd, &reason))
                    }
                    Ok(Reconciled::NotPrinted) => Err(OpenKkmError::FiscalDevice {
                        code: NOT_PRINTED_CODE,
                        message: "АТОЛ: ККТ не вернула фискальные реквизиты, номер последнего ФД не изменился — чек не пробит".into(),
                    }),
                    Err(_) => Err(Self::uncertain("нет фискальных реквизитов чека")),
                }
            }
            Ok(out) => {
                self.clear_pending();
                Ok(out)
            }
            Err(e @ (OpenKkmError::FiscalDevice { .. } | OpenKkmError::InvalidRequest(_))) => {
                self.clear_pending();
                Err(e)
            }
            Err(OpenKkmError::Indeterminate(reason)) => Err(Self::uncertain(&reason)),
            Err(e) => Err(Self::uncertain(&e.to_string())),
        }
    }

    /// Фискальный чек: определение ККТ, сверка предыдущей операции, отмена «зависшего»
    /// документа (если включена), автооткрытие смены и сам чек — под одной блокировкой ККТ:
    /// между сверкой и отменой другой экземпляр драйвера этой ККТ не начнёт свою операцию.
    async fn run_receipt(
        &mut self,
        request: &CommandRequest,
        task: &Value,
        timeout: Duration,
    ) -> Result<Value> {
        let owner = self.ensure_kkt_identified().await?;
        let _hold = match owner.as_deref() {
            Some(sn) => Some(Self::hold_kkt(&self.kkt_hold, sn, timeout).await?),
            None => None,
        };
        self.ensure_fiscal_ready_locked(owner.as_deref()).await?;
        if request
            .cancel_opened_check
            .unwrap_or(self.settings.auto_cancel_opened_check)
        {
            // Отмена открытого документа перед новым — без гарантии: ошибка не мешает чеку.
            if let Err(e) = self
                .cancel_open_document_locked(owner.as_deref(), Duration::from_secs(5))
                .await
            {
                tracing::warn!(%e, "АТОЛ: открытый документ перед чеком не отменён");
            }
        }
        match self
            .run_fiscal_task_locked(task, timeout, owner.clone())
            .await
        {
            Err(OpenKkmError::FiscalDevice { code, ref message })
                if self.settings.auto_open_shift
                    && (code == 68
                        || message.to_lowercase().contains("смена закрыта")
                        || message.to_lowercase().contains("смена не открыта")) =>
            {
                tracing::info!("ATOL shift is closed — auto-opening shift before RegisterCheck");
                let open_task = json!({
                    "type": "openShift",
                    "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                });
                self.run_fiscal_task_locked(&open_task, timeout, owner.clone())
                    .await?;
                self.cached_info.session_state = 2;
                self.run_fiscal_task_locked(task, timeout, owner).await
            }
            other => other,
        }
    }

    /// Отмена открытого документа под уже взятой блокировкой ККТ `owner` (после сверки).
    /// Непосредственно перед отменой реестр перечитывается: несверенная операция (в том
    /// числе записанная другим экземпляром драйвера этой ККТ) — открытый документ может быть
    /// её, отмена не выполняется. Отмена отправляется только в соединении, в котором
    /// подтверждена ККТ-владелец.
    async fn cancel_open_document_locked(
        &mut self,
        owner: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        if let Some(sn) = owner {
            self.refresh_pending_from_registry(sn);
        }
        if self.indeterminate_fiscal_op.load(Ordering::SeqCst) {
            return Err(Self::blocked(
                "открытый документ может принадлежать несверенной операции, отмена не выполнялась",
            ));
        }
        let task = json!({ "type": "cancelDocument" });
        match owner {
            Some(sn) => {
                if self.current_kkt() != Some(sn) || !self.connection_open() {
                    return Err(OpenKkmError::DeviceInactive(
                        "АТОЛ: связь с ККТ прервалась перед отменой документа — отмена не \
                         выполнялась. Проверьте связь с ККТ и повторите"
                            .into(),
                    ));
                }
                self.dispatch_fiscal(&task, timeout, sn).await
            }
            None => self.dispatch_json(&task, timeout).await,
        }
    }

    /// Перезагрузка ККТ (`RestartKKT`) методом C API ДТО 10 `libfptr_device_reboot`.
    ///
    /// - Прямой протокол: официальная команда перезагрузки для него не опубликована —
    ///   `UnsupportedCommand` с порядком ручной перезагрузки.
    /// - Перед перезагрузкой читается статус ККТ (`libfptr_query_data`, `LIBFPTR_DT_STATUS`):
    ///   открыт чек или статус не прочитан — перезагрузка не выполняется.
    /// - Закрытая смена не требуется: перезагрузка смену не закрывает.
    /// - Команда не повторяется: после перезагрузки сессия закрывается, и связь
    ///   восстанавливается по графику [`RebootSchedule`] в пределах тайм-аута команды.
    ///   Ответ «успешно» — только когда ККТ снова ответила на запрос состояния.
    async fn restart_kkt(&mut self, timeout: Duration) -> Result<String> {
        if !matches!(self.backend, AtolBackend::Dto10(_)) {
            return Err(OpenKkmError::UnsupportedCommand(format!(
                "АТОЛ: перезагрузка ККТ по команде выполняется только через драйвер ККТ v10 \
                 (ДТО 10, метод libfptr_device_reboot); для прямого протокола официальная команда \
                 перезагрузки не опубликована — перезагрузка не выполнялась. Установите ДТО 10 \
                 (x64) с fs.atol.ru или перезагрузите ККТ вручную. {MANUAL_REBOOT_STEPS}"
            )));
        }
        // Как и отмена чека — под блокировкой ККТ: другой экземпляр драйвера этой ККТ не
        // выполняет операцию во время перезагрузки.
        let owner = self.ensure_kkt_identified().await?;
        let _hold = match owner.as_deref() {
            Some(sn) => Some(Self::hold_kkt(&self.kkt_hold, sn, timeout).await?),
            None => None,
        };
        let busy = Arc::clone(&self.dll_busy);
        let hold = lock_slot(&self.kkt_hold).clone();
        let AtolBackend::Dto10(session) = &self.backend else {
            return Err(OpenKkmError::Internal(
                "АТОЛ: сессия ДТО 10 недоступна".into(),
            ));
        };
        let session = Arc::clone(session);
        let sent = Self::run_dto_call(&session, &busy, hold, REBOOT_CALL_TIMEOUT, |s| {
            let receipt = s.open_receipt_type()?;
            if receipt != dto10::LIBFPTR_RT_CLOSED {
                return Err(OpenKkmError::InvalidRequest(format!(
                    "АТОЛ: на ККТ открыт чек (тип {receipt}) — перезагрузка не выполнялась. \
                     Завершите чек или отмените его (DoAdditionalAction CancelOpenedCheck) и \
                     повторите RestartKKT"
                )));
            }
            let result = match s.device_reboot() {
                Ok(()) => Ok(Value::Bool(false)),
                // Связь пропала во время команды: ККТ, возможно, уже перезагружается, а
                // возможно, команда до неё не дошла — исход проверяется ожиданием связи.
                Err(OpenKkmError::FiscalDevice {
                    code: dto10::LIBFPTR_ERROR_NO_CONNECTION,
                    ..
                }) => Ok(Value::Bool(true)),
                Err(e) => Err(e),
            };
            s.close();
            result
        })
        .await;
        // Состояние ККТ после перезагрузки (и после неудачной попытки) определяется заново.
        self.connection_changed();
        // Любая ошибка, кроме «нет связи», — ошибка без ожидания связи.
        let no_connection_at_call = sent? == Value::Bool(true);
        tracing::warn!(
            no_connection_at_call,
            "АТОЛ: ККТ отправлена на перезагрузку, ожидание связи"
        );
        // «Нет связи» в ответ на сам вызов перерывом связи не считается: им может быть и
        // кратковременный сбой линии, при котором команда до ККТ не дошла. Перезагрузка
        // подтверждается, только если после вызова хотя бы одна проверка не прошла, а затем
        // ККТ ответила (см. `openkkm_core::reboot`). ККТ, ответившая и на раннюю проверку, и
        // на первую попытку по графику, не перезагружалась — она не успела бы загрузиться.
        // Перерыв связи — только сбой связи (см. `reboot_link_failure`); ответ ККТ с кодом
        // ошибки означает, что ККТ на связи.
        let note = if no_connection_at_call {
            " — драйвер ККТ сообщил «нет связи» во время команды перезагрузки, поэтому команда, \
             вероятно, до ККТ не дошла"
        } else {
            ""
        };
        let mut waiter = RebootWaiter::new(self.reboot_schedule, timeout);
        while waiter.next_attempt().await {
            // Предел проверки — не больше оставшегося срока; тайм-аут вызова DLL отрабатывает
            // `run_dto_call` (учёт незавершённого вызова сохраняется).
            let limit = waiter.probe_limit(REBOOT_PROBE_TIMEOUT);
            let probe = self
                .dispatch_json(&json!({ "type": "getDeviceStatus" }), limit)
                .await;
            if probe.is_err() {
                self.connection_changed();
            }
            match waiter.observe(&probe, reboot_link_failure) {
                Some(RebootVerdict::Back) => {
                    return Ok(reboot::back_message("АТОЛ", waiter.elapsed()));
                }
                Some(RebootVerdict::NoGap) => {
                    tracing::warn!("АТОЛ: после команды перезагрузки перерыва связи не было");
                    return Err(reboot::no_gap_error("АТОЛ", waiter.elapsed(), note));
                }
                None => {}
            }
        }
        Err(waiter.expired_error("АТОЛ", note))
    }

    /// Задание помещается в кадр прямого протокола: та же сериализация, что и при отправке
    /// (для DTO10 лимита кадра нет).
    fn check_frame_limit(&self, task: &Value) -> Result<()> {
        if !matches!(self.backend, AtolBackend::Native(_)) {
            return Ok(());
        }
        let payload = serde_json::to_vec(task).map_err(|e| {
            OpenKkmError::Internal(format!("Ошибка сериализации JSON-задания АТОЛ: {e}"))
        })?;
        protocol::check_task_len(payload.len())
    }

    /// Соединение с ККТ открыто (для DTO10 проверяется в момент вызова DLL).
    fn connection_open(&self) -> bool {
        match &self.backend {
            AtolBackend::Dto10(_) => true,
            AtolBackend::Native(transport) => transport.is_connected(),
        }
    }

    fn is_receipt_kind(kind: &str) -> bool {
        matches!(
            kind,
            "sell"
                | "sellReturn"
                | "buy"
                | "buyReturn"
                | "sellCorrection"
                | "sellReturnCorrection"
                | "buyCorrection"
                | "buyReturnCorrection"
        )
    }

    /// Сверка завершена: блокировка снимается из памяти и из реестра — запись ККТ-владельца
    /// и все подсказки транспортов, указывающие на неё. Записи других ККТ не затрагиваются.
    fn clear_pending(&mut self) {
        let owner = self.pending_serial.take();
        self.forget_local_pending();
        if let (Some(_), Some(serial)) = (&self.pending_key, owner) {
            let mut g = pending_registry();
            g.by_kkt.remove(&serial);
            g.hints.retain(|_, sn| *sn != serial);
        }
    }

    /// Ожидаемая сумма чека в копейках: `total` задания или сумма позиций.
    fn expected_total(task: &Value) -> Option<i64> {
        if let Some(total) = task.get("total").and_then(Self::as_kopecks) {
            return Some(total);
        }
        let items = task.get("items")?.as_array()?;
        let mut sum = 0i64;
        let mut any = false;
        for item in items.iter().filter(|i| i["type"] == "position") {
            sum = sum.checked_add(Self::as_kopecks(&item["amount"])?)?;
            any = true;
        }
        any.then_some(sum)
    }

    fn as_kopecks(v: &Value) -> Option<i64> {
        let value = v
            .as_f64()
            .or_else(|| v.as_str()?.trim().replace(',', ".").parse().ok())?;
        money::to_kopecks(value)
    }

    /// Неопределённый исход текущей операции: номер ФД изменился, но документ не подтверждён.
    fn unverified_indeterminate(fd: u64, reason: &str) -> OpenKkmError {
        OpenKkmError::Indeterminate(format!(
            "АТОЛ: исход операции не подтверждён ({reason}). Сверьте вручную ФД №{fd} на ККТ \
             и после сверки выполните DoAdditionalAction с AdditionalActions = \
             \"ConfirmFiscalReconciled\". Повтор заблокирован."
        ))
    }

    fn with_params(mut out: Value, params: Value) -> Value {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("fiscalParams".into(), params);
            out
        } else {
            json!({ "fiscalParams": params })
        }
    }

    /// Проверяет, что последний документ ФН (№`fd`) — документ неподтверждённой операции:
    /// номер, сумма и (если ККТ его сообщает) тип документа совпадают.
    async fn verify_last_document(&mut self, fd: u64) -> std::result::Result<Value, String> {
        let pending = self
            .pending_op
            .clone()
            .ok_or_else(|| "тип операции неизвестен".to_string())?;
        let reply = self
            .dispatch_json(
                &json!({ "type": "getLastFiscalParams" }),
                Duration::from_secs(5),
            )
            .await
            .map_err(|e| format!("не удалось прочитать реквизиты последнего документа: {e}"))?;
        let params = reply.get("fiscalParams").cloned().unwrap_or(reply);
        match Self::fiscal_document_number(&params) {
            Some(n) if n == fd => {}
            Some(n) => {
                return Err(format!(
                    "реквизиты последнего документа относятся к ФД №{n}, а не к ФД №{fd}"
                ))
            }
            None => return Err("ККТ не вернула номер последнего документа".into()),
        }
        // Тип документа обязателен: совпадение номера ФД и суммы не отличает наш чек от
        // чужого документа (например, возврата на ту же сумму).
        let doc_type = ["receiptType", "type"]
            .iter()
            .find_map(|k| params.get(*k).and_then(Value::as_str))
            .ok_or_else(|| "ККТ не вернула тип последнего документа".to_string())?;
        if doc_type != pending.kind {
            return Err(format!(
                "тип последнего документа ({doc_type}) не совпадает с операцией ({})",
                pending.kind
            ));
        }
        let actual = params.get("total").and_then(Self::as_kopecks);
        if Self::is_receipt_kind(&pending.kind) {
            let expected = pending
                .total_kopecks
                .ok_or_else(|| "сумма операции неизвестна".to_string())?;
            let actual = actual.ok_or_else(|| "ККТ не вернула сумму документа".to_string())?;
            if actual != expected {
                return Err(format!(
                    "сумма ФД №{fd} ({:.2}) не совпадает с суммой операции ({:.2})",
                    money::kopecks_to_rub(actual),
                    money::kopecks_to_rub(expected)
                ));
            }
        } else if actual.is_some_and(|a| a != 0) {
            return Err(format!(
                "ФД №{fd} содержит сумму расчёта — это не документ операции {}",
                pending.kind
            ));
        }
        Ok(params)
    }

    /// Ошибка «новая фискальная операция не начата, т.к. предыдущая не сверена».
    /// Исход НОВОЙ операции определён (она не выполнялась), поэтому не Indeterminate.
    fn blocked(reason: &str) -> OpenKkmError {
        OpenKkmError::DeviceInactive(format!(
            "АТОЛ: предыдущая фискальная операция не сверена ({reason}). Сначала выполните \
             сверку: новые фискальные операции не выполняются — проверьте последний документ \
             на ККТ и выполните GetDataKKT; если исход не подтверждается автоматически — после \
             ручной сверки выполните DoAdditionalAction с AdditionalActions = \
             \"ConfirmFiscalReconciled\""
        ))
    }

    /// Если предыдущая фискальная операция не сверена — сверяет её по номеру последнего ФД.
    /// Документ пробит → новая операция не выполняется (её мог прислать повтор той же продажи).
    async fn ensure_reconciled(&mut self) -> Result<()> {
        if !self.indeterminate_fiscal_op.load(Ordering::SeqCst) {
            return Ok(());
        }
        match self.reconcile_pending().await? {
            Reconciled::NotPrinted => Ok(()),
            Reconciled::Unverified { fd, reason } => Err(Self::blocked(&format!(
                "{reason}; сверьте вручную ФД №{fd}"
            ))),
            Reconciled::Printed(fd, _) => Err(OpenKkmError::FiscalDevice {
                code: RECONCILED_PRINTED_CODE,
                message: format!(
                    "АТОЛ: сверка показала, что предыдущая фискальная операция завершена (ФД №{fd}). \
                     Новая операция не выполнялась — повторите её, только если это действительно новая операция"
                ),
            }),
        }
    }

    /// Сверка по номеру последнего ФД. Автоматически подтверждается только одно из двух:
    /// «пробит» — номер ФД вырос ровно на 1, заводской номер ФН известен до и после операции
    /// и не изменился, тип и сумма последнего документа совпали с операцией; «не пробит» —
    /// номер ФД и известный с обеих сторон ФН не изменились. Всё остальное (рост больше чем
    /// на 1, уменьшение номера, смена или неизвестный номер ФН, несовпадение или отсутствие
    /// реквизитов) — неподтверждённый исход, блокировка сохраняется до ручной сверки.
    /// ККТ-владелец несверенной операции подтверждена в текущем соединении.
    fn pending_owner_connected(&self) -> bool {
        self.current_kkt().is_some() && self.current_kkt() == self.pending_serial.as_deref()
    }

    async fn reconcile_pending(&mut self) -> Result<Reconciled> {
        // Драйвер с реестром сверяет только операцию ККТ, подтверждённой в этом соединении:
        // иначе документы другой ККТ сняли бы её блокировку.
        if self.pending_key.is_some() && !self.pending_owner_connected() {
            return Err(Self::blocked(
                "не удалось определить ККТ, сверка невозможна",
            ));
        }
        let Some(state) = self.query_fn_state().await else {
            return Err(Self::blocked("не удалось прочитать номер последнего ФД"));
        };
        let now = state.fd;
        let Some(before) = self.fd_before_pending else {
            return Err(Self::blocked("номер ФД до операции неизвестен"));
        };
        let serial_before = self.fn_serial_before_pending.clone();
        // Номер ФН после операции читается всегда: при неизвестном номере с любой стороны
        // замену ФН исключить нельзя — ни «не пробит», ни «пробит» не подтверждаются.
        let serial_now = match state.serial {
            Some(s) => Some(s),
            None => self.query_fn_serial().await,
        };
        // Сведения о ФН прочитаны в том же соединении, в котором подтверждена ККТ-владелец.
        if self.pending_key.is_some() && !self.pending_owner_connected() {
            return Err(Self::blocked(
                "связь с ККТ прервалась во время сверки, сверка невозможна",
            ));
        }
        let unverified = |reason: String| {
            tracing::warn!(fd = now, before, "АТОЛ: сверка не подтверждена — {reason}");
            Ok(Reconciled::Unverified { fd: now, reason })
        };
        if let (Some(was), Some(is)) = (&serial_before, &serial_now) {
            if was != is {
                return unverified(format!(
                    "заводской номер ФН изменился ({was} → {is}): вероятно, заменён ФН, сверьте вручную"
                ));
            }
        }
        if now < before {
            return unverified(format!(
                "номер ФД уменьшился с {before} до {now}: вероятно, заменён ФН, сверьте вручную"
            ));
        }
        if now - before > 1 {
            return unverified(format!(
                "номер ФД вырос с {before} до {now}: после операции пробиты и другие документы"
            ));
        }
        let unknown = match (&serial_before, &serial_now) {
            (Some(_), Some(_)) => None,
            (None, Some(_)) => Some("до операции"),
            (Some(_), None) => Some("после операции"),
            (None, None) => Some("до и после операции"),
        };
        if let Some(side) = unknown {
            let fd_change = if now == before {
                format!("номер ФД не изменился ({now})")
            } else {
                format!("номер ФД вырос с {before} до {now}")
            };
            return unverified(format!(
                "{fd_change}, но заводской номер ФН {side} неизвестен: нельзя исключить \
                 замену ФН, сверьте вручную"
            ));
        }
        if now == before {
            self.clear_pending();
            tracing::info!(
                fd = now,
                "АТОЛ: сверка — неподтверждённая операция не пробита"
            );
            return Ok(Reconciled::NotPrinted);
        }
        let verified = self.verify_last_document(now).await;
        if self.pending_key.is_some() && !self.pending_owner_connected() {
            return Err(Self::blocked(
                "связь с ККТ прервалась во время сверки, сверка невозможна",
            ));
        }
        match verified {
            Ok(params) => {
                let owner = self
                    .pending_serial
                    .clone()
                    .or_else(|| self.current_kkt().map(str::to_string));
                self.clear_pending();
                self.last_reconciled = Some((owner, now));
                tracing::warn!(
                    fd = now,
                    before,
                    "АТОЛ: сверка — неподтверждённая операция пробита"
                );
                Ok(Reconciled::Printed(now, params))
            }
            Err(reason) => {
                tracing::warn!(fd = now, before, "АТОЛ: сверка не подтверждена — {reason}");
                Ok(Reconciled::Unverified { fd: now, reason })
            }
        }
    }

    /// Номер последнего ФД и (если ККТ его сообщила) заводской номер ФН из `getFnStatus`.
    async fn query_fn_state(&mut self) -> Option<FnState> {
        let out = self
            .dispatch_json(&json!({ "type": "getFnStatus" }), Duration::from_secs(5))
            .await
            .ok()?;
        Some(FnState {
            fd: Self::last_fd_number(&out)?,
            serial: Self::fn_serial(out.get("fnStatus").unwrap_or(&out)),
        })
    }

    /// Заводской номер ФН из `getFnInfo` — когда `getFnStatus` его не содержит.
    async fn query_fn_serial(&mut self) -> Option<String> {
        let out = self
            .dispatch_json(&json!({ "type": "getFnInfo" }), Duration::from_secs(5))
            .await
            .ok()?;
        Self::fn_serial(out.get("fnInfo").unwrap_or(&out))
    }

    fn fn_serial(v: &Value) -> Option<String> {
        ["serial", "fnSerial", "fnNumber", "serialNumber"]
            .iter()
            .find_map(|key| v.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    fn as_number(v: &Value) -> Option<u64> {
        v.as_u64().or_else(|| v.as_str()?.trim().parse().ok())
    }

    /// Номер последнего ФД из ответа `getFnStatus`.
    fn last_fd_number(out: &Value) -> Option<u64> {
        let st = out.get("fnStatus").unwrap_or(out);
        [
            "fiscalDocumentNumber",
            "lastDocumentNumber",
            "documentNumber",
        ]
        .iter()
        .find_map(|key| Self::as_number(&st[*key]))
    }

    fn fiscal_document_number(out: &Value) -> Option<u64> {
        let params = out.get("fiscalParams").unwrap_or(out);
        Self::as_number(&params["fiscalDocumentNumber"]).filter(|n| *n > 0)
    }

    fn next_initial_tid() -> u8 {
        // После перезапуска TID не начинается с 1: иначе REQ мог бы вернуть результат
        // задания прошлого сеанса с тем же номером.
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32).rotate_left(16))
            .unwrap_or(0);
        let mixed = clock.wrapping_add(SEQ.fetch_add(0x9E37_79B9, Ordering::Relaxed));
        (mixed % 0xDF) as u8 + 1
    }

    fn bump_tid(next: &mut u8) -> u8 {
        let tid = *next;
        *next = if tid >= 0xDF { 1 } else { tid + 1 };
        tid
    }

    fn uncertain(reason: &str) -> OpenKkmError {
        OpenKkmError::Indeterminate(format!(
            "АТОЛ: {reason}. Повтор заблокирован. Сверьте чек на ККТ и выполните GetDataKKT."
        ))
    }

    fn has_fiscal_params(out: &Value) -> bool {
        let params = out.get("fiscalParams").unwrap_or(out);
        ["fiscalDocumentNumber", "fiscalDocumentSign", "fiscalSign"]
            .iter()
            .any(|key| {
                let v = &params[*key];
                v.as_u64()
                    .or_else(|| v.as_str()?.parse().ok())
                    .is_some_and(|n| n > 0)
            })
    }

    // Захватываем сессию до запуска задачи: после тайм-аута в очереди не останется повторного чека.
    // Блокировка ККТ `hold` передаётся в задачу и отпускается только после возврата DLL.
    async fn run_dto_call<T: Send + ?Sized + 'static>(
        session: &Arc<Mutex<T>>,
        busy: &Arc<AtomicBool>,
        hold: Option<KktHold>,
        total_timeout: Duration,
        operation: impl FnOnce(&T) -> Result<Value> + Send + 'static,
    ) -> Result<Value> {
        Self::run_dto_call_until(
            session,
            busy,
            hold,
            total_timeout,
            tokio::time::sleep(total_timeout),
            operation,
        )
        .await
    }

    /// Как [`Self::run_dto_call`], но тайм-аут наступает по завершении `deadline`
    /// (`total_timeout` — только для текста ошибки). Тесты задают момент тайм-аута событием,
    /// а не временем, и не зависят от скорости машины.
    async fn run_dto_call_until<T: Send + ?Sized + 'static>(
        session: &Arc<Mutex<T>>,
        busy: &Arc<AtomicBool>,
        hold: Option<KktHold>,
        total_timeout: Duration,
        deadline: impl std::future::Future<Output = ()>,
        operation: impl FnOnce(&T) -> Result<Value> + Send + 'static,
    ) -> Result<Value> {
        let guard = Arc::clone(session).try_lock_owned().map_err(|_| {
            OpenKkmError::InvalidRequest(
                "Предыдущий вызов АТОЛ ещё выполняется, дождитесь завершения".into(),
            )
        })?;
        busy.store(true, Ordering::SeqCst);
        let state = Arc::new(std::sync::Mutex::new(CallState::default()));
        let serial = hold.as_ref().map(|h| h.serial.clone());
        let call = DllCallGuard {
            busy: Arc::clone(busy),
            state: Arc::clone(&state),
            _session: guard,
            hold,
        };
        let mut join = tokio::task::spawn_blocking(move || {
            let result = operation(&call._session);
            drop(call);
            result
        });
        let finished = tokio::select! {
            biased;
            res = &mut join => Some(res),
            () = deadline => None,
        };
        match finished {
            Some(Ok(res)) => res,
            Some(Err(e)) => Err(OpenKkmError::Internal(format!(
                "Сбой задачи АТОЛ DTO10: {e}"
            ))),
            None => {
                // Отменяет ещё не начатую задачу. Запущенная DLL удержит сессию и блокировку
                // ККТ до возврата; до него operation_in_flight() сообщает, что устройство
                // занято, а другие экземпляры драйвера этой ККТ — что ККТ занята.
                join.abort();
                if let Some(serial) = serial {
                    let mut st = lock_state(&state);
                    if !st.done {
                        st.abandoned = true;
                        *abandoned_calls().entry(serial).or_default() += 1;
                    }
                }
                Err(OpenKkmError::Timeout {
                    timeout_ms: total_timeout.as_millis() as u64,
                    context: "Тайм-аут выполнения JSON-задания АТОЛ DTO10".to_string(),
                })
            }
        }
    }

    /// Выполняет JSON-задание. Открытие нового соединения, переподключение, закрытие сессии
    /// и ошибка транспорта начинают новое поколение соединения — подтверждённая ККТ
    /// сбрасывается: следующая фискальная операция определит её заново (на том же порту
    /// может оказаться другая ККТ).
    async fn dispatch_json(&mut self, task: &Value, total_timeout: Duration) -> Result<Value> {
        self.dispatch_checked(task, total_timeout, None).await
    }

    /// Фискальное задание: отправляется только в соединении, в котором подтверждён заводской
    /// номер ККТ `serial`. Соединение закрыто — задание не отправляется; повтор после
    /// переподключения — только после повторной идентификации той же ККТ в новом соединении.
    async fn dispatch_fiscal(
        &mut self,
        task: &Value,
        total_timeout: Duration,
        serial: &str,
    ) -> Result<Value> {
        self.dispatch_checked(task, total_timeout, Some(serial))
            .await
    }

    async fn dispatch_checked(
        &mut self,
        task: &Value,
        total_timeout: Duration,
        guard: Option<&str>,
    ) -> Result<Value> {
        let mut link = LinkEvents::default();
        let result = self
            .dispatch_raw(task, total_timeout, guard, &mut link)
            .await;
        let dto = matches!(self.backend, AtolBackend::Dto10(_));
        let dropped = link.reconnected
            || result.as_ref().err().is_some_and(|e| {
                dto || e.is_retryable_transport() || matches!(e, OpenKkmError::Indeterminate(_))
            });
        if dropped {
            self.connection_changed();
            if let (Some(sn), true) = (link.reidentified, result.is_ok()) {
                // Та же ККТ подтверждена в новом соединении до повторной отправки задания.
                self.session_kkt = Some(IdentifiedKkt {
                    serial: sn,
                    epoch: self.conn_epoch,
                });
            }
        }
        result
    }

    /// Ошибка «фискальное задание не отправлено: соединение сменилось».
    fn link_changed(reason: &str) -> OpenKkmError {
        OpenKkmError::Indeterminate(format!(
            "связь с ККТ сменилась перед отправкой задания ({reason}) — задание не отправлялось, \
             но ККТ требует повторного определения"
        ))
    }

    async fn dispatch_raw(
        &mut self,
        task: &Value,
        total_timeout: Duration,
        guard: Option<&str>,
        link: &mut LinkEvents,
    ) -> Result<Value> {
        // Порт закрывается после задания, только если задание выполняется вне внешней
        // команды: внутри команды он закрывается в её конце (end_command).
        let close_after = self.settings.close_port_after_command && !self.holding;
        let busy = Arc::clone(&self.dll_busy);
        let hold = lock_slot(&self.kkt_hold).clone();
        match &mut self.backend {
            AtolBackend::Dto10(session_arc) => {
                let task_owned = task.clone();
                let guarded = guard.is_some();
                let opened = Arc::new(AtomicBool::new(false));
                let opened_c = Arc::clone(&opened);
                let result =
                    Self::run_dto_call(session_arc, &busy, hold, total_timeout, move |session| {
                        if !session.is_opened() {
                            if guarded {
                                return Err(Self::link_changed("сессия DTO10 закрыта"));
                            }
                            opened_c.store(true, Ordering::SeqCst);
                        }
                        let result = session.process_json(&task_owned);
                        if close_after || result.is_err() {
                            session.close();
                        }
                        result
                    })
                    .await;
                link.reconnected = opened.load(Ordering::SeqCst) || close_after;
                result
            }
            AtolBackend::Native(transport) => {
                let payload = serde_json::to_vec(task).map_err(|e| {
                    OpenKkmError::Internal(format!("Ошибка сериализации JSON-задания АТОЛ: {e}"))
                })?;
                protocol::check_task_len(payload.len())?;
                if !transport.is_connected() {
                    link.reconnected = true;
                    if guard.is_some() {
                        return Err(Self::link_changed("соединение закрыто"));
                    }
                }
                transport.ensure_connected(3).await?;
                let io_timeout = Duration::from_secs(5);

                // TID, занятый заданием прошлого сеанса, ККТ не принимает (задание не создано),
                // поэтому однократный повтор с новым TID безопасен.
                let mut attempt = 0;
                let result_bytes = loop {
                    attempt += 1;
                    let tid = Self::bump_tid(&mut self.next_tid);
                    match protocol::execute_task_buffer(
                        transport.as_mut(),
                        tid,
                        &payload,
                        io_timeout,
                        total_timeout,
                    )
                    .await
                    {
                        Ok(b) => break b,
                        Err(OpenKkmError::FiscalDevice {
                            code: protocol::TID_BUSY_CODE,
                            ..
                        }) if attempt < 2 => {
                            tracing::warn!(
                                tid,
                                "АТОЛ: TID занят заданием прошлого сеанса, повтор с новым TID"
                            );
                            continue;
                        }
                        // Проверка TID не прошла — ADD не отправлялся. Повтор — в новом
                        // соединении; фискальное задание — только после повторной
                        // идентификации той же ККТ в нём.
                        Err(OpenKkmError::FiscalDevice {
                            code: protocol::TID_CHECK_FAILED_CODE,
                            ..
                        }) if attempt < 2 => {
                            tracing::warn!(
                                tid,
                                "АТОЛ: ККТ не подтвердила, что TID свободен, переподключение и повтор"
                            );
                            link.reconnected = true;
                            transport.disconnect().await;
                            transport.ensure_connected(3).await?;
                            if let Some(expected) = guard {
                                let tid = Self::bump_tid(&mut self.next_tid);
                                let found =
                                    Self::identify_on_link(transport.as_mut(), tid, io_timeout)
                                        .await;
                                match found {
                                    Some(sn) if sn == expected => {
                                        link.reidentified = Some(sn);
                                    }
                                    Some(sn) => {
                                        return Err(Self::link_changed(&format!(
                                            "после переподключения ответила ККТ №{sn}, а не №{expected}"
                                        )))
                                    }
                                    None => {
                                        return Err(Self::link_changed(
                                            "после переподключения заводской номер ККТ не получен",
                                        ))
                                    }
                                }
                            }
                            continue;
                        }
                        Err(e) => {
                            if e.is_retryable_transport() {
                                transport.disconnect().await;
                            }
                            return Err(e);
                        }
                    }
                };

                if close_after {
                    link.reconnected = true;
                    transport.disconnect().await;
                }

                let parsed: Value =
                    serde_json::from_slice(&result_bytes).map_err(|e| OpenKkmError::Protocol {
                        protocol: "Atol5".to_string(),
                        message: format!("Невалидный JSON-ответ от ККТ АТОЛ: {e}"),
                    })?;

                if let Some(err_code) = parsed.get("errorCode").and_then(Value::as_i64) {
                    if err_code != 0 {
                        let desc = parsed
                            .get("errorDescription")
                            .and_then(Value::as_str)
                            .unwrap_or("Неизвестная ошибка ККТ АТОЛ");
                        return Err(OpenKkmError::FiscalDevice {
                            code: err_code as i32,
                            message: desc.to_string(),
                        });
                    }
                }
                Ok(parsed)
            }
        }
    }

    /// Заводской номер ККТ в текущем соединении прямого протокола (getDeviceInfo).
    async fn identify_on_link(
        transport: &mut dyn ByteTransport,
        tid: u8,
        io_timeout: Duration,
    ) -> Option<String> {
        let payload = serde_json::to_vec(&json!({ "type": "getDeviceInfo" })).ok()?;
        let bytes = protocol::execute_task_buffer(
            transport,
            tid,
            &payload,
            io_timeout,
            Duration::from_secs(5),
        )
        .await
        .ok()?;
        let reply: Value = serde_json::from_slice(&bytes).ok()?;
        Self::serial_of(&reply)
    }

    fn build_tax_type(tax: Option<i32>) -> Result<&'static str> {
        Ok(match tax.unwrap_or(-1) {
            0 => "vat0",
            5 => "vat5",
            7 => "vat7",
            10 => "vat10",
            18 | 20 => "vat20",
            22 => "vat22",
            105 => "vat105",
            107 => "vat107",
            110 => "vat110",
            118 | 120 => "vat120",
            122 => "vat122",
            -1 => "none",
            code => {
                return Err(OpenKkmError::InvalidRequest(format!(
                    "Неизвестная ставка НДС: {code}"
                )))
            }
        })
    }

    fn build_taxation_type(tax_variant: Option<&str>) -> Result<Option<&'static str>> {
        Ok(match tax_variant.unwrap_or("").trim() {
            "" => None,
            "0" => Some("osn"),
            "1" => Some("usnIncome"),
            "2" => Some("usnIncomeOutcome"),
            "3" => Some("envd"),
            "4" => Some("esn"),
            "5" => Some("patent"),
            other => {
                return Err(OpenKkmError::InvalidRequest(format!(
                    "TaxVariant: неизвестная система налогообложения «{other}» (ожидается 0..5)"
                )))
            }
        })
    }

    fn build_receipt_type(type_check: i32) -> Result<&'static str> {
        Ok(match type_check {
            0 => "sell",
            1 => "sellReturn",
            2 => "sellCorrection",
            3 => "sellReturnCorrection",
            10 => "buy",
            11 => "buyReturn",
            12 => "buyCorrection",
            13 => "buyReturnCorrection",
            _ => {
                return Err(OpenKkmError::InvalidRequest(format!(
                    "Неизвестный TypeCheck: {type_check}"
                )))
            }
        })
    }

    fn build_payment_method(code: Option<u8>) -> &'static str {
        match code.unwrap_or(4) {
            1 => "fullPrepayment",
            2 => "prepayment",
            3 => "advance",
            4 => "fullPayment",
            5 => "partialPayment",
            6 => "credit",
            7 => "creditPayment",
            _ => "fullPayment",
        }
    }

    fn build_payment_object(code: Option<u8>) -> &'static str {
        match code.unwrap_or(1) {
            1 => "commodity",
            2 => "excise",
            3 => "job",
            4 => "service",
            10 => "payment",
            11 => "agentCommission",
            12 => "composite",
            13 => "another",
            33 => "commodityWithMarking",
            _ => "commodity",
        }
    }

    fn build_agent_type(sign: i32) -> Result<&'static str> {
        Ok(match sign {
            0 => "bankPayingAgent",
            1 => "bankPayingSubagent",
            2 => "payingAgent",
            3 => "payingSubagent",
            4 => "attorney",
            5 => "commissionAgent",
            6 => "another",
            _ => {
                return Err(OpenKkmError::InvalidRequest(format!(
                    "Неизвестный тип агента: {sign}"
                )))
            }
        })
    }

    fn build_agent_info(
        agent_sign: Option<i32>,
        agent_data: Option<&AgentData>,
    ) -> Result<Option<Value>> {
        if agent_sign.is_none() && agent_data.is_none() {
            return Ok(None);
        }
        let mut obj = serde_json::Map::new();
        if let Some(sign) = agent_sign {
            obj.insert("agents".to_string(), json!([Self::build_agent_type(sign)?]));
        }
        if let Some(ad) = agent_data {
            let mut paying = serde_json::Map::new();
            if let Some(ref op) = ad
                .paying_agent_operation
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                paying.insert("operation".to_string(), json!(op));
            }
            if let Some(ref ph) = ad.paying_agent_phone.as_deref().filter(|s| !s.is_empty()) {
                paying.insert("phones".to_string(), json!([ph]));
            }
            if !paying.is_empty() {
                obj.insert("payingAgent".to_string(), Value::Object(paying));
            }
            if let Some(ref ph) = ad
                .receive_payments_operator_phone
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                obj.insert(
                    "receivePaymentsOperator".to_string(),
                    json!({ "phones": [ph] }),
                );
            }
            let mut mto = serde_json::Map::new();
            if let Some(ref ph) = ad
                .money_transfer_operator_phone
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                mto.insert("phones".to_string(), json!([ph]));
            }
            if let Some(ref n) = ad
                .money_transfer_operator_name
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                mto.insert("name".to_string(), json!(n));
            }
            if let Some(ref a) = ad
                .money_transfer_operator_address
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                mto.insert("address".to_string(), json!(a));
            }
            if let Some(ref v) = ad
                .money_transfer_operator_vatin
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                mto.insert("vatin".to_string(), json!(v));
            }
            if !mto.is_empty() {
                obj.insert("moneyTransferOperator".to_string(), Value::Object(mto));
            }
        }
        if obj.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Value::Object(obj)))
        }
    }

    fn build_supplier_info(purveyor: Option<&PurveyorData>) -> Option<Value> {
        let p = purveyor?;
        let mut obj = serde_json::Map::new();
        if let Some(ref ph) = p.purveyor_phone.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("phones".to_string(), json!([ph]));
        }
        if let Some(ref name) = p.purveyor_name.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("name".to_string(), json!(name));
        }
        if let Some(ref vatin) = p.purveyor_vatin.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("vatin".to_string(), json!(vatin));
        }
        if obj.is_empty() {
            None
        } else {
            Some(Value::Object(obj))
        }
    }

    fn build_measurement_unit(code: Option<u8>, text: Option<&str>) -> (u8, &'static str) {
        let code = code.unwrap_or_else(|| {
            let raw = text.unwrap_or_default();
            let s = raw.trim().to_lowercase();
            match s.as_str() {
                "г" | "гр" | "gram" => 10,
                "кг" | "kg" | "kilogram" => 11,
                "т" | "ton" => 12,
                "см" | "cm" | "centimeter" => 20,
                "дм" | "dm" | "decimeter" => 21,
                "м" | "m" | "meter" => 22,
                "мл" | "ml" | "milliliter" => 40,
                "л" | "l" | "liter" => 41,
                "час" | "ч" | "hour" => 71,
                "мин" | "minute" => 72,
                "дн" | "сут" | "day" => 70,
                _ => 0,
            }
        });
        let name = match code {
            0 => "piece",
            10 => "gram",
            11 => "kilogram",
            12 => "ton",
            20 => "centimeter",
            21 => "decimeter",
            22 => "meter",
            30 => "squareCentimeter",
            31 => "squareDecimeter",
            32 => "squareMeter",
            40 => "milliliter",
            41 => "liter",
            42 => "cubicMeter",
            50 => "kilowattHour",
            51 => "gkal",
            70 => "day",
            71 => "hour",
            72 => "minute",
            73 => "second",
            80 => "kilobyte",
            81 => "megabyte",
            82 => "gigabyte",
            83 => "terabyte",
            255 => "other",
            _ => "piece",
        };
        (code, name)
    }

    fn build_operator(name: Option<&str>, vatin: Option<&str>) -> Value {
        let mut op = serde_json::Map::new();
        let clean_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Кассир");
        op.insert("name".to_string(), json!(clean_name));
        if let Some(v) = vatin.map(str::trim).filter(|s| !s.is_empty()) {
            op.insert("vatin".to_string(), json!(v));
        }
        Value::Object(op)
    }

    fn kopecks(value: f64) -> Result<i64> {
        money::to_kopecks_signed(value)
            .ok_or_else(|| OpenKkmError::InvalidRequest("Недопустимая денежная сумма".into()))
    }

    fn fraction(quantity: f64, package: u32) -> Result<(u32, u32)> {
        let invalid = || OpenKkmError::InvalidRequest("Некорректная дробная часть упаковки".into());
        if quantity >= 1.0 && quantity.fract() == 0.0 && quantity <= f64::from(package) {
            return Ok((quantity as u32, package));
        }
        let decimal = quantity.to_string();
        let digits = decimal.strip_prefix("0.").ok_or_else(invalid)?;
        let mut numerator = digits.parse::<u64>().map_err(|_| invalid())?;
        let mut denominator = 10u64.checked_pow(digits.len() as u32).ok_or_else(invalid)?;
        for divisor in [2, 5] {
            while numerator % divisor == 0 && denominator % divisor == 0 {
                numerator /= divisor;
                denominator /= divisor;
            }
        }
        Ok((
            numerator.try_into().map_err(|_| invalid())?,
            denominator.try_into().map_err(|_| invalid())?,
        ))
    }

    fn build_atol_position(reg: &RegisterItem, type_check: i32) -> Result<(Value, bool)> {
        let mut has_marking = false;
        let quantity = reg.quantity;
        if !quantity.is_finite() || quantity <= 0.0 {
            return Err(OpenKkmError::InvalidRequest(
                "Количество товара должно быть положительным".into(),
            ));
        }
        if let Some(code) = reg.sign_calculation_object.filter(|c| *c > 33) {
            return Err(OpenKkmError::InvalidRequest(format!(
                "SignCalculationObject: неизвестный предмет расчёта {code} (ожидается 1..33)"
            )));
        }
        let (unit_code, unit) =
            Self::build_measurement_unit(reg.measure_of_quantity, reg.measurement_unit.as_deref());
        let cents = if reg.amount != 0.0 {
            Self::kopecks(reg.amount)?
        } else {
            money::line_kopecks(quantity, reg.price)
                .ok_or_else(|| {
                    OpenKkmError::InvalidRequest("Недопустимая цена или количество".into())
                })?
                .checked_sub(Self::kopecks(reg.skidka.unwrap_or_default())?)
                .ok_or_else(|| OpenKkmError::InvalidRequest("Переполнение суммы позиции".into()))?
        };
        if cents < 0 {
            return Err(OpenKkmError::InvalidRequest(
                "Отрицательная сумма позиции".into(),
            ));
        }
        let amount = cents as f64 / 100.0;
        let mut pos = json!({
            "type": "position",
            "name": reg.name,
            "price": reg.price,
            "quantity": quantity,
            "amount": amount,
            "department": reg.department.unwrap_or(1).max(1),
            "tax": { "type": Self::build_tax_type(reg.tax)? },
            "paymentMethod": Self::build_payment_method(reg.sign_method_calculation),
            "paymentObject": Self::build_payment_object(reg.sign_calculation_object),
            "measurementUnit": unit,
        });

        if let Some(ref gc) = reg.good_code_data {
            let text = [gc.try_bar_code.as_deref(), gc.bar_code.as_deref()]
                .into_iter()
                .flatten()
                .find(|code| !code.trim().is_empty());
            let engine = base64::engine::general_purpose::STANDARD;
            let invalid = || {
                OpenKkmError::InvalidRequest(
                    "Требуется полный код маркировки, тег 1162 не подходит".into(),
                )
            };
            let raw = if let Some(code) = text {
                Some(code.to_owned())
            } else if let Some(encoded) = gc
                .marking_code_base64
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let bytes = engine.decode(encoded).map_err(|_| invalid())?;
                Some(String::from_utf8(bytes).map_err(|_| invalid())?)
            } else {
                None
            };
            let b64_imc = raw
                .map(|code| {
                    let parsed = parse_marking_code(&code);
                    if !parsed.is_parsed || parsed.try_bar_code.is_empty() {
                        return Err(invalid());
                    }
                    Ok(engine.encode(parsed.try_bar_code))
                })
                .transpose()?;

            if let Some(imc_b64) = b64_imc {
                has_marking = true;
                let is_return = matches!(type_check, 1 | 3 | 11 | 13);
                let is_measured = reg.package_quantity.unwrap_or(0) > 0 || unit != "piece";
                let estimated_status = match (is_return, is_measured) {
                    (false, false) => "itemPieceSold",
                    (false, true) => "itemDryForSale",
                    (true, false) => "itemPieceReturn",
                    (true, true) => "itemDryReturn",
                };
                pos["imcParams"] = json!({
                    "imcType": "auto",
                    "imc": imc_b64,
                    "itemEstimatedStatus": estimated_status,
                    "imcModeProcessing": 0,
                });
            }
            // FFD 1.2 Permit Mode sectoral attributes (tag 1260: 1262/1263/1264/1265)
            if let Some(ref ind_attr) = gc
                .industry_props
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                pos["industryInfo"] = json!([{
                    "foivId": gc.props1262.as_deref().filter(|s| !s.is_empty()).unwrap_or("030"),
                    "date": gc.props1263.as_deref().filter(|s| !s.is_empty()).unwrap_or("21.11.2023"),
                    "number": gc.props1264.as_deref().filter(|s| !s.is_empty()).unwrap_or("1944"),
                    "industryAttribute": ind_attr,
                }]);
            }
        }

        if let Some(pkg) = reg.package_quantity {
            if pkg > 0 {
                let (numerator, denominator) = Self::fraction(quantity, pkg)?;
                pos["itemUnits"] = json!(unit_code);
                pos["fractionalQuantity"] =
                    json!({ "numerator": numerator,"denominator": denominator });
            }
        }

        if let Some(agent_info) = Self::build_agent_info(reg.agent_sign, reg.agent_data.as_ref())? {
            pos["agentInfo"] = agent_info;
        }
        if let Some(supplier_info) = Self::build_supplier_info(reg.purveyor_data.as_ref()) {
            pos["supplierInfo"] = supplier_info;
        }

        if let Some(ref country) = reg.country_of_origin {
            pos["countryCode"] = json!(country);
        }
        if let Some(ref gtd) = reg.customs_declaration {
            pos["customsDeclaration"] = json!(gtd);
        }
        if let Some(excise) = reg.excise_amount {
            pos["excise"] = json!(excise);
        }
        if let Some(ref extra) = reg.additional_attribute {
            pos["additionalAttribute"] = json!(extra);
        }
        Ok((pos, has_marking))
    }

    /// Результаты проверки КМ из ответа чека (`validateMarks`, тег 2106 в `itemInfoCheckResult.raw`)
    /// (таблица 111 приказа ФНС России № ЕД-7-20/662@) и предупреждение кассиру, если хотя бы
    /// один код не прошёл проверку («[М-]») или вернулось значение вне таблицы.
    fn marking_results(out: &Value) -> Option<(Vec<MarkingCodeValidationItem>, Option<String>)> {
        let arr = out.get("validateMarks").and_then(Value::as_array)?;
        let mut list = Vec::with_capacity(arr.len());
        let mut negative = 0usize;
        let mut unknown = 0usize;
        for item in arr {
            let code = item.get("code").and_then(Value::as_str).unwrap_or("");
            let raw = item
                .get("itemInfoCheckResult")
                .and_then(|v| v.get("raw"))
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok());
            let (res_val, desc) = match raw {
                Some(v) => {
                    match marking_check::check_outcome(v) {
                        CheckOutcome::Negative => negative += 1,
                        CheckOutcome::Unknown => unknown += 1,
                        CheckOutcome::Positive | CheckOutcome::NotChecked => {}
                    }
                    (v, marking_check::describe_2106(v))
                }
                None => (
                    0,
                    "Результат проверки КМ (тег 2106) ККТ не вернула".to_string(),
                ),
            };
            list.push(MarkingCodeValidationItem {
                name: String::new(),
                bar_code: code.to_string(),
                try_bar_code: code.to_string(),
                cis: parse_marking_code(code).cis,
                industry_props: None,
                validation_pr: None,
                validation_kkt: Some(ValidationKktResult {
                    validation_result: res_val,
                    decryption_result: desc,
                }),
            });
        }
        let mut parts = Vec::new();
        if negative > 0 {
            parts.push(format!(
                "кодов маркировки с отрицательным результатом проверки «[М-]»: {negative}"
            ));
        }
        if unknown > 0 {
            parts.push(format!(
                "кодов маркировки с результатом проверки вне таблицы 111 приказа ФНС России \
                 № ЕД-7-20/662@ (результат не определён): {unknown}"
            ));
        }
        let warning = (!parts.is_empty()).then(|| {
            format!(
                "Чек пробит, но {}. Подробности — в MarkingCodeValidation; сверьте статус этих \
                 кодов в личном кабинете «Честный ЗНАК»",
                parts.join("; ")
            )
        });
        Some((list, warning))
    }

    /// Compute official RF timezone tag 1011 (`1..=11`, where `2` = Moscow UTC+3)
    /// per FNS Order ЕД-7-20/236@.
    fn resolve_rf_timezone_tag(&self, explicit: Option<u8>) -> u8 {
        if let Some(z) = explicit.or(self.settings.timezone_zone) {
            return z.clamp(1, 11);
        }
        let offset_hours = Local::now().offset().local_minus_utc() / 3600;
        // UTC+2 -> 1, UTC+3 (MSK) -> 2, ..., UTC+12 -> 11
        (offset_hours - 1).clamp(1, 11) as u8
    }

    /// Synthesize FFD 1.2 correction check positions from `SumTax*` fields when a client
    /// submits a correction receipt without explicit `CheckStrings`.
    fn build_correction_fallback_items(req: &CommandRequest) -> Result<Vec<Value>> {
        let tax_buckets: &[(Option<f64>, &str, &str)] = &[
            (req.sum_tax22, "vat22", "Коррекция (НДС 22%)"),
            (req.sum_tax20, "vat20", "Коррекция (НДС 20%)"),
            (req.sum_tax18, "vat20", "Коррекция (НДС 20%)"),
            (req.sum_tax10, "vat10", "Коррекция (НДС 10%)"),
            (req.sum_tax7, "vat7", "Коррекция (НДС 7%)"),
            (req.sum_tax5, "vat5", "Коррекция (НДС 5%)"),
            (req.sum_tax0, "vat0", "Коррекция (НДС 0%)"),
            (req.sum_tax_none, "none", "Коррекция (без НДС)"),
            (req.sum_tax122, "vat122", "Коррекция (НДС 22/122)"),
            (req.sum_tax120, "vat120", "Коррекция (НДС 20/120)"),
            (req.sum_tax118, "vat120", "Коррекция (НДС 20/120)"),
            (req.sum_tax110, "vat110", "Коррекция (НДС 10/110)"),
            (req.sum_tax107, "vat107", "Коррекция (НДС 7/107)"),
            (req.sum_tax105, "vat105", "Коррекция (НДС 5/105)"),
        ];
        let mut out = Vec::new();
        for &(maybe_sum, tax_type, label) in tax_buckets {
            if let Some(sum) = maybe_sum.filter(|v| *v > 0.0) {
                let sum = Self::kopecks(sum)? as f64 / 100.0;
                out.push(json!({
                    "type": "position",
                    "name": req.correction_description.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(label),
                    "price": sum,
                    "quantity": 1.0,
                    "amount": sum,
                    "department": 1,
                    "tax": { "type": tax_type },
                    "paymentMethod": "fullPayment",
                    "paymentObject": "commodity",
                    "measurementUnit": "piece",
                }));
            }
        }
        Ok(out)
    }

    fn build_barcode_item(bc: &openkkm_core::api::PrintBarcode) -> Value {
        let bt = bc.barcode_type.to_lowercase();
        let mut item = json!({
            "type": "barcode",
            "barcodeType": bt,
            "barcode": bc.barcode,
        });
        // FNS Order ЕД-7-20/236@ mandates printed QR size >= 20x20 mm (scale >= 5 on 203 dpi tape)
        if bt == "qr" || bt == "qrcode" {
            item["barcodeType"] = json!("qr");
            item["scale"] = json!(5);
            item["alignment"] = json!("center");
        }
        item
    }

    fn build_register_check_task(&self, req: &CommandRequest) -> Result<Value> {
        let is_fiscal = req.command != "PrintDocument" && req.is_fiscal_check.unwrap_or(true);
        if !is_fiscal {
            let mut items = Vec::new();
            if let Some(ref lines) = req.check_strings {
                for line in lines {
                    if let Some(ref pt) = line.print_text {
                        let mut t = json!({
                            "type": "text",
                            "text": pt.text,
                            "font": pt.font.unwrap_or(0),
                        });
                        if let Some(inten) = pt.intensity {
                            t["doubleWidth"] = json!(inten > 10);
                        }
                        items.push(t);
                    }
                    if let Some(ref bc) = line.bar_code {
                        items.push(Self::build_barcode_item(bc));
                    }
                    if let Some(ref img) = line.print_image {
                        items.push(json!({
                            "type": "pixels",
                            "pixels": img.image,
                        }));
                    }
                    if line.end_page.unwrap_or(false) {
                        items.push(json!({ "type": "cut" }));
                    }
                }
            }
            return Ok(json!({
                "type": "nonFiscal",
                "items": items,
            }));
        }

        openkkm_core::requirements_2027::reject_unsupported(req, "Касса АТОЛ")?;
        let type_check = req.type_check.unwrap_or(0);
        let mut items = Vec::new();
        let mut any_marking = false;
        if let Some(ref lines) = req.check_strings {
            for line in lines {
                if let Some(ref pt) = line.print_text {
                    items.push(json!({
                        "type": "text",
                        "text": pt.text,
                        "font": pt.font.unwrap_or(0),
                    }));
                }
                if let Some(ref reg) = line.register {
                    let (pos, has_mark) = Self::build_atol_position(reg, type_check)?;
                    if has_mark {
                        any_marking = true;
                    }
                    items.push(pos);
                }
                if let Some(ref bc) = line.bar_code {
                    items.push(Self::build_barcode_item(bc));
                }
                if let Some(ref img) = line.print_image {
                    items.push(json!({
                        "type": "pixels",
                        "pixels": img.image,
                    }));
                }
            }
        }

        if matches!(type_check, 2 | 3 | 12 | 13)
            && !items.iter().any(|item| item["type"] == "position")
        {
            let fallback = Self::build_correction_fallback_items(req)?;
            if fallback.is_empty() {
                return Err(OpenKkmError::InvalidRequest(
                    "Нет позиций или сумм коррекции".into(),
                ));
            }
            items.extend(fallback);
        }

        let mut payments = Vec::new();
        for (kind, values) in [
            ("cash", &[req.cash][..]),
            (
                "electronically",
                &[
                    req.electronic_payment,
                    req.cash_less_type1,
                    req.cash_less_type2,
                    req.cash_less_type3,
                ][..],
            ),
            ("prepaid", &[req.advance_payment][..]),
            ("credit", &[req.credit][..]),
            ("other", &[req.cash_provision][..]),
        ] {
            let mut cents = 0i64;
            for &value in values.iter().flatten() {
                cents = cents
                    .checked_add(Self::kopecks(value)?)
                    .filter(|_| value >= 0.0)
                    .ok_or_else(|| {
                        OpenKkmError::InvalidRequest("Некорректная сумма оплаты".into())
                    })?;
            }
            if cents > 0 {
                payments.push(json!({"type":kind,"sum":cents as f64 / 100.0}));
            }
        }

        let mut task = json!({
            "type": Self::build_receipt_type(type_check)?,
            "electronically": req.not_print.unwrap_or(false),
            "operator": Self::build_operator(req.cashier_name.as_deref(), req.cashier_vatin.as_deref()),
            "items": items,
            "payments": payments,
        });

        if let Some(taxation) = Self::build_taxation_type(req.tax_variant.as_deref())? {
            task["taxationType"] = json!(taxation);
        }
        if any_marking {
            task["validateMarks"] = json!(true);
        }
        // FNS Order ЕД-7-20/236@: Tag 1011 (RF timezone 1..=11) — required for marking notifications
        // and emitted whenever marking is present or TimeZone is explicitly configured.
        if any_marking || req.time_zone.is_some() || self.settings.timezone_zone.is_some() {
            task["timeZone"] = json!(self.resolve_rf_timezone_tag(req.time_zone));
        }
        // FNS Order ЕД-7-20/236@: Tag 2040 (reference fiscal doc number)
        if let Some(fd_ref) = req.fiscal_doc_number_ref.filter(|&n| n > 0) {
            task["fiscalDocumentNumber"] = json!(fd_ref);
        }
        // FNS Order ЕД-7-20/236@: Tag 1234/1235/1082/1236/1237/1238 (detailed non-cash payments).
        // Тег 1234 передаётся, только если он полон (сумма записей равна тегу 1081) и у каждой
        // записи есть обязательный идентификатор оплаты (тег 1237); иначе — только тег 1081.
        if let Some(nc_list) = openkkm_core::digital_ruble::device_details(req) {
            let nc_arr: Vec<Value> = nc_list
                .iter()
                .map(|p| {
                    let mut entry = json!({
                        "sum": money::round_rub(p.sum).unwrap_or_default(),
                        "method": p.method,
                        "id": p.id.as_deref().unwrap_or_default().trim(),
                    });
                    if let Some(info) = p
                        .additional_info
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        entry["additionalInfo"] = json!(info.trim());
                    }
                    entry
                })
                .collect();
            task["nonCashPayments"] = Value::Array(nc_arr);
        }
        // Client info (supports both retail email/phone AND B2B client INN + name without email!)
        let has_addr = req
            .client_address
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_info = req
            .client_info
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_inn = req
            .client_inn
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        if has_addr || has_info || has_inn {
            let mut ci = serde_json::Map::new();
            if let Some(addr) = req
                .client_address
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                ci.insert("emailOrPhone".to_string(), json!(addr.trim()));
            }
            if let Some(name) = req.client_info.as_deref().filter(|s| !s.trim().is_empty()) {
                ci.insert("name".to_string(), json!(name.trim()));
            }
            if let Some(inn) = req.client_inn.as_deref().filter(|s| !s.trim().is_empty()) {
                ci.insert("vatin".to_string(), json!(inn.trim()));
            }
            task["clientInfo"] = Value::Object(ci);
        }
        // Receipt-level settlement place (tag 1187), address (tag 1009), internet flag (tag 1125), sender email (tag 1117)
        if let Some(place) = req.place_market.as_deref().filter(|s| !s.trim().is_empty()) {
            task["paymentsPlace"] = json!(place.trim());
        }
        if let Some(addr) = req
            .address_settle
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            task["paymentsAddress"] = json!(addr.trim());
        }
        if req.internet_mode == Some(true) {
            task["internet"] = json!(true);
        }
        if let Some(email) = req.sender_email.as_deref().filter(|s| !s.trim().is_empty()) {
            task["senderEmail"] = json!(email.trim());
        }
        // Receipt-level agent & supplier attributes (tags 1057, 1222, 1224, 1226)
        if let Some(agent_info) = Self::build_agent_info(req.agent_sign, req.agent_data.as_ref())? {
            task["agentInfo"] = agent_info;
        }
        if let Some(supplier_info) = Self::build_supplier_info(req.purveyor_data.as_ref()) {
            task["supplierInfo"] = supplier_info;
        }
        if let Some(ref extra) = req.additional_attribute {
            task["additionalAttribute"] = json!(extra);
        }
        if let Some(ref ua) = req.user_attribute {
            task["userAttribute"] = json!({ "name": ua.name, "value": ua.value });
        }
        if matches!(type_check, 2 | 3 | 12 | 13) {
            let date = req
                .correction_base_date
                .as_deref()
                .unwrap_or_default()
                .trim();
            let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .or_else(|_| chrono::NaiveDate::parse_from_str(date, "%d.%m.%Y"))
                .map_err(|_| {
                    OpenKkmError::InvalidRequest(
                        "Укажите корректную дату основания коррекции".into(),
                    )
                })?;
            task["correctionBaseDate"] = json!(date.to_string());
            let number = req
                .correction_base_number
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            task["correctionType"] = json!(match req.correction_type.unwrap_or(0) {
                0 => "self",
                1 if number.is_some() => "instruction",
                1 =>
                    return Err(OpenKkmError::InvalidRequest(
                        "Не указан номер предписания для коррекции".into()
                    )),
                _ =>
                    return Err(OpenKkmError::InvalidRequest(
                        "Неизвестный тип коррекции".into()
                    )),
            });
            if let Some(number) = number {
                task["correctionBaseNumber"] = json!(number);
            }
            if let Some(desc) = req
                .correction_description
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                task["correctionBaseName"] = json!(desc.trim());
            }
        }
        Ok(task)
    }

    fn format_qr_datetime(raw: &str) -> String {
        // Convert ISO "2026-12-23T22:58:00+03:00" or "2026.12.23 22:58:00" -> FNS QR "20261223T2258"
        let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
        if digits.len() >= 12 {
            format!("{}T{}", &digits[..8], &digits[8..12])
        } else {
            raw.to_string()
        }
    }

    fn apply_fiscal_params(resp: &mut CommandResponse, atol_json: &Value, type_check: Option<i32>) {
        let fp = atol_json.get("fiscalParams").unwrap_or(atol_json);
        if let Some(n) = fp.get("fiscalDocumentNumber").and_then(Value::as_u64) {
            resp.check_number = Some(n);
        }
        if let Some(n) = fp.get("shiftNumber").and_then(Value::as_u64) {
            resp.session_number = Some(n);
        }
        if let Some(n) = fp.get("fiscalReceiptNumber").and_then(Value::as_u64) {
            resp.session_check_number = Some(n);
        }
        if let Some(qr) = fp
            .get("qr")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            resp.qr_code = Some(qr.to_string());
        } else if let (Some(dt), Some(fn_num), Some(fd), Some(fpd)) = (
            fp.get("fiscalDocumentDateTime").and_then(Value::as_str),
            fp.get("fnNumber").and_then(Value::as_str),
            fp.get("fiscalDocumentNumber").and_then(Value::as_u64),
            fp.get("fiscalDocumentSign").and_then(Value::as_str),
        ) {
            let sum = fp.get("total").and_then(Value::as_f64).unwrap_or(0.0);
            let qr_dt = Self::format_qr_datetime(dt);
            let n_op = match type_check.unwrap_or(0) {
                0 | 2 => 1,
                1 | 3 => 2,
                10 | 12 => 3,
                11 | 13 => 4,
                _ => 1,
            };
            resp.qr_code = Some(format!(
                "t={qr_dt}&s={sum:.2}&fn={fn_num}&i={fd}&fp={fpd}&n={n_op}"
            ));
        }
    }
}

impl Atol5Driver {
    /// Инициализация (GetDataKKT/DeviceTest) внутри внешней команды.
    async fn init_inner(&mut self) -> Result<()> {
        let status = self
            .run_json_task(
                &json!({ "type": "getDeviceStatus" }),
                Duration::from_secs(10),
            )
            .await?;
        // Заводской номер ККТ читается до проверки блокировки: несверенная операция могла
        // остаться от прежнего экземпляра драйвера для этой ККТ на другом транспорте. Нет
        // номера в getDeviceStatus — он читается из getDeviceInfo.
        let mut device_info = None;
        let mut serial = Self::serial_of(&status);
        if serial.is_none() {
            device_info = self
                .run_json_task(&json!({ "type": "getDeviceInfo" }), Duration::from_secs(5))
                .await
                .ok();
            serial = device_info.as_ref().and_then(Self::serial_of);
        }
        if let Some(sn) = serial {
            self.learn_kkt_serial(&sn);
        }
        // Сверка — под блокировкой ККТ с повторным чтением реестра.
        let owner = self.current_kkt().map(str::to_string);
        let hold = match owner.as_deref() {
            Some(sn) => {
                let hold = Self::hold_kkt(&self.kkt_hold, sn, Duration::ZERO).await?;
                self.refresh_pending_from_registry(sn);
                Some(hold)
            }
            None => None,
        };
        if self.indeterminate_fiscal_op.load(Ordering::SeqCst) {
            // Блокировка снимается только сверкой номера последнего ФД, а не любым
            // ответом о состоянии кассы.
            if let Reconciled::Unverified { fd, reason } = self.reconcile_pending().await? {
                return Err(Self::blocked(&format!(
                    "{reason}; сверьте вручную ФД №{fd}"
                )));
            }
        }
        drop(hold);
        let root = status.get("deviceInfo").unwrap_or(&status);
        if let Some(fn_num) = root
            .get("fnNumber")
            .or_else(|| status.get("fnNumber"))
            .and_then(Value::as_str)
        {
            self.cached_info.fn_number = fn_num.to_string();
            self.cached_info.fn_is_fiscal = !fn_num.is_empty();
        }
        if let Some(inn) = root.get("inn").and_then(Value::as_str) {
            self.cached_info.inn_organization = inn.to_string();
        }
        if let Some(reg) = root.get("registrationNumber").and_then(Value::as_str) {
            self.cached_info.reg_number = reg.to_string();
        }
        if let Some(fw) = root
            .get("firmwareVersion")
            .or_else(|| root.get("configurationVersion"))
            .and_then(Value::as_str)
        {
            self.cached_info.firmware_version = fw.to_string();
        }
        let status_obj = status
            .get("deviceStatus")
            .or_else(|| status.get("status"))
            .unwrap_or(&status);
        if let Some(paper) = status_obj
            .get("paperPresent")
            .or_else(|| status.get("paperPresent"))
            .and_then(Value::as_bool)
        {
            self.cached_info.paper_over = !paper;
        }
        // Состояние смены берётся только из ответа ККТ в этом опросе: без него — «неизвестно»
        // (а не прежнее или начальное значение), иначе непрочитанная смена сошла бы за
        // закрытую и обновление сервера выполнилось бы при открытой смене.
        self.cached_info.session_state = status_obj
            .get("shiftState")
            .or_else(|| status.get("shiftState"))
            .and_then(Value::as_str)
            .map_or(SHIFT_UNKNOWN, shift_state_code);

        // In DTO10 mode:
        // 1) Populate static registration/device/FN requisites once until filled (serial, INN, RegNumber, FN).
        // 2) Always refresh dynamic shift & OFD state so GetDataKKT/List reflect live changes.
        if matches!(self.backend, AtolBackend::Dto10(_)) {
            if self.cached_info.kkt_number.is_empty()
                || self.cached_info.inn_organization.is_empty()
                || self.cached_info.reg_number.is_empty()
                || self.cached_info.fn_number.is_empty()
            {
                let info = match device_info.take() {
                    Some(info) => Ok(info),
                    None => {
                        self.run_json_task(
                            &json!({ "type": "getDeviceInfo" }),
                            Duration::from_secs(5),
                        )
                        .await
                    }
                };
                if let Ok(info) = info {
                    let d = info.get("deviceInfo").unwrap_or(&info);
                    if let Some(sn) = Self::serial_of(&info) {
                        // Номер ККТ, ставший известным здесь, тоже сверяется с реестром.
                        self.learn_kkt_serial(&sn);
                    }
                    if let Some(fw) = d
                        .get("configurationVersion")
                        .or_else(|| d.get("firmwareVersion"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.cached_info.firmware_version = fw.trim().to_string();
                    }
                }
                if let Ok(reg) = self
                    .run_json_task(
                        &json!({ "type": "getRegistrationInfo" }),
                        Duration::from_secs(5),
                    )
                    .await
                {
                    let root = reg
                        .get("registrationInfo")
                        .or_else(|| reg.get("payload"))
                        .unwrap_or(&reg);
                    if let Some(org) = root.get("organization") {
                        if let Some(v) = org
                            .get("vatin")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.inn_organization = v.trim().to_string();
                        }
                        if let Some(n) = org
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.name_organization = n.trim().to_string();
                        }
                        if let Some(a) = org
                            .get("address")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.address_settle = a.trim().to_string();
                        }
                    } else if let Some(v) = root
                        .get("vatin")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.cached_info.inn_organization = v.trim().to_string();
                    }
                    if let Some(dev) = root.get("device") {
                        if let Some(rn) = dev
                            .get("registrationNumber")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.reg_number = rn.trim().to_string();
                        }
                        if let Some(ffd) = dev
                            .get("ffdVersion")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.ffd_version = ffd.trim().to_string();
                            self.cached_info.ffd_version_kkt = ffd.trim().to_string();
                        }
                    } else if let Some(rn) = root
                        .get("registrationNumber")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.cached_info.reg_number = rn.trim().to_string();
                    }
                    if let Some(ofd) = root.get("ofd") {
                        if let Some(v) = ofd
                            .get("vatin")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.inn_ofd = v.trim().to_string();
                        }
                    }
                }
                if let Ok(fn_info) = self
                    .run_json_task(&json!({ "type": "getFnInfo" }), Duration::from_secs(5))
                    .await
                {
                    let f = fn_info.get("fnInfo").unwrap_or(&fn_info);
                    if let Some(fn_num) = f
                        .get("serial")
                        .or_else(|| f.get("fnNumber"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.cached_info.fn_number = fn_num.trim().to_string();
                        self.cached_info.fn_is_fiscal = true;
                    }
                    if let Some(end) = f.get("validityDate").and_then(Value::as_str) {
                        self.cached_info.fn_date_end = end.to_string();
                    }
                }
            }
            if let Ok(sh) = self
                .run_json_task(&json!({ "type": "getShiftStatus" }), Duration::from_secs(5))
                .await
            {
                let s = sh.get("shiftStatus").unwrap_or(&sh);
                if let Some(state) = s.get("state").and_then(Value::as_str) {
                    self.cached_info.session_state = shift_state_code(state);
                }
            }
            if let Ok(ofd) = self
                .run_json_task(
                    &json!({ "type": "ofdExchangeStatus" }),
                    Duration::from_secs(5),
                )
                .await
            {
                let st = ofd.get("status").unwrap_or(&ofd);
                if let Some(cnt) = st.get("notSentCount").and_then(Value::as_u64) {
                    self.cached_info.ofd_num_error_doc = cnt;
                }
                if let Some(dt) = st.get("notSentFirstDocDateTime").and_then(Value::as_str) {
                    self.cached_info.ofd_date_error_doc = dt.to_string();
                }
                if let Some(err) = ofd
                    .get("errors")
                    .and_then(|e| e.get("ofd"))
                    .and_then(|o| o.get("description"))
                    .and_then(Value::as_str)
                {
                    if !err.is_empty() && err != "Ошибок нет" {
                        self.cached_info.ofd_error = err.to_string();
                    }
                }
            }
        }
        Ok(())
    }

    async fn execute_inner(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;
        let timeout = Duration::from_secs(
            request
                .timeout
                .unwrap_or(60)
                .clamp(5, protocol::MAX_TIMEOUT_SECS),
        );

        match request.command.as_str() {
            "DeviceTest" | "GetDataKKT" => {
                self.init_inner().await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                // Сообщение о сверке — только для той же ККТ, что подключена сейчас.
                let reconciled = self
                    .last_reconciled
                    .take()
                    .filter(|(owner, _)| owner.is_none() || owner.as_deref() == self.current_kkt());
                if let Some((_, fd)) = reconciled {
                    resp.message = format!(
                        "Сверка АТОЛ: неподтверждённая фискальная операция пробита, ФД №{fd}"
                    );
                }
                resp.line_length = Some(self.settings.line_length);
                resp.info = Some(self.cached_info.clone());
                Ok(resp)
            }
            "GetLineLength" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.line_length = Some(self.settings.line_length);
                Ok(resp)
            }
            "OpenShift" => {
                let task = json!({
                    "type": "openShift",
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                });
                let out = self.run_json_task(&task, timeout).await?;
                self.cached_info.session_state = 2;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "CloseShift" => {
                let task = json!({
                    "type": "closeShift",
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                });
                let out = self.run_json_task(&task, timeout).await?;
                self.cached_info.session_state = 1;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "XReport" | "ReportX" => {
                let out = self
                    .run_json_task(&json!({ "type": "reportX" }), timeout)
                    .await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "OfdReport" => {
                let out = self
                    .run_json_task(&json!({ "type": "reportOfdExchangeStatus" }), timeout)
                    .await?;
                if let Ok(ofd) = self
                    .run_json_task(
                        &json!({ "type": "ofdExchangeStatus" }),
                        Duration::from_secs(5),
                    )
                    .await
                {
                    let st = ofd.get("status").unwrap_or(&ofd);
                    if let Some(cnt) = st.get("notSentCount").and_then(Value::as_u64) {
                        self.cached_info.ofd_num_error_doc = cnt;
                    }
                    if let Some(dt) = st.get("notSentFirstDocDateTime").and_then(Value::as_str) {
                        self.cached_info.ofd_date_error_doc = dt.to_string();
                    }
                }
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                resp.info = Some(self.cached_info.clone());
                Ok(resp)
            }
            "OpenCashDrawer" | "PrintOpenCashDrawer" => {
                let _ = self
                    .run_json_task(&json!({ "type": "openCashDrawer" }), timeout)
                    .await?;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "DepositingCash" => {
                let task = json!({
                    "type": "cashIn",
                    "cashSum": request.amount.unwrap_or(0.0),
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                });
                let out = self.run_json_task(&task, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "PaymentCash" => {
                let task = json!({
                    "type": "cashOut",
                    "cashSum": request.amount.unwrap_or(0.0),
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                });
                let out = self.run_json_task(&task, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "RegisterCheck" | "PrintDocument" => {
                let task = self.build_register_check_task(request)?;
                let fiscal = task["type"] != "nonFiscal";
                let out = if fiscal {
                    self.run_receipt(request, &task, timeout).await?
                } else {
                    self.run_json_task(&task, timeout).await?
                };
                // Print extra non-fiscal copies if NumberCopies > 1
                let copies = request.number_copies.unwrap_or(1);
                if copies > 1 && !fiscal {
                    for _ in 1..copies.min(5) {
                        let _ = self.run_json_task(&task, timeout).await;
                    }
                }
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                if fiscal {
                    Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                }
                resp.cash = request.cash;
                resp.electronic_payment = request.electronic_payment;
                resp.advance_payment = request.advance_payment;
                resp.credit = request.credit;
                resp.cash_provision = request.cash_provision;

                // Результаты проверки КМ (тег 2106), если ККТ их вернула.
                if let Some((list, warning)) = Self::marking_results(&out) {
                    resp.marking_code_validation = Some(list);
                    if resp.message.is_empty() {
                        if let Some(warning) = warning {
                            resp.message = warning;
                        }
                    }
                }
                Ok(resp)
            }
            "GetCounters" => {
                let out = self
                    .run_json_task(&json!({ "type": "getShiftTotals" }), timeout)
                    .await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                let mut counters = Vec::new();
                if let Some(sell) = out.get("sell") {
                    counters.push(CounterEntry {
                        counters_type: "Shift".to_string(),
                        receipt_type: "Sell".to_string(),
                        count: sell.get("count").and_then(Value::as_u64).unwrap_or(0),
                        sum: sell.get("sum").and_then(Value::as_f64).unwrap_or(0.0),
                        ..Default::default()
                    });
                }
                resp.counters = Some(counters);
                Ok(resp)
            }
            "GetDataCheck" => {
                let fd = request.fiscal_number.unwrap_or(0);
                let out = self
                    .run_json_task(
                        &json!({
                            "type": "getFiscalDocument",
                            "fiscalDocumentNumber": fd,
                            "print": request.number_copies.unwrap_or(0) > 0,
                        }),
                        timeout,
                    )
                    .await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                resp.slip = out.get("text").and_then(Value::as_str).map(String::from);
                Ok(resp)
            }
            "RestartKKT" => {
                let message = self.restart_kkt(timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.message = message;
                Ok(resp)
            }
            "KkmRegOfd" => {
                let Some(ref reg) = request.reg_kkm_ofd else {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        "Не передан объект RegKkmOfd",
                    ));
                };
                let task = json!({
                    "type": if reg.command.eq_ignore_ascii_case("ChangeFn") { "fnChange" } else { "registration" },
                    "organization": {
                        "name": reg.name_organization.as_deref().unwrap_or(""),
                        "vatin": reg.inn_organization.as_deref().unwrap_or(""),
                        "address": reg.address_settle.as_deref().unwrap_or(""),
                        "email": reg.sender_email.as_deref().unwrap_or(""),
                    },
                    "ofd": {
                        "name": reg.name_ofd.as_deref().unwrap_or(""),
                        "vatin": reg.inn_ofd.as_deref().unwrap_or(""),
                        "host": reg.url_server_ofd.as_deref().unwrap_or(""),
                        "port": reg.port_server_ofd.as_deref().and_then(|p| p.parse::<u16>().ok()).unwrap_or(7777),
                    },
                    "device": {
                        "registrationNumber": reg.reg_number.as_deref().unwrap_or(""),
                        "ofdChannel": "auto",
                        "offlineMode": reg.offline_mode.unwrap_or(false),
                        "internet": reg.internet_mode.unwrap_or(false),
                        "bso": reg.bso_mode.unwrap_or(false),
                        "service": reg.service_mode.unwrap_or(false),
                        "excise": reg.sale_excisable_goods.unwrap_or(false),
                    }
                });
                let out = self.run_json_task(&task, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "DoAdditionalAction" => {
                let action = request.additional_actions.as_deref().unwrap_or("");
                match action {
                    "ConfirmFiscalReconciled" => {
                        // Явное подтверждение оператора после ручной сверки по ФН. Снимается
                        // только блокировка ККТ, подтверждённой в этом соединении: подсказка
                        // по транспорту для другой ККТ отбрасывается при определении ККТ, а
                        // запись той ККТ в реестре остаётся.
                        let Ok(owner) = self.ensure_kkt_identified().await else {
                            return Err(OpenKkmError::DeviceInactive(
                                "АТОЛ: не удалось определить ККТ (заводской номер не получен), \
                                 сверка невозможна — блокировка не снята. Проверьте связь с ККТ \
                                 и повторите"
                                    .into(),
                            ));
                        };
                        // Снятие блокировки — под блокировкой ККТ, по свежему состоянию реестра.
                        let _hold = match owner.as_deref() {
                            Some(sn) => {
                                let hold =
                                    Self::hold_kkt(&self.kkt_hold, sn, Duration::ZERO).await?;
                                self.refresh_pending_from_registry(sn);
                                Some(hold)
                            }
                            None => None,
                        };
                        if self.indeterminate_fiscal_op.load(Ordering::SeqCst) {
                            tracing::warn!("АТОЛ: блокировка фискальных операций снята оператором");
                        }
                        self.clear_pending();
                        Ok(CommandResponse::ok(&request.command, id_cmd, num))
                    }
                    "CancelOpenedCheck" | "ClearCheck" => {
                        // Отмена — под блокировкой ККТ, после сверки предыдущей операции: открытый
                        // документ может принадлежать операции другого экземпляра драйвера.
                        let owner = self.ensure_kkt_identified().await?;
                        let _hold = match owner.as_deref() {
                            Some(sn) => Some(Self::hold_kkt(&self.kkt_hold, sn, timeout).await?),
                            None => None,
                        };
                        self.ensure_fiscal_ready_locked(owner.as_deref()).await?;
                        self.cancel_open_document_locked(owner.as_deref(), timeout)
                            .await?;
                        Ok(CommandResponse::ok(&request.command, id_cmd, num))
                    }
                    "RestartKKT" => {
                        let message = self.restart_kkt(timeout).await?;
                        let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                        resp.message = message;
                        Ok(resp)
                    }
                    _ => Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        format!("Неизвестное дополнительное действие АТОЛ: {action}"),
                    )),
                }
            }
            other => Err(OpenKkmError::UnsupportedCommand(format!(
                "АТОЛ 5.x не поддерживает команду {other}"
            ))),
        }
    }
}

#[async_trait]
impl DeviceDriver for Atol5Driver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    /// Та же сборка JSON-задания, что и в RegisterCheck, но без отправки в ККТ:
    /// все проверки (признак агента, ставки НДС, коррекция, маркировка) срабатывают
    /// до эквайринга.
    fn validate_check(&self, request: &CommandRequest) -> Result<()> {
        if !matches!(request.command.as_str(), "RegisterCheck" | "") {
            return Ok(());
        }
        let task = self.build_register_check_task(request)?;
        self.check_frame_limit(&task)?;
        if task["type"] != "nonFiscal" && self.indeterminate_fiscal_op.load(Ordering::SeqCst) {
            return Err(Self::blocked("чек не будет принят до сверки"));
        }
        Ok(())
    }

    /// Перед оплатой по карте — та же проверка, что и перед отправкой чека: сборка и
    /// сериализация задания (лимит кадра), определение ККТ по заводскому номеру (и сверка с
    /// ожидаемым номером), проверка реестра и сверка предыдущей операции. Отказ здесь — до
    /// списания денег.
    async fn prepare_check(&mut self, request: &CommandRequest) -> Result<()> {
        if !matches!(request.command.as_str(), "RegisterCheck" | "") {
            return Ok(());
        }
        let task = self.build_register_check_task(request)?;
        self.check_frame_limit(&task)?;
        if task["type"] == "nonFiscal" {
            return Ok(());
        }
        self.begin_command(Some(request)).await;
        let result = self.ensure_fiscal_ready().await.map(|_| ());
        self.end_command().await;
        result
    }

    async fn init(&mut self) -> Result<()> {
        self.begin_command(None).await;
        let result = self.init_inner().await;
        self.end_command().await;
        result
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        self.begin_command(Some(request)).await;
        let result = self.execute_inner(request).await;
        self.end_command().await;
        result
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
            firmware_version: self.cached_info.firmware_version.clone(),
            ip,
            port,
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            kkt_number: self.cached_info.kkt_number.clone(),
            inn: self.cached_info.inn_organization.clone(),
            inn_kkm: self.cached_info.inn_organization.clone(),
            reg_number: self.cached_info.reg_number.clone(),
            fn_number: self.cached_info.fn_number.clone(),
            inn_ofd: self.cached_info.inn_ofd.clone(),
            name_organization: self.cached_info.name_organization.clone(),
            address_settle: self.cached_info.address_settle.clone(),
            tax_variant: self.cached_info.tax_variant.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            bso_mode: self.cached_info.bso_mode,
            service_mode: self.cached_info.service_mode,
            ofd_error: self.cached_info.ofd_error.clone(),
            ofd_num_error_doc: self.cached_info.ofd_num_error_doc,
            ofd_date_error_doc: self.cached_info.ofd_date_error_doc.clone(),
            fn_date_end: self.cached_info.fn_date_end.clone(),
            fn_mem_overflowl: self.cached_info.fn_mem_overflowl,
            fn_is_fiscal: self.cached_info.fn_is_fiscal,
            paper_over: self.cached_info.paper_over,
            ffd_version: self.cached_info.ffd_version.clone(),
            ffd_version_fn: self.cached_info.ffd_version_fn.clone(),
            ffd_version_kkt: self.cached_info.ffd_version_kkt.clone(),
            is_register_check: true,
        }
    }

    /// Блокирующий вызов DTO10 после тайм-аута продолжается в DLL: до его возврата
    /// устройство нельзя считать свободным (замена, остановка, переподключение).
    fn operation_in_flight(&self) -> bool {
        self.dll_busy.load(Ordering::SeqCst)
    }

    async fn reset_connection(&mut self) {
        self.connection_changed();
        match &mut self.backend {
            AtolBackend::Dto10(sess) => {
                if let Ok(guard) = Arc::clone(sess).try_lock_owned() {
                    let close = tokio::task::spawn_blocking(move || guard.close());
                    let _ = tokio::time::timeout(Duration::from_millis(250), close).await;
                } else {
                    tracing::warn!(
                        "АТОЛ: сессия DTO10 занята незавершённым вызовом — закрытие отложено до его окончания"
                    );
                }
            }
            AtolBackend::Native(transport) => {
                transport.disconnect().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::api::{CheckString, GoodCodeData};
    use openkkm_core::config::{DeviceKind, TransportConfig};
    use openkkm_transport::mock::MockTransport;

    fn test_driver() -> Atol5Driver {
        let cfg = DeviceConfig {
            num_device: 1,
            id_device: "atol-test".to_string(),
            name: "АТОЛ 55Ф".to_string(),
            kind: DeviceKind::Atol5,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: Some(AtolDeviceSettings::default()),
            dreamkas: None,
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
            atol_online: None,
        };
        Atol5Driver::new(cfg, Box::new(MockTransport::new("mock-atol")))
    }

    /// Тайм-аут, который наступает только после того, как вызов DLL действительно начался
    /// (событие `started`), — тест не зависит от скорости запуска блокирующей задачи.
    fn started_then_timeout() -> (
        impl std::future::Future<Output = ()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        (
            async move {
                let _ = started_rx.await;
            },
            started_tx,
        )
    }

    #[tokio::test]
    async fn timed_out_dll_keeps_exclusive_session() {
        let session = Arc::new(Mutex::new(()));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (deadline, started) = started_then_timeout();
        let busy = Arc::new(AtomicBool::new(false));
        let result = Atol5Driver::run_dto_call_until(
            &session,
            &busy,
            None,
            Duration::from_millis(20),
            deadline,
            move |_| {
                let _ = started.send(());
                // Вызов DLL «завис» до сигнала теста (или до завершения теста).
                let _ = wait.recv();
                Ok(json!({}))
            },
        )
        .await;
        assert!(matches!(result, Err(OpenKkmError::Timeout { .. })));
        assert!(session.try_lock().is_err());
        assert!(
            Atol5Driver::run_dto_call(&session, &busy, None, Duration::from_secs(1), |_| Ok(
                json!({})
            ))
            .await
            .is_err()
        );
        let _ = release.send(());
        assert!(
            tokio::time::timeout(Duration::from_secs(30), session.lock())
                .await
                .is_ok()
        );
    }

    /// Тайм-аут во время вызова DLL: вызов продолжается, и до его возврата драйвер сообщает
    /// об операции на устройстве — сервер не разрешит замену/остановку устройства.
    /// Порядок задан событиями (вызов начался → тайм-аут → проверка → освобождение), а не
    /// задержками: тест детерминирован на любой загрузке машины.
    #[tokio::test]
    async fn timed_out_dll_call_keeps_operation_in_flight() {
        let drv = test_driver();
        let session = Arc::new(Mutex::new(()));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (deadline, started) = started_then_timeout();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel::<()>();
        assert!(!drv.operation_in_flight());
        let result = Atol5Driver::run_dto_call_until(
            &session,
            &drv.dll_busy,
            None,
            Duration::from_millis(20),
            deadline,
            move |_| {
                let _ = started.send(());
                let _ = wait.recv();
                let _ = finished_tx.send(());
                Ok(json!({}))
            },
        )
        .await;
        assert!(matches!(result, Err(OpenKkmError::Timeout { .. })));
        assert!(drv.operation_in_flight(), "вызов DLL ещё идёт");
        tokio::task::yield_now().await;
        assert!(drv.operation_in_flight(), "вызов DLL ещё идёт");
        let _ = release.send(());
        // Вызов DLL вернулся; признак снимается при освобождении сессии сразу после возврата.
        assert!(tokio::time::timeout(Duration::from_secs(30), finished_rx)
            .await
            .is_ok_and(|r| r.is_ok()));
        let freed = tokio::time::timeout(Duration::from_secs(30), session.lock()).await;
        assert!(freed.is_ok(), "сессия освобождена после возврата DLL");
        drop(freed);
        assert!(!drv.operation_in_flight(), "вызов DLL завершился");
        // Успешный вызов не оставляет признак.
        let ok = Atol5Driver::run_dto_call(
            &session,
            &drv.dll_busy,
            None,
            Duration::from_secs(30),
            |_| Ok(json!({})),
        )
        .await;
        assert!(ok.is_ok());
        assert!(!drv.operation_in_flight());
    }

    fn shared_cfg(id: &str) -> DeviceConfig {
        let mut cfg = test_driver().config;
        cfg.id_device = id.to_string();
        cfg
    }

    /// Несверенная операция переживает пересоздание драйвера для того же устройства:
    /// новый экземпляр блокирует фискальные операции до сверки.
    #[tokio::test]
    async fn pending_fiscal_op_survives_driver_recreation() -> Result<()> {
        const KKT: &str = "00106700000000-recreate-same";
        let cfg = shared_cfg("atol-shared-recreate");
        let (mock, _) = scripted_kkt(|kind, _| match kind {
            "getDeviceInfo" => Some(json!({"deviceInfo":{"serial": KKT}})),
            "getFnStatus" => {
                Some(json!({"fnStatus":{"fiscalDocumentNumber": 50, "serial": FN_SERIAL}}))
            }
            "sell" => None,
            _ => Some(json!({})),
        });
        let mut first = Atol5Driver::new_shared(cfg.clone(), Box::new(mock));
        assert!(matches!(
            first
                .run_json_task(&json!({"type":"sell"}), Duration::from_millis(200))
                .await,
            Err(OpenKkmError::Indeterminate(_))
        ));
        drop(first);
        let (mock, seen) = scripted_kkt(|kind, _| match kind {
            "getDeviceInfo" => Some(json!({"deviceInfo":{"serial": KKT}})),
            _ => Some(json!({})),
        });
        let mut second = Atol5Driver::new_shared(cfg.clone(), Box::new(mock));
        assert!(second.indeterminate_fiscal_op.load(Ordering::SeqCst));
        assert!(second.validate_check(&sale_request()).is_err());
        // getFnStatus без номера ФД — сверка невозможна, продажа не отправляется.
        let blocked = second
            .run_json_task(&json!({"type":"sell"}), Duration::from_millis(200))
            .await;
        assert!(
            matches!(&blocked, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не сверена")),
            "{blocked:?}"
        );
        assert_eq!(
            seen.lock()
                .map(|g| g.iter().filter(|k| *k == "sell").count())
                .unwrap_or(1),
            0
        );
        second
            .execute(&CommandRequest {
                command: "DoAdditionalAction".into(),
                additional_actions: Some("ConfirmFiscalReconciled".into()),
                ..Default::default()
            })
            .await?;
        let third = Atol5Driver::new_shared(cfg, Box::new(MockTransport::new("mock-atol")));
        assert!(!third.indeterminate_fiscal_op.load(Ordering::SeqCst));
        Ok(())
    }

    /// Та же ККТ (по заводскому номеру) на другом транспорте: блокировка восстанавливается
    /// при инициализации нового драйвера.
    #[tokio::test]
    async fn pending_fiscal_op_follows_kkt_serial() -> Result<()> {
        const KKT: &str = "00106700000001-recreate";
        let (mock, _) = scripted_kkt(|kind, _| match kind {
            "getDeviceStatus" => Some(json!({"deviceInfo":{"serial": KKT}})),
            "getFnStatus" => {
                Some(json!({"fnStatus":{"fiscalDocumentNumber": 50, "serial": FN_SERIAL}}))
            }
            "sell" => None,
            _ => Some(json!({})),
        });
        let mut first = Atol5Driver::new_shared(shared_cfg("atol-serial-a"), Box::new(mock));
        first.init().await?;
        assert!(first
            .run_json_task(&json!({"type":"sell"}), Duration::from_millis(200))
            .await
            .is_err());
        drop(first);
        let (mock, _) = scripted_kkt(|kind, _| match kind {
            "getDeviceStatus" => Some(json!({"deviceInfo":{"serial": KKT}})),
            _ => Some(json!({})),
        });
        let mut moved = Atol5Driver::new_shared(shared_cfg("atol-serial-b"), Box::new(mock));
        assert!(!moved.indeterminate_fiscal_op.load(Ordering::SeqCst));
        assert!(
            moved.init().await.is_err(),
            "сверка невозможна — блокировка"
        );
        assert!(moved.indeterminate_fiscal_op.load(Ordering::SeqCst));
        assert!(moved.validate_check(&sale_request()).is_err());
        moved.clear_pending();
        Ok(())
    }

    /// Несверенная операция на ККТ, доступной через транспорт A.
    async fn pending_on_transport_a(id_device: &str, kkt: &'static str) -> Result<()> {
        let (mock, _) = scripted_kkt(move |kind, _| match kind {
            "getDeviceStatus" => Some(json!({"deviceInfo":{"serial": kkt}})),
            "getFnStatus" => {
                Some(json!({"fnStatus":{"fiscalDocumentNumber": 50, "serial": FN_SERIAL}}))
            }
            "sell" => None,
            _ => Some(json!({})),
        });
        let mut first = Atol5Driver::new_shared(shared_cfg(id_device), Box::new(mock));
        first.init().await?;
        assert!(first
            .run_json_task(&json!({"type":"sell"}), Duration::from_millis(200))
            .await
            .is_err());
        assert!(first.indeterminate_fiscal_op.load(Ordering::SeqCst));
        Ok(())
    }

    /// Ревью: заводской номер ККТ, полученный не из getDeviceStatus, а из getDeviceInfo,
    /// тоже сверяется с реестром — иначе после смены транспорта новый экземпляр допускал
    /// фискализацию при несверенной операции.
    #[tokio::test]
    async fn pending_fiscal_op_follows_serial_from_device_info() -> Result<()> {
        const KKT: &str = "00106700000002-devinfo";
        pending_on_transport_a("atol-devinfo-a", KKT).await?;
        // На транспорте B getDeviceStatus не сообщает номер — он приходит из getDeviceInfo.
        let (mock, seen) = scripted_kkt(|kind, _| match kind {
            "getDeviceStatus" => Some(json!({"deviceStatus":{"shiftState":"opened"}})),
            "getDeviceInfo" => Some(json!({"deviceInfo":{"serialNumber": KKT}})),
            _ => Some(json!({})),
        });
        let mut moved = Atol5Driver::new_shared(shared_cfg("atol-devinfo-b"), Box::new(mock));
        assert!(!moved.indeterminate_fiscal_op.load(Ordering::SeqCst));
        let _ = moved.init().await;
        assert_eq!(moved.cached_info.kkt_number, KKT);
        assert!(moved.indeterminate_fiscal_op.load(Ordering::SeqCst));
        assert!(moved.validate_check(&sale_request()).is_err());
        let blocked = moved
            .run_json_task(&json!({"type":"sell"}), Duration::from_millis(200))
            .await;
        assert!(blocked.is_err(), "{blocked:?}");
        assert_eq!(
            seen.lock()
                .map(|g| g.iter().filter(|k| *k == "sell").count())
                .unwrap_or(1),
            0
        );
        moved.clear_pending();
        Ok(())
    }

    /// Ревью: ККТ перенесена с транспорта A на B. Сверка на B снимает все ключи этой ККТ,
    /// включая запись транспорта A, — новый экземпляр на A блокировку не восстанавливает.
    #[tokio::test]
    async fn reconciliation_clears_all_transports_of_kkt() -> Result<()> {
        const KKT: &str = "00106700000003-moved";
        pending_on_transport_a("atol-clear-a", KKT).await?;
        let status = |kind: &str, _: &Value| match kind {
            "getDeviceStatus" => Some(json!({"deviceInfo":{"serial": KKT}})),
            _ => Some(json!({})),
        };
        let (mock, _) = scripted_kkt(status);
        let mut moved = Atol5Driver::new_shared(shared_cfg("atol-clear-b"), Box::new(mock));
        let _ = moved.init().await;
        assert!(moved.indeterminate_fiscal_op.load(Ordering::SeqCst));
        moved
            .execute(&CommandRequest {
                command: "DoAdditionalAction".into(),
                additional_actions: Some("ConfirmFiscalReconciled".into()),
                ..Default::default()
            })
            .await?;
        assert!(!moved.indeterminate_fiscal_op.load(Ordering::SeqCst));
        // Прежний транспорт A: запись реестра снята вместе с остальными ключами ККТ.
        let back = Atol5Driver::new_shared(
            shared_cfg("atol-clear-a"),
            Box::new(MockTransport::new("mock-atol")),
        );
        assert!(!back.indeterminate_fiscal_op.load(Ordering::SeqCst));
        // И по заводскому номеру тоже.
        let (mock, _) = scripted_kkt(status);
        let mut third = Atol5Driver::new_shared(shared_cfg("atol-clear-c"), Box::new(mock));
        third.init().await?;
        assert!(!third.indeterminate_fiscal_op.load(Ordering::SeqCst));
        Ok(())
    }

    /// Ревью: две ККТ с несверенными операциями поменяли портами. Запись по транспорту
    /// принадлежит другой ККТ — к этой не применяется; записи разных ККТ не объединяются,
    /// и сверка одной ККТ не снимает блокировку другой.
    #[tokio::test]
    async fn swapped_ports_keep_pending_ops_per_kkt() -> Result<()> {
        const KKT_A: &str = "00106700000010-swap-a";
        const KKT_B: &str = "00106700000011-swap-b";
        const PORT1: &str = "atol-swap-port1";
        const PORT2: &str = "atol-swap-port2";
        // На ККТ A (порт 1) операция с ФД до операции 50, на ККТ B (порт 2) — 70.
        for (port, kkt, fd) in [(PORT1, KKT_A, 50u64), (PORT2, KKT_B, 70u64)] {
            let (mock, _) = scripted_kkt(move |kind, _| match kind {
                "getDeviceStatus" => Some(json!({"deviceInfo":{"serial": kkt}})),
                "getFnStatus" => {
                    Some(json!({"fnStatus":{"fiscalDocumentNumber": fd, "serial": FN_SERIAL}}))
                }
                "sell" => None,
                _ => Some(json!({})),
            });
            let mut drv = Atol5Driver::new_shared(shared_cfg(port), Box::new(mock));
            drv.init().await?;
            assert!(drv
                .run_json_task(&json!({"type":"sell"}), Duration::from_millis(200))
                .await
                .is_err());
            assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        }
        let serial_kkt = |kkt: &'static str| {
            scripted_kkt(move |kind, _| match kind {
                "getDeviceStatus" => Some(json!({"deviceInfo":{"serial": kkt}})),
                _ => Some(json!({})),
            })
        };
        // Порт 1 теперь ведёт к ККТ B, порт 2 — к ККТ A.
        let (mock, _) = serial_kkt(KKT_B);
        let mut on_port1 = Atol5Driver::new_shared(shared_cfg(PORT1), Box::new(mock));
        let _ = on_port1.init().await;
        assert_eq!(
            on_port1.fd_before_pending,
            Some(70),
            "применена запись ККТ B"
        );
        let (mock, _) = serial_kkt(KKT_A);
        let mut on_port2 = Atol5Driver::new_shared(shared_cfg(PORT2), Box::new(mock));
        let _ = on_port2.init().await;
        assert_eq!(
            on_port2.fd_before_pending,
            Some(50),
            "применена запись ККТ A"
        );
        {
            let g = pending_registry();
            let a = g.by_kkt.get(KKT_A).map(|s| s.fd_before);
            let b = g.by_kkt.get(KKT_B).map(|s| s.fd_before);
            assert_eq!(
                (a, b),
                (Some(Some(50)), Some(Some(70))),
                "записи не объединены"
            );
        }
        // Сверка ККТ B снимает только её записи.
        on_port1
            .execute(&CommandRequest {
                command: "DoAdditionalAction".into(),
                additional_actions: Some("ConfirmFiscalReconciled".into()),
                ..Default::default()
            })
            .await?;
        assert!(!on_port1.indeterminate_fiscal_op.load(Ordering::SeqCst));
        let (mock, _) = serial_kkt(KKT_A);
        let mut again_a = Atol5Driver::new_shared(shared_cfg("atol-swap-port3"), Box::new(mock));
        let _ = again_a.init().await;
        assert!(
            again_a.indeterminate_fiscal_op.load(Ordering::SeqCst),
            "блокировка ККТ A сохранилась"
        );
        assert_eq!(again_a.fd_before_pending, Some(50));
        let (mock, _) = serial_kkt(KKT_B);
        let mut again_b = Atol5Driver::new_shared(shared_cfg("atol-swap-port4"), Box::new(mock));
        again_b.init().await?;
        assert!(!again_b.indeterminate_fiscal_op.load(Ordering::SeqCst));
        again_a.clear_pending();
        Ok(())
    }

    /// Ревью: ККТ перенесена на новый транспорт, инициализация не получила заводской номер.
    /// Фискальная операция сначала определяет ККТ и проверяет реестр по номеру — несверенная
    /// операция блокирует чек; ККТ не определена — чек не отправляется.
    #[tokio::test]
    async fn fiscal_op_requires_identified_kkt() -> Result<()> {
        const KKT: &str = "00106700000012-unidentified";
        pending_on_transport_a("atol-ident-a", KKT).await?;
        // Новый транспорт: init падает до получения номера, номер отдаёт только getDeviceInfo.
        let init_failed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&init_failed);
        let (mock, seen) = scripted_kkt(move |kind, _| match kind {
            "getDeviceStatus" if !flag.swap(true, Ordering::SeqCst) => None,
            "getDeviceInfo" => Some(json!({"deviceInfo":{"serial": KKT}})),
            _ => Some(json!({})),
        });
        let mut moved = Atol5Driver::new_shared(shared_cfg("atol-ident-b"), Box::new(mock));
        assert!(moved.init().await.is_err());
        assert!(!moved.indeterminate_fiscal_op.load(Ordering::SeqCst));
        let blocked = moved
            .run_json_task(&json!({"type":"sell"}), Duration::from_millis(200))
            .await;
        assert!(blocked.is_err(), "{blocked:?}");
        assert!(moved.indeterminate_fiscal_op.load(Ordering::SeqCst));
        let sells = |seen: &Arc<std::sync::Mutex<Vec<String>>>| {
            seen.lock()
                .map(|g| g.iter().filter(|k| *k == "sell").count())
                .unwrap_or(1)
        };
        assert_eq!(sells(&seen), 0);
        moved.clear_pending();
        // ККТ не сообщает номер вовсе — чек не отправляется.
        let (mock, seen) = scripted_kkt(|_, _| Some(json!({})));
        let mut unknown = Atol5Driver::new_shared(shared_cfg("atol-ident-c"), Box::new(mock));
        let res = unknown
            .run_json_task(&json!({"type":"sell"}), Duration::from_millis(200))
            .await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не удалось определить ККТ")),
            "{res:?}"
        );
        assert_eq!(sells(&seen), 0);
        Ok(())
    }

    fn confirm_request() -> CommandRequest {
        CommandRequest {
            command: "DoAdditionalAction".into(),
            additional_actions: Some("ConfirmFiscalReconciled".into()),
            ..Default::default()
        }
    }

    fn sent(seen: &Arc<std::sync::Mutex<Vec<String>>>, kind: &str) -> usize {
        seen.lock()
            .map(|g| g.iter().filter(|k| *k == kind).count())
            .unwrap_or(usize::MAX)
    }

    /// Скриптовая ККТ, сообщающая заводской номер `serial()` (`None` — номер не сообщает);
    /// фискальные задания выполняются с реквизитами, getFnStatus — ФД 10.
    fn kkt_with_serial(
        serial: impl Fn() -> Option<&'static str> + Send + Sync + 'static,
    ) -> (MockTransport, Arc<std::sync::Mutex<Vec<String>>>) {
        scripted_kkt(move |kind, _| match kind {
            "getDeviceInfo" | "getDeviceStatus" => Some(match serial() {
                Some(sn) => json!({"deviceInfo":{"serial": sn}}),
                None => json!({"deviceInfo":{}}),
            }),
            "getFnStatus" => {
                Some(json!({"fnStatus":{"fiscalDocumentNumber": 10, "serial": FN_SERIAL}}))
            }
            "reportX" => None,
            _ => Some(
                json!({"fiscalParams":{"fiscalDocumentNumber": 11, "fiscalDocumentSign": "1"}}),
            ),
        })
    }

    /// Ревью (п.1): подтверждённая ККТ сбрасывается при закрытии порта, переподключении и
    /// ошибке транспорта. На тот же порт подключили другую ККТ с несверенной операцией —
    /// она определяется заново, и её блокировка не пропускается.
    #[tokio::test]
    async fn kkt_identity_is_forgotten_when_connection_drops() -> Result<()> {
        const KKT_A: &str = "00106700000020-drop-a";
        const KKT_B: &str = "00106700000021-drop-b";
        pending_on_transport_a("atol-drop-other", KKT_B).await?;
        let short = Duration::from_millis(200);
        for (port, how) in [
            ("atol-drop-port1", "reset"),
            ("atol-drop-port2", "transport"),
            ("atol-drop-port3", "close_after"),
        ] {
            let swapped = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&swapped);
            let (mock, seen) = kkt_with_serial(move || {
                Some(if flag.load(Ordering::SeqCst) {
                    KKT_B
                } else {
                    KKT_A
                })
            });
            let mut cfg = shared_cfg(port);
            if how == "close_after" {
                if let Some(atol) = cfg.atol.as_mut() {
                    atol.close_port_after_command = true;
                }
            }
            let mut drv = Atol5Driver::new_shared(cfg, Box::new(mock));
            let open = CommandRequest {
                command: "OpenShift".into(),
                ..Default::default()
            };
            drv.execute(&open).await?;
            match how {
                "reset" => drv.reset_connection().await,
                "transport" => assert!(drv
                    .run_json_task(&json!({"type":"reportX"}), short)
                    .await
                    .is_err()),
                _ => {}
            }
            swapped.store(true, Ordering::SeqCst);
            let res = drv.execute(&open).await;
            assert!(
                matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не сверена")),
                "{how}: {res:?}"
            );
            assert_eq!(
                sent(&seen, "openShift"),
                1,
                "{how}: смена на ККТ B не открывалась"
            );
            assert_eq!(drv.pending_serial.as_deref(), Some(KKT_B), "{how}");
            // Запись ККТ B остаётся в реестре для следующего сценария.
            drv.forget_local_pending();
        }
        pending_registry().by_kkt.remove(KKT_B);
        Ok(())
    }

    /// Ревью (п.3): проверка готовности перед оплатой по карте выполняет ту же идентификацию
    /// ККТ и проверку реестра, что и чек: отказ — до списания денег.
    #[tokio::test]
    async fn prepare_check_identifies_kkt_before_payment() -> Result<()> {
        const KKT: &str = "00106700000022-prepare";
        pending_on_transport_a("atol-prepare-a", KKT).await?;
        let (mock, seen) = kkt_with_serial(|| Some(KKT));
        let mut moved = Atol5Driver::new_shared(shared_cfg("atol-prepare-b"), Box::new(mock));
        assert!(
            moved.validate_check(&sale_request()).is_ok(),
            "без обмена с ККТ блокировка не видна"
        );
        let res = moved.prepare_check(&sale_request()).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не сверена")),
            "{res:?}"
        );
        assert_eq!(sent(&seen, "sell"), 0);
        moved.clear_pending();
        // ККТ не сообщает номер — отказ до оплаты.
        let (mock, _) = kkt_with_serial(|| None);
        let mut unknown = Atol5Driver::new_shared(shared_cfg("atol-prepare-c"), Box::new(mock));
        let res = unknown.prepare_check(&sale_request()).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не удалось определить ККТ")),
            "{res:?}"
        );
        // Определённая ККТ без несверенных операций — проверка проходит.
        let (mock, _) = kkt_with_serial(|| Some("00106700000023-prepare-ok"));
        let mut ok = Atol5Driver::new_shared(shared_cfg("atol-prepare-d"), Box::new(mock));
        ok.prepare_check(&sale_request()).await?;
        Ok(())
    }

    /// Ревью (п.4): после перестановки касс на порту восстановлена подсказка с операцией
    /// прежней ККТ. ConfirmFiscalReconciled без подтверждённого номера текущей ККТ — ошибка;
    /// для другой ККТ — снимается только подсказка, запись прежней ККТ остаётся.
    #[tokio::test]
    async fn confirm_reconciled_requires_identified_kkt() -> Result<()> {
        const KKT_A: &str = "00106700000024-confirm-a";
        const KKT_B: &str = "00106700000025-confirm-b";
        const PORT: &str = "atol-confirm-port";
        pending_on_transport_a(PORT, KKT_A).await?;
        let has_record = || pending_registry().by_kkt.contains_key(KKT_A);
        // Новая ККТ на порту не сообщает номер.
        let (mock, _) = kkt_with_serial(|| None);
        let mut silent = Atol5Driver::new_shared(shared_cfg(PORT), Box::new(mock));
        assert!(
            silent.indeterminate_fiscal_op.load(Ordering::SeqCst),
            "подсказка"
        );
        let res = silent.execute(&confirm_request()).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("сверка невозможна")),
            "{res:?}"
        );
        assert!(has_record(), "запись ККТ A не снята");
        // Другая ККТ: подсказка отброшена, запись ККТ A остаётся.
        let (mock, _) = kkt_with_serial(|| Some(KKT_B));
        let mut other = Atol5Driver::new_shared(shared_cfg(PORT), Box::new(mock));
        other.execute(&confirm_request()).await?;
        assert!(!other.indeterminate_fiscal_op.load(Ordering::SeqCst));
        assert!(has_record(), "запись ККТ A не снята");
        // Сама ККТ A — блокировка снимается.
        let (mock, _) = kkt_with_serial(|| Some(KKT_A));
        let mut own = Atol5Driver::new_shared(shared_cfg("atol-confirm-port2"), Box::new(mock));
        own.execute(&confirm_request()).await?;
        assert!(!has_record());
        Ok(())
    }

    /// Ревью (п.5): регистрация и замена ФН (KkmRegOfd) требуют определения ККТ и отсутствия
    /// несверенной операции.
    #[tokio::test]
    async fn registration_requires_identified_and_reconciled_kkt() -> Result<()> {
        const KKT: &str = "00106700000026-reg";
        pending_on_transport_a("atol-reg-a", KKT).await?;
        for command in ["ChangeKkm", "ChangeFn"] {
            let req = CommandRequest {
                command: "KkmRegOfd".into(),
                reg_kkm_ofd: Some(openkkm_core::api::RegKkmOfd {
                    command: command.into(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let (mock, seen) = kkt_with_serial(|| Some(KKT));
            let mut drv = Atol5Driver::new_shared(shared_cfg("atol-reg-b"), Box::new(mock));
            let res = drv.execute(&req).await;
            assert!(
                matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("Сначала выполните сверку")),
                "{command}: {res:?}"
            );
            assert_eq!(sent(&seen, "registration") + sent(&seen, "fnChange"), 0);
            drv.forget_local_pending();
            let (mock, seen) = kkt_with_serial(|| None);
            let mut unknown = Atol5Driver::new_shared(shared_cfg("atol-reg-c"), Box::new(mock));
            let res = unknown.execute(&req).await;
            assert!(
                matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не удалось определить ККТ")),
                "{command}: {res:?}"
            );
            assert_eq!(sent(&seen, "registration") + sent(&seen, "fnChange"), 0);
        }
        pending_registry().by_kkt.remove(KKT);
        Ok(())
    }

    /// Драйвер с явным транспортом (без реестра) не видит чужих блокировок.
    #[test]
    fn unshared_driver_ignores_registry() {
        let cfg = shared_cfg("atol-unshared");
        let shared = Atol5Driver::new_shared(cfg.clone(), Box::new(MockTransport::new("m")));
        let mut snap = shared;
        snap.fd_before_pending = Some(1);
        snap.pending_serial = Some("00106700000013-unshared".into());
        snap.indeterminate_fiscal_op.store(true, Ordering::SeqCst);
        snap.publish_pending();
        let plain = Atol5Driver::new(cfg.clone(), Box::new(MockTransport::new("m")));
        assert!(!plain.indeterminate_fiscal_op.load(Ordering::SeqCst));
        snap.clear_pending();
        let again = Atol5Driver::new_shared(cfg, Box::new(MockTransport::new("m")));
        assert!(!again.indeterminate_fiscal_op.load(Ordering::SeqCst));
    }

    #[test]
    fn rejects_invalid_receipt_fields() {
        let drv = test_driver();
        for req in [
            CommandRequest {
                type_check: Some(44),
                ..Default::default()
            },
            CommandRequest {
                agent_sign: Some(7),
                ..Default::default()
            },
            CommandRequest {
                type_check: Some(2),
                sum_tax0: Some(1.0),
                ..Default::default()
            },
            CommandRequest {
                type_check: Some(2),
                correction_base_date: Some("2026-02-30".into()),
                sum_tax0: Some(1.0),
                ..Default::default()
            },
            CommandRequest {
                type_check: Some(3),
                correction_type: Some(1),
                correction_base_date: Some("2026-02-28".into()),
                sum_tax0: Some(1.0),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                drv.build_register_check_task(&req),
                Err(OpenKkmError::InvalidRequest(_))
            ));
        }
        for item in [
            RegisterItem::default(),
            RegisterItem {
                quantity: -0.1,
                ..Default::default()
            },
            RegisterItem {
                quantity: 1.0,
                tax: Some(99),
                ..Default::default()
            },
            RegisterItem {
                quantity: 1.0,
                agent_sign: Some(-1),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                Atol5Driver::build_atol_position(&item, 0),
                Err(OpenKkmError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn correction_with_text_still_requires_positions() -> Result<()> {
        let req = CommandRequest {
            type_check: Some(2),
            correction_base_date: Some("2026-03-01".into()),
            check_strings: Some(vec![CheckString {
                print_text: Some(Default::default()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let drv = test_driver();
        assert!(drv.build_register_check_task(&req).is_err());
        let task = drv.build_register_check_task(&CommandRequest {
            sum_tax10: Some(12.34),
            ..req
        })?;
        assert_eq!(task["items"][0]["type"], "text");
        assert_eq!(task["items"][1]["amount"], 12.34);
        Ok(())
    }

    #[test]
    fn full_mark_fraction_unit_and_discount() -> Result<()> {
        let code = "010463010678999621VI3)2oZSN_nXf<GS>91EE06<GS>92abc";
        let engine = base64::engine::general_purpose::STANDARD;
        let expected = engine.encode(code.replace("<GS>", "\x1d"));
        let mut item = RegisterItem {
            quantity: 0.25,
            package_quantity: Some(100),
            measurement_unit: Some("КГ".into()),
            price: 100.04,
            skidka: Some(0.02),
            good_code_data: Some(GoodCodeData {
                try_bar_code: Some("".into()),
                bar_code: Some(code.into()),
                marking_code_base64: Some(engine.encode([0x44, 0x4d, 0, 0, 0, 1, 2, 3])),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (pos, _) = Atol5Driver::build_atol_position(&item, 0)?;
        assert_eq!(pos["amount"], 24.99);
        assert_eq!(
            pos["fractionalQuantity"],
            json!({"numerator":1,"denominator":4})
        );
        assert_eq!(pos["itemUnits"], 11);
        assert_eq!(pos["measurementUnit"], "kilogram");
        assert_eq!(pos["imcParams"]["imc"], expected);
        if let Some(gc) = item.good_code_data.as_mut() {
            gc.bar_code = None;
        }
        assert!(Atol5Driver::build_atol_position(&item, 0).is_err());
        item.amount = 5.55;
        item.package_quantity = None;
        item.good_code_data = Some(GoodCodeData {
            marking_code_base64: Some(expected.clone()),
            ..Default::default()
        });
        let (pos, _) = Atol5Driver::build_atol_position(&item, 1)?;
        assert_eq!(pos["imcParams"]["imc"], expected);
        assert_eq!(pos["imcParams"]["itemEstimatedStatus"], "itemDryReturn");
        assert_eq!(pos["amount"], 5.55);
        Ok(())
    }

    /// Скриптовая ККТ: обработчик получает тип задания и JSON, `None` — потеря ответа.
    /// Возвращает транспорт и журнал типов принятых заданий.
    fn scripted_kkt(
        handler: impl Fn(&str, &Value) -> Option<Value> + Send + Sync + 'static,
    ) -> (MockTransport, Arc<std::sync::Mutex<Vec<String>>>) {
        use crate::protocol::{
            encode_frame, unescape_bytes, CMD_ADD, CMD_REQ, ERR_NOT_FOUND, STATE_ERROR,
            STATE_RESULT,
        };
        use openkkm_transport::mock::MockAction;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let added = std::sync::Mutex::new(std::collections::HashSet::new());
        let mock = MockTransport::with_responder("scripted-atol", move |written| {
            let frame = unescape_bytes(&written[3..]).unwrap_or_default();
            if frame.len() >= 2 && frame[1] == CMD_REQ {
                // Проверка TID перед ADD: задание не найдено; после ADD ответ не приходит.
                let known = added.lock().map(|g| g.contains(&frame[0])).unwrap_or(false);
                if known {
                    return vec![];
                }
                return vec![MockAction::Bytes(
                    encode_frame(frame[0], &[STATE_ERROR, ERR_NOT_FOUND]).unwrap_or_default(),
                )];
            }
            if frame.len() < 2 || frame[1] != CMD_ADD {
                return vec![];
            }
            if let Ok(mut g) = added.lock() {
                g.insert(frame[0]);
            }
            let task: Value =
                serde_json::from_slice(&frame[3..frame.len() - 1]).unwrap_or(Value::Null);
            let kind = task["type"].as_str().unwrap_or_default().to_string();
            if let Ok(mut g) = log.lock() {
                g.push(kind.clone());
            }
            match handler(&kind, &task) {
                Some(reply) => {
                    let mut body = vec![STATE_RESULT];
                    body.extend_from_slice(reply.to_string().as_bytes());
                    vec![MockAction::Bytes(
                        encode_frame(frame[0], &body).unwrap_or_default(),
                    )]
                }
                None => vec![MockAction::Timeout],
            }
        });
        (mock, seen)
    }

    /// Задание продажи на сумму `total` (одна позиция).
    /// Заводской номер ФН скриптовой ККТ.
    const FN_SERIAL: &str = "9999000000000001";

    /// Сценарий «номер ФД не изменился»: `status_serial` — номер ФН в getFnStatus,
    /// `info_serial(вызов)` — номер ФН в getFnInfo (`None` — поле отсутствует).
    /// Возвращает исход продажи без реквизитов и флаг блокировки после неё.
    async fn same_fd_case(
        status_serial: Option<&'static str>,
        info_serial: impl Fn(usize) -> Option<&'static str> + Send + Sync + 'static,
    ) -> (Result<Value>, bool) {
        use std::sync::atomic::AtomicUsize;
        let info_calls = Arc::new(AtomicUsize::new(0));
        let (mock, _) = scripted_kkt(move |kind, _| match kind {
            "getFnStatus" => Some(match status_serial {
                Some(s) => json!({"fnStatus":{"fiscalDocumentNumber": 50, "serial": s}}),
                None => json!({"fnStatus":{"fiscalDocumentNumber": 50}}),
            }),
            "getFnInfo" => Some(
                match info_serial(info_calls.fetch_add(1, Ordering::SeqCst)) {
                    Some(s) => json!({"fnInfo":{"serial": s}}),
                    None => json!({"fnInfo":{}}),
                },
            ),
            // Ответ без реквизитов, номер ФД не изменился.
            "sell" => Some(json!({})),
            _ => Some(json!({})),
        });
        let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        let out = drv
            .run_json_task(&sell_task(10.0), Duration::from_millis(300))
            .await;
        (out, drv.indeterminate_fiscal_op.load(Ordering::SeqCst))
    }

    /// Регрессия: getFnStatus без номера ФН и getFnInfo его не вернул — «номер ФД не
    /// изменился» не доказывает, что чек не пробит (ФН мог быть заменён): блокировка.
    #[tokio::test]
    async fn unknown_fn_serial_is_not_proof_of_not_printed() {
        let (out, blocked) = same_fd_case(None, |_| None).await;
        assert!(
            matches!(&out, Err(OpenKkmError::Indeterminate(m))
                if m.contains("ФД №50") && m.contains("заводской номер ФН до и после операции неизвестен")),
            "{out:?}"
        );
        assert!(blocked);
    }

    /// Регрессия: getFnStatus без номера ФН, номер ФН берётся из getFnInfo до и после
    /// операции; ФН заменён (номер изменился) — не «не пробит».
    #[tokio::test]
    async fn fn_serial_from_fn_info_detects_replacement() {
        let (out, blocked) = same_fd_case(None, |call| {
            Some(if call == 0 {
                FN_SERIAL
            } else {
                "9999000000000002"
            })
        })
        .await;
        assert!(
            matches!(&out, Err(OpenKkmError::Indeterminate(m)) if m.contains("заменён ФН")),
            "{out:?}"
        );
        assert!(blocked);
    }

    /// Номер ФН известен с одной стороны (до операции) — блокировка.
    #[tokio::test]
    async fn fn_serial_unknown_after_operation_blocks() {
        let (out, blocked) = same_fd_case(None, |call| (call == 0).then_some(FN_SERIAL)).await;
        assert!(
            matches!(&out, Err(OpenKkmError::Indeterminate(m)) if m.contains("после операции неизвестен")),
            "{out:?}"
        );
        assert!(blocked);
    }

    /// getFnStatus без номера ФН, но getFnInfo стабильно возвращает тот же ФН — «не пробит».
    #[tokio::test]
    async fn same_fn_serial_from_fn_info_is_not_printed() {
        for status_serial in [None, Some(FN_SERIAL)] {
            let (out, blocked) = same_fd_case(status_serial, |_| Some(FN_SERIAL)).await;
            assert!(
                matches!(
                    out,
                    Err(OpenKkmError::FiscalDevice {
                        code: NOT_PRINTED_CODE,
                        ..
                    })
                ),
                "{out:?}"
            );
            assert!(!blocked);
        }
    }

    fn sell_task(total: f64) -> Value {
        json!({"type":"sell","items":[{"type":"position","name":"Кофе","amount":total}]})
    }

    /// Ответ getLastFiscalParams для ФД `fd` на сумму `total`.
    fn last_params(fd: u64, total: f64) -> Option<Value> {
        Some(json!({"fiscalParams":{
            "fiscalDocumentNumber": fd, "fiscalDocumentSign": "123456", "total": total,
            "receiptType": "sell"
        }}))
    }

    fn sale_request() -> CommandRequest {
        CommandRequest {
            command: "RegisterCheck".into(),
            cash: Some(10.0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Кофе".into(),
                    quantity: 1.0,
                    price: 10.0,
                    amount: 10.0,
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            timeout: Some(1),
            ..Default::default()
        }
    }

    /// STD-06: реквизиты 2027 года и неизвестные коды отклоняются до оплаты, а не
    /// пропадают из чека молча; обычный чек не меняется.
    #[test]
    fn requirements_2027_and_unknown_codes_are_rejected_before_payment() -> Result<()> {
        let drv = test_driver();
        let with_item = |change: fn(&mut RegisterItem)| {
            let mut req = sale_request();
            if let Some(item) = req
                .check_strings
                .as_mut()
                .and_then(|l| l.first_mut())
                .and_then(|l| l.register.as_mut())
            {
                change(item);
            }
            req
        };
        let with_tax = |tax: &str| CommandRequest {
            tax_variant: Some(tax.into()),
            ..sale_request()
        };
        for (req, text) in [
            (with_tax("ausn_income"), "АУСН"),
            (with_tax("ausn_income_outcome"), "АУСН"),
            (with_tax("6"), "TaxVariant"),
            (
                with_item(|i| i.distance_sale = Some(true)),
                "дистанционной",
            ),
            (
                with_item(|i| i.digital_currency = Some(true)),
                "цифровая валюта",
            ),
            (
                with_item(|i| i.sign_calculation_object = Some(34)),
                "SignCalculationObject",
            ),
        ] {
            let res = drv.validate_check(&req);
            assert!(
                matches!(&res, Err(OpenKkmError::InvalidRequest(m)) if m.contains(text)),
                "{text}: {res:?}"
            );
        }
        let task = drv.build_register_check_task(&with_tax("1"))?;
        assert_eq!(task["taxationType"], "usnIncome");
        let task = drv.build_register_check_task(&sale_request())?;
        assert!(task.get("taxationType").is_none());
        Ok(())
    }

    /// п.9: после потери ответа на чек блокировка снимается только сверкой номера ФД.
    /// Сценарий «чек на самом деле пробит»: повтор с новым IdCommand не пробивает второй чек.
    #[tokio::test]
    async fn lost_receipt_reply_reconciled_by_fd_number_printed() -> Result<()> {
        use std::sync::atomic::AtomicU64;
        let fd = Arc::new(AtomicU64::new(10));
        let fd_c = Arc::clone(&fd);
        let (mock, seen) = scripted_kkt(move |kind, _| match kind {
            "getFnStatus" => Some(
                json!({"fnStatus":{"fiscalDocumentNumber": fd_c.load(Ordering::SeqCst), "serial": FN_SERIAL}}),
            ),
            "getDeviceStatus" => {
                Some(json!({"deviceStatus":{"shiftState":"opened","paperPresent":true}}))
            }
            "sell" => {
                // Чек пробит, но ответ потерян.
                fd_c.fetch_add(1, Ordering::SeqCst);
                None
            }
            "getLastFiscalParams" => last_params(fd_c.load(Ordering::SeqCst), 10.0),
            _ => Some(json!({})),
        });
        let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        let sale = sell_task(10.0);
        let short = Duration::from_millis(200);
        assert!(matches!(
            drv.run_json_task(&sale, short).await,
            Err(OpenKkmError::Indeterminate(_))
        ));
        // Ответ getDeviceStatus с полями состояния больше НЕ снимает блокировку сам по себе:
        // снимает сверка номера ФД (11 > 10) и сообщает о пробитом документе.
        let resp = drv
            .execute(&CommandRequest {
                command: "GetDataKKT".into(),
                ..Default::default()
            })
            .await?;
        assert!(resp.message.contains("ФД №11"), "{}", resp.message);
        assert!(!drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        assert_eq!(fd.load(Ordering::SeqCst), 11);
        assert_eq!(
            seen.lock()
                .map(|g| g.iter().filter(|k| *k == "sell").count())
                .unwrap_or(0),
            1
        );
        Ok(())
    }

    /// п.9: повтор продажи сразу после неопределённого исхода (без GetDataKKT):
    /// документ пробит → новая продажа не отправляется; не пробит → продажа выполняется.
    #[tokio::test]
    async fn retry_after_uncertain_sale_reconciles_before_sending() -> Result<()> {
        use std::sync::atomic::{AtomicU64, AtomicUsize};
        for printed in [true, false] {
            let fd = Arc::new(AtomicU64::new(5));
            let sells = Arc::new(AtomicUsize::new(0));
            let (fd_c, sells_c) = (Arc::clone(&fd), Arc::clone(&sells));
            let (mock, _) = scripted_kkt(move |kind, _| match kind {
                "getFnStatus" => Some(
                    json!({"fnStatus":{"fiscalDocumentNumber": fd_c.load(Ordering::SeqCst), "serial": FN_SERIAL}}),
                ),
                "sell" if sells_c.fetch_add(1, Ordering::SeqCst) == 0 => {
                    if printed {
                        fd_c.fetch_add(1, Ordering::SeqCst);
                    }
                    None
                }
                "sell" => {
                    let n = fd_c.fetch_add(1, Ordering::SeqCst) + 1;
                    Some(json!({"fiscalParams":{"fiscalDocumentNumber": n}}))
                }
                "getLastFiscalParams" => last_params(fd_c.load(Ordering::SeqCst), 7.5),
                _ => Some(json!({})),
            });
            let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
            let short = Duration::from_millis(200);
            assert!(matches!(
                drv.run_json_task(&sell_task(7.5), short).await,
                Err(OpenKkmError::Indeterminate(_))
            ));
            let second = drv.run_json_task(&sell_task(7.5), short).await;
            if printed {
                assert!(matches!(
                    second,
                    Err(OpenKkmError::FiscalDevice {
                        code: RECONCILED_PRINTED_CODE,
                        ..
                    })
                ));
                assert_eq!(sells.load(Ordering::SeqCst), 1, "второй чек не отправлялся");
            } else {
                assert_eq!(Atol5Driver::fiscal_document_number(&second?), Some(6));
                assert_eq!(sells.load(Ordering::SeqCst), 2);
            }
            assert!(!drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        }
        Ok(())
    }

    /// п.9: если номер ФД прочитать нельзя, ответ о состоянии кассы не снимает блокировку;
    /// снимает только явное подтверждение оператора.
    #[tokio::test]
    async fn status_fields_alone_do_not_unblock_fiscal_ops() -> Result<()> {
        let (mock, seen) = scripted_kkt(|kind, _| match kind {
            "getDeviceStatus" => {
                Some(json!({"deviceStatus":{"shiftState":"opened","paperPresent":true,"mode":0}}))
            }
            "sell" => None,
            _ => Some(json!({})),
        });
        let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        let short = Duration::from_millis(200);
        assert!(drv
            .run_json_task(&json!({"type":"sell"}), short)
            .await
            .is_err());
        let status = drv
            .execute(&CommandRequest {
                command: "GetDataKKT".into(),
                ..Default::default()
            })
            .await;
        assert!(matches!(status, Err(OpenKkmError::DeviceInactive(_))));
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        let blocked = drv.run_json_task(&json!({"type":"sell"}), short).await;
        assert!(
            matches!(&blocked, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не сверена")),
            "{blocked:?}"
        );
        assert!(drv.validate_check(&sale_request()).is_err());
        drv.execute(&CommandRequest {
            command: "DoAdditionalAction".into(),
            additional_actions: Some("ConfirmFiscalReconciled".into()),
            ..Default::default()
        })
        .await?;
        assert!(!drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        assert_eq!(
            seen.lock()
                .map(|g| g.iter().filter(|k| *k == "sell").count())
                .unwrap_or(0),
            1
        );
        Ok(())
    }

    /// Номер ФД до операции не прочитан в этой же операции: ранее известный номер (100) мог
    /// устареть — другой клиент пробил ФД 101. Сверка не должна считать рост номера
    /// подтверждением нашей продажи: только блокировка до ручного подтверждения.
    #[tokio::test]
    async fn stale_fd_number_never_confirms_lost_sale() -> Result<()> {
        use std::sync::atomic::{AtomicU64, AtomicUsize};
        let fd = Arc::new(AtomicU64::new(99));
        let fn_calls = Arc::new(AtomicUsize::new(0));
        let sells = Arc::new(AtomicUsize::new(0));
        let (fd_c, calls_c, sells_c) = (Arc::clone(&fd), Arc::clone(&fn_calls), Arc::clone(&sells));
        let (mock, _) = scripted_kkt(move |kind, _| match kind {
            // Второе чтение состояния ФН (перед второй продажей) не удаётся.
            "getFnStatus" if calls_c.fetch_add(1, Ordering::SeqCst) == 1 => Some(json!({})),
            "getFnStatus" => Some(
                json!({"fnStatus":{"fiscalDocumentNumber": fd_c.load(Ordering::SeqCst), "serial": FN_SERIAL}}),
            ),
            "sell" if sells_c.fetch_add(1, Ordering::SeqCst) == 0 => {
                let n = fd_c.fetch_add(1, Ordering::SeqCst) + 1;
                Some(json!({"fiscalParams":{"fiscalDocumentNumber": n, "fiscalDocumentSign": "1"}}))
            }
            "sell" => {
                // Ответ на нашу продажу потерян, а ФД 101 пробит другим клиентом.
                fd_c.store(101, Ordering::SeqCst);
                None
            }
            _ => Some(json!({})),
        });
        let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        let short = Duration::from_millis(200);
        let first = drv.run_json_task(&json!({"type":"sell"}), short).await?;
        assert_eq!(Atol5Driver::fiscal_document_number(&first), Some(100));
        assert!(matches!(
            drv.run_json_task(&json!({"type":"sell"}), short).await,
            Err(OpenKkmError::Indeterminate(_))
        ));
        let status = drv
            .execute(&CommandRequest {
                command: "GetDataKKT".into(),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(&status, Err(OpenKkmError::DeviceInactive(m)) if !m.contains("101")),
            "{status:?}"
        );
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        let retry = drv.run_json_task(&json!({"type":"sell"}), short).await;
        assert!(
            matches!(retry, Err(OpenKkmError::DeviceInactive(_))),
            "{retry:?}"
        );
        assert_eq!(sells.load(Ordering::SeqCst), 2, "повтор не отправлялся");
        Ok(())
    }

    /// Timeout = u64::MAX не должен приводить к панике (переполнение Instant + Duration).
    #[tokio::test]
    async fn huge_timeout_does_not_panic() {
        let (mock, _) = scripted_kkt(|kind, _| match kind {
            "getFnStatus" => Some(json!({"fnStatus":{"fiscalDocumentNumber": 1}})),
            _ => Some(json!({})),
        });
        let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        let res = drv
            .execute(&CommandRequest {
                command: "OpenShift".into(),
                timeout: Some(u64::MAX),
                ..Default::default()
            })
            .await;
        assert!(res.is_ok(), "{res:?}");
        assert!(protocol::deadline_after(Duration::MAX) > tokio::time::Instant::now());
    }

    /// п.10: rc == 0 / пустой ответ без реквизитов чека — сверка по номеру ФД, а не «успех».
    #[tokio::test]
    async fn empty_receipt_reply_is_reconciled_not_trusted() -> Result<()> {
        use std::sync::atomic::AtomicU64;
        for printed in [true, false] {
            let fd = Arc::new(AtomicU64::new(20));
            let fd_c = Arc::clone(&fd);
            let (mock, _) = scripted_kkt(move |kind, _| match kind {
                "getFnStatus" => Some(
                    json!({"fnStatus":{"fiscalDocumentNumber": fd_c.load(Ordering::SeqCst), "serial": FN_SERIAL}}),
                ),
                "sell" => {
                    if printed {
                        fd_c.fetch_add(1, Ordering::SeqCst);
                    }
                    Some(json!({}))
                }
                "getLastFiscalParams" => last_params(fd_c.load(Ordering::SeqCst), 10.0),
                _ => Some(json!({})),
            });
            let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
            let out = drv
                .run_json_task(&sell_task(10.0), Duration::from_secs(1))
                .await;
            if printed {
                let out = out?;
                assert_eq!(Atol5Driver::fiscal_document_number(&out), Some(21));
                assert_eq!(out["fiscalParams"]["fiscalDocumentSign"], "123456");
            } else {
                assert!(matches!(
                    out,
                    Err(OpenKkmError::FiscalDevice {
                        code: NOT_PRINTED_CODE,
                        ..
                    })
                ));
            }
            assert!(!drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        }
        // Без возможности сверки — неопределённый исход и блокировка.
        let (mock, _) = scripted_kkt(|_, _| Some(json!({})));
        let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        assert!(matches!(
            drv.run_json_task(&json!({"type":"sell"}), Duration::from_secs(1))
                .await,
            Err(OpenKkmError::Indeterminate(_))
        ));
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        Ok(())
    }

    /// Сценарий сверки: ФД до операции 50, наша продажа на 10 ₽ «теряет» ответ, затем
    /// номер последнего ФД = `fd_after`, а getLastFiscalParams возвращает `last`.
    /// Возвращает исход потерянной продажи, исход повторной продажи и число отправленных чеков.
    async fn reconcile_case(
        fd_after: u64,
        last: Option<Value>,
    ) -> (Result<Value>, Result<Value>, usize, Atol5Driver) {
        use std::sync::atomic::{AtomicU64, AtomicUsize};
        let fd = Arc::new(AtomicU64::new(50));
        let sells = Arc::new(AtomicUsize::new(0));
        let (fd_c, sells_c) = (Arc::clone(&fd), Arc::clone(&sells));
        let (mock, _) = scripted_kkt(move |kind, _| match kind {
            "getFnStatus" => Some(
                json!({"fnStatus":{"fiscalDocumentNumber": fd_c.load(Ordering::SeqCst), "serial": FN_SERIAL}}),
            ),
            "sell" => {
                sells_c.fetch_add(1, Ordering::SeqCst);
                fd_c.store(fd_after, Ordering::SeqCst);
                // Ответ без реквизитов — драйвер обязан сверить.
                Some(json!({}))
            }
            "getLastFiscalParams" => last.clone().or(Some(json!({}))),
            _ => Some(json!({})),
        });
        let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        let short = Duration::from_millis(300);
        let first = drv.run_json_task(&sell_task(10.0), short).await;
        let second = drv.run_json_task(&sell_task(10.0), short).await;
        (first, second, sells.load(Ordering::SeqCst), drv)
    }

    fn assert_unverified(first: &Result<Value>, second: &Result<Value>, fd: u64) {
        assert!(
            matches!(first, Err(OpenKkmError::Indeterminate(m)) if m.contains(&format!("ФД №{fd}"))),
            "{first:?}"
        );
        assert!(
            matches!(second, Err(OpenKkmError::DeviceInactive(m)) if m.contains(&format!("ФД №{fd}"))),
            "{second:?}"
        );
    }

    /// Рост номера ФД на 2: между чтением состояния ФН и сверкой пробит чужой документ —
    /// подтверждать операцию нельзя, блокировка до ConfirmFiscalReconciled.
    #[tokio::test]
    async fn fd_growth_by_two_is_not_confirmation() -> Result<()> {
        let (first, second, sells, mut drv) = reconcile_case(52, last_params(52, 10.0)).await;
        assert_unverified(&first, &second, 52);
        assert_eq!(sells, 1, "повтор не отправлялся");
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        let status = drv
            .execute(&CommandRequest {
                command: "GetDataKKT".into(),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(&status, Err(OpenKkmError::DeviceInactive(m)) if m.contains("ФД №52")),
            "{status:?}"
        );
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        drv.execute(&CommandRequest {
            command: "DoAdditionalAction".into(),
            additional_actions: Some("ConfirmFiscalReconciled".into()),
            ..Default::default()
        })
        .await?;
        assert!(!drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        Ok(())
    }

    /// Рост на 1, но сумма последнего документа другая — это чужой чек.
    #[tokio::test]
    async fn fd_growth_by_one_with_other_total_is_not_confirmation() {
        let (first, second, sells, drv) = reconcile_case(51, last_params(51, 99.0)).await;
        assert_unverified(&first, &second, 51);
        assert_eq!(sells, 1);
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
    }

    /// Рост на 1, но реквизиты последнего документа прочитать нельзя.
    #[tokio::test]
    async fn fd_growth_by_one_without_params_is_not_confirmation() {
        let (first, second, sells, drv) = reconcile_case(51, None).await;
        assert_unverified(&first, &second, 51);
        assert_eq!(sells, 1);
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
    }

    /// Рост на 1 и совпавшие реквизиты — подтверждение с реквизитами из ФН.
    #[tokio::test]
    async fn fd_growth_by_one_with_matching_params_confirms() -> Result<()> {
        let (first, _, _, _) = reconcile_case(51, last_params(51, 10.0)).await;
        let first = first?;
        assert_eq!(Atol5Driver::fiscal_document_number(&first), Some(51));
        assert_eq!(first["fiscalParams"]["fiscalDocumentSign"], "123456");
        Ok(())
    }

    /// Ревью (п.2): рост номера ФД на 1 и совпавшая сумма, но тип последнего документа не
    /// сообщён — чужой документ на ту же сумму не исключён: блокировка.
    #[tokio::test]
    async fn fd_growth_by_one_without_doc_type_is_not_confirmation() {
        let last = Some(json!({"fiscalParams":{
            "fiscalDocumentNumber": 51, "fiscalDocumentSign": "123456", "total": 10.0
        }}));
        let (first, second, sells, drv) = reconcile_case(51, last).await;
        assert_unverified(&first, &second, 51);
        assert!(
            matches!(&first, Err(OpenKkmError::Indeterminate(m)) if m.contains("тип последнего документа")),
            "{first:?}"
        );
        assert_eq!(sells, 1);
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
    }

    /// Ревью (п.2): рост номера ФД на 1, тип и сумма совпали, но заводской номер ФН до или
    /// после операции неизвестен — после замены ФН совпадение номера ФД и суммы чужого чека
    /// не доказывает, что пробит наш чек: блокировка.
    #[tokio::test]
    async fn fd_growth_by_one_with_unknown_fn_serial_is_not_confirmation() {
        use std::sync::atomic::{AtomicU64, AtomicUsize};
        // (номер ФН до операции, номер ФН после операции) из getFnInfo.
        for (before, after) in [
            (None, Some("9999000000000002")),
            (Some(FN_SERIAL), None),
            (None, None),
        ] {
            let fd = Arc::new(AtomicU64::new(50));
            let info_calls = Arc::new(AtomicUsize::new(0));
            let (fd_c, calls_c) = (Arc::clone(&fd), Arc::clone(&info_calls));
            let (mock, _) = scripted_kkt(move |kind, _| match kind {
                "getFnStatus" => {
                    Some(json!({"fnStatus":{"fiscalDocumentNumber": fd_c.load(Ordering::SeqCst)}}))
                }
                "getFnInfo" => {
                    let serial = if calls_c.fetch_add(1, Ordering::SeqCst) == 0 {
                        before
                    } else {
                        after
                    };
                    Some(match serial {
                        Some(s) => json!({"fnInfo":{"serial": s}}),
                        None => json!({"fnInfo":{}}),
                    })
                }
                "sell" => {
                    fd_c.store(51, Ordering::SeqCst);
                    Some(json!({}))
                }
                "getLastFiscalParams" => last_params(51, 10.0),
                _ => Some(json!({})),
            });
            let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
            let out = drv
                .run_json_task(&sell_task(10.0), Duration::from_millis(300))
                .await;
            assert!(
                matches!(&out, Err(OpenKkmError::Indeterminate(m))
                    if m.contains("ФД №51") && m.contains("заводской номер ФН")),
                "{before:?}/{after:?}: {out:?}"
            );
            assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
        }
    }
    /// Ревью: номер ФД уменьшился (например, после замены ФН) — это не доказательство,
    /// что чек не пробит. Блокировка сохраняется, повтор продажи не отправляется.
    #[tokio::test]
    async fn fd_decrease_is_not_proof_of_not_printed() {
        let (first, second, sells, drv) = reconcile_case(10, None).await;
        assert_unverified(&first, &second, 10);
        assert!(
            matches!(&first, Err(OpenKkmError::Indeterminate(m)) if m.contains("уменьшился")),
            "{first:?}"
        );
        assert_eq!(sells, 1, "повтор не отправлялся");
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
    }

    /// Ревью: номер ФД не изменился, но заводской номер ФН другой — ФН заменён,
    /// «не пробит» не подтверждён, блокировка сохраняется.
    #[tokio::test]
    async fn fn_serial_change_is_not_proof_of_not_printed() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let replaced = Arc::new(AtomicBool::new(false));
        let sells = Arc::new(AtomicUsize::new(0));
        let (replaced_c, sells_c) = (Arc::clone(&replaced), Arc::clone(&sells));
        let (mock, _) = scripted_kkt(move |kind, _| match kind {
            "getFnStatus" => {
                let serial = if replaced_c.load(Ordering::SeqCst) {
                    "9999000000000002"
                } else {
                    "9999000000000001"
                };
                Some(json!({"fnStatus":{"fiscalDocumentNumber": 50, "serial": serial}}))
            }
            "sell" => {
                sells_c.fetch_add(1, Ordering::SeqCst);
                replaced_c.store(true, Ordering::SeqCst);
                Some(json!({}))
            }
            _ => Some(json!({})),
        });
        let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        let short = Duration::from_millis(300);
        let first = drv.run_json_task(&sell_task(10.0), short).await;
        let second = drv.run_json_task(&sell_task(10.0), short).await;
        assert_unverified(&first, &second, 50);
        assert!(
            matches!(&first, Err(OpenKkmError::Indeterminate(m)) if m.contains("заменён ФН")),
            "{first:?}"
        );
        assert_eq!(sells.load(Ordering::SeqCst), 1);
        assert!(drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
    }

    /// Номер ФД и ФН те же — чек не пробит, блокировка снимается.
    #[tokio::test]
    async fn same_fd_and_fn_is_not_printed() {
        let (first, second, sells, drv) = reconcile_case(50, None).await;
        assert!(
            matches!(
                first,
                Err(OpenKkmError::FiscalDevice {
                    code: NOT_PRINTED_CODE,
                    ..
                })
            ),
            "{first:?}"
        );
        assert!(second.is_err(), "второй ответ тоже без реквизитов");
        assert_eq!(sells, 2, "после сверки «не пробит» продажа выполняется");
        assert!(!drv.indeterminate_fiscal_op.load(Ordering::SeqCst));
    }

    /// п.7: validate_check выполняет все проверки сборки чека без обмена с ККТ.
    #[test]
    fn validate_check_runs_receipt_checks_without_io() -> Result<()> {
        let (mock, seen) = scripted_kkt(|_, _| Some(json!({})));
        let drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        drv.validate_check(&sale_request())?;
        let mut bad = sale_request();
        bad.agent_sign = Some(7);
        assert!(matches!(
            drv.validate_check(&bad),
            Err(OpenKkmError::InvalidRequest(_))
        ));
        let mut bad_item = sale_request();
        if let Some(reg) = bad_item
            .check_strings
            .as_mut()
            .and_then(|l| l.first_mut())
            .and_then(|l| l.register.as_mut())
        {
            reg.agent_sign = Some(-1);
        }
        assert!(drv.validate_check(&bad_item).is_err());
        // Не чековые команды не проверяются.
        drv.validate_check(&CommandRequest {
            command: "PayByPaymentCard".into(),
            agent_sign: Some(7),
            ..Default::default()
        })?;
        assert!(seen.lock().map(|g| g.is_empty()).unwrap_or(false));
        Ok(())
    }

    /// п.6: сумма позиции без f64-погрешности, половина вверх.
    #[test]
    fn line_amount_uses_integer_kopecks() -> Result<()> {
        for (quantity, price, expected) in
            [(0.3, 0.95, 0.29), (0.5, 0.57, 0.29), (3.0, 33.33, 99.99)]
        {
            let item = RegisterItem {
                quantity,
                price,
                ..Default::default()
            };
            let (pos, _) = Atol5Driver::build_atol_position(&item, 0)?;
            assert_eq!(pos["amount"], expected, "{quantity} x {price}");
        }
        let req = CommandRequest {
            cash: Some(9.71),
            electronic_payment: Some(0.29),
            non_cash_payments: Some(vec![openkkm_core::api::NonCashPaymentDetail {
                sum: 0.285,
                method: 1,
                id: Some("RRN-1".into()),
                ..Default::default()
            }]),
            ..sale_request()
        };
        let task = test_driver().build_register_check_task(&req)?;
        assert_eq!(task["nonCashPayments"][0]["sum"], 0.29);
        Ok(())
    }

    /// п.11: TID после создания драйвера не начинается всегда с 1.
    #[test]
    fn initial_tid_is_not_fixed() {
        let tids: Vec<u8> = (0..8).map(|_| test_driver().next_tid).collect();
        assert!(tids.iter().all(|t| (1..=0xDF).contains(t)));
        assert!(tids.iter().any(|t| *t != tids[0]), "{tids:?}");
    }

    /// п.11: TID занят заданием прошлого сеанса → ABORT и повтор с новым TID,
    /// чужой результат не возвращается.
    #[tokio::test]
    async fn busy_tid_is_aborted_and_retried_with_new_tid() -> Result<()> {
        use crate::protocol::{
            encode_frame, unescape_bytes, CMD_ABORT, CMD_ADD, CMD_REQ, ERR_ALREADY_EXISTS,
            ERR_NOT_FOUND, STATE_ERROR, STATE_RESULT,
        };
        use openkkm_transport::mock::MockAction;
        let mock = MockTransport::with_responder("busy-tid", move |written| {
            let frame = unescape_bytes(&written[3..]).unwrap_or_default();
            let (tid, cmd) = (frame[0], frame[1]);
            let body = match cmd {
                CMD_ADD if tid == 50 => vec![STATE_ERROR, ERR_ALREADY_EXISTS],
                CMD_ADD => {
                    let mut b = vec![STATE_RESULT];
                    b.extend_from_slice(br#"{"mine":true}"#);
                    b
                }
                // В буфере ККТ лежит результат задания прошлого сеанса с TID=50.
                CMD_REQ if tid == 50 => {
                    let mut b = vec![STATE_RESULT];
                    b.extend_from_slice(br#"{"foreign":true}"#);
                    b
                }
                CMD_REQ => vec![STATE_ERROR, ERR_NOT_FOUND],
                CMD_ABORT => vec![0],
                _ => return vec![],
            };
            vec![MockAction::Bytes(
                encode_frame(tid, &body).unwrap_or_default(),
            )]
        });
        let mut drv = Atol5Driver::new(test_driver().config, Box::new(mock));
        drv.next_tid = 50;
        let out = drv
            .dispatch_json(&json!({"type":"getDeviceStatus"}), Duration::from_secs(2))
            .await?;
        assert_eq!(out, json!({"mine": true}));
        assert_eq!(drv.next_tid, 52);
        Ok(())
    }

    #[test]
    fn builds_ffd12_return_marking_agent_b2b_and_place_tags() -> Result<()> {
        let drv = test_driver();
        let req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(1), // sellReturn
            client_info: Some("ООО Ромашка".to_string()),
            client_inn: Some("7701234567".to_string()),
            place_market: Some("Клуб Буэнос Падел".to_string()),
            address_settle: Some("Москва, ул. Примерная, 1".to_string()),
            internet_mode: Some(true),
            electronic_payment: Some(500.0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Вода 0.5л".to_string(),
                    quantity: 1.0,
                    price: 500.0,
                    amount: 500.0,
                    tax: Some(22),
                    agent_sign: Some(5), // commissionAgent
                    purveyor_data: Some(PurveyorData {
                        purveyor_name: Some("ООО Поставщик".to_string()),
                        purveyor_vatin: Some("7709876543".to_string()),
                        purveyor_phone: Some("+79990001122".to_string()),
                    }),
                    good_code_data: Some(GoodCodeData {
                        bar_code: Some(
                            "010463010678999621VI3)2oZSN_nXf\u{001d}91EE06\u{001d}92abc"
                                .to_string(),
                        ),
                        industry_props: Some("UUID=123&Time=1700000000".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };

        let task = drv.build_register_check_task(&req)?;
        assert_eq!(task["type"], "sellReturn");
        assert_eq!(task["validateMarks"], true);
        assert_eq!(task["paymentsPlace"], "Клуб Буэнос Падел");
        assert_eq!(task["paymentsAddress"], "Москва, ул. Примерная, 1");
        assert_eq!(task["internet"], true);
        // B2B clientInfo present even without ClientAddress email/phone!
        assert_eq!(task["clientInfo"]["name"], "ООО Ромашка");
        assert_eq!(task["clientInfo"]["vatin"], "7701234567");

        let pos = &task["items"][0];
        assert_eq!(pos["tax"]["type"], "vat22");
        assert_eq!(pos["measurementUnit"], "piece");
        assert_eq!(pos["imcParams"]["itemEstimatedStatus"], "itemPieceReturn");
        assert_eq!(pos["agentInfo"]["agents"][0], "commissionAgent");
        assert_eq!(pos["supplierInfo"]["vatin"], "7709876543");
        assert_eq!(
            pos["industryInfo"][0]["industryAttribute"],
            "UUID=123&Time=1700000000"
        );
        assert!(task["operator"].get("vatin").is_none());
        Ok(())
    }

    fn marked_item(quantity: f64, unit: &str, package: Option<u32>) -> RegisterItem {
        RegisterItem {
            name: "Молоко".to_string(),
            quantity,
            price: 100.0,
            measurement_unit: Some(unit.to_string()),
            package_quantity: package,
            tax: Some(22),
            good_code_data: Some(GoodCodeData {
                bar_code: Some(
                    "010463010678999621VI3)2oZSN_nXf\u{001d}91EE06\u{001d}92abc".to_string(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Объёмно-сортовой учёт и возврат КМ: планируемый статус (тег 2003) по типу чека и мере
    /// количества, дробное количество (тег 1291) только для части упаковки.
    #[test]
    fn marked_estimated_status_for_piece_weight_and_fraction_sale_and_return() -> Result<()> {
        let cases = [
            // (TypeCheck, количество, мера, упаковка, статус, дробное количество)
            (0, 1.0, "шт", None, "itemPieceSold", None),
            (1, 1.0, "шт", None, "itemPieceReturn", None),
            (0, 0.75, "кг", None, "itemDryForSale", None),
            (1, 0.75, "кг", None, "itemDryReturn", None),
            (0, 1.5, "л", None, "itemDryForSale", None),
            (1, 1.5, "л", None, "itemDryReturn", None),
            (0, 0.5, "шт", Some(10), "itemDryForSale", Some((1, 2))),
            (1, 0.5, "шт", Some(10), "itemDryReturn", Some((1, 2))),
            (1, 3.0, "шт", Some(10), "itemDryReturn", Some((3, 10))),
            (11, 1.0, "шт", None, "itemPieceReturn", None),
        ];
        for (type_check, qty, unit, package, status, fraction) in cases {
            let (pos, marked) =
                Atol5Driver::build_atol_position(&marked_item(qty, unit, package), type_check)?;
            assert!(marked);
            let ctx = format!("TypeCheck={type_check}, {qty} {unit}, упаковка {package:?}");
            assert_eq!(pos["imcParams"]["itemEstimatedStatus"], status, "{ctx}");
            assert_eq!(pos["imcParams"]["imcType"], "auto", "{ctx}");
            assert_eq!(pos["quantity"], qty, "{ctx}");
            match fraction {
                Some((n, d)) => assert_eq!(
                    pos["fractionalQuantity"],
                    json!({"numerator": n, "denominator": d}),
                    "{ctx}"
                ),
                None => assert!(pos.get("fractionalQuantity").is_none(), "{ctx}"),
            }
        }
        // Часть упаковки больше самой упаковки — ошибка запроса, а не чек.
        assert!(Atol5Driver::build_atol_position(&marked_item(11.0, "шт", Some(10)), 1).is_err());
        Ok(())
    }

    /// Возврат с результатом разрешительного режима: тег 1265 и реквизиты документа-основания
    /// (ПП РФ № 1944: ФОИВ 030, 21.11.2023, № 1944) уходят в `industryInfo` позиции.
    #[test]
    fn marked_return_passes_permit_mode_tag_1265() -> Result<()> {
        let mut item = marked_item(1.0, "шт", None);
        if let Some(gc) = item.good_code_data.as_mut() {
            gc.industry_props = Some("UUID=4a3b&Time=1700000000123".to_string());
        }
        let (pos, _) = Atol5Driver::build_atol_position(&item, 1)?;
        assert_eq!(
            pos["industryInfo"],
            json!([{
                "foivId": "030",
                "date": "21.11.2023",
                "number": "1944",
                "industryAttribute": "UUID=4a3b&Time=1700000000123",
            }])
        );
        Ok(())
    }

    /// Результаты проверки КМ из ответа чека расшифровываются по битам тега 2106,
    /// отрицательный результат — предупреждение в `Message`.
    #[test]
    fn marking_results_decode_tag_2106_and_warn_on_negative() {
        let out = json!({
            "validateMarks": [
                { "code": "0104630106789996215abc", "itemInfoCheckResult": { "raw": 15 } },
                { "code": "0104630106789996215abd", "itemInfoCheckResult": { "raw": 7 } },
                { "code": "0104630106789996215abe" },
            ]
        });
        let parsed = Atol5Driver::marking_results(&out);
        assert!(parsed.is_some());
        let Some((list, warning)) = parsed else {
            return;
        };
        assert_eq!(list.len(), 3);
        let texts: Vec<_> = list
            .iter()
            .filter_map(|i| i.validation_kkt.as_ref())
            .map(|v| (v.validation_result, v.decryption_result.clone()))
            .collect();
        assert_eq!(texts[0].0, 15);
        assert!(texts[0].1.starts_with("[М+]"), "{}", texts[0].1);
        assert_eq!(texts[1].0, 7);
        assert!(texts[1].1.starts_with("[М-]"), "{}", texts[1].1);
        assert!(texts[2].1.contains("не вернула"), "{}", texts[2].1);
        assert!(warning.is_some_and(|w| w.contains("«[М-]»: 1")));

        let ok =
            json!({ "validateMarks": [ { "code": "x", "itemInfoCheckResult": { "raw": 15 } } ] });
        assert!(Atol5Driver::marking_results(&ok).is_some_and(|(_, w)| w.is_none()));
        assert!(Atol5Driver::marking_results(&json!({})).is_none());

        // Ревью: ФН проверил КП КМ положительно, ответа ОИСМ нет (3, 19) — «[М]», не «[М+]»;
        // значение вне таблицы 111 — без вывода о результате и с предупреждением.
        let partial = json!({ "validateMarks": [
            { "code": "a", "itemInfoCheckResult": { "raw": 3 } },
            { "code": "b", "itemInfoCheckResult": { "raw": 19 } },
            { "code": "c", "itemInfoCheckResult": { "raw": 12 } },
        ] });
        let parsed = Atol5Driver::marking_results(&partial);
        assert!(parsed.is_some());
        let Some((list, warning)) = parsed else {
            return;
        };
        let texts: Vec<_> = list
            .iter()
            .filter_map(|i| i.validation_kkt.as_ref())
            .map(|v| v.decryption_result.clone())
            .collect();
        assert!(texts[0].starts_with("[М] "), "{}", texts[0]);
        assert!(texts[1].starts_with("[М] "), "{}", texts[1]);
        assert!(texts[1].contains("автономном режиме"), "{}", texts[1]);
        assert!(
            texts[2].starts_with("Результат проверки КМ не определён"),
            "{}",
            texts[2]
        );
        assert!(!texts[2].contains("[М"), "{}", texts[2]);
        assert!(
            warning
                .as_deref()
                .is_some_and(|w| w.contains("вне таблицы 111") && !w.contains("[М-]")),
            "{warning:?}"
        );
    }

    #[test]
    fn maps_cashless_types_and_auto_computes_line_amount() -> Result<()> {
        let drv = test_driver();
        let req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            cash_less_type1: Some(300.0),
            cash_less_type2: Some(150.0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Аренда корта".to_string(),
                    quantity: 1.5,
                    price: 300.0,
                    amount: 0.0,                   // omitted by client
                    measure_of_quantity: Some(71), // hour
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let task = drv.build_register_check_task(&req)?;
        assert_eq!(task["items"][0]["amount"], 450.0);
        assert_eq!(task["items"][0]["measurementUnit"], "hour");
        assert_eq!(task["payments"][0]["type"], "electronically");
        assert_eq!(task["payments"][0]["sum"], 450.0);
        Ok(())
    }

    // PAY-02: оплата цифровыми рублями — сумма в безналичной оплате (тег 1081) и запись
    // nonCashPayments с признаком способа оплаты 3 (тег 1236) и идентификатором (тег 1237).
    #[test]
    fn builds_digital_ruble_payment_with_method_3() -> Result<()> {
        let drv = test_driver();
        let req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Хлеб".to_string(),
                    quantity: 1.0,
                    price: 300.0,
                    amount: 300.0,
                    tax: Some(22),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            cash: Some(100.0),
            electronic_payment: Some(200.0),
            digital_ruble: Some(200.0),
            digital_ruble_id: Some("DR-2026-1".to_string()),
            non_cash_payments: Some(vec![openkkm_core::api::NonCashPaymentDetail {
                sum: 200.0,
                method: openkkm_core::digital_ruble::NON_CASH_METHOD_DIGITAL_RUBLE,
                id: Some("DR-2026-1".to_string()),
                additional_info: None,
            }]),
            ..Default::default()
        };
        let task = drv.build_register_check_task(&req)?;
        let payments = task["payments"].as_array().cloned().unwrap_or_default();
        assert!(payments
            .iter()
            .any(|p| p["type"] == "electronically" && p["sum"] == 200.0));
        assert!(payments
            .iter()
            .any(|p| p["type"] == "cash" && p["sum"] == 100.0));
        assert_eq!(task["nonCashPayments"][0]["method"], 3);
        assert_eq!(task["nonCashPayments"][0]["sum"], 200.0);
        assert_eq!(task["nonCashPayments"][0]["id"], "DR-2026-1");
        assert!(task["nonCashPayments"][0].get("additionalInfo").is_none());
        // Значение 34 в теге 1212 не формируется: признак предмета расчёта — по товару.
        assert_eq!(task["items"][0]["paymentObject"], "commodity");

        // Ревью п.4/п.5: тег 1234 — сведения обо всех оплатах, тег 1237 обязателен. Неполный
        // состав (карта 50 без записи) и запись без идентификатора не передаются вовсе.
        let mut mixed = req.clone();
        mixed.cash = Some(50.0);
        mixed.electronic_payment = Some(250.0);
        let task = drv.build_register_check_task(&mixed)?;
        assert!(task.get("nonCashPayments").is_none(), "неполный тег 1234");
        if let Some(list) = mixed.non_cash_payments.as_mut() {
            list.insert(
                0,
                openkkm_core::api::NonCashPaymentDetail {
                    sum: 50.0,
                    method: 1,
                    id: None,
                    additional_info: Some("AUTH=1".into()),
                },
            );
        }
        let task = drv.build_register_check_task(&mixed)?;
        assert!(task.get("nonCashPayments").is_none(), "1235 без 1237");
        if let Some(card) = mixed.non_cash_payments.as_mut().and_then(|l| l.first_mut()) {
            card.id = Some("RRN-5".into());
        }
        let task = drv.build_register_check_task(&mixed)?;
        assert_eq!(task["nonCashPayments"][0]["id"], "RRN-5");
        assert_eq!(task["nonCashPayments"][1]["id"], "DR-2026-1");
        Ok(())
    }

    #[test]
    fn builds_fns_236_tags_correction_check_and_qr_scale() -> Result<()> {
        let drv = test_driver();
        let corr = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(2), // sellCorrection
            time_zone: Some(2),  // MSK
            fiscal_doc_number_ref: Some(4210),
            correction_type: Some(0),
            correction_base_date: Some("2026-12-20".to_string()),
            correction_base_number: Some("АКТ-15".to_string()),
            correction_description: Some("Коррекция ошибки кассира".to_string()),
            sum_tax22: Some(1220.0),
            electronic_payment: Some(1220.0),
            non_cash_payments: Some(vec![openkkm_core::api::NonCashPaymentDetail {
                sum: 1220.0,
                method: 1,
                id: Some("RRN998877665544".to_string()),
                additional_info: Some("AUTH=A12345".to_string()),
            }]),
            ..Default::default()
        };
        let task = drv.build_register_check_task(&corr)?;
        assert_eq!(task["type"], "sellCorrection");
        assert_eq!(task["timeZone"], 2);
        assert_eq!(task["fiscalDocumentNumber"], 4210);
        assert_eq!(task["correctionBaseName"], "Коррекция ошибки кассира");
        assert_eq!(task["items"][0]["tax"]["type"], "vat22");
        assert_eq!(task["items"][0]["amount"], 1220.0);
        assert_eq!(task["nonCashPayments"][0]["id"], "RRN998877665544");
        assert_eq!(task["nonCashPayments"][0]["method"], 1);

        let qr_doc = CommandRequest {
            command: "PrintDocument".to_string(),
            is_fiscal_check: Some(true),
            check_strings: Some(vec![CheckString {
                bar_code: Some(openkkm_core::api::PrintBarcode {
                    barcode_type: "QR".to_string(),
                    barcode: "https://qr.nspk.ru/test".to_string(),
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let qr_task = drv.build_register_check_task(&qr_doc)?;
        assert_eq!(qr_task["type"], "nonFiscal");
        assert_eq!(qr_task["items"][0]["barcodeType"], "qr");
        assert_eq!(qr_task["items"][0]["scale"], 5);
        Ok(())
    }

    #[test]
    fn maps_all_vat_rates_and_measurement_units() -> Result<()> {
        let vat_cases = [
            (None, "none"),
            (Some(-1), "none"),
            (Some(0), "vat0"),
            (Some(5), "vat5"),
            (Some(7), "vat7"),
            (Some(10), "vat10"),
            (Some(18), "vat20"),
            (Some(20), "vat20"),
            (Some(22), "vat22"),
            (Some(105), "vat105"),
            (Some(107), "vat107"),
            (Some(110), "vat110"),
            (Some(120), "vat120"),
            (Some(122), "vat122"),
        ];
        for (code, expected) in vat_cases {
            assert_eq!(Atol5Driver::build_tax_type(code)?, expected);
        }

        let unit_cases = [
            (Some(0), None, "piece"),
            (Some(10), None, "gram"),
            (Some(11), None, "kilogram"),
            (Some(41), None, "liter"),
            (Some(71), None, "hour"),
            (Some(255), None, "other"),
            (None, Some("кг"), "kilogram"),
            (None, Some("л"), "liter"),
            (None, Some("час"), "hour"),
            (None, None, "piece"),
        ];
        for (code, text, expected) in unit_cases {
            assert_eq!(Atol5Driver::build_measurement_unit(code, text).1, expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn auto_opens_closed_shift_and_executes_atol_cash_and_ofd_commands() {
        use crate::protocol::{
            encode_frame, unescape_bytes, CMD_ACK, CMD_ADD, CMD_REQ, STATE_RESULT,
        };
        use openkkm_transport::mock::MockAction;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex as StdMutex};

        let shift_open = Arc::new(AtomicBool::new(false));
        let shift_open_c = Arc::clone(&shift_open);
        let seen_types: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let seen_c = Arc::clone(&seen_types);

        let mock = MockTransport::with_responder("atol-auto-shift", move |written| {
            let unesc = unescape_bytes(&written[3..]).unwrap_or_default();
            let tid = unesc[0];
            let cmd = unesc[1];
            if cmd == CMD_ACK {
                return vec![];
            }
            if cmd == CMD_REQ {
                // Проверка TID перед ADD: задание не найдено.
                return vec![MockAction::Bytes(
                    encode_frame(tid, &[0xA4, 0xEE]).unwrap_or_default(),
                )];
            }
            if cmd == CMD_ADD || cmd == CMD_REQ {
                let payload_json = if cmd == CMD_ADD && unesc.len() > 4 {
                    serde_json::from_slice::<Value>(&unesc[3..unesc.len() - 1]).ok()
                } else {
                    None
                };
                let task_type = payload_json
                    .as_ref()
                    .and_then(|v| v.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !task_type.is_empty() {
                    if let Ok(mut guard) = seen_c.lock() {
                        guard.push(task_type.clone());
                    }
                }
                let reply_json = match task_type.as_str() {
                    "cancelDocument" => json!({ "errorCode": 0 }),
                    "openShift" => {
                        shift_open_c.store(true, Ordering::SeqCst);
                        json!({ "errorCode": 0, "fiscalParams": { "shiftNumber": 12, "fiscalDocumentNumber": 100 } })
                    }
                    "sell" => {
                        if !shift_open_c.load(Ordering::SeqCst) {
                            json!({ "errorCode": 68, "errorDescription": "Смена закрыта" })
                        } else {
                            json!({
                                "errorCode": 0,
                                "fiscalParams": {
                                    "fiscalDocumentNumber": 101,
                                    "shiftNumber": 12,
                                    "fiscalReceiptNumber": 1,
                                    "qr": "t=20261223T2200&s=500.00&fn=999&i=101&fp=12345&n=1"
                                }
                            })
                        }
                    }
                    "reportOfdExchangeStatus" => json!({ "errorCode": 0 }),
                    "ofdExchangeStatus" => {
                        json!({ "errorCode": 0, "status": { "notSentCount": 2, "notSentFirstDocDateTime": "2026-12-23T21:55:00" } })
                    }
                    "openCashDrawer" | "cashIn" | "cashOut" => {
                        json!({ "errorCode": 0, "fiscalParams": { "fiscalDocumentNumber": 102 } })
                    }
                    _ => json!({ "errorCode": 0 }),
                };
                let mut body = vec![STATE_RESULT];
                body.extend_from_slice(reply_json.to_string().as_bytes());
                return vec![MockAction::Bytes(
                    encode_frame(tid, &body).unwrap_or_default(),
                )];
            }
            vec![]
        });

        let cfg = DeviceConfig {
            num_device: 1,
            id_device: "atol-auto-1".to_string(),
            name: "АТОЛ 55Ф".to_string(),
            kind: DeviceKind::Atol5,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: Some(AtolDeviceSettings::default()),
            dreamkas: None,
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
            atol_online: None,
        };
        let mut drv = Atol5Driver::new(cfg, Box::new(mock));

        // 1. RegisterCheck while shift is closed -> auto-opens shift and succeeds!
        let check_req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(0),
            cash: Some(500.0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Мячи падел".to_string(),
                    quantity: 1.0,
                    price: 500.0,
                    amount: 500.0,
                    tax: Some(22),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let resp = drv
            .execute(&check_req)
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(resp.check_number, Some(101));
        assert!(shift_open.load(Ordering::SeqCst));

        // 2. OfdReport reads notSentCount = 2
        let ofd_resp = drv
            .execute(&CommandRequest {
                command: "OfdReport".to_string(),
                num_device: 1,
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(ofd_resp.status, ExecuteStatus::Ok);
        assert_eq!(ofd_resp.info.as_ref().map(|i| i.ofd_num_error_doc), Some(2));

        // 3. Cash drawer + cashIn + cashOut
        for cmd in ["OpenCashDrawer", "DepositingCash", "PaymentCash"] {
            let r = drv
                .execute(&CommandRequest {
                    command: cmd.to_string(),
                    num_device: 1,
                    amount: Some(100.0),
                    ..Default::default()
                })
                .await
                .unwrap_or_else(|e| unreachable!("{e}"));
            assert_eq!(r.status, ExecuteStatus::Ok);
        }

        let types = seen_types.lock().map(|g| g.clone()).unwrap_or_default();
        assert!(types.contains(&"openShift".to_string()));
        assert!(types.contains(&"sell".to_string()));
        assert!(types.contains(&"cashIn".to_string()));
        assert!(types.contains(&"cashOut".to_string()));
    }

    /// Транспорт, считающий открытия соединения (номер соединения 1, 2, …).
    struct ConnCounting {
        inner: MockTransport,
        connects: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl ByteTransport for ConnCounting {
        fn endpoint(&self) -> String {
            self.inner.endpoint()
        }
        fn is_connected(&self) -> bool {
            self.inner.is_connected()
        }
        async fn connect(&mut self) -> Result<()> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            self.inner.connect().await
        }
        async fn disconnect(&mut self) {
            self.inner.disconnect().await
        }
        async fn purge_rx(&mut self) {
            self.inner.purge_rx().await
        }
        async fn write_all(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
            self.inner.write_all(data, timeout).await
        }
        async fn read_some(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
            self.inner.read_some(buf, timeout).await
        }
    }

    type ConnLog = Arc<std::sync::Mutex<Vec<(usize, String)>>>;

    /// Скриптовая ККТ, знающая номер соединения: обработчик получает номер соединения, тип
    /// задания и JSON (`None` — потеря ответа). `fail_req` — следующая проверка TID перед ADD
    /// остаётся без ответа. Журнал — пары (номер соединения, тип задания).
    fn scripted_conn_kkt(
        fail_req: Arc<AtomicBool>,
        handler: impl Fn(usize, &str, &Value) -> Option<Value> + Send + Sync + 'static,
    ) -> (ConnCounting, ConnLog) {
        use crate::protocol::{
            encode_frame, unescape_bytes, CMD_ADD, CMD_REQ, ERR_NOT_FOUND, STATE_ERROR,
            STATE_RESULT,
        };
        use openkkm_transport::mock::MockAction;
        let connects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conn = Arc::clone(&connects);
        let seen: ConnLog = Arc::default();
        let log = Arc::clone(&seen);
        let added = std::sync::Mutex::new(std::collections::HashSet::new());
        let mock = MockTransport::with_responder("conn-atol", move |written| {
            let frame = unescape_bytes(&written[3..]).unwrap_or_default();
            if frame.len() >= 2 && frame[1] == CMD_REQ {
                let known = added.lock().map(|g| g.contains(&frame[0])).unwrap_or(false);
                if known {
                    return vec![];
                }
                if fail_req.swap(false, Ordering::SeqCst) {
                    return vec![MockAction::Timeout];
                }
                return vec![MockAction::Bytes(
                    encode_frame(frame[0], &[STATE_ERROR, ERR_NOT_FOUND]).unwrap_or_default(),
                )];
            }
            if frame.len() < 2 || frame[1] != CMD_ADD {
                return vec![];
            }
            if let Ok(mut g) = added.lock() {
                g.insert(frame[0]);
            }
            let task: Value =
                serde_json::from_slice(&frame[3..frame.len() - 1]).unwrap_or(Value::Null);
            let kind = task["type"].as_str().unwrap_or_default().to_string();
            let n = conn.load(Ordering::SeqCst);
            if let Ok(mut g) = log.lock() {
                g.push((n, kind.clone()));
            }
            match handler(n, &kind, &task) {
                Some(reply) => {
                    let mut body = vec![STATE_RESULT];
                    body.extend_from_slice(reply.to_string().as_bytes());
                    vec![MockAction::Bytes(
                        encode_frame(frame[0], &body).unwrap_or_default(),
                    )]
                }
                None => vec![MockAction::Timeout],
            }
        });
        (
            ConnCounting {
                inner: mock,
                connects,
            },
            seen,
        )
    }

    fn conn_log(seen: &ConnLog) -> Vec<(usize, String)> {
        seen.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn fiscal_ok() -> Option<Value> {
        Some(json!({"fiscalParams":{"fiscalDocumentNumber": 11, "fiscalDocumentSign": "1"}}))
    }

    fn fn_status_10() -> Option<Value> {
        Some(json!({"fnStatus":{"fiscalDocumentNumber": 10, "serial": FN_SERIAL}}))
    }

    fn open_shift_request() -> CommandRequest {
        CommandRequest {
            command: "OpenShift".into(),
            ..Default::default()
        }
    }

    /// Ревью (инвариант A): при `close_port_after_command` порт закрывался после каждого
    /// задания — идентификация ККТ, getFnStatus и фискальное задание шли в разных
    /// соединениях, и задание уходило ККТ, подключившейся после идентификации. Теперь вся
    /// внешняя команда выполняется в одном соединении, порт закрывается в её конце.
    #[tokio::test]
    async fn close_after_command_keeps_one_connection_per_command() -> Result<()> {
        const KKT_A: &str = "00106700000030-hold-a";
        const KKT_B: &str = "00106700000031-hold-b";
        pending_on_transport_a("atol-hold-other", KKT_B).await?;
        let (transport, seen) = scripted_conn_kkt(Arc::default(), |conn, kind, _| match kind {
            "getDeviceInfo" | "getDeviceStatus" => {
                Some(json!({"deviceInfo":{"serial": if conn <= 1 { KKT_A } else { KKT_B }}}))
            }
            "getFnStatus" => fn_status_10(),
            _ => fiscal_ok(),
        });
        let mut cfg = shared_cfg("atol-hold-port");
        if let Some(atol) = cfg.atol.as_mut() {
            atol.close_port_after_command = true;
        }
        let mut drv = Atol5Driver::new_shared(cfg, Box::new(transport));
        drv.execute(&open_shift_request()).await?;
        let log = conn_log(&seen);
        assert!(log.contains(&(1, "openShift".to_string())), "{log:?}");
        assert!(log.iter().all(|(conn, _)| *conn == 1), "{log:?}");
        // Порт закрыт в конце команды: следующая команда — новое соединение (там ККТ B с
        // несверенной операцией), ККТ определяется заново, смена на ККТ B не открывается.
        let res = drv.execute(&open_shift_request()).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не сверена")),
            "{res:?}"
        );
        let log = conn_log(&seen);
        assert!(
            !log.iter()
                .any(|(conn, kind)| *conn > 1 && kind == "openShift"),
            "{log:?}"
        );
        pending_registry().by_kkt.remove(KKT_B);
        Ok(())
    }

    /// Ревью (инвариант A): после ошибки проверки TID драйвер переподключался и повторял
    /// фискальное задание вслепую. Теперь повтор — только после повторной идентификации той
    /// же ККТ в новом соединении; другая ККТ — задание не отправляется, исход неизвестен.
    #[tokio::test]
    async fn tid_reconnect_reidentifies_before_fiscal_retry() -> Result<()> {
        const KKT_A: &str = "00106700000032-tid-a";
        const KKT_B: &str = "00106700000033-tid-b";
        for (after, same) in [(KKT_A, true), (KKT_B, false)] {
            let fail_req = Arc::new(AtomicBool::new(false));
            let fail = Arc::clone(&fail_req);
            let (transport, seen) =
                scripted_conn_kkt(Arc::clone(&fail_req), move |conn, kind, _| match kind {
                    "getDeviceInfo" | "getDeviceStatus" => Some(
                        json!({"deviceInfo":{"serial": if conn <= 1 { KKT_A } else { after }}}),
                    ),
                    "getFnStatus" => {
                        // Проверка TID перед фискальным заданием останется без ответа.
                        fail.store(true, Ordering::SeqCst);
                        fn_status_10()
                    }
                    _ => fiscal_ok(),
                });
            let mut drv = Atol5Driver::new_shared(
                shared_cfg(&format!("atol-tid-{same}")),
                Box::new(transport),
            );
            let res = drv
                .run_json_task(&json!({"type":"openShift"}), Duration::from_secs(2))
                .await;
            let log = conn_log(&seen);
            if same {
                assert!(res.is_ok(), "{res:?}");
                assert_eq!(
                    log.iter()
                        .filter(|(_, k)| k == "openShift")
                        .collect::<Vec<_>>(),
                    vec![&(2, "openShift".to_string())],
                    "{log:?}"
                );
                assert!(log.contains(&(2, "getDeviceInfo".to_string())), "{log:?}");
                assert_eq!(drv.current_kkt(), Some(KKT_A));
            } else {
                assert!(
                    matches!(&res, Err(OpenKkmError::Indeterminate(m)) if m.contains(KKT_B)),
                    "{res:?}"
                );
                assert!(!log.iter().any(|(_, k)| k == "openShift"), "{log:?}");
                assert_eq!(drv.current_kkt(), None);
                pending_registry().by_kkt.remove(KKT_A);
            }
        }
        Ok(())
    }

    /// Ревью (инвариант B): второй экземпляр драйвера той же ККТ (другой NumDevice) брал
    /// признак несверенной операции из своей памяти и не видел операцию первого экземпляра —
    /// повторный чек. Теперь реестр читается под блокировкой ККТ при каждой операции.
    #[tokio::test]
    async fn second_driver_of_same_kkt_reads_registry() -> Result<()> {
        const KKT: &str = "00106700000040-two";
        let (mx, _) = scripted_kkt(|kind, _| match kind {
            "getDeviceInfo" => Some(json!({"deviceInfo":{"serial": KKT}})),
            "getFnStatus" => {
                Some(json!({"fnStatus":{"fiscalDocumentNumber": 50, "serial": FN_SERIAL}}))
            }
            "sell" => None,
            _ => Some(json!({})),
        });
        let (my, seen_y) = scripted_kkt(|kind, _| match kind {
            "getDeviceInfo" => Some(json!({"deviceInfo":{"serial": KKT}})),
            "getFnStatus" => fn_status_10(),
            _ => fiscal_ok(),
        });
        let mut x = Atol5Driver::new_shared(shared_cfg("atol-two-x"), Box::new(mx));
        let mut y = Atol5Driver::new_shared(shared_cfg("atol-two-y"), Box::new(my));
        // Экземпляр Y уже определил ККТ.
        y.execute(&open_shift_request()).await?;
        // Экземпляр X той же ККТ теряет ответ на продажу.
        assert!(matches!(
            x.run_json_task(&sell_task(10.0), Duration::from_millis(300))
                .await,
            Err(OpenKkmError::Indeterminate(_))
        ));
        let res = y
            .run_json_task(&sell_task(10.0), Duration::from_millis(300))
            .await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не сверена")),
            "{res:?}"
        );
        assert_eq!(sent(&seen_y, "sell"), 0, "повторный чек не отправлен");
        pending_registry().by_kkt.remove(KKT);
        Ok(())
    }

    /// Ревью (инвариант B): два экземпляра драйвера одной ККТ не выполняют фискальные
    /// операции одновременно — второй ждёт записи результата первого.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn second_driver_of_same_kkt_waits_for_fiscal_op() -> Result<()> {
        const KKT: &str = "00106700000041-two-wait";
        let busy = Arc::new(AtomicBool::new(false));
        let overlap = Arc::new(AtomicBool::new(false));
        let kkt = |busy: Arc<AtomicBool>, overlap: Arc<AtomicBool>| {
            scripted_kkt(move |kind, _| match kind {
                "getDeviceInfo" => Some(json!({"deviceInfo":{"serial": KKT}})),
                "getFnStatus" => {
                    if busy.load(Ordering::SeqCst) {
                        overlap.store(true, Ordering::SeqCst);
                    }
                    fn_status_10()
                }
                "openShift" => {
                    busy.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(400));
                    busy.store(false, Ordering::SeqCst);
                    fiscal_ok()
                }
                _ => Some(json!({})),
            })
        };
        let (mx, _) = kkt(Arc::clone(&busy), Arc::clone(&overlap));
        let (my, seen_y) = kkt(Arc::clone(&busy), Arc::clone(&overlap));
        let mut x = Atol5Driver::new_shared(shared_cfg("atol-wait-x"), Box::new(mx));
        let mut y = Atol5Driver::new_shared(shared_cfg("atol-wait-y"), Box::new(my));
        let first = tokio::spawn(async move {
            x.run_json_task(&json!({"type":"openShift"}), Duration::from_secs(3))
                .await
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !busy.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(busy.load(Ordering::SeqCst), "первая операция начата");
        let second = y
            .run_json_task(&json!({"type":"openShift"}), Duration::from_secs(3))
            .await;
        let first = first
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        assert!(first.is_ok(), "{first:?}");
        assert!(second.is_ok(), "{second:?}");
        assert!(
            !overlap.load(Ordering::SeqCst),
            "вторая операция начата до записи результата первой"
        );
        assert_eq!(sent(&seen_y, "openShift"), 1);
        Ok(())
    }

    /// Ревью (п.1): KktNumber запроса сверялся только со снимком до проверки готовности.
    /// Подключена другая ККТ — отказ до оплаты и без отправки чека; ожидаемый номер берётся
    /// и из аппаратного идентификатора устройства.
    #[tokio::test]
    async fn expected_kkt_number_is_checked_before_payment() -> Result<()> {
        const KKT_A: &str = "00106700000050-expect-a";
        const KKT_B: &str = "00106700000051-expect-b";
        let mismatch = |res: &Result<_>| matches!(res, Err(OpenKkmError::DeviceInactive(m)) if m.contains(KKT_B) && m.contains("ожидается"));
        let mut req = sale_request();
        req.kkt_number = Some(KKT_A.into());
        let (mock, seen) = kkt_with_serial(|| Some(KKT_B));
        let mut drv = Atol5Driver::new_shared(shared_cfg("atol-expect-1"), Box::new(mock));
        let res = drv.prepare_check(&req).await;
        assert!(mismatch(&res), "{res:?}");
        let res = drv.execute(&req).await.map(|_| ());
        assert!(mismatch(&res), "{res:?}");
        assert_eq!(sent(&seen, "sell"), 0);
        // Тот же номер — проверка проходит.
        let (mock, _) = kkt_with_serial(|| Some(KKT_A));
        let mut ok = Atol5Driver::new_shared(shared_cfg("atol-expect-2"), Box::new(mock));
        ok.prepare_check(&req).await?;
        // Ожидаемый номер из настроек устройства (аппаратный идентификатор).
        for (hw, expect_err) in [
            (format!("atol:{KKT_A}"), true),
            ("atol:serial://COM3".to_string(), false),
        ] {
            let mut cfg = shared_cfg("atol-expect-3");
            cfg.hardware_id = Some(hw.clone());
            let (mock, _) = kkt_with_serial(|| Some(KKT_B));
            let mut drv = Atol5Driver::new_shared(cfg, Box::new(mock));
            let res = drv.prepare_check(&sale_request()).await;
            assert_eq!(mismatch(&res), expect_err, "{hw}: {res:?}");
            if !expect_err {
                assert!(res.is_ok(), "{hw}: {res:?}");
            }
        }
        Ok(())
    }

    /// Ревью (п.2): лимит кадра прямого протокола (16383 байта) не проверялся до оплаты —
    /// карта списывалась, затем ADD не отправлялся. Теперь задание сериализуется и
    /// проверяется так же, как при отправке, до оплаты и без обмена с ККТ.
    #[tokio::test]
    async fn oversized_receipt_is_rejected_before_payment() {
        let mut req = sale_request();
        req.check_strings = Some(
            (0..300)
                .map(|i| CheckString {
                    register: Some(RegisterItem {
                        name: format!("Товар {i} {}", "х".repeat(50)),
                        quantity: 1.0,
                        price: 1.0,
                        amount: 1.0,
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .collect(),
        );
        req.cash = Some(300.0);
        let (mock, seen) = kkt_with_serial(|| Some("00106700000052-frame"));
        let mut drv = Atol5Driver::new_shared(shared_cfg("atol-frame"), Box::new(mock));
        let task = drv.build_register_check_task(&req);
        assert!(task.is_ok(), "{task:?}");
        let too_big = |res: &Result<()>| matches!(res, Err(OpenKkmError::InvalidRequest(m)) if m.contains("лимит кадра"));
        let res = drv.validate_check(&req);
        assert!(too_big(&res), "{res:?}");
        let res = drv.prepare_check(&req).await;
        assert!(too_big(&res), "{res:?}");
        assert!(
            seen.lock().map(|g| g.is_empty()).unwrap_or(false),
            "обмена с ККТ не было"
        );
        // Обычный чек проходит.
        assert!(drv.prepare_check(&sale_request()).await.is_ok());
    }

    /// Ревью (п.4): сообщение «неподтверждённая операция пробита, ФД №…» не было привязано
    /// к ККТ: после смены кассы GetDataKKT возвращал данные ККТ B с ФД кассы A.
    #[tokio::test]
    async fn reconciled_fd_message_is_bound_to_kkt() -> Result<()> {
        use std::sync::atomic::AtomicU64;
        const KKT_A: &str = "00106700000053-rec-a";
        const KKT_B: &str = "00106700000054-rec-b";
        let swapped = Arc::new(AtomicBool::new(false));
        let fd = Arc::new(AtomicU64::new(10));
        let (flag, fd_c) = (Arc::clone(&swapped), Arc::clone(&fd));
        let (mock, _) = scripted_kkt(move |kind, _| {
            let b = flag.load(Ordering::SeqCst);
            match kind {
                "getDeviceInfo" | "getDeviceStatus" => {
                    Some(json!({"deviceInfo":{"serial": if b { KKT_B } else { KKT_A }}}))
                }
                "getFnStatus" if b => {
                    Some(json!({"fnStatus":{"fiscalDocumentNumber": 99, "serial": FN_SERIAL}}))
                }
                "getFnStatus" => Some(
                    json!({"fnStatus":{"fiscalDocumentNumber": fd_c.load(Ordering::SeqCst), "serial": FN_SERIAL}}),
                ),
                "sell" => {
                    fd_c.fetch_add(1, Ordering::SeqCst);
                    None
                }
                "getLastFiscalParams" => last_params(fd_c.load(Ordering::SeqCst), 10.0),
                _ => Some(json!({})),
            }
        });
        let mut drv = Atol5Driver::new_shared(shared_cfg("atol-rec-port"), Box::new(mock));
        assert!(matches!(
            drv.run_json_task(&sell_task(10.0), Duration::from_millis(300))
                .await,
            Err(OpenKkmError::Indeterminate(_))
        ));
        // Сверка в другой команде: чек пробит (ФД №11), новая операция не выполнялась.
        let res = drv.execute(&open_shift_request()).await;
        assert!(
            matches!(
                &res,
                Err(OpenKkmError::FiscalDevice {
                    code: RECONCILED_PRINTED_CODE,
                    ..
                })
            ),
            "{res:?}"
        );
        // Кассу заменили.
        drv.reset_connection().await;
        swapped.store(true, Ordering::SeqCst);
        let resp = drv
            .execute(&CommandRequest {
                command: "GetDataKKT".into(),
                ..Default::default()
            })
            .await?;
        assert!(!resp.message.contains("ФД №11"), "{}", resp.message);
        assert_eq!(resp.info.map(|i| i.kkt_number).unwrap_or_default(), KKT_B);
        Ok(())
    }

    type DtoHandler = Arc<dyn Fn(&str) -> Result<Value> + Send + Sync>;

    /// Сессия DTO10-заглушка: обработчик получает тип задания.
    struct FakeDto {
        handler: DtoHandler,
    }

    impl DtoSession for FakeDto {
        fn is_opened(&self) -> bool {
            true
        }
        fn close(&self) {}
        fn process_json(&self, task: &Value) -> Result<Value> {
            (self.handler)(task["type"].as_str().unwrap_or_default())
        }
        fn open_receipt_type(&self) -> Result<u32> {
            fake_receipt_type(&self.handler)
        }
        fn device_reboot(&self) -> Result<()> {
            (self.handler)(FAKE_REBOOT).map(|_| ())
        }
    }

    /// Вызов `libfptr_device_reboot` в журнале заглушки (не JSON-задание).
    const FAKE_REBOOT: &str = "<libfptr_device_reboot>";
    /// Запрос статуса `libfptr_query_data` в журнале заглушки: ответ `{"receiptType": n}`.
    const FAKE_RECEIPT_TYPE: &str = "<libfptr_query_data>";

    fn fake_receipt_type(handler: &DtoHandler) -> Result<u32> {
        let out = handler(FAKE_RECEIPT_TYPE)?;
        Ok(out
            .get("receiptType")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0))
    }

    fn dto_driver(
        id: &str,
        handler: impl Fn(&str) -> Result<Value> + Send + Sync + 'static,
    ) -> Atol5Driver {
        let cfg = shared_cfg(id);
        let key = Atol5Driver::device_key(&cfg);
        let session: Box<dyn DtoSession> = Box::new(FakeDto {
            handler: Arc::new(handler),
        });
        Atol5Driver::build(
            cfg,
            AtolBackend::Dto10(Arc::new(Mutex::new(session))),
            Some(key),
        )
    }

    /// Ревью: начальное состояние смены было «закрыта» (1). Если getDeviceStatus не сообщал
    /// shiftState, а getShiftStatus не ответил, GetDataKKT возвращал «закрыта», и менеджер
    /// считал закрытие подтверждённым — обновление шло без force при открытой смене. Теперь
    /// непрочитанное состояние — «неизвестно» (0), в том числе вместо прежнего значения.
    #[tokio::test]
    async fn unread_shift_state_is_unknown_not_closed() -> Result<()> {
        const KKT: &str = "00106700000070-shift-unknown";
        // 0 — getShiftStatus падает, 1 — «closed», 2 — «opened» в getDeviceStatus.
        let mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let m = Arc::clone(&mode);
        let mut drv = dto_driver("atol-shift-unknown", move |kind| {
            let mode = m.load(Ordering::SeqCst);
            match kind {
                "getDeviceStatus" if mode == 2 => {
                    Ok(json!({"deviceStatus":{"serial": KKT, "shiftState": "opened"}}))
                }
                "getDeviceStatus" => Ok(json!({"deviceStatus":{"serial": KKT}})),
                "getShiftStatus" if mode == 1 => Ok(json!({"shiftStatus":{"state":"closed"}})),
                "getShiftStatus" => Err(OpenKkmError::FiscalDevice {
                    code: 1,
                    message: "нет связи".into(),
                }),
                "getFnStatus" => {
                    Ok(json!({"fnStatus":{"fiscalDocumentNumber": 5, "serial": FN_SERIAL}}))
                }
                _ => Ok(json!({})),
            }
        });
        async fn state(drv: &mut Atol5Driver) -> Result<Option<u8>> {
            let resp = drv
                .execute(&CommandRequest {
                    command: "GetDataKKT".into(),
                    ..Default::default()
                })
                .await?;
            assert_eq!(resp.status, ExecuteStatus::Ok, "{resp:?}");
            Ok(resp.info.map(|i| i.session_state))
        }
        assert_eq!(state(&mut drv).await?, Some(0), "не прочитано — неизвестно");
        mode.store(1, Ordering::SeqCst);
        assert_eq!(state(&mut drv).await?, Some(1));
        // Прежнее «закрыта» не переносится в опрос, где состояние не прочитано.
        mode.store(0, Ordering::SeqCst);
        assert_eq!(
            state(&mut drv).await?,
            Some(0),
            "прежнее значение не используется"
        );
        mode.store(2, Ordering::SeqCst);
        assert_eq!(state(&mut drv).await?, Some(2), "из getDeviceStatus");
        drv.clear_pending();
        Ok(())
    }

    /// Ревью (критично): тайм-аут ответа освобождал блокировку ККТ, хотя вызов DLL продолжал
    /// пробивать чек. Второй экземпляр драйвера той же ККТ видел прежний номер ФД, «сверял»
    /// операцию как непробитую и пробивал второй чек. Теперь блокировка ККТ держится до
    /// фактического возврата DLL: второй экземпляр не сверяет и не пробивает документ.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn timed_out_dll_call_keeps_kkt_locked_for_other_driver() -> Result<()> {
        use std::sync::atomic::{AtomicU64, AtomicUsize};
        const KKT: &str = "00106700000060-dll-hang";
        let fd = Arc::new(AtomicU64::new(10));
        let sold_b = Arc::new(AtomicUsize::new(0));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Mutex::new(wait);
        let status = |fd: &AtomicU64| {
            Ok(
                json!({"fnStatus":{"fiscalDocumentNumber": fd.load(Ordering::SeqCst), "serial": FN_SERIAL}}),
            )
        };
        let fd_a = Arc::clone(&fd);
        let mut a = dto_driver("atol-dll-hang-a", move |kind| match kind {
            "getDeviceInfo" => Ok(json!({"deviceInfo":{"serial": KKT}})),
            "getFnStatus" => status(&fd_a),
            "sell" => {
                // DLL «зависла»: чек пробивается уже после тайм-аута ответа кассе.
                if let Ok(rx) = wait.lock() {
                    let _ = rx.recv_timeout(Duration::from_secs(10));
                }
                let n = fd_a.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!({"fiscalParams":{"fiscalDocumentNumber": n, "fiscalDocumentSign": "1"}}))
            }
            _ => Ok(json!({})),
        });
        let (fd_b, sold) = (Arc::clone(&fd), Arc::clone(&sold_b));
        let mut b = dto_driver("atol-dll-hang-b", move |kind| match kind {
            "getDeviceInfo" => Ok(json!({"deviceInfo":{"serial": KKT}})),
            "getFnStatus" => status(&fd_b),
            "getFnInfo" => Ok(json!({"fnInfo":{"serial": FN_SERIAL}})),
            "getLastFiscalParams" => Ok(json!({"fiscalParams":{
                "fiscalDocumentNumber": fd_b.load(Ordering::SeqCst), "fiscalDocumentSign": "1",
                "total": 10.0, "receiptType": "sell"}})),
            "sell" => {
                sold.fetch_add(1, Ordering::SeqCst);
                let n = fd_b.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!({"fiscalParams":{"fiscalDocumentNumber": n, "fiscalDocumentSign": "1"}}))
            }
            _ => Ok(json!({})),
        });
        let first = a
            .run_json_task(&sell_task(10.0), Duration::from_millis(200))
            .await;
        assert!(
            matches!(first, Err(OpenKkmError::Indeterminate(_))),
            "{first:?}"
        );
        assert!(a.operation_in_flight(), "вызов DLL ещё идёт");
        // Вызов DLL экземпляра A ещё идёт: B не сверяет и не пробивает чек.
        let busy = |res: &Result<Value>| matches!(res, Err(OpenKkmError::DeviceInactive(m)) if m.contains(KKT) && m.contains("не завершился"));
        let second = b
            .run_json_task(&sell_task(10.0), Duration::from_millis(500))
            .await;
        assert!(busy(&second), "{second:?}");
        let ready = b.ensure_fiscal_ready().await.map(|_| Value::Null);
        assert!(busy(&ready), "{ready:?}");
        assert_eq!(sold_b.load(Ordering::SeqCst), 0, "второй чек не отправлен");
        assert_eq!(fd.load(Ordering::SeqCst), 10);
        // DLL завершила чек (ФД №11) — блокировка освобождена, сверка видит пробитый чек.
        let _ = release.send(());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while a.operation_in_flight() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!a.operation_in_flight());
        let third = b
            .run_json_task(&sell_task(10.0), Duration::from_millis(500))
            .await;
        assert!(
            matches!(
                third,
                Err(OpenKkmError::FiscalDevice {
                    code: RECONCILED_PRINTED_CODE,
                    ..
                })
            ),
            "{third:?}"
        );
        assert_eq!(sold_b.load(Ordering::SeqCst), 0, "второй чек не отправлен");
        pending_registry().by_kkt.remove(KKT);
        Ok(())
    }

    /// Ревью: ручная отмена открытого документа (CancelOpenedCheck) отправлялась без
    /// блокировки ККТ — посреди фискальной операции другого экземпляра драйвера той же ККТ
    /// и при её несверенном исходе. Теперь отмена ждёт блокировку ККТ, перечитывает реестр и
    /// не выполняется, пока операция другого экземпляра не сверена.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_opened_check_waits_for_kkt_lock_and_reconciliation() -> Result<()> {
        const KKT: &str = "00106700000061-cancel";
        let busy = Arc::new(AtomicBool::new(false));
        let overlap = Arc::new(AtomicBool::new(false));
        let lose_reply = Arc::new(AtomicBool::new(false));
        let lost_sale = Arc::new(AtomicBool::new(false));
        let kkt = |busy: Arc<AtomicBool>, overlap: Arc<AtomicBool>, lose: Arc<AtomicBool>| {
            let lost = Arc::clone(&lost_sale);
            scripted_kkt(move |kind, _| match kind {
                "getDeviceInfo" => Some(json!({"deviceInfo":{"serial": KKT}})),
                // После чека с потерянным ответом номер ФД вырос на 2 — исход не подтверждён.
                "getFnStatus" if lose.load(Ordering::SeqCst) && lost.load(Ordering::SeqCst) => {
                    Some(json!({"fnStatus":{"fiscalDocumentNumber": 12, "serial": FN_SERIAL}}))
                }
                "getFnStatus" => fn_status_10(),
                "cancelDocument" => {
                    if busy.load(Ordering::SeqCst) {
                        overlap.store(true, Ordering::SeqCst);
                    }
                    Some(json!({}))
                }
                "sell" if lose.load(Ordering::SeqCst) => {
                    lost.store(true, Ordering::SeqCst);
                    None
                }
                "sell" => {
                    busy.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(400));
                    busy.store(false, Ordering::SeqCst);
                    fiscal_ok()
                }
                _ => Some(json!({})),
            })
        };
        let (mx, _) = kkt(
            Arc::clone(&busy),
            Arc::clone(&overlap),
            Arc::clone(&lose_reply),
        );
        let (my, seen_y) = kkt(
            Arc::clone(&busy),
            Arc::clone(&overlap),
            Arc::clone(&lose_reply),
        );
        let mut x = Atol5Driver::new_shared(shared_cfg("atol-cancel-x"), Box::new(mx));
        let mut y = Atol5Driver::new_shared(shared_cfg("atol-cancel-y"), Box::new(my));
        let cancel = CommandRequest {
            command: "DoAdditionalAction".into(),
            additional_actions: Some("CancelOpenedCheck".into()),
            timeout: Some(5),
            ..Default::default()
        };
        let first = tokio::spawn(async move {
            let res = x
                .run_json_task(&sell_task(10.0), Duration::from_secs(3))
                .await;
            (x, res)
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !busy.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(busy.load(Ordering::SeqCst), "чек экземпляра X начат");
        let res = y.execute(&cancel).await;
        assert!(res.is_ok(), "{res:?}");
        let (mut x, sold) = first
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        assert!(sold.is_ok(), "{sold:?}");
        assert!(
            !overlap.load(Ordering::SeqCst),
            "отмена документа отправлена во время чека другого экземпляра"
        );
        // Исход чека X неизвестен — Y не отменяет документ, который может быть его.
        lose_reply.store(true, Ordering::SeqCst);
        assert!(matches!(
            x.run_json_task(&sell_task(10.0), Duration::from_millis(300))
                .await,
            Err(OpenKkmError::Indeterminate(_))
        ));
        let before = sent(&seen_y, "cancelDocument");
        let res = y.execute(&cancel).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не сверена")),
            "{res:?}"
        );
        assert_eq!(
            sent(&seen_y, "cancelDocument"),
            before,
            "отмена не отправлена"
        );
        pending_registry().by_kkt.remove(KKT);
        Ok(())
    }

    /// Сессия DTO10-заглушка, которую драйвер закрывает после ошибки (как DLL): следующий
    /// вызов открывает её заново.
    struct ClosingDto {
        opened: AtomicBool,
        handler: DtoHandler,
    }

    impl DtoSession for ClosingDto {
        fn is_opened(&self) -> bool {
            self.opened.load(Ordering::SeqCst)
        }
        fn close(&self) {
            self.opened.store(false, Ordering::SeqCst);
        }
        fn process_json(&self, task: &Value) -> Result<Value> {
            self.opened.store(true, Ordering::SeqCst);
            (self.handler)(task["type"].as_str().unwrap_or_default())
        }
        fn open_receipt_type(&self) -> Result<u32> {
            self.opened.store(true, Ordering::SeqCst);
            fake_receipt_type(&self.handler)
        }
        fn device_reboot(&self) -> Result<()> {
            self.opened.store(true, Ordering::SeqCst);
            (self.handler)(FAKE_REBOOT).map(|_| ())
        }
    }

    /// Короткий график ожидания связи после перезагрузки для тестов.
    const FAST_REBOOT: RebootSchedule = RebootSchedule {
        early_probe: Some(Duration::from_millis(2)),
        initial_wait: Duration::from_millis(5),
        interval: Duration::from_millis(5),
        attempts: 4,
        max_total: Duration::from_secs(60),
    };

    fn restart_request(via_action: bool) -> CommandRequest {
        if via_action {
            CommandRequest {
                command: "DoAdditionalAction".into(),
                additional_actions: Some("RestartKKT".into()),
                ..Default::default()
            }
        } else {
            CommandRequest {
                command: "RestartKKT".into(),
                ..Default::default()
            }
        }
    }

    /// ККТ под ДТО 10 для проверки RestartKKT: `receipt` — тип открытого чека,
    /// `back_after` — с какого по счёту запроса состояния после перезагрузки ККТ отвечает
    /// (`usize::MAX` — не отвечает; `0` и `1` — отвечает без перерыва). Журнал — все вызовы
    /// заглушки.
    fn reboot_driver(
        id: &str,
        serial: &'static str,
        receipt: u32,
        back_after: usize,
    ) -> (Atol5Driver, Arc<std::sync::Mutex<Vec<String>>>) {
        reboot_driver_with(id, serial, receipt, back_after, None)
    }

    /// То же, но `libfptr_device_reboot` возвращает ошибку с кодом `reboot_error` — ККТ при
    /// этом не перезагружается (команда до неё не дошла).
    fn reboot_driver_with(
        id: &str,
        serial: &'static str,
        receipt: u32,
        back_after: usize,
        reboot_error: Option<i32>,
    ) -> (Atol5Driver, Arc<std::sync::Mutex<Vec<String>>>) {
        reboot_driver_scripted(id, serial, receipt, reboot_error, move |n| {
            if n < back_after {
                Err(OpenKkmError::FiscalDevice {
                    code: dto10::LIBFPTR_ERROR_NO_CONNECTION,
                    message: "Нет связи".into(),
                })
            } else {
                Ok(json!({"deviceInfo":{"serial": serial}}))
            }
        })
    }

    /// ККТ под ДТО 10, у которой ответ на `n`-й (с 1) запрос состояния после перезагрузки
    /// задаёт `probe`.
    fn reboot_driver_scripted(
        id: &str,
        serial: &'static str,
        receipt: u32,
        reboot_error: Option<i32>,
        probe: impl Fn(usize) -> Result<Value> + Send + Sync + 'static,
    ) -> (Atol5Driver, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::atomic::AtomicUsize;
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&log);
        let rebooted = Arc::new(AtomicBool::new(false));
        let probes = Arc::new(AtomicUsize::new(0));
        let handler: DtoHandler = Arc::new(move |kind: &str| {
            if let Ok(mut g) = seen.lock() {
                g.push(kind.to_string());
            }
            match kind {
                FAKE_RECEIPT_TYPE => Ok(json!({"receiptType": receipt})),
                FAKE_REBOOT => {
                    if let Some(code) = reboot_error {
                        return Err(OpenKkmError::FiscalDevice {
                            code,
                            message: "Ошибка перезагрузки".into(),
                        });
                    }
                    rebooted.store(true, Ordering::SeqCst);
                    Ok(Value::Null)
                }
                "getDeviceInfo" | "getDeviceStatus" => {
                    if rebooted.load(Ordering::SeqCst) {
                        return probe(probes.fetch_add(1, Ordering::SeqCst) + 1);
                    }
                    Ok(json!({"deviceInfo":{"serial": serial}}))
                }
                _ => Ok(json!({})),
            }
        });
        let cfg = shared_cfg(id);
        let key = Atol5Driver::device_key(&cfg);
        let session: Box<dyn DtoSession> = Box::new(ClosingDto {
            opened: AtomicBool::new(false),
            handler,
        });
        let mut drv = Atol5Driver::build(
            cfg,
            AtolBackend::Dto10(Arc::new(Mutex::new(session))),
            Some(key),
        );
        drv.reboot_schedule = FAST_REBOOT;
        (drv, log)
    }

    /// RestartKKT вызывает метод C API `libfptr_device_reboot` (а не JSON-задание
    /// `reboot`, которого нет в документации ДТО 10) — один раз, после проверки статуса, и
    /// отвечает «успешно» только после ответа ККТ на запрос состояния.
    #[tokio::test]
    async fn restart_kkt_calls_device_reboot_and_waits_for_kkt() -> Result<()> {
        for via_action in [false, true] {
            let (mut drv, log) = reboot_driver("atol-reboot-ok", "00106700000090-reboot", 0, 3);
            let resp = drv.execute(&restart_request(via_action)).await?;
            assert_eq!(resp.status, ExecuteStatus::Ok, "{resp:?}");
            assert!(resp.message.contains("снова на связи"), "{}", resp.message);
            let calls = log.lock().map(|g| g.clone()).unwrap_or_default();
            assert_eq!(sent(&log, FAKE_REBOOT), 1, "{calls:?}");
            assert_eq!(
                sent(&log, "reboot"),
                0,
                "JSON-задание reboot не отправляется"
            );
            let status_at = calls.iter().position(|k| k == FAKE_RECEIPT_TYPE);
            let reboot_at = calls.iter().position(|k| k == FAKE_REBOOT);
            assert!(status_at < reboot_at, "статус — до перезагрузки: {calls:?}");
            assert!(
                calls[reboot_at.unwrap_or(0)..]
                    .iter()
                    .filter(|k| *k == "getDeviceStatus")
                    .count()
                    >= 3,
                "ожидание связи до ответа ККТ: {calls:?}"
            );
        }
        Ok(())
    }

    /// Открытый чек: перезагрузка не выполняется, ошибка с порядком действий.
    #[tokio::test]
    async fn restart_kkt_refused_with_open_receipt() {
        let (mut drv, log) = reboot_driver("atol-reboot-open", "00106700000091-reboot", 1, 1);
        let res = drv.execute(&restart_request(false)).await;
        assert!(
            matches!(&res, Err(OpenKkmError::InvalidRequest(m)) if m.contains("открыт чек")),
            "{res:?}"
        );
        assert_eq!(sent(&log, FAKE_REBOOT), 0);
    }

    /// ККТ не вернулась в срок: ошибка «перезагрузка, ККТ не ответила» с порядком действий,
    /// команда перезагрузки не повторяется.
    #[tokio::test]
    async fn restart_kkt_not_back_reports_algorithm_without_retry() {
        let (mut drv, log) =
            reboot_driver("atol-reboot-lost", "00106700000092-reboot", 0, usize::MAX);
        let res = drv.execute(&restart_request(false)).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m))
                if m.contains("не ответила") && m.contains("кнопкой питания")),
            "{res:?}"
        );
        assert_eq!(sent(&log, FAKE_REBOOT), 1, "перезагрузка не повторяется");
        assert_eq!(
            sent(&log, "getDeviceStatus"),
            FAST_REBOOT.attempts as usize + 1,
            "ранняя проверка и попытки связи — по графику"
        );
    }

    /// ККТ отвечала на каждую проверку без перерыва связи: перезагрузка не подтверждена —
    /// `NotConfirmed` (не успех и не «ККТ не отвечает»), проверок — две.
    #[tokio::test]
    async fn restart_kkt_without_gap_is_not_confirmed() {
        let (mut drv, log) = reboot_driver("atol-reboot-nogap", "00106700000093-reboot", 0, 1);
        let res = drv.execute(&restart_request(false)).await;
        assert!(
            matches!(&res, Err(OpenKkmError::NotConfirmed(m))
                if m.contains("перерыва связи не было") && !m.contains("нет связи")),
            "{res:?}"
        );
        assert_eq!(sent(&log, FAKE_REBOOT), 1);
        assert_eq!(
            sent(&log, "getDeviceStatus"),
            2,
            "ранняя проверка и первая попытка"
        );
    }

    /// `libfptr_device_reboot` вернул «нет связи», а ККТ затем отвечала без перерыва: «нет
    /// связи» в ответ на сам вызов перерывом не считается — перезагрузка не подтверждена, в
    /// тексте — что команда, вероятно, не дошла.
    #[tokio::test]
    async fn restart_kkt_no_connection_then_continuous_answers_is_not_confirmed() {
        let (mut drv, log) = reboot_driver_with(
            "atol-reboot-nc",
            "00106700000094-reboot",
            0,
            1,
            Some(dto10::LIBFPTR_ERROR_NO_CONNECTION),
        );
        let res = drv.execute(&restart_request(false)).await;
        assert!(
            matches!(&res, Err(OpenKkmError::NotConfirmed(m))
                if m.contains("перерыва связи не было") && m.contains("не дошла")),
            "{res:?}"
        );
        assert_eq!(sent(&log, FAKE_REBOOT), 1, "перезагрузка не повторяется");
        assert_eq!(sent(&log, "getDeviceStatus"), 2);
    }

    /// Ошибка `libfptr_device_reboot`, кроме «нет связи»: ошибка без ожидания связи.
    #[tokio::test]
    async fn restart_kkt_other_error_fails_without_waiting() {
        let (mut drv, log) = reboot_driver_with(
            "atol-reboot-err",
            "00106700000095-reboot",
            0,
            1,
            Some(dto10::LIBFPTR_ERROR_NO_CONNECTION + 1000),
        );
        let res = drv.execute(&restart_request(false)).await;
        assert!(
            matches!(&res, Err(OpenKkmError::FiscalDevice { code, .. })
                if *code == dto10::LIBFPTR_ERROR_NO_CONNECTION + 1000),
            "{res:?}"
        );
        assert_eq!(sent(&log, FAKE_REBOOT), 1);
        assert_eq!(sent(&log, "getDeviceStatus"), 0, "ожидания связи нет");
    }

    /// Ревью: ККТ ответила на раннюю проверку кодом ошибки (она на связи), затем нормальным
    /// состоянием — перерыва связи не было, перезагрузка не подтверждена.
    #[tokio::test]
    async fn restart_kkt_device_error_answer_is_not_a_gap() {
        let (mut drv, log) = reboot_driver_scripted(
            "atol-reboot-deverr",
            "00106700000096-reboot",
            0,
            None,
            |n| {
                if n == 1 {
                    Err(OpenKkmError::FiscalDevice {
                        code: 231,
                        message: "Ошибка ККТ".into(),
                    })
                } else {
                    Ok(json!({}))
                }
            },
        );
        let res = drv.execute(&restart_request(false)).await;
        assert!(
            matches!(&res, Err(OpenKkmError::NotConfirmed(m)) if m.contains("перерыва связи не было")),
            "{res:?}"
        );
        assert_eq!(sent(&log, "getDeviceStatus"), 2);
    }

    /// Сбой связи (коды ДТО 10 «нет связи», «порт недоступен», «порт занят»), затем
    /// нормальное состояние — перезагрузка подтверждена.
    #[tokio::test]
    async fn restart_kkt_link_failure_then_answer_is_confirmed() -> Result<()> {
        for code in [
            dto10::LIBFPTR_ERROR_NO_CONNECTION,
            dto10::LIBFPTR_ERROR_PORT_NOT_AVAILABLE,
            dto10::LIBFPTR_ERROR_PORT_BUSY,
            dto10::LIBFPTR_ERROR_CONNECTION_DISABLED,
        ] {
            let (mut drv, log) = reboot_driver_scripted(
                "atol-reboot-link",
                "00106700000097-reboot",
                0,
                None,
                move |n| {
                    if n == 1 {
                        Err(OpenKkmError::FiscalDevice {
                            code,
                            message: "Связь".into(),
                        })
                    } else {
                        Ok(json!({}))
                    }
                },
            );
            let resp = drv.execute(&restart_request(false)).await?;
            assert_eq!(resp.status, ExecuteStatus::Ok, "код {code}: {resp:?}");
            assert_eq!(sent(&log, "getDeviceStatus"), 2, "код {code}");
        }
        Ok(())
    }

    /// После перерыва ККТ отвечает только кодом ошибки — не «перезагружена» и не «не
    /// ответила», а «отвечает с ошибкой».
    #[tokio::test]
    async fn restart_kkt_error_answers_after_gap_are_reported() {
        let (mut drv, _log) = reboot_driver_scripted(
            "atol-reboot-errgap",
            "00106700000098-reboot",
            0,
            None,
            |n| {
                if n == 1 {
                    Err(OpenKkmError::FiscalDevice {
                        code: dto10::LIBFPTR_ERROR_NO_CONNECTION,
                        message: "Нет связи".into(),
                    })
                } else {
                    Err(OpenKkmError::FiscalDevice {
                        code: 231,
                        message: "Ошибка ККТ".into(),
                    })
                }
            },
        );
        let res = drv.execute(&restart_request(false)).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m))
                if m.contains("снова отвечает, но с ошибкой") && m.contains("Ошибка ККТ")),
            "{res:?}"
        );
    }

    /// Ревью: долгая ранняя проверка исчерпала срок ожидания — проверка обрывается по сроку,
    /// попыток по графику больше нет, ответ «не ответила».
    #[tokio::test]
    async fn restart_kkt_slow_probe_is_bounded_by_budget() {
        let (mut drv, log) =
            reboot_driver_scripted("atol-reboot-slow", "00106700000099-reboot", 0, None, |n| {
                if n == 1 {
                    std::thread::sleep(Duration::from_secs(2));
                }
                Ok(json!({}))
            });
        drv.reboot_schedule = RebootSchedule {
            early_probe: Some(Duration::from_millis(2)),
            initial_wait: Duration::from_millis(400),
            interval: Duration::from_millis(5),
            attempts: 4,
            max_total: Duration::from_millis(300),
        };
        let started = std::time::Instant::now();
        let res = drv.execute(&restart_request(false)).await;
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "проверка не ограничена сроком: {:?}",
            started.elapsed()
        );
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не ответила")),
            "{res:?}"
        );
        assert_eq!(sent(&log, "getDeviceStatus"), 1, "после срока попыток нет");
    }

    /// Прямой протокол: официальной команды перезагрузки нет — UnsupportedCommand.
    #[tokio::test]
    async fn restart_kkt_native_protocol_is_unsupported() {
        let mut drv = test_driver();
        let res = drv.execute(&restart_request(false)).await;
        assert!(
            matches!(&res, Err(OpenKkmError::UnsupportedCommand(m))
                if m.contains("ДТО 10") && m.contains("кнопкой питания")),
            "{res:?}"
        );
    }

    /// ККТ, у которой смена закрыта до openShift; `serial` — заводской номер в
    /// getDeviceInfo после первого чека (на порту может оказаться другая ККТ).
    fn closed_shift_driver(
        id: &str,
        first: &'static str,
        after: Option<&'static str>,
        opened_shifts: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Atol5Driver {
        let shift = Arc::new(AtomicBool::new(false));
        let tried = Arc::new(AtomicBool::new(false));
        let handler: DtoHandler = Arc::new(move |kind: &str| match kind {
            "getDeviceInfo" | "getDeviceStatus" => {
                let sn = match after {
                    Some(other) if tried.load(Ordering::SeqCst) => other,
                    _ => first,
                };
                Ok(json!({"deviceInfo":{"serial": sn}}))
            }
            "getFnStatus" => {
                Ok(json!({"fnStatus":{"fiscalDocumentNumber": 10, "serial": FN_SERIAL}}))
            }
            "sell" if !shift.load(Ordering::SeqCst) => {
                tried.store(true, Ordering::SeqCst);
                Err(OpenKkmError::FiscalDevice {
                    code: 68,
                    message: "Смена истекла".into(),
                })
            }
            "sell" => {
                Ok(json!({"fiscalParams":{"fiscalDocumentNumber": 11, "fiscalDocumentSign": "1"}}))
            }
            "openShift" => {
                opened_shifts.fetch_add(1, Ordering::SeqCst);
                shift.store(true, Ordering::SeqCst);
                Ok(json!({}))
            }
            _ => Ok(json!({})),
        });
        let cfg = shared_cfg(id);
        let key = Atol5Driver::device_key(&cfg);
        let session: Box<dyn DtoSession> = Box::new(ClosingDto {
            opened: AtomicBool::new(true),
            handler,
        });
        Atol5Driver::build(
            cfg,
            AtolBackend::Dto10(Arc::new(Mutex::new(session))),
            Some(key),
        )
    }

    /// Ревью: после ошибки 68 (смена истекла) DLL закрывала сессию, идентификация ККТ
    /// сбрасывалась, и автооткрытие смены отказывало «связь прервалась» — при оплате в
    /// составе чека деньги уже списаны. Теперь после переподключения ККТ определяется заново:
    /// та же ККТ — смена открывается и чек пробивается; другая — операция не выполняется.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_open_shift_reidentifies_kkt_after_dll_reconnect() -> Result<()> {
        use std::sync::atomic::AtomicUsize;
        const KKT: &str = "00106700000062-shift";
        let opened = Arc::new(AtomicUsize::new(0));
        let mut drv = closed_shift_driver("atol-shift-same", KKT, None, Arc::clone(&opened));
        let request = CommandRequest {
            command: "RegisterCheck".into(),
            ..Default::default()
        };
        let res = drv
            .run_receipt(&request, &sell_task(10.0), Duration::from_secs(5))
            .await;
        assert!(
            res.as_ref().is_ok_and(Atol5Driver::has_fiscal_params),
            "{res:?}"
        );
        assert_eq!(opened.load(Ordering::SeqCst), 1);

        // После переподключения на порту другая ККТ: смена и чек не отправляются.
        const OTHER: &str = "00106700000063-other";
        let opened = Arc::new(AtomicUsize::new(0));
        let mut drv =
            closed_shift_driver("atol-shift-other", KKT, Some(OTHER), Arc::clone(&opened));
        let res = drv
            .run_receipt(&request, &sell_task(10.0), Duration::from_secs(5))
            .await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains(OTHER) && m.contains("не выполнялась")),
            "{res:?}"
        );
        assert_eq!(
            opened.load(Ordering::SeqCst),
            0,
            "смена открыта на другой ККТ"
        );
        pending_registry().by_kkt.remove(KKT);
        pending_registry().by_kkt.remove(OTHER);
        Ok(())
    }

    /// Ревью: сверка в GetDataKKT брала блокировку ККТ мимо единого пути: зависший
    /// getFnStatus освобождал блокировку по тайм-ауту и не попадал в реестр зависших
    /// вызовов — другой экземпляр драйвера той же ККТ сверял и пробивал документ, пока
    /// DLL ещё работала. Теперь блокировка держится до фактического возврата DLL.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn get_data_kkt_reconciliation_keeps_kkt_locked_while_dll_hangs() -> Result<()> {
        const KKT: &str = "00106700000064-init-hang";
        let hang = Arc::new(AtomicBool::new(false));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Mutex::new(wait);
        let fn_status =
            || Ok(json!({"fnStatus":{"fiscalDocumentNumber": 10, "serial": FN_SERIAL}}));
        let hang_a = Arc::clone(&hang);
        let mut a = dto_driver("atol-init-hang-a", move |kind| match kind {
            "getDeviceInfo" | "getDeviceStatus" => Ok(json!({"deviceInfo":{"serial": KKT}})),
            "getFnStatus" if hang_a.load(Ordering::SeqCst) => {
                if let Ok(rx) = wait.lock() {
                    let _ = rx.recv_timeout(Duration::from_secs(20));
                }
                fn_status()
            }
            "getFnStatus" => fn_status(),
            "getFnInfo" => Ok(json!({"fnInfo":{"serial": FN_SERIAL}})),
            // Ответ на чек потерян: исход неизвестен, операция ждёт сверки.
            "sell" => Err(OpenKkmError::Transport {
                endpoint: "dto10".into(),
                message: "обрыв".into(),
            }),
            _ => Ok(json!({})),
        });
        let mut b = dto_driver("atol-init-hang-b", move |kind| match kind {
            "getDeviceInfo" | "getDeviceStatus" => Ok(json!({"deviceInfo":{"serial": KKT}})),
            "getFnStatus" => fn_status(),
            "getFnInfo" => Ok(json!({"fnInfo":{"serial": FN_SERIAL}})),
            _ => Ok(json!({})),
        });
        let lost = a
            .run_json_task(&sell_task(10.0), Duration::from_secs(2))
            .await;
        assert!(
            matches!(lost, Err(OpenKkmError::Indeterminate(_))),
            "{lost:?}"
        );
        hang.store(true, Ordering::SeqCst);
        let _ = a
            .execute(&CommandRequest {
                command: "GetDataKKT".into(),
                ..Default::default()
            })
            .await;
        assert!(a.operation_in_flight(), "вызов DLL ещё идёт");
        let ready = b.ensure_fiscal_ready().await;
        assert!(
            matches!(&ready, Err(OpenKkmError::DeviceInactive(m)) if m.contains(KKT) && m.contains("не завершился")),
            "{ready:?}"
        );
        let _ = release.send(());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while a.operation_in_flight() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pending_registry().by_kkt.remove(KKT);
        Ok(())
    }
}
