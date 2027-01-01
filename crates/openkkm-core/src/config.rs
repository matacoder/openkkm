use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(default)]
    pub sbp: SbpConfig,
    pub server: ServerConfig,
    pub discovery: DiscoveryConfig,
    pub telemetry: TelemetryConfig,
    pub updater: UpdateConfig,
    pub permit_regim: PermitRegimConfig,
    /// Мониторинг парка касс сети (FLT-01). Выключен по умолчанию.
    pub fleet: FleetConfig,
    pub devices: Vec<DeviceConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            sbp: SbpConfig::default(),
            server: ServerConfig::default(),
            discovery: DiscoveryConfig::default(),
            telemetry: TelemetryConfig::default(),
            updater: UpdateConfig::default(),
            permit_regim: PermitRegimConfig::default(),
            fleet: FleetConfig::default(),
            devices: vec![
                DeviceConfig {
                    num_device: 1,
                    id_device: "00000000-0000-0000-0000-000000000001".to_string(),
                    name: "Эмулятор ККТ (ФФД 1.2)".to_string(),
                    kind: DeviceKind::KktEmulator,
                    enabled: true,
                    hardware_id: None,
                    auto_managed: true,
                    transport: TransportConfig::Virtual,
                    atol: None,
                    dreamkas: None,
                    shtrih: None,
                    inpas: None,
                    sberbank: None,
                    scale: None,
                    atol_online: None,
                },
                DeviceConfig {
                    num_device: 2,
                    id_device: "00000000-0000-0000-0000-000000000002".to_string(),
                    name: "Эмулятор Эквайринга (INPAS)".to_string(),
                    kind: DeviceKind::GateEmulator,
                    enabled: true,
                    hardware_id: None,
                    auto_managed: true,
                    transport: TransportConfig::Virtual,
                    atol: None,
                    dreamkas: None,
                    shtrih: None,
                    inpas: None,
                    sberbank: None,
                    scale: None,
                    atol_online: None,
                },
            ],
        }
    }
}

/// Техническая телеметрия (включена по умолчанию, отключается здесь,
/// в веб-интерфейсе или переменной окружения `OPENKKM_TELEMETRY=0`).
///
/// Расширенная диагностика и ручной снимок передают метку или имя компьютера,
/// данные устройств и журналы с маскировкой PAN.
/// В обычном режиме отправляются только поля из белого списка: случайный `instance_id`, версия OpenKKM,
/// ОС и архитектура, тип события (`startup`, `heartbeat`, `error`, `init_error`,
/// `discovery`), тип устройства (например, `Atol5`), имя команды из белого списка,
/// категория/код ошибки (латинский идентификатор), время выполнения и текст ошибки
/// после агрессивной очистки: удаляются числа из 6 и более цифр, коды маркировки,
/// идущие подряд слова с заглавной буквы (ФИО), e-mail, телефоны, ИНН, IP-адреса,
/// пути профилей пользователей и всё в кавычках. В обычном режиме состав чеков, суммы и номера карт
/// не отправляются. Сервер приёма видит IP-адрес отправителя.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetryConfig {
    /// Включена по умолчанию; отключение — `false`, веб-интерфейс или `OPENKKM_TELEMETRY=0`.
    pub enabled: bool,
    /// Адрес приёма телеметрии (например, `https://openkkm.ru/api/v1/events`).
    pub endpoint: String,
    /// Случайный UUID установки (не связан с оборудованием и пользователем).
    pub instance_id: Option<String>,
    /// Раз в 15 минут отправлять событие «на связи» (версия, ОС, архитектура).
    pub send_heartbeat: bool,
    /// Полные ответы и журналы только для собственных касс.
    #[serde(default)]
    pub verbose_diagnostics: bool,
    /// Подпись кассы в расширенной диагностике.
    #[serde(default)]
    pub diagnostic_label: String,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint: "https://openkkm.ru/api/v1/events".to_string(),
            instance_id: None,
            send_heartbeat: true,
            verbose_diagnostics: false,
            diagnostic_label: String::new(),
        }
    }
}

/// Мониторинг парка касс (FLT-01): периодический «пульс» точки на сервер парка,
/// который развернула и указала сама сеть. Выключен по умолчанию; при `enabled = false`
/// никаких сетевых обращений не выполняется.
///
/// Полностью отделён от обезличенной телеметрии `[telemetry]`: другой адрес, другой
/// получатель, собственный токен точки. Передаются только технические показатели
/// устройств (тип, прошивка, ФФД, срок ФН, очередь ОФД, последняя ошибка после
/// обезличивания, версия OpenKKM). Содержимое чеков, суммы, ИНН, ФИО, номер ФН не
/// передаются; заводской номер ККТ — только псевдонимом, если не включён
/// `send_serial_number`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetConfig {
    pub enabled: bool,
    /// Адрес сервера парка сети, например `https://fleet.example.ru`.
    pub server_url: String,
    /// Идентификатор точки, выданный сетью (латиница, цифры, `-`, `_`, `.`).
    pub point_id: String,
    /// Токен точки (секрет; в конфигурации сервера парка хранится только его SHA-256).
    pub token: String,
    /// Интервал «пульса», секунд (60–3600).
    pub interval_secs: u64,
    /// Передавать заводской номер ККТ открыто. По умолчанию — только псевдоним.
    pub send_serial_number: bool,
    /// Соблюдать окно автоустановки обновлений, опубликованное сервером парка.
    pub respect_update_window: bool,
    /// Разрешить `http://` (без шифрования) — только для испытаний в закрытой сети.
    pub allow_insecure_http: bool,
}

/// Интервал «пульса» парка по умолчанию, с.
pub const DEFAULT_FLEET_INTERVAL_SECS: u64 = 300;

impl Default for FleetConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            server_url: String::new(),
            point_id: String::new(),
            token: String::new(),
            interval_secs: DEFAULT_FLEET_INTERVAL_SECS,
            send_serial_number: false,
            respect_update_window: true,
            allow_insecure_http: false,
        }
    }
}

/// Automatic update check & installation configuration (GitHub Releases + SHA-256 verification).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Periodically check for newer OpenKKM releases.
    pub enabled: bool,
    /// Automatically download and stage updates in background (false = notify in Web UI only).
    pub auto_apply: bool,
    /// When `auto_apply` is enabled, only install & restart when no fiscal shift is currently open
    /// (prevents interrupting a cashier mid-receipt).
    pub auto_apply_only_when_shift_closed: bool,
    /// GitHub repository in `owner/repo` format.
    pub github_repo: String,
    /// Interval between update checks in hours.
    pub check_interval_hours: u64,
    /// Разрешить OpenKKM самостоятельно устанавливать обновления. `false` — только
    /// уведомлять. В режиме ЗПС Astra Linux (`DIGSIG_ELF_MODE=1`) и при установке в
    /// каталог без прав на запись установка отключается автоматически.
    pub self_install: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_apply: false,
            auto_apply_only_when_shift_closed: true,
            github_repo: "matacoder/openkkm".to_string(),
            check_interval_hours: 6,
            self_install: true,
        }
    }
}

/// Plug-and-Play automatic hardware discovery & hot-plug rebinding configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveryConfig {
    /// Automatically scan USB/COM ports and LAN for ATOL & INPAS hardware on startup and hot-plug.
    pub enabled: bool,
    /// Interval in seconds between lightweight USB port-change checks.
    pub scan_interval_secs: u64,
    /// Also probe LAN ARP neighbors (e.g., PAX Q25 / PAX S300 Ethernet terminals).
    pub scan_lan: bool,
    /// Replace default emulators on slots 1/2 when real ATOL/INPAS hardware is connected.
    pub replace_emulators_with_real: bool,
    /// Candidate TCP ports to probe for INPAS SmartSale terminals on LAN.
    pub inpas_tcp_ports: Vec<u16>,
    /// Candidate TCP ports to probe for network ATOL KKT on LAN.
    pub atol_tcp_ports: Vec<u16>,
    /// Candidate serial baud rates to try during probing.
    pub serial_baud_rates: Vec<u32>,
    /// Отправлять пробные кадры АТОЛ/INPAS в COM-порты без известного VID производителя
    /// (универсальные USB-COM адаптеры). По умолчанию выключено: чужое устройство на порту
    /// может отреагировать на пробный кадр.
    #[serde(default)]
    pub probe_unknown_serial: bool,
    /// Зондировать LAN-соседей без OUI известных производителей ККТ/терминалов.
    #[serde(default)]
    pub probe_unknown_lan: bool,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            scan_interval_secs: 3,
            scan_lan: true,
            replace_emulators_with_real: true,
            inpas_tcp_ports: vec![5555, 8888, 2000, 8000, 27015],
            atol_tcp_ports: vec![5555, 16732],
            serial_baud_rates: vec![115_200, 9_600, 57_600],
            probe_unknown_serial: false,
            probe_unknown_lan: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind_addr: String,
    pub port: u16,
    pub https_port: Option<u16>,
    pub tls_cert_path: Option<String>,
    pub tls_key_path: Option<String>,
    pub auth_user: String,
    pub auth_password: String,
    pub data_dir: String,
    pub default_timeout_secs: u64,
    /// Явное разрешение обработки команд эмуляторами.
    pub allow_emulator: bool,
    pub max_command_history: usize,
    /// Automatically register OpenKKM in current-user autostart (no admin rights required).
    pub auto_start: bool,
    /// Whether the interactive first-run setup wizard has been completed.
    pub onboarding_completed: bool,
    /// Automatically open the Settings / Setup UI window on interactive launch.
    pub open_ui_on_start: bool,
    /// Дополнительные разрешённые источники (Origin) браузерных запросов. При пустом списке
    /// к /Execute и /health могут обращаться любые сайты по HTTP и HTTPS.
    pub allowed_origins: Vec<String>,
    /// Окно (с), в котором повтор идентичной денежной команды БЕЗ IdCommand распознаётся
    /// как повтор после обрыва связи.
    #[serde(default = "default_auto_id_dedup_window_secs")]
    pub auto_id_dedup_window_secs: u64,
    /// Сколько ждать (мс) завершения выполняющихся команд перед OnOffUnut.
    #[serde(default = "default_lifecycle_lock_timeout_ms")]
    pub lifecycle_lock_timeout_ms: u64,
    /// Минимальное число последних завершённых команд, по которым гарантируется дедупликация
    /// IdCommand (даже если `max_command_history` меньше); незавершённые и требующие сверки
    /// команды хранятся сверх этого числа.
    #[serde(default = "default_min_dedup_retention")]
    pub min_dedup_retention: usize,
    /// Политика повтора ЗАВЕРШЁННОЙ денежной операции по карте без IdCommand в окне
    /// `auto_id_dedup_window_secs`. `false` (по умолчанию) — операция выполняется снова
    /// с предупреждением о возможном дубле (два одинаковых чека подряд — обычная продажа);
    /// `true` — возвращается сохранённый результат, повторная операция не выполняется.
    #[serde(default)]
    pub dedup_completed_without_id: bool,
}

/// Окно распознавания повтора денежной команды без IdCommand по умолчанию, с.
pub const DEFAULT_AUTO_ID_DEDUP_WINDOW_SECS: u64 = 120;
/// Ожидание завершения команд перед OnOffUnut по умолчанию, мс.
pub const DEFAULT_LIFECYCLE_LOCK_TIMEOUT_MS: u64 = 2_000;

fn default_auto_id_dedup_window_secs() -> u64 {
    DEFAULT_AUTO_ID_DEDUP_WINDOW_SECS
}

fn default_lifecycle_lock_timeout_ms() -> u64 {
    DEFAULT_LIFECYCLE_LOCK_TIMEOUT_MS
}

fn default_min_dedup_retention() -> usize {
    crate::idempotency::MIN_DEDUP_RETENTION
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1".to_string(),
            port: 5893,
            https_port: None,
            tls_cert_path: None,
            tls_key_path: None,
            auth_user: String::new(),
            auth_password: String::new(),
            data_dir: "data".to_string(),
            default_timeout_secs: 60,
            allow_emulator: false,
            max_command_history: 10_000,
            auto_start: true,
            onboarding_completed: false,
            open_ui_on_start: true,
            allowed_origins: Vec::new(),
            auto_id_dedup_window_secs: DEFAULT_AUTO_ID_DEDUP_WINDOW_SECS,
            lifecycle_lock_timeout_ms: DEFAULT_LIFECYCLE_LOCK_TIMEOUT_MS,
            min_dedup_retention: crate::idempotency::MIN_DEDUP_RETENTION,
            dedup_completed_without_id: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PermitRegimConfig {
    pub enabled: bool,
    pub sandbox: bool,
    pub api_key: Option<String>,
    /// ТС ПИоТ gateway URL (e.g., `https://localhost:51401`).
    pub local_module_url: Option<String>,
    /// Offline failover to CRPT Local Module (Локальный модуль ЧЗ, ПП РФ № 1944 / № 303 / № 515).
    pub lm_chz_enabled: bool,
    /// Local Module ЧЗ base URL (default `http://127.0.0.1:5995`).
    pub lm_chz_url: String,
    /// Local Module ЧЗ Basic Auth login (default `admin`).
    pub lm_chz_user: String,
    /// Local Module ЧЗ Basic Auth password (default `admin`).
    pub lm_chz_password: String,
    pub timeout_ms: u64,
}

impl Default for PermitRegimConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            sandbox: false,
            api_key: None,
            local_module_url: None,
            lm_chz_enabled: true,
            lm_chz_url: "http://127.0.0.1:5995".to_string(),
            lm_chz_user: "admin".to_string(),
            lm_chz_password: "admin".to_string(),
            timeout_ms: 1500,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceKind {
    Atol5,
    ShtrihM,
    DreamkasPirit,
    InpasSmartSale,
    SberbankPilot,
    Scale,
    BarcodeScanner,
    KktEmulator,
    GateEmulator,
    /// Облачная касса АТОЛ Онлайн (протокол v5, ФФД 1.2): чеки регистрируются по HTTPS
    /// на ККТ, арендованных в сервисе. Настройки — [`AtolOnlineSettings`].
    AtolOnline,
}

impl DeviceKind {
    pub fn kkm_type_device(&self) -> &'static str {
        match self {
            DeviceKind::Atol5
            | DeviceKind::DreamkasPirit
            | DeviceKind::ShtrihM
            | DeviceKind::KktEmulator => "Фискальный регистратор",
            DeviceKind::AtolOnline => "Облачная касса",
            DeviceKind::InpasSmartSale | DeviceKind::SberbankPilot | DeviceKind::GateEmulator => {
                "Эквайринговый терминал"
            }
            DeviceKind::Scale => "Электронные весы",
            DeviceKind::BarcodeScanner => "Сканер штрихкодов",
        }
    }

    pub fn kkm_id_type_device(&self) -> &'static str {
        match self {
            DeviceKind::Atol5 => "Atol5",
            DeviceKind::DreamkasPirit => "DreamkasPirit",
            DeviceKind::ShtrihM => "ShtrihM",
            DeviceKind::InpasSmartSale => "GateINPAS",
            DeviceKind::SberbankPilot => "GateSberbank",
            DeviceKind::Scale => "Scale",
            DeviceKind::BarcodeScanner => "BarCode",
            DeviceKind::KktEmulator => "KktEmulator",
            DeviceKind::GateEmulator => "GateEmulator",
            DeviceKind::AtolOnline => "AtolOnline",
        }
    }

    pub fn is_fiscal(&self) -> bool {
        matches!(
            self,
            DeviceKind::Atol5
                | DeviceKind::DreamkasPirit
                | DeviceKind::ShtrihM
                | DeviceKind::KktEmulator
                | DeviceKind::AtolOnline
        )
    }

    /// Облачная касса: смены, отчёты и денежный ящик ведёт сервис, а не рабочее место.
    pub fn is_cloud(&self) -> bool {
        matches!(self, DeviceKind::AtolOnline)
    }

    pub fn is_acquiring(&self) -> bool {
        matches!(
            self,
            DeviceKind::InpasSmartSale | DeviceKind::SberbankPilot | DeviceKind::GateEmulator
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceConfig {
    pub num_device: u32,
    pub id_device: String,
    pub name: String,
    pub kind: DeviceKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Stable hardware identity (KKT serial number, INPAS TerminalID, USB serial, or LAN MAC)
    /// used by Plug-and-Play auto-discovery to rebind COM port or DHCP IP changes automatically.
    #[serde(default)]
    pub hardware_id: Option<String>,
    /// True if this entry was created or is managed by Plug-and-Play auto-discovery.
    #[serde(default)]
    pub auto_managed: bool,
    /// Подключение к устройству. Для облачной кассы не используется (по умолчанию `virtual`).
    #[serde(default = "default_transport")]
    pub transport: TransportConfig,
    #[serde(default)]
    pub atol: Option<AtolDeviceSettings>,
    #[serde(default)]
    pub shtrih: Option<ShtrihDeviceSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dreamkas: Option<DreamkasConfig>,
    #[serde(default)]
    pub inpas: Option<InpasDeviceSettings>,
    #[serde(default)]
    pub sberbank: Option<SberbankDeviceSettings>,
    #[serde(default)]
    pub scale: Option<ScaleDeviceSettings>,
    /// Облачная касса АТОЛ Онлайн (`kind = "AtolOnline"`).
    #[serde(default)]
    pub atol_online: Option<AtolOnlineSettings>,
}

fn default_true() -> bool {
    true
}

fn default_transport() -> TransportConfig {
    TransportConfig::Virtual
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TransportConfig {
    /// Automatic USB discovery (used by ATOL Driver v10 USB mode).
    UsbAuto,
    Serial {
        port: String,
        #[serde(default = "default_baud")]
        baud_rate: u32,
        #[serde(default = "default_io_timeout")]
        timeout_ms: u64,
    },
    Tcp {
        host: String,
        port: u16,
        #[serde(default = "default_io_timeout")]
        timeout_ms: u64,
    },
    /// HTTP/XML local or LAN gateway (e.g. INPAS DualConnector 2.0 DC Service on `http://127.0.0.1:9015`).
    Http {
        url: String,
        #[serde(default = "default_http_timeout")]
        timeout_ms: u64,
    },
    /// Official installed INPAS DualConnector .NET/COM library (`DualConnector.dll`) on Windows.
    /// Automatically uses the bank-configured COM port and built-in PC Host-Proxy tunnel.
    #[serde(rename = "dualconnector_dll")]
    DualConnectorDll {
        #[serde(default)]
        dll_path: Option<String>,
        #[serde(default = "default_dualconnector_dll_timeout")]
        timeout_ms: u64,
    },
    Virtual,
}

fn default_baud() -> u32 {
    115_200
}

fn default_io_timeout() -> u64 {
    5_000
}

fn default_dualconnector_dll_timeout() -> u64 {
    180_000
}

fn default_http_timeout() -> u64 {
    60_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AtolDeviceSettings {
    pub access_password: String,
    pub operator_password: String,
    pub line_length: i32,
    pub ffd_version: String,
    pub default_tax_variant: String,
    pub auto_cancel_opened_check: bool,
    /// Automatically open the fiscal shift before RegisterCheck if the shift is currently closed.
    pub auto_open_shift: bool,
    pub close_port_after_command: bool,
    /// Automatically release the COM/USB handle after this many idle seconds (0 = keep open).
    pub idle_close_secs: u64,
    /// Optional explicit path to `fptr10.dll` / `libfptr10.so`. Auto-detected if omitted.
    pub dto10_library_path: Option<String>,
    /// Optional explicit FFD 1.2 Tag 1011 RF timezone (1..=11, 2 = MSK UTC+3). Auto-detected from host OS if omitted.
    pub timezone_zone: Option<u8>,
}

impl Default for AtolDeviceSettings {
    fn default() -> Self {
        Self {
            access_password: "0".to_string(),
            operator_password: "30".to_string(),
            line_length: 48,
            ffd_version: "1.2".to_string(),
            default_tax_variant: "0".to_string(),
            auto_cancel_opened_check: true,
            auto_open_shift: true,
            close_port_after_command: false,
            idle_close_secs: 0,
            dto10_library_path: None,
            timezone_zone: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InpasDeviceSettings {
    pub terminal_id: String,
    pub currency_code: String,
    pub command_timeout_ms: u64,
    pub print_slip_on_terminal: bool,
    /// Automatically print the INPAS banking slip on the connected ATOL KKT receipt tape
    /// when the terminal has no built-in printer (e.g. PAX S300 / Q25).
    pub auto_print_slip_on_kkt: bool,
    pub model_no: String,
}

impl Default for InpasDeviceSettings {
    fn default() -> Self {
        Self {
            terminal_id: "00000001".to_string(),
            currency_code: "643".to_string(),
            command_timeout_ms: 180_000,
            print_slip_on_terminal: false,
            auto_print_slip_on_kkt: true,
            model_no: "EFT:SW:OpenKKM;0.1;;SA:;2;".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ShtrihDeviceSettings {
    /// Operator password (default `30` on Shtrih-M / Retail-01F / Elves-MF).
    pub operator_password: u32,
    /// Admin password (default `30` on Shtrih-M).
    pub admin_password: u32,
    pub line_length: i32,
    pub auto_open_shift: bool,
    pub auto_cancel_opened_check: bool,
    /// Optional explicit FFD 1.2 Tag 1011 RF timezone (1..=11, 2 = MSK UTC+3).
    pub timezone_zone: Option<u8>,
    /// Передавать сведения о безналичных оплатах (тег 1234) для всех безналичных чеков, а не
    /// только с цифровым рублём. Выключено: прошивка без тега 1234 отклонит чек уже после
    /// оплаты картой — включайте, проверив чек на своей ККТ.
    pub send_non_cash_details: bool,
}

impl Default for ShtrihDeviceSettings {
    fn default() -> Self {
        Self {
            operator_password: 30,
            admin_password: 30,
            line_length: 48,
            auto_open_shift: true,
            auto_cancel_opened_check: true,
            timezone_zone: None,
            send_non_cash_details: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SberbankDeviceSettings {
    /// Optional explicit path to `pilot_nt.dll` / `libpilot_nt.so`. Auto-detected in `C:\sc552\` if omitted.
    pub pilot_library_path: Option<String>,
    pub command_timeout_ms: u64,
    pub print_slip_on_terminal: bool,
    pub auto_print_slip_on_kkt: bool,
}

impl Default for SberbankDeviceSettings {
    fn default() -> Self {
        Self {
            pilot_library_path: None,
            // Операция на PIN-pad Сбербанка (ввод PIN, связь с хостом, печать слипа) нередко
            // длится дольше минуты: короткий тайм-аут даёт ложный «исход неизвестен».
            command_timeout_ms: 180_000,
            print_slip_on_terminal: false,
            auto_print_slip_on_kkt: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScaleDeviceSettings {
    /// Scale protocol: `"massa_k"` (Масса-К 100-й протокол) or `"shtrih_print"` (Штрих-Принт).
    pub protocol: String,
    pub password: u32,
}

impl Default for ScaleDeviceSettings {
    fn default() -> Self {
        Self {
            protocol: "massa_k".to_string(),
            password: 30,
        }
    }
}

/// Рабочий адрес API АТОЛ Онлайн v5 (описание протокола v5, раздел 5).
pub const ATOL_ONLINE_PROD_URL: &str = "https://online.atol.ru/possystem/v5";
/// Адрес тестовой среды АТОЛ Онлайн v5 (включается `test_mode = true`).
pub const ATOL_ONLINE_TEST_URL: &str = "https://testonline.atol.ru/possystem/v5";

/// Облачная касса АТОЛ Онлайн v5 (ФФД 1.2).
///
/// Учётные данные (логин, пароль, код группы) выдаются в личном кабинете АТОЛ Онлайн
/// («файл настроек интеграции»). Пароль хранится в `openkkm.toml` так же, как прочие
/// секреты сервера (файл с правами только для владельца), в диагностический архив не
/// попадает, в веб-интерфейсе показывается маской.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AtolOnlineSettings {
    /// Логин из файла настроек интеграции.
    pub login: String,
    /// Пароль из файла настроек интеграции.
    pub password: String,
    /// Код группы ККТ (`group_code`).
    pub group_code: String,
    /// ИНН организации (`company.inn`, 10 или 12 цифр) — сервис сверяет его с ИНН в ФН.
    pub inn: String,
    /// Место расчётов (`company.payment_address`, тег 1187), обычно адрес сайта магазина.
    pub payment_address: String,
    /// Электронная почта отправителя чека (`company.email`, тег 1117).
    pub company_email: String,
    /// Система налогообложения по умолчанию, если в запросе нет `TaxVariant`:
    /// `osn`, `usn_income`, `usn_income_outcome`, `esn`, `patent` (или код 0–5).
    pub sno: String,
    /// Явный адрес API (без завершающего `/`). Пусто — рабочая или тестовая среда
    /// по `test_mode`.
    pub api_url: String,
    /// Тестовая среда АТОЛ Онлайн вместо рабочей. По умолчанию выключено.
    pub test_mode: bool,
    /// Предельное время одного HTTP-запроса к сервису, мс.
    pub request_timeout_ms: u64,
    /// Интервал опроса результата обработки чека (`report/<uuid>`), мс.
    pub poll_interval_ms: u64,
    /// Сколько секунд после ответа кассе «исход неизвестен» драйвер продолжает выяснять
    /// судьбу чека в фоне (опрос результата и повтор запроса с тем же `external_id`).
    pub resolve_timeout_secs: u64,
}

impl Default for AtolOnlineSettings {
    fn default() -> Self {
        Self {
            login: String::new(),
            password: String::new(),
            group_code: String::new(),
            inn: String::new(),
            payment_address: String::new(),
            company_email: String::new(),
            sno: String::new(),
            api_url: String::new(),
            test_mode: false,
            request_timeout_ms: 30_000,
            poll_interval_ms: 1_000,
            resolve_timeout_secs: 900,
        }
    }
}

impl AtolOnlineSettings {
    /// Адрес API без завершающего `/`.
    pub fn base_url(&self) -> String {
        let explicit = self.api_url.trim().trim_end_matches('/');
        if !explicit.is_empty() {
            explicit.to_string()
        } else if self.test_mode {
            ATOL_ONLINE_TEST_URL.to_string()
        } else {
            ATOL_ONLINE_PROD_URL.to_string()
        }
    }

    /// Адрес API после проверки: только `https`. Обычный `http` допускается лишь для
    /// адреса на этом компьютере (`localhost`, `127.0.0.0/8`, `::1`) — для имитации сервиса
    /// в тестах. Пароль из настроек уходит по этому адресу, поэтому он не может быть
    /// незашифрованным или со встроенными учётными данными.
    pub fn checked_base_url(&self) -> crate::Result<String> {
        let base = self.base_url();
        let invalid = |why: &str| {
            crate::OpenKkmError::InvalidRequest(format!("Адрес API АТОЛ Онлайн (api_url) {why}"))
        };
        let url = reqwest::Url::parse(&base).map_err(|_| invalid("не является адресом URL"))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid("не должен содержать логин и пароль"));
        }
        let host = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| invalid("не содержит имени сервера"))?;
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        match url.scheme() {
            "https" => Ok(base),
            "http" if loopback => Ok(base),
            _ => Err(invalid(
                "должен начинаться с https:// (http допускается только для адреса на этом \
                 компьютере)",
            )),
        }
    }

    /// Адрес API для сравнения при сохранении настроек (без различия регистра схемы и
    /// имени сервера и завершающего `/`).
    pub fn normalized_base_url(&self) -> String {
        let base = self.base_url();
        match reqwest::Url::parse(&base) {
            Ok(u) => u.as_str().trim_end_matches('/').to_string(),
            Err(_) => base,
        }
    }
}

/// Пароль и логин в отладочный вывод не попадают.
impl std::fmt::Debug for AtolOnlineSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mask = |s: &str| if s.is_empty() { "" } else { "***" };
        f.debug_struct("AtolOnlineSettings")
            .field("login", &mask(&self.login))
            .field("password", &mask(&self.password))
            .field("group_code", &mask(&self.group_code))
            .field("inn", &mask(&self.inn))
            .field("sno", &self.sno)
            .field("test_mode", &self.test_mode)
            .field("api_url_set", &!self.api_url.trim().is_empty())
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("poll_interval_ms", &self.poll_interval_ms)
            .field("resolve_timeout_secs", &self.resolve_timeout_secs)
            .finish()
    }
}

/// Текст ошибки разбора конфигурации без фрагмента файла: в строке может быть токен
/// (например, `[fleet] token`), а ошибка попадает в журнал и в ответы веб-интерфейса.
/// Только место (строка, столбец) и описание, в котором значения в кавычках заменены на
/// `"…"`. Начинается с места или с «: ».
pub fn toml_error_text(text: &str, e: &toml::de::Error) -> String {
    let mut message = String::new();
    let mut quote: Option<char> = None;
    for ch in e.message().chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => {
                message.push_str("\"…\"");
                quote = Some(ch);
            }
            None if ch == '\n' || ch == '\r' => message.push(' '),
            None => message.push(ch),
        }
    }
    let place = e
        .span()
        .and_then(|s| text.get(..s.start))
        .map(|before| {
            let line = before.matches('\n').count() + 1;
            let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
            format!(" (строка {line}, столбец {col})")
        })
        .unwrap_or_default();
    format!("{place}: {}", message.trim())
}

impl AppConfig {
    pub fn load_or_default(path: &Path) -> crate::Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path).map_err(|e| {
            crate::OpenKkmError::Storage(format!(
                "Не удалось прочитать конфиг {}: {e}",
                path.display()
            ))
        })?;
        // Пустой файл — признак повреждения (обнуление при потере питания или прерванная
        // запись), а не просьба взять настройки по умолчанию: иначе сервер запустился бы без
        // устройств и при первом сохранении затёр бы файл окончательно.
        if raw.trim().is_empty() {
            return Err(crate::OpenKkmError::Storage(format!(
                "Файл конфигурации {} пуст — вероятно, повреждён при сбое питания или \
                 прерванной записи. Восстановите его из резервной копии ({}.bak) или удалите \
                 файл, чтобы создать конфигурацию по умолчанию",
                path.display(),
                path.display()
            )));
        }
        toml::from_str(&raw).map_err(|e| {
            crate::OpenKkmError::Storage(format!(
                "Ошибка парсинга конфига {}{}",
                path.display(),
                toml_error_text(&raw, &e)
            ))
        })
    }

    /// Чтение-изменение-запись файла конфигурации под межпроцессной блокировкой: `change`
    /// применяется к конфигурации, прочитанной с диска (а не к снимку в памяти), результат
    /// записывается и возвращается.
    ///
    /// Файл мог измениться в обход вызывающего (`autostart on/off` из командной строки
    /// параллельно с работающим сервером): поля, которые `change` не трогает, остаются
    /// такими, как в файле, а поля, которые `change` задаёт, записываются всегда — даже
    /// если значение совпадает со снимком в памяти вызывающего. Если файла нет или он не
    /// читается, `change` применяется к `fallback`.
    pub fn save_with<F>(path: &Path, fallback: &AppConfig, change: F) -> crate::Result<AppConfig>
    where
        F: FnOnce(&mut AppConfig),
    {
        ConfigGuard::acquire(path)?.save_with(fallback, change)
    }

    /// Создать файл конфигурации с настройками по умолчанию, если его нет (чистая
    /// установка): автозапуск регистрируется с явным `--config`, и без файла следующий
    /// запуск завершился бы ошибкой «файл не найден». Возвращает `true`, если файл создан.
    pub fn create_default_if_missing(path: &Path) -> crate::Result<bool> {
        if path.try_exists().map_err(|e| {
            crate::OpenKkmError::Storage(format!(
                "Не удалось проверить файл конфигурации {}: {e}",
                path.display()
            ))
        })? {
            return Ok(false);
        }
        let _lock = ConfigLock::acquire(path)?;
        if path.exists() {
            return Ok(false);
        }
        AppConfig::default().write_unlocked(path)?;
        tracing::info!(path = %path.display(), "Создан файл конфигурации по умолчанию");
        Ok(true)
    }

    /// Записать конфигурацию целиком (под межпроцессной блокировкой файла конфигурации).
    pub fn save(&self, path: &Path) -> crate::Result<()> {
        let _lock = ConfigLock::acquire(path)?;
        self.write_unlocked(path)
    }

    /// Атомарная запись: уникальный временный файл рядом, затем переименование. Вызывающий
    /// держит [`ConfigLock`].
    fn write_unlocked(&self, path: &Path) -> crate::Result<()> {
        let body = toml::to_string_pretty(self).map_err(|e| {
            crate::OpenKkmError::Storage(format!("Ошибка сериализации конфига: {e}"))
        })?;
        // Своё имя временного файла у каждой записи: процессы и потоки не пишут в один файл.
        let tmp_path = path.with_added_extension(unique_tmp_suffix());
        if let Err(e) = write_replacement_file(&tmp_path, path, body.as_bytes()) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(crate::OpenKkmError::Storage(format!(
                "Ошибка записи временного конфига: {e}"
            )));
        }
        std::fs::rename(&tmp_path, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            crate::OpenKkmError::Storage(format!("Ошибка сохранения конфига: {e}"))
        })?;
        Ok(())
    }
}

/// Выполнить `f` под межпроцессной блокировкой файла конфигурации `path`: блокировка
/// держится всё время работы `f` (например, чтение → изменение автозапуска в ОС →
/// сохранение → откат), сохранение внутри — через [`ConfigGuard::save_with`], без
/// повторного захвата.
pub fn with_config_lock<T>(path: &Path, f: impl FnOnce(&ConfigGuard) -> T) -> crate::Result<T> {
    let guard = ConfigGuard::acquire(path)?;
    Ok(f(&guard))
}

/// Удерживаемая блокировка файла конфигурации: чтение и сохранение под ней.
pub struct ConfigGuard {
    path: std::path::PathBuf,
    _lock: ConfigLock,
}

impl ConfigGuard {
    pub fn acquire(path: &Path) -> crate::Result<Self> {
        Ok(Self {
            _lock: ConfigLock::acquire(path)?,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Конфигурация с диска (файла нет — настройки по умолчанию).
    pub fn load(&self) -> crate::Result<AppConfig> {
        AppConfig::load_or_default(&self.path)
    }

    /// Чтение-изменение-запись под удерживаемой блокировкой (см. [`AppConfig::save_with`]).
    pub fn save_with<F>(&self, fallback: &AppConfig, change: F) -> crate::Result<AppConfig>
    where
        F: FnOnce(&mut AppConfig),
    {
        let path = self.path.as_path();
        let mut cfg = if path.is_file() {
            match AppConfig::load_or_default(path) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "Конфигурация на диске не читается — изменение применяется к конфигурации в памяти");
                    fallback.clone()
                }
            }
        } else {
            fallback.clone()
        };
        change(&mut cfg);
        cfg.write_unlocked(path)?;
        Ok(cfg)
    }
}

/// Сколько ждать межпроцессную блокировку файла конфигурации.
const CONFIG_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Межпроцессная блокировка файла конфигурации: отдельный файл `<конфиг>.lock` рядом с
/// ним (сам конфиг заменяется переименованием, блокировка на нём не держалась бы).
/// Файл блокировки не удаляется: иначе два процесса могли бы заблокировать разные файлы.
/// Снимается при освобождении значения и при завершении процесса.
pub struct ConfigLock {
    _file: std::fs::File,
}

impl ConfigLock {
    pub fn acquire(config: &Path) -> crate::Result<Self> {
        Self::acquire_with_timeout(config, CONFIG_LOCK_TIMEOUT)
    }

    fn acquire_with_timeout(config: &Path, timeout: std::time::Duration) -> crate::Result<Self> {
        if let Some(parent) = config.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    crate::OpenKkmError::Storage(format!("Не удалось создать каталог конфига: {e}"))
                })?;
            }
        }
        let lock_path = config.with_added_extension("lock");
        let file = open_lock_file(&lock_path).map_err(|e| {
            crate::OpenKkmError::Storage(format!(
                "Не удалось открыть файл блокировки конфигурации {}: {e}",
                lock_path.display()
            ))
        })?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(crate::OpenKkmError::Storage(format!(
                        "Конфигурация {} занята другим процессом OpenKKM дольше {} с — \
                         настройки не сохранены, повторите попытку",
                        config.display(),
                        timeout.as_secs()
                    )))
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(crate::OpenKkmError::Storage(format!(
                        "Не удалось заблокировать конфигурацию {}: {e}",
                        lock_path.display()
                    )))
                }
            }
        }
    }
}

/// Файл блокировки пустой (секретов в нём нет) — `0644`: служба и администратор (`sudo`)
/// блокируют один и тот же файл; без права записи он открывается только для чтения
/// (блокировка берётся и на дескрипторе только для чтения).
fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o644);
    }
    match opts.open(path) {
        Ok(f) => {
            #[cfg(unix)]
            share_lock_file(&f, path);
            Ok(f)
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => std::fs::File::open(path),
        Err(e) => Err(e),
    }
}

/// Права `0644` задаются явно (режим при создании урезается umask: под root с umask 0077
/// файл получился бы `0600`, и служба под своим пользователем не открыла бы его), а
/// владелец и группа — как у файла конфигурации рядом (сменить их может только root;
/// иначе ошибка не мешает блокировке).
#[cfg(unix)]
fn share_lock_file(file: &std::fs::File, lock_path: &Path) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(meta) = file.metadata() else {
        return;
    };
    if meta.mode() & 0o444 != 0o444 {
        let mode = (meta.mode() & 0o777) | 0o644;
        if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(mode)) {
            tracing::debug!(error = %e, path = %lock_path.display(), "Не удалось открыть файл блокировки конфигурации для чтения другим пользователям");
        }
    }
    let config = lock_path.with_extension("");
    if let Ok(cfg) = std::fs::metadata(&config) {
        if (cfg.uid(), cfg.gid()) != (meta.uid(), meta.gid()) {
            if let Err(e) = std::os::unix::fs::fchown(file, Some(cfg.uid()), Some(cfg.gid())) {
                tracing::debug!(error = %e, path = %lock_path.display(), "Не удалось передать файл блокировки владельцу конфигурации");
            }
        }
    }
}

/// Уникальное расширение временного файла записи: PID, время и счётчик в процессе.
fn unique_tmp_suffix() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    format!("{}-{nanos:x}-{n}.tmp", std::process::id())
}

/// Записать `tmp` — замену файла `original` (затем `tmp` переименовывается в `original`).
///
/// Новый файл — с правами `0600`. Если `original` уже есть, на Unix замена получает его
/// владельца, группу и права (без прав для «прочих» — в файле пароли): иначе, например,
/// `sudo openkkm-server autostart on` оставил бы системный конфиг `root:root 0600`, и служба
/// `openkkm` не смогла бы его прочитать. Сменить владельца может только root; без прав
/// сохраняется хотя бы группа (если процесс в ней состоит), а файл остаётся у владельца
/// процесса — тот, кто сохранил конфиг, его и прочитает.
fn write_replacement_file(tmp: &Path, original: &Path, body: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let previous = std::fs::metadata(original).ok().filter(|m| m.is_file());
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(tmp)?;
        let mut mode = 0o600;
        if let Some(prev) = previous {
            let mine = file.metadata()?;
            if (prev.uid(), prev.gid()) != (mine.uid(), mine.gid()) {
                let owner = std::os::unix::fs::fchown(&file, Some(prev.uid()), Some(prev.gid()));
                if owner.is_err() && prev.gid() != mine.gid() {
                    if let Err(e) = std::os::unix::fs::fchown(&file, None, Some(prev.gid())) {
                        tracing::warn!(
                            error = %e,
                            path = %original.display(),
                            "Не удалось сохранить группу файла конфигурации — проверьте его права"
                        );
                    }
                }
            }
            // Права владельца и группы как у прежнего файла; владелец всегда может читать
            // и записывать конфиг.
            mode = (prev.mode() & 0o660) | 0o600;
        }
        // Файл мог существовать с более широкими правами — выставляем явно.
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.write_all(body)?;
        file.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = original;
        write_private_file(tmp, body)
    }
}

/// Записать файл с правами только для владельца (`0600` на Unix): конфигурация содержит
/// пароли (Basic Auth, ЛМ ЧЗ, ключи API).
pub fn write_private_file(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(0o600);
        let mut file = opts.open(path)?;
        // Файл мог существовать с более широкими правами — сужаем явно.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(body)?;
        file.sync_all()
    }
    #[cfg(not(unix))]
    {
        let mut file = opts.open(path)?;
        file.write_all(body)?;
        file.sync_all()
    }
}

/// Системный каталог конфигурации на Linux (используется юнитом systemd).
pub const LINUX_SYSTEM_CONFIG_DIR: &str = "/etc/openkkm";
/// Системный каталог данных на Linux (журналы, WAL, TLS).
pub const LINUX_SYSTEM_DATA_DIR: &str = "/var/lib/openkkm";
/// Имя файла конфигурации.
pub const CONFIG_FILE_NAME: &str = "openkkm.toml";

/// Окружение, от которого зависит путь конфигурации по умолчанию.
#[derive(Debug, Clone, Default)]
pub struct DefaultPathEnv {
    /// Раскладка Unix (Linux): системные каталоги и XDG.
    pub unix_layout: bool,
    /// Каталог исполняемого файла.
    pub exe_dir: Option<PathBuf>,
    /// Есть ли у процесса право записи в каталог исполняемого файла.
    pub exe_dir_writable: bool,
    /// Существует ли `openkkm.toml` рядом с исполняемым файлом.
    pub adjacent_config_exists: bool,
    /// Существует ли `openkkm.toml` в текущем каталоге.
    pub cwd_config_exists: bool,
    /// Процесс запущен от root (эффективный UID 0).
    pub is_root: bool,
    /// Существует ли `/etc/openkkm/openkkm.toml`.
    pub system_config_exists: bool,
    /// `$XDG_CONFIG_HOME`.
    pub xdg_config_home: Option<PathBuf>,
    /// `$XDG_DATA_HOME`.
    pub xdg_data_home: Option<PathBuf>,
    /// `$HOME`.
    pub home: Option<PathBuf>,
}

impl DefaultPathEnv {
    /// Снять окружение текущего процесса.
    pub fn detect() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let env_path = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        Self {
            unix_layout: cfg!(unix),
            exe_dir_writable: exe_dir.as_deref().is_some_and(dir_is_writable),
            adjacent_config_exists: exe_dir
                .as_deref()
                .is_some_and(|d| d.join(CONFIG_FILE_NAME).is_file()),
            exe_dir,
            cwd_config_exists: Path::new(CONFIG_FILE_NAME).is_file(),
            is_root: is_effective_root(),
            system_config_exists: Path::new(LINUX_SYSTEM_CONFIG_DIR)
                .join(CONFIG_FILE_NAME)
                .is_file(),
            xdg_config_home: env_path("XDG_CONFIG_HOME"),
            xdg_data_home: env_path("XDG_DATA_HOME"),
            home: env_path("HOME"),
        }
    }

    fn xdg_config_dir(&self) -> Option<PathBuf> {
        self.xdg_config_home
            .clone()
            .or_else(|| self.home.as_ref().map(|h| h.join(".config")))
            .map(|d| d.join("openkkm"))
    }

    fn xdg_data_dir(&self) -> Option<PathBuf> {
        self.xdg_data_home
            .clone()
            .or_else(|| self.home.as_ref().map(|h| h.join(".local").join("share")))
            .map(|d| d.join("openkkm"))
    }
}

/// Путь конфигурации, если он не задан явно (`--config` / `OPENKKM_CONFIG`).
///
/// Windows и переносной режим: `openkkm.toml` рядом с исполняемым файлом (или в текущем
/// каталоге, если он там есть). Linux: существующий файл рядом с бинарником или в текущем
/// каталоге; иначе `/etc/openkkm/openkkm.toml` для root и системной установки; иначе файл
/// рядом с бинарником, если каталог доступен для записи; иначе XDG
/// (`~/.config/openkkm/openkkm.toml`).
pub fn choose_default_config_path(env: &DefaultPathEnv) -> PathBuf {
    let cwd = PathBuf::from(CONFIG_FILE_NAME);
    let adjacent = env.exe_dir.as_ref().map(|d| d.join(CONFIG_FILE_NAME));
    if !env.unix_layout {
        return match adjacent {
            Some(a) if env.adjacent_config_exists || !env.cwd_config_exists => a,
            _ => cwd,
        };
    }
    if env.adjacent_config_exists {
        if let Some(a) = adjacent {
            return a;
        }
    }
    if env.cwd_config_exists {
        return cwd;
    }
    if env.system_config_exists || env.is_root {
        return Path::new(LINUX_SYSTEM_CONFIG_DIR).join(CONFIG_FILE_NAME);
    }
    if env.exe_dir_writable {
        if let Some(a) = adjacent {
            return a;
        }
    }
    env.xdg_config_dir()
        .map(|d| d.join(CONFIG_FILE_NAME))
        .unwrap_or(cwd)
}

/// Базовый каталог для относительного `server.data_dir`.
///
/// Для `/etc/openkkm/...` — `/var/lib/openkkm` (под `ProtectSystem=strict` `/etc`
/// недоступен для данных), для XDG-конфига — `~/.local/share/openkkm`, иначе — каталог
/// конфигурации (переносной режим и Windows).
pub fn data_base_dir_for_config(config_path: &Path, env: &DefaultPathEnv) -> Option<PathBuf> {
    if env.unix_layout {
        if config_path.starts_with(LINUX_SYSTEM_CONFIG_DIR) {
            return Some(PathBuf::from(LINUX_SYSTEM_DATA_DIR));
        }
        if let (Some(cfg_dir), Some(data_dir)) = (env.xdg_config_dir(), env.xdg_data_dir()) {
            if config_path.starts_with(&cfg_dir) {
                return Some(data_dir);
            }
        }
    }
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

/// Как выбран каталог данных при запуске.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataDirChoice {
    /// Каталог по текущему правилу: прежнего каталога с данными нет.
    Current,
    /// Используется прежний каталог (рядом с конфигурацией): в нём есть данные, а в новом
    /// их нет. Каталог автоматически не переносится — прежняя версия, ещё работающая в
    /// момент обновления, могла бы создать его заново.
    Legacy { reason: String },
    /// Данные есть в обоих каталогах; выбран тот, где журнал команд новее.
    Ambiguous { other: PathBuf, reason: String },
}

/// Итог выбора каталога данных.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDataDir {
    pub path: PathBuf,
    pub choice: DataDirChoice,
}

/// Есть ли в каталоге хоть что-то. Нечитаемый существующий каталог считается непустым:
/// лучше явная ошибка открытия WAL, чем молчаливый старт с пустым журналом.
fn dir_has_entries(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    match std::fs::read_dir(dir) {
        Ok(mut it) => it.next().is_some(),
        Err(_) => true,
    }
}

/// Время изменения журнала команд в каталоге (`None` — журнала нет).
fn wal_mtime(dir: &Path) -> Option<std::time::SystemTime> {
    let meta = std::fs::metadata(dir.join(crate::idempotency::WAL_FILE_NAME)).ok()?;
    if !meta.is_file() {
        return None;
    }
    // Время недоступно — считаем журнал самым старым, но существующим.
    Some(meta.modified().unwrap_or(std::time::UNIX_EPOCH))
}

/// Абсолютный каталог данных для относительного `server.data_dir`.
///
/// До v0.7.0 относительный путь всегда разрешался от каталога конфигурации (например,
/// `/etc/openkkm/data` или `~/.config/openkkm/data`). Теперь для системной и XDG-установки
/// используется `/var/lib/openkkm` и `~/.local/share/openkkm`, но только для чистых
/// установок. Каталог никогда не переносится автоматически: при обновлении прежняя версия
/// может ещё работать и при завершении создать прежний каталог заново.
///
/// * в прежнем каталоге есть данные, в новом нет — используется прежний;
/// * данных нет в прежнем — используется новый;
/// * данные в обоих — используется тот, где журнал команд (WAL) новее; если журнал только
///   в одном — он; если журналов нет ни в одном — прежний.
///
/// `None` — путь абсолютный или пустой, менять его не нужно.
pub fn resolve_data_dir(
    config_path: &Path,
    data_dir: &str,
    env: &DefaultPathEnv,
) -> Option<ResolvedDataDir> {
    if data_dir.is_empty() || Path::new(data_dir).is_absolute() {
        return None;
    }
    let new = data_base_dir_for_config(config_path, env)?.join(data_dir);
    let legacy = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join(data_dir));
    let Some(legacy) = legacy.filter(|l| *l != new && dir_has_entries(l)) else {
        return Some(ResolvedDataDir {
            path: new,
            choice: DataDirChoice::Current,
        });
    };
    if !dir_has_entries(&new) {
        return Some(ResolvedDataDir {
            path: legacy,
            choice: DataDirChoice::Legacy {
                reason: format!(
                    "в прежнем каталоге есть данные, новый каталог {} пуст",
                    new.display()
                ),
            },
        });
    }
    let use_new = match (wal_mtime(&legacy), wal_mtime(&new)) {
        (Some(l), Some(n)) => n > l,
        (None, Some(_)) => true,
        (Some(_), None) | (None, None) => false,
    };
    let (path, other) = if use_new {
        (new, legacy)
    } else {
        (legacy, new)
    };
    Some(ResolvedDataDir {
        path,
        choice: DataDirChoice::Ambiguous {
            reason: format!(
                "данные есть в обоих каталогах; выбран тот, где журнал команд новее; \
                 другой каталог {} не используется — проверьте и удалите его вручную",
                other.display()
            ),
            other,
        },
    })
}

/// Каталог, где лежит журнал команд при отсутствующем файле конфигурации `config_path`.
///
/// Проверяются все каталоги, в которых OpenKKM мог хранить данные для этого пути: базовый
/// каталог данных и каталог конфигурации (сами и их `data`), а на Linux — ещё системный
/// каталог `/var/lib/openkkm` и каталог данных XDG.
pub fn find_existing_wal_dir(config_path: &Path, env: &DefaultPathEnv) -> Option<PathBuf> {
    let mut bases: Vec<PathBuf> = Vec::new();
    bases.extend(data_base_dir_for_config(config_path, env));
    bases.extend(
        config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf),
    );
    if env.unix_layout {
        bases.push(PathBuf::from(LINUX_SYSTEM_DATA_DIR));
        bases.extend(env.xdg_data_dir());
    }
    let default_data = ServerConfig::default().data_dir;
    bases
        .iter()
        .flat_map(|b| [b.clone(), b.join(&default_data)])
        .find(|d| d.join(crate::idempotency::WAL_FILE_NAME).is_file())
}

/// Загрузить конфигурацию для запуска сервера.
///
/// Отсутствующий файл не подменяется молча настройками по умолчанию, если это может
/// означать потерю конфигурации установленного сервера (другой каталог данных — другой
/// журнал команд, повторное исполнение уже проведённых чеков):
/// * путь задан явно (`--config` / `OPENKKM_CONFIG`) — ошибка;
/// * путь по умолчанию, но рядом уже есть журнал команд — ошибка;
/// * путь по умолчанию и данных нет — чистая установка, настройки по умолчанию.
pub fn load_config_for_run(
    path: &Path,
    explicit: bool,
    env: &DefaultPathEnv,
) -> crate::Result<AppConfig> {
    if path.exists() {
        return AppConfig::load_or_default(path);
    }
    let hint = format!(
        "восстановите из {}.bak.* или создайте командой init-config",
        path.display()
    );
    if explicit {
        return Err(crate::OpenKkmError::Storage(format!(
            "файл конфигурации не найден: {} ({hint})",
            path.display()
        )));
    }
    if let Some(dir) = find_existing_wal_dir(path, env) {
        return Err(crate::OpenKkmError::Storage(format!(
            "файл конфигурации не найден: {}, но в {} есть журнал команд — запуск с \
             настройками по умолчанию отменён ({hint})",
            path.display(),
            dir.display()
        )));
    }
    Ok(AppConfig::default())
}

// Можно ли создать файл в каталоге.
pub fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".openkkm-write-test-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Эффективный UID из содержимого `/proc/self/status` (строка `Uid:`).
pub fn parse_effective_uid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
}

/// `true`, если процесс работает с эффективным UID 0 (Linux).
pub fn is_effective_root() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| parse_effective_uid(&s))
            == Some(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    fn linux_env() -> DefaultPathEnv {
        DefaultPathEnv {
            unix_layout: true,
            exe_dir: Some(PathBuf::from("/usr/local/bin")),
            home: Some(PathBuf::from("/home/kassa")),
            ..DefaultPathEnv::default()
        }
    }

    #[test]
    fn linux_system_binary_without_write_uses_xdg_for_user() {
        let env = linux_env();
        assert_eq!(
            choose_default_config_path(&env),
            PathBuf::from("/home/kassa/.config/openkkm/openkkm.toml")
        );
        let cfg = choose_default_config_path(&env);
        assert_eq!(
            data_base_dir_for_config(&cfg, &env),
            Some(PathBuf::from("/home/kassa/.local/share/openkkm"))
        );
    }

    #[test]
    fn linux_root_or_system_install_uses_etc_and_var_lib() {
        for env in [
            DefaultPathEnv {
                is_root: true,
                ..linux_env()
            },
            DefaultPathEnv {
                system_config_exists: true,
                ..linux_env()
            },
        ] {
            let cfg = choose_default_config_path(&env);
            assert_eq!(cfg, PathBuf::from("/etc/openkkm/openkkm.toml"));
            assert_eq!(
                data_base_dir_for_config(&cfg, &env),
                Some(PathBuf::from("/var/lib/openkkm"))
            );
        }
    }

    #[test]
    fn linux_portable_and_existing_configs_win() {
        let portable = DefaultPathEnv {
            exe_dir: Some(PathBuf::from("/opt/kassa")),
            exe_dir_writable: true,
            ..linux_env()
        };
        assert_eq!(
            choose_default_config_path(&portable),
            PathBuf::from("/opt/kassa/openkkm.toml")
        );
        let existing = DefaultPathEnv {
            adjacent_config_exists: true,
            is_root: true,
            ..linux_env()
        };
        assert_eq!(
            choose_default_config_path(&existing),
            PathBuf::from("/usr/local/bin/openkkm.toml")
        );
        let xdg = DefaultPathEnv {
            xdg_config_home: Some(PathBuf::from("/srv/cfg")),
            ..linux_env()
        };
        assert_eq!(
            choose_default_config_path(&xdg),
            PathBuf::from("/srv/cfg/openkkm/openkkm.toml")
        );
    }

    #[test]
    fn windows_layout_keeps_adjacent_config() {
        let env = DefaultPathEnv {
            unix_layout: false,
            exe_dir: Some(PathBuf::from(r"C:\OpenKKM")),
            ..DefaultPathEnv::default()
        };
        assert_eq!(
            choose_default_config_path(&env),
            PathBuf::from(r"C:\OpenKKM").join(CONFIG_FILE_NAME)
        );
        let cwd = DefaultPathEnv {
            cwd_config_exists: true,
            ..env
        };
        assert_eq!(
            choose_default_config_path(&cwd),
            PathBuf::from(CONFIG_FILE_NAME)
        );
    }

    #[test]
    fn parses_effective_uid() {
        let status = "Name:\topenkkm\nUid:\t1000\t0\t0\t0\nGid:\t1000\n";
        assert_eq!(parse_effective_uid(status), Some(0));
        assert_eq!(
            parse_effective_uid("Uid:\t1000\t1000\t1000\t1000"),
            Some(1000)
        );
        assert_eq!(parse_effective_uid("Name: x"), None);
    }

    #[test]
    fn self_install_defaults_to_enabled_and_parses() -> Result<(), toml::de::Error> {
        assert!(UpdateConfig::default().self_install);
        let cfg: AppConfig = toml::from_str("[updater]\nself_install = false")?;
        assert!(!cfg.updater.self_install);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn saved_config_is_private_0600() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("openkkm-cfg-{}", uuid_like()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("openkkm.toml");
        std::fs::write(&path, "")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        let mut cfg = AppConfig::default();
        cfg.server.auth_password = "секрет".into();
        cfg.save(&path)?;
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        // «Прочие» теряют доступ (в файле пароли), права владельца и группы сохраняются.
        assert_eq!(mode, 0o640);
        // Новый файл — только для владельца.
        let fresh = dir.join("new.toml");
        cfg.save(&fresh)?;
        let mode = std::fs::metadata(&fresh)?.permissions().mode() & 0o777;
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(mode, 0o600);
        Ok(())
    }

    /// Ревью п.2: `sudo openkkm-server autostart on/off` перезаписывал системный конфиг как
    /// `root:root 0600`, и служба `openkkm` не могла его прочитать. Замена файла сохраняет
    /// владельца (под root), группу и права исходного файла.
    #[cfg(unix)]
    #[test]
    fn save_keeps_owner_group_and_mode_of_existing_file() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("openkkm-cfg-own-{}", uuid_like()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("openkkm.toml");
        std::fs::write(&path, "")?;
        let me = std::fs::metadata(&path)?;
        let is_root = me.uid() == 0;
        // Владелец и группа исходного файла: под root — чужие (как openkkm:openkkm), иначе —
        // своя дополнительная группа, если она есть.
        let groups = std::process::Command::new("id").arg("-G").output()?;
        let other_gid = String::from_utf8_lossy(&groups.stdout)
            .split_whitespace()
            .filter_map(|g| g.parse::<u32>().ok())
            .find(|g| *g != me.gid());
        let (uid, gid) = if is_root {
            (65534, 65534)
        } else {
            (me.uid(), other_gid.unwrap_or(me.gid()))
        };
        std::os::unix::fs::chown(&path, Some(uid), Some(gid))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))?;

        let mut cfg = AppConfig::default();
        cfg.server.auto_start = true;
        cfg.save(&path)?;
        let saved = std::fs::metadata(&path)?;
        let text = std::fs::read_to_string(&path)?;
        let leftovers = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(saved.mode() & 0o777, 0o640, "права исходного файла");
        assert_eq!((saved.uid(), saved.gid()), (uid, gid), "владелец и группа");
        assert!(text.contains("auto_start = true"));
        assert_eq!(leftovers, 0, "временный файл не остаётся");
        Ok(())
    }

    #[cfg(unix)]
    fn uuid_like() -> String {
        format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        )
    }
}

#[test]
fn emulator_requires_explicit_permission() -> Result<(), toml::de::Error> {
    assert!(!AppConfig::default().server.allow_emulator);
    assert!(
        !toml::from_str::<AppConfig>("[server]")?
            .server
            .allow_emulator
    );
    assert!(
        toml::from_str::<AppConfig>("[server]\nallow_emulator = true")?
            .server
            .allow_emulator
    );
    Ok(())
}

#[test]
fn sberbank_default_timeout_covers_long_pinpad_operation() {
    assert_eq!(
        SberbankDeviceSettings::default().command_timeout_ms,
        180_000
    );
}

#[test]
fn unknown_probe_flags_default_off() -> Result<(), toml::de::Error> {
    let d = DiscoveryConfig::default();
    assert!(!d.probe_unknown_serial && !d.probe_unknown_lan);
    let parsed = toml::from_str::<AppConfig>("[discovery]\nscan_lan = false")?;
    assert!(!parsed.discovery.probe_unknown_serial && !parsed.discovery.probe_unknown_lan);
    let on = toml::from_str::<AppConfig>(
        "[discovery]\nprobe_unknown_serial = true\nprobe_unknown_lan = true",
    )?;
    assert!(on.discovery.probe_unknown_serial && on.discovery.probe_unknown_lan);
    Ok(())
}

#[test]
fn server_safety_windows_have_defaults_and_are_configurable() -> Result<(), toml::de::Error> {
    let d = ServerConfig::default();
    assert_eq!(d.auto_id_dedup_window_secs, 120);
    assert_eq!(d.lifecycle_lock_timeout_ms, 2_000);
    assert_eq!(d.min_dedup_retention, 10_000);
    let parsed = toml::from_str::<AppConfig>("[server]\nport = 1")?;
    assert_eq!(parsed.server.auto_id_dedup_window_secs, 120);
    assert_eq!(parsed.server.lifecycle_lock_timeout_ms, 2_000);
    assert_eq!(parsed.server.min_dedup_retention, 10_000);
    assert!(!d.dedup_completed_without_id && !parsed.server.dedup_completed_without_id);
    let custom = toml::from_str::<AppConfig>(
        "[server]\nauto_id_dedup_window_secs = 30\nlifecycle_lock_timeout_ms = 500\nmin_dedup_retention = 50\ndedup_completed_without_id = true",
    )?;
    assert!(custom.server.dedup_completed_without_id);
    assert_eq!(custom.server.auto_id_dedup_window_secs, 30);
    assert_eq!(custom.server.lifecycle_lock_timeout_ms, 500);
    assert_eq!(custom.server.min_dedup_retention, 50);
    Ok(())
}

#[test]
fn example_config_documents_new_settings() -> Result<(), toml::de::Error> {
    let text = include_str!("../../../openkkm.example.toml");
    let cfg = toml::from_str::<AppConfig>(text)?;
    assert!(!cfg.discovery.probe_unknown_serial && !cfg.discovery.probe_unknown_lan);
    assert_eq!(cfg.server.auto_id_dedup_window_secs, 120);
    assert_eq!(cfg.server.lifecycle_lock_timeout_ms, 2_000);
    assert_eq!(cfg.server.min_dedup_retention, 10_000);
    assert!(!cfg.server.dedup_completed_without_id);
    for key in [
        "dedup_completed_without_id",
        "probe_unknown_serial",
        "probe_unknown_lan",
        "auto_id_dedup_window_secs",
        "lifecycle_lock_timeout_ms",
        "min_dedup_retention",
        "[fleet]",
        "send_serial_number",
        "respect_update_window",
    ] {
        assert!(text.contains(key), "{key} не описан в openkkm.example.toml");
    }
    assert!(
        !cfg.fleet.enabled,
        "пример конфигурации не включает мониторинг парка"
    );
    Ok(())
}

#[test]
fn fleet_is_disabled_by_default() -> Result<(), toml::de::Error> {
    let d = AppConfig::default();
    assert!(!d.fleet.enabled);
    assert!(d.fleet.server_url.is_empty() && d.fleet.token.is_empty());
    assert!(!d.fleet.send_serial_number && d.fleet.respect_update_window);
    assert!(!d.fleet.allow_insecure_http);
    assert_eq!(d.fleet.interval_secs, DEFAULT_FLEET_INTERVAL_SECS);
    // Старая конфигурация без секции [fleet] — мониторинг выключен.
    let old = toml::from_str::<AppConfig>("[server]\nport = 5893")?;
    assert!(!old.fleet.enabled);
    let on = toml::from_str::<AppConfig>(
        "[fleet]\nenabled = true\nserver_url = \"https://fleet.example.ru\"\npoint_id = \"msk-001\"\ntoken = \"t\"\ninterval_secs = 120\nsend_serial_number = true",
    )?;
    assert!(on.fleet.enabled && on.fleet.send_serial_number && on.fleet.respect_update_window);
    assert_eq!(on.fleet.interval_secs, 120);
    assert_eq!(on.fleet.point_id, "msk-001");
    Ok(())
}

/// Ревью: при незакрытой кавычке в строке токена ошибка разбора содержала фрагмент файла
/// с токеном и уходила в журнал и в ответ `POST /api/fleet`.
#[test]
fn config_parse_error_does_not_contain_source_text() -> Result<(), Box<dyn std::error::Error>> {
    const SECRET: &str = "fleet-secret-token-0123456789";
    let dir = std::env::temp_dir().join(format!(
        "openkkm-parse-error-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("openkkm.toml");
    for body in [
        format!("[fleet]\nenabled = true\ntoken = \"{SECRET}\npoint_id = \"msk-001\"\n"),
        format!("[fleet]\ntoken = '{SECRET}\n"),
        format!("[server]\nport = \"{SECRET}\"\n"),
        format!("[fleet]\nenabled = \"{SECRET}\"\n"),
    ] {
        std::fs::write(&path, &body)?;
        let err = match AppConfig::load_or_default(&path) {
            Ok(_) => return Err(format!("файл разобран: {body}").into()),
            Err(e) => e.to_string(),
        };
        assert!(!err.contains(SECRET), "{err}");
        assert!(!err.contains("fleet-secret"), "{err}");
        assert!(err.contains("строка "), "{err}");
        assert!(!err.contains('\n'), "{err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(test)]
mod data_dir_migration_tests {
    use super::*;

    struct Sandbox {
        root: PathBuf,
        env: DefaultPathEnv,
        config: PathBuf,
        legacy: PathBuf,
        new: PathBuf,
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn sandbox(tag: &str) -> Result<Sandbox, std::io::Error> {
        let root = std::env::temp_dir().join(format!(
            "openkkm-datadir-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let cfg_home = root.join("config");
        let data_home = root.join("share");
        std::fs::create_dir_all(cfg_home.join("openkkm"))?;
        let env = DefaultPathEnv {
            unix_layout: true,
            xdg_config_home: Some(cfg_home.clone()),
            xdg_data_home: Some(data_home.clone()),
            ..DefaultPathEnv::default()
        };
        Ok(Sandbox {
            config: cfg_home.join("openkkm").join(CONFIG_FILE_NAME),
            legacy: cfg_home.join("openkkm").join("data"),
            new: data_home.join("openkkm").join("data"),
            root,
            env,
        })
    }

    fn write_wal(dir: &Path) -> Result<(), std::io::Error> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(
            dir.join(crate::idempotency::WAL_FILE_NAME),
            dir.display().to_string(),
        )
    }

    fn set_wal_mtime(dir: &Path, secs_ago: u64) -> Result<(), Box<dyn std::error::Error>> {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs_ago);
        std::fs::File::options()
            .write(true)
            .open(dir.join(crate::idempotency::WAL_FILE_NAME))?
            .set_modified(t)?;
        Ok(())
    }

    fn wal_of(dir: &Path) -> Result<String, std::io::Error> {
        std::fs::read_to_string(dir.join(crate::idempotency::WAL_FILE_NAME))
    }

    #[test]
    fn legacy_wal_keeps_legacy_dir_without_moving() -> Result<(), Box<dyn std::error::Error>> {
        let sb = sandbox("legacy")?;
        write_wal(&sb.legacy)?;
        let r = resolve_data_dir(&sb.config, "data", &sb.env).ok_or("нет результата")?;
        assert_eq!(r.path, sb.legacy);
        assert!(matches!(r.choice, DataDirChoice::Legacy { .. }));
        // Ничего не переносится: прежний каталог на месте, новый не создан.
        assert_eq!(wal_of(&sb.legacy)?, sb.legacy.display().to_string());
        assert!(!sb.new.exists());
        Ok(())
    }

    #[test]
    fn legacy_data_without_wal_keeps_legacy_dir() -> Result<(), Box<dyn std::error::Error>> {
        let sb = sandbox("legacy-logs")?;
        std::fs::create_dir_all(&sb.legacy)?;
        std::fs::write(sb.legacy.join("audit.log"), b"x")?;
        std::fs::create_dir_all(&sb.new)?;
        let r = resolve_data_dir(&sb.config, "data", &sb.env).ok_or("нет результата")?;
        assert_eq!(r.path, sb.legacy);
        Ok(())
    }

    /// Сценарий ревью: каталог уже перенесён в новое место, а прежняя версия при
    /// завершении заново создала прежний каталог и записала туда только журналы.
    #[test]
    fn recreated_legacy_dir_does_not_hide_moved_wal() -> Result<(), Box<dyn std::error::Error>> {
        let sb = sandbox("recreated")?;
        write_wal(&sb.new)?;
        std::fs::create_dir_all(&sb.legacy)?;
        std::fs::write(sb.legacy.join("openkkm.log"), b"shutdown")?;
        let r = resolve_data_dir(&sb.config, "data", &sb.env).ok_or("нет результата")?;
        assert_eq!(r.path, sb.new);
        assert!(
            matches!(r.choice, DataDirChoice::Ambiguous { ref other, .. } if *other == sb.legacy)
        );
        assert_eq!(wal_of(&sb.new)?, sb.new.display().to_string());
        Ok(())
    }

    #[test]
    fn both_wal_newer_one_wins() -> Result<(), Box<dyn std::error::Error>> {
        let sb = sandbox("both")?;
        write_wal(&sb.legacy)?;
        write_wal(&sb.new)?;
        set_wal_mtime(&sb.legacy, 600)?;
        set_wal_mtime(&sb.new, 10)?;
        let r = resolve_data_dir(&sb.config, "data", &sb.env).ok_or("нет результата")?;
        assert_eq!(r.path, sb.new);
        assert!(matches!(r.choice, DataDirChoice::Ambiguous { .. }));

        set_wal_mtime(&sb.legacy, 5)?;
        let r = resolve_data_dir(&sb.config, "data", &sb.env).ok_or("нет результата")?;
        assert_eq!(r.path, sb.legacy);
        // Оба журнала сохранены.
        assert_eq!(wal_of(&sb.legacy)?, sb.legacy.display().to_string());
        assert_eq!(wal_of(&sb.new)?, sb.new.display().to_string());
        Ok(())
    }

    #[test]
    fn without_legacy_data_new_rule_is_used() -> Result<(), Box<dyn std::error::Error>> {
        let sb = sandbox("fresh")?;
        // Пустой прежний каталог данных не мешает новому правилу.
        std::fs::create_dir_all(&sb.legacy)?;
        let r = resolve_data_dir(&sb.config, "data", &sb.env).ok_or("нет результата")?;
        assert_eq!(r.path, sb.new);
        assert_eq!(r.choice, DataDirChoice::Current);
        Ok(())
    }

    // Ревью: исчезнувшая конфигурация установленной службы подменялась настройками по
    // умолчанию — с другим каталогом данных и пустым журналом команд.
    #[test]
    fn missing_explicit_config_is_an_error() -> Result<(), Box<dyn std::error::Error>> {
        let sb = sandbox("missing-explicit")?;
        let portable = DefaultPathEnv::default();
        let Err(e) = load_config_for_run(&sb.config, true, &portable) else {
            return Err("явный отсутствующий путь принят как настройки по умолчанию".into());
        };
        let text = e.to_string();
        assert!(text.contains("файл конфигурации не найден"), "{text}");
        assert!(text.contains("openkkm.toml.bak.*"), "{text}");
        assert!(text.contains("init-config"), "{text}");
        assert!(!sb.config.exists());
        Ok(())
    }

    #[test]
    fn missing_implicit_config_without_data_uses_defaults() -> Result<(), Box<dyn std::error::Error>>
    {
        let sb = sandbox("missing-fresh")?;
        let portable = DefaultPathEnv::default();
        let cfg = load_config_for_run(&sb.config, false, &portable)?;
        assert_eq!(cfg.server.data_dir, ServerConfig::default().data_dir);
        Ok(())
    }

    #[test]
    fn missing_implicit_config_with_wal_anywhere_is_an_error(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let sb = sandbox("missing-wal")?;
        // Журнал в базовом каталоге данных (как `/var/lib/openkkm/` у системной установки),
        // в новом и в прежнем каталоге `data`.
        let base = sb
            .new
            .parent()
            .ok_or("нет базового каталога")?
            .to_path_buf();
        for dir in [base, sb.new.clone(), sb.legacy.clone()] {
            write_wal(&dir)?;
            let res = load_config_for_run(&sb.config, false, &sb.env);
            let Err(e) = res else {
                return Err(format!("журнал в {} не помешал пустому старту", dir.display()).into());
            };
            assert!(e.to_string().contains("журнал команд"), "{e}");
            std::fs::remove_file(dir.join(crate::idempotency::WAL_FILE_NAME))?;
        }
        Ok(())
    }

    #[test]
    fn portable_layout_and_absolute_paths_are_unchanged() -> Result<(), Box<dyn std::error::Error>>
    {
        let sb = sandbox("portable")?;
        write_wal(&sb.legacy)?;
        let portable = DefaultPathEnv::default();
        let r = resolve_data_dir(&sb.config, "data", &portable).ok_or("нет результата")?;
        assert_eq!(r.path, sb.legacy);
        assert_eq!(r.choice, DataDirChoice::Current);
        let abs = sb.root.join("abs").display().to_string();
        assert_eq!(resolve_data_dir(&sb.config, &abs, &sb.env), None);
        assert_eq!(resolve_data_dir(&sb.config, "", &sb.env), None);
        Ok(())
    }

    // Ревью: на чистой установке сервер стартовал без файла конфигурации, а автозапуск
    // регистрировался с явным `--config`. Если закрыть сервер до мастера, следующий запуск
    // по автозапуску завершался ошибкой «файл конфигурации не найден».
    #[test]
    fn clean_install_writes_default_config_for_explicit_autostart_path(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let sb = sandbox("fresh-create")?;
        let portable = DefaultPathEnv::default();
        load_config_for_run(&sb.config, false, &portable)?;
        assert!(AppConfig::create_default_if_missing(&sb.config)?);
        assert!(sb.config.is_file(), "файл конфигурации не создан");
        // Запуск по автозапуску — с явным путём.
        let cfg = load_config_for_run(&sb.config, true, &portable)?;
        assert_eq!(cfg.server.port, ServerConfig::default().port);
        // Существующий файл не перезаписывается.
        AppConfig::save_with(&sb.config, &cfg, |c| c.server.port = 1234)?;
        assert!(!AppConfig::create_default_if_missing(&sb.config)?);
        assert_eq!(AppConfig::load_or_default(&sb.config)?.server.port, 1234);
        Ok(())
    }
}

#[cfg(test)]
mod empty_config_tests {
    use super::*;

    // Ревью 22 п.2: пустой файл конфигурации (обнуление при потере питания) не принимается
    // молча как конфигурация по умолчанию — иначе сервер запустился бы без устройств и при
    // первом сохранении затёр бы файл.
    #[test]
    fn empty_config_file_is_an_error_not_defaults() -> std::result::Result<(), String> {
        let dir = std::env::temp_dir().join(format!("openkkm-empty-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join("openkkm.toml");
        for body in ["", "  \n\r\n\t"] {
            std::fs::write(&path, body).map_err(|e| e.to_string())?;
            let res = AppConfig::load_or_default(&path);
            let Err(e) = res else {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(format!("пустой файл {body:?} принят как конфигурация"));
            };
            let text = e.to_string();
            assert!(text.contains("пуст"), "непонятный текст ошибки: {text}");
        }
        // Отсутствующий файл — по-прежнему конфигурация по умолчанию.
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        assert!(AppConfig::load_or_default(&path).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}

#[cfg(test)]
mod save_with_tests {
    use super::*;

    fn temp_config(tag: &str) -> Result<PathBuf, std::io::Error> {
        let dir = std::env::temp_dir().join(format!(
            "openkkm-save-with-{tag}-{}-{}",
            std::process::id(),
            unique_tmp_suffix()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(dir.join(CONFIG_FILE_NAME))
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    // Ревью: сохранение сравнивало кандидата со снимком в памяти; если поле на диске
    // изменено извне (CLI включил auto_start), а сервер выставляет то же значение, что
    // было в памяти (false), поле пропускалось и на диске оставалось true.
    #[test]
    fn explicitly_set_field_is_written_even_if_memory_had_same_value(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let path = temp_config("explicit")?;
        let mut memory = AppConfig::default();
        memory.server.auto_start = false;
        let mut external = memory.clone();
        external.server.auto_start = true;
        external.server.auth_user = "из-cli".into();
        external.save(&path)?;

        let saved = AppConfig::save_with(&path, &memory, |c| c.server.auto_start = false)?;
        let on_disk = AppConfig::load_or_default(&path)?;
        cleanup(&path);
        assert!(!saved.server.auto_start);
        assert!(!on_disk.server.auto_start, "явно заданное поле не записано");
        assert_eq!(
            on_disk.server.auth_user, "из-cli",
            "внешнее изменение затёрто"
        );
        Ok(())
    }

    // Ревью: CLI и сервер сохраняли конфигурацию целиком из своих снимков и через общий
    // временный файл — параллельные изменения терялись. Чтение-изменение-запись под
    // межпроцессной блокировкой: сохраняются оба потока изменений.
    #[test]
    fn concurrent_writers_keep_both_changes() -> Result<(), Box<dyn std::error::Error>> {
        let path = temp_config("concurrent")?;
        AppConfig::default().save(&path)?;
        const N: usize = 40;
        let writer = |tag: &'static str| {
            let path = path.clone();
            std::thread::spawn(move || -> crate::Result<()> {
                for i in 0..N {
                    AppConfig::save_with(&path, &AppConfig::default(), |c| {
                        c.server.allowed_origins.push(format!("{tag}-{i}"));
                    })?;
                }
                Ok(())
            })
        };
        let a = writer("сервер");
        let b = writer("cli");
        let ra = a.join().map_err(|_| "поток сервера завершился аварийно")?;
        let rb = b.join().map_err(|_| "поток CLI завершился аварийно")?;
        let on_disk = AppConfig::load_or_default(&path);
        let leftovers = path
            .parent()
            .map(|d| {
                std::fs::read_dir(d)
                    .map(|it| {
                        it.filter_map(|e| e.ok())
                            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                            .count()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        cleanup(&path);
        ra?;
        rb?;
        let origins = on_disk?.server.allowed_origins;
        for tag in ["сервер", "cli"] {
            for i in 0..N {
                let item = format!("{tag}-{i}");
                assert!(origins.contains(&item), "потеряно изменение {item}");
            }
        }
        assert_eq!(leftovers, 0, "временные файлы остались");
        Ok(())
    }

    /// Ревью: файл блокировки создавался с правами по umask — под root с umask 0077 он
    /// получался `0600`, и служба под своим пользователем не могла его открыть (отказ
    /// сохранения настроек). Права `0644` задаются явно, владелец — как у конфигурации.
    #[cfg(unix)]
    #[test]
    fn lock_file_is_readable_despite_umask_and_owned_like_config(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::MetadataExt;
        const CHILD: &str = "OPENKKM_LOCK_UMASK_CHILD";
        if let Ok(path) = std::env::var(CHILD) {
            // Дочерний процесс под umask 0077: только создаёт блокировку.
            ConfigLock::acquire(Path::new(&path))?;
            return Ok(());
        }
        let path = temp_config("umask")?;
        std::fs::write(&path, "")?;
        // Под root конфигурация принадлежит службе (здесь — nobody): блокировка тоже.
        let owner = (std::fs::metadata(&path)?.uid() == 0).then_some(65534u32);
        if let Some(uid) = owner {
            std::os::unix::fs::chown(&path, Some(uid), Some(uid))?;
        }
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg("umask 077 && exec \"$0\" --exact config::save_with_tests::lock_file_is_readable_despite_umask_and_owned_like_config --test-threads=1 -q")
            .arg(std::env::current_exe()?)
            .env(CHILD, &path)
            .status()?;
        let meta = std::fs::metadata(path.with_added_extension("lock"));
        cleanup(&path);
        assert!(status.success(), "дочерний процесс: {status}");
        let meta = meta?;
        assert_eq!(meta.mode() & 0o777, 0o644, "права файла блокировки");
        if let Some(uid) = owner {
            assert_eq!(
                (meta.uid(), meta.gid()),
                (uid, uid),
                "владелец файла блокировки"
            );
        }
        Ok(())
    }

    #[test]
    fn busy_lock_times_out_with_error() -> Result<(), Box<dyn std::error::Error>> {
        let path = temp_config("busy")?;
        let held = ConfigLock::acquire(&path)?;
        let res = ConfigLock::acquire_with_timeout(&path, std::time::Duration::from_millis(100));
        drop(held);
        let again = ConfigLock::acquire(&path).map(drop);
        cleanup(&path);
        let Err(e) = res else {
            return Err("вторая блокировка получена, пока первая удерживается".into());
        };
        assert!(e.to_string().contains("занята другим процессом"), "{e}");
        again?;
        Ok(())
    }
}

#[cfg(test)]
mod atol_online_config_tests {
    use super::*;

    #[test]
    fn cloud_device_parses_without_transport() -> Result<(), Box<dyn std::error::Error>> {
        let raw = r#"
[[devices]]
num_device = 3
id_device = "cloud-1"
name = "АТОЛ Онлайн"
kind = "AtolOnline"

[devices.atol_online]
login = "shop-login"
password = "shop-pass"
group_code = "group-1"
inn = "5010051677"
payment_address = "shop.example.ru"
company_email = "shop@example.ru"
"#;
        let cfg: AppConfig = toml::from_str(raw)?;
        let dev = cfg.devices.first().ok_or("нет устройства")?;
        assert_eq!(dev.kind, DeviceKind::AtolOnline);
        assert!(matches!(dev.transport, TransportConfig::Virtual));
        assert!(dev.kind.is_fiscal() && dev.kind.is_cloud() && !dev.kind.is_acquiring());
        let s = dev.atol_online.as_ref().ok_or("нет настроек")?;
        assert_eq!(s.group_code, "group-1");
        // Тестовая среда по умолчанию выключена.
        assert!(!s.test_mode);
        assert_eq!(s.base_url(), ATOL_ONLINE_PROD_URL);
        assert_eq!(s.request_timeout_ms, 30_000);
        Ok(())
    }

    #[test]
    fn base_url_prefers_explicit_then_test_mode() {
        let mut s = AtolOnlineSettings {
            test_mode: true,
            ..Default::default()
        };
        assert_eq!(s.base_url(), ATOL_ONLINE_TEST_URL);
        s.api_url = "http://127.0.0.1:9999/possystem/v5/".into();
        assert_eq!(s.base_url(), "http://127.0.0.1:9999/possystem/v5");
    }

    #[test]
    fn api_url_requires_https_except_loopback() {
        let with = |url: &str| AtolOnlineSettings {
            api_url: url.into(),
            ..Default::default()
        };
        assert!(AtolOnlineSettings::default().checked_base_url().is_ok());
        for ok in [
            "https://online.atol.ru/possystem/v5",
            "http://127.0.0.1:9999/possystem/v5",
            "http://localhost:8080/v5",
            "http://[::1]:8080/v5",
        ] {
            assert!(with(ok).checked_base_url().is_ok(), "{ok}");
        }
        for bad in [
            "http://online.atol.ru/possystem/v5",
            "http://10.0.0.5/v5",
            "ftp://127.0.0.1/v5",
            "https://user:pass@online.atol.ru/v5",
            "not a url",
        ] {
            let err = with(bad).checked_base_url().err();
            assert!(
                err.as_ref()
                    .is_some_and(|e| e.to_string().contains("api_url")),
                "{bad}: {err:?}"
            );
        }
        assert_eq!(
            with("HTTPS://Online.ATOL.ru/possystem/v5/").normalized_base_url(),
            with("https://online.atol.ru/possystem/v5").normalized_base_url()
        );
    }

    #[test]
    fn debug_output_hides_credentials() {
        let s = AtolOnlineSettings {
            login: "LOGIN-SECRET".into(),
            password: "PASS-SECRET".into(),
            group_code: "GROUP-SECRET".into(),
            inn: "5010051677".into(),
            ..Default::default()
        };
        let text = format!("{s:?}");
        for secret in ["LOGIN-SECRET", "PASS-SECRET", "GROUP-SECRET", "5010051677"] {
            assert!(!text.contains(secret), "{secret} в {text}");
        }
    }
}

#[test]
fn legacy_telemetry_defaults_and_roundtrip() -> std::result::Result<(), Box<dyn std::error::Error>>
{
    let mut cfg: AppConfig = toml::from_str("[telemetry]\nenabled = true")?;
    assert!(!cfg.telemetry.verbose_diagnostics);
    assert!(cfg.telemetry.diagnostic_label.is_empty());
    cfg.telemetry.verbose_diagnostics = true;
    cfg.telemetry.diagnostic_label = "Тверь — Центральный рынок".into();
    let saved: AppConfig = toml::from_str(&toml::to_string(&cfg)?)?;
    assert!(saved.telemetry.verbose_diagnostics);
    assert_eq!(
        saved.telemetry.diagnostic_label,
        cfg.telemetry.diagnostic_label
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SbpProviderKind {
    #[default]
    Emulator,
    Raiffeisen,
    Tochka,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SbpConfig {
    pub enabled: bool,
    pub provider: SbpProviderKind,
    pub api_base_url: Option<String>,
    pub merchant_id: String,
    pub account_id: String,
    pub secret_token: String,
    pub qr_ttl_secs: u64,
    pub poll_interval_ms: u64,
    pub auto_print_qr: bool,
    pub allow_insecure_http: bool,
}
impl std::fmt::Debug for SbpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SbpConfig")
            .field("provider", &self.provider)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}
impl Default for SbpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: SbpProviderKind::Emulator,
            api_base_url: None,
            merchant_id: String::new(),
            account_id: String::new(),
            secret_token: String::new(),
            qr_ttl_secs: 300,
            poll_interval_ms: 1500,
            auto_print_qr: false,
            allow_insecure_http: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DreamkasConfig {
    pub comm_password: String,
    pub baud_rate: u32,
    pub cashier_name: Option<String>,
    pub cashier_inn: Option<String>,
}
impl Default for DreamkasConfig {
    fn default() -> Self {
        Self {
            comm_password: "PIRI".into(),
            baud_rate: 57600,
            cashier_name: None,
            cashier_inn: None,
        }
    }
}
