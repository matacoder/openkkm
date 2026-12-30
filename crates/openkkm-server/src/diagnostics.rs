//! Built-in 1-click host diagnostics and conflict auto-fixer for OpenKKM.
//!
//! Detects the real-world causes of `ATOL DTO10 код 3: Порт занят`, `COMx: Отказано в доступе`,
//! duplicate server instances, WatchDog respawners, DualConnector conflicts, and slot numbering
//! drift — and repairs them in 1 click (with clean UAC elevation on Windows when a system service
//! requires administrator privileges to stop/disable).

use crate::manager::DeviceManager;
use crate::port_conflict::{PortListeners, PortOwner, Resolution};
use openkkm_core::config::{DeviceKind, TransportConfig};
use openkkm_core::driver::DeviceHealth;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::Duration;
use sysinfo::{ProcessesToUpdate, System};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticFixAction {
    /// Action identifier consumed by `POST /api/diagnostics/fix`.
    pub action: String,
    /// Human-readable button caption (Russian).
    pub label: String,
    /// Optional target (Windows service name, numeric PID, COM port, or URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Whether this fix may trigger a Windows UAC administrator prompt.
    pub needs_admin: bool,
    /// Вопрос, который веб-панель задаёт перед выполнением (остановка чужой программы).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticCheck {
    pub id: String,
    pub title: String,
    /// `"ok"` | `"info"` | `"warn"` | `"error"`
    pub severity: String,
    pub details: String,
    pub recommendation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<DiagnosticFixAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsReport {
    pub overall: String,
    pub summary: String,
    pub fixable_count: usize,
    pub checked_at: String,
    pub checks: Vec<DiagnosticCheck>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiagnosticFixRequest {
    pub action: String,
    #[serde(default)]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticFixResponse {
    pub ok: bool,
    pub message: String,
    pub steps: Vec<String>,
    pub report: DiagnosticsReport,
}

#[derive(Debug, Clone)]
pub(crate) struct RunningProcessInfo {
    pub(crate) pid: u32,
    pub(crate) name: String,
    pub(crate) exe_path: String,
}

#[derive(Debug, Clone)]
pub(crate) struct WindowsServiceInfo {
    pub(crate) name: String,
    pub(crate) display_name: String,
    pub(crate) running: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConflictCategory {
    AtolWebServer,
    DualConnectorService,
    WatchDog,
    DuplicateOpenKkm,
}

pub(crate) fn classify_process_or_service(
    name: &str,
    display_or_cmd: &str,
) -> Option<ConflictCategory> {
    let n = name.to_ascii_lowercase();
    let d = display_or_cmd.to_ascii_lowercase();
    let combined = format!("{n} {d}");

    // Never match EoU (ATOL Ethernet-over-USB OFD bridge — required for OFD!)
    if combined.contains("eou") && !combined.contains("web") {
        return None;
    }

    if n.starts_with("openkkm") && !n.contains("addin") {
        return Some(ConflictCategory::DuplicateOpenKkm);
    }

    if combined.contains("web requests kkt")
        || combined.contains("webrequestskkt")
        || combined.contains("fptr10_web")
        || combined.contains("fptr10-web")
        || combined.contains("atolwebserver")
        || combined.contains("atol web")
        || combined.contains("atol_web")
    {
        return Some(ConflictCategory::AtolWebServer);
    }

    if combined.contains("dualconnector")
        || combined.contains("dual connector")
        || combined.contains("dcservice")
        || combined.contains("dc service")
        || combined.contains("dcproxy")
        || combined.contains("dc proxy")
        || combined.contains("dccontrol")
    {
        return Some(ConflictCategory::DualConnectorService);
    }

    let is_fiscal_watchdog_path = combined.contains("software watchdog")
        || combined.contains("softwarewatchdog")
        || combined.contains("atol")
        || combined.contains("kkt")
        || combined.contains("fiscal")
        || combined.contains("fptr");
    if is_fiscal_watchdog_path
        && (combined.contains("watchdog") || n == "watchdog.exe" || n == "softwarewatchdog.exe")
    {
        return Some(ConflictCategory::WatchDog);
    }

    None
}

/// Validate that a Windows service name contains only safe characters (prevents injection).
pub fn is_safe_service_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.'))
}

fn list_running_processes() -> Vec<RunningProcessInfo> {
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let my_pid = std::process::id();
    let mut out = Vec::new();
    for (pid, proc_info) in sys.processes() {
        let pid_u32 = pid.as_u32();
        if pid_u32 == my_pid {
            continue;
        }
        let name = proc_info.name().to_string_lossy().into_owned();
        let exe_str = proc_info
            .exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        out.push(RunningProcessInfo {
            pid: pid_u32,
            name,
            exe_path: exe_str,
        });
    }
    out
}

#[cfg(windows)]
pub(crate) fn list_running_windows_services() -> Vec<WindowsServiceInfo> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut cmd = std::process::Command::new(system32_exe("sc.exe"));
    cmd.args(["query", "type=", "service", "state=", "all"])
        .creation_flags(CREATE_NO_WINDOW);
    let Ok(out) = output_within(&mut cmd, SC_QUERY_LIMIT) else {
        return Vec::new();
    };
    let text = decode_windows_console(&out.stdout);
    parse_sc_query_output(&text)
}

#[cfg(not(windows))]
pub(crate) fn list_running_windows_services() -> Vec<WindowsServiceInfo> {
    Vec::new()
}

/// Предел ожидания `sc query` (без прав администратора).
#[cfg(windows)]
const SC_QUERY_LIMIT: Duration = Duration::from_secs(15);

/// Полный путь к программе из `%SystemRoot%\System32` (не зависит от `PATH`).
#[cfg(windows)]
pub(crate) fn system32_exe(name: &str) -> std::path::PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    std::path::Path::new(&root).join("System32").join(name)
}

/// Запас после срока `output_within`: ожидание завершения после `kill` и чтение вывода.
#[cfg_attr(not(windows), allow(dead_code))]
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

/// Выполнить дочерний процесс не дольше `limit` (плюс [`OUTPUT_GRACE`]) и собрать его
/// вывод. Если процесс не завершился вовремя, он принудительно завершается (`kill`) и
/// возвращается ошибка: ожидающий поток никогда не зависает (отмена `spawn_blocking`
/// процесс не завершает, поэтому срок соблюдается здесь).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn output_within(
    cmd: &mut std::process::Command,
    limit: Duration,
) -> Result<std::process::Output, String> {
    use std::io::Read;
    use std::process::Stdio;
    fn reader<R: Read + Send + 'static>(pipe: Option<R>) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            let _ = tx.send(buf);
        });
        rx
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Не удалось запустить процесс: {e}"))?;
    let out = reader(child.stdout.take());
    let err = reader(child.stderr.take());
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                // Ожидание после kill тоже ограничено: зависший процесс не держит поток.
                let grace = std::time::Instant::now() + OUTPUT_GRACE;
                while std::time::Instant::now() < grace {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                // Потоки чтения не ожидаются: канал мог унаследовать порождённый процесс.
                return Err(format!(
                    "Процесс не завершился за {} с и был остановлен",
                    limit.as_secs_f32().ceil()
                ));
            }
        }
    };
    // Чтение вывода ограничено тем же сроком (с небольшим запасом): канал мог унаследовать
    // порождённый процесс, который ещё жив, — тогда чтение до EOF не закончится.
    let read_until = deadline.max(std::time::Instant::now()) + OUTPUT_GRACE;
    let collect = |rx: &std::sync::mpsc::Receiver<Vec<u8>>| {
        rx.recv_timeout(read_until.saturating_duration_since(std::time::Instant::now()))
            .ok()
    };
    let (Some(stdout), Some(stderr)) = (collect(&out), collect(&err)) else {
        return Err(format!(
            "Вывод процесса не получен за {} с",
            limit.as_secs_f32().ceil()
        ));
    };
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(windows)]
fn decode_windows_console(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let (decoded, _, _) = encoding_rs::IBM866.decode(bytes);
    decoded.into_owned()
}

/// Parse `sc query` output (works for both English and Russian Windows locales).
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_sc_query_output(text: &str) -> Vec<WindowsServiceInfo> {
    let mut services = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_display = String::new();
    // Без строки состояния служба считается неработающей.
    let mut cur_running = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line
            .strip_prefix("SERVICE_NAME:")
            .or_else(|| line.strip_prefix("ИМЯ_СЛУЖБЫ:"))
        {
            if let Some(prev) = cur_name.take() {
                services.push(WindowsServiceInfo {
                    name: prev,
                    display_name: std::mem::take(&mut cur_display),
                    running: cur_running,
                });
            }
            cur_name = Some(rest.trim().to_string());
            cur_display.clear();
            cur_running = false;
        } else if let Some(rest) = line
            .strip_prefix("DISPLAY_NAME:")
            .or_else(|| line.strip_prefix("ОТОБРАЖАЕМОЕ_ИМЯ:"))
        {
            cur_display = rest.trim().to_string();
        } else if let Some(running) = sc_state_running(line) {
            cur_running = running;
        }
    }
    if let Some(prev) = cur_name {
        services.push(WindowsServiceInfo {
            name: prev,
            display_name: cur_display,
            running: cur_running,
        });
    }
    services
}

/// Строка состояния `sc query` (`STATE : 4  RUNNING`, `СОСТОЯНИЕ : 1  STOPPED`): код и имя
/// состояния выводятся одинаково во всех языках Windows. `Some(true)` — только `RUNNING`
/// (запуск, остановка и пауза — не «работает»).
#[cfg_attr(not(windows), allow(dead_code))]
fn sc_state_running(line: &str) -> Option<bool> {
    const STATES: [&str; 7] = [
        "STOPPED",
        "START_PENDING",
        "STOP_PENDING",
        "RUNNING",
        "CONTINUE_PENDING",
        "PAUSE_PENDING",
        "PAUSED",
    ];
    let (_, value) = line.split_once(':')?;
    let mut tokens = value.split_whitespace();
    let code: u32 = tokens.next()?.parse().ok()?;
    let state = tokens.next()?;
    STATES
        .contains(&state)
        .then_some(code == 4 && state == "RUNNING")
}

/// Classify a serial-port open error message (supports Russian and English Windows locales).
pub fn is_busy_serial_error_text(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    [
        "отказано в доступе",
        "access is denied",
        "permission denied",
        "используется другим процессом",
        "being used by another process",
        "sharing violation",
        "нарушение совместного доступа",
        "занят",
        "busy",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Probe a COM port non-destructively to detect foreign locks (`ERROR_ACCESS_DENIED` / sharing violation).
/// Acquires the in-process port guard first so diagnostics NEVER races OpenKKM's own device actors!
pub(crate) fn is_com_port_access_denied(port_name: &str) -> Option<String> {
    let canonical = openkkm_transport::serial::canonical_port_name(port_name);
    let _guard = openkkm_transport::serial::try_acquire_port_guard(&canonical)?;
    match serialport::new(&canonical, 115_200)
        .timeout(std::time::Duration::from_millis(200))
        .open()
    {
        Ok(port) => {
            drop(port);
            None
        }
        Err(e) => {
            let msg = e.to_string();
            let busy = e.kind() == serialport::ErrorKind::Io(std::io::ErrorKind::PermissionDenied)
                || is_busy_serial_error_text(&msg);
            busy.then_some(msg)
        }
    }
}

/// Run a full live diagnostics scan of conflicting services/processes, COM locks,
/// DualConnector 2.0 availability, slot layout, and offline hardware.
pub async fn run_diagnostics(manager: &DeviceManager) -> DiagnosticsReport {
    let scan = scan_host(manager, ComProbing::Active).await;
    report_from_scan(manager, &scan).await
}

/// Результат обхода компьютера: процессы, службы, DualConnector, занятые COM-порты и
/// владельцы HTTP-порта OpenKKM. Содержит сырые имена и пути — в телеметрию не передаётся
/// (см. [`crate::diag_snapshot`], где из него строится обезличенный снимок).
pub(crate) struct HostScan {
    pub(crate) procs: Vec<RunningProcessInfo>,
    pub(crate) services: Vec<WindowsServiceInfo>,
    pub(crate) dc_port: u16,
    pub(crate) dc_listening: bool,
    pub(crate) locked_ports: Vec<(String, String)>,
    pub(crate) port_owners: Vec<(u16, PortListeners)>,
    pub(crate) configured_serial: Vec<String>,
}

fn uses_dualconnector(cfg: &openkkm_core::config::AppConfig) -> bool {
    cfg.devices.iter().any(|d| {
        d.enabled
            && d.kind == DeviceKind::InpasSmartSale
            && matches!(
                d.transport,
                TransportConfig::Http { .. } | TransportConfig::DualConnectorDll { .. }
            )
    })
}

/// Проверка COM-порта: открывает порт и возвращает причину отказа, если он занят.
pub(crate) type ComProbe = fn(&str) -> Option<String>;

/// Открывать ли COM-порты при обходе.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComProbing {
    /// Ручная диагностика: порты устройств открываются для проверки.
    Active,
    /// Автоматический снимок телеметрии: ни один COM-порт не открывается (порт может
    /// в этот момент захватывать драйвер, не использующий общую блокировку портов).
    Off,
}

/// Обход компьютера (в блокирующей задаче).
pub(crate) async fn scan_host(manager: &DeviceManager, probing: ComProbing) -> HostScan {
    let probe: Option<ComProbe> = (probing == ComProbing::Active).then(|| manager.com_probe());
    let cfg = manager.config_snapshot().await;
    let uses_connector = uses_dualconnector(&cfg);
    let busy_online = manager.busy_online_endpoints();

    let http_ports = diagnostic_ports(cfg.server.port, cfg.server.https_port);
    let (procs, services, dc_port, dc_listening, locked_ports, port_owners, configured_serial) =
        tokio::task::spawn_blocking(move || {
            let procs = list_running_processes();
            let services = list_running_windows_services();
            let dc_port = openkkm_driver_inpas::dualconnector::detect_local_dualconnector_port();
            let dc_listening =
                openkkm_driver_inpas::dualconnector::is_local_dualconnector_listening(dc_port);

            let mut ports_to_check = HashSet::new();
            for dev in &cfg.devices {
                if !dev.enabled {
                    continue;
                }
                if let TransportConfig::Serial { port, .. } = &dev.transport {
                    let c = openkkm_transport::serial::canonical_port_name(port);
                    if !busy_online.contains(&format!("serial://{c}")) {
                        ports_to_check.insert(c);
                    }
                }
            }
            let atol_usb_online = busy_online.contains("usb://atol");
            for cand in openkkm_discovery::usb::enumerate_serial_candidates() {
                // Skip ATOL's own USB-COM ports (fiscal + EoU OFD) when ATOL UsbAuto is already Online!
                if atol_usb_online && cand.hint == openkkm_discovery::usb::UsbVendorHint::Atol {
                    continue;
                }
                if uses_connector
                    && cand.hint == openkkm_discovery::usb::UsbVendorHint::InpasTerminal
                {
                    continue;
                }
                if matches!(
                    cand.hint,
                    openkkm_discovery::usb::UsbVendorHint::Atol
                        | openkkm_discovery::usb::UsbVendorHint::InpasTerminal
                ) {
                    let c = openkkm_transport::serial::canonical_port_name(&cand.port_name);
                    if !busy_online.contains(&format!("serial://{c}")) {
                        ports_to_check.insert(c);
                    }
                }
            }

            let mut locked = Vec::new();
            let mut sorted_ports: Vec<String> = ports_to_check.into_iter().collect();
            sorted_ports.sort();
            for port in sorted_ports {
                let Some(probe) = probe else {
                    break;
                };
                if let Some(reason) = probe(&port) {
                    locked.push((port, reason));
                }
            }

            let port_owners: Vec<(u16, PortListeners)> = http_ports
                .iter()
                .map(|p| (*p, crate::port_conflict::find_port_owners(*p)))
                .collect();
            let configured_serial = configured_serial_devices(&cfg.devices);

            (
                procs,
                services,
                dc_port,
                dc_listening,
                locked,
                port_owners,
                configured_serial,
            )
        })
        .await
        .unwrap_or_else(|_| {
            (
                Vec::new(),
                Vec::new(),
                9015,
                false,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        });
    HostScan {
        procs,
        services,
        dc_port,
        dc_listening,
        locked_ports,
        port_owners,
        configured_serial,
    }
}

/// Отчёт диагностики по результату обхода.
pub(crate) async fn report_from_scan(
    manager: &DeviceManager,
    scan: &HostScan,
) -> DiagnosticsReport {
    let cfg = manager.config_snapshot().await;
    let uses_connector = uses_dualconnector(&cfg);
    let snaps = manager.snapshots();
    let record_path = crate::port_conflict::record_path(&cfg.server.data_dir);
    let HostScan {
        procs,
        services,
        dc_port,
        dc_listening,
        locked_ports,
        port_owners,
        configured_serial,
    } = scan;
    let (dc_port, dc_listening) = (*dc_port, *dc_listening);

    let mut checks = Vec::new();

    // 1. Detect conflicting Windows services (ATOL Web-Server, DualConnector, WatchDog)
    let cfg_now = manager.config_snapshot().await;
    let dc_dll_path = openkkm_driver_inpas::dualconnector_dll::find_installed_dualconnector_dll();
    let inpas_uses_dc = uses_connector;
    let mut seen_services = HashSet::new();
    for svc in services {
        let Some(cat) = classify_process_or_service(&svc.name, &svc.display_name) else {
            continue;
        };
        if !seen_services.insert(svc.name.to_ascii_lowercase()) {
            continue;
        }
        if cat == ConflictCategory::DualConnectorService && inpas_uses_dc {
            if !svc.running || !dc_listening {
                checks.push(DiagnosticCheck {
                    id: format!("dc-used-{}", svc.name),
                    title: "Служба DualConnector используется терминалом".into(),
                    severity: "warn".into(),
                    details: if svc.running {
                        format!("HTTP-порт {dc_port} не отвечает.")
                    } else {
                        "Служба остановлена.".into()
                    },
                    recommendation: "Проверьте работу службы банка и повторите проверку связи."
                        .into(),
                    fix: None,
                });
            }
            continue;
        }
        if !svc.running {
            continue;
        }
        let (id, title, details, rec, label) = match cat {
            ConflictCategory::AtolWebServer => (
                format!("svc-atol-web-{}", svc.name),
                format!("Конфликт: служба АТОЛ Web-сервер ({})", svc.display_name),
                format!(
                    "Активна служба «{}» ({}). Она монопольно захватывает USB/COM-порт кассы АТОЛ, вызывая ошибку «код 3: Порт занят».",
                    svc.display_name, svc.name
                ),
                "Остановите и отключите автозапуск этой службы — OpenKKM работает с ДТО 10 напрямую.".to_string(),
                "Остановить и отключить службу",
            ),
            ConflictCategory::DualConnectorService => {
                if dc_listening {
                    (
                        format!("svc-dc-{}", svc.name),
                        format!("Запущена служба INPAS DualConnector ({})", svc.display_name),
                        format!(
                            "Служба «{}» ({}) активна и держит COM-порт терминала, при этом её HTTP-шлюз слушает http://127.0.0.1:{dc_port}.",
                            svc.display_name, svc.name
                        ),
                        format!("Либо переключите INPAS в OpenKKM на http://127.0.0.1:{dc_port} (хост-прокси), либо остановите службу для прямой работы по COM."),
                        "Остановить и отключить службу",
                    )
                } else {
                    (
                        format!("svc-dc-{}", svc.name),
                        format!("Конфликт: служба INPAS DualConnector ({})", svc.display_name),
                        format!(
                            "Служба «{}» ({}) активна и может монопольно занимать COM-порт терминала (вызывая «Отказано в доступе»), при этом порт {dc_port} не отвечает.",
                            svc.display_name, svc.name
                        ),
                        "Остановите службу DualConnector, чтобы освободить COM-порт для OpenKKM.".to_string(),
                        "Остановить и отключить службу",
                    )
                }
            }
            ConflictCategory::WatchDog => (
                format!("svc-watchdog-{}", svc.name),
                format!("Сторожевая служба WatchDog ({})", svc.display_name),
                format!(
                    "Служба «{}» ({}) автоматически перезапускает сторонние кассовые процессы, которые снова занимают ККТ и COM-порты.",
                    svc.display_name, svc.name
                ),
                "Остановите и отключите WatchDog, чтобы сторонний софт не перехватывал порты обратно.".to_string(),
                "Остановить и отключить службу",
            ),
            ConflictCategory::DuplicateOpenKkm => continue,
        };
        let severity = if cat == ConflictCategory::DualConnectorService && dc_listening {
            "warn"
        } else {
            "error"
        };
        checks.push(DiagnosticCheck {
            id,
            title,
            severity: severity.to_string(),
            details,
            recommendation: rec,
            fix: is_safe_service_name(&svc.name).then(|| DiagnosticFixAction {
                action: "stop_service".to_string(),
                label: label.to_string(),
                target: Some(svc.name.clone()),
                needs_admin: true,
                confirm: None,
            }),
        });
    }

    // 2. Detect conflicting processes (extra openkkm-server, WEB Requests KKT, Software WatchDog, DualConnector)
    let mut java_procs = Vec::new();
    for p in procs {
        let low = p.name.to_ascii_lowercase();
        if low.starts_with("java") || low.contains("openjdk") {
            java_procs.push(format!("{} (PID {})", p.name, p.pid));
        }
        let Some(cat) = classify_process_or_service(&p.name, &p.exe_path) else {
            continue;
        };
        // Do not flag INPAS DualConnector companion processes (DC PosGUI.exe / DC Service) as conflicts
        // when DualConnector.dll or DualConnector HTTP is installed/used by OpenKKM!
        if cat == ConflictCategory::DualConnectorService && (dc_dll_path.is_some() || inpas_uses_dc)
        {
            continue;
        }
        let (title, details, rec, label, needs_admin) = match cat {
            ConflictCategory::DuplicateOpenKkm => (
                format!("Обнаружена вторая копия OpenKKM ({}, PID {})", p.name, p.pid),
                "Две запущенные копии OpenKKM одновременно делят одни и те же COM/USB порты ККТ и терминала.".to_string(),
                "Завершите лишнюю копию OpenKKM и переподключите оборудование.".to_string(),
                "Завершить лишнюю копию",
                false,
            ),
            ConflictCategory::AtolWebServer => (
                format!("Конфликтный процесс АТОЛ Web-сервер ({}, PID {})", p.name, p.pid),
                "Процесс WEB Requests KKT удерживает кассу АТОЛ и мешает OpenKKM открыть USB/COM.".to_string(),
                "Завершите процесс (и отключите его службу, если она установлена).".to_string(),
                "Завершить процесс",
                true,
            ),
            ConflictCategory::DualConnectorService => (
                format!("Процесс INPAS DualConnector ({}, PID {})", p.name, p.pid),
                "Процесс DualConnector может монопольно удерживать COM-порт банковского терминала.".to_string(),
                "Завершите процесс для прямого доступа по COM или переключите INPAS на DualConnector HTTP.".to_string(),
                "Завершить процесс",
                true,
            ),
            ConflictCategory::WatchDog => (
                format!("Сторожевой процесс WatchDog ({}, PID {})", p.name, p.pid),
                if p.exe_path.is_empty() {
                    "Сторожевой процесс может автоматически перезапускать сторонний кассовый сервер.".to_string()
                } else {
                    format!(
                        "Сторожевой процесс кассового ПО ({}) может автоматически перезапускать сторонний кассовый сервер.",
                        p.exe_path
                    )
                },
                "Завершите WatchDog перед остановкой конфликтующих процессов.".to_string(),
                "Завершить WatchDog",
                true,
            ),
        };
        let severity = if cat == ConflictCategory::DualConnectorService && dc_listening {
            "warn"
        } else {
            "error"
        };
        checks.push(DiagnosticCheck {
            id: format!("proc-{}", p.pid),
            title,
            severity: severity.to_string(),
            details,
            recommendation: rec,
            fix: Some(DiagnosticFixAction {
                action: "kill_process".to_string(),
                label: label.to_string(),
                target: Some(p.pid.to_string()),
                needs_admin,
                confirm: None,
            }),
        });
    }

    // 3. DualConnector (HTTP 2.0 or installed DualConnector.dll) switch suggestion
    let has_offline_serial_inpas = cfg_now.devices.iter().any(|d| {
        d.enabled
            && d.kind == DeviceKind::InpasSmartSale
            && matches!(d.transport, TransportConfig::Serial { .. })
            && snaps
                .iter()
                .find(|s| s.num_device == d.num_device)
                .map(|s| s.health != DeviceHealth::Online)
                .unwrap_or(true)
    });
    if dc_listening && has_offline_serial_inpas {
        checks.push(DiagnosticCheck {
            id: "dc-http-switch".to_string(),
            title: format!("Доступен хост-прокси INPAS DualConnector 2.0 (127.0.0.1:{dc_port})"),
            severity: "warn".to_string(),
            details: format!(
                "Прямой COM-порт INPAS сейчас недоступен, но на компьютере активна служба DualConnector 2.0 на http://127.0.0.1:{dc_port}."
            ),
            recommendation: "Переключите терминал INPAS в OpenKKM на транспорт DualConnector 2.0 HTTP в 1 клик.".to_string(),
            fix: Some(DiagnosticFixAction {
                action: "switch_inpas_dualconnector".to_string(),
                label: format!("Переключить на 127.0.0.1:{dc_port}"),
                target: Some(format!("http://127.0.0.1:{dc_port}")),
                needs_admin: false,
                confirm: None,
            }),
        });
    } else if let Some(ref dll_p) = dc_dll_path {
        for d in cfg_now.devices.iter().filter(|d| {
            d.enabled
                && d.kind == DeviceKind::InpasSmartSale
                && matches!(d.transport, TransportConfig::Serial { .. })
        }) {
            checks.push(DiagnosticCheck {
                id: format!("dc-dll-switch-{}",d.num_device),
                title: "На ПК установлен INPAS DualConnector.dll — переключите слот с COM-порта".to_string(),
                severity: "warn".to_string(),
                details: format!(
                    "Обнаружен официальный ПО-модуль INPAS ({}), но терминал в OpenKKM сейчас настроен напрямую на COM-порт (без хост-прокси банка).",
                    dll_p.display()
                ),
                recommendation: "Переключите слот INPAS на DualConnector.dll в 1 клик — OpenKKM освободит COM-порт и будет работать через установленное ПО банка автоматически.".to_string(),
                fix: Some(DiagnosticFixAction {
                    action: "switch_inpas_dc_dll".to_string(),
                    label: format!("Переключить №{} на DualConnector.dll",d.num_device),
                    target: Some(d.num_device.to_string()),
                    needs_admin: false,
                    confirm: None,
                }),
            });
        }
    }

    // Служебные порты не мешают работающей кассе и терминалу.
    let owners = port_owner_checks(port_owners, locked_ports, configured_serial);
    let ready = owners.is_empty()
        && hardware_ready(&cfg_now.devices, |num| {
            snaps.iter().find(|s| s.num_device == num).map(|s| s.health)
        });
    for (port, reason) in locked_ports {
        checks.push(busy_com_check(
            port,
            reason,
            configured_serial,
            ready,
            &java_procs,
        ));
    }
    checks.extend(owners);

    // 5. Slot numbering check (sole KKT != 1 or sole acquiring != 2)
    let fiscal_nums: Vec<u32> = cfg_now
        .devices
        .iter()
        .filter(|d| d.enabled && d.kind.is_fiscal() && d.kind != DeviceKind::KktEmulator)
        .map(|d| d.num_device)
        .collect();
    let acq_nums: Vec<u32> = cfg_now
        .devices
        .iter()
        .filter(|d| d.enabled && d.kind.is_acquiring() && d.kind != DeviceKind::GateEmulator)
        .map(|d| d.num_device)
        .collect();
    let needs_slot_norm = (fiscal_nums.len() == 1 && fiscal_nums[0] != 1)
        || (acq_nums.len() == 1 && acq_nums[0] != 2);
    if needs_slot_norm {
        checks.push(DiagnosticCheck {
            id: "slot-numbering".to_string(),
            title: "Нестандартная нумерация слотов оборудования".to_string(),
            severity: "warn".to_string(),
            details: format!(
                "Текущие слоты: ККТ={fiscal_nums:?}, Эквайринг={acq_nums:?}. Большинство учётных систем ожидают ККТ на №1 и эквайринг на №2."
            ),
            recommendation: "Нажмите «Привести к №1 / №2», чтобы выровнять номера слотов (авто-fallback в v0.6.3+ также подстраховывает, но штатные №1/№2 надёжнее).".to_string(),
            fix: Some(DiagnosticFixAction {
                action: "normalize_slots".to_string(),
                label: "Привести слоты к №1 / №2".to_string(),
                target: None,
                needs_admin: false,
                confirm: None,
            }),
        });
    }

    // 6. Offline configured devices
    let offline_devs: Vec<String> = snaps
        .iter()
        .filter(|s| s.health == DeviceHealth::Offline)
        .map(|s| {
            format!(
                "№{} {} ({})",
                s.num_device,
                s.name,
                s.last_error.as_deref().unwrap_or("нет связи")
            )
        })
        .collect();
    if !offline_devs.is_empty() {
        checks.push(DiagnosticCheck {
            id: "offline-devices".to_string(),
            title: format!("Оффлайн-устройств: {}", offline_devs.len()),
            severity: "warn".to_string(),
            details: offline_devs.join("; "),
            recommendation:
                "После устранения конфликтов портов нажмите «Переподключить все устройства»."
                    .to_string(),
            fix: Some(DiagnosticFixAction {
                action: "reconnect_all".to_string(),
                label: "Переподключить все устройства".to_string(),
                target: None,
                needs_admin: false,
                confirm: None,
            }),
        });
    }

    // If zero issues found, return a clean green report!
    if checks.is_empty() {
        checks.push(DiagnosticCheck {
            id: "all-clear".to_string(),
            title: "Конфликтов служб, процессов и COM-портов не обнаружено".to_string(),
            severity: "ok".to_string(),
            details: format!(
                "Активных устройств: {}. Конфликтующих служб АТОЛ Web-сервера, WatchDog, лишних копий OpenKKM и заблокированных COM-портов нет.",
                snaps.iter().filter(|s| s.health == DeviceHealth::Online).count()
            ),
            recommendation: "Всё готово к работе. Если оборудование только что подключили — нажмите «Найти оборудование».".to_string(),
            fix: None,
        });
    }

    // Отключённое OpenKKM по просьбе пользователя можно вернуть.
    if let Some(path) = &record_path {
        match crate::port_conflict::DisabledRecord::load(path) {
            Ok(rec) if !rec.entries.is_empty() => checks.push(disabled_programs_check(&rec)),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "Список отключённых программ не прочитан"),
        }
    }

    // Службы, отключённые установщиком Linux, возвращает только он (нужны права root).
    // Список лежит в каталоге root (/var/lib/openkkm-installer), а не в каталоге данных
    // службы: прежнее место (каталог данных) не читается — его мог подменить пользователь
    // службы.
    if !cfg!(windows) {
        let list = std::path::Path::new(crate::port_conflict::LINUX_INSTALLER_STATE_DIR)
            .join(crate::port_conflict::LINUX_CONFLICTS_FILE);
        if let Ok(text) = std::fs::read_to_string(&list) {
            let units = crate::port_conflict::parse_linux_conflicts_list(&text);
            if !units.is_empty() {
                checks.push(DiagnosticCheck {
                    id: "disabled-programs".to_string(),
                    title: "Службы, отключённые установщиком OpenKKM".to_string(),
                    severity: "ok".to_string(),
                    details: format!(
                        "При установке остановлены и отключены службы, занимавшие порт OpenKKM: {}.",
                        units.join(", ")
                    ),
                    recommendation: "Вернуть их: sudo sh install.sh --restore-conflicting (для \
                                     установки пакетом — sudo sh /usr/lib/openkkm/install.sh \
                                     --restore-conflicting). Они снова займут порт — сначала \
                                     укажите OpenKKM другой порт (server.port)."
                        .to_string(),
                    fix: None,
                });
            }
        }
    }

    let err_count = checks.iter().filter(|c| c.severity == "error").count();
    let warn_count = checks.iter().filter(|c| c.severity == "warn").count();
    let fixable_count = checks
        .iter()
        .filter(|c| c.severity != "ok" && c.fix.is_some())
        .count();

    let (overall, summary) = if err_count > 0 {
        (
            "error".to_string(),
            format!("Найдено проблем: {err_count} (предупреждений: {warn_count}) — можно починить в 1 клик"),
        )
    } else if warn_count > 0 {
        (
            "warn".to_string(),
            format!("Есть предупреждений: {warn_count} — рекомендуем применить автопочинку"),
        )
    } else {
        (
            "ok".to_string(),
            "Конфликтов не обнаружено — касса и терминал готовы к работе".to_string(),
        )
    };

    DiagnosticsReport {
        overall,
        summary,
        fixable_count,
        checked_at: chrono::Utc::now().to_rfc3339(),
        checks,
    }
}

fn hardware_ready(
    devices: &[openkkm_core::config::DeviceConfig],
    health: impl Fn(u32) -> Option<DeviceHealth>,
) -> bool {
    let mut found = false;
    for device in devices.iter().filter(|d| {
        d.enabled && !matches!(d.kind, DeviceKind::KktEmulator | DeviceKind::GateEmulator)
    }) {
        let connected = match health(device.num_device) {
            Some(status) => status == DeviceHealth::Online,
            None => matches!(
                device.transport,
                TransportConfig::UsbAuto | TransportConfig::DualConnectorDll { .. }
            ),
        };
        if !connected {
            return false;
        }
        found = true;
    }
    found
}

fn busy_com_check(
    port: &str,
    reason: &str,
    configured_serial: &[String],
    ready: bool,
    java_procs: &[String],
) -> DiagnosticCheck {
    let configured = configured_serial
        .iter()
        .any(|p| p.eq_ignore_ascii_case(port));
    if !configured && ready {
        return DiagnosticCheck {
            id: format!("busy-com-{port}"),
            title: format!("Порт {port} используется другой программой (информация)"),
            severity: "info".into(),
            details: format!("Windows сообщает, что {port} уже открыт — часто это служебный порт АТОЛ EoU (обмен с ОФД), сканер штрихкодов или уже подключённая касса."),
            recommendation: "Если ваши касса и терминал найдены, освобождать этот порт не нужно.".into(),
            fix: None,
        };
    }
    let java_hint = if !java_procs.is_empty() {
        format!(
            " Также в системе запущены Java-процессы: {} (часто это служба DualConnector / EoU / УТМ).",
            java_procs.join(", ")
        )
    } else {
        String::new()
    };
    DiagnosticCheck {
        id: format!("busy-com-{port}"),
        title: format!("Порт {port} занят другим процессом"),
        severity: if configured { "error" } else { "warn" }.to_string(),
        details: format!(
            "Windows не даёт открыть {port}: {reason}.{java_hint}"
        ),
        recommendation: "Проверьте, какая программа открыла порт, в Мониторе ресурсов Windows (ЦП → Связанные дескрипторы → USBSER). Если порт нужен кассе, закройте эту программу и нажмите «Проверить и переподключить».".to_string(),
        fix: Some(DiagnosticFixAction {
            action: "reconnect_all".to_string(),
            label: "Проверить и переподключить".to_string(),
            target: Some(port.to_string()),
            needs_admin: false,
            confirm: None,
        }),
    }
}

/// Последовательные порты настроенных устройств (на Linux — с раскрытием ссылок
/// `/dev/serial/by-id/…`), для сравнения с портами, открытыми владельцем HTTP-порта.
fn configured_serial_devices(devices: &[openkkm_core::config::DeviceConfig]) -> Vec<String> {
    let mut out = Vec::new();
    for dev in devices.iter().filter(|d| d.enabled) {
        if let TransportConfig::Serial { port, .. } = &dev.transport {
            let c = openkkm_transport::serial::canonical_port_name(port);
            let real = std::fs::canonicalize(&c)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| c.clone());
            for v in [c, real] {
                if !out.contains(&v) {
                    out.push(v);
                }
            }
        }
    }
    out
}

fn diagnostic_ports(port: u16, https_port: Option<u16>) -> Vec<u16> {
    let mut ports = vec![port];
    ports.extend(https_port.filter(|p| *p != port));
    // При первом запуске HTTPS ещё может быть не настроен.
    if port == 5893 && !ports.contains(&5894) {
        ports.push(5894);
    }
    ports
}

fn port_owner_checks(
    port_owners: &[(u16, PortListeners)],
    locked_ports: &[(String, String)],
    configured_serial: &[String],
) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();
    let mut grouped = std::collections::BTreeMap::new();
    for (port, listeners) in port_owners {
        for owner in &listeners.owners {
            let resolution = crate::port_conflict::decide(owner);
            if resolution == Resolution::OpenKkm {
                continue;
            }
            let (_, _, ports) = grouped
                .entry(owner.pid)
                .or_insert_with(|| (owner, resolution, Vec::new()));
            if !ports.contains(port) {
                ports.push(*port);
            }
        }
        if listeners.unidentified
            && listeners
                .owners
                .iter()
                .all(|o| crate::port_conflict::decide(o) == Resolution::OpenKkm)
        {
            checks.push(DiagnosticCheck {
                id: format!("port-owner-{port}-unknown"),
                title: format!("Порт HTTP {port} слушает ещё одна программа"),
                severity: "warn".to_string(),
                details: format!(
                    "Кроме OpenKKM порт {port} слушает процесс, который OpenKKM определить не может (нет прав)."
                ),
                recommendation: format!(
                    "Посмотрите владельца от администратора: sudo ss -ltnp | grep :{port} (Linux) или netstat -ano | findstr :{port} (Windows)."
                ),
                fix: None,
            });
        }
    }

    for (owner, resolution, ports) in grouped.into_values() {
        checks.push(port_owner_check(
            &ports,
            owner,
            &resolution,
            locked_ports,
            configured_serial,
        ));
    }
    checks
}

/// Проверка «Порт HTTP занят другой программой».
fn port_owner_check(
    ports: &[u16],
    owner: &PortOwner,
    resolution: &Resolution,
    locked_com: &[(String, String)],
    configured_serial: &[String],
) -> DiagnosticCheck {
    let port = ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let noun = if ports.len() == 1 {
        "Порт"
    } else {
        "Порты"
    };
    let who = crate::port_conflict::describe(owner);
    let mut details = format!(
        "{noun} {port} слушает программа {who}. Она мешает работе OpenKKM: учётная система может \
         обращаться к ней вместо OpenKKM, а после перезапуска OpenKKM не сможет занять порт."
    );
    let held: Vec<&str> = owner
        .serial_devices
        .iter()
        .filter(|d| configured_serial.iter().any(|c| c == *d))
        .map(String::as_str)
        .collect();
    if !held.is_empty() {
        details.push_str(&format!(
            " Эта же программа держит порт настроенного устройства: {}.",
            held.join(", ")
        ));
    } else if !locked_com.is_empty() {
        let ports: Vec<&str> = locked_com.iter().map(|(p, _)| p.as_str()).collect();
        details.push_str(&format!(
            " Заняты и порты устройств ({}) — вероятно, их держит эта же программа.",
            ports.join(", ")
        ));
    }
    let confirm = format!(
        "{noun} {port} слушает программа {who}. Она мешает работе OpenKKM.\n\nOpenKKM покажет на экране этого компьютера окно подтверждения с точным списком \
         изменений (служба, записи автозапуска, ярлыки) и выполнит их только после ответа «Да» \
         в нём. Вернуть: «Диагностика» → «Вернуть отключённую программу»."
    );
    let action = |label: &str| DiagnosticFixAction {
        action: "stop_port_owner".to_string(),
        label: label.to_string(),
        target: Some(owner.pid.to_string()),
        needs_admin: true,
        confirm: Some(confirm.clone()),
    };
    let (recommendation, fix) = match resolution {
        Resolution::StopService(svc) => (
            format!(
                "Остановите службу «{}» и отключите её автозапуск (потребуется подтверждение \
                 администратора) или укажите OpenKKM другой порт (server.port).",
                svc.display_name
            ),
            Some(action("Остановить службу и отключить автозапуск")),
        ),
        Resolution::TerminateProcess => (
            "Завершите программу и уберите её из автозапуска или укажите OpenKKM другой порт \
             (server.port)."
                .to_string(),
            Some(action("Завершить программу и отключить автозапуск")),
        ),
        Resolution::InfoOnly(why) => (
            format!(
                "OpenKKM не останавливает её сам: {why}. Либо укажите OpenKKM другой порт (server.port)."
            ),
            None,
        ),
        Resolution::OpenKkm => (
            "Укажите OpenKKM другой порт (server.port).".to_string(),
            None,
        ),
    };
    DiagnosticCheck {
        id: format!("port-owner-{}-{}", ports[0], owner.pid),
        title: if ports.len() == 1 {
            format!("Порт HTTP {port} занят другой программой")
        } else {
            format!("Порты HTTP {port} слушает {who}")
        },
        severity: "error".to_string(),
        details,
        recommendation,
        fix,
    }
}

/// Проверка «OpenKKM отключил программы» с кнопкой возврата.
fn disabled_programs_check(rec: &crate::port_conflict::DisabledRecord) -> DiagnosticCheck {
    let list: Vec<String> = rec
        .entries
        .iter()
        .map(crate::port_conflict::DisabledEntry::describe)
        .collect();
    DiagnosticCheck {
        id: "disabled-programs".to_string(),
        title: "Программы, отключённые OpenKKM".to_string(),
        severity: "ok".to_string(),
        details: format!(
            "По вашему подтверждению OpenKKM остановил и отключил: {}.",
            list.join("; ")
        ),
        recommendation: "Если программа снова нужна, верните её. Она опять займёт порт, поэтому \
                         сначала укажите OpenKKM другой порт (server.port)."
            .to_string(),
        fix: Some(DiagnosticFixAction {
            action: "restore_disabled_programs".to_string(),
            label: "Вернуть отключённую программу".to_string(),
            target: None,
            needs_admin: cfg!(windows),
            confirm: Some(
                "Вернуть автозапуск и запустить отключённые программы? Они снова займут порт \
                 OpenKKM, если он не изменён. OpenKKM покажет на экране этого компьютера окно \
                 подтверждения со списком возвращаемого."
                    .to_string(),
            ),
        }),
    }
}

/// Apply a safe, validated 1-click fix (with automatic UAC elevation on Windows if needed),
/// then re-run diagnostics and return the refreshed report.
pub async fn apply_diagnostic_fix(
    manager: &DeviceManager,
    req: DiagnosticFixRequest,
) -> DiagnosticFixResponse {
    let mut steps = Vec::new();
    let mut ok = true;

    match req.action.as_str() {
        "stop_service" => {
            let svc = req.target.unwrap_or_default();
            if !is_safe_service_name(&svc)
                || !run_diagnostics(manager)
                    .await
                    .checks
                    .iter()
                    .filter_map(|c| c.fix.as_ref())
                    .any(|f| f.action == "stop_service" && f.target.as_deref() == Some(&svc))
            {
                ok = false;
                steps.push("Некорректное имя службы Windows".to_string());
            } else {
                let svc_clone = svc.clone();
                let res = tokio::task::spawn_blocking(move || {
                    stop_and_disable_windows_services(&[svc_clone])
                })
                .await
                .unwrap_or_else(|e| Err(format!("Ошибка выполнения: {e}")));
                match res {
                    Ok(msg) => steps.push(msg),
                    Err(e) => {
                        ok = false;
                        steps.push(e);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let (re_ok, re_tot) = manager.reconnect_all_devices().await;
                steps.push(format!("Онлайн после переподключения: {re_ok} из {re_tot}"));
            }
        }
        "kill_process" => {
            let pid_opt = req
                .target
                .as_deref()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .filter(|&pid| pid > 0 && pid != std::process::id());
            let Some(pid) = pid_opt else {
                ok = false;
                steps.push("Некорректный PID процесса".to_string());
                let report = run_diagnostics(manager).await;
                return DiagnosticFixResponse {
                    ok,
                    message: steps.join("; "),
                    steps,
                    report,
                };
            };
            let allowed = run_diagnostics(manager)
                .await
                .checks
                .iter()
                .filter_map(|c| c.fix.as_ref())
                .any(|f| {
                    f.action == "kill_process"
                        && f.target.as_deref().and_then(|v| v.parse::<u32>().ok()) == Some(pid)
                });
            if !allowed {
                ok = false;
                steps.push(format!(
                    "Процесс PID {pid} уже завершён или не относится к конфликтующим"
                ));
            } else {
                let res = tokio::task::spawn_blocking(move || kill_windows_pids(&[pid]))
                    .await
                    .unwrap_or_else(|e| Err(format!("Ошибка завершения процесса: {e}")));
                match res {
                    Ok(msg) => steps.push(msg),
                    Err(e) => {
                        ok = false;
                        steps.push(e);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let (re_ok, re_tot) = manager.reconnect_all_devices().await;
                steps.push(format!("Онлайн после переподключения: {re_ok} из {re_tot}"));
            }
        }
        "switch_inpas_dualconnector" => {
            let dc_port = openkkm_driver_inpas::dualconnector::detect_local_dualconnector_port();
            let url = req
                .target
                .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                .unwrap_or_else(|| format!("http://127.0.0.1:{dc_port}"));
            match manager
                .switch_inpas_to_dualconnector_http(url.clone())
                .await
            {
                Ok(num) => steps.push(format!(
                    "Терминал INPAS №{num} переключён на хост-прокси DualConnector ({url})"
                )),
                Err(e) => {
                    ok = false;
                    steps.push(format!("Не удалось переключить INPAS: {e}"));
                }
            }
        }
        "switch_inpas_dc_dll" => {
            match manager
                .switch_inpas_to_dualconnector_dll(
                    req.target.and_then(|t| t.parse().ok()).unwrap_or_default(),
                )
                .await
            {
                Ok(num) => steps.push(format!(
                    "Терминал INPAS №{num} переключён на установленный DualConnector.dll"
                )),
                Err(e) => {
                    ok = false;
                    steps.push(format!(
                        "Не удалось переключить INPAS на DualConnector.dll: {e}"
                    ));
                }
            }
        }
        "stop_port_owner" => {
            let pid = req
                .target
                .as_deref()
                .and_then(|s| s.trim().parse::<u32>().ok());
            let cfg = manager.config_snapshot().await;
            let record = crate::port_conflict::record_path(&cfg.server.data_dir);
            let ports = diagnostic_ports(cfg.server.port, cfg.server.https_port);
            let res = tokio::task::spawn_blocking(move || {
                let Some(pid) = pid else {
                    return Err("Некорректный PID процесса".to_string());
                };
                // Запрос веб-панели или другого клиента API — не согласие пользователя:
                // сервер сам показывает окно подтверждения на экране этого компьютера с
                // точным процессом и списком изменений и действует только после «Да».
                crate::port_conflict::stop_port_owner_confirmed(&ports, pid, record.as_deref())
            })
            .await
            .unwrap_or_else(|e| Err(format!("Ошибка выполнения: {e}")));
            match res {
                Ok(msg) => {
                    steps.push(msg);
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    let (re_ok, re_tot) = manager.reconnect_all_devices().await;
                    steps.push(format!("Онлайн после переподключения: {re_ok} из {re_tot}"));
                }
                Err(e) => {
                    ok = false;
                    steps.push(e);
                }
            }
        }
        "restore_disabled_programs" => {
            let cfg = manager.config_snapshot().await;
            let res = match crate::port_conflict::record_path(&cfg.server.data_dir) {
                Some(path) => tokio::task::spawn_blocking(move || {
                    crate::port_conflict::restore_all_confirmed(&path)
                })
                .await
                .unwrap_or_else(|e| Err(format!("Ошибка выполнения: {e}"))),
                None => Err("Каталог данных не задан".to_string()),
            };
            match res {
                Ok(msg) => steps.push(msg),
                Err(e) => {
                    ok = false;
                    steps.push(e);
                }
            }
        }
        "normalize_slots" => {
            let moved = manager.normalize_standard_slots().await;
            steps.push(if moved == 0 {
                "Слоты уже в порядке (ККТ=№1, Эквайринг=№2)".to_string()
            } else {
                format!("Выровнено слотов: {moved} (ККТ=№1, Эквайринг=№2)")
            });
        }
        "reconnect_all" => {
            let (re_ok, re_tot) = manager.reconnect_all_devices().await;
            if re_ok < re_tot {
                ok = false;
            }
            steps.push(format!("Онлайн после переподключения: {re_ok} из {re_tot}"));
        }
        "fix_all" => {
            let pre = run_diagnostics(manager).await;
            let mut svcs_to_stop = Vec::new();
            let mut pids_to_kill = Vec::new();
            let mut want_dc_switch: Option<String> = None;

            let mut want_norm_slots = false;

            for c in &pre.checks {
                let Some(fix) = &c.fix else { continue };
                match fix.action.as_str() {
                    // Only stop services marked as hard errors (do not stop DualConnector if DC HTTP is healthy!)
                    "stop_service" if c.severity == "error" => {
                        if let Some(ref s) = fix.target {
                            if is_safe_service_name(s) && !svcs_to_stop.contains(s) {
                                svcs_to_stop.push(s.clone());
                            }
                        }
                    }
                    "kill_process" if c.severity == "error" => {
                        if let Some(pid) = fix.target.as_deref().and_then(|s| s.parse::<u32>().ok())
                        {
                            if !pids_to_kill.contains(&pid) {
                                pids_to_kill.push(pid);
                            }
                        }
                    }
                    "switch_inpas_dualconnector" => {
                        want_dc_switch = fix.target.clone();
                    }
                    "normalize_slots" => {
                        want_norm_slots = true;
                    }
                    _ => {}
                }
            }

            if !svcs_to_stop.is_empty() || !pids_to_kill.is_empty() {
                let svcs_c = svcs_to_stop.clone();
                let pids_c = pids_to_kill.clone();
                let res = tokio::task::spawn_blocking(move || {
                    stop_services_and_pids_batched(&svcs_c, &pids_c)
                })
                .await
                .unwrap_or_else(|e| Err(format!("Ошибка пакетной починки: {e}")));
                match res {
                    Ok(msg) => steps.push(msg),
                    Err(e) => {
                        ok = false;
                        steps.push(e);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            }

            if let Some(url) = want_dc_switch {
                if let Ok(num) = manager
                    .switch_inpas_to_dualconnector_http(url.clone())
                    .await
                {
                    steps.push(format!("INPAS №{num} переключён на DualConnector ({url})"));
                }
            }
            if want_norm_slots {
                let moved = manager.normalize_standard_slots().await;
                if moved > 0 {
                    steps.push(format!("Выровнено слотов: {moved} (ККТ=№1, Эквайринг=№2)"));
                }
            }

            let (re_ok, re_tot) = manager.reconnect_all_devices().await;
            if re_ok < re_tot {
                ok = false;
            }
            steps.push(format!("Онлайн после переподключения: {re_ok} из {re_tot}"));
        }
        other => {
            ok = false;
            steps.push(format!("Неизвестное действие починки: {other}"));
        }
    }

    let report = run_diagnostics(manager).await;
    let message = if steps.is_empty() {
        "Диагностика обновлена".to_string()
    } else {
        steps.join(" · ")
    };
    manager
        .audit()
        .log_system("INFO", &format!("Диагностика/починка: {message}"));

    DiagnosticFixResponse {
        ok,
        message,
        steps,
        report,
    }
}

#[cfg(windows)]
fn stop_and_disable_windows_services(services: &[String]) -> std::result::Result<String, String> {
    stop_services_and_pids_batched(services, &[])
}

#[cfg(not(windows))]
fn stop_and_disable_windows_services(_services: &[String]) -> std::result::Result<String, String> {
    Err("Управление службами Windows доступно только в Windows".to_string())
}

#[cfg(windows)]
fn kill_windows_pids(pids: &[u32]) -> std::result::Result<String, String> {
    stop_services_and_pids_batched(&[], pids)
}

#[cfg(not(windows))]
fn kill_windows_pids(_pids: &[u32]) -> std::result::Result<String, String> {
    Err("Автоматическое завершение конфликтующих процессов поддерживается в Windows".to_string())
}

#[cfg(any(windows, test))]
fn detect_conflicting_services(services: &[WindowsServiceInfo]) -> HashSet<String> {
    services
        .iter()
        .filter(|s| {
            s.running
                && is_safe_service_name(&s.name)
                && matches!(
                    classify_process_or_service(&s.name, &s.display_name),
                    Some(
                        ConflictCategory::AtolWebServer
                            | ConflictCategory::DualConnectorService
                            | ConflictCategory::WatchDog
                    )
                )
        })
        .map(|s| s.name.to_ascii_lowercase())
        .collect()
}

#[cfg(any(windows, test))]
fn needs_elevation(code: Option<i32>, svc: &str) -> std::result::Result<bool, String> {
    match code {
        Some(0) => Ok(false),
        Some(5) => Ok(true),
        _ => Err(format!("Ошибка sc.exe для службы «{svc}», код {code:?}")),
    }
}

#[cfg(windows)]
fn wait_stopped(name: &str) -> std::result::Result<(), String> {
    use windows_service::{
        service::{ServiceAccess, ServiceState},
        service_manager::{ServiceManager, ServiceManagerAccess},
    };
    let service = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service(name, ServiceAccess::QUERY_STATUS))
        .map_err(|e| format!("Ошибка доступа к службе «{name}»: {e}"))?;
    for _ in 0..40 {
        if service
            .query_status()
            .map_err(|e| format!("Ошибка проверки службы «{name}»: {e}"))?
            .current_state
            == ServiceState::Stopped
        {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    Err(format!("Служба «{name}» не остановилась за 6 секунд"))
}

/// Stop/disable validated services and terminate validated PIDs.
/// Tries silently first (`CREATE_NO_WINDOW`); if Windows denies access (needs elevation),
/// invokes ONE single UAC-elevated PowerShell script so the user clicks "Да" at most once.
#[cfg(windows)]
fn stop_services_and_pids_batched(
    services: &[String],
    pids: &[u32],
) -> std::result::Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut need_uac_services = Vec::new();
    let mut need_uac_pids = Vec::new();
    let mut done_notes = Vec::new();

    let allowed = detect_conflicting_services(&list_running_windows_services());
    if let Some(svc) = services
        .iter()
        .find(|s| !allowed.contains(&s.to_ascii_lowercase()))
    {
        return Err(format!(
            "Служба «{svc}» не входит в актуальный список кассовых конфликтов"
        ));
    }
    for svc in services {
        let run = |args: &[&str]| {
            let out = std::process::Command::new("sc.exe")
                .args(args)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| format!("Не удалось выполнить sc.exe: {e}"))?;
            needs_elevation(out.status.code(), svc)
        };
        if run(&["stop", svc])? {
            need_uac_services.push(svc.clone());
            continue;
        }
        wait_stopped(svc)?;
        if run(&["config", svc, "start=", "disabled"])? {
            need_uac_services.push(svc.clone());
        } else {
            done_notes.push(format!("служба «{svc}» остановлена и отключена"));
        }
    }

    // Процессы служб останавливаем исключительно через SCM, включая пакетное исправление.
    let stop_process = |pid: u32| {
        format!(
            r#"
$p = Get-Process -Id {pid} -ErrorAction SilentlyContinue
if ($p) {{
    $null = $p.Handle
    if (Get-CimInstance Win32_Service -Filter 'ProcessId = {pid}' -ErrorAction Stop) {{
        throw 'PID {pid}: остановите службу через SCM'
    }}
    $p.Kill()
    if (-not $p.WaitForExit(3000)) {{ throw 'PID {pid}: процесс не завершился' }}
}}
"#
        )
    };
    for &pid in pids {
        if !list_running_processes()
            .iter()
            .any(|p| p.pid == pid && classify_process_or_service(&p.name, &p.exe_path).is_some())
        {
            continue;
        }
        let code = format!("$ErrorActionPreference = 'Stop'\n{}", stop_process(pid));
        let ok_kill = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &code])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .is_ok_and(|o| o.status.success());
        if ok_kill {
            done_notes.push(format!("процесс PID {pid} завершён"));
        } else {
            need_uac_pids.push(pid);
        }
    }

    if !need_uac_services.is_empty() || !need_uac_pids.is_empty() {
        let stamp = uuid::Uuid::new_v4();
        let done_path = std::env::temp_dir().join(format!("openkkm-fix-{stamp}.done"));

        let mut script = String::from("$ErrorActionPreference = 'Stop'\ntry {\n");
        for svc in &need_uac_services {
            script.push_str(&format!(
                r#"
$s = Get-Service -Name '{svc}'
if ($s.Status -ne 'Stopped') {{
    sc.exe stop '{svc}' | Out-Null
    if ($LASTEXITCODE -ne 0) {{ throw 'Ошибка остановки службы {svc}: ' + $LASTEXITCODE }}
    $s.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(6))
}}
$s.Refresh()
if ($s.Status -ne 'Stopped') {{ throw 'Служба {svc} не остановлена' }}
sc.exe config '{svc}' start= disabled | Out-Null
if ($LASTEXITCODE -ne 0) {{ throw 'Ошибка отключения службы {svc}: ' + $LASTEXITCODE }}
"#
            ));
        }
        for &pid in &need_uac_pids {
            script.push_str(&stop_process(pid));
        }
        script.push_str(&format!(
            r#"
$result = 'OK'
}} catch {{ $result = 'ERR: ' + $_.Exception.Message }}
[IO.File]::WriteAllText('{}', $result)
"#,
            done_path.display().to_string().replace('\'', "''")
        ));
        // Скрипт передаётся повышенному процессу в командной строке (-EncodedCommand), а не
        // файлом во временном каталоге: файл, записанный процессом средней целостности, можно
        // подменить до подтверждения UAC.
        let params = elevated_powershell_params(&script).ok_or_else(|| {
            "Слишком много конфликтующих служб и процессов для одной команды — остановите часть из них вручную в services.msc и повторите."
                .to_string()
        })?;

        let launched = launch_elevated_powershell(&params);
        if !launched {
            let _ = std::fs::remove_file(&done_path);
            return Err(
                "Запрос прав администратора (UAC) был отклонён — службы не остановлены. Подтвердите окно UAC («Да») или остановите службу вручную в services.msc."
                    .to_string(),
            );
        }

        let mut result = None;
        let timeout = 15 + need_uac_services.len() * 6 + need_uac_pids.len() * 3;
        for _ in 0..timeout * 10 {
            if let Ok(status) = std::fs::read_to_string(&done_path) {
                if !status.is_empty() {
                    result = Some(status);
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = std::fs::remove_file(&done_path);

        if let Some(status) = result {
            if status.trim() != "OK" {
                return Err(format!("Ошибка исправления: {status}"));
            }
            if !need_uac_services.is_empty() {
                done_notes.push(format!(
                    "службы ({}) остановлены и отключены от имени администратора",
                    need_uac_services.join(", ")
                ));
            }
            if !need_uac_pids.is_empty() {
                done_notes.push(format!(
                    "процессы PID {:?} завершены от имени администратора",
                    need_uac_pids
                ));
            }
        } else {
            return Err(
                "Истёк тайм-аут ожидания выполнения починки от имени администратора — проверьте, что окно UAC подтверждено, и нажмите «Проверить снова»."
                    .to_string(),
            );
        }
    }

    if done_notes.is_empty() {
        Ok("Конфликтующие процессы уже остановлены".to_string())
    } else {
        Ok(done_notes.join("; "))
    }
}

/// Launch PowerShell with UAC elevation directly via Win32 `ShellExecuteW("runas", ...)`,
/// bringing the Windows UAC dialog cleanly to the foreground without flashing a console window.
#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn launch_elevated_powershell(params: &str) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let verb = to_wide("runas");
    let file = to_wide("powershell.exe");
    let params = to_wide(params);

    let res = unsafe {
        ShellExecuteW(
            0,
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            SW_HIDE,
        )
    };
    res > 32
}

#[cfg(not(windows))]
fn stop_services_and_pids_batched(
    _services: &[String],
    _pids: &[u32],
) -> std::result::Result<String, String> {
    Err("Автоматическая остановка служб поддерживается только в Windows".to_string())
}

/// Предел длины командной строки Windows (`CreateProcess`: 32 767 символов) с запасом.
const MAX_ELEVATED_COMMAND_LINE: usize = 32_000;

/// Кодирование скрипта для `powershell.exe -EncodedCommand` (base64 от UTF-16LE).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn encode_powershell_command(script: &str) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Параметры для повышенного PowerShell; `None`, если команда не помещается в лимит.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn elevated_powershell_params(script: &str) -> Option<String> {
    let params = format!(
        "-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand {}",
        encode_powershell_command(script)
    );
    (params.len() + "powershell.exe ".len() <= MAX_ELEVATED_COMMAND_LINE).then_some(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_com_with_usb_and_dll_is_informational() {
        let mut devices = openkkm_core::config::AppConfig::default().devices;
        devices[0].kind = DeviceKind::Atol5;
        devices[0].transport = TransportConfig::UsbAuto;
        devices[1].kind = DeviceKind::InpasSmartSale;
        devices[1].transport = TransportConfig::DualConnectorDll {
            dll_path: None,
            timeout_ms: 5000,
        };
        let ready = hardware_ready(&devices, |_| Some(DeviceHealth::Online));
        let check = busy_com_check(
            "COM3",
            "Занят",
            &configured_serial_devices(&devices),
            ready,
            &[],
        );
        assert_eq!(check.severity, "info");
        assert!(check.fix.is_none());
    }

    #[test]
    fn offline_configured_com_is_error() {
        let mut devices = openkkm_core::config::AppConfig::default().devices;
        devices[0].kind = DeviceKind::Atol5;
        devices[0].transport = TransportConfig::Serial {
            port: "com5".into(),
            baud_rate: 115200,
            timeout_ms: 5000,
        };
        let ready = hardware_ready(&devices, |_| Some(DeviceHealth::Offline));
        assert!(!ready);
        let check = busy_com_check(
            "com5",
            "Занят",
            &configured_serial_devices(&devices),
            ready,
            &[],
        );
        assert_eq!(check.severity, "error");
        assert!(check.fix.is_some());
    }

    #[test]
    fn emulators_do_not_hide_a_busy_port() {
        let devices = openkkm_core::config::AppConfig::default().devices;
        let ready = hardware_ready(&devices, |_| Some(DeviceHealth::Online));
        let check = busy_com_check("COM3", "Занят", &[], ready, &[]);
        assert_eq!(check.severity, "warn");
        assert!(check.fix.is_some());
    }

    fn foreign_owner() -> PortOwner {
        PortOwner {
            pid: 4321,
            name: "cash-http.exe".into(),
            exe_path: Some(r"C:\Program Files\Vendor\cash-http.exe".into()),
            services: vec![crate::port_conflict::ServiceRef {
                name: "VendorHttp".into(),
                display_name: "Касса HTTP".into(),
            }],
            serial_devices: vec!["/dev/ttyACM0".into()],
            ..Default::default()
        }
    }

    #[test]
    fn one_owner_for_both_default_ports() {
        assert_eq!(diagnostic_ports(5893, None), [5893, 5894]);
        assert_eq!(diagnostic_ports(5893, Some(5894)), [5893, 5894]);
        assert_eq!(diagnostic_ports(5893, Some(8443)), [5893, 8443, 5894]);
        assert_eq!(diagnostic_ports(8080, None), [8080]);
        let listeners = [5893, 5894].map(|port| {
            (
                port,
                PortListeners {
                    owners: vec![foreign_owner()],
                    unidentified: false,
                },
            )
        });
        let checks = port_owner_checks(&listeners, &[], &[]);
        assert_eq!(checks.len(), 1);
        assert!(checks[0].title.contains("5893, 5894"));
        assert_eq!(checks[0].id, "port-owner-5893-4321");
    }

    #[test]
    fn port_owner_check_offers_stop_with_confirmation() {
        let o = foreign_owner();
        let r = Resolution::StopService(o.services[0].clone());
        let c = port_owner_check(&[5893], &o, &r, &[("COM3".into(), "занят".into())], &[]);
        assert_eq!(c.title, "Порт HTTP 5893 занят другой программой");
        assert_eq!(c.severity, "error");
        assert!(c.details.contains("«cash-http.exe»"));
        assert!(c.details.contains("служба «Касса HTTP» (VendorHttp)"));
        assert!(c.details.contains("COM3"), "{}", c.details);
        let fix = c
            .fix
            .as_ref()
            .map(|f| (f.action.as_str(), f.target.as_deref(), f.confirm.is_some()));
        assert_eq!(fix, Some(("stop_port_owner", Some("4321"), true)));
    }

    #[test]
    fn port_owner_check_names_held_device_port_and_gives_no_fix_for_info_only() {
        let o = foreign_owner();
        let r = Resolution::InfoOnly("так нельзя".into());
        let c = port_owner_check(&[5893], &o, &r, &[], &["/dev/ttyACM0".into()]);
        assert!(c
            .details
            .contains("держит порт настроенного устройства: /dev/ttyACM0"));
        assert!(c.recommendation.contains("так нельзя"));
        assert!(c.fix.is_none());
    }

    #[test]
    fn disabled_programs_check_offers_restore() {
        let rec = crate::port_conflict::DisabledRecord {
            entries: vec![crate::port_conflict::DisabledEntry::WindowsService {
                name: "VendorHttp".into(),
                display_name: "Касса HTTP".into(),
                previous_start: "auto".into(),
            }],
        };
        let c = disabled_programs_check(&rec);
        assert_eq!(c.severity, "ok");
        assert!(c.details.contains("Касса HTTP"));
        let fix = c
            .fix
            .as_ref()
            .map(|f| (f.action.as_str(), f.label.as_str()));
        assert_eq!(
            fix,
            Some(("restore_disabled_programs", "Вернуть отключённую программу"))
        );
    }

    #[test]
    fn elevated_script_is_passed_inline_not_via_temp_file() -> Result<(), Box<dyn std::error::Error>>
    {
        use base64::Engine;
        let script = "$ErrorActionPreference = 'Stop'\nsc.exe stop 'Служба' | Out-Null\n";
        let params = elevated_powershell_params(script).ok_or("не поместилось")?;
        assert!(params.contains("-EncodedCommand "));
        assert!(!params.contains("-File"));
        assert!(!params.contains(".ps1"));
        let b64 = params.rsplit(' ').next().ok_or("нет base64")?;
        let raw = base64::engine::general_purpose::STANDARD.decode(b64)?;
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(String::from_utf16(&units)?, script);
        // Слишком длинный скрипт не обрезается молча — вызывающий получает отказ.
        assert!(elevated_powershell_params(&"x".repeat(20_000)).is_none());
        Ok(())
    }

    #[test]
    fn only_running_conflicts_can_be_stopped() {
        let services = ["Spooler", "OpenKKM", "AtolWebServer", "DualConnector"].map(|name| {
            WindowsServiceInfo {
                name: name.into(),
                display_name: String::new(),
                running: name != "DualConnector",
            }
        });
        assert_eq!(
            detect_conflicting_services(&services),
            HashSet::from(["atolwebserver".to_string()])
        );
        assert_eq!(needs_elevation(Some(5), "test"), Ok(true));
        assert_eq!(needs_elevation(Some(0), "test"), Ok(false));
        assert!(needs_elevation(Some(1060), "test").is_err());
        assert!(needs_elevation(None, "test").is_err());
    }

    #[test]
    fn classifies_conflicting_services_and_ignores_eou() {
        assert_eq!(
            classify_process_or_service("fptr10_web_server.exe", "WEB Requests KKT (32 бита)"),
            Some(ConflictCategory::AtolWebServer)
        );
        assert_eq!(
            classify_process_or_service("DualConnectorService", "INPAS Dual Connector Service"),
            Some(ConflictCategory::DualConnectorService)
        );
        assert_eq!(
            classify_process_or_service("WatchDog.exe", "Software WatchDog"),
            Some(ConflictCategory::WatchDog)
        );
        assert_eq!(
            classify_process_or_service("openkkm-server-windows-x86_64.exe", ""),
            Some(ConflictCategory::DuplicateOpenKkm)
        );
        // EoU is required for ATOL OFD over USB — must NEVER be flagged as a conflict!
        assert_eq!(
            classify_process_or_service("EoU.exe", "ATOL Ethernet over USB"),
            None
        );
        assert_eq!(classify_process_or_service("notepad.exe", "Блокнот"), None);
    }

    #[test]
    fn validates_safe_windows_service_names() {
        assert!(is_safe_service_name("AtolWebServer"));
        assert!(is_safe_service_name("WEB Requests KKT"));
        assert!(is_safe_service_name("DualConnector.Service_2"));
        assert!(!is_safe_service_name(""));
        assert!(!is_safe_service_name("foo; rm -rf /"));
        assert!(!is_safe_service_name("foo' && calc"));
    }

    #[test]
    fn parses_russian_and_english_sc_query_output() {
        let sample = "\
ИМЯ_СЛУЖБЫ: AtolWebServer
ОТОБРАЖАЕМОЕ_ИМЯ: WEB Requests KKT
        ТИП               : 10  WIN32_OWN_PROCESS
        СОСТОЯНИЕ         : 4  RUNNING

SERVICE_NAME: DualConnectorService
DISPLAY_NAME: INPAS Dual Connector Service
        STATE             : 4  RUNNING
";
        let svcs = parse_sc_query_output(sample);
        assert_eq!(svcs.len(), 2);
        assert_eq!(svcs[0].name, "AtolWebServer");
        assert_eq!(svcs[0].display_name, "WEB Requests KKT");
        assert!(svcs[0].running);
        assert_eq!(svcs[1].name, "DualConnectorService");
        assert_eq!(svcs[1].display_name, "INPAS Dual Connector Service");
        assert!(svcs[1].running);
    }

    #[test]
    fn stopped_and_pending_services_are_not_running() {
        let sample = "\
SERVICE_NAME: DCService
DISPLAY_NAME: Dual Connector Service RUNNING
        TYPE               : 10  WIN32_OWN_PROCESS
        STATE              : 1  STOPPED
        WIN32_EXIT_CODE    : 0  (0x0)

ИМЯ_СЛУЖБЫ: Pending
ОТОБРАЖАЕМОЕ_ИМЯ: Запускается
        СОСТОЯНИЕ         : 2  START_PENDING

SERVICE_NAME: NoState
DISPLAY_NAME: Без строки состояния
";
        let svcs = parse_sc_query_output(sample);
        assert_eq!(svcs.len(), 3);
        assert!(svcs.iter().all(|s| !s.running), "{svcs:?}");
        assert_eq!(sc_state_running("STATE : 4  RUNNING"), Some(true));
        assert_eq!(sc_state_running("WIN32_EXIT_CODE : 0  (0x0)"), None);
    }

    /// Дочерний процесс, превысивший срок, завершается принудительно.
    #[cfg(windows)]
    #[test]
    fn child_process_over_limit_is_killed() {
        use std::os::windows::process::CommandExt;
        let started = std::time::Instant::now();
        let mut cmd = std::process::Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep 30",
        ])
        .creation_flags(0x0800_0000);
        let res = output_within(&mut cmd, Duration::from_millis(700));
        assert!(
            res.as_ref().is_err_and(|e| e.contains("остановлен")),
            "{res:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));

        let mut quick = std::process::Command::new(system32_exe("cmd.exe"));
        quick.args(["/C", "echo ok"]).creation_flags(0x0800_0000);
        let out = output_within(&mut quick, Duration::from_secs(20));
        assert!(
            out.is_ok_and(
                |o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("ok")
            )
        );
    }

    #[test]
    fn detects_russian_and_english_access_denied_messages() {
        assert!(is_busy_serial_error_text("Отказано в доступе."));
        assert!(is_busy_serial_error_text("Access is denied. (os error 5)"));
        assert!(is_busy_serial_error_text(
            "Процесс не может получить доступ к файлу, так как этот файл используется другим процессом."
        ));
        assert!(!is_busy_serial_error_text(
            "Не удаётся найти указанный файл."
        ));
    }
}
