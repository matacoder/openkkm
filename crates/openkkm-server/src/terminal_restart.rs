//! Перезапуск связи с банковским терминалом из Web UI (Windows).
//!
//! Последовательность: проверить, что на терминале нет операции, закрыть своё соединение
//! (COM-порт, библиотеку терминала), одним запросом UAC перезапустить службу
//! DualConnector (если терминал работает через неё на этом компьютере) и USB-устройство
//! COM-порта терминала (`pnputil /restart-device`, Windows 10 2004 и новее; ключ `/reboot`
//! не передаётся никогда), затем переподключиться и проверить связь (`DeviceTest`).
//!
//! Перезапуск не меняет денежное состояние: признак обязательной сверки у драйвера
//! сохраняется. Встроенные (не USB) порты не перезапускаются.

use crate::manager::DeviceManager;
use openkkm_core::config::{DeviceConfig, DeviceKind, TransportConfig};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;

/// Шаг перезапуска для ответа API и Web UI.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RestartStep {
    pub name: String,
    pub result: String,
    pub ok: bool,
}

impl RestartStep {
    fn new(name: impl Into<String>, ok: bool, result: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            result: result.into(),
            ok,
        }
    }
}

/// Почему перезапуск не начат (определяет код ответа HTTP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartRefusal {
    /// Не Windows.
    Unsupported,
    NotFound,
    /// Устройство не банковский терминал.
    NotTerminal,
    /// На терминале идёт операция или перезапуск уже выполняется.
    Busy,
}

/// Итог перезапуска связи.
#[derive(Debug, Clone, Serialize)]
pub struct RestartReport {
    pub ok: bool,
    pub steps: Vec<RestartStep>,
    pub link_ok: bool,
    pub message: String,
    #[serde(skip)]
    pub refusal: Option<RestartRefusal>,
}

impl RestartReport {
    fn refused(
        refusal: RestartRefusal,
        message: impl Into<String>,
        steps: Vec<RestartStep>,
    ) -> Self {
        Self {
            ok: false,
            steps,
            link_ok: false,
            message: message.into(),
            refusal: Some(refusal),
        }
    }
}

/// Устройство класса «Порты (COM и LPT)» из списка PnP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortDevice {
    pub instance_id: String,
    /// `PortName` из параметров устройства в реестре (может быть пустым).
    pub port_name: String,
    pub friendly_name: String,
}

/// USB-устройство COM-порта для перезапуска.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsbTarget {
    pub port: String,
    pub instance_id: String,
}

/// Что перезапускать (значения уже проверены).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RestartPlan {
    pub service: Option<String>,
    pub usb: Option<UsbTarget>,
}

/// Окружение перезапуска (подменяется в тестах; повышение прав в тестах не выполняется).
pub(crate) trait RestartHost: Send + Sync {
    /// `Err` с текстом — перезапуск на этой системе недоступен.
    fn supported(&self) -> Result<(), String>;
    /// Имя установленной службы DualConnector (ищется по отображаемому имени).
    fn dualconnector_service(&self) -> Option<String>;
    /// Устройства класса «Порты».
    fn port_devices(&self) -> Result<Vec<PortDevice>, String>;
    /// Выполнить сценарий с правами администратора (один запрос UAC) и вернуть его отчёт.
    fn run_elevated(&self, body: &str) -> Result<String, String>;
}

/// Отображаемое имя службы DualConnector в Windows.
pub(crate) const DUALCONNECTOR_DISPLAY_NAME: &str = "Dual Connector Service";

/// Имя службы, которое можно передать в сценарий: латиница, цифры, `_ . -`, без пробелов.
pub(crate) fn is_valid_service_name(name: &str) -> bool {
    let mut chars = name.chars();
    (1..=80).contains(&name.len())
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Идентификатор экземпляра PnP, который разрешено перезапускать: только USB-устройства
/// (`USB\…`, `FTDIBUS\…`), строгий набор символов.
pub(crate) fn is_restartable_instance_id(id: &str) -> bool {
    let upper = id.to_ascii_uppercase();
    let rest = upper
        .strip_prefix("USB\\")
        .or_else(|| upper.strip_prefix("FTDIBUS\\"));
    id.len() <= 200
        && rest.is_some_and(|r| !r.is_empty())
        && id.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '\\' | '&' | '_' | '+' | '-' | '.' | '#' | '{' | '}')
        })
}

/// Нормализованное имя COM-порта (`COM1`…`COM256`) или `None`.
pub(crate) fn normalize_com_port(port: &str) -> Option<String> {
    let p = port.trim().trim_start_matches(r"\\.\").to_ascii_uppercase();
    let digits = p.strip_prefix("COM")?;
    let n: u16 = digits.parse().ok()?;
    (digits.len() <= 3 && !digits.starts_with('0') && (1..=256).contains(&n))
        .then(|| format!("COM{n}"))
}

/// Разбор вывода сценария [`PORT_DEVICES_SCRIPT`]: `InstanceId<TAB>PortName<TAB>FriendlyName`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_port_devices(text: &str) -> Vec<PortDevice> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.trim_end_matches('\r').splitn(3, '\t');
            let instance_id = parts.next()?.trim().to_string();
            let port_name = parts.next().unwrap_or_default().trim().to_string();
            let friendly_name = parts.next().unwrap_or_default().trim().to_string();
            (!instance_id.is_empty()).then_some(PortDevice {
                instance_id,
                port_name,
                friendly_name,
            })
        })
        .collect()
}

/// Устройство COM-порта `port`: по `PortName`, иначе по «(COMn)» в имени.
pub(crate) fn device_for_port<'a>(devices: &'a [PortDevice], port: &str) -> Option<&'a PortDevice> {
    let port = normalize_com_port(port)?;
    devices
        .iter()
        .find(|d| normalize_com_port(&d.port_name).as_deref() == Some(port.as_str()))
        .or_else(|| {
            let tag = format!("({port})");
            devices
                .iter()
                .find(|d| d.friendly_name.to_ascii_uppercase().contains(&tag))
        })
}

fn squash(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Служба DualConnector среди служб `(имя, отображаемое имя)`: сначала точное
/// отображаемое имя, затем имя с «DualConnector» (кроме вспомогательных прокси/управления).
pub(crate) fn find_dualconnector_service<'a>(
    services: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<String> {
    let candidates: Vec<(&str, &str)> = services
        .into_iter()
        .filter(|(name, _)| is_valid_service_name(name))
        .collect();
    let exact = squash(DUALCONNECTOR_DISPLAY_NAME);
    candidates
        .iter()
        .find(|(_, display)| squash(display) == exact)
        .or_else(|| {
            candidates.iter().find(|(name, display)| {
                let both = format!("{} {}", squash(name), squash(display));
                both.contains("dualconnector")
                    && !both.contains("proxy")
                    && !both.contains("control")
            })
        })
        .map(|(name, _)| (*name).to_string())
}

/// Адрес шлюза DualConnector на этом компьютере (пустой — адрес по умолчанию, локальный).
pub(crate) fn is_local_url(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() {
        return true;
    }
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Терминал работает через службу DualConnector этого компьютера.
pub(crate) fn uses_local_dualconnector(cfg: &DeviceConfig) -> bool {
    cfg.kind == DeviceKind::InpasSmartSale
        && match &cfg.transport {
            TransportConfig::Http { url, .. } => is_local_url(url),
            TransportConfig::DualConnectorDll { .. } => true,
            _ => false,
        }
}

fn serial_port(cfg: &DeviceConfig) -> Option<&str> {
    match &cfg.transport {
        TransportConfig::Serial { port, .. } => Some(port.as_str()),
        _ => None,
    }
}

/// Строка PowerShell в одинарных кавычках (общая с остальными сценариями повышения прав).
fn q(s: &str) -> String {
    crate::port_conflict::ps_quote(s)
}

/// Сценарий перезапуска (выполняется с правами администратора). Каждый шаг пишет в отчёт
/// строку `ключ<TAB>OK|WARN|ERR<TAB>текст`. Значения проверяются ещё раз здесь.
pub(crate) fn build_restart_script(plan: &RestartPlan) -> Result<String, String> {
    if plan.service.is_none() && plan.usb.is_none() {
        return Err("Нечего перезапускать".into());
    }
    if let Some(svc) = &plan.service {
        if !is_valid_service_name(svc) {
            return Err(format!("Недопустимое имя службы: {svc:?}"));
        }
    }
    if let Some(usb) = &plan.usb {
        if !is_restartable_instance_id(&usb.instance_id) || normalize_com_port(&usb.port).is_none()
        {
            return Err("Недопустимое USB-устройство — перезапуск не выполняется".into());
        }
    }
    let mut s = String::from(
        r#"$ErrorActionPreference = 'Stop'
function Add-Step([string]$Key, [string]$State, [string]$Text) { $report.Add($Key + "`t" + $State + "`t" + ($Text -replace '[\t\r\n]+', ' ')) }
$sys32 = Join-Path $env:SystemRoot 'System32'
$sc = Join-Path $sys32 'sc.exe'
"#,
    );
    if let Some(svc) = &plan.service {
        s.push_str(&format!(
            r#"$svcName = {name}
$svc = $null
try {{
    $svc = Get-Service -Name $svcName
    if ($svc.Status -ne 'Stopped') {{
        & $sc stop $svcName | Out-Null
        $svc.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
    }}
    Add-Step 'service-stop' 'OK' 'Служба остановлена'
}} catch {{ Add-Step 'service-stop' 'ERR' ('Не удалось остановить службу: ' + $_.Exception.Message) }}
"#,
            name = q(svc)
        ));
    }
    if let Some(usb) = &plan.usb {
        s.push_str(&format!(
            r#"$devId = {id}
try {{
    $out = (& (Join-Path $sys32 'pnputil.exe') /restart-device $devId | Out-String).Trim()
    $code = $LASTEXITCODE
    if ($out.Length -gt 300) {{ $out = $out.Substring(0, 300) }}
    if ($code -eq 0) {{ Add-Step 'usb' 'OK' 'USB-устройство перезапущено' }}
    elseif ($code -eq 3010) {{ Add-Step 'usb' 'WARN' 'Windows завершит перезапуск устройства после перезагрузки компьютера (OpenKKM компьютер не перезагружает)' }}
    else {{ Add-Step 'usb' 'ERR' ('pnputil завершился с кодом ' + $code + ': ' + $out) }}
}} catch {{ Add-Step 'usb' 'ERR' ('Не удалось запустить pnputil: ' + $_.Exception.Message) }}
Start-Sleep -Seconds 3
"#,
            id = q(&usb.instance_id)
        ));
    }
    if plan.service.is_some() {
        s.push_str(
            r#"try {
    if ($null -eq $svc) { $svc = Get-Service -Name $svcName }
    $svc.Refresh()
    if ($svc.Status -ne 'Running') {
        & $sc start $svcName | Out-Null
        $svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
    }
    Add-Step 'service-start' 'OK' 'Служба запущена'
} catch { Add-Step 'service-start' 'ERR' ('Не удалось запустить службу: ' + $_.Exception.Message) }
"#,
        );
    }
    Ok(s)
}

/// Обёртка: отчёт пишется во временный файл и атомарно переносится в `done`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn wrap_elevated_script(body: &str, part: &str, done: &str) -> String {
    format!(
        "$report = New-Object System.Collections.Generic.List[string]\n\
         try {{\n{body}\n}} catch {{ $report.Add('script' + \"`t\" + 'ERR' + \"`t\" + ($_.Exception.Message -replace '[\\t\\r\\n]+', ' ')) }}\n\
         [IO.File]::WriteAllText({part}, ($report -join \"`n\"), (New-Object System.Text.UTF8Encoding $false))\n\
         Move-Item -LiteralPath {part} -Destination {done} -Force\n",
        part = q(part),
        done = q(done)
    )
}

/// Строка отчёта сценария: (ключ, состояние, текст).
pub(crate) fn parse_script_report(text: &str) -> Vec<(String, String, String)> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.trim_end_matches('\r').splitn(3, '\t');
            let key = parts.next()?.trim().to_string();
            let state = parts.next()?.trim().to_ascii_uppercase();
            let msg = parts.next().unwrap_or_default().trim().to_string();
            (!key.is_empty()).then_some((key, state, msg))
        })
        .collect()
}

/// Шаги ответа из отчёта сценария; ожидаемый, но не выполненный шаг — ошибка.
pub(crate) fn steps_from_report(plan: &RestartPlan, text: &str) -> Vec<RestartStep> {
    let report = parse_script_report(text);
    let mut expected: Vec<(&str, String)> = Vec::new();
    if plan.service.is_some() {
        expected.push(("service-stop", "Остановка службы DualConnector".into()));
    }
    if let Some(usb) = &plan.usb {
        expected.push(("usb", format!("Перезапуск USB-устройства {}", usb.port)));
    }
    if plan.service.is_some() {
        expected.push(("service-start", "Запуск службы DualConnector".into()));
    }
    let mut steps: Vec<RestartStep> = expected
        .into_iter()
        .map(
            |(key, name)| match report.iter().find(|(k, _, _)| k == key) {
                Some((_, state, msg)) => RestartStep::new(name, state != "ERR", msg.clone()),
                None => RestartStep::new(name, false, "Шаг не выполнен"),
            },
        )
        .collect();
    for (_, _, msg) in report.iter().filter(|(k, _, _)| k == "script") {
        steps.push(RestartStep::new(
            "Сценарий администратора",
            false,
            msg.clone(),
        ));
    }
    steps
}

/// Порядок действий вручную, если связь не восстановилась.
pub(crate) fn manual_steps_text(cfg: &DeviceConfig, dualconnector: bool) -> String {
    let mut lines = vec![
        "Связь с терминалом не восстановлена. Что сделать:".to_string(),
        "1. Проверьте, что терминал включён, на экране нет ошибки, кабель USB подключён к компьютеру.".to_string(),
        "2. Отключите кабель USB терминала от компьютера, подождите 10 секунд и подключите снова (лучше в тот же разъём, без USB-разветвителя).".to_string(),
    ];
    if dualconnector {
        lines.push(format!(
            "3. Перезапустите службу «{DUALCONNECTOR_DISPLAY_NAME}»: Win + R → services.msc → служба → «Перезапустить» (нужны права администратора)."
        ));
    } else {
        lines.push(
            "3. Проверьте в диспетчере устройств (Win + X → «Диспетчер устройств» → «Порты (COM и LPT)»), что порт терминала есть и не занят другой программой.".to_string(),
        );
    }
    lines.push("4. Перезагрузите компьютер и нажмите «Проверить связь».".to_string());
    lines.push(format!(
        "5. Если не помогло — обратитесь в банк, обслуживающий терминал «{}», с текстом ошибки.",
        cfg.name
    ));
    lines.join("\n")
}

/// Сценарий без прав администратора: устройства класса «Порты» с `PortName` из реестра.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const PORT_DEVICES_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false
Get-PnpDevice -Class Ports -PresentOnly | ForEach-Object {
    $pn = ''
    try { $pn = [string](Get-ItemProperty -LiteralPath ('Registry::HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Enum\' + $_.InstanceId + '\Device Parameters') -Name PortName).PortName } catch {}
    $_.InstanceId + "`t" + $pn + "`t" + $_.FriendlyName
}
"#;

/// Предел ожидания сценария администратора (включая время на окно UAC).
const ELEVATED_TIMEOUT: Duration = Duration::from_secs(180);

/// Система Windows (в других ОС — «недоступно»).
pub struct SystemRestartHost;

impl RestartHost for SystemRestartHost {
    fn supported(&self) -> Result<(), String> {
        if cfg!(windows) {
            Ok(())
        } else {
            Err("Перезапуск связи с терминалом доступен только в Windows. В Linux переподключите кабель USB терминала и нажмите «Проверить связь».".into())
        }
    }

    fn dualconnector_service(&self) -> Option<String> {
        let services = crate::diagnostics::list_running_windows_services();
        find_dualconnector_service(
            services
                .iter()
                .map(|s| (s.name.as_str(), s.display_name.as_str())),
        )
    }

    fn port_devices(&self) -> Result<Vec<PortDevice>, String> {
        #[cfg(windows)]
        {
            win::port_devices()
        }
        #[cfg(not(windows))]
        {
            Err("Список USB-устройств доступен только в Windows".into())
        }
    }

    fn run_elevated(&self, body: &str) -> Result<String, String> {
        #[cfg(windows)]
        {
            win::run_elevated(body, ELEVATED_TIMEOUT)
        }
        #[cfg(not(windows))]
        {
            let _ = (body, ELEVATED_TIMEOUT);
            Err("Запуск от имени администратора доступен только в Windows".into())
        }
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub(super) fn port_devices() -> Result<Vec<PortDevice>, String> {
        let encoded = crate::diagnostics::encode_powershell_command(PORT_DEVICES_SCRIPT);
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("Не удалось получить список устройств: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "Не удалось получить список устройств: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(parse_port_devices(&String::from_utf8_lossy(&out.stdout)))
    }

    pub(super) fn run_elevated(body: &str, timeout: Duration) -> Result<String, String> {
        let base = std::env::temp_dir().join(format!("openkkm-link-{}", uuid::Uuid::new_v4()));
        let done = base.with_extension("done");
        let part = base.with_extension("part");
        let script = wrap_elevated_script(body, &part.to_string_lossy(), &done.to_string_lossy());
        let params = crate::diagnostics::elevated_powershell_params(&script).ok_or_else(|| {
            "Слишком длинная команда для запуска от имени администратора".to_string()
        })?;
        if !crate::diagnostics::launch_elevated_powershell(&params) {
            return Err(
                "Запрос прав администратора (UAC) отклонён — службы и устройства не перезапускались"
                    .to_string(),
            );
        }
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&done) {
                let _ = std::fs::remove_file(&done);
                return Ok(text);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = std::fs::remove_file(&part);
        Err(
            "Истекло время ожидания выполнения от имени администратора — подтвердите окно UAC и повторите"
                .to_string(),
        )
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("Внутренняя ошибка: {e}"))?
}

/// Перезапуск связи с терминалом `num` (выполняется в отдельной задаче: обрыв HTTP-запроса
/// не оставит терминал приостановленным).
pub async fn restart_terminal_link(mgr: Arc<DeviceManager>, num: u32) -> RestartReport {
    restart_with_host(mgr, num, Arc::new(SystemRestartHost)).await
}

pub(crate) async fn restart_with_host(
    mgr: Arc<DeviceManager>,
    num: u32,
    host: Arc<dyn RestartHost>,
) -> RestartReport {
    let task = tokio::spawn(run(Arc::clone(&mgr), num, host));
    let report = match task.await {
        Ok(r) => r,
        Err(e) => RestartReport {
            ok: false,
            steps: Vec::new(),
            link_ok: false,
            message: format!("Внутренняя ошибка перезапуска связи: {e}"),
            refusal: None,
        },
    };
    let summary: Vec<String> = report
        .steps
        .iter()
        .map(|s| {
            format!(
                "{} — {}",
                s.name,
                if s.ok {
                    "успешно"
                } else {
                    "ошибка"
                }
            )
        })
        .collect();
    mgr.audit().log_system(
        if report.ok { "INFO" } else { "WARN" },
        &format!(
            "Перезапуск связи с терминалом №{num} из Web UI: {}{}",
            if report.ok {
                "связь восстановлена"
            } else {
                "не выполнен или связь не восстановлена"
            },
            if summary.is_empty() {
                format!(" ({})", report.message.lines().next().unwrap_or_default())
            } else {
                format!(" ({})", summary.join("; "))
            }
        ),
    );
    report
}

async fn run(mgr: Arc<DeviceManager>, num: u32, host: Arc<dyn RestartHost>) -> RestartReport {
    use RestartRefusal as R;
    if let Err(msg) = host.supported() {
        return RestartReport::refused(R::Unsupported, msg, Vec::new());
    }
    let Some(cfg) = mgr.device_config(num) else {
        return RestartReport::refused(
            R::NotFound,
            format!("Устройство №{num} не найдено"),
            Vec::new(),
        );
    };
    if !cfg.kind.is_acquiring() || cfg.kind == DeviceKind::GateEmulator {
        return RestartReport::refused(
            R::NotTerminal,
            format!("Устройство №{num} не банковский терминал — перезапуск связи не нужен"),
            Vec::new(),
        );
    }
    if !cfg.enabled {
        return RestartReport::refused(
            R::NotTerminal,
            format!("Устройство №{num} отключено в настройках — включите его"),
            Vec::new(),
        );
    }
    let Some(_guard) = mgr.begin_link_restart(num) else {
        return RestartReport::refused(
            R::Busy,
            format!("Перезапуск связи с терминалом №{num} уже выполняется — дождитесь результата"),
            Vec::new(),
        );
    };
    let busy_text = format!(
        "На терминале №{num} идёт операция — дождитесь её завершения. Перезапуск связи не выполнялся"
    );
    if mgr.device_has_operation(num) {
        return RestartReport::refused(R::Busy, busy_text, Vec::new());
    }

    let dualconnector = uses_local_dualconnector(&cfg);
    let mut steps = vec![RestartStep::new(
        "Проверка операций",
        true,
        "Операций на терминале нет",
    )];
    let mut plan = RestartPlan::default();

    if dualconnector {
        let h = Arc::clone(&host);
        match blocking(move || Ok(h.dualconnector_service())).await {
            Ok(Some(name)) => plan.service = Some(name),
            Ok(None) | Err(_) => steps.push(RestartStep::new(
                "Служба DualConnector",
                false,
                format!(
                    "Служба «{DUALCONNECTOR_DISPLAY_NAME}» не найдена — перезапуск службы пропущен"
                ),
            )),
        }
        // Служба DualConnector, через которую работает и другой терминал с операцией,
        // не перезапускается.
        if plan.service.is_some() {
            let busy_other = mgr
                .config_snapshot()
                .await
                .devices
                .iter()
                .filter(|d| d.num_device != num && d.enabled && uses_local_dualconnector(d))
                .map(|d| d.num_device)
                .find(|n| mgr.device_has_operation(*n));
            if let Some(other) = busy_other {
                return RestartReport::refused(
                    R::Busy,
                    format!(
                        "Через службу DualConnector идёт операция на терминале №{other} — дождитесь её завершения"
                    ),
                    Vec::new(),
                );
            }
        }
    }

    if let Some(port) = serial_port(&cfg).map(str::to_string) {
        let step_name = format!("USB-устройство {port}");
        let h = Arc::clone(&host);
        match blocking(move || h.port_devices()).await {
            Err(e) => steps.push(RestartStep::new(step_name, false, e)),
            Ok(devices) => match device_for_port(&devices, &port) {
                None => steps.push(RestartStep::new(
                    step_name,
                    false,
                    format!(
                        "Порт {port} не найден среди устройств Windows — перезапуск USB пропущен"
                    ),
                )),
                Some(d) if !is_restartable_instance_id(&d.instance_id) => {
                    steps.push(RestartStep::new(
                        step_name,
                        false,
                        format!(
                        "{port} — не USB-порт (встроенный или виртуальный), он не перезапускается"
                    ),
                    ))
                }
                Some(d) => {
                    plan.usb = Some(UsbTarget {
                        port: normalize_com_port(&port).unwrap_or(port),
                        instance_id: d.instance_id.clone(),
                    })
                }
            },
        }
    }

    let script = match build_restart_script(&plan) {
        Ok(s) => s,
        Err(_) => {
            return RestartReport {
                ok: false,
                steps,
                link_ok: false,
                message: format!(
                    "OpenKKM не может перезапустить связь с этим терминалом сам.\n{}",
                    manual_steps_text(&cfg, dualconnector)
                ),
                refusal: None,
            };
        }
    };

    // Своё соединение закрывается до перезапуска; актор сам отказывает, если операция
    // началась после проверки.
    if let Err(e) = mgr.suspend_device_link(num).await {
        let text = e.to_string();
        if mgr.device_has_operation(num) || text.contains("идёт операция") {
            return RestartReport::refused(R::Busy, busy_text, Vec::new());
        }
        steps.push(RestartStep::new("Освобождение порта", false, text));
        return RestartReport {
            ok: false,
            steps,
            link_ok: false,
            message: manual_steps_text(&cfg, dualconnector),
            refusal: None,
        };
    }
    steps.push(RestartStep::new(
        "Освобождение порта",
        true,
        "Соединение OpenKKM с терминалом закрыто",
    ));

    let h = Arc::clone(&host);
    let body = script.clone();
    let elevated = blocking(move || h.run_elevated(&body)).await;
    let script_ran = match &elevated {
        Ok(text) => {
            steps.extend(steps_from_report(&plan, text));
            true
        }
        Err(e) => {
            steps.push(RestartStep::new("Права администратора", false, e.clone()));
            false
        }
    };

    let resumed = mgr.resume_device_link(num).await;
    steps.push(match &resumed {
        Ok(()) => RestartStep::new("Переподключение", true, "Соединение открыто"),
        Err(e) => RestartStep::new("Переподключение", false, e.to_string()),
    });

    let mut link_ok = false;
    if resumed.is_ok() {
        let req = serde_json::from_value::<openkkm_core::api::CommandRequest>(serde_json::json!({
            "Command": "DeviceTest",
            "NumDevice": num,
            "IdCommand": format!("ui-restart-link-{}", uuid::Uuid::new_v4()),
            "Timeout": 45,
        }));
        let step = match req {
            Ok(req) => {
                let resp = mgr.execute_command(req).await;
                link_ok = resp.status == openkkm_core::api::ExecuteStatus::Ok;
                let text = if link_ok {
                    "Связь с терминалом подтверждена".to_string()
                } else if resp.error.trim().is_empty() {
                    "Терминал не подтвердил связь".to_string()
                } else {
                    resp.error.clone()
                };
                RestartStep::new("Проверка связи", link_ok, text)
            }
            Err(e) => RestartStep::new("Проверка связи", false, e.to_string()),
        };
        steps.push(step);
    }

    let all_ok = script_ran && steps.iter().all(|s| s.ok);
    let message = if link_ok && all_ok {
        "Связь с терминалом восстановлена".to_string()
    } else if link_ok {
        "Связь с терминалом есть, но не все шаги перезапуска выполнены — см. список шагов"
            .to_string()
    } else {
        manual_steps_text(&cfg, dualconnector)
    };
    RestartReport {
        ok: link_ok && all_ok,
        steps,
        link_ok,
        message,
        refusal: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::api::{CommandRequest, CommandResponse, UnitListItem};
    use openkkm_core::config::AppConfig;
    use openkkm_core::driver::DeviceDriver;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    type R = Result<(), Box<dyn std::error::Error>>;
    type Events = Arc<Mutex<Vec<String>>>;

    fn push(events: &Events, e: impl Into<String>) {
        if let Ok(mut v) = events.lock() {
            v.push(e.into());
        }
    }

    fn snapshot(events: &Events) -> Vec<String> {
        events.lock().map(|v| v.clone()).unwrap_or_default()
    }

    fn usb_plan() -> RestartPlan {
        RestartPlan {
            service: Some("DCService".into()),
            usb: Some(UsbTarget {
                port: "COM5".into(),
                instance_id: r"USB\VID_1234&PID_0101\5&2A3B4C&0&2".into(),
            }),
        }
    }

    #[test]
    fn script_quotes_values_restarts_in_order_and_never_reboots() -> R {
        let s = build_restart_script(&usb_plan())?;
        assert!(s.contains("$svcName = 'DCService'"));
        assert!(s.contains(r"$devId = 'USB\VID_1234&PID_0101\5&2A3B4C&0&2'"));
        assert!(s.contains("/restart-device $devId"));
        assert!(!s.to_ascii_lowercase().contains("/reboot"));
        assert!(!s.contains("Restart-Computer"));
        let stop = s.find("& $sc stop").ok_or("нет остановки")?;
        let usb = s.find("pnputil.exe").ok_or("нет pnputil")?;
        let start = s.find("& $sc start").ok_or("нет запуска")?;
        assert!(stop < usb && usb < start);
        // Только служба или только USB.
        let only_svc = build_restart_script(&RestartPlan {
            service: Some("DCService".into()),
            usb: None,
        })?;
        assert!(!only_svc.contains("pnputil"));
        let only_usb = build_restart_script(&RestartPlan {
            service: None,
            usb: usb_plan().usb,
        })?;
        assert!(!only_usb.contains("sc.exe stop") && !only_usb.contains("$svcName ="));
        Ok(())
    }

    #[test]
    fn script_refuses_bad_service_names_and_instance_ids() {
        assert!(build_restart_script(&RestartPlan::default()).is_err());
        for name in [
            "",
            "a'b",
            "DC Service",
            "x;calc",
            "-DC",
            "a`b",
            "$(calc)",
            &"a".repeat(81),
        ] {
            let plan = RestartPlan {
                service: Some(name.to_string()),
                usb: None,
            };
            assert!(build_restart_script(&plan).is_err(), "{name:?}");
        }
        for id in [
            r"ACPI\PNP0501\1",
            r"PCI\VEN_8086&DEV_1234\3&1",
            r"ROOT\PORTS\0000",
            r"USB\",
            r"USB\VID_1&PID_2\1' ; calc",
            r"USB\VID_1&PID_2 X",
            "USB\\VID_1\"x",
        ] {
            let plan = RestartPlan {
                service: None,
                usb: Some(UsbTarget {
                    port: "COM3".into(),
                    instance_id: id.into(),
                }),
            };
            assert!(build_restart_script(&plan).is_err(), "{id:?}");
        }
        let bad_port = RestartPlan {
            service: None,
            usb: Some(UsbTarget {
                port: "LPT1".into(),
                instance_id: r"USB\VID_1&PID_2\1".into(),
            }),
        };
        assert!(build_restart_script(&bad_port).is_err());
        assert!(is_restartable_instance_id(
            r"FTDIBUS\VID_0403+PID_6001+A12345A\0000"
        ));
        assert!(is_valid_service_name("DualConnector_Service.1"));
    }

    #[test]
    fn wrapper_quotes_report_paths() {
        let w = wrap_elevated_script(
            "Add-Step 'x' 'OK' 'y'",
            r"C:\Users\O'Neil\a.part",
            r"C:\Users\O'Neil\a.done",
        );
        assert!(w.contains(r"'C:\Users\O''Neil\a.part'"));
        assert!(w.contains(r"Move-Item -LiteralPath 'C:\Users\O''Neil\a.part' -Destination 'C:\Users\O''Neil\a.done'"));
    }

    #[test]
    fn com_port_is_resolved_to_instance_id() {
        let out = "USB\\VID_1234&PID_0101\\5&2A3B4C&0&2\tCOM31\tUSB Serial Device (COM31)\r\n\
                   ACPI\\PNP0501\\1\tCOM1\tПоследовательный порт (COM1)\r\n\
                   FTDIBUS\\VID_0403+PID_6001+A1B2C3A\\0000\t\tUSB Serial Port (COM3)\r\n\
                   \r\n";
        let devices = parse_port_devices(out);
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[1].friendly_name, "Последовательный порт (COM1)");
        let find = |p: &str| device_for_port(&devices, p).map(|d| d.instance_id.clone());
        assert_eq!(
            find("COM3").as_deref(),
            Some("FTDIBUS\\VID_0403+PID_6001+A1B2C3A\\0000")
        );
        assert_eq!(
            find("com31").as_deref(),
            Some("USB\\VID_1234&PID_0101\\5&2A3B4C&0&2")
        );
        assert_eq!(
            find(r"\\.\COM31").as_deref(),
            Some("USB\\VID_1234&PID_0101\\5&2A3B4C&0&2")
        );
        assert_eq!(find("COM1").as_deref(), Some("ACPI\\PNP0501\\1"));
        assert!(!is_restartable_instance_id(&devices[1].instance_id));
        assert_eq!(find("COM4"), None);
        assert_eq!(find("COM"), None);
        assert_eq!(normalize_com_port("COM07"), None);
        assert_eq!(normalize_com_port(" com7 ").as_deref(), Some("COM7"));
    }

    #[test]
    fn dualconnector_service_is_found_by_display_name() {
        let services = [
            ("DCProxy", "DualConnector Proxy"),
            ("Spooler", "Диспетчер печати"),
            ("DCService", "Dual Connector Service"),
        ];
        assert_eq!(
            find_dualconnector_service(services).as_deref(),
            Some("DCService")
        );
        let renamed = [("DualConnectorSvc", "INPAS DualConnector")];
        assert_eq!(
            find_dualconnector_service(renamed).as_deref(),
            Some("DualConnectorSvc")
        );
        let unsafe_name = [("DC Service", "Dual Connector Service")];
        assert_eq!(find_dualconnector_service(unsafe_name), None);
        assert_eq!(find_dualconnector_service([("Spooler", "Печать")]), None);
    }

    #[test]
    fn only_local_dualconnector_service_is_restarted() {
        for (url, local) in [
            ("", true),
            ("http://127.0.0.1:9015", true),
            ("http://localhost:9015/", true),
            ("http://[::1]:9015", true),
            ("http://192.168.1.20:9015", false),
            ("http://dc.example.ru", false),
            ("bad url", false),
        ] {
            assert_eq!(is_local_url(url), local, "{url}");
        }
    }

    #[test]
    fn report_lines_become_steps_and_missing_steps_are_errors() {
        let plan = usb_plan();
        let steps = steps_from_report(
            &plan,
            "service-stop\tOK\tСлужба остановлена\nusb\tWARN\tнужна перезагрузка\n",
        );
        assert_eq!(steps.len(), 3);
        assert!(steps[0].ok && steps[1].ok && !steps[2].ok);
        assert_eq!(steps[1].name, "Перезапуск USB-устройства COM5");
        assert_eq!(steps[2].result, "Шаг не выполнен");
        let failed = steps_from_report(&plan, "script\tERR\tобрыв");
        assert!(failed.iter().all(|s| !s.ok));
        assert_eq!(failed.len(), 4);
    }

    // ---- Сценарий целиком с подменой окружения (без повышения прав) ----

    struct FakeHost {
        events: Events,
        supported: bool,
        service: Option<String>,
        devices: Vec<PortDevice>,
        script: Mutex<Option<String>>,
    }

    impl RestartHost for FakeHost {
        fn supported(&self) -> Result<(), String> {
            if self.supported {
                Ok(())
            } else {
                Err("недоступно".into())
            }
        }
        fn dualconnector_service(&self) -> Option<String> {
            self.service.clone()
        }
        fn port_devices(&self) -> Result<Vec<PortDevice>, String> {
            Ok(self.devices.clone())
        }
        fn run_elevated(&self, body: &str) -> Result<String, String> {
            push(&self.events, "elevated");
            if let Ok(mut s) = self.script.lock() {
                *s = Some(body.to_string());
            }
            Ok(
                "service-stop\tOK\tостановлена\nusb\tOK\tперезапущено\nservice-start\tOK\tзапущена"
                    .into(),
            )
        }
    }

    struct Driver {
        cfg: DeviceConfig,
        events: Events,
        busy: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl DeviceDriver for Driver {
        fn config(&self) -> &DeviceConfig {
            &self.cfg
        }
        async fn init(&mut self) -> openkkm_core::Result<()> {
            push(&self.events, "init");
            Ok(())
        }
        async fn execute(&mut self, req: &CommandRequest) -> openkkm_core::Result<CommandResponse> {
            push(&self.events, format!("exec:{}", req.command));
            Ok(CommandResponse::ok(
                &req.command,
                req.id_command.clone().unwrap_or_default(),
                self.cfg.num_device,
            ))
        }
        fn list_item(&self, _active: bool) -> UnitListItem {
            UnitListItem::default()
        }
        async fn reset_connection(&mut self) {
            push(&self.events, "reset");
        }
        fn operation_in_flight(&self) -> bool {
            self.busy.load(Ordering::SeqCst)
        }
    }

    struct Setup {
        mgr: Arc<DeviceManager>,
        events: Events,
        busy: Arc<AtomicBool>,
    }

    fn setup(transport: TransportConfig) -> Result<Setup, Box<dyn std::error::Error>> {
        let mut app = AppConfig::default();
        app.server.allow_emulator = true;
        app.server.data_dir.clear();
        app.telemetry.enabled = false;
        let mgr = DeviceManager::new(app, None)?;
        let cfg = DeviceConfig {
            num_device: 7,
            id_device: "inpas-7".into(),
            name: "Терминал".into(),
            kind: DeviceKind::InpasSmartSale,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport,
            atol: None,
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
            atol_online: None,
        };
        let events: Events = Arc::default();
        let busy: Arc<AtomicBool> = Arc::default();
        mgr.spawn_actor_with_driver(
            cfg.clone(),
            Box::new(Driver {
                cfg,
                events: Arc::clone(&events),
                busy: Arc::clone(&busy),
            }),
        )?;
        Ok(Setup { mgr, events, busy })
    }

    fn serial(port: &str) -> TransportConfig {
        TransportConfig::Serial {
            port: port.into(),
            baud_rate: 115_200,
            timeout_ms: 5_000,
        }
    }

    fn fake(events: &Events, service: Option<&str>) -> Arc<FakeHost> {
        Arc::new(FakeHost {
            events: Arc::clone(events),
            supported: true,
            service: service.map(str::to_string),
            devices: parse_port_devices(
                "USB\\VID_1234&PID_0101\\5&1\tCOM5\tPAX (COM5)\nACPI\\PNP0501\\1\tCOM1\tПорт (COM1)",
            ),
            script: Mutex::new(None),
        })
    }

    async fn wait_init(events: &Events) {
        for _ in 0..100 {
            if snapshot(events).iter().any(|e| e == "init") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn usb_port_is_released_restarted_and_link_checked() -> R {
        let s = setup(serial("COM5"))?;
        wait_init(&s.events).await;
        let host = fake(&s.events, Some("DCService"));
        let report = restart_with_host(Arc::clone(&s.mgr), 7, host.clone()).await;
        assert!(report.ok && report.link_ok, "{report:?}");
        let ev = snapshot(&s.events);
        let tail: Vec<&str> = ev.iter().skip(1).map(String::as_str).collect();
        assert_eq!(
            tail,
            ["reset", "elevated", "reset", "init", "exec:DeviceTest"]
        );
        let script = host
            .script
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
            .unwrap_or_default();
        // Терминал на COM — служба DualConnector не трогается.
        assert!(script.contains("pnputil") && !script.contains("$svcName ="));
        assert!(script.contains(r"'USB\VID_1234&PID_0101\5&1'"));
        // Слот свободен для следующего перезапуска.
        assert!(s.mgr.begin_link_restart(7).is_some());
        s.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn refuses_while_operation_in_progress_or_restart_running() -> R {
        let s = setup(serial("COM5"))?;
        wait_init(&s.events).await;
        let host = fake(&s.events, None);
        s.busy.store(true, Ordering::SeqCst);
        // Актор сам видит операцию и отказывает (признак в слоте выставляется опросом).
        let report = restart_with_host(Arc::clone(&s.mgr), 7, host.clone()).await;
        assert_eq!(report.refusal, Some(RestartRefusal::Busy), "{report:?}");
        assert!(!snapshot(&s.events).iter().any(|e| e == "elevated"));
        s.busy.store(false, Ordering::SeqCst);

        let held = s.mgr.begin_link_restart(7);
        assert!(held.is_some());
        let report = restart_with_host(Arc::clone(&s.mgr), 7, host.clone()).await;
        assert_eq!(report.refusal, Some(RestartRefusal::Busy));
        drop(held);
        let not_found = restart_with_host(Arc::clone(&s.mgr), 99, host).await;
        assert_eq!(not_found.refusal, Some(RestartRefusal::NotFound));
        s.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn suspended_terminal_rejects_commands_until_resumed() -> R {
        let s = setup(serial("COM5"))?;
        wait_init(&s.events).await;
        s.mgr.suspend_device_link(7).await?;
        let req: CommandRequest = serde_json::from_value(serde_json::json!({
            "Command": "DeviceTest", "NumDevice": 7, "IdCommand": "t-1"
        }))?;
        let resp = s.mgr.execute_command(req.clone()).await;
        assert_ne!(resp.status, openkkm_core::api::ExecuteStatus::Ok);
        assert!(resp.error.contains("перезапуск связи"), "{}", resp.error);
        // Плановое переподключение порт не открывает.
        let before = snapshot(&s.events).len();
        s.mgr.reconnect_all_devices().await;
        let after = snapshot(&s.events);
        assert_eq!(after.len(), before, "{after:?}");
        assert!(!after.iter().any(|e| e.starts_with("exec:")));
        s.mgr.resume_device_link(7).await?;
        let mut req2 = req;
        req2.id_command = Some("t-2".into());
        let resp = s.mgr.execute_command(req2).await;
        assert_eq!(resp.status, openkkm_core::api::ExecuteStatus::Ok);
        s.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn non_usb_port_and_missing_service_give_manual_steps() -> R {
        let s = setup(serial("COM1"))?;
        wait_init(&s.events).await;
        let report = restart_with_host(Arc::clone(&s.mgr), 7, fake(&s.events, None)).await;
        assert!(!report.ok && report.refusal.is_none());
        assert!(report.message.contains("Отключите кабель USB"));
        assert!(report
            .steps
            .iter()
            .any(|st| st.result.contains("не USB-порт")));
        assert!(!snapshot(&s.events)
            .iter()
            .any(|e| e == "elevated" || e == "reset"));
        s.mgr.shutdown_all().await;

        let s = setup(TransportConfig::Http {
            url: "http://127.0.0.1:9015".into(),
            timeout_ms: 60_000,
        })?;
        wait_init(&s.events).await;
        let host = fake(&s.events, Some("DCService"));
        let report = restart_with_host(Arc::clone(&s.mgr), 7, host.clone()).await;
        assert!(report.link_ok, "{report:?}");
        let script = host
            .script
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
            .unwrap_or_default();
        assert!(script.contains("$svcName = 'DCService'") && !script.contains("pnputil"));
        s.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn unsupported_system_is_refused() -> R {
        let s = setup(serial("COM5"))?;
        let host = Arc::new(FakeHost {
            events: Arc::clone(&s.events),
            supported: false,
            service: None,
            devices: Vec::new(),
            script: Mutex::new(None),
        });
        let report = restart_with_host(Arc::clone(&s.mgr), 7, host).await;
        assert_eq!(report.refusal, Some(RestartRefusal::Unsupported));
        assert_eq!(SystemRestartHost.supported().is_ok(), cfg!(windows));
        s.mgr.shutdown_all().await;
        Ok(())
    }
}
