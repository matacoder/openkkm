//! Обезличенный диагностический снимок для анонимной телеметрии (событие `diag_snapshot`).
//!
//! Когда устройство раз за разом не отвечает (ошибка инициализации, две подряд ошибки
//! протокола/связи за 30 минут, неизвестный исход операции), OpenKKM в фоне собирает
//! технические сведения о компьютере и отправляет их вместе с событием — только если
//! телеметрия включена. Состав снимка задан типами [`DiagSnapshot`]: перечисления и строки,
//! прошедшие проверку по белому списку. Пути, имена пользователей, серийные номера, ИНН,
//! адреса, названия сторонних программ и содержимое чеков в снимок не попадают.
//!
//! Сырые данные ([`DiagFacts`]) живут только в памяти и не сериализуются.

use crate::pe_info::{PeBitness, PeInfo};
use crate::port_conflict::PortOwner;
use crate::telemetry::{sanitize_device_kind, sanitize_error_message};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use openkkm_core::config::TransportConfig;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::Path;

/// Версия схемы снимка.
pub const DIAG_SCHEMA_VERSION: u8 = 1;
/// Предел размера снимка в JSON, байт.
pub const MAX_SNAPSHOT_BYTES: usize = 4096;
/// Окно, в котором две ошибки протокола/связи подряд считаются повторяющимся сбоем.
pub const FAILURE_WINDOW_MINUTES: i64 = 30;
/// Не чаще одного снимка на устройство и сигнатуру ошибки за этот срок.
pub const SIGNATURE_INTERVAL_HOURS: i64 = 6;
/// Не больше снимков за сутки на установку.
pub const MAX_SNAPSHOTS_PER_DAY: usize = 5;
/// Бюджет времени на сбор снимка.
pub const COLLECT_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
/// Предел числа проверок диагностики в снимке.
const MAX_CHECKS: usize = 16;

// ---------------------------------------------------------------------------------------
// Схема снимка (всё, что может уйти в телеметрию).
// ---------------------------------------------------------------------------------------

/// Почему собран снимок.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagTrigger {
    InitError,
    RepeatedFailures,
    Indeterminate,
}

/// Вид ошибки, вызвавшей снимок.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCategory {
    Init,
    Protocol,
    Transport,
    Timeout,
    Indeterminate,
    Other,
}

impl FailureCategory {
    /// Ошибка протокола или связи (учитывается правилом повторяющихся сбоев).
    fn is_link_failure(self) -> bool {
        matches!(self, Self::Protocol | Self::Transport | Self::Timeout)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Init => "init",
            Self::Protocol => "protocol",
            Self::Transport => "transport",
            Self::Timeout => "timeout",
            Self::Indeterminate => "indeterminate",
            Self::Other => "other",
        }
    }

    /// Вид ошибки по тексту ответа (`OpenKkmError` уже преобразован в строку).
    pub fn from_error_text(text: &str) -> Self {
        let t = text.trim_start();
        if t.starts_with("Ошибка протокола") {
            Self::Protocol
        } else if t.starts_with("Ошибка транспорта") {
            Self::Transport
        } else if t.starts_with("Тайм-аут операции") {
            Self::Timeout
        } else {
            Self::Other
        }
    }
}

/// Вид подключения устройства.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Usb,
    Serial,
    Tcp,
    DcHttp,
    DcDll,
    Virtual,
}

impl From<&TransportConfig> for TransportKind {
    fn from(t: &TransportConfig) -> Self {
        match t {
            TransportConfig::UsbAuto => Self::Usb,
            TransportConfig::Serial { .. } => Self::Serial,
            TransportConfig::Tcp { .. } => Self::Tcp,
            TransportConfig::Http { .. } => Self::DcHttp,
            TransportConfig::DualConnectorDll { .. } => Self::DcDll,
            TransportConfig::Virtual => Self::Virtual,
        }
    }
}

/// Где лежит `DualConnector.dll` (класс каталога, без пути).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DllLocation {
    ProgramFiles,
    ProgramFilesX86,
    Windows,
    AppDir,
    Other,
}

/// Разрядность процесса.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bitness {
    X86,
    X64,
    Unknown,
}

/// Мост PowerShell к `DualConnector.dll`: как прошёл последний запуск.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeDiag {
    /// Разрядность выбранного PowerShell (`SysWOW64` — x86).
    pub powershell: Bitness,
    /// Разрядность процесса моста по `[IntPtr]::Size`.
    pub process: Bitness,
    /// Числа версии Windows PowerShell (`[5, 1, 26100, 1]`), каждое не больше 65535.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ps_version: Option<Vec<u32>>,
    /// Числа версии CLR .NET (`[4, 0, 30319, 42000]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clr_version: Option<Vec<u32>>,
    /// Этап моста из белого списка (`load`, `init`, `exchange`, `worker_timeout` …).
    pub stage: String,
    /// Код `InitResources`/`Exchange`.
    pub code: i32,
    pub bad_image_format: bool,
    /// Загрузка повторялась в PowerShell другой разрядности.
    pub bitness_retry: bool,
}

/// Установленный `DualConnector.dll`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DcDllDiag {
    pub found: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<DllLocation>,
    /// Числа версии файла из `VS_FIXEDFILEINFO` (`[1, 4, 2, 10]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_version: Option<Vec<u16>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pe: Option<PeBitness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dotnet: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge: Option<BridgeDiag>,
}

/// Состояние службы DualConnector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DcServiceDiag {
    pub state: ServiceState,
    /// Процесс DualConnector запущен (служба или приложение).
    pub process_running: bool,
    /// Порт HTTP-шлюза DualConnector на 127.0.0.1.
    pub http_port: u16,
    pub http_answers: bool,
}

/// Занят ли COM-порт устройства.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortLock {
    Free,
    Locked,
    /// Не проверялся (устройство занято командой или порт неизвестен).
    NotChecked,
}

/// Кто держит COM-порт (категория, без названия сторонней программы).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockerCategory {
    None,
    /// Порт открыт самим OpenKKM (устройство на связи).
    OpenkkmSelf,
    Dualconnector,
    AtolWebServer,
    Watchdog,
    DuplicateOpenkkm,
    /// Сторонний HTTP-сервер, занимающий порт OpenKKM.
    ForeignHttpServer,
    /// Порт занят, владельца определить нельзя.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComPortDiag {
    /// `COMn` или `tty` (Linux); иное — `other`.
    pub port: String,
    pub lock: PortLock,
    pub locker: LockerCategory,
    /// Имя файла процесса — только для известных компонентов производителей
    /// (DualConnector, АТОЛ Web-сервер, OpenKKM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locker_process: Option<String>,
}

/// Категория конфликтующей программы.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    AtolWebServer,
    DualconnectorService,
    Watchdog,
    DuplicateOpenkkm,
    ForeignHttpServer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warn,
    Error,
}

/// Проверка встроенной диагностики, найденная проблемой (идентификатор без имён и номеров).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDiag {
    pub id: String,
    pub severity: Severity,
}

/// Обезличенный диагностический снимок (поле `diag` события телеметрии).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagSnapshot {
    pub schema: u8,
    pub trigger: DiagTrigger,
    pub device_kind: String,
    pub transport: TransportKind,
    pub failure: FailureCategory,
    pub consecutive_failures: u32,
    /// Этап драйвера (белый список).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_stage: Option<String>,
    /// Код обмена драйвера (например, код `Exchange` DualConnector).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_dll: Option<DcDllDiag>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_service: Option<DcServiceDiag>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub com_port: Option<ComPortDiag>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<ConflictKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing_checks: Vec<CheckDiag>,
    pub app_version: String,
    pub os: String,
    /// Числа версии ОС: основная и сборка (например, `[10, 26100]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<Vec<u32>>,
    pub arch: String,
}

// ---------------------------------------------------------------------------------------
// Сырые сведения (только в памяти).
// ---------------------------------------------------------------------------------------

/// Служба Windows: имя, отображаемое имя, запущена ли.
#[derive(Debug, Clone, Default)]
pub struct RawService {
    pub name: String,
    pub display_name: String,
    pub running: bool,
}

/// Процесс: имя файла и путь.
#[derive(Debug, Clone, Default)]
pub struct RawProcess {
    pub name: String,
    pub exe_path: String,
}

/// COM-порт устройства и результат проверки.
#[derive(Debug, Clone, Default)]
pub struct RawComPort {
    pub port: String,
    /// `None` — не проверялся.
    pub locked: Option<bool>,
    /// Порт открыт самим OpenKKM.
    pub held_by_self: bool,
}

/// Каталоги для определения класса расположения DLL.
#[derive(Debug, Clone, Default)]
pub struct PathEnv {
    pub program_files: Option<String>,
    pub program_files_x86: Option<String>,
    pub windir: Option<String>,
    pub app_dir: Option<String>,
}

impl PathEnv {
    pub fn current() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        Self {
            program_files: var("ProgramW6432").or_else(|| var("ProgramFiles")),
            program_files_x86: var("ProgramFiles(x86)"),
            windir: var("SystemRoot").or_else(|| var("windir")),
            app_dir: std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.display().to_string())),
        }
    }
}

/// Всё, из чего строится снимок. Содержит сырые имена, пути и тексты — не сериализуется.
#[derive(Debug, Clone)]
pub struct DiagFacts {
    pub trigger: DiagTrigger,
    pub failure: FailureCategory,
    pub consecutive_failures: u32,
    pub device_kind: String,
    pub transport: TransportKind,
    /// Текст последней ошибки (используется только для этапа и кода обмена).
    pub error_text: String,
    pub dll_path: Option<String>,
    pub dll_pe: Option<PeInfo>,
    pub bridge: Option<openkkm_driver_inpas::dualconnector_dll::BridgeTrace>,
    pub services: Vec<RawService>,
    pub processes: Vec<RawProcess>,
    pub dc_port: u16,
    pub dc_listening: bool,
    pub com: Option<RawComPort>,
    /// Не принадлежащие OpenKKM владельцы HTTP-порта OpenKKM.
    pub foreign_port_owners: Vec<PortOwner>,
    /// Проверки диагностики: идентификатор и важность (`ok`/`warn`/`error`).
    pub checks: Vec<(String, String)>,
    pub paths: PathEnv,
    pub os_version: Option<String>,
    pub kernel_version: Option<String>,
}

// ---------------------------------------------------------------------------------------
// Обезличивание.
// ---------------------------------------------------------------------------------------

/// Предел части версии PowerShell, CLR и файла PE (`System.Version`, `VS_FIXEDFILEINFO`).
pub const MAX_VERSION_PART: u32 = 65_535;

/// Числа версии из структурированного источника: 1–4 части, каждая не больше `max`.
pub fn bounded_version(parts: &[u32], max: u32) -> Option<Vec<u32>> {
    ((1..=4).contains(&parts.len()) && parts.iter().all(|p| *p <= max)).then(|| parts.to_vec())
}

/// Числа версии из строки ОС вида `6.8.0` (только цифры и точки, 1–4 части).
fn dotted_numbers(s: &str) -> Option<Vec<u32>> {
    let parts: Vec<u32> = s
        .split('.')
        .map(|p| {
            if (1..=9).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()) {
                p.parse().ok()
            } else {
                None
            }
        })
        .collect::<Option<_>>()?;
    bounded_version(&parts, u32::MAX)
}

/// Этап драйвера — только известные значения.
pub fn sanitize_stage(raw: &str) -> Option<String> {
    const STAGES: &[&str] = &[
        "trust",
        "load",
        "init",
        "fields",
        "exchange",
        "bridge",
        "input",
        "worker_spawn",
        "worker_io",
        "worker_exit",
        "worker_json",
        "worker_timeout",
        "worker_output_too_large",
    ];
    let s = raw.trim();
    STAGES.contains(&s).then(|| s.to_string())
}

/// Имя порта: `COMn` (n до 3 цифр), `tty` для устройств Linux, иначе `other`.
pub fn sanitize_port_name(raw: &str) -> String {
    let p = raw.trim().trim_start_matches(r"\\.\");
    let upper = p.to_ascii_uppercase();
    if let Some(num) = upper.strip_prefix("COM") {
        if (1..=3).contains(&num.len()) && num.bytes().all(|b| b.is_ascii_digit()) {
            return upper;
        }
    }
    if p.starts_with("/dev/") {
        return "tty".to_string();
    }
    "other".to_string()
}

/// Идентификатор проверки диагностики без имён служб, PID, портов и номеров слотов.
pub fn sanitize_check_id(raw: &str) -> String {
    // Сначала более длинные префиксы.
    const IDS: &[&str] = &[
        "svc-atol-web",
        "svc-watchdog",
        "svc-dc",
        "dc-used",
        "dc-http-switch",
        "dc-dll-switch",
        "busy-com",
        "port-owner",
        "proc",
        "slot-numbering",
        "offline-devices",
        "all-clear",
        "disabled-programs",
    ];
    IDS.iter()
        .find(|id| raw == **id || raw.strip_prefix(**id).is_some_and(|r| r.starts_with('-')))
        .map_or_else(|| "other".to_string(), |id| (*id).to_string())
}

/// Класс каталога, в котором лежит файл.
pub fn classify_dll_location(path: &str, env: &PathEnv) -> DllLocation {
    let within = |dir: &Option<String>| {
        dir.as_deref()
            .is_some_and(|d| crate::port_conflict::windows_path_within(path, d))
    };
    // Program Files (x86) проверяется раньше: на 32-разрядном процессе ProgramFiles
    // указывает туда же.
    if within(&env.program_files_x86) {
        DllLocation::ProgramFilesX86
    } else if within(&env.program_files) {
        DllLocation::ProgramFiles
    } else if within(&env.windir) {
        DllLocation::Windows
    } else if within(&env.app_dir) {
        DllLocation::AppDir
    } else {
        DllLocation::Other
    }
}

/// Этап и код обмена из текста ошибки драйвера (`INPAS: обмен, код 13`,
/// `stage=exchange, ex=13`, `Сбой моста INPAS (stage=worker_timeout)`).
pub fn stage_and_code_from_text(text: &str) -> (Option<String>, Option<i32>) {
    const RU_STAGES: &[(&str, &str)] = &[
        ("INPAS: доверие к DLL", "trust"),
        ("INPAS: загрузка", "load"),
        ("INPAS: инициализация", "init"),
        ("INPAS: поля SAPacket", "fields"),
        ("INPAS: обмен", "exchange"),
        ("INPAS: мост", "bridge"),
    ];
    let mut stage = RU_STAGES
        .iter()
        .find(|(needle, _)| text.contains(needle))
        .map(|(_, s)| (*s).to_string());
    if stage.is_none() {
        if let Some(pos) = text.find("stage=") {
            let rest = &text[pos + "stage=".len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            stage = sanitize_stage(&rest[..end]);
        }
    }
    let number_after = |key: &str| -> Option<i32> {
        let pos = text.find(key)?;
        let rest = text[pos + key.len()..].trim_start();
        let end = rest
            .char_indices()
            .find(|(i, c)| !(c.is_ascii_digit() || (*i == 0 && *c == '-')))
            .map_or(rest.len(), |(i, _)| i);
        // Число — часть длинной группы цифр (номер карты, ИНН): не код.
        let tail = rest[end..].trim_start_matches([' ', '-', '.', ',']);
        if tail.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        rest[..end]
            .parse::<i32>()
            .ok()
            .filter(|v| (-99_999..=99_999).contains(v))
    };
    let code = number_after("код ").or_else(|| number_after("ex="));
    (stage, code)
}

fn conflict_kind(cat: crate::diagnostics::ConflictCategory) -> ConflictKind {
    use crate::diagnostics::ConflictCategory as C;
    match cat {
        C::AtolWebServer => ConflictKind::AtolWebServer,
        C::DualConnectorService => ConflictKind::DualconnectorService,
        C::WatchDog => ConflictKind::Watchdog,
        C::DuplicateOpenKkm => ConflictKind::DuplicateOpenkkm,
    }
}

/// Имя файла процесса для снимка: только известные компоненты производителей
/// (DualConnector, АТОЛ Web-сервер, OpenKKM), короткое имя `.exe` из латиницы.
fn vendor_process_name(name: &str, exe: &str) -> Option<String> {
    use crate::diagnostics::ConflictCategory as C;
    let cat = crate::diagnostics::classify_process_or_service(name, exe)?;
    if !matches!(
        cat,
        C::DualConnectorService | C::AtolWebServer | C::DuplicateOpenKkm
    ) {
        return None;
    }
    let file = name.rsplit(['\\', '/']).next().unwrap_or(name).trim();
    let ok = (5..=40).contains(&file.len())
        && file.to_ascii_lowercase().ends_with(".exe")
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
        && !file.contains("..")
        && file.bytes().filter(u8::is_ascii_digit).count() <= 3;
    ok.then(|| file.to_string())
}

/// Версия ОС `[основная, сборка]` из ответов sysinfo (`11 (26100)`, `26100`); на Linux —
/// основная версия дистрибутива и числа версии ядра (`6.8.0` из `6.8.0-45-generic`).
pub fn sanitize_os_version(os_version: Option<&str>, kernel: Option<&str>) -> Option<Vec<u32>> {
    // Основная версия ОС: 1–2 цифры в начале (`11 (26100)`, `24.04`), за ними — конец
    // строки, пробел или точка (иначе это часть длинного числа).
    let major = os_version.and_then(|s| {
        let s = s.trim_start();
        let d: String = s.chars().take_while(char::is_ascii_digit).collect();
        let next = s[d.len()..].chars().next();
        ((1..=2).contains(&d.len()) && matches!(next, None | Some(' ' | '.')))
            .then(|| d.parse::<u32>().ok())
            .flatten()
    });
    // Номер сборки (Windows — `26100`) или версия ядра: строка целиком — число или версия.
    let build = kernel.and_then(|k| {
        let k = k.trim();
        if cfg!(windows) && !k.bytes().all(|b| b.is_ascii_digit()) {
            None
        } else {
            dotted_numbers(k.split(['-', '+']).next().unwrap_or(""))
        }
    });
    let mut out: Vec<u32> = major.into_iter().collect();
    out.extend(build.unwrap_or_default());
    out.truncate(4);
    (!out.is_empty()).then_some(out)
}

/// Текст ошибки говорит о занятом последовательном порте (`COM6: Отказано в доступе`,
/// `Порт занят`). Порт при этом не открывается — только разбор уже полученной ошибки.
pub fn is_port_busy_error(text: &str) -> bool {
    let lower = text.to_lowercase();
    let mentions_port = lower.contains("com") || lower.contains("порт") || lower.contains("port");
    mentions_port && crate::diagnostics::is_busy_serial_error_text(text)
}

/// Сборка снимка из сырых сведений: всё, что попадает в результат, проходит белый список.
pub fn build_snapshot(f: &DiagFacts) -> DiagSnapshot {
    let (text_stage, text_code) = stage_and_code_from_text(&f.error_text);
    let is_dc_dll = f.transport == TransportKind::DcDll;
    let is_dc = is_dc_dll || f.transport == TransportKind::DcHttp;

    let bridge = f.bridge.as_ref().filter(|_| is_dc_dll).map(|t| BridgeDiag {
        powershell: match t.powershell_x86 {
            Some(true) => Bitness::X86,
            Some(false) => Bitness::X64,
            None => Bitness::Unknown,
        },
        process: match t.ptr_size {
            Some(4) => Bitness::X86,
            Some(8) => Bitness::X64,
            _ => Bitness::Unknown,
        },
        ps_version: t
            .ps_version
            .as_deref()
            .and_then(|v| bounded_version(v, MAX_VERSION_PART)),
        clr_version: t
            .clr_version
            .as_deref()
            .and_then(|v| bounded_version(v, MAX_VERSION_PART)),
        stage: sanitize_stage(&t.stage).unwrap_or_else(|| "other".to_string()),
        code: t.code.clamp(-99_999, 99_999),
        bad_image_format: t.bad_image_format,
        bitness_retry: t.bitness_retry,
    });

    let dc_dll = (is_dc_dll || f.dll_path.is_some()).then(|| DcDllDiag {
        found: f.dll_path.is_some(),
        location: f
            .dll_path
            .as_deref()
            .map(|p| classify_dll_location(p, &f.paths)),
        file_version: f
            .dll_pe
            .as_ref()
            .and_then(|pe| pe.file_version)
            .map(|v| v.to_vec()),
        pe: f.dll_pe.as_ref().map(|pe| pe.bitness),
        dotnet: f.dll_pe.as_ref().map(|pe| pe.dotnet),
        bridge,
    });

    let mut conflicts: Vec<ConflictKind> = Vec::new();
    let mut dc_installed = false;
    let mut dc_running = false;
    for s in &f.services {
        let Some(cat) = crate::diagnostics::classify_process_or_service(&s.name, &s.display_name)
        else {
            continue;
        };
        if cat == crate::diagnostics::ConflictCategory::DualConnectorService {
            dc_installed = true;
            dc_running |= s.running;
        }
        if s.running {
            conflicts.push(conflict_kind(cat));
        }
    }
    let mut dc_process = false;
    for p in &f.processes {
        if let Some(cat) = crate::diagnostics::classify_process_or_service(&p.name, &p.exe_path) {
            dc_process |= cat == crate::diagnostics::ConflictCategory::DualConnectorService;
            conflicts.push(conflict_kind(cat));
        }
    }
    let mut foreign_locker: Option<(LockerCategory, Option<String>)> = None;
    for owner in &f.foreign_port_owners {
        let exe = owner.exe_path.clone().unwrap_or_default();
        let cat = crate::diagnostics::classify_process_or_service(&owner.name, &exe);
        conflicts.push(cat.map_or(ConflictKind::ForeignHttpServer, conflict_kind));
        let holds_com = f.com.as_ref().is_some_and(|c| {
            owner
                .serial_devices
                .iter()
                .any(|d| d.eq_ignore_ascii_case(&c.port))
        });
        if holds_com && foreign_locker.is_none() {
            let locker = match cat.map(conflict_kind) {
                Some(ConflictKind::AtolWebServer) => LockerCategory::AtolWebServer,
                Some(ConflictKind::DualconnectorService) => LockerCategory::Dualconnector,
                Some(ConflictKind::Watchdog) => LockerCategory::Watchdog,
                Some(ConflictKind::DuplicateOpenkkm) => LockerCategory::DuplicateOpenkkm,
                Some(ConflictKind::ForeignHttpServer) | None => LockerCategory::ForeignHttpServer,
            };
            foreign_locker = Some((locker, vendor_process_name(&owner.name, &exe)));
        }
    }
    conflicts.sort();
    conflicts.dedup();

    let dc_service = is_dc.then_some(DcServiceDiag {
        state: if !dc_installed {
            ServiceState::NotInstalled
        } else if dc_running {
            ServiceState::Running
        } else {
            ServiceState::Stopped
        },
        process_running: dc_process || dc_running,
        http_port: f.dc_port,
        http_answers: f.dc_listening,
    });

    let com_port = f.com.as_ref().map(|c| {
        let (lock, locker, locker_process) = if c.held_by_self {
            (PortLock::Locked, LockerCategory::OpenkkmSelf, None)
        } else {
            match c.locked {
                None => (PortLock::NotChecked, LockerCategory::Unknown, None),
                Some(false) => (PortLock::Free, LockerCategory::None, None),
                Some(true) => match &foreign_locker {
                    Some((cat, name)) => (PortLock::Locked, *cat, name.clone()),
                    None => (PortLock::Locked, LockerCategory::Unknown, None),
                },
            }
        };
        ComPortDiag {
            port: sanitize_port_name(&c.port),
            lock,
            locker,
            locker_process,
        }
    });

    let failing_checks = f
        .checks
        .iter()
        .filter_map(|(id, sev)| {
            let severity = match sev.as_str() {
                "error" => Severity::Error,
                "warn" => Severity::Warn,
                _ => return None,
            };
            Some(CheckDiag {
                id: sanitize_check_id(id),
                severity,
            })
        })
        .take(MAX_CHECKS)
        .collect();

    let bridge_stage = f
        .bridge
        .as_ref()
        .filter(|_| is_dc_dll)
        .and_then(|t| sanitize_stage(&t.stage));
    let mut snap = DiagSnapshot {
        schema: DIAG_SCHEMA_VERSION,
        trigger: f.trigger,
        device_kind: sanitize_device_kind(&f.device_kind),
        transport: f.transport,
        failure: f.failure,
        consecutive_failures: f.consecutive_failures.min(9_999),
        driver_stage: text_stage.or(bridge_stage),
        exchange_code: text_code,
        dc_dll,
        dc_service,
        com_port,
        conflicts,
        failing_checks,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        os_version: sanitize_os_version(f.os_version.as_deref(), f.kernel_version.as_deref()),
        arch: std::env::consts::ARCH.to_string(),
    };
    enforce_size_cap(&mut snap);
    snap
}

/// Размер снимка в JSON.
pub fn serialized_len(snap: &DiagSnapshot) -> usize {
    serde_json::to_vec(snap).map_or(usize::MAX, |v| v.len())
}

/// Ограничение [`MAX_SNAPSHOT_BYTES`]: сначала отбрасываются необязательные части.
pub fn enforce_size_cap(snap: &mut DiagSnapshot) {
    while serialized_len(snap) > MAX_SNAPSHOT_BYTES && !snap.failing_checks.is_empty() {
        snap.failing_checks.pop();
    }
    if serialized_len(snap) > MAX_SNAPSHOT_BYTES {
        snap.conflicts.clear();
    }
    if serialized_len(snap) > MAX_SNAPSHOT_BYTES {
        if let Some(dll) = &mut snap.dc_dll {
            dll.bridge = None;
        }
    }
    if serialized_len(snap) > MAX_SNAPSHOT_BYTES {
        snap.dc_dll = None;
        snap.com_port = None;
        snap.dc_service = None;
    }
}

/// Сигнатура ошибки для ограничения частоты: вид устройства, вид ошибки и шаблон текста.
pub fn error_signature(device_kind: &str, failure: FailureCategory, error_text: &str) -> String {
    let template: String = sanitize_error_message(error_text)
        .chars()
        .take(96)
        .collect();
    format!(
        "{}|{}|{template}",
        sanitize_device_kind(device_kind),
        failure.as_str()
    )
}

// ---------------------------------------------------------------------------------------
// Правила срабатывания и ограничение частоты.
// ---------------------------------------------------------------------------------------

/// Исход команды или инициализации устройства.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observation {
    Success,
    InitError,
    Failure(FailureCategory),
    Indeterminate,
}

#[derive(Debug, Clone, Copy)]
struct DeviceFailures {
    count: u32,
    last_at: DateTime<Utc>,
}

/// Решение собрать снимок.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fire {
    pub trigger: DiagTrigger,
    pub failure: FailureCategory,
    pub consecutive_failures: u32,
}

/// Правила срабатывания снимка и ограничение частоты; время передаётся явно (в тестах —
/// поддельные часы).
#[derive(Debug, Default)]
pub struct DiagRateLimiter {
    devices: HashMap<u32, DeviceFailures>,
    /// (устройство, сигнатура) → время последнего снимка.
    sent: HashMap<(u32, String), DateTime<Utc>>,
    /// Времена снимков за последние сутки.
    daily: VecDeque<DateTime<Utc>>,
}

impl DiagRateLimiter {
    pub fn observe(
        &mut self,
        num_device: u32,
        obs: Observation,
        signature: &str,
        now: DateTime<Utc>,
    ) -> Option<Fire> {
        let window = ChronoDuration::minutes(FAILURE_WINDOW_MINUTES);
        let fire = match obs {
            Observation::Success | Observation::Failure(FailureCategory::Other) => {
                self.devices.remove(&num_device);
                return None;
            }
            Observation::Failure(cat) if cat.is_link_failure() => {
                let entry = self.devices.entry(num_device).or_insert(DeviceFailures {
                    count: 0,
                    last_at: now,
                });
                if now - entry.last_at > window {
                    entry.count = 0;
                }
                entry.count = entry.count.saturating_add(1);
                entry.last_at = now;
                if entry.count < 2 {
                    return None;
                }
                Fire {
                    trigger: DiagTrigger::RepeatedFailures,
                    failure: cat,
                    consecutive_failures: entry.count,
                }
            }
            Observation::Failure(cat) => Fire {
                trigger: DiagTrigger::RepeatedFailures,
                failure: cat,
                consecutive_failures: 1,
            },
            Observation::InitError => Fire {
                trigger: DiagTrigger::InitError,
                failure: FailureCategory::Init,
                consecutive_failures: self
                    .devices
                    .get(&num_device)
                    .map_or(1, |d| d.count.saturating_add(1)),
            },
            Observation::Indeterminate => Fire {
                trigger: DiagTrigger::Indeterminate,
                failure: FailureCategory::Indeterminate,
                consecutive_failures: self
                    .devices
                    .get(&num_device)
                    .map_or(1, |d| d.count.saturating_add(1)),
            },
        };
        self.admit(num_device, signature, now).then_some(fire)
    }

    /// Ограничения частоты: одна сигнатура устройства — раз в 6 часов, всего — 5 в сутки.
    fn admit(&mut self, num_device: u32, signature: &str, now: DateTime<Utc>) -> bool {
        let interval = ChronoDuration::hours(SIGNATURE_INTERVAL_HOURS);
        let day = ChronoDuration::hours(24);
        self.sent.retain(|_, at| now - *at < interval);
        while self.daily.front().is_some_and(|at| now - *at >= day) {
            self.daily.pop_front();
        }
        let key = (num_device, signature.to_string());
        if self.sent.contains_key(&key) || self.daily.len() >= MAX_SNAPSHOTS_PER_DAY {
            return false;
        }
        self.sent.insert(key, now);
        self.daily.push_back(now);
        true
    }
}

/// Вид исхода по ответу устройства.
pub fn observation_for(resp: &openkkm_core::api::CommandResponse) -> Option<Observation> {
    use openkkm_core::api::ExecuteStatus;
    if resp.indeterminate {
        return Some(Observation::Indeterminate);
    }
    match resp.status {
        ExecuteStatus::Ok | ExecuteStatus::AlreadyDone => Some(Observation::Success),
        ExecuteStatus::Run => None,
        _ => Some(Observation::Failure(FailureCategory::from_error_text(
            &resp.error,
        ))),
    }
}

/// Выбор COM-порта устройства: настроенный порт, а для DualConnector — порт терминала
/// INPAS, найденный по USB.
pub fn device_com_port(transport: &TransportConfig) -> Option<String> {
    match transport {
        TransportConfig::Serial { port, .. } => {
            Some(openkkm_transport::serial::canonical_port_name(port))
        }
        TransportConfig::Http { .. } | TransportConfig::DualConnectorDll { .. } => {
            openkkm_discovery::usb::enumerate_serial_candidates()
                .into_iter()
                .find(|c| c.hint == openkkm_discovery::usb::UsbVendorHint::InpasTerminal)
                .map(|c| openkkm_transport::serial::canonical_port_name(&c.port_name))
        }
        _ => None,
    }
}

/// Путь к DLL для снимка: из настроек устройства или найденная установка.
pub fn device_dll_path(transport: &TransportConfig) -> Option<String> {
    let configured = match transport {
        TransportConfig::DualConnectorDll { dll_path, .. } => dll_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string),
        _ => None,
    };
    configured.filter(|p| Path::new(p).is_file()).or_else(|| {
        openkkm_driver_inpas::dualconnector_dll::find_installed_dualconnector_dll()
            .map(|p| p.display().to_string())
    })
}

// ---------------------------------------------------------------------------------------
// Сбор сведений на кассе (в фоне, с ограничением времени).
// ---------------------------------------------------------------------------------------

/// Собирает сырые сведения для снимка устройства `num_device`. Ничего не открывает:
/// ни один COM-порт не проверяется (его в этот момент может захватывать драйвер устройства,
/// например при переподключении ККТ). Занятость порта берётся только из текста последней
/// ошибки устройства; активная проверка портов — только в ручной диагностике.
pub(crate) async fn collect_facts(
    manager: &crate::manager::DeviceManager,
    num_device: u32,
    fire: Fire,
    device_kind: String,
    error_text: String,
) -> Option<DiagFacts> {
    let cfg = manager.config_snapshot().await;
    let dev = cfg.devices.iter().find(|d| d.num_device == num_device)?;
    let transport = dev.transport.clone();
    let scan = crate::diagnostics::scan_host(manager, crate::diagnostics::ComProbing::Off).await;
    let report = crate::diagnostics::report_from_scan(manager, &scan).await;
    let busy_online = manager.busy_online_endpoints();
    let last_error = manager
        .snapshots()
        .into_iter()
        .find(|s| s.num_device == num_device)
        .and_then(|s| s.last_error);
    let checks: Vec<(String, String)> = report
        .checks
        .into_iter()
        .map(|c| (c.id, c.severity))
        .collect();
    tokio::task::spawn_blocking(move || {
        let kind = TransportKind::from(&transport);
        let dll_path = (kind == TransportKind::DcDll)
            .then(|| device_dll_path(&transport))
            .flatten();
        let dll_pe = dll_path
            .as_deref()
            .and_then(|p| crate::pe_info::read_pe_info(Path::new(p)));
        let com = device_com_port(&transport).map(|port| {
            let held_by_self = busy_online.contains(&format!("serial://{port}"));
            let busy_by_error = [Some(error_text.as_str()), last_error.as_deref()]
                .into_iter()
                .flatten()
                .any(is_port_busy_error);
            RawComPort {
                port,
                locked: busy_by_error.then_some(true),
                held_by_self,
            }
        });
        let foreign_port_owners = scan
            .port_owners
            .iter()
            .flat_map(|(_, l)| l.owners.iter())
            .filter(|o| {
                crate::port_conflict::decide(o) != crate::port_conflict::Resolution::OpenKkm
            })
            .cloned()
            .collect();
        DiagFacts {
            trigger: fire.trigger,
            failure: fire.failure,
            consecutive_failures: fire.consecutive_failures,
            device_kind,
            transport: kind,
            error_text,
            dll_path,
            dll_pe,
            bridge: (kind == TransportKind::DcDll)
                .then(openkkm_driver_inpas::dualconnector_dll::last_bridge_trace)
                .flatten(),
            services: scan
                .services
                .iter()
                .map(|s| RawService {
                    name: s.name.clone(),
                    display_name: s.display_name.clone(),
                    running: s.running,
                })
                .collect(),
            processes: scan
                .procs
                .iter()
                .map(|p| RawProcess {
                    name: p.name.clone(),
                    exe_path: p.exe_path.clone(),
                })
                .collect(),
            dc_port: scan.dc_port,
            dc_listening: scan.dc_listening,
            com,
            foreign_port_owners,
            checks,
            paths: PathEnv::current(),
            os_version: sysinfo::System::os_version(),
            kernel_version: sysinfo::System::kernel_version(),
        }
    })
    .await
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_driver_inpas::dualconnector_dll::BridgeTrace;

    fn t0() -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap_or_default()
    }

    fn mins(m: i64) -> ChronoDuration {
        ChronoDuration::minutes(m)
    }

    const SIG: &str = "InpasSmartSale|protocol|INPAS: обмен, код 13";

    #[test]
    fn single_link_failure_does_not_fire_two_within_window_do() {
        let mut rl = DiagRateLimiter::default();
        let p = Observation::Failure(FailureCategory::Protocol);
        assert_eq!(rl.observe(2, p, SIG, t0()), None);
        let fire = rl.observe(2, p, SIG, t0() + mins(10));
        assert_eq!(
            fire,
            Some(Fire {
                trigger: DiagTrigger::RepeatedFailures,
                failure: FailureCategory::Protocol,
                consecutive_failures: 2
            })
        );
    }

    #[test]
    fn failures_far_apart_or_interrupted_by_success_do_not_fire() {
        let mut rl = DiagRateLimiter::default();
        let t = Observation::Failure(FailureCategory::Transport);
        assert_eq!(rl.observe(1, t, SIG, t0()), None);
        assert_eq!(rl.observe(1, t, SIG, t0() + mins(31)), None);
        assert_eq!(
            rl.observe(1, Observation::Success, "", t0() + mins(32)),
            None
        );
        assert_eq!(rl.observe(1, t, SIG, t0() + mins(33)), None);
        // Бизнес-ошибка (отказ банка, нет бумаги) — связь есть, счётчик сброшен.
        let other = Observation::Failure(FailureCategory::Other);
        assert_eq!(rl.observe(1, other, SIG, t0() + mins(34)), None);
        assert_eq!(rl.observe(1, t, SIG, t0() + mins(35)), None);
        // Ошибки разных устройств не складываются.
        assert_eq!(rl.observe(2, t, SIG, t0() + mins(36)), None);
    }

    #[test]
    fn init_error_and_indeterminate_fire_immediately() {
        let mut rl = DiagRateLimiter::default();
        let fire = rl.observe(3, Observation::InitError, "a", t0());
        assert_eq!(fire.map(|f| f.trigger), Some(DiagTrigger::InitError));
        let fire = rl.observe(4, Observation::Indeterminate, "b", t0());
        assert_eq!(fire.map(|f| f.trigger), Some(DiagTrigger::Indeterminate));
    }

    #[test]
    fn same_signature_limited_to_once_per_six_hours() {
        let mut rl = DiagRateLimiter::default();
        assert!(rl.observe(2, Observation::InitError, SIG, t0()).is_some());
        assert!(rl
            .observe(2, Observation::InitError, SIG, t0() + mins(5 * 60 + 59))
            .is_none());
        // Другая сигнатура того же устройства — отдельный снимок.
        assert!(rl
            .observe(2, Observation::InitError, "other", t0() + mins(10))
            .is_some());
        assert!(rl
            .observe(2, Observation::InitError, SIG, t0() + mins(6 * 60))
            .is_some());
    }

    #[test]
    fn at_most_five_snapshots_per_day() {
        let mut rl = DiagRateLimiter::default();
        let mut fired = 0;
        for i in 0..20 {
            if rl
                .observe(
                    i,
                    Observation::InitError,
                    &format!("s{i}"),
                    t0() + mins(i64::from(i)),
                )
                .is_some()
            {
                fired += 1;
            }
        }
        assert_eq!(fired, MAX_SNAPSHOTS_PER_DAY);
        // Через сутки после первого снимка лимит освобождается.
        assert!(rl
            .observe(100, Observation::InitError, "late", t0() + mins(24 * 60))
            .is_some());
        assert!(rl
            .observe(101, Observation::InitError, "late2", t0() + mins(24 * 60))
            .is_none());
    }

    #[test]
    fn observation_from_response() {
        use openkkm_core::api::{CommandResponse, ExecuteStatus};
        let ok = CommandResponse::ok("List", "1", 1);
        assert_eq!(observation_for(&ok), Some(Observation::Success));
        let err = CommandResponse::error(
            "Settlement",
            "1",
            2,
            ExecuteStatus::Error,
            "Ошибка протокола (INPAS-DC-DLL): INPAS: обмен, код 13",
        );
        assert_eq!(
            observation_for(&err),
            Some(Observation::Failure(FailureCategory::Protocol))
        );
        let mut unk = CommandResponse::error("PayByPaymentCard", "1", 2, ExecuteStatus::Error, "x");
        unk.mark_indeterminate("y");
        assert_eq!(observation_for(&unk), Some(Observation::Indeterminate));
    }

    #[test]
    fn parses_stage_and_code_from_driver_text() {
        assert_eq!(
            stage_and_code_from_text("Ошибка протокола (INPAS-DC-DLL): INPAS: обмен, код 13"),
            (Some("exchange".into()), Some(13))
        );
        assert_eq!(
            stage_and_code_from_text(
                "INPAS: результат операции 1 неизвестен (stage=exchange, ex=-5, st=-, host=-, cr=-)."
            ),
            (Some("exchange".into()), Some(-5))
        );
        // Расшифровка кода и порядок действий кассира не мешают разбору.
        let steps = openkkm_core::acquiring_actions::dualconnector_actions("13").unwrap_or("");
        assert!(!steps.is_empty());
        assert_eq!(
            stage_and_code_from_text(&format!(
                "Ошибка протокола (INPAS-DC-DLL): INPAS: обмен, код 13 — нет связи DualConnector \
                 с терминалом (ERROR_CONNECT). Что сделать: {steps}"
            )),
            (Some("exchange".into()), Some(13))
        );
        assert_eq!(
            stage_and_code_from_text(&format!(
                "Исход операции неизвестен, проверьте состояние устройства: INPAS: результат \
                 операции 1 неизвестен. Не повторяйте операцию до сверки с терминалом \
                 (stage=exchange, ex=13, st=-, host=-, cr=-). Причина: нет связи DualConnector \
                 с терминалом (ERROR_CONNECT). Что сделать: {steps}"
            )),
            (Some("exchange".into()), Some(13))
        );
        assert_eq!(
            stage_and_code_from_text("Сбой моста INPAS (stage=worker_timeout)"),
            (Some("worker_timeout".into()), None)
        );
        assert_eq!(
            stage_and_code_from_text("stage=C:\\Users\\Иван код 123456789"),
            (None, None)
        );
    }

    #[test]
    fn sanitizers_keep_only_allowlisted_shapes() {
        assert_eq!(
            bounded_version(&[5, 1, 26100, 2161], MAX_VERSION_PART),
            Some(vec![5, 1, 26100, 2161])
        );
        assert_eq!(bounded_version(&[1, 2, 3, 4, 5], MAX_VERSION_PART), None);
        assert_eq!(bounded_version(&[], MAX_VERSION_PART), None);
        assert_eq!(bounded_version(&[1, 70_000], MAX_VERSION_PART), None);
        assert_eq!(dotted_numbers("6.8.0"), Some(vec![6, 8, 0]));
        assert_eq!(dotted_numbers("6.8 Иван"), None);
        assert_eq!(sanitize_port_name("COM6"), "COM6");
        assert_eq!(sanitize_port_name(r"\\.\COM12"), "COM12");
        assert_eq!(sanitize_port_name("/dev/ttyUSB0"), "tty");
        assert_eq!(sanitize_port_name("COM-Иванов"), "other");
        assert_eq!(
            sanitize_check_id("svc-atol-web-SomeService"),
            "svc-atol-web"
        );
        assert_eq!(sanitize_check_id("proc-4242"), "proc");
        assert_eq!(sanitize_check_id("busy-com-COM6"), "busy-com");
        assert_eq!(sanitize_check_id("port-owner-5893-777"), "port-owner");
        assert_eq!(sanitize_check_id("all-clear"), "all-clear");
        assert_eq!(sanitize_check_id("process-x"), "other");
        assert_eq!(sanitize_check_id("Иван"), "other");
        assert_eq!(sanitize_stage("exchange"), Some("exchange".into()));
        assert_eq!(sanitize_stage("evil"), None);
        assert_eq!(
            sanitize_os_version(Some("11 (26100)"), Some("26100")),
            Some(vec![11, 26100])
        );
        assert_eq!(sanitize_os_version(None, None), None);
    }

    fn win_env() -> PathEnv {
        PathEnv {
            program_files: Some(r"C:\Program Files".into()),
            program_files_x86: Some(r"C:\Program Files (x86)".into()),
            windir: Some(r"C:\Windows".into()),
            app_dir: Some(r"C:\Users\Иван Петров\OpenKKM".into()),
        }
    }

    #[test]
    fn dll_location_classes() {
        let env = win_env();
        for (path, class) in [
            (
                r"C:\Program Files (x86)\INPAS\DualConnector\DualConnector.dll",
                DllLocation::ProgramFilesX86,
            ),
            (
                r"C:\Program Files\INPAS\DualConnector\DualConnector.dll",
                DllLocation::ProgramFiles,
            ),
            (
                r"C:\Windows\SysWOW64\DualConnector.dll",
                DllLocation::Windows,
            ),
            (
                r"C:\Users\Иван Петров\OpenKKM\DualConnector.dll",
                DllLocation::AppDir,
            ),
            (r"D:\Касса Иванова\DualConnector.dll", DllLocation::Other),
        ] {
            assert_eq!(classify_dll_location(path, &env), class, "{path}");
        }
    }

    /// Состояние компьютера с персональными данными и названиями сторонних программ.
    fn hostile_facts() -> DiagFacts {
        DiagFacts {
            trigger: DiagTrigger::RepeatedFailures,
            failure: FailureCategory::Protocol,
            consecutive_failures: 3,
            device_kind: "InpasSmartSale".into(),
            transport: TransportKind::DcDll,
            error_text: "Ошибка протокола (INPAS-DC-DLL): INPAS: обмен, код 13; терминал \
                         SN 0821234567 ИНН 7707083893 RRN 412345678901 карта 4276380012345678 \
                         хост 10.20.30.40 файл C:\\Users\\Иван Петров\\check.json"
                .into(),
            dll_path: Some(r"C:\Users\Иван Петров\Downloads\DualConnector.dll".into()),
            dll_pe: Some(PeInfo {
                bitness: PeBitness::X86,
                dotnet: true,
                file_version: Some([1, 4, 2, 10]),
            }),
            bridge: Some(BridgeTrace {
                stage: "exchange".into(),
                code: 13,
                bad_image_format: false,
                powershell_x86: Some(true),
                bitness_retry: false,
                ps_version: Some(vec![5, 1, 26100, 99_999]),
                clr_version: Some(vec![4, 0, 30319, 42000]),
                ptr_size: Some(4),
            }),
            services: vec![
                RawService {
                    name: "DCService".into(),
                    display_name: "INPAS DualConnector Service".into(),
                    running: true,
                },
                RawService {
                    name: "AcmeKassaServer".into(),
                    display_name: "Acme Kassa Server Pro 10.0.0.1 (Иванов)".into(),
                    running: true,
                },
                RawService {
                    name: "SoftwareWatchDog".into(),
                    display_name: "Acme Kassa WatchDog fiscal".into(),
                    running: true,
                },
            ],
            processes: vec![
                RawProcess {
                    name: "DCService.exe".into(),
                    exe_path: r"C:\Program Files (x86)\INPAS\DualConnector\DCService.exe".into(),
                },
                RawProcess {
                    name: "AcmeKassa.exe".into(),
                    exe_path: r"C:\Users\Иван Петров\AcmeKassa\AcmeKassa.exe".into(),
                },
            ],
            dc_port: 9015,
            dc_listening: false,
            com: Some(RawComPort {
                port: "COM6".into(),
                locked: Some(true),
                held_by_self: false,
            }),
            foreign_port_owners: vec![PortOwner {
                pid: 4242,
                name: "AcmeKassaServer.exe".into(),
                exe_path: Some(r"C:\Users\Иван Петров\AcmeKassa\AcmeKassaServer.exe".into()),
                services: Vec::new(),
                systemd_unit: None,
                serial_devices: vec!["COM6".into()],
                started_unix_ms: None,
                command_line: Some("--inn 7707083893 --host 10.20.30.40".into()),
            }],
            checks: vec![
                ("svc-dc-DCService".into(), "warn".into()),
                ("svc-watchdog-SoftwareWatchDog".into(), "error".into()),
                ("proc-4242".into(), "error".into()),
                ("busy-com-COM6".into(), "error".into()),
                ("port-owner-5893-4242".into(), "error".into()),
                ("disabled-programs".into(), "ok".into()),
                ("custom-Иванов-0821234567".into(), "error".into()),
            ],
            paths: win_env(),
            os_version: Some("11 (26100) Иван".into()),
            kernel_version: Some("26100".into()),
        }
    }

    #[test]
    fn snapshot_never_leaks_personal_data_or_foreign_names() -> Result<(), serde_json::Error> {
        let snap = build_snapshot(&hostile_facts());
        let json = serde_json::to_string(&snap)?;
        for leak in [
            "Иван",
            "Петров",
            "Users",
            "Downloads",
            "\\",
            "0821234567",
            "7707083893",
            "412345678901",
            "4276380012345678",
            "10.20.30.40",
            "Acme",
            "Kassa",
            "4242",
            "5893",
            "check.json",
            "SoftwareWatchDog",
        ] {
            assert!(!json.contains(leak), "утечка {leak}: {json}");
        }
        assert!(json.len() <= MAX_SNAPSHOT_BYTES);
        // Полезное для разбора сохранилось.
        assert_eq!(snap.driver_stage.as_deref(), Some("exchange"));
        assert_eq!(snap.exchange_code, Some(13));
        let dll = snap.dc_dll.as_ref();
        assert_eq!(dll.and_then(|d| d.location), Some(DllLocation::Other));
        assert_eq!(dll.and_then(|d| d.pe), Some(PeBitness::X86));
        // Версия файла вида адреса IPv4 передаётся: это числа, а не текст.
        assert_eq!(
            dll.and_then(|d| d.file_version.clone()),
            Some(vec![1, 4, 2, 10])
        );
        let bridge = dll.and_then(|d| d.bridge.clone());
        assert_eq!(bridge.as_ref().map(|b| b.powershell), Some(Bitness::X86));
        assert_eq!(bridge.as_ref().and_then(|b| b.ps_version.clone()), None);
        assert_eq!(
            bridge.and_then(|b| b.clr_version),
            Some(vec![4, 0, 30319, 42000])
        );
        assert_eq!(
            snap.dc_service.map(|s| (s.state, s.http_answers)),
            Some((ServiceState::Running, false))
        );
        let com = snap.com_port.clone();
        assert_eq!(com.as_ref().map(|c| c.port.as_str()), Some("COM6"));
        assert_eq!(com.as_ref().map(|c| c.lock), Some(PortLock::Locked));
        assert_eq!(
            com.as_ref().map(|c| c.locker),
            Some(LockerCategory::ForeignHttpServer)
        );
        assert_eq!(com.and_then(|c| c.locker_process), None);
        assert!(snap.conflicts.contains(&ConflictKind::ForeignHttpServer));
        assert!(snap.conflicts.contains(&ConflictKind::DualconnectorService));
        assert!(snap.conflicts.contains(&ConflictKind::Watchdog));
        let ids: Vec<&str> = snap.failing_checks.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "svc-dc",
                "svc-watchdog",
                "proc",
                "busy-com",
                "port-owner",
                "other"
            ]
        );
        assert_eq!(snap.os_version, Some(vec![11, 26100]));
        Ok(())
    }

    #[test]
    fn vendor_locker_process_name_is_kept() -> Result<(), serde_json::Error> {
        let mut f = hostile_facts();
        f.foreign_port_owners = vec![PortOwner {
            pid: 1,
            name: "DCService.exe".into(),
            exe_path: Some(r"C:\Program Files (x86)\INPAS\DualConnector\DCService.exe".into()),
            serial_devices: vec!["COM6".into()],
            ..PortOwner::default()
        }];
        let snap = build_snapshot(&f);
        let com = snap.com_port.clone();
        assert_eq!(
            com.as_ref().map(|c| c.locker),
            Some(LockerCategory::Dualconnector)
        );
        assert_eq!(
            com.and_then(|c| c.locker_process),
            Some("DCService.exe".into())
        );
        let json = serde_json::to_string(&snap)?;
        assert!(!json.contains("Program Files"));
        Ok(())
    }

    #[test]
    fn snapshot_is_size_capped() {
        let mut snap = build_snapshot(&hostile_facts());
        for _ in 0..500 {
            snap.failing_checks.push(CheckDiag {
                id: "port-owner".into(),
                severity: Severity::Error,
            });
        }
        assert!(serialized_len(&snap) > MAX_SNAPSHOT_BYTES);
        enforce_size_cap(&mut snap);
        assert!(serialized_len(&snap) <= MAX_SNAPSHOT_BYTES);
        assert!(snap.dc_dll.is_some(), "обязательные части сохранены");
        // Сборка ограничивает число проверок.
        let mut f = hostile_facts();
        f.checks = (0..100)
            .map(|i| (format!("proc-{i}"), "error".to_string()))
            .collect();
        assert_eq!(build_snapshot(&f).failing_checks.len(), MAX_CHECKS);
    }

    #[test]
    fn serial_device_snapshot_has_no_dc_parts() {
        let mut f = hostile_facts();
        f.transport = TransportKind::Serial;
        f.device_kind = "Atol5".into();
        f.dll_path = None;
        f.dll_pe = None;
        f.error_text = "Ошибка транспорта (COM3): нет ответа".into();
        f.com = Some(RawComPort {
            port: "COM3".into(),
            locked: None,
            held_by_self: true,
        });
        let snap = build_snapshot(&f);
        assert!(snap.dc_dll.is_none() && snap.dc_service.is_none());
        assert_eq!(
            snap.com_port.map(|c| (c.lock, c.locker)),
            Some((PortLock::Locked, LockerCategory::OpenkkmSelf))
        );
    }

    #[test]
    fn signature_has_no_personal_data() {
        let sig = error_signature(
            "InpasSmartSale",
            FailureCategory::Protocol,
            "INPAS: обмен, код 13, карта 4276380012345678",
        );
        assert!(sig.starts_with("InpasSmartSale|protocol|"));
        assert!(!sig.contains("4276380012345678"));
    }

    static PROBES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn counting_probe(_port: &str) -> Option<String> {
        PROBES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some("Отказано в доступе".into())
    }

    /// Ревью: автоматический снимок открывал COM-порты устройств и мог перехватить порт ККТ
    /// во время её переподключения. Теперь порты открывает только ручная диагностика.
    #[tokio::test]
    async fn automatic_snapshot_never_opens_com_ports() -> Result<(), Box<dyn std::error::Error>> {
        use openkkm_core::config::{AppConfig, DeviceKind};
        use std::sync::atomic::Ordering;
        let mut cfg = AppConfig::default();
        cfg.server.allow_emulator = true;
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        let mut dev = cfg.devices.first().cloned().ok_or("нет тестового слота")?;
        dev.num_device = 7;
        dev.id_device = "test-com250".into();
        dev.kind = DeviceKind::ShtrihM;
        dev.transport = TransportConfig::Serial {
            port: "COM250".into(),
            baud_rate: 115_200,
            timeout_ms: 100,
        };
        cfg.devices.push(dev);
        let mgr = crate::manager::DeviceManager::new(cfg, None)?;
        mgr.set_com_probe(counting_probe);
        // Ручная диагностика проверяет порт (через подменённую функцию).
        let _ = crate::diagnostics::run_diagnostics(&mgr).await;
        assert!(
            PROBES.load(Ordering::SeqCst) > 0,
            "ручная диагностика не проверила порт"
        );
        PROBES.store(0, Ordering::SeqCst);
        let fire = Fire {
            trigger: DiagTrigger::InitError,
            failure: FailureCategory::Init,
            consecutive_failures: 1,
        };
        let facts = collect_facts(
            &mgr,
            7,
            fire,
            "ShtrihM".into(),
            "Ошибка транспорта (COM250): Отказано в доступе".into(),
        )
        .await
        .ok_or("снимок не собран")?;
        assert_eq!(PROBES.load(Ordering::SeqCst), 0, "снимок открыл COM-порт");
        // Занятость порта — только из текста ошибки.
        assert_eq!(facts.com.as_ref().and_then(|c| c.locked), Some(true));
        let snap = build_snapshot(&facts);
        assert_eq!(snap.com_port.map(|c| c.lock), Some(PortLock::Locked));
        Ok(())
    }

    #[test]
    fn port_busy_is_read_from_error_text_only() {
        assert!(is_port_busy_error(
            "Ошибка транспорта (COM6): Отказано в доступе"
        ));
        assert!(is_port_busy_error("ATOL DTO10 код 3: Порт занят"));
        assert!(!is_port_busy_error("Терминал занят, повторите позже"));
        assert!(!is_port_busy_error("INPAS: обмен, код 13"));
    }

    /// Ревью: строковые поля снимка — IP-адреса, номера карт, e-mail, пути и адреса URL
    /// не проходят ни в одно поле.
    #[test]
    fn every_string_input_is_rejected_when_hostile() -> Result<(), serde_json::Error> {
        let hostile = [
            "192.168.1.25",
            "4276 1234 5678 9012",
            "4276123456789012",
            "ivan@example.ru",
            "C:\\Users\\Иван\\x.dll",
            "/home/ivan/x",
            "https://gateway.example/dc?token=SecretKey",
            "DC 4276 1234.exe",
        ];
        for value in hostile {
            let mut f = hostile_facts();
            f.device_kind = value.into();
            f.error_text = format!("Ошибка протокола: stage={value} код {value}");
            f.dll_pe = Some(PeInfo {
                bitness: PeBitness::X86,
                dotnet: true,
                file_version: Some([2, 1, 0, 1234]),
            });
            f.bridge = Some(BridgeTrace {
                stage: value.into(),
                code: 1,
                bad_image_format: false,
                powershell_x86: Some(true),
                bitness_retry: false,
                ps_version: Some(vec![u32::MAX, 1]),
                clr_version: Some(vec![1, 2, 3, 4, 5]),
                ptr_size: Some(4),
            });
            f.com = Some(RawComPort {
                port: value.into(),
                locked: Some(true),
                held_by_self: false,
            });
            f.foreign_port_owners = vec![PortOwner {
                name: value.into(),
                exe_path: Some(value.into()),
                serial_devices: vec![value.into()],
                ..PortOwner::default()
            }];
            f.checks = vec![(value.into(), "error".into())];
            f.os_version = Some(value.into());
            f.kernel_version = Some(value.into());
            let json = serde_json::to_string(&build_snapshot(&f))?;
            for leak in [
                "192.168",
                "4276",
                "ivan",
                "Иван",
                "Users",
                "home",
                "gateway",
                "SecretKey",
                "@",
            ] {
                assert!(!json.contains(leak), "{value}: утечка {leak}: {json}");
            }
        }
        Ok(())
    }
}
