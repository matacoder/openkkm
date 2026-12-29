//! Мониторинг парка касс (FLT-01): «пульс» точки на сервер парка сети.
//!
//! * Выключен по умолчанию (`[fleet] enabled = false`): задача не запускается, сетевых
//!   обращений нет.
//! * Полностью отделён от обезличенной телеметрии ([`crate::telemetry`]): свой адрес,
//!   свой токен, свой набор полей.
//! * Никогда не влияет на кассовые операции: отдельная задача Tokio, снимки состояния
//!   устройств читаются без блокировок (`watch`), у запроса жёсткие тайм-ауты, ответ
//!   читается с ограничением размера. Очереди накопления нет: при каждом «пульсе»
//!   отправляется свежее состояние (очередь на одно сообщение), поэтому недоступный
//!   сервер парка не занимает память. При ошибках — экспоненциальная пауза до интервала.

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use openkkm_core::config::{DeviceKind, FleetConfig};
use openkkm_core::driver::{DeviceHealth, DeviceStatusSnapshot};
use openkkm_fleet::auth::{serial_pseudonym, MIN_TOKEN_LEN};
use openkkm_fleet::protocol::{
    clip, is_valid_point_id, DeviceLink, FleetDevice, FleetHeartbeat, HEARTBEAT_PATH, MAX_DEVICES,
    MAX_HEARTBEAT_BYTES, SCHEMA_VERSION,
};
use openkkm_fleet::window::UpdateWindow;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

use crate::telemetry::{sanitize_device_kind, sanitize_error_message, sanitize_free_text};

/// Наименьший и наибольший интервал «пульса», с.
pub const MIN_INTERVAL_SECS: u64 = 60;
pub const MAX_INTERVAL_SECS: u64 = 3600;
/// Наибольший размер ответа сервера парка, байт.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Устройство точки для «пульса»: тип из конфигурации и живой снимок состояния.
#[derive(Debug, Clone)]
pub struct FleetDeviceInput {
    pub kind: DeviceKind,
    pub snapshot: DeviceStatusSnapshot,
}

/// Источник состояния устройств (реализуется менеджером устройств; в тестах — заглушка).
/// Вызов должен быть быстрым и не ждать устройств.
pub trait FleetSource: Send + Sync {
    fn fleet_devices(&self) -> Vec<FleetDeviceInput>;
}

impl FleetSource for crate::manager::DeviceManager {
    fn fleet_devices(&self) -> Vec<FleetDeviceInput> {
        crate::manager::DeviceManager::fleet_devices(self)
    }
}

/// Куда передать окно обновлений из ответа сервера парка.
pub type WindowSink = Arc<dyn Fn(Option<UpdateWindow>) + Send + Sync>;

/// Проверенные настройки отправки.
#[derive(Debug, Clone)]
pub struct FleetTarget {
    pub url: String,
    pub point_id: String,
    pub token: String,
    pub interval: Duration,
    pub send_serial_number: bool,
    pub respect_update_window: bool,
}

/// Проверка `[fleet]`. `Ok(None)` — мониторинг выключен; `Err` — включён, но настроен
/// неверно (текст для журнала и веб-интерфейса, без токена).
pub fn validate(cfg: &FleetConfig) -> Result<Option<FleetTarget>, String> {
    if !cfg.enabled {
        return Ok(None);
    }
    let url = cfg.server_url.trim().trim_end_matches('/');
    let lower = url.to_ascii_lowercase();
    let scheme_ok =
        lower.starts_with("https://") || (cfg.allow_insecure_http && lower.starts_with("http://"));
    if !scheme_ok {
        return Err(if lower.starts_with("http://") {
            "Мониторинг парка: адрес сервера должен начинаться с https:// (http:// — только при allow_insecure_http = true)".into()
        } else {
            "Мониторинг парка: не задан или некорректен адрес сервера парка (server_url)".into()
        });
    }
    // Разбор тем же разборщиком, что у HTTP-клиента: адрес, который клиент не примет
    // (например, порт 99999), не сохраняется — иначе отправка никогда бы не состоялась, а
    // автоустановка вечно ждала бы первого ответа сервера парка.
    let parsed = parse_server_url(url).ok_or_else(|| {
        "Мониторинг парка: некорректный адрес сервера парка (server_url): проверьте хост и порт (1–65535)".to_string()
    })?;
    if parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || url.contains(['?', '#', ' '])
    {
        return Err("Мониторинг парка: адрес сервера парка — только схема, хост, порт и путь, без логина и параметров".into());
    }
    if !is_valid_point_id(cfg.point_id.trim()) {
        return Err("Мониторинг парка: некорректный идентификатор точки (point_id): латиница, цифры, «-», «_», «.», до 64 символов".into());
    }
    let token = cfg.token.trim();
    if token.chars().count() < MIN_TOKEN_LEN {
        return Err(format!(
            "Мониторинг парка: токен точки (token) не задан или короче {MIN_TOKEN_LEN} символов"
        ));
    }
    // Токен уходит в заголовке Authorization: недопустимый там символ (перевод строки,
    // управляющий символ, не ASCII) сделал бы каждый запрос невозможным.
    if !token.is_ascii()
        || reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).is_err()
    {
        return Err("Мониторинг парка: токен точки (token) содержит недопустимые символы — допустимы только видимые символы ASCII (латиница, цифры, знаки)".into());
    }
    let full = format!("{url}{HEARTBEAT_PATH}");
    if parse_server_url(&full).is_none() {
        return Err("Мониторинг парка: некорректный адрес сервера парка (server_url)".into());
    }
    Ok(Some(FleetTarget {
        url: full,
        point_id: cfg.point_id.trim().to_string(),
        token: token.to_string(),
        interval: Duration::from_secs(
            cfg.interval_secs
                .clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS),
        ),
        send_serial_number: cfg.send_serial_number,
        respect_update_window: cfg.respect_update_window,
    }))
}

/// Только латиница, цифры и `._-` и пробел — для версий прошивки и ФФД.
fn safe_token(s: &str, max: usize) -> String {
    clip(
        s.trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' '))
            .collect::<String>()
            .trim(),
        max,
    )
}

fn kind_name(kind: DeviceKind) -> String {
    let raw = serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    sanitize_device_kind(&raw)
}

/// Дата из ответа ККТ (`2028-12-31T23:59:59` и т. п.); «нулевые» даты — `None`.
fn parse_date(s: &str) -> Option<NaiveDate> {
    let d = NaiveDate::parse_from_str(s.get(..10)?, "%Y-%m-%d").ok()?;
    (d > NaiveDate::from_ymd_opt(2000, 1, 1)?).then_some(d)
}

/// Время документа: с часовым поясом или местное время кассы.
fn parse_device_datetime(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc)).filter(|t| t.timestamp() > 946_684_800);
    }
    let naive = [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
    ]
    .iter()
    .find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())?;
    let t = Local
        .from_local_datetime(&naive)
        .earliest()?
        .with_timezone(&Utc);
    (t.timestamp() > 946_684_800).then_some(t)
}

fn link(h: DeviceHealth) -> DeviceLink {
    match h {
        DeviceHealth::Online => DeviceLink::Online,
        DeviceHealth::Degraded => DeviceLink::Degraded,
        DeviceHealth::Offline => DeviceLink::Offline,
        DeviceHealth::Disabled => DeviceLink::Disabled,
    }
}

fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

/// Показатели одного устройства. Только поля белого списка; свободный текст —
/// после обезличивания. ИНН, номер ФН, регистрационный номер, адрес, организация и
/// содержимое чеков в сообщение не попадают.
pub fn build_device(
    target: &FleetTarget,
    input: &FleetDeviceInput,
    now: DateTime<Utc>,
) -> FleetDevice {
    let snap = &input.snapshot;
    let u = &snap.unit_info;
    let fiscal = input.kind.is_fiscal();
    let serial = u.kkt_number.trim();
    let (serial_open, serial_hash) = if serial.is_empty() {
        (None, None)
    } else if target.send_serial_number {
        (non_empty(safe_token(serial, 32).replace(' ', "")), None)
    } else {
        (None, Some(serial_pseudonym(&target.token, serial)))
    };
    let unsent = if fiscal { u.ofd_num_error_doc } else { 0 };
    let oldest_age = (unsent > 0)
        .then(|| parse_device_datetime(&u.ofd_date_error_doc))
        .flatten()
        .map(|t| u64::try_from((now - t).num_seconds()).unwrap_or_default());
    FleetDevice {
        num_device: snap.num_device,
        kind: kind_name(input.kind),
        model: sanitize_free_text(&snap.name, 64),
        link: link(snap.health),
        fiscal,
        serial: serial_open,
        serial_hash,
        firmware: safe_token(&u.firmware_version, 64),
        ffd_version: if fiscal {
            safe_token(&u.ffd_version, 16)
        } else {
            String::new()
        },
        fn_expires_on: if fiscal {
            parse_date(&u.fn_date_end)
        } else {
            None
        },
        fn_memory_almost_full: fiscal && u.fn_mem_overflowl,
        ofd_unsent_count: unsent,
        ofd_oldest_unsent_age_secs: oldest_age,
        ofd_error: if fiscal {
            non_empty(sanitize_error_message(&u.ofd_error))
        } else {
            None
        },
        last_error: snap
            .last_error
            .as_deref()
            .map(sanitize_error_message)
            .and_then(non_empty),
        paper_out: u.paper_over,
    }
}

/// «Пульс» точки из текущего состояния устройств.
pub fn build_heartbeat(
    target: &FleetTarget,
    devices: &[FleetDeviceInput],
    now: DateTime<Utc>,
) -> FleetHeartbeat {
    FleetHeartbeat {
        schema: SCHEMA_VERSION,
        point_id: target.point_id.clone(),
        openkkm_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        sent_at: now,
        devices: devices
            .iter()
            .take(MAX_DEVICES)
            .map(|d| build_device(target, d, now))
            .collect(),
    }
}

/// Тело запроса не больше [`MAX_HEARTBEAT_BYTES`]: при превышении отбрасываются
/// последние устройства.
fn encode(mut hb: FleetHeartbeat) -> Result<Vec<u8>, String> {
    loop {
        let body = serde_json::to_vec(&hb).map_err(|e| e.to_string())?;
        if body.len() <= MAX_HEARTBEAT_BYTES || hb.devices.pop().is_none() {
            return Ok(body);
        }
    }
}

/// Адрес сервера для показа: только схема и хост с портом.
pub fn display_server(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return String::new();
    };
    let host = rest.split('/').next().unwrap_or_default();
    format!("{scheme}://{host}")
}

/// Разбор адреса сервера парка тем же разборщиком, что у HTTP-клиента (только http/https).
fn parse_server_url(url: &str) -> Option<reqwest::Url> {
    reqwest::Url::parse(url.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
}

/// Сервер, на который уходит токен: схема, хост и порт без учёта регистра, порт по
/// умолчанию опускается. Путь не учитывается. Сравнивается разобранный адрес (как его
/// понимает HTTP-клиент); неразбираемый адрес — строка целиком в нижнем регистре.
pub fn server_origin(url: &str) -> String {
    let url = url.trim();
    if let Some(u) = parse_server_url(url) {
        if let Some(host) = u.host_str() {
            return match u.port() {
                Some(port) => format!("{}://{host}:{port}", u.scheme()),
                None => format!("{}://{host}", u.scheme()),
            };
        }
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_ascii_lowercase();
    };
    let scheme = scheme.to_ascii_lowercase();
    let host = rest
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let host = match (scheme.as_str(), host.rsplit_once(':')) {
        ("https", Some((h, "443"))) | ("http", Some((h, "80"))) => h.to_string(),
        _ => host,
    };
    format!("{scheme}://{host}")
}

/// Текст ошибки: адрес сервера изменён, а токен не введён.
pub const TOKEN_REQUIRED_FOR_NEW_SERVER: &str = "Мониторинг парка: адрес сервера парка изменён — введите токен точки заново (сохранённый токен на другой сервер не отправляется)";

/// Изменение `[fleet]` из веб-интерфейса. Отсутствующее поле — без изменений.
///
/// `token`: пусто или нет — действующий токен сохраняется (в ответы он не попадает, поэтому
/// форма его не знает), но только для того же сервера ([`server_origin`]): при смене
/// сервера токен нужно ввести заново, иначе сохранённый токен ушёл бы на новый адрес.
/// `server_url`: значение, равное показанному адресу (схема и хост действующего адреса), —
/// действующий адрес с путём сохраняется. `Debug` не реализован намеренно: токен не должен
/// попасть в журнал.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct FleetSettingsUpdate {
    pub enabled: Option<bool>,
    pub server_url: Option<String>,
    pub point_id: Option<String>,
    pub token: Option<String>,
    pub interval_secs: Option<u64>,
    pub send_serial_number: Option<bool>,
    pub respect_update_window: Option<bool>,
    pub allow_insecure_http: Option<bool>,
}

/// Новая конфигурация `[fleet]`: `current` с изменениями `update`. Ошибка — текст для
/// веб-интерфейса (без токена).
pub fn merge_settings(
    current: &FleetConfig,
    update: &FleetSettingsUpdate,
) -> Result<FleetConfig, String> {
    let mut next = current.clone();
    if let Some(v) = update.enabled {
        next.enabled = v;
    }
    if let Some(url) = update.server_url.as_deref().map(str::trim) {
        let shown = display_server(current.server_url.trim());
        if shown.is_empty() || url != shown {
            next.server_url = url.to_string();
        }
    }
    if let Some(p) = update.point_id.as_deref() {
        next.point_id = p.trim().to_string();
    }
    let entered = update
        .token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    match entered {
        Some(t) => next.token = t.to_string(),
        None if !current.token.trim().is_empty()
            && server_origin(&next.server_url) != server_origin(&current.server_url) =>
        {
            return Err(TOKEN_REQUIRED_FOR_NEW_SERVER.into());
        }
        None => {}
    }
    if let Some(i) = update.interval_secs {
        if !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&i) {
            return Err(format!(
                "Мониторинг парка: интервал «пульса» (interval_secs) — от {MIN_INTERVAL_SECS} до {MAX_INTERVAL_SECS} с"
            ));
        }
        next.interval_secs = i;
    }
    if let Some(v) = update.send_serial_number {
        next.send_serial_number = v;
    }
    if let Some(v) = update.respect_update_window {
        next.respect_update_window = v;
    }
    if let Some(v) = update.allow_insecure_http {
        next.allow_insecure_http = v;
    }
    Ok(next)
}

/// Ошибка сохранения `[fleet]` (текст без токена).
#[derive(Debug, Clone)]
pub enum FleetSaveError {
    /// Неверные настройки — ничего не сохранено (HTTP 400).
    Invalid(String),
    /// Не удалось записать конфигурацию — ничего не изменено (HTTP 500).
    Save(String),
}

/// Те же сервер, точка и токен: окно обновлений, полученное по прежним настройкам,
/// действует и для новых.
pub fn same_destination(a: &FleetConfig, b: &FleetConfig) -> bool {
    a.server_url.trim().trim_end_matches('/') == b.server_url.trim().trim_end_matches('/')
        && a.point_id.trim() == b.point_id.trim()
        && a.token.trim() == b.token.trim()
}

/// Состояние отправки для веб-интерфейса (без токена).
#[derive(Debug, Clone, Default, Serialize)]
pub struct FleetStatus {
    pub enabled: bool,
    /// Отправка запущена (настройки верны).
    pub active: bool,
    pub server: String,
    pub point_id: String,
    /// Токен точки задан (сам токен не возвращается).
    pub token_set: bool,
    pub interval_secs: u64,
    pub send_serial_number: bool,
    pub respect_update_window: bool,
    pub allow_insecure_http: bool,
    pub config_error: Option<String>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    /// Окно обновлений, полученное от сервера парка.
    pub update_window: Option<String>,
}

/// Работающая (или выключенная) отправка «пульса».
pub struct FleetAgent {
    status: Mutex<FleetStatus>,
    /// Остановка этой отправки (при изменении настроек из веб-интерфейса).
    stop_tx: watch::Sender<bool>,
}

impl FleetAgent {
    fn new(status: FleetStatus) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(status),
            stop_tx: watch::channel(false).0,
        })
    }

    /// Остановить отправку: задача завершается в ближайшей точке ожидания (текущий запрос
    /// прерывается), окно обновлений после остановки не передаётся.
    pub fn stop(&self) {
        self.stop_tx.send_replace(true);
        self.update(|s| s.active = false);
    }

    /// Перенести итоги прежней отправки на тот же сервер и точку (после изменения
    /// интервала и т. п. время последнего «пульса» и окно остаются видны).
    pub fn carry_over(&self, old: &FleetStatus) {
        self.update(|s| {
            s.last_attempt_at = old.last_attempt_at;
            s.last_success_at = old.last_success_at;
            s.last_error.clone_from(&old.last_error);
            s.consecutive_failures = old.consecutive_failures;
            s.update_window.clone_from(&old.update_window);
        });
    }

    /// Отправка остановлена ([`Self::stop`]).
    pub fn is_stopped(&self) -> bool {
        *self.stop_tx.borrow()
    }

    pub fn status(&self) -> FleetStatus {
        match self.status.lock() {
            Ok(s) => s.clone(),
            Err(e) => e.into_inner().clone(),
        }
    }

    fn update(&self, f: impl FnOnce(&mut FleetStatus)) {
        match self.status.lock() {
            Ok(mut s) => f(&mut s),
            Err(e) => f(&mut e.into_inner()),
        }
    }
}

/// Паузы и тайм-ауты отправки (в тестах — короткие).
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub initial_delay: Duration,
    pub request_timeout: Duration,
    pub connect_timeout: Duration,
    pub backoff_initial: Duration,
    /// Наименьший промежуток между отправками одной точки на один сервер
    /// ([`MIN_SEND_GAP`]; в тестах — короче).
    pub min_send_gap: Duration,
}

impl Timing {
    /// Рабочие значения: первая отправка через 20–50 с после запуска (разброс по точкам,
    /// чтобы 500 касс после общего отключения света не пришли одновременно).
    pub fn production(point_id: &str) -> Self {
        let spread = point_id
            .bytes()
            .fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(u64::from(b)))
            % 30;
        Self {
            initial_delay: Duration::from_secs(20 + spread),
            request_timeout: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(5),
            backoff_initial: Duration::from_secs(15),
            min_send_gap: MIN_SEND_GAP,
        }
    }
}

/// Пауза после `failures` неудач подряд: `initial · 2^(n-1)`, не больше интервала.
pub fn backoff(initial: Duration, failures: u32, interval: Duration) -> Duration {
    if failures == 0 {
        return interval;
    }
    let factor = 1u32 << failures.saturating_sub(1).min(16);
    initial.saturating_mul(factor).min(interval)
}

/// Запустить отправку. При выключенном мониторинге или ошибке настроек задача не
/// создаётся (сетевых обращений нет), возвращается только состояние для интерфейса.
pub fn spawn(
    cfg: &FleetConfig,
    source: Arc<dyn FleetSource>,
    window_sink: Option<WindowSink>,
    shutdown_rx: watch::Receiver<bool>,
) -> Arc<FleetAgent> {
    spawn_with(cfg, validate(cfg), None, source, window_sink, shutdown_rx)
}

/// Первая отправка после сохранения настроек в веб-интерфейсе: разброс по точкам здесь не
/// нужен (настройки меняют вручную на одной кассе), а результат виден сразу.
pub const RECONFIGURE_DELAY: Duration = Duration::from_secs(3);

/// Наименьший промежуток между «пульсами» одной точки на один сервер: сервер парка
/// отклоняет сообщения чаще раза в 5 с (ответ 429), здесь — с запасом в 1 с.
pub const MIN_SEND_GAP: Duration = Duration::from_secs(6);

/// Общий «шлюз» отправок: для каждой пары (сервер, точка) — замок обмена и момент конца
/// прошлого обмена. Через него проходят все отправки — рабочий «пульс» любой (в том числе
/// только что перезапущенной) отправки и проверка связи. Обмены одной точки с одним
/// сервером идут строго по очереди: следующий начинается, только когда прошлый завершён,
/// и не раньше промежутка после его фактического конца (сервер мог принять сообщение в
/// любой момент до него), поэтому параллельные проверки, проверка перед плановым «пульсом»
/// или «Проверить связь» и сразу «Сохранить» не получают 429. Ключ — [`server_origin`] и
/// идентификатор точки, без токена.
type SendSlot = Arc<tokio::sync::Mutex<Option<std::time::Instant>>>;

fn send_gate() -> &'static Mutex<std::collections::HashMap<String, SendSlot>> {
    static GATE: std::sync::OnceLock<Mutex<std::collections::HashMap<String, SendSlot>>> =
        std::sync::OnceLock::new();
    GATE.get_or_init(Mutex::default)
}

fn send_key(url: &str, point_id: &str) -> String {
    format!("{}|{}", server_origin(url), point_id.trim())
}

/// Очередь обменов по серверу и точке.
fn send_slot(url: &str, point_id: &str, gap: Duration) -> SendSlot {
    let key = send_key(url, point_id);
    let mut gate = match send_gate().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    // Записей немного (одна точка на кассу); на случай частой смены настроек — предел:
    // убираются свободные очереди, промежуток которых уже прошёл.
    if gate.len() >= 64 && !gate.contains_key(&key) {
        gate.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot
                    .try_lock()
                    .map(|last| last.is_some_and(|t| t.elapsed() < gap))
                    .unwrap_or(true)
        });
    }
    Arc::clone(gate.entry(key).or_default())
}

/// Сколько ещё ждать после обмена, завершившегося в `last`.
fn gap_wait(last: Option<std::time::Instant>, gap: Duration) -> Duration {
    last.map_or(Duration::ZERO, |t| gap.saturating_sub(t.elapsed()))
}

/// Как [`spawn`], но первая отправка — через [`RECONFIGURE_DELAY`] (и не раньше
/// [`MIN_SEND_GAP`] после прошлой отправки той же точки на тот же сервер — см. шлюз
/// отправок).
pub fn spawn_reconfigured(
    cfg: &FleetConfig,
    source: Arc<dyn FleetSource>,
    window_sink: Option<WindowSink>,
    shutdown_rx: watch::Receiver<bool>,
) -> Arc<FleetAgent> {
    let timing = Timing {
        initial_delay: RECONFIGURE_DELAY,
        ..Timing::production(cfg.point_id.trim())
    };
    spawn_with(
        cfg,
        validate(cfg),
        Some(timing),
        source,
        window_sink,
        shutdown_rx,
    )
}

/// Состояние по настройкам, до первой отправки (без токена).
pub fn configured_status(cfg: &FleetConfig) -> FleetStatus {
    FleetStatus {
        enabled: cfg.enabled,
        point_id: cfg.point_id.trim().to_string(),
        server: display_server(cfg.server_url.trim()),
        token_set: !cfg.token.trim().is_empty(),
        interval_secs: cfg
            .interval_secs
            .clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS),
        send_serial_number: cfg.send_serial_number,
        respect_update_window: cfg.respect_update_window,
        allow_insecure_http: cfg.allow_insecure_http,
        ..FleetStatus::default()
    }
}

fn spawn_with(
    cfg: &FleetConfig,
    target: Result<Option<FleetTarget>, String>,
    timing: Option<Timing>,
    source: Arc<dyn FleetSource>,
    window_sink: Option<WindowSink>,
    shutdown_rx: watch::Receiver<bool>,
) -> Arc<FleetAgent> {
    let mut status = configured_status(cfg);
    let target = match target {
        Ok(Some(t)) => t,
        Ok(None) => return FleetAgent::new(status),
        Err(e) => {
            tracing::warn!("{e}");
            status.config_error = Some(e);
            return FleetAgent::new(status);
        }
    };
    status.active = true;
    let agent = FleetAgent::new(status);
    let timing = timing.unwrap_or_else(|| Timing::production(&target.point_id));
    tracing::info!(
        server = %display_server(&target.url),
        point_id = %target.point_id,
        "Мониторинг парка включён: «пульс» точки отправляется на сервер парка сети"
    );
    tokio::spawn(run(
        Arc::clone(&agent),
        target,
        timing,
        source,
        window_sink,
        shutdown_rx,
    ));
    agent
}

async fn run(
    agent: Arc<FleetAgent>,
    target: FleetTarget,
    timing: Timing,
    source: Arc<dyn FleetSource>,
    window_sink: Option<WindowSink>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let client = match build_client(&timing) {
        Ok(c) => c,
        Err(e) => {
            agent.update(|s| {
                s.active = false;
                s.last_error = Some(e);
            });
            return;
        }
    };
    let mut stop_rx = agent.stop_tx.subscribe();
    let mut delay = timing.initial_delay;
    let mut failures = 0u32;
    loop {
        if *stop_rx.borrow() || *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            _ = stop_rx.changed() => break,
            _ = tokio::time::sleep(delay) => {}
        }
        // Общий шлюз отправок: обмены этой точки с этим сервером (в том числе проверки
        // связи из веб-интерфейса) идут по очереди, не раньше MIN_SEND_GAP после конца
        // прошлого. Ожидание очереди и промежутка прерывается остановкой.
        let slot = send_slot(&target.url, &target.point_id, timing.min_send_gap);
        let mut last_sent = tokio::select! {
            g = slot.lock_owned() => g,
            _ = shutdown_rx.changed() => break,
            _ = stop_rx.changed() => break,
        };
        let at = tokio::time::Instant::now() + gap_wait(*last_sent, timing.min_send_gap);
        if !wait_until(at, &mut shutdown_rx, &mut stop_rx).await {
            break;
        }
        let now = Utc::now();
        let devices = source.fleet_devices();
        let hb = build_heartbeat(&target, &devices, now);
        agent.update(|s| s.last_attempt_at = Some(now));
        let result = tokio::select! {
            r = send_once(&client, &target, hb) => Some(r),
            _ = shutdown_rx.changed() => None,
            _ = stop_rx.changed() => None,
        };
        // Сервер мог принять сообщение в любой момент до конца обмена (или его прерывания).
        *last_sent = Some(std::time::Instant::now());
        drop(last_sent);
        let Some(result) = result else {
            break;
        };
        if agent.is_stopped() {
            // Настройки изменились, пока шёл запрос: окно прежнего сервера не применяется.
            break;
        }
        match result.map(check_response) {
            Ok(Ok(window)) => {
                failures = 0;
                if target.respect_update_window {
                    if let Some(sink) = &window_sink {
                        sink(window.clone());
                    }
                }
                agent.update(|s| {
                    s.last_success_at = Some(Utc::now());
                    s.last_error = None;
                    s.consecutive_failures = 0;
                    s.update_window = window.as_ref().map(UpdateWindow::describe);
                });
                delay = target.interval;
            }
            Ok(Err(ResponseProblem::InvalidWindow { window, error })) => {
                // «Пульс» принят, но окно некорректно: автоустановка запрещается в любое
                // время (безопасный отказ), а не разрешается без ограничений.
                failures = 0;
                if target.respect_update_window {
                    if let Some(sink) = &window_sink {
                        sink(Some(window));
                    }
                }
                tracing::warn!(error = %error, "Сервер парка прислал некорректное окно обновлений — автоустановка запрещена");
                agent.update(|s| {
                    s.last_success_at = Some(Utc::now());
                    s.last_error = Some(error);
                    s.consecutive_failures = 0;
                    s.update_window = Some(INVALID_WINDOW_LABEL.into());
                });
                delay = target.interval;
            }
            Ok(Err(ResponseProblem::NotAccepted)) => {
                // Сервер «пульс» не принял — это не успех: действующее окно (или ожидание
                // первого ответа) остаётся, автоустановка не освобождается.
                let e = ResponseProblem::NotAccepted.message();
                failures = failures.saturating_add(1);
                delay = backoff(timing.backoff_initial, failures, target.interval);
                tracing::debug!(failures, "Сервер парка не принял «пульс» точки");
                agent.update(|s| {
                    s.last_error = Some(e);
                    s.consecutive_failures = failures;
                });
            }
            Err(e) => {
                failures = failures.saturating_add(1);
                delay = backoff(timing.backoff_initial, failures, target.interval);
                // Окно обновлений не сбрасывается: при недоступном сервере действует
                // последнее полученное.
                tracing::debug!(error = %e, failures, "«Пульс» на сервер парка не доставлен");
                agent.update(|s| {
                    s.last_error = Some(e);
                    s.consecutive_failures = failures;
                });
            }
        }
    }
}

/// Подождать до `at`; `false` — отправку остановили или сервер завершает работу.
async fn wait_until(
    at: tokio::time::Instant,
    shutdown_rx: &mut watch::Receiver<bool>,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    loop {
        if *stop_rx.borrow() || *shutdown_rx.borrow() {
            return false;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
            changed = stop_rx.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
            _ = tokio::time::sleep_until(at) => return true,
        }
    }
}

fn build_client(timing: &Timing) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timing.request_timeout)
        .connect_timeout(timing.connect_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("OpenKKM-Fleet/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("Не удалось создать HTTP-клиент: {e}"))
}

/// Предельное время проверки связи из веб-интерфейса.
pub const TEST_DEADLINE: Duration = Duration::from_secs(20);

/// Итог проверки связи с сервером парка (без токена).
#[derive(Debug, Clone, Serialize)]
pub struct FleetTestResult {
    pub ok: bool,
    pub server: String,
    pub error: Option<String>,
    /// Окно обновлений из ответа сервера парка.
    pub update_window: Option<String>,
    pub elapsed_ms: u64,
}

/// Один «пульс» сейчас — проверка связи по настройкам `cfg` (флаг `enabled` не
/// учитывается). Окно обновлений из ответа только показывается и автообновлению не
/// передаётся. Не дольше [`TEST_DEADLINE`].
pub async fn test_once(cfg: &FleetConfig, source: &dyn FleetSource) -> FleetTestResult {
    test_once_with(
        cfg,
        source,
        Timing::production(&cfg.point_id),
        TEST_DEADLINE,
    )
    .await
}

async fn test_once_with(
    cfg: &FleetConfig,
    source: &dyn FleetSource,
    timing: Timing,
    deadline: Duration,
) -> FleetTestResult {
    let started = std::time::Instant::now();
    let server = display_server(cfg.server_url.trim());
    let fail = |error: String| FleetTestResult {
        ok: false,
        server: server.clone(),
        error: Some(error),
        update_window: None,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    };
    let probe = FleetConfig {
        enabled: true,
        ..cfg.clone()
    };
    let target = match validate(&probe) {
        Ok(Some(t)) => t,
        Ok(None) => return fail("Мониторинг парка не настроен".into()),
        Err(e) => return fail(e),
    };
    let client = match build_client(&timing) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    // Общий шлюз отправок: обмены этой точки с сервером идут по очереди, не раньше
    // промежутка после конца прошлого (рабочий «пульс» или другая проверка). Всё ожидание —
    // в пределах общего срока проверки (с запасом на сам запрос), иначе — просьба подождать.
    let ends = tokio::time::Instant::from_std(started) + deadline;
    let wait_error = |wait: Duration| {
        let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        format!(
            "Сервер парка принимает «пульс» точки не чаще раза в {} с — подождите {secs} с и повторите проверку",
            timing.min_send_gap.as_secs().max(1)
        )
    };
    let slot = send_slot(&target.url, &target.point_id, timing.min_send_gap);
    let Ok(mut last_sent) = tokio::time::timeout_at(ends, slot.lock_owned()).await else {
        return fail(wait_error(timing.min_send_gap));
    };
    let wait = gap_wait(*last_sent, timing.min_send_gap);
    let max_wait = timing.min_send_gap.min(
        ends.saturating_duration_since(tokio::time::Instant::now())
            .saturating_sub(timing.request_timeout),
    );
    if wait > max_wait {
        return fail(wait_error(wait));
    }
    let result = tokio::time::timeout_at(ends, async {
        tokio::time::sleep(wait).await;
        let hb = build_heartbeat(&target, &source.fleet_devices(), Utc::now());
        send_once(&client, &target, hb).await
    })
    .await;
    *last_sent = Some(std::time::Instant::now());
    drop(last_sent);
    match result {
        Ok(Ok(resp)) => match check_test_response(resp) {
            Ok(window) => FleetTestResult {
                ok: true,
                server: server.clone(),
                error: None,
                update_window: window.as_ref().map(UpdateWindow::describe),
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            },
            Err(e) => fail(e),
        },
        Ok(Err(e)) => fail(e),
        Err(_) => fail("Сервер парка не ответил вовремя".into()),
    }
}

/// Что не так с ответом сервера парка (код 200).
#[derive(Debug)]
enum ResponseProblem {
    /// `accepted: false` — «пульс» не принят.
    NotAccepted,
    /// «Пульс» принят, но окно обновлений некорректно.
    InvalidWindow { window: UpdateWindow, error: String },
}

impl ResponseProblem {
    fn message(&self) -> String {
        match self {
            Self::NotAccepted => "Сервер парка ответил, но не принял «пульс» точки".into(),
            Self::InvalidWindow { error, .. } => error.clone(),
        }
    }
}

/// Состояние окна в интерфейсе, когда сервер парка прислал некорректное окно.
pub const INVALID_WINDOW_LABEL: &str =
    "некорректное окно от сервера парка — автоустановка запрещена";

/// Проверка ответа сервера парка — одна для рабочего «пульса» и проверки связи: «пульс»
/// должен быть принят, окно обновлений (если есть) — корректным.
fn check_response(resp: FleetResponse) -> Result<Option<UpdateWindow>, ResponseProblem> {
    if !resp.accepted {
        return Err(ResponseProblem::NotAccepted);
    }
    match resp.update_window {
        Err(error) => Err(ResponseProblem::InvalidWindow {
            error,
            window: unparsed_window(),
        }),
        Ok(Some(w)) => match w.validate() {
            Ok(()) => Ok(Some(w)),
            Err(e) => Err(ResponseProblem::InvalidWindow {
                error: format!(
                    "Сервер парка прислал некорректное окно обновлений: {}",
                    sanitize_free_text(&e, 120)
                ),
                window: w,
            }),
        },
        Ok(None) => Ok(None),
    }
}

/// Ответ на проверку связи ([`check_response`]); ошибка — текст для веб-интерфейса.
fn check_test_response(resp: FleetResponse) -> Result<Option<UpdateWindow>, String> {
    check_response(resp).map_err(|p| p.message())
}

/// Одна отправка. Ошибка — текст без адреса и без токена.
async fn send_once(
    client: &reqwest::Client,
    target: &FleetTarget,
    hb: FleetHeartbeat,
) -> Result<FleetResponse, String> {
    let body = encode(hb)?;
    let mut resp = client
        .post(&target.url)
        .bearer_auth(&target.token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| describe_error(&e))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 | 403 => {
                "Сервер парка отклонил токен точки (проверьте point_id и token)".to_string()
            }
            413 => "Сервер парка отклонил слишком большое сообщение".to_string(),
            429 => "Сервер парка просит отправлять реже".to_string(),
            code => format!("Сервер парка ответил кодом {code}"),
        });
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| describe_error(&e))? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err("Слишком большой ответ сервера парка".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    parse_response(&bytes)
}

/// Ответ сервера парка: `accepted` и окно обновлений разбираются отдельно, чтобы
/// неразборчивое окно в принятом «пульсе» запрещало автоустановку, а не оставляло прежнее
/// разрешение (как неудачный «пульс»).
#[derive(Debug)]
struct FleetResponse {
    accepted: bool,
    /// `Err` — окно есть, но не разобрано (текст для интерфейса).
    update_window: Result<Option<UpdateWindow>, String>,
}

/// Поля ответа по [`openkkm_fleet::protocol::HeartbeatResponse`]; окно — пока без разбора.
#[derive(Deserialize)]
struct RawResponse {
    accepted: bool,
    #[serde(rename = "server_time")]
    _server_time: DateTime<Utc>,
    #[serde(default)]
    update_window: Option<serde_json::Value>,
}

/// Разбор ответа: не JSON или без `accepted` — неудачный «пульс» (`Err`).
fn parse_response(bytes: &[u8]) -> Result<FleetResponse, String> {
    let raw = serde_json::from_slice::<RawResponse>(bytes)
        .map_err(|_| "Неразборчивый ответ сервера парка".to_string())?;
    let update_window = match raw.update_window {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => serde_json::from_value::<UpdateWindow>(v).map(Some).map_err(|_| {
            "Сервер парка прислал некорректное окно обновлений: окно не разобрано (нужны start и end в формате ЧЧ:ММ)"
                .to_string()
        }),
    };
    Ok(FleetResponse {
        accepted: raw.accepted,
        update_window,
    })
}

/// Окно-заменитель для неразобранного окна: заведомо не проходит проверку
/// ([`UpdateWindow::validate`]), поэтому получатель запрещает автоустановку.
fn unparsed_window() -> UpdateWindow {
    UpdateWindow {
        days: Vec::new(),
        start: String::new(),
        end: String::new(),
        utc_offset_minutes: openkkm_fleet::window::MSK_OFFSET_MINUTES,
    }
}

fn describe_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "Сервер парка не ответил вовремя".into()
    } else if e.is_connect() {
        "Нет соединения с сервером парка".into()
    } else {
        format!(
            "Ошибка обмена с сервером парка: {}",
            sanitize_error_message(&e.to_string())
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::api::UnitListItem;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const TOKEN: &str = "point-token-0123456789abcdef";

    fn cfg(url: &str) -> FleetConfig {
        FleetConfig {
            enabled: true,
            server_url: url.into(),
            point_id: "msk-001".into(),
            token: TOKEN.into(),
            allow_insecure_http: true,
            ..FleetConfig::default()
        }
    }

    fn target() -> Result<FleetTarget, String> {
        validate(&cfg("https://fleet.example.ru"))?.ok_or_else(|| "выключено".to_string())
    }

    /// ККТ с «опасными» данными во всех полях, которые не должны уйти на сервер парка.
    fn pii_kkt() -> FleetDeviceInput {
        let unit = UnitListItem {
            num_device: 1,
            kkt_number: "00106107123456".into(),
            inn: "7707083893".into(),
            inn_kkm: "7707083893".into(),
            reg_number: "0000000001012345".into(),
            fn_number: "7380440700123456".into(),
            name_organization: "ООО «Ромашка»".into(),
            address_settle: "г. Москва, ул. Тверская, д. 1".into(),
            firmware_version: "5.8.13".into(),
            ffd_version: "1.2".into(),
            fn_date_end: "2027-01-15T00:00:00".into(),
            ofd_num_error_doc: 4,
            ofd_date_error_doc: "2026-12-25T10:00:00+03:00".into(),
            ofd_error: "Нет связи с ОФД 192.168.1.10, кассир Иванов Иван".into(),
            ..UnitListItem::default()
        };
        FleetDeviceInput {
            kind: DeviceKind::Atol5,
            snapshot: DeviceStatusSnapshot {
                num_device: 1,
                id_device: "11111111-1111-1111-1111-111111111111".into(),
                name: "АТОЛ 30Ф Петров Пётр".into(),
                health: DeviceHealth::Online,
                last_error: Some(
                    "чек 1234567 товар \"Молоко Простоквашино\" ivan@example.ru".into(),
                ),
                last_ok_at: None,
                total_commands: 10,
                failed_commands: 1,
                unit_info: unit,
            },
        }
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-27T12:00:00Z")
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_default()
    }

    #[test]
    fn disabled_config_produces_no_target() {
        assert!(matches!(validate(&FleetConfig::default()), Ok(None)));
        // Даже с адресом и токеном, если enabled = false.
        let mut c = cfg("https://fleet.example.ru");
        c.enabled = false;
        assert!(matches!(validate(&c), Ok(None)));
    }

    #[test]
    fn invalid_enabled_config_is_rejected_without_leaking_token() {
        let mut c = cfg("http://fleet.example.ru");
        c.allow_insecure_http = false;
        for bad in [
            c,
            cfg(""),
            cfg("ftp://fleet"),
            cfg("https://user:pass@fleet.example.ru"),
            cfg("https://fleet.example.ru/?token=1"),
            FleetConfig {
                point_id: "магазин 1".into(),
                ..cfg("https://f.example")
            },
            FleetConfig {
                token: "short".into(),
                ..cfg("https://f.example")
            },
        ] {
            let err = validate(&bad).err().unwrap_or_default();
            assert!(!err.is_empty(), "{bad:?}");
            assert!(!err.contains(TOKEN));
        }
        let ok = validate(&cfg("https://fleet.example.ru/base/"))
            .ok()
            .flatten();
        assert_eq!(
            ok.map(|t| t.url),
            Some("https://fleet.example.ru/base/api/v1/heartbeat".to_string())
        );
    }

    /// Ревью: `https://fleet.example.ru:99999` проходил ручную проверку и сохранялся, но
    /// HTTP-клиент такой адрес не принимает — отправка не состоялась бы никогда, а
    /// автоустановка вечно ждала бы первого ответа. Так же с токеном, недопустимым в
    /// заголовке Authorization.
    #[test]
    fn address_and_token_are_checked_as_the_http_client_sees_them() {
        for url in [
            "https://fleet.example.ru:99999",
            "https://fleet.example.ru:65536/base",
            "https://fleet.example.ru:port",
            "https://",
            "https://:443",
            "https://[::1",
        ] {
            let err = validate(&cfg(url)).err().unwrap_or_default();
            assert!(
                err.contains("server_url") || err.contains("адрес"),
                "{url}: {err}"
            );
            assert!(!err.contains(TOKEN));
        }
        for token in [
            "fleet-token-0123456789abcdef\nX-Evil: 1",
            "fleet-token-0123456789abcdef\u{7f}",
            "токен-точки-0123456789abcdef",
            "fleet-token\u{0}0123456789abcdef",
        ] {
            let err = validate(&FleetConfig {
                token: token.into(),
                ..cfg("https://fleet.example.ru")
            })
            .err()
            .unwrap_or_default();
            assert!(err.contains("недопустимые символы"), "{token:?}: {err}");
            assert!(!err.contains(token));
        }
        assert!(matches!(
            validate(&cfg("https://fleet.example.ru:65535")),
            Ok(Some(_))
        ));
        // Сравнение серверов — по разобранному адресу.
        assert_eq!(
            server_origin("HTTPS://Fleet.Example.RU:443/x"),
            "https://fleet.example.ru"
        );
        assert_eq!(
            server_origin("https://fleet.example.ru:8443/x"),
            "https://fleet.example.ru:8443"
        );
        assert_eq!(
            server_origin("http://fleet.example.ru:80"),
            "http://fleet.example.ru"
        );
        assert_ne!(
            server_origin("https://fleet.example.ru:8443"),
            server_origin("https://fleet.example.ru:9443")
        );
    }

    #[test]
    fn interval_is_clamped() -> Result<(), String> {
        let t = validate(&FleetConfig {
            interval_secs: 1,
            ..cfg("https://f.example")
        })?;
        assert_eq!(
            t.map(|t| t.interval),
            Some(Duration::from_secs(MIN_INTERVAL_SECS))
        );
        let t = validate(&FleetConfig {
            interval_secs: 999_999,
            ..cfg("https://f.example")
        })?;
        assert_eq!(
            t.map(|t| t.interval),
            Some(Duration::from_secs(MAX_INTERVAL_SECS))
        );
        Ok(())
    }

    #[test]
    fn heartbeat_has_status_but_no_pii() -> TestResult {
        let t = target()?;
        let hb = build_heartbeat(&t, &[pii_kkt()], now());
        let json = serde_json::to_string(&hb)?;
        for leak in [
            "00106107123456",
            "7707083893",
            "0000000001012345",
            "7380440700123456",
            "Ромашка",
            "Тверская",
            "Петров",
            "Иванов",
            "192.168.1.10",
            "1234567",
            "Простоквашино",
            "ivan@",
            TOKEN,
            "11111111-1111",
        ] {
            assert!(!json.contains(leak), "утечка «{leak}»: {json}");
        }
        let d = hb.devices.first().ok_or("нет устройства")?;
        assert_eq!(hb.point_id, "msk-001");
        assert_eq!(hb.openkkm_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(d.kind, "Atol5");
        assert!(d.fiscal);
        assert_eq!(d.firmware, "5.8.13");
        assert_eq!(d.ffd_version, "1.2");
        assert_eq!(d.fn_expires_on, NaiveDate::from_ymd_opt(2027, 1, 15));
        assert_eq!(d.ofd_unsent_count, 4);
        // 25.12 10:00 МСК = 07:00 UTC; до 27.12 12:00 UTC — 53 ч.
        assert_eq!(d.ofd_oldest_unsent_age_secs, Some(53 * 3600));
        assert_eq!(d.serial, None);
        assert_eq!(d.serial_hash.as_deref().map(str::len), Some(16));
        assert!(d.ofd_error.as_deref().is_some_and(|e| e.contains("[IP]")));
        assert!(d.last_error.is_some());
        Ok(())
    }

    #[test]
    fn serial_is_sent_only_when_enabled() -> TestResult {
        let mut t = target()?;
        t.send_serial_number = true;
        let d = build_device(&t, &pii_kkt(), now());
        assert_eq!(d.serial.as_deref(), Some("00106107123456"));
        assert_eq!(d.serial_hash, None);
        Ok(())
    }

    #[test]
    fn non_fiscal_device_has_no_fiscal_fields() -> TestResult {
        let mut term = pii_kkt();
        term.kind = DeviceKind::InpasSmartSale;
        let d = build_device(&target()?, &term, now());
        assert!(!d.fiscal);
        assert_eq!(d.ofd_unsent_count, 0);
        assert_eq!(d.fn_expires_on, None);
        assert!(d.ffd_version.is_empty() && d.ofd_error.is_none());
        Ok(())
    }

    #[test]
    fn sentinel_dates_are_ignored() {
        assert_eq!(parse_date("0001-01-01T00:00:00"), None);
        assert_eq!(parse_date(""), None);
        assert_eq!(parse_device_datetime("0001-01-01T00:00:00"), None);
        assert!(parse_device_datetime("2026-12-25 10:00:00").is_some());
    }

    #[test]
    fn oversized_heartbeat_drops_devices_to_fit() -> TestResult {
        let t = target()?;
        let mut hb = build_heartbeat(&t, &[pii_kkt()], now());
        let mut d = hb.devices.first().cloned().ok_or("нет")?;
        d.model = "x".repeat(10_000);
        hb.devices = vec![d; 8];
        let body = encode(hb)?;
        assert!(body.len() <= MAX_HEARTBEAT_BYTES);
        Ok(())
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let i = Duration::from_secs(15);
        let cap = Duration::from_secs(300);
        assert_eq!(backoff(i, 1, cap), Duration::from_secs(15));
        assert_eq!(backoff(i, 2, cap), Duration::from_secs(30));
        assert_eq!(backoff(i, 4, cap), Duration::from_secs(120));
        assert_eq!(backoff(i, 10, cap), cap);
        assert_eq!(backoff(i, u32::MAX, cap), cap);
    }

    #[test]
    fn display_server_hides_path() {
        assert_eq!(
            display_server("https://fleet.example.ru:8443/secret/path"),
            "https://fleet.example.ru:8443"
        );
    }

    struct CountingSource(AtomicUsize);
    impl FleetSource for CountingSource {
        fn fleet_devices(&self) -> Vec<FleetDeviceInput> {
            self.0.fetch_add(1, Ordering::SeqCst);
            vec![pii_kkt()]
        }
    }

    fn fast() -> Timing {
        Timing {
            initial_delay: Duration::from_millis(10),
            request_timeout: Duration::from_millis(300),
            connect_timeout: Duration::from_millis(200),
            backoff_initial: Duration::from_millis(20),
            min_send_gap: Duration::ZERO,
        }
    }

    /// Выключенный мониторинг: задача не создаётся, к серверу (даже доступному) никто не
    /// подключается.
    #[tokio::test]
    async fn disabled_means_no_network() -> TestResult {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let mut c = cfg(&format!("http://{addr}"));
        c.enabled = false;
        let source = Arc::new(CountingSource(AtomicUsize::new(0)));
        let (_tx, rx) = watch::channel(false);
        let agent = spawn_with(&c, validate(&c), Some(fast()), source.clone(), None, rx);
        let accepted = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
        assert!(
            accepted.is_err(),
            "выключенный мониторинг подключился к серверу"
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 0);
        let st = agent.status();
        assert!(!st.enabled && !st.active && st.last_attempt_at.is_none());
        Ok(())
    }

    /// Сервер парка недоступен (порт закрыт) и «висит» (принимает соединение, но молчит):
    /// отправка укладывается в тайм-аут, повторяется с паузой и не мешает остальной работе.
    #[tokio::test]
    async fn unreachable_or_hanging_server_does_not_block() -> TestResult {
        // Закрытый порт.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0")?;
            l.local_addr()?
        };
        // «Висящий» сервер: принимает соединения и ничего не отвечает.
        let hanging = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let hanging_addr = hanging.local_addr()?;
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = hanging.accept().await {
                held.push(s);
            }
        });
        for addr in [closed, hanging_addr] {
            let c = cfg(&format!("http://{addr}"));
            let source = Arc::new(CountingSource(AtomicUsize::new(0)));
            let (tx, rx) = watch::channel(false);
            let started = std::time::Instant::now();
            let agent = spawn_with(&c, validate(&c), Some(fast()), source.clone(), None, rx);
            // Задача отправки работает отдельно: spawn возвращается сразу.
            assert!(started.elapsed() < Duration::from_millis(100));
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let st = agent.status();
            assert!(st.active);
            assert!(st.consecutive_failures >= 2, "{addr}: {st:?}");
            assert!(st.last_success_at.is_none());
            assert!(st.last_error.as_deref().is_some_and(|e| !e.contains(TOKEN)));
            assert!(source.0.load(Ordering::SeqCst) >= 2);
            // Остановка сервера прекращает отправку.
            let _ = tx.send(true);
            tokio::time::sleep(Duration::from_millis(100)).await;
            let after = source.0.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert_eq!(
                source.0.load(Ordering::SeqCst),
                after,
                "отправка после остановки"
            );
        }
        Ok(())
    }

    /// Минимальный HTTP-сервер: проверяет токен, возвращает окно обновлений.
    async fn fake_fleet_server(
        response: &'static str,
    ) -> Result<(std::net::SocketAddr, Arc<Mutex<Vec<String>>>), std::io::Error> {
        let s = fake_fleet_server_with(vec![response], Duration::ZERO).await?;
        Ok((s.addr, s.seen))
    }

    struct FakeServer {
        addr: std::net::SocketAddr,
        /// Запросы целиком.
        seen: Arc<Mutex<Vec<String>>>,
        /// Для каждого обмена: когда запрос получен и когда отправлен ответ.
        times: Arc<Mutex<Vec<(std::time::Instant, std::time::Instant)>>>,
    }

    /// Сервер с ответами по очереди (последний повторяется) и задержкой ответа; каждое
    /// соединение обслуживается отдельно, поэтому параллельные запросы видны как есть.
    async fn fake_fleet_server_with(
        responses: Vec<&'static str>,
        delay: Duration,
    ) -> Result<FakeServer, std::io::Error> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let times = Arc::new(Mutex::new(Vec::new()));
        let (seen_w, times_w) = (Arc::clone(&seen), Arc::clone(&times));
        let count = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let n = count.fetch_add(1, Ordering::SeqCst);
                let response = responses
                    .get(n)
                    .or(responses.last())
                    .copied()
                    .unwrap_or_default();
                let (seen_w, times_w) = (Arc::clone(&seen_w), Arc::clone(&times_w));
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let mut total = 0;
                    // Читаем до конца тела (по Content-Length).
                    while let Ok(n) = s.read(&mut buf[total..]).await {
                        if n == 0 {
                            break;
                        }
                        total += n;
                        let text = String::from_utf8_lossy(&buf[..total]).to_string();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let len = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if body.len() >= len {
                                if let Ok(mut v) = seen_w.lock() {
                                    v.push(text.clone());
                                }
                                break;
                            }
                        }
                    }
                    let received = std::time::Instant::now();
                    tokio::time::sleep(delay).await;
                    if let Ok(mut v) = times_w.lock() {
                        v.push((received, std::time::Instant::now()));
                    }
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
                        response.len()
                    );
                    let _ = s.write_all(reply.as_bytes()).await;
                });
            }
        });
        Ok(FakeServer { addr, seen, times })
    }

    #[tokio::test]
    async fn successful_heartbeat_applies_update_window() -> TestResult {
        let (addr, seen) = fake_fleet_server(
            r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":{"days":[1],"start":"02:00","end":"05:00"}}"#,
        )
        .await?;
        let c = cfg(&format!("http://{addr}"));
        let applied: Arc<Mutex<Vec<Option<UpdateWindow>>>> = Arc::default();
        let applied_w = Arc::clone(&applied);
        let sink: WindowSink = Arc::new(move |w| {
            if let Ok(mut v) = applied_w.lock() {
                v.push(w);
            }
        });
        let (_tx, rx) = watch::channel(false);
        let agent = spawn_with(
            &c,
            validate(&c),
            Some(fast()),
            Arc::new(CountingSource(AtomicUsize::new(0))),
            Some(sink),
            rx,
        );
        tokio::time::sleep(Duration::from_millis(600)).await;
        let st = agent.status();
        assert!(st.last_success_at.is_some(), "{st:?}");
        assert_eq!(st.update_window.as_deref(), Some("пн 02:00–05:00 (UTC+3)"));
        let got = applied.lock().map(|v| v.clone()).unwrap_or_default();
        assert!(got
            .first()
            .is_some_and(|w| w.as_ref().is_some_and(|w| w.start == "02:00")));
        let requests = seen.lock().map(|v| v.clone()).unwrap_or_default();
        let req = requests.first().ok_or("нет запроса")?;
        assert!(req.starts_with("POST /api/v1/heartbeat "));
        assert!(
            req.contains(&format!("authorization: Bearer {TOKEN}"))
                || req.contains(&format!("Authorization: Bearer {TOKEN}"))
        );
        // Токен — только в заголовке, не в теле.
        let body = req
            .split_once("\r\n\r\n")
            .map(|(_, b)| b)
            .unwrap_or_default();
        assert!(!body.contains(TOKEN));
        assert!(!body.contains("7707083893"));
        Ok(())
    }

    #[test]
    fn merge_keeps_token_and_server_path_when_unchanged() -> TestResult {
        let current = cfg("https://fleet.example.ru:8443/base");
        let same = merge_settings(
            &current,
            &FleetSettingsUpdate {
                server_url: Some("https://fleet.example.ru:8443".into()),
                token: Some("   ".into()),
                point_id: Some(" msk-002 ".into()),
                interval_secs: Some(120),
                ..FleetSettingsUpdate::default()
            },
        )?;
        assert_eq!(same.server_url, "https://fleet.example.ru:8443/base");
        assert_eq!(same.token, TOKEN);
        assert_eq!(same.point_id, "msk-002");
        assert_eq!(same.interval_secs, 120);
        let changed = merge_settings(
            &current,
            &FleetSettingsUpdate {
                server_url: Some("https://other.example.ru".into()),
                token: Some("new-token-0123456789abcdefgh".into()),
                enabled: Some(false),
                ..FleetSettingsUpdate::default()
            },
        )?;
        assert_eq!(changed.server_url, "https://other.example.ru");
        assert_eq!(changed.token, "new-token-0123456789abcdefgh");
        assert!(!changed.enabled);
        for bad in [1, 59, 3601] {
            let err = merge_settings(
                &current,
                &FleetSettingsUpdate {
                    interval_secs: Some(bad),
                    ..FleetSettingsUpdate::default()
                },
            )
            .err()
            .unwrap_or_default();
            assert!(err.contains("от 60 до 3600"), "{err}");
        }
        Ok(())
    }

    /// Ревью: сохранённый токен уходил на любой новый адрес сервера, если поле токена
    /// оставлено пустым. Теперь при смене сервера токен нужно ввести заново.
    #[test]
    fn changing_server_requires_token_to_be_reentered() -> TestResult {
        let current = cfg("https://fleet.example.ru:8443/base");
        for url in [
            "https://evil.example.ru",
            "https://fleet.example.ru",
            "https://fleet.example.ru:9443/base",
            "http://fleet.example.ru:8443/base",
            "",
        ] {
            for token in [None, Some(""), Some("   ")] {
                let err = merge_settings(
                    &current,
                    &FleetSettingsUpdate {
                        server_url: Some(url.into()),
                        token: token.map(str::to_owned),
                        ..FleetSettingsUpdate::default()
                    },
                )
                .err()
                .unwrap_or_default();
                assert_eq!(err, TOKEN_REQUIRED_FOR_NEW_SERVER, "{url} {token:?}");
                assert!(!err.contains(TOKEN));
            }
            // С введённым токеном — можно.
            let ok = merge_settings(
                &current,
                &FleetSettingsUpdate {
                    server_url: Some(url.into()),
                    token: Some("new-token-0123456789abcdefgh".into()),
                    ..FleetSettingsUpdate::default()
                },
            )?;
            assert_eq!(ok.token, "new-token-0123456789abcdefgh");
        }
        // Тот же сервер (регистр, другой путь) — действующий токен сохраняется.
        for url in [
            "https://FLEET.example.ru:8443",
            "https://fleet.example.ru:8443/other",
            "https://fleet.example.ru:8443/base/",
        ] {
            let same = merge_settings(
                &current,
                &FleetSettingsUpdate {
                    server_url: Some(url.into()),
                    ..FleetSettingsUpdate::default()
                },
            )?;
            assert_eq!(same.token, TOKEN, "{url}");
        }
        // Порт по умолчанию — тот же сервер.
        let default_port = merge_settings(
            &cfg("https://fleet.example.ru/x"),
            &FleetSettingsUpdate {
                server_url: Some("https://fleet.example.ru:443/x".into()),
                ..FleetSettingsUpdate::default()
            },
        )?;
        assert_eq!(default_port.token, TOKEN);
        // Токена ещё нет — нечего отправлять на чужой сервер.
        let fresh = merge_settings(
            &FleetConfig::default(),
            &FleetSettingsUpdate {
                server_url: Some("https://fleet.example.ru".into()),
                ..FleetSettingsUpdate::default()
            },
        )?;
        assert!(fresh.token.is_empty());
        Ok(())
    }

    /// Шлюз отправок: одна очередь на сервер и точку (путь адреса не важен); пока обмен
    /// идёт, следующий ждёт, а после — не раньше промежутка от конца обмена.
    #[tokio::test]
    async fn send_gate_queues_per_server_and_point() -> TestResult {
        assert!(MIN_SEND_GAP > Duration::from_secs(5));
        let gap = Duration::from_secs(10);
        let url = "https://gate-test.example.ru:7443";
        let a = send_slot(&format!("{url}{HEARTBEAT_PATH}"), "gate-1", gap);
        let b = send_slot(url, " gate-1 ", gap);
        assert!(Arc::ptr_eq(&a, &b));
        // Другая точка и другой сервер — своя очередь.
        for (u, p) in [(url, "gate-2"), ("https://other-gate.example.ru", "gate-1")] {
            assert!(!Arc::ptr_eq(&a, &send_slot(u, p, gap)));
        }
        let mut first = Arc::clone(&a).lock_owned().await;
        assert_eq!(gap_wait(*first, gap), Duration::ZERO);
        assert!(
            b.try_lock().is_err(),
            "второй обмен начался до конца первого"
        );
        *first = Some(std::time::Instant::now());
        drop(first);
        let second = b.lock().await;
        assert!(gap_wait(*second, gap) > Duration::from_secs(9));
        Ok(())
    }

    /// Ревью: защита от 429 была только для «проверка → сохранение». Две проверки подряд
    /// теперь тоже разнесены не меньше чем на промежуток.
    #[tokio::test]
    async fn two_quick_tests_are_spaced_by_gap() -> TestResult {
        let (addr, seen) =
            fake_fleet_server(r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z"}"#).await?;
        let c = cfg(&format!("http://{addr}"));
        let source = CountingSource(AtomicUsize::new(0));
        let timing = Timing {
            min_send_gap: Duration::from_millis(500),
            ..fast()
        };
        let started = std::time::Instant::now();
        let a = test_once_with(&c, &source, timing, Duration::from_secs(2)).await;
        assert!(a.ok, "{a:?}");
        let b = test_once_with(&c, &source, timing, Duration::from_secs(2)).await;
        assert!(b.ok, "{b:?}");
        assert!(
            started.elapsed() >= Duration::from_millis(480),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(seen.lock().map(|v| v.len()).unwrap_or_default(), 2);
        // Ждать пришлось бы дольше срока проверки — просьба подождать, без отправки.
        // (Своя точка: промежуток считается от конца прошлого обмена этой точки.)
        let c = FleetConfig {
            point_id: "msk-002".into(),
            ..c
        };
        let long = Timing {
            min_send_gap: Duration::from_secs(5),
            ..fast()
        };
        let first = test_once_with(&c, &source, long, Duration::from_secs(2)).await;
        assert!(first.ok, "{first:?}");
        let again = test_once_with(&c, &source, long, Duration::from_secs(2)).await;
        assert!(!again.ok);
        let err = again.error.unwrap_or_default();
        assert!(err.contains("подождите") && err.contains(" с"), "{err}");
        assert_eq!(seen.lock().map(|v| v.len()).unwrap_or_default(), 3);
        Ok(())
    }

    /// Ревью: проверка связи прямо перед плановым «пульсом» — «пульс» получал 429. Теперь
    /// рабочая отправка ждёт промежутка после проверки.
    #[tokio::test]
    async fn heartbeat_right_after_test_waits_gap() -> TestResult {
        let (addr, seen) =
            fake_fleet_server(r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z"}"#).await?;
        let c = cfg(&format!("http://{addr}"));
        let timing = Timing {
            initial_delay: Duration::from_millis(50),
            min_send_gap: Duration::from_millis(700),
            ..fast()
        };
        let started = std::time::Instant::now();
        let r = test_once_with(
            &c,
            &CountingSource(AtomicUsize::new(0)),
            timing,
            Duration::from_secs(2),
        )
        .await;
        assert!(r.ok, "{r:?}");
        let (_tx, rx) = watch::channel(false);
        let agent = spawn_with(
            &c,
            validate(&c),
            Some(timing),
            Arc::new(CountingSource(AtomicUsize::new(0))),
            None,
            rx,
        );
        tokio::time::sleep(Duration::from_millis(450).saturating_sub(started.elapsed())).await;
        assert_eq!(
            seen.lock().map(|v| v.len()).unwrap_or_default(),
            1,
            "«пульс» раньше промежутка после проверки"
        );
        tokio::time::sleep(Duration::from_millis(1300).saturating_sub(started.elapsed())).await;
        assert_eq!(seen.lock().map(|v| v.len()).unwrap_or_default(), 2);
        assert!(agent.status().last_success_at.is_some());
        agent.stop();
        Ok(())
    }

    /// Ревью: рабочий «пульс» считал ответ 200 с `accepted: false` успехом и снимал
    /// ограничение автоустановки (окна в таком ответе нет). Теперь это ошибка, окно не
    /// передаётся — действует прежнее ограничение.
    #[tokio::test]
    async fn not_accepted_heartbeat_keeps_previous_window_policy() -> TestResult {
        let (addr, _) =
            fake_fleet_server(r#"{"accepted":false,"server_time":"2026-12-27T12:00:00Z"}"#).await?;
        let c = cfg(&format!("http://{addr}"));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_w = Arc::clone(&calls);
        let sink: WindowSink = Arc::new(move |_| {
            calls_w.fetch_add(1, Ordering::SeqCst);
        });
        let (_tx, rx) = watch::channel(false);
        let agent = spawn_with(
            &c,
            validate(&c),
            Some(fast()),
            Arc::new(CountingSource(AtomicUsize::new(0))),
            Some(sink),
            rx,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let st = agent.status();
        agent.stop();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "окно передано при accepted: false"
        );
        assert!(st.last_success_at.is_none(), "{st:?}");
        assert!(st.consecutive_failures >= 1, "{st:?}");
        assert!(
            st.last_error
                .as_deref()
                .is_some_and(|e| e.contains("не принял")),
            "{st:?}"
        );
        Ok(())
    }

    /// Ревью: некорректное окно в ответе превращалось в «без ограничений». Теперь
    /// автоустановка запрещена в любое время (docs/FLEET.md: безопасный отказ).
    #[tokio::test]
    async fn invalid_window_blocks_auto_install() -> TestResult {
        let (addr, _) = fake_fleet_server(
            r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":{"start":"25:00","end":"05:00"}}"#,
        )
        .await?;
        let c = cfg(&format!("http://{addr}"));
        let updater = crate::updater::AutoUpdater::new(Default::default());
        let generation = updater
            .begin_fleet_window(crate::updater::FleetWindowStart::AwaitFirst)
            .await;
        let u = Arc::clone(&updater);
        let sink: WindowSink = Arc::new(move |w| {
            u.set_fleet_update_window(generation, w);
        });
        let (_tx, rx) = watch::channel(false);
        let agent = spawn_with(
            &c,
            validate(&c),
            Some(fast()),
            Arc::new(CountingSource(AtomicUsize::new(0))),
            Some(sink),
            rx,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let st = agent.status();
        agent.stop();
        assert_eq!(
            st.update_window.as_deref(),
            Some(INVALID_WINDOW_LABEL),
            "{st:?}"
        );
        assert!(
            st.last_error
                .as_deref()
                .is_some_and(|e| e.contains("некорректное окно")),
            "{st:?}"
        );
        for hours in 0..24 {
            let at = Utc::now() + chrono::Duration::hours(hours);
            assert!(!updater.update_window_allows(at), "{at}");
        }
        Ok(())
    }

    /// Ревью: окно без `end` ломало разбор всего ответа — «пульс» считался неудачным, и
    /// оставалось прежнее разрешение без ограничений. Теперь принятый «пульс» с
    /// неразборчивым окном запрещает автоустановку.
    #[tokio::test]
    async fn unparsable_window_replaces_previous_permission() -> TestResult {
        let (addr, _) = fake_fleet_server(
            r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":{"start":"02:00"}}"#,
        )
        .await?;
        let c = cfg(&format!("http://{addr}"));
        let updater = crate::updater::AutoUpdater::new(Default::default());
        let generation = updater
            .begin_fleet_window(crate::updater::FleetWindowStart::AwaitFirst)
            .await;
        // Прошлый ответ сервера окна не задавал — автоустановка без ограничений.
        updater.set_fleet_update_window(generation, None);
        assert!(updater.update_window_allows(Utc::now()));
        let u = Arc::clone(&updater);
        let sink: WindowSink = Arc::new(move |w| {
            u.set_fleet_update_window(generation, w);
        });
        let (_tx, rx) = watch::channel(false);
        let agent = spawn_with(
            &c,
            validate(&c),
            Some(fast()),
            Arc::new(CountingSource(AtomicUsize::new(0))),
            Some(sink),
            rx,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let st = agent.status();
        agent.stop();
        assert_eq!(
            st.update_window.as_deref(),
            Some(INVALID_WINDOW_LABEL),
            "{st:?}"
        );
        assert!(
            st.last_error
                .as_deref()
                .is_some_and(|e| e.contains("некорректное окно")),
            "{st:?}"
        );
        for hours in 0..24 {
            let at = Utc::now() + chrono::Duration::hours(hours);
            assert!(!updater.update_window_allows(at), "{at}");
        }
        Ok(())
    }

    /// Разбор ответа: неразборчивое окно в принятом «пульсе» — запрет автоустановки, а
    /// не JSON или ответ без `accepted` — неудачный «пульс» (прежнее окно остаётся).
    #[test]
    fn response_window_is_parsed_separately() -> TestResult {
        for bad in [
            &b"not json"[..],
            br#"{"server_time":"2026-12-27T12:00:00Z","update_window":{"start":"02:00","end":"05:00"}}"#,
        ] {
            assert!(parse_response(bad).is_err());
        }
        let none = parse_response(
            br#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":null}"#,
        )?;
        assert!(matches!(check_response(none), Ok(None)));
        for window in [
            r#"{"start":"02:00"}"#,
            r#""02:00-05:00""#,
            r#"{"start":2,"end":5}"#,
        ] {
            let body = format!(
                r#"{{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":{window}}}"#
            );
            match check_response(parse_response(body.as_bytes())?) {
                Err(ResponseProblem::InvalidWindow { window: w, error }) => {
                    assert!(w.validate().is_err(), "{window}");
                    assert!(error.contains("некорректное окно"), "{error}");
                }
                other => return Err(format!("{window}: {other:?}").into()),
            }
        }
        // Не принятый «пульс» с неразборчивым окном — по-прежнему «не принят».
        let rejected = parse_response(
            br#"{"accepted":false,"server_time":"2026-12-27T12:00:00Z","update_window":{"start":"02:00"}}"#,
        )?;
        assert!(matches!(
            check_response(rejected),
            Err(ResponseProblem::NotAccepted)
        ));
        Ok(())
    }

    /// Ревью: параллельные проверки занимали очередь заранее (0 с и 6 с), и вторая
    /// уходила раньше промежутка после фактического конца первой — 429. Теперь обмены
    /// идут по очереди, и промежуток отсчитывается от конца прошлого обмена.
    #[tokio::test]
    async fn parallel_tests_wait_gap_after_previous_exchange() -> TestResult {
        let s = fake_fleet_server_with(
            vec![r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z"}"#],
            Duration::from_millis(300),
        )
        .await?;
        let c = cfg(&format!("http://{}", s.addr));
        let source = CountingSource(AtomicUsize::new(0));
        let gap = Duration::from_millis(600);
        let timing = Timing {
            request_timeout: Duration::from_secs(2),
            min_send_gap: gap,
            ..fast()
        };
        let (a, b) = tokio::join!(
            test_once_with(&c, &source, timing, Duration::from_secs(5)),
            test_once_with(&c, &source, timing, Duration::from_secs(5)),
        );
        assert!(a.ok && b.ok, "{a:?} {b:?}");
        let mut times = s.times.lock().map(|v| v.clone()).unwrap_or_default();
        times.sort();
        let [(_, first_replied), (second_received, _)] = times[..] else {
            return Err(format!("{times:?}").into());
        };
        assert!(
            second_received >= first_replied + gap - Duration::from_millis(5),
            "второй обмен через {:?} после ответа на первый",
            second_received.saturating_duration_since(first_replied)
        );
        Ok(())
    }

    /// Ревью: проверка связи сообщала «связь есть» при ответе 200 с `accepted: false` и
    /// молча пропускала некорректное окно обновлений.
    #[tokio::test]
    async fn test_once_requires_accepted_and_valid_window() -> TestResult {
        let source = CountingSource(AtomicUsize::new(0));
        for (response, needle) in [
            (
                r#"{"accepted":false,"server_time":"2026-12-27T12:00:00Z"}"#,
                "не принял",
            ),
            (
                r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":{"start":"25:00","end":"05:00"}}"#,
                "некорректное окно",
            ),
        ] {
            let (addr, seen) = fake_fleet_server(response).await?;
            let r = test_once_with(
                &cfg(&format!("http://{addr}")),
                &source,
                fast(),
                Duration::from_secs(2),
            )
            .await;
            assert!(!r.ok, "{r:?}");
            assert!(
                r.error.as_deref().is_some_and(|e| e.contains(needle)),
                "{r:?}"
            );
            assert_eq!(r.update_window, None);
            assert!(!serde_json::to_string(&r)?.contains(TOKEN));
            assert_eq!(seen.lock().map(|v| v.len()).unwrap_or_default(), 1);
        }
        Ok(())
    }

    /// Остановленная отправка больше не обращается к серверу и окно не передаёт.
    #[tokio::test]
    async fn stopped_agent_sends_nothing() -> TestResult {
        let (addr, seen) = fake_fleet_server(
            r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":{"start":"02:00","end":"05:00"}}"#,
        )
        .await?;
        let c = cfg(&format!("http://{addr}"));
        let source = Arc::new(CountingSource(AtomicUsize::new(0)));
        let (_tx, rx) = watch::channel(false);
        let agent = spawn_with(&c, validate(&c), Some(fast()), source.clone(), None, rx);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(agent.status().last_success_at.is_some());
        agent.stop();
        assert!(!agent.status().active);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let before = seen.lock().map(|v| v.len()).unwrap_or_default();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(seen.lock().map(|v| v.len()).unwrap_or_default(), before);
        Ok(())
    }

    #[tokio::test]
    async fn test_once_reports_success_and_bounded_failure() -> TestResult {
        let (addr, seen) = fake_fleet_server(
            r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":{"days":[1],"start":"02:00","end":"05:00"}}"#,
        )
        .await?;
        let source = CountingSource(AtomicUsize::new(0));
        // Выключенный мониторинг тоже проверяется: флаг enabled не учитывается.
        let c = FleetConfig {
            enabled: false,
            ..cfg(&format!("http://{addr}"))
        };
        let ok = test_once_with(&c, &source, fast(), Duration::from_secs(2)).await;
        assert!(ok.ok, "{ok:?}");
        assert_eq!(ok.update_window.as_deref(), Some("пн 02:00–05:00 (UTC+3)"));
        assert_eq!(seen.lock().map(|v| v.len()).unwrap_or_default(), 1);
        assert!(!serde_json::to_string(&ok)?.contains(TOKEN));
        // «Висящий» сервер: ответ не позже предельного времени.
        let hanging = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let hanging_addr = hanging.local_addr()?;
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = hanging.accept().await {
                held.push(s);
            }
        });
        let slow = Timing {
            request_timeout: Duration::from_secs(30),
            ..fast()
        };
        let started = std::time::Instant::now();
        let r = test_once_with(
            &cfg(&format!("http://{hanging_addr}")),
            &source,
            slow,
            Duration::from_millis(300),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!r.ok);
        assert_eq!(r.error.as_deref(), Some("Сервер парка не ответил вовремя"));
        // Неверные настройки — без обращения к сети, текст без токена.
        let bad = test_once_with(
            &FleetConfig {
                point_id: "точка 1".into(),
                ..cfg(&format!("http://{addr}"))
            },
            &source,
            fast(),
            Duration::from_secs(2),
        )
        .await;
        assert!(!bad.ok && bad.error.as_deref().is_some_and(|e| e.contains("point_id")));
        assert_eq!(seen.lock().map(|v| v.len()).unwrap_or_default(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn window_is_ignored_when_not_respected() -> TestResult {
        let (addr, _) = fake_fleet_server(
            r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":{"start":"02:00","end":"05:00"}}"#,
        )
        .await?;
        let c = FleetConfig {
            respect_update_window: false,
            ..cfg(&format!("http://{addr}"))
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_w = Arc::clone(&calls);
        let sink: WindowSink = Arc::new(move |_| {
            calls_w.fetch_add(1, Ordering::SeqCst);
        });
        let (_tx, rx) = watch::channel(false);
        let agent = spawn_with(
            &c,
            validate(&c),
            Some(fast()),
            Arc::new(CountingSource(AtomicUsize::new(0))),
            Some(sink),
            rx,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(agent.status().last_success_at.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        Ok(())
    }
}
