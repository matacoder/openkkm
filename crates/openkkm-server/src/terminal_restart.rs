//! Перезапуск связи с банковским терминалом из Web UI (Windows).
//!
//! Последовательность: проверить, что на терминале нет операции, закрыть своё соединение
//! (COM-порт, библиотеку терминала), одним запросом UAC перезапустить службу
//! DualConnector (если терминал работает через неё на этом компьютере) и USB-устройство
//! COM-порта терминала (`pnputil /restart-device`, Windows 10 2004 и новее; ключ `/reboot`
//! не передаётся никогда), затем переподключиться и проверить связь (`DeviceTest`).
//!
//! Служба DualConnector общая: на время её перезапуска приостанавливаются все терминалы,
//! работающие через неё на этом компьютере (если на любом из них идёт операция — отказ).
//! Набор устройств на это время не меняется. Сценарий администратора передаётся через
//! `-EncodedCommand` и ничего не пишет на диск: результат шагов — код завершения процесса.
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
    /// Выполнить сценарий с правами администратора (один запрос UAC), дождаться завершения
    /// процесса не дольше `wait` и вернуть код завершения (флаги [`flag`]).
    fn run_elevated(&self, script: &str, wait: Duration) -> Result<u32, String>;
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

// ---- Сроки сценария администратора ----
//
// Терминалы остаются приостановленными, пока процесс администратора не завершится или
// пока не истечёт [`elevated_wait_limit`]: к этому моменту сценарий доказуемо завершён
// или отказался работать.
//
// * Окно UAC нужно подтвердить за [`UAC_CONFIRM_WINDOW`]: в сценарий передаётся срок
//   (секунды UTC от 1970 г.), и сценарий, запущенный позже срока, ничего не делает
//   (флаг [`flag::ABORTED_LATE`]).
// * Каждый шаг ждёт ограниченное время ([`SERVICE_STOP_WAIT_SECS`],
//   [`USB_RESTART_WAIT_SECS`], [`USB_SETTLE_SECS`], [`SERVICE_START_WAIT_SECS`]); их сумма
//   меньше [`SCRIPT_MAX_RUNTIME_SECS`] — предела работы сценария после проверки срока.
//   USB-устройство не перезапускается, если до предела не осталось времени на этот шаг и
//   запуск службы; запуск остановленной службы выполняется всегда (не меньше
//   [`SERVICE_START_MIN_WAIT_SECS`]).
// * [`ELEVATED_EXIT_MARGIN`] — запас на запуск/завершение PowerShell.

/// Время на подтверждение окна UAC.
pub(crate) const UAC_CONFIRM_WINDOW: Duration = Duration::from_secs(120);
/// Предел работы сценария администратора после проверки срока, с.
pub(crate) const SCRIPT_MAX_RUNTIME_SECS: u64 = 90;
/// Ожидание остановки службы DualConnector, с.
pub(crate) const SERVICE_STOP_WAIT_SECS: u64 = 25;
/// Ожидание завершения `pnputil /restart-device`, с.
pub(crate) const USB_RESTART_WAIT_SECS: u64 = 30;
/// Пауза после перезапуска USB-устройства (Windows заново создаёт COM-порт), с.
pub(crate) const USB_SETTLE_SECS: u64 = 3;
/// Ожидание запуска службы DualConnector, с.
pub(crate) const SERVICE_START_WAIT_SECS: u64 = 25;
/// Наименьшее ожидание запуска службы, даже если предел сценария почти исчерпан, с.
pub(crate) const SERVICE_START_MIN_WAIT_SECS: u64 = 5;
/// Запас на запуск и завершение процесса PowerShell.
pub(crate) const ELEVATED_EXIT_MARGIN: Duration = Duration::from_secs(15);

/// Сколько всего ждать завершения процесса администратора (от запроса UAC).
pub(crate) fn elevated_wait_limit() -> Duration {
    UAC_CONFIRM_WINDOW
        + Duration::from_secs(SCRIPT_MAX_RUNTIME_SECS + SERVICE_START_MIN_WAIT_SECS)
        + ELEVATED_EXIT_MARGIN
}

/// Флаги кода завершения сценария администратора: результат каждого шага передаётся
/// кодом завершения процесса, без файлов.
pub(crate) mod flag {
    /// Признак «код выставил сценарий OpenKKM» (а не сам PowerShell при ошибке запуска).
    pub const MARKER: u32 = 0x0100_0000;
    pub const SERVICE_STOPPED: u32 = 0x001;
    pub const SERVICE_STOP_FAILED: u32 = 0x002;
    pub const USB_RESTARTED: u32 = 0x004;
    /// `pnputil` вернул 3010: перезапуск завершится после перезагрузки компьютера.
    pub const USB_NEEDS_REBOOT: u32 = 0x008;
    pub const USB_FAILED: u32 = 0x010;
    pub const USB_TIMEOUT: u32 = 0x020;
    /// USB не перезапускался: до предела сценария не осталось времени.
    pub const USB_SKIPPED: u32 = 0x040;
    pub const SERVICE_STARTED: u32 = 0x080;
    pub const SERVICE_START_FAILED: u32 = 0x100;
    /// Сценарий запущен после срока (UAC подтверждён поздно) — ничего не делалось.
    pub const ABORTED_LATE: u32 = 0x200;
    /// Непредвиденная ошибка сценария.
    pub const SCRIPT_ERROR: u32 = 0x400;
    pub const ALL: u32 = MARKER | 0x7FF;
}

/// Проверка плана до построения сценария.
pub(crate) fn validate_plan(plan: &RestartPlan) -> Result<(), String> {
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
    Ok(())
}

const SCRIPT_HEAD: &str = r#"$ErrorActionPreference = 'Stop'
$flags = @MARKER@
$deadline = [int64]@DEADLINE@
$now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
if ($now -gt $deadline) { exit ($flags -bor @ABORTED_LATE@) }
$hard = $now + @SCRIPT_MAX@
function Get-Left { $hard - [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() }
$sys32 = Join-Path $env:SystemRoot 'System32'
$sc = Join-Path $sys32 'sc.exe'
"#;

const SCRIPT_SERVICE_STOP: &str = r#"$svcName = @SERVICE@
$svc = $null
try {
    $svc = Get-Service -Name $svcName
    if ($svc.Status -ne 'Stopped') {
        & $sc stop $svcName | Out-Null
        $svc.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(@STOP_WAIT@))
    }
    $flags = $flags -bor @SERVICE_STOPPED@
} catch { $flags = $flags -bor @SERVICE_STOP_FAILED@ }
"#;

const SCRIPT_USB: &str = r#"$devId = @DEVICE@
try {
    if ((Get-Left) -lt @USB_BUDGET@) { $flags = $flags -bor @USB_SKIPPED@ }
    else {
        $p = Start-Process -FilePath (Join-Path $sys32 'pnputil.exe') -ArgumentList @('/restart-device', $devId) -WindowStyle Hidden -PassThru
        $null = $p.Handle
        if (-not $p.WaitForExit(@USB_WAIT_MS@)) {
            try { $p.Kill() } catch {}
            $flags = $flags -bor @USB_TIMEOUT@
        }
        elseif ($p.ExitCode -eq 0) { $flags = $flags -bor @USB_RESTARTED@ }
        elseif ($p.ExitCode -eq 3010) { $flags = $flags -bor @USB_NEEDS_REBOOT@ }
        else { $flags = $flags -bor @USB_FAILED@ }
        Start-Sleep -Seconds @USB_SETTLE@
    }
} catch { $flags = $flags -bor @USB_FAILED@ }
"#;

const SCRIPT_SERVICE_START: &str = r#"try {
    if ($null -eq $svc) { $svc = Get-Service -Name $svcName }
    $svc.Refresh()
    if ($svc.Status -ne 'Running') {
        & $sc start $svcName | Out-Null
        $wait = [Math]::Max(@START_MIN@, [Math]::Min(@START_WAIT@, (Get-Left)))
        $svc.WaitForStatus('Running', [TimeSpan]::FromSeconds($wait))
    }
    $flags = $flags -bor @SERVICE_STARTED@
} catch { $flags = $flags -bor @SERVICE_START_FAILED@ }
"#;

fn fill(template: &str, values: &[(&str, String)]) -> String {
    values.iter().fold(template.to_string(), |s, (k, v)| {
        s.replace(&format!("@{k}@"), v)
    })
}

/// Сценарий перезапуска (выполняется с правами администратора, передаётся через
/// `-EncodedCommand`). Ничего не пишет на диск: результат шагов — флаги [`flag`] в коде
/// завершения. `deadline` — срок запуска (секунды UTC): позже него сценарий ничего не делает.
/// Значения проверяются ещё раз здесь.
pub(crate) fn build_restart_script(plan: &RestartPlan, deadline: u64) -> Result<String, String> {
    validate_plan(plan)?;
    let mut s = fill(
        SCRIPT_HEAD,
        &[
            ("MARKER", flag::MARKER.to_string()),
            ("DEADLINE", deadline.to_string()),
            ("ABORTED_LATE", flag::ABORTED_LATE.to_string()),
            ("SCRIPT_MAX", SCRIPT_MAX_RUNTIME_SECS.to_string()),
        ],
    );
    // Остановка службы и USB — в общем блоке; запуск службы выполняется всегда отдельно,
    // чтобы непредвиденная ошибка не оставила службу остановленной.
    s.push_str("try {\n");
    if let Some(svc) = &plan.service {
        s.push_str(&fill(
            SCRIPT_SERVICE_STOP,
            &[
                ("SERVICE", q(svc)),
                ("STOP_WAIT", SERVICE_STOP_WAIT_SECS.to_string()),
                ("SERVICE_STOPPED", flag::SERVICE_STOPPED.to_string()),
                ("SERVICE_STOP_FAILED", flag::SERVICE_STOP_FAILED.to_string()),
            ],
        ));
    }
    if let Some(usb) = &plan.usb {
        let budget = USB_RESTART_WAIT_SECS
            + USB_SETTLE_SECS
            + if plan.service.is_some() {
                SERVICE_START_WAIT_SECS
            } else {
                0
            };
        s.push_str(&fill(
            SCRIPT_USB,
            &[
                ("DEVICE", q(&usb.instance_id)),
                ("USB_BUDGET", budget.to_string()),
                ("USB_WAIT_MS", (USB_RESTART_WAIT_SECS * 1000).to_string()),
                ("USB_SETTLE", USB_SETTLE_SECS.to_string()),
                ("USB_SKIPPED", flag::USB_SKIPPED.to_string()),
                ("USB_TIMEOUT", flag::USB_TIMEOUT.to_string()),
                ("USB_RESTARTED", flag::USB_RESTARTED.to_string()),
                ("USB_NEEDS_REBOOT", flag::USB_NEEDS_REBOOT.to_string()),
                ("USB_FAILED", flag::USB_FAILED.to_string()),
            ],
        ));
    }
    s.push_str(&format!(
        "}} catch {{ $flags = $flags -bor {} }}\n",
        flag::SCRIPT_ERROR
    ));
    if plan.service.is_some() {
        s.push_str(&fill(
            SCRIPT_SERVICE_START,
            &[
                ("START_MIN", SERVICE_START_MIN_WAIT_SECS.to_string()),
                ("START_WAIT", SERVICE_START_WAIT_SECS.to_string()),
                ("SERVICE_STARTED", flag::SERVICE_STARTED.to_string()),
                (
                    "SERVICE_START_FAILED",
                    flag::SERVICE_START_FAILED.to_string(),
                ),
            ],
        ));
    }
    s.push_str("exit $flags\n");
    Ok(s)
}

/// Итог сценария администратора по коду завершения.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScriptOutcome {
    pub steps: Vec<RestartStep>,
    /// Сценарий отказался работать: окно UAC подтверждено после срока.
    pub aborted_late: bool,
}

/// Разбор кода завершения сценария: шаги плана; ожидаемый, но не отмеченный шаг — ошибка.
pub(crate) fn decode_exit_code(plan: &RestartPlan, code: u32) -> ScriptOutcome {
    let has = |f: u32| code & f != 0;
    if !has(flag::MARKER) || code & !flag::ALL != 0 {
        return ScriptOutcome {
            steps: vec![RestartStep::new(
                "Сценарий администратора",
                false,
                format!("Сценарий не выполнен (код завершения {code}) — службы и устройства, вероятно, не перезапускались"),
            )],
            aborted_late: false,
        };
    }
    if has(flag::ABORTED_LATE) {
        return ScriptOutcome {
            steps: vec![RestartStep::new(
                "Права администратора",
                false,
                format!(
                    "Окно UAC подтверждено позже чем через {} с — ничего не перезапускалось. Повторите и подтвердите окно сразу",
                    UAC_CONFIRM_WINDOW.as_secs()
                ),
            )],
            aborted_late: true,
        };
    }
    let mut steps = Vec::new();
    if plan.service.is_some() {
        steps.push(if has(flag::SERVICE_STOPPED) {
            RestartStep::new("Остановка службы DualConnector", true, "Служба остановлена")
        } else if has(flag::SERVICE_STOP_FAILED) {
            RestartStep::new(
                "Остановка службы DualConnector",
                false,
                format!("Служба не остановилась за {SERVICE_STOP_WAIT_SECS} с"),
            )
        } else {
            RestartStep::new("Остановка службы DualConnector", false, "Шаг не выполнен")
        });
    }
    if let Some(usb) = &plan.usb {
        let name = format!("Перезапуск USB-устройства {}", usb.port);
        steps.push(if has(flag::USB_RESTARTED) {
            RestartStep::new(name, true, "USB-устройство перезапущено")
        } else if has(flag::USB_NEEDS_REBOOT) {
            RestartStep::new(
                name,
                true,
                "Windows завершит перезапуск устройства после перезагрузки компьютера (OpenKKM компьютер не перезагружает)",
            )
        } else if has(flag::USB_TIMEOUT) {
            RestartStep::new(
                name,
                false,
                format!("pnputil не завершился за {USB_RESTART_WAIT_SECS} с"),
            )
        } else if has(flag::USB_SKIPPED) {
            RestartStep::new(
                name,
                false,
                "Пропущен: истекло время, отведённое на перезапуск",
            )
        } else if has(flag::USB_FAILED) {
            RestartStep::new(name, false, "pnputil не смог перезапустить устройство")
        } else {
            RestartStep::new(name, false, "Шаг не выполнен")
        });
    }
    if plan.service.is_some() {
        steps.push(if has(flag::SERVICE_STARTED) {
            RestartStep::new("Запуск службы DualConnector", true, "Служба запущена")
        } else if has(flag::SERVICE_START_FAILED) {
            RestartStep::new(
                "Запуск службы DualConnector",
                false,
                "Служба не запустилась — запустите её вручную (services.msc)",
            )
        } else {
            RestartStep::new("Запуск службы DualConnector", false, "Шаг не выполнен")
        });
    }
    if has(flag::SCRIPT_ERROR) {
        steps.push(RestartStep::new(
            "Сценарий администратора",
            false,
            "Непредвиденная ошибка сценария",
        ));
    }
    ScriptOutcome {
        steps,
        aborted_late: false,
    }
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

    fn run_elevated(&self, script: &str, wait: Duration) -> Result<u32, String> {
        #[cfg(windows)]
        {
            win::run_elevated(script, wait)
        }
        #[cfg(not(windows))]
        {
            let _ = (script, wait);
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

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Запуск `powershell.exe` с правами администратора (`ShellExecuteExW("runas")`) и
    /// ожидание его завершения не дольше `wait` от начала запроса. Возвращает код
    /// завершения процесса. Сценарий передаётся только через `-EncodedCommand`: ни
    /// сценарий, ни отчёт на диск не пишутся.
    #[allow(unsafe_code)]
    pub(super) fn run_elevated(script: &str, wait: Duration) -> Result<u32, String> {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED};
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
        use windows_sys::Win32::UI::Shell::{
            ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
        const WAIT_OBJECT_0: u32 = 0;

        let started = std::time::Instant::now();
        let params = crate::diagnostics::elevated_powershell_params(script).ok_or_else(|| {
            "Слишком длинная команда для запуска от имени администратора".to_string()
        })?;
        let verb = to_wide("runas");
        let file = to_wide("powershell.exe");
        let params = to_wide(&params);
        // SAFETY: структура заполняется нулями (допустимое значение для всех полей), строки
        // живут до конца вызова; дескриптор процесса закрывается ниже.
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_HIDE;
        // SAFETY: `info` корректно заполнена; вызов блокируется до ответа на окно UAC.
        let launched = unsafe { ShellExecuteExW(&mut info) } != 0;
        if !launched {
            // SAFETY: чтение кода ошибки текущего потока.
            let err = unsafe { GetLastError() };
            return Err(if err == ERROR_CANCELLED {
                "Запрос прав администратора (UAC) отклонён — службы и устройства не перезапускались"
                    .to_string()
            } else {
                format!("Не удалось запустить PowerShell от имени администратора (ошибка {err}) — службы и устройства не перезапускались")
            });
        }
        let process = info.hProcess;
        if process == 0 {
            return Err(
                "Windows не вернула процесс администратора — результат перезапуска неизвестен"
                    .to_string(),
            );
        }
        let left = wait.saturating_sub(started.elapsed());
        let ms = u32::try_from(left.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: `process` — действующий дескриптор из ShellExecuteExW.
        let waited = unsafe { WaitForSingleObject(process, ms) };
        let mut code: u32 = 0;
        let got = waited == WAIT_OBJECT_0
            // SAFETY: дескриптор действителен, `code` — место для результата.
            && unsafe { GetExitCodeProcess(process, &mut code) } != 0;
        // SAFETY: дескриптор получен из ShellExecuteExW и закрывается один раз.
        unsafe { CloseHandle(process) };
        if got {
            Ok(code)
        } else {
            Err(format!(
                "Сценарий администратора не завершился за {} с — результат перезапуска неизвестен",
                wait.as_secs()
            ))
        }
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
    restart_with_host_within(mgr, num, host, elevated_wait_limit()).await
}

pub(crate) async fn restart_with_host_within(
    mgr: Arc<DeviceManager>,
    num: u32,
    host: Arc<dyn RestartHost>,
    elevated_wait: Duration,
) -> RestartReport {
    let task = tokio::spawn(run(Arc::clone(&mgr), num, host, elevated_wait));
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

/// Секунды UTC от 1970 г. через `after`.
fn epoch_secs_after(after: Duration) -> u64 {
    (std::time::SystemTime::now() + after)
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

async fn run(
    mgr: Arc<DeviceManager>,
    num: u32,
    host: Arc<dyn RestartHost>,
    elevated_wait: Duration,
) -> RestartReport {
    use RestartRefusal as R;
    if let Err(msg) = host.supported() {
        return RestartReport::refused(R::Unsupported, msg, Vec::new());
    }
    let Some((cfg, generation)) = mgr.device_slot(num) else {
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
    let Some(mut reservation) = mgr.begin_link_restart(&[num]) else {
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

    if validate_plan(&plan).is_err() {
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

    // Набор устройств не меняется до конца перезапуска: замена и удаление устройств
    // отклоняются (см. `DeviceManager::lock_devices`), приостановки адресуют конкретные
    // экземпляры акторов.
    let Some(device_set) = mgr.hold_device_set().await else {
        return RestartReport::refused(
            R::Busy,
            "Сейчас меняются настройки устройств — повторите перезапуск связи через минуту",
            Vec::new(),
        );
    };
    let slots = mgr.device_slots();
    if !slots
        .iter()
        .any(|(c, g)| c.num_device == num && *g == generation)
    {
        return RestartReport::refused(
            R::Busy,
            format!("Настройки терминала №{num} изменились — повторите перезапуск связи"),
            Vec::new(),
        );
    }
    // Служба DualConnector общая: на время её перезапуска приостанавливаются все терминалы,
    // работающие через неё на этом компьютере.
    let mut targets = vec![(num, generation)];
    if plan.service.is_some() {
        targets.extend(
            slots
                .iter()
                .filter(|(c, _)| c.num_device != num && uses_local_dualconnector(c))
                .map(|(c, g)| (c.num_device, *g)),
        );
    }
    let others: Vec<u32> = targets.iter().skip(1).map(|(n, _)| *n).collect();
    if let Err(other) = reservation.extend(&others) {
        return RestartReport::refused(
            R::Busy,
            format!(
                "Идёт перезапуск связи с терминалом №{other}, работающим через ту же службу DualConnector — дождитесь его завершения"
            ),
            Vec::new(),
        );
    }
    let mut suspensions = Vec::with_capacity(targets.len());
    for (n, g) in &targets {
        let other_busy = || {
            format!(
                "Через службу DualConnector идёт операция на терминале №{n} — дождитесь её завершения. Перезапуск связи не выполнялся"
            )
        };
        if *n != num && mgr.device_has_operation(*n) {
            // Уже приостановленные терминалы освобождаются удалением приостановок.
            drop(suspensions);
            return RestartReport::refused(R::Busy, other_busy(), Vec::new());
        }
        match mgr.suspend_device_link(*n, *g).await {
            Ok(s) => suspensions.push(s),
            Err(e) => {
                drop(suspensions);
                let text = e.to_string();
                let busy = mgr.device_has_operation(*n) || text.contains("идёт операция");
                if *n == num {
                    if busy {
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
                return RestartReport::refused(
                    R::Busy,
                    if busy {
                        other_busy()
                    } else {
                        format!(
                            "Терминал №{n}, работающий через ту же службу DualConnector, не освободил связь: {text}. Перезапуск связи не выполнялся"
                        )
                    },
                    Vec::new(),
                );
            }
        }
    }
    steps.push(RestartStep::new(
        "Освобождение порта",
        true,
        if others.is_empty() {
            "Соединение OpenKKM с терминалом закрыто".to_string()
        } else {
            format!(
                "Соединение OpenKKM с терминалом закрыто; через службу DualConnector также приостановлены терминалы {}",
                others
                    .iter()
                    .map(|n| format!("№{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        },
    ));

    // Сценарий администратора. Приостановки держатся, пока процесс не завершился или
    // не истёк `elevated_wait` (тогда сценарий доказуемо завершён или отказался работать).
    let deadline = epoch_secs_after(UAC_CONFIRM_WINDOW);
    let mut script_ran = false;
    match build_restart_script(&plan, deadline) {
        Err(e) => steps.push(RestartStep::new("Сценарий администратора", false, e)),
        Ok(script) => {
            let h = Arc::clone(&host);
            let elevated = tokio::time::timeout(
                elevated_wait,
                blocking(move || h.run_elevated(&script, elevated_wait)),
            )
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "Окно UAC не подтверждено или сценарий администратора не завершился за {} с — результат перезапуска неизвестен",
                    elevated_wait.as_secs()
                ))
            });
            match elevated {
                Ok(code) => {
                    let outcome = decode_exit_code(&plan, code);
                    script_ran = !outcome.aborted_late;
                    steps.extend(outcome.steps);
                }
                Err(e) => steps.push(RestartStep::new("Права администратора", false, e)),
            }
        }
    }

    // Переподключение: сначала терминал перезапуска, затем остальные терминалы службы.
    let mut suspensions = suspensions.into_iter();
    let mut resumed = Err(openkkm_core::OpenKkmError::Internal(
        "Приостановка терминала не найдена".into(),
    ));
    if let Some(own) = suspensions.next() {
        resumed = mgr.resume_device_link(own).await;
    }
    steps.push(match &resumed {
        Ok(()) => RestartStep::new("Переподключение", true, "Соединение открыто"),
        Err(e) => RestartStep::new("Переподключение", false, e.to_string()),
    });
    for s in suspensions {
        let other = s.num();
        let enabled = slots
            .iter()
            .any(|(c, _)| c.num_device == other && c.enabled);
        if let Err(e) = mgr.resume_device_link(s).await {
            if enabled {
                steps.push(RestartStep::new(
                    format!("Переподключение терминала №{other}"),
                    false,
                    e.to_string(),
                ));
            }
        }
    }
    drop(device_set);
    drop(reservation);

    // Проверка состояния без прав администратора.
    if script_ran {
        if let Some(name) = plan.service.clone() {
            let h = Arc::clone(&host);
            let running = blocking(move || Ok(h.dualconnector_service()))
                .await
                .ok()
                .flatten();
            steps.push(if running.as_deref() == Some(name.as_str()) {
                RestartStep::new("Состояние службы DualConnector", true, "Служба работает")
            } else {
                RestartStep::new(
                    "Состояние службы DualConnector",
                    false,
                    "Служба не работает — запустите её вручную (services.msc)",
                )
            });
        }
        if let Some(usb) = plan.usb.clone() {
            let h = Arc::clone(&host);
            let present = blocking(move || h.port_devices()).await.map(|d| {
                d.iter()
                    .any(|x| x.instance_id.eq_ignore_ascii_case(&usb.instance_id))
            });
            steps.push(match present {
                Ok(true) => RestartStep::new(
                    format!("Состояние USB-устройства {}", usb.port),
                    true,
                    "Устройство подключено",
                ),
                Ok(false) => RestartStep::new(
                    format!("Состояние USB-устройства {}", usb.port),
                    false,
                    "Устройство не найдено в Windows — переподключите кабель USB",
                ),
                Err(e) => {
                    RestartStep::new(format!("Состояние USB-устройства {}", usb.port), false, e)
                }
            });
        }
    }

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
    use openkkm_core::api::{CommandRequest, CommandResponse, ExecuteStatus, UnitListItem};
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

    const ALL_OK: u32 =
        flag::MARKER | flag::SERVICE_STOPPED | flag::USB_RESTARTED | flag::SERVICE_STARTED;

    #[test]
    fn script_quotes_values_restarts_in_order_and_never_reboots() -> R {
        let s = build_restart_script(&usb_plan(), 1_900_000_000)?;
        assert!(s.contains("$svcName = 'DCService'"));
        assert!(s.contains(r"$devId = 'USB\VID_1234&PID_0101\5&2A3B4C&0&2'"));
        assert!(s.contains("@('/restart-device', $devId)"));
        assert!(!s.to_ascii_lowercase().contains("/reboot"));
        assert!(!s.contains("Restart-Computer"));
        // Все подстановки выполнены.
        assert!(!s.contains("@MARKER@") && !s.contains("@SERVICE@") && !s.contains("@DEVICE@"));
        let stop = s.find("& $sc stop").ok_or("нет остановки")?;
        let usb = s.find("pnputil.exe").ok_or("нет pnputil")?;
        let start = s.find("& $sc start").ok_or("нет запуска")?;
        assert!(stop < usb && usb < start);
        // Запуск службы — вне общего блока: ошибка сценария не оставит службу остановленной.
        let catch_all = s
            .find(&format!("$flags -bor {} }}", flag::SCRIPT_ERROR))
            .ok_or("нет общего перехвата")?;
        assert!(usb < catch_all && catch_all < start);
        assert!(s.trim_end().ends_with("exit $flags"));
        // Только служба или только USB.
        let only_svc = build_restart_script(
            &RestartPlan {
                service: Some("DCService".into()),
                usb: None,
            },
            1,
        )?;
        assert!(!only_svc.contains("pnputil"));
        let only_usb = build_restart_script(
            &RestartPlan {
                service: None,
                usb: usb_plan().usb,
            },
            1,
        )?;
        assert!(!only_usb.contains("sc.exe stop") && !only_usb.contains("$svcName ="));
        assert!(!only_usb.contains("& $sc start"));
        Ok(())
    }

    #[test]
    fn script_checks_deadline_first_and_writes_no_files() -> R {
        let s = build_restart_script(&usb_plan(), 1_900_000_123)?;
        assert!(s.contains("$deadline = [int64]1900000123"));
        let check = s
            .find("if ($now -gt $deadline) { exit ($flags -bor 512) }")
            .ok_or("нет проверки срока")?;
        // Проверка срока — до любого действия.
        for action in ["& $sc stop", "pnputil.exe", "& $sc start", "Get-Service"] {
            assert!(check < s.find(action).ok_or(action)?, "{action}");
        }
        assert!(s.contains(&format!("$hard = $now + {SCRIPT_MAX_RUNTIME_SECS}")));
        // Каждый шаг ждёт ограниченное время.
        assert!(s.contains(&format!(
            "WaitForStatus('Stopped', [TimeSpan]::FromSeconds({SERVICE_STOP_WAIT_SECS}))"
        )));
        assert!(s.contains(&format!("WaitForExit({})", USB_RESTART_WAIT_SECS * 1000)));
        assert!(s.contains("$p.Kill()"));
        assert!(s.contains("WaitForStatus('Running', [TimeSpan]::FromSeconds($wait))"));
        // Ни сценарий, ни отчёт не пишут на диск и не обращаются к временным каталогам.
        let lower = s.to_ascii_lowercase();
        for forbidden in [
            "out-file",
            "set-content",
            "add-content",
            "new-item",
            "move-item",
            "copy-item",
            "writealltext",
            "writeallbytes",
            "[io.file]",
            "$env:temp",
            "$env:tmp",
            "gettemppath",
            "appdata",
            "redirectstandardoutput",
            " > ",
            ">>",
        ] {
            assert!(!lower.contains(forbidden), "{forbidden}");
        }
        Ok(())
    }

    /// Настоящий PowerShell (без прав администратора): сценарий разбирается без ошибок, а
    /// со сроком в прошлом сразу завершается кодом «поздно», ничего не делая.
    #[cfg(windows)]
    #[test]
    fn powershell_parses_script_and_late_start_aborts() -> R {
        use std::os::windows::process::CommandExt;
        let script = build_restart_script(&usb_plan(), 1)?;
        let check = format!(
            "$e = $null; $null = [System.Management.Automation.Language.Parser]::ParseInput({}, [ref]$null, [ref]$e); exit $e.Count",
            q(&script)
        );
        let run = |s: &str| {
            std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-EncodedCommand",
                    &crate::diagnostics::encode_powershell_command(s),
                ])
                .creation_flags(0x0800_0000)
                .status()
        };
        assert_eq!(run(&check)?.code(), Some(0), "ошибки разбора сценария");
        let code = run(&script)?.code().ok_or("нет кода")?;
        assert_eq!(code as u32, flag::MARKER | flag::ABORTED_LATE);
        Ok(())
    }

    #[test]
    fn step_waits_fit_into_script_limit() {
        let steps = SERVICE_STOP_WAIT_SECS
            + USB_RESTART_WAIT_SECS
            + USB_SETTLE_SECS
            + SERVICE_START_WAIT_SECS;
        assert!(steps + 5 <= SCRIPT_MAX_RUNTIME_SECS, "{steps}");
        assert!(
            elevated_wait_limit()
                > UAC_CONFIRM_WINDOW + Duration::from_secs(SCRIPT_MAX_RUNTIME_SECS)
        );
        assert!(elevated_wait_limit() <= Duration::from_secs(300));
    }

    #[test]
    fn script_refuses_bad_service_names_and_instance_ids() {
        assert!(build_restart_script(&RestartPlan::default(), 1).is_err());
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
            assert!(build_restart_script(&plan, 1).is_err(), "{name:?}");
        }
        for id in [
            r"ACPI\PNP0501\1",
            r"PCI\VEN_8086&DEV_1234\3&1",
            r"ROOT\PORTS\0000",
            r"USB\",
            r"USB\VID_1&PID_2\1' ; calc",
            r"USB\VID_1&PID_2 X",
            "USB\\VID_1\"x",
            r"USB\VID_1@MARKER@",
        ] {
            let plan = RestartPlan {
                service: None,
                usb: Some(UsbTarget {
                    port: "COM3".into(),
                    instance_id: id.into(),
                }),
            };
            assert!(build_restart_script(&plan, 1).is_err(), "{id:?}");
        }
        let bad_port = RestartPlan {
            service: None,
            usb: Some(UsbTarget {
                port: "LPT1".into(),
                instance_id: r"USB\VID_1&PID_2\1".into(),
            }),
        };
        assert!(build_restart_script(&bad_port, 1).is_err());
        assert!(is_restartable_instance_id(
            r"FTDIBUS\VID_0403+PID_6001+A12345A\0000"
        ));
        assert!(is_valid_service_name("DualConnector_Service.1"));
    }

    #[test]
    fn exit_code_flags_become_steps() {
        let plan = usb_plan();
        let ok = decode_exit_code(&plan, ALL_OK);
        assert!(!ok.aborted_late);
        assert_eq!(ok.steps.len(), 3);
        assert!(ok.steps.iter().all(|s| s.ok), "{:?}", ok.steps);
        assert_eq!(ok.steps[1].name, "Перезапуск USB-устройства COM5");

        // 3010 — предупреждение, не ошибка; незапущенная служба — ошибка.
        let warn = decode_exit_code(
            &plan,
            flag::MARKER | flag::SERVICE_STOPPED | flag::USB_NEEDS_REBOOT,
        );
        assert!(warn.steps[0].ok && warn.steps[1].ok && !warn.steps[2].ok);
        assert!(warn.steps[1].result.contains("перезагрузки"));
        assert_eq!(warn.steps[2].result, "Шаг не выполнен");

        let failed = decode_exit_code(
            &plan,
            flag::MARKER
                | flag::SERVICE_STOP_FAILED
                | flag::USB_TIMEOUT
                | flag::SERVICE_START_FAILED
                | flag::SCRIPT_ERROR,
        );
        assert_eq!(failed.steps.len(), 4);
        assert!(failed.steps.iter().all(|s| !s.ok));
        assert!(failed.steps[1].result.contains("30 с"));

        let skipped = decode_exit_code(
            &plan,
            flag::MARKER | flag::SERVICE_STOPPED | flag::USB_SKIPPED | flag::SERVICE_STARTED,
        );
        assert!(!skipped.steps[1].ok && skipped.steps[1].result.contains("Пропущен"));

        let late = decode_exit_code(&plan, flag::MARKER | flag::ABORTED_LATE);
        assert!(late.aborted_late);
        assert_eq!(late.steps.len(), 1);
        assert!(!late.steps[0].ok && late.steps[0].result.contains("ничего не перезапускалось"));

        // Код самого PowerShell (без признака) и неизвестные биты — ошибка сценария.
        for code in [0, 1, 0xFFFF_FFFF, flag::MARKER | 0x8000] {
            let bad = decode_exit_code(&plan, code);
            assert!(!bad.aborted_late);
            assert_eq!(bad.steps.len(), 1, "{code:#x}");
            assert!(!bad.steps[0].ok);
        }
        // Шаги только своего плана.
        let only_usb = RestartPlan {
            service: None,
            usb: plan.usb.clone(),
        };
        let s = decode_exit_code(&only_usb, flag::MARKER | flag::USB_RESTARTED);
        assert_eq!(s.steps.len(), 1);
        assert!(s.steps[0].ok);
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

    // ---- Сценарий целиком с подменой окружения (без повышения прав) ----

    struct FakeHost {
        events: Events,
        supported: bool,
        service: Option<String>,
        devices: Vec<PortDevice>,
        script: Mutex<Option<String>>,
        exit: Mutex<Result<u32, String>>,
        /// Сколько «выполняется» сценарий администратора.
        delay: Duration,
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
        fn run_elevated(&self, script: &str, wait: Duration) -> Result<u32, String> {
            push(&self.events, "elevated");
            assert!(wait >= Duration::from_millis(1));
            if let Ok(mut s) = self.script.lock() {
                *s = Some(script.to_string());
            }
            std::thread::sleep(self.delay);
            push(&self.events, "elevated-done");
            self.exit
                .lock()
                .map(|r| r.clone())
                .unwrap_or_else(|_| Err("отравлено".into()))
        }
    }

    impl FakeHost {
        fn script(&self) -> String {
            self.script
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default()
                .unwrap_or_default()
        }
    }

    struct Driver {
        cfg: DeviceConfig,
        events: Events,
        busy: Arc<AtomicBool>,
        exec_delay: Duration,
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
            tokio::time::sleep(self.exec_delay).await;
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

    struct Dev {
        events: Events,
        busy: Arc<AtomicBool>,
    }

    struct Setup {
        mgr: Arc<DeviceManager>,
        events: Events,
        busy: Arc<AtomicBool>,
    }

    fn device_cfg(num: u32, transport: TransportConfig) -> DeviceConfig {
        DeviceConfig {
            num_device: num,
            id_device: format!("inpas-{num}"),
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
        }
    }

    fn add_device(
        mgr: &DeviceManager,
        num: u32,
        transport: TransportConfig,
        exec_delay: Duration,
    ) -> Result<Dev, Box<dyn std::error::Error>> {
        let cfg = device_cfg(num, transport);
        let events: Events = Arc::default();
        let busy: Arc<AtomicBool> = Arc::default();
        mgr.spawn_actor_with_driver(
            cfg.clone(),
            Box::new(Driver {
                cfg,
                events: Arc::clone(&events),
                busy: Arc::clone(&busy),
                exec_delay,
            }),
        )?;
        Ok(Dev { events, busy })
    }

    fn manager() -> Result<Arc<DeviceManager>, Box<dyn std::error::Error>> {
        let mut app = AppConfig::default();
        app.server.allow_emulator = true;
        app.server.data_dir.clear();
        app.telemetry.enabled = false;
        Ok(DeviceManager::new(app, None)?)
    }

    fn setup(transport: TransportConfig) -> Result<Setup, Box<dyn std::error::Error>> {
        let mgr = manager()?;
        let d = add_device(&mgr, 7, transport, Duration::ZERO)?;
        Ok(Setup {
            mgr,
            events: d.events,
            busy: d.busy,
        })
    }

    fn serial(port: &str) -> TransportConfig {
        TransportConfig::Serial {
            port: port.into(),
            baud_rate: 115_200,
            timeout_ms: 5_000,
        }
    }

    fn http(url: &str) -> TransportConfig {
        TransportConfig::Http {
            url: url.into(),
            timeout_ms: 60_000,
        }
    }

    fn fake_with(
        events: &Events,
        service: Option<&str>,
        exit: Result<u32, String>,
        delay: Duration,
    ) -> Arc<FakeHost> {
        Arc::new(FakeHost {
            events: Arc::clone(events),
            supported: true,
            service: service.map(str::to_string),
            devices: parse_port_devices(
                "USB\\VID_1234&PID_0101\\5&1\tCOM5\tPAX (COM5)\nACPI\\PNP0501\\1\tCOM1\tПорт (COM1)",
            ),
            script: Mutex::new(None),
            exit: Mutex::new(exit),
            delay,
        })
    }

    fn fake(events: &Events, service: Option<&str>) -> Arc<FakeHost> {
        fake_with(events, service, Ok(ALL_OK), Duration::ZERO)
    }

    async fn wait_for(events: &Events, what: &str) {
        for _ in 0..300 {
            if snapshot(events).iter().any(|e| e == what) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_init(events: &Events) {
        wait_for(events, "init").await;
    }

    fn test_req(num: u32, id: &str) -> Result<CommandRequest, serde_json::Error> {
        serde_json::from_value(serde_json::json!({
            "Command": "DeviceTest", "NumDevice": num, "IdCommand": id
        }))
    }

    async fn exec(
        mgr: &Arc<DeviceManager>,
        num: u32,
    ) -> Result<CommandResponse, serde_json::Error> {
        let req = test_req(num, &format!("t-{}", uuid::Uuid::new_v4()))?;
        Ok(mgr.execute_command(req).await)
    }

    /// Дождаться, пока команды на устройстве снова выполняются (приостановка снята).
    async fn wait_resumed(mgr: &Arc<DeviceManager>, num: u32) -> R {
        for _ in 0..200 {
            if exec(mgr, num).await?.status == ExecuteStatus::Ok {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err(format!("устройство №{num} осталось приостановленным").into())
    }

    fn generation(mgr: &DeviceManager, num: u32) -> Result<u64, &'static str> {
        mgr.device_slot(num).map(|(_, g)| g).ok_or("нет слота")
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
            [
                "reset",
                "elevated",
                "elevated-done",
                "reset",
                "init",
                "exec:DeviceTest"
            ]
        );
        let script = host.script();
        // Терминал на COM — служба DualConnector не трогается.
        assert!(script.contains("pnputil") && !script.contains("$svcName ="));
        assert!(script.contains(r"'USB\VID_1234&PID_0101\5&1'"));
        assert!(report
            .steps
            .iter()
            .any(|st| st.name == "Состояние USB-устройства COM5" && st.ok));
        // Слот свободен для следующего перезапуска, изменения устройств разрешены.
        assert!(s.mgr.begin_link_restart(&[7]).is_some());
        // Аренда снята явно: позднее закрытие не переподключает устройство ещё раз.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(snapshot(&s.events).len(), ev.len());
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

        let held = s.mgr.begin_link_restart(&[7]);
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
        let susp = s.mgr.suspend_device_link(7, generation(&s.mgr, 7)?).await?;
        let resp = exec(&s.mgr, 7).await?;
        assert_ne!(resp.status, ExecuteStatus::Ok);
        assert!(resp.error.contains("перезапуск связи"), "{}", resp.error);
        // Плановое переподключение порт не открывает.
        let before = snapshot(&s.events).len();
        s.mgr.reconnect_all_devices().await;
        let after = snapshot(&s.events);
        assert_eq!(after.len(), before, "{after:?}");
        assert!(!after.iter().any(|e| e.starts_with("exec:")));
        // Вторая приостановка того же актора отклоняется.
        assert!(s
            .mgr
            .suspend_device_link(7, generation(&s.mgr, 7)?)
            .await
            .is_err());
        s.mgr.resume_device_link(susp).await?;
        assert_eq!(exec(&s.mgr, 7).await?.status, ExecuteStatus::Ok);
        s.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn dropped_suspension_resumes_automatically() -> R {
        let s = setup(serial("COM5"))?;
        wait_init(&s.events).await;
        let susp = s.mgr.suspend_device_link(7, generation(&s.mgr, 7)?).await?;
        assert_ne!(exec(&s.mgr, 7).await?.status, ExecuteStatus::Ok);
        // Вызывающий ушёл без Resume (ошибка, отмена задачи) — актор переподключается сам.
        drop(susp);
        wait_resumed(&s.mgr, 7).await?;
        let ev = snapshot(&s.events);
        assert!(ev.iter().filter(|e| *e == "init").count() >= 2, "{ev:?}");
        s.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn suspend_reply_timeout_never_leaves_actor_suspended() -> R {
        let mgr = manager()?;
        let d = add_device(&mgr, 7, serial("COM5"), Duration::from_millis(300))?;
        wait_init(&d.events).await;
        // Актор занят командой: приостановка встаёт в очередь, ответа не дождались.
        let busy_mgr = Arc::clone(&mgr);
        let running = tokio::spawn(async move { exec(&busy_mgr, 7).await });
        wait_for(&d.events, "exec:DeviceTest").await;
        let res = mgr
            .suspend_device_link_within(7, generation(&mgr, 7)?, Duration::from_millis(50))
            .await;
        assert!(res.is_err());
        assert_eq!(running.await??.status, ExecuteStatus::Ok);
        // Актор обработал запоздавшую приостановку после команды и проигнорировал её.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let resp = exec(&mgr, 7).await?;
        assert_eq!(resp.status, ExecuteStatus::Ok, "{}", resp.error);
        assert!(!snapshot(&d.events).iter().any(|e| e == "reset"));
        mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn suspension_addresses_specific_actor_generation() -> R {
        let s = setup(serial("COM5"))?;
        wait_init(&s.events).await;
        let g = generation(&s.mgr, 7)?;
        let err = s.mgr.suspend_device_link(7, g + 1_000).await.err();
        assert!(
            err.as_ref()
                .is_some_and(|e| e.to_string().contains("заменено")),
            "{err:?}"
        );
        let susp = s.mgr.suspend_device_link(7, g).await?;
        // Слот заменён другим экземпляром (минуя проверки — как при сбое синхронизации).
        assert!(s.mgr.stop_slot(7).await?);
        let fresh = add_device(&s.mgr, 7, serial("COM5"), Duration::ZERO)?;
        wait_init(&fresh.events).await;
        assert_ne!(generation(&s.mgr, 7)?, g);
        let res = s.mgr.resume_device_link(susp).await;
        assert!(res.is_err_and(|e| e.to_string().contains("заменено")));
        // Новый экземпляр не затронут.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(snapshot(&fresh.events), ["init"]);
        assert_eq!(exec(&s.mgr, 7).await?.status, ExecuteStatus::Ok);
        s.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn device_changes_are_refused_during_restart() -> R {
        let s = setup(serial("COM5"))?;
        wait_init(&s.events).await;
        let held = s.mgr.begin_link_restart(&[7]).ok_or("занято")?;
        let removed = s.mgr.remove_device(7).await;
        assert!(
            removed
                .as_ref()
                .is_err_and(|e| e.to_string().contains("перезапуск связи")),
            "{removed:?}"
        );
        let upserted = s.mgr.upsert_device(device_cfg(7, serial("COM6"))).await;
        assert!(
            upserted
                .as_ref()
                .is_err_and(|e| e.to_string().contains("перезапуск связи")),
            "{upserted:?}"
        );
        assert!(s.mgr.device_slot(7).is_some());
        // Набор устройств удерживается: изменение не начинается, пока держится чтение.
        drop(held);
        let set = s.mgr.hold_device_set().await.ok_or("нет блокировки")?;
        let blocked = s.mgr.remove_device(7).await;
        assert!(blocked.is_err(), "{blocked:?}");
        drop(set);
        assert!(s.mgr.remove_device(7).await?);
        s.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn shared_dualconnector_terminals_are_suspended_together() -> R {
        let mgr = manager()?;
        let own = add_device(&mgr, 7, http("http://127.0.0.1:9015"), Duration::ZERO)?;
        let shared = add_device(
            &mgr,
            8,
            TransportConfig::Http {
                url: String::new(),
                timeout_ms: 60_000,
            },
            Duration::ZERO,
        )?;
        let remote = add_device(&mgr, 9, http("http://192.168.1.20:9015"), Duration::ZERO)?;
        for d in [&own, &shared, &remote] {
            wait_init(&d.events).await;
        }
        let host = fake_with(
            &own.events,
            Some("DCService"),
            Ok(flag::MARKER | flag::SERVICE_STOPPED | flag::SERVICE_STARTED),
            Duration::from_millis(400),
        );
        let run_mgr = Arc::clone(&mgr);
        let run_host = Arc::clone(&host);
        let restart = tokio::spawn(async move { restart_with_host(run_mgr, 7, run_host).await });
        wait_for(&own.events, "elevated").await;
        // Пока служба перезапускается, терминал №8 той же службы не начинает операций,
        // терминал №9 (служба на другом компьютере) работает.
        let r8 = exec(&mgr, 8).await?;
        assert!(r8.error.contains("перезапуск связи"), "{}", r8.error);
        assert_eq!(exec(&mgr, 9).await?.status, ExecuteStatus::Ok);
        // Изменение устройств во время перезапуска отклоняется.
        assert!(mgr
            .remove_device(8)
            .await
            .is_err_and(|e| e.to_string().contains("перезапуск связи")));
        let report = restart.await?;
        assert!(report.ok, "{report:?}");
        assert!(host.script().contains("$svcName = 'DCService'"));
        assert!(report
            .steps
            .iter()
            .any(|st| st.result.contains("также приостановлены терминалы №8")));
        assert_eq!(exec(&mgr, 8).await?.status, ExecuteStatus::Ok);
        let ev8 = snapshot(&shared.events);
        assert!(ev8.iter().filter(|e| *e == "reset").count() >= 2, "{ev8:?}");
        assert!(!snapshot(&remote.events).iter().any(|e| e == "reset"));
        mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn busy_shared_terminal_refuses_and_releases_suspended() -> R {
        let mgr = manager()?;
        let own = add_device(&mgr, 7, http("http://localhost:9015"), Duration::ZERO)?;
        let shared = add_device(&mgr, 8, http("http://127.0.0.1:9015"), Duration::ZERO)?;
        wait_init(&own.events).await;
        wait_init(&shared.events).await;
        // На №8 идёт оплата (признак виден актору при приостановке).
        shared.busy.store(true, Ordering::SeqCst);
        let host = fake(&own.events, Some("DCService"));
        let report = restart_with_host(Arc::clone(&mgr), 7, host).await;
        assert_eq!(report.refusal, Some(RestartRefusal::Busy), "{report:?}");
        assert!(report.message.contains("№8"), "{}", report.message);
        assert!(!snapshot(&own.events).iter().any(|e| e == "elevated"));
        // №7 уже был приостановлен — приостановка снята, терминал снова работает.
        wait_resumed(&mgr, 7).await?;
        // Соединение №8 не закрывалось.
        assert!(!snapshot(&shared.events).iter().any(|e| e == "reset"));
        // Изменения устройств снова разрешены.
        assert!(mgr.begin_link_restart(&[7, 8]).is_some());
        shared.busy.store(false, Ordering::SeqCst);
        mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn late_uac_and_elevation_errors_resume_terminal() -> R {
        let s = setup(serial("COM5"))?;
        wait_init(&s.events).await;
        let late = fake_with(
            &s.events,
            None,
            Ok(flag::MARKER | flag::ABORTED_LATE),
            Duration::ZERO,
        );
        let report = restart_with_host(Arc::clone(&s.mgr), 7, late).await;
        assert!(!report.ok, "{report:?}");
        assert!(report
            .steps
            .iter()
            .any(|st| st.result.contains("ничего не перезапускалось")));
        // Проверка состояния после отказавшегося сценария не выполняется.
        assert!(!report
            .steps
            .iter()
            .any(|st| st.name.starts_with("Состояние")));
        assert_eq!(exec(&s.mgr, 7).await?.status, ExecuteStatus::Ok);

        let denied = fake_with(
            &s.events,
            None,
            Err("Запрос прав администратора (UAC) отклонён".into()),
            Duration::ZERO,
        );
        let report = restart_with_host(Arc::clone(&s.mgr), 7, denied).await;
        assert!(!report.ok && report.link_ok, "{report:?}");
        assert!(report
            .steps
            .iter()
            .any(|st| st.name == "Права администратора" && !st.ok));
        assert_eq!(exec(&s.mgr, 7).await?.status, ExecuteStatus::Ok);
        s.mgr.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn elevated_wait_limit_keeps_suspension_until_expired() -> R {
        let s = setup(serial("COM5"))?;
        wait_init(&s.events).await;
        // Процесс «не завершается» дольше предела: терминал приостановлен до предела,
        // затем переподключается, результат — ошибка.
        let slow = fake_with(&s.events, None, Ok(ALL_OK), Duration::from_millis(1_500));
        let run_mgr = Arc::clone(&s.mgr);
        let started = std::time::Instant::now();
        let restart = tokio::spawn(async move {
            restart_with_host_within(run_mgr, 7, slow, Duration::from_millis(200)).await
        });
        wait_for(&s.events, "elevated").await;
        assert!(exec(&s.mgr, 7).await?.error.contains("перезапуск связи"));
        let report = restart.await?;
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(started.elapsed() < Duration::from_millis(1_400));
        assert!(!report.ok, "{report:?}");
        assert!(report
            .steps
            .iter()
            .any(|st| st.name == "Права администратора" && !st.ok));
        assert_eq!(exec(&s.mgr, 7).await?.status, ExecuteStatus::Ok);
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

        let s = setup(http("http://127.0.0.1:9015"))?;
        wait_init(&s.events).await;
        let host = fake_with(
            &s.events,
            Some("DCService"),
            Ok(flag::MARKER | flag::SERVICE_STOPPED | flag::SERVICE_STARTED),
            Duration::ZERO,
        );
        let report = restart_with_host(Arc::clone(&s.mgr), 7, host.clone()).await;
        assert!(report.ok && report.link_ok, "{report:?}");
        let script = host.script();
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
            exit: Mutex::new(Ok(ALL_OK)),
            delay: Duration::ZERO,
        });
        let report = restart_with_host(Arc::clone(&s.mgr), 7, host).await;
        assert_eq!(report.refusal, Some(RestartRefusal::Unsupported));
        assert_eq!(SystemRestartHost.supported().is_ok(), cfg!(windows));
        s.mgr.shutdown_all().await;
        Ok(())
    }
}
