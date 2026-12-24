use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub discovery: DiscoveryConfig,
    pub telemetry: TelemetryConfig,
    pub updater: UpdateConfig,
    pub permit_regim: PermitRegimConfig,
    pub devices: Vec<DeviceConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            discovery: DiscoveryConfig::default(),
            telemetry: TelemetryConfig::default(),
            updater: UpdateConfig::default(),
            permit_regim: PermitRegimConfig::default(),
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
                    shtrih: None,
                    inpas: None,
                    sberbank: None,
                    scale: None,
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
                    shtrih: None,
                    inpas: None,
                    sberbank: None,
                    scale: None,
                },
            ],
        }
    }
}

/// Anonymous opt-out error reporting & observability configuration.
/// Never collects PII (INN, card numbers, emails, phones, receipt items, or amounts).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetryConfig {
    /// Enabled by default; users can opt out here, in Web UI, or via `OPENKKM_TELEMETRY=0`.
    pub enabled: bool,
    /// Collector ingestion endpoint (e.g. `https://openkkm.mtkv.ru/api/v1/events`).
    pub endpoint: String,
    /// Random anonymous installation UUID (not tied to hardware or user identity).
    pub instance_id: Option<String>,
    /// Send an anonymous "alive" heartbeat (version + OS) every 15 minutes. On by default.
    pub send_heartbeat: bool,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint: "https://openkkm.mtkv.ru/api/v1/events".to_string(),
            instance_id: None,
            send_heartbeat: true,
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
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_apply: false,
            auto_apply_only_when_shift_closed: true,
            github_repo: "matacoder/openkkm".to_string(),
            check_interval_hours: 6,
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
    /// Optional CORS origin allowlist (empty = allow any origin for local ease of use).
    pub allowed_origins: Vec<String>,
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
    InpasSmartSale,
    SberbankPilot,
    Scale,
    BarcodeScanner,
    KktEmulator,
    GateEmulator,
}

impl DeviceKind {
    pub fn kkm_type_device(&self) -> &'static str {
        match self {
            DeviceKind::Atol5 | DeviceKind::ShtrihM | DeviceKind::KktEmulator => {
                "Фискальный регистратор"
            }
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
            DeviceKind::ShtrihM => "ShtrihM",
            DeviceKind::InpasSmartSale => "GateINPAS",
            DeviceKind::SberbankPilot => "GateSberbank",
            DeviceKind::Scale => "Scale",
            DeviceKind::BarcodeScanner => "BarCode",
            DeviceKind::KktEmulator => "KktEmulator",
            DeviceKind::GateEmulator => "GateEmulator",
        }
    }

    pub fn is_fiscal(&self) -> bool {
        matches!(
            self,
            DeviceKind::Atol5 | DeviceKind::ShtrihM | DeviceKind::KktEmulator
        )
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
    pub transport: TransportConfig,
    #[serde(default)]
    pub atol: Option<AtolDeviceSettings>,
    #[serde(default)]
    pub shtrih: Option<ShtrihDeviceSettings>,
    #[serde(default)]
    pub inpas: Option<InpasDeviceSettings>,
    #[serde(default)]
    pub sberbank: Option<SberbankDeviceSettings>,
    #[serde(default)]
    pub scale: Option<ScaleDeviceSettings>,
}

fn default_true() -> bool {
    true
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
        #[serde(default = "default_http_timeout")]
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
            command_timeout_ms: 60_000,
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
            command_timeout_ms: 60_000,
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
        toml::from_str(&raw).map_err(|e| {
            crate::OpenKkmError::Storage(format!("Ошибка парсинга конфига {}: {e}", path.display()))
        })
    }

    pub fn save(&self, path: &Path) -> crate::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    crate::OpenKkmError::Storage(format!("Не удалось создать каталог конфига: {e}"))
                })?;
            }
        }
        let body = toml::to_string_pretty(self).map_err(|e| {
            crate::OpenKkmError::Storage(format!("Ошибка сериализации конфига: {e}"))
        })?;
        let tmp_path = path.with_extension("toml.tmp");
        std::fs::write(&tmp_path, body).map_err(|e| {
            crate::OpenKkmError::Storage(format!("Ошибка записи временного конфига: {e}"))
        })?;
        std::fs::rename(&tmp_path, path)
            .map_err(|e| crate::OpenKkmError::Storage(format!("Ошибка сохранения конфига: {e}")))?;
        Ok(())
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
