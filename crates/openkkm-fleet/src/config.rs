//! Конфигурация сервера парка (`fleet-server.toml`).
//!
//! Сервер парка размещает сама сеть (свой сервер или виртуальная машина). Точки и их
//! токены перечисляются явно: «пульс» от неизвестной точки отклоняется, поэтому объём
//! хранимого состояния ограничен списком точек.

use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use crate::problems::Severity;
use crate::protocol::is_valid_point_id;
use crate::window::UpdateWindow;

/// Наибольшее число точек в конфигурации.
pub const MAX_POINTS: usize = 5_000;

fn default_bind() -> String {
    "127.0.0.1:8790".to_string()
}

fn default_state_file() -> PathBuf {
    PathBuf::from("fleet-state.json")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetServerConfig {
    /// Адрес и порт приёма (`127.0.0.1:8790`). Снаружи — через обратный прокси с HTTPS.
    #[serde(default = "default_bind")]
    pub bind: String,
    /// SHA-256 токена администратора (страница и JSON API списка точек).
    pub admin_token_sha256: String,
    /// Файл последнего состояния точек (переживает перезапуск сервера).
    #[serde(default = "default_state_file")]
    pub state_file: PathBuf,
    #[serde(default)]
    pub thresholds: Thresholds,
    /// Группы точек (регион, формат магазина) с общим окном обновлений.
    #[serde(default)]
    pub groups: BTreeMap<String, GroupConfig>,
    #[serde(default)]
    pub points: Vec<PointConfig>,
    /// История состояния точек.
    #[serde(default)]
    pub history: HistoryConfig,
    /// Уведомления о проблемах (Telegram, webhook); нет раздела — уведомлений нет.
    #[serde(default)]
    pub notify: Option<NotifyConfig>,
}

/// История состояния точек: события «проблема появилась / устранена / нет связи / связь
/// восстановлена». Хранится в `state_file` и ограничена по числу и возрасту событий.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    /// Не больше этого числа событий на точку (старые удаляются).
    pub max_events_per_point: usize,
    /// События старше этого числа дней удаляются.
    pub max_age_days: u32,
    /// Как часто сервер пересчитывает проблемы всех точек (и без входящих «пульсов» —
    /// так фиксируется «нет связи»), секунд.
    pub evaluate_interval_secs: u64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            max_events_per_point: 200,
            max_age_days: 30,
            evaluate_interval_secs: 60,
        }
    }
}

/// Секрет из конфигурации: в отладочный вывод и журналы не попадает.
#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("«скрыто»")
    }
}

/// Откуда взять секрет: прямо из конфигурации, из переменной окружения или из файла.
/// Указывается ровно один вариант.
#[derive(Debug, Clone, Default)]
pub struct SecretSource<'a> {
    pub name: &'a str,
    pub plain: Option<&'a SecretString>,
    pub env: Option<&'a str>,
    pub file: Option<&'a std::path::Path>,
}

impl SecretSource<'_> {
    fn count(&self) -> usize {
        usize::from(self.plain.is_some())
            + usize::from(self.env.is_some())
            + usize::from(self.file.is_some())
    }

    /// Проверка на этапе разбора конфигурации (без чтения окружения и файлов).
    pub fn validate(&self, required: bool) -> Result<(), String> {
        let n = self.count();
        if n > 1 {
            return Err(format!(
                "{0}: укажите только один из вариантов {0}, {0}_env, {0}_file",
                self.name
            ));
        }
        if required && n == 0 {
            return Err(format!(
                "{0}: укажите {0}, {0}_env (переменная окружения) или {0}_file (файл)",
                self.name
            ));
        }
        Ok(())
    }

    /// Прочитать секрет. Ошибки не содержат значения секрета.
    pub fn resolve(&self) -> Result<Option<SecretString>, String> {
        self.read(false)
    }

    /// Пробелы могут быть частью пароля. Управляющие символы отвергаем до обрезки.
    pub(crate) fn resolve_password(&self) -> Result<Option<SecretString>, String> {
        self.read(true)
    }

    fn read(&self, password: bool) -> Result<Option<SecretString>, String> {
        self.validate(false)?;
        let value = if let Some(p) = self.plain {
            p.expose().to_string()
        } else if let Some(var) = self.env {
            std::env::var(var)
                .map_err(|_| format!("{}: переменная окружения {var} не задана", self.name))?
        } else if let Some(path) = self.file {
            std::fs::read_to_string(path).map_err(|e| {
                format!(
                    "{}: не удалось прочитать {}: {e}",
                    self.name,
                    path.display()
                )
            })?
        } else {
            return Ok(None);
        };
        if password && value.chars().any(char::is_control) {
            return Err("SMTP: недопустимый символ в пароле".into());
        }
        let value = if password {
            value.as_str()
        } else {
            value.trim()
        };
        if value.trim().is_empty() {
            return Err(format!("{}: пустое значение", self.name));
        }
        Ok(Some(SecretString::new(value)))
    }
}

mod email;
pub use email::{EmailConfig, SmtpTlsMode};

fn default_min_severity() -> Severity {
    Severity::Error
}

/// Уведомления о проблемах точек.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyConfig {
    /// Наименьшая важность для уведомления: `"error"` (по умолчанию) или `"warn"`.
    #[serde(default = "default_min_severity")]
    pub min_severity: Severity,
    /// Проблема (или её устранение) должна держаться столько циклов проверки подряд.
    #[serde(default = "default_confirm_cycles")]
    pub confirm_cycles: u32,
    /// …и не меньше этого числа секунд (защита от «мигания»).
    #[serde(default)]
    pub confirm_secs: u64,
    /// Сколько секунд собирать события в одно сообщение.
    #[serde(default = "default_group_secs")]
    pub group_secs: u64,
    /// Не больше этого числа сообщений в минуту (остальные события объединяются).
    #[serde(default = "default_max_per_minute")]
    pub max_per_minute: u32,
    /// Наибольшее число событий в очереди отправки (при переполнении новые отбрасываются
    /// с отметкой в следующем сообщении).
    #[serde(default = "default_queue_size")]
    pub queue_size: usize,
    /// Повторные попытки отправки при сбое сети или ответе 5xx/429.
    #[serde(default = "default_retries")]
    pub retries: u32,
    /// Внешний адрес страницы парка для ссылок в сообщениях (`https://fleet.example.ru`).
    #[serde(default)]
    pub public_url: Option<String>,
    /// Разрешить `http://` для адресов отправки (только для испытаний в закрытой сети).
    #[serde(default)]
    pub allow_insecure_http: bool,
    #[serde(default)]
    pub telegram: Option<TelegramConfig>,
    #[serde(default)]
    pub webhook: Option<WebhookConfig>,
    pub email: Option<EmailConfig>,
}

fn default_confirm_cycles() -> u32 {
    2
}
fn default_group_secs() -> u64 {
    10
}
fn default_max_per_minute() -> u32 {
    10
}
fn default_queue_size() -> usize {
    1000
}
fn default_retries() -> u32 {
    3
}

fn default_telegram_api() -> String {
    "https://api.telegram.org".to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    /// Токен бота (лучше — `bot_token_env` или `bot_token_file`).
    #[serde(default)]
    pub bot_token: Option<SecretString>,
    #[serde(default)]
    pub bot_token_env: Option<String>,
    #[serde(default)]
    pub bot_token_file: Option<PathBuf>,
    /// Чат: числовой идентификатор (`-1001234567890`) или `@канал`.
    pub chat_id: String,
    /// Тема в чате-форуме.
    #[serde(default)]
    pub message_thread_id: Option<i64>,
    /// Адрес Bot API (собственный ретранслятор сети — вместо стандартного).
    #[serde(default = "default_telegram_api")]
    pub api_base_url: String,
}

impl TelegramConfig {
    pub fn token_source(&self) -> SecretSource<'_> {
        SecretSource {
            name: "bot_token",
            plain: self.bot_token.as_ref(),
            env: self.bot_token_env.as_deref(),
            file: self.bot_token_file.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    /// Адрес, на который отправляется `POST` с JSON.
    pub url: String,
    /// Необязательный секрет: передаётся как `Authorization: Bearer <секрет>`.
    #[serde(default)]
    pub secret: Option<SecretString>,
    #[serde(default)]
    pub secret_env: Option<String>,
    #[serde(default)]
    pub secret_file: Option<PathBuf>,
}

impl WebhookConfig {
    pub fn secret_source(&self) -> SecretSource<'_> {
        SecretSource {
            name: "secret",
            plain: self.secret.as_ref(),
            env: self.secret_env.as_deref(),
            file: self.secret_file.as_deref(),
        }
    }
}

/// Проверить адрес отправки: `https://` (или `http://` при `allow_insecure_http`), без
/// логина, пароля и фрагмента. Возвращает адрес ровно как указан (без пробелов по краям):
/// завершающий `/` значим (перенаправления не выполняются), убирается только там, где из
/// адреса составляются другие.
pub fn check_url(name: &str, url: &str, allow_http: bool) -> Result<String, String> {
    let parsed =
        reqwest::Url::parse(url.trim()).map_err(|_| format!("{name}: некорректный адрес"))?;
    match parsed.scheme() {
        "https" => {}
        "http" if allow_http => {}
        "http" => {
            return Err(format!(
                "{name}: нужен https:// (http:// — только при allow_insecure_http = true)"
            ))
        }
        _ => return Err(format!("{name}: нужен адрес https://")),
    }
    if parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(format!("{name}: адрес без логина, пароля и фрагмента (#…)"));
    }
    Ok(url.trim().to_string())
}

/// Адрес Bot API (`telegram.api_base_url`): как [`check_url`], но ещё и без параметров
/// (`?…`) — из него составляется адрес запроса с токеном бота, и токен не должен оказаться
/// внутри параметров. Возвращает разобранный адрес: путь запроса добавляется сегментами.
pub fn parse_api_base_url(name: &str, url: &str, allow_http: bool) -> Result<reqwest::Url, String> {
    let checked = check_url(name, url, allow_http)?;
    let parsed =
        reqwest::Url::parse(&checked).map_err(|_| format!("{name}: некорректный адрес"))?;
    if parsed.query().is_some() {
        return Err(format!("{name}: адрес без параметров (?…)"));
    }
    if parsed.cannot_be_a_base() {
        return Err(format!("{name}: некорректный адрес"));
    }
    Ok(parsed)
}

/// Внешний адрес страницы парка (`public_url`): `http://` или `https://`, с узлом, без
/// логина и пароля, параметров (`?…`) и фрагмента (`#…`) — адрес попадает в тексты
/// сообщений, и секреты в нём недопустимы. Ссылки из него строятся через [`reqwest::Url`].
pub fn parse_public_url(url: &str) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(url.trim())
        .map_err(|_| "public_url: некорректный адрес".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("public_url: нужен адрес http:// или https://".into());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("public_url: в адресе нет имени сервера".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(
            "public_url: логин и пароль в адресе недопустимы (адрес попадает в сообщения)".into(),
        );
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("public_url: адрес без параметров (?…) и фрагмента (#…)".into());
    }
    Ok(parsed)
}

impl NotifyConfig {
    pub fn validate(&self) -> Result<(), String> {
        let ctx = |e: String| format!("[notify] {e}");
        if self.telegram.is_none() && self.webhook.is_none() && self.email.is_none() {
            return Err(ctx(
                "укажите хотя бы один канал: [notify.email], [notify.telegram] или [notify.webhook]".into(),
            ));
        }
        if !(1..=100).contains(&self.confirm_cycles) {
            return Err(ctx("confirm_cycles: от 1 до 100".into()));
        }
        if self.confirm_secs > 86_400 {
            return Err(ctx("confirm_secs: не больше 86400".into()));
        }
        if self.group_secs > 600 {
            return Err(ctx("group_secs: не больше 600".into()));
        }
        if !(1..=60).contains(&self.max_per_minute) {
            return Err(ctx("max_per_minute: от 1 до 60".into()));
        }
        if !(10..=100_000).contains(&self.queue_size) {
            return Err(ctx("queue_size: от 10 до 100000".into()));
        }
        if self.retries > 10 {
            return Err(ctx("retries: не больше 10".into()));
        }
        if let Some(u) = &self.public_url {
            parse_public_url(u).map_err(ctx)?;
        }
        if let Some(e) = &self.email {
            e.validate(self.allow_insecure_http)?;
        }
        if let Some(t) = &self.telegram {
            t.token_source().validate(true).map_err(ctx)?;
            let chat = t.chat_id.trim();
            let ok = !chat.is_empty()
                && chat.len() <= 64
                && chat
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'@'));
            if !ok {
                return Err(ctx(
                    "telegram.chat_id: числовой идентификатор чата или @имя канала".into(),
                ));
            }
            parse_api_base_url(
                "telegram.api_base_url",
                &t.api_base_url,
                self.allow_insecure_http,
            )
            .map_err(ctx)?;
        }
        if let Some(w) = &self.webhook {
            w.secret_source().validate(false).map_err(ctx)?;
            check_url("webhook.url", &w.url, self.allow_insecure_http).map_err(ctx)?;
        }
        Ok(())
    }
}

/// Пороги выявления проблем.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Thresholds {
    /// Документ не передан в ОФД дольше этого числа часов — проблема.
    pub ofd_unsent_hours: u64,
    /// До окончания срока ФН осталось не больше этого числа дней — проблема.
    pub fn_expiry_days: i64,
    /// Точка не присылала «пульс» дольше этого числа минут — «нет связи».
    pub offline_minutes: u64,
    /// Минимальная рекомендуемая прошивка по типу устройства (`Atol5 = "5.16"`).
    pub min_firmware: BTreeMap<String, String>,
    /// Устаревшие версии ФФД.
    pub outdated_ffd: Vec<String>,
    /// Минимальная версия OpenKKM на точках (пусто — не проверять).
    pub min_openkkm_version: Option<String>,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            ofd_unsent_hours: 24,
            fn_expiry_days: 30,
            offline_minutes: 30,
            min_firmware: BTreeMap::from([("Atol5".to_string(), "5.16".to_string())]),
            outdated_ffd: vec!["1.0".into(), "1.05".into(), "1.1".into()],
            min_openkkm_version: None,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupConfig {
    /// Окно автоустановки обновлений для всех точек группы.
    #[serde(default)]
    pub update_window: Option<UpdateWindow>,
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointConfig {
    /// Идентификатор точки (тот же, что `point_id` в `[fleet]` на кассе).
    pub id: String,
    /// SHA-256 токена точки (сам токен хранится только на кассе).
    pub token_sha256: String,
    /// Название точки для страницы парка (например, «Москва, Тверская 1»).
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub group: Option<String>,
    /// Окно обновлений точки; приоритетнее окна группы.
    #[serde(default)]
    pub update_window: Option<UpdateWindow>,
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Текст ошибки разбора без фрагмента файла: в строке может быть токен бота или секрет
/// webhook, а ошибка попадает в журнал. Только место (строка, столбец) и описание, из
/// которого убраны значения в кавычках.
fn parse_error(text: &str, e: &toml::de::Error) -> String {
    let mut message = String::new();
    let mut quoted = false;
    for ch in e.message().chars() {
        if ch == '"' {
            if !quoted {
                message.push_str("\"…\"");
            }
            quoted = !quoted;
        } else if !quoted && ch != '\n' && ch != '\r' {
            message.push(ch);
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
    format!("ошибка разбора конфигурации{place}: {}", message.trim())
}

impl FleetServerConfig {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let cfg: Self = toml::from_str(text).map_err(|e| parse_error(text, &e))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !is_sha256_hex(self.admin_token_sha256.trim()) {
            return Err(
                "admin_token_sha256: нужен SHA-256 токена администратора (64 hex-символа)".into(),
            );
        }
        if self.points.len() > MAX_POINTS {
            return Err(format!("слишком много точек: больше {MAX_POINTS}"));
        }
        let h = &self.history;
        if !(1..=10_000).contains(&h.max_events_per_point) {
            return Err("[history] max_events_per_point: от 1 до 10000".into());
        }
        if !(1..=3650).contains(&h.max_age_days) {
            return Err("[history] max_age_days: от 1 до 3650".into());
        }
        if !(5..=3600).contains(&h.evaluate_interval_secs) {
            return Err("[history] evaluate_interval_secs: от 5 до 3600".into());
        }
        if let Some(n) = &self.notify {
            n.validate()?;
        }
        for (name, g) in &self.groups {
            if let Some(w) = &g.update_window {
                w.validate().map_err(|e| format!("группа «{name}»: {e}"))?;
            }
        }
        let mut seen = HashSet::new();
        for p in &self.points {
            if !is_valid_point_id(&p.id) {
                return Err(format!(
                    "некорректный id точки «{}»: латиница, цифры, «-», «_», «.», до 64 символов",
                    p.id
                ));
            }
            if !seen.insert(p.id.as_str()) {
                return Err(format!("точка «{}» описана дважды", p.id));
            }
            if !is_sha256_hex(p.token_sha256.trim()) {
                return Err(format!(
                    "точка «{}»: token_sha256 должен быть SHA-256 токена (64 hex-символа)",
                    p.id
                ));
            }
            if let Some(g) = &p.group {
                if !self.groups.contains_key(g) {
                    return Err(format!(
                        "точка «{}»: группа «{g}» не описана в [groups]",
                        p.id
                    ));
                }
            }
            if let Some(w) = &p.update_window {
                w.validate().map_err(|e| format!("точка «{}»: {e}", p.id))?;
            }
        }
        Ok(())
    }

    /// Окно обновлений точки: собственное, иначе окно группы, иначе без ограничений.
    pub fn update_window_for(&self, point: &PointConfig) -> Option<UpdateWindow> {
        point.update_window.clone().or_else(|| {
            point
                .group
                .as_ref()
                .and_then(|g| self.groups.get(g))
                .and_then(|g| g.update_window.clone())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn text(extra: &str) -> String {
        format!("admin_token_sha256 = \"{H}\"\n{extra}")
    }

    #[test]
    fn minimal_config_has_safe_defaults() -> Result<(), String> {
        let cfg = FleetServerConfig::from_toml(&text(""))?;
        assert_eq!(cfg.bind, "127.0.0.1:8790");
        assert_eq!(cfg.thresholds.ofd_unsent_hours, 24);
        assert_eq!(cfg.thresholds.fn_expiry_days, 30);
        assert_eq!(
            cfg.thresholds.min_firmware.get("Atol5").map(String::as_str),
            Some("5.16")
        );
        assert!(cfg.points.is_empty());
        Ok(())
    }

    #[test]
    fn point_window_overrides_group_window() -> Result<(), String> {
        let cfg = FleetServerConfig::from_toml(&text(&format!(
            r#"
[groups.msk]
update_window = {{ start = "02:00", end = "05:00" }}

[[points]]
id = "msk-001"
token_sha256 = "{H}"
group = "msk"

[[points]]
id = "msk-002"
token_sha256 = "{H}"
group = "msk"
update_window = {{ days = [7], start = "06:00", end = "07:00" }}

[[points]]
id = "spb-001"
token_sha256 = "{H}"
"#
        )))?;
        let w = |i: usize| cfg.points.get(i).and_then(|p| cfg.update_window_for(p));
        assert_eq!(w(0).map(|w| w.start), Some("02:00".to_string()));
        assert_eq!(w(1).map(|w| w.start), Some("06:00".to_string()));
        assert_eq!(w(2), None);
        Ok(())
    }

    #[test]
    fn history_and_notify_sections() -> Result<(), String> {
        let cfg = FleetServerConfig::from_toml(&text(""))?;
        assert_eq!(cfg.history.max_events_per_point, 200);
        assert_eq!(cfg.history.max_age_days, 30);
        assert!(cfg.notify.is_none());
        let cfg = FleetServerConfig::from_toml(&text(
            r#"
[history]
max_events_per_point = 50
[notify]
min_severity = "warn"
public_url = "https://fleet.example.ru"
[notify.telegram]
bot_token_file = "/run/secrets/tg"
chat_id = "-1001234567890"
message_thread_id = 7
[notify.webhook]
url = "https://hooks.example.ru/openkkm"
secret_env = "HOOK_SECRET"
"#,
        ))?;
        let n = cfg.notify.ok_or("нет [notify]")?;
        assert_eq!(n.min_severity, Severity::Warn);
        assert_eq!(n.confirm_cycles, 2);
        let tg = n.telegram.ok_or("нет telegram")?;
        assert_eq!(tg.api_base_url, "https://api.telegram.org");
        assert_eq!(cfg.history.max_events_per_point, 50);
        // Секрет в Debug не выводится.
        let s = SecretString::new("очень-секретно");
        assert!(!format!("{s:?}").contains("секретно"));
        Ok(())
    }

    #[test]
    fn packaged_example_config_parses() -> Result<(), String> {
        let example = include_str!("../../../packaging/fleet/fleet-server.example.toml");
        let text = example.replace("<sha256 токена администратора>", H);
        let cfg = FleetServerConfig::from_toml(&text)?;
        assert_eq!(cfg.history.max_events_per_point, 200);
        Ok(())
    }

    #[test]
    fn invalid_notify_configs_are_rejected() {
        let tg = "[notify.telegram]\nbot_token = \"1:a\"\nchat_id = \"1\"";
        for bad in [
            text("[notify]"),
            text("[history]\nmax_events_per_point = 0"),
            text("[history]\nmax_age_days = 0"),
            text(&format!("[notify]\nmax_per_minute = 0\n{tg}")),
            text(&format!("[notify]\nmin_severity = \"info\"\n{tg}")),
            text("[notify.telegram]\nchat_id = \"1\""),
            text("[notify.telegram]\nbot_token = \"1:a\"\nchat_id = \"1/2\""),
            text("[notify.telegram]\nbot_token = \"1:a\"\nchat_id = \"1\"\napi_base_url = \"http://relay.local\""),
            text("[notify.telegram]\nbot_token = \"1:a\"\nchat_id = \"1\"\napi_base_url = \"https://user:pw@relay.local\""),
            text("[notify.webhook]\nurl = \"ftp://hooks.example.ru\""),
            text("[notify.webhook]\nurl = \"https://h.example.ru\"\nsecret = \"a\"\nsecret_file = \"/x\""),
        ] {
            assert!(FleetServerConfig::from_toml(&bad).is_err(), "{bad}");
        }
        assert!(FleetServerConfig::from_toml(&text(
            "[notify]\nallow_insecure_http = true\n[notify.telegram]\nbot_token = \"1:a\"\nchat_id = \"1\"\napi_base_url = \"http://relay.local:8080\""
        ))
        .is_ok());
    }

    #[test]
    fn parse_error_does_not_leak_secrets() {
        let secret = "123456:SECRET-token-value";
        for bad in [
            // Незакрытая кавычка в токене бота.
            text(&format!(
                "[notify.telegram]\nbot_token = \"{secret}\nchat_id = \"1\"\n"
            )),
            // Незакрытая кавычка в секрете webhook.
            text(&format!(
                "[notify.webhook]\nurl = \"https://h.example.ru\"\nsecret = \"{secret}\n"
            )),
            // Лишняя кавычка после значения.
            text(&format!(
                "[notify.webhook]\nurl = \"https://h.example.ru\"\nsecret = \"{secret}\"\"\n"
            )),
            // Секрет в поле другого типа: значение не повторяется в описании ошибки.
            text(&format!(
                "[notify]\nconfirm_cycles = \"{secret}\"\n[notify.webhook]\nurl = \"https://h.example.ru\"\n"
            )),
        ] {
            let err = FleetServerConfig::from_toml(&bad).err().unwrap_or_default();
            assert!(err.starts_with("ошибка разбора конфигурации"), "{err}");
            assert!(!err.contains("SECRET"), "секрет в тексте ошибки: {err}");
            assert!(!err.contains("123456"), "{err}");
            assert!(err.contains("строка ") && err.contains("столбец "), "{err}");
            assert!(!err.contains('\n'), "без фрагмента файла: {err}");
        }
        let err = FleetServerConfig::from_toml(&text("[notify]\nconfirm_cycles = \"x\""))
            .err()
            .unwrap_or_default();
        assert!(err.contains("строка 3"), "{err}");
    }

    #[test]
    fn check_url_keeps_url_as_given() -> Result<(), String> {
        assert_eq!(
            check_url("u", " https://h.example.ru/alerts/ ", false)?,
            "https://h.example.ru/alerts/"
        );
        assert_eq!(
            check_url("u", "https://h.example.ru/alerts", false)?,
            "https://h.example.ru/alerts"
        );
        Ok(())
    }

    #[test]
    fn api_base_url_without_query_fragment_and_credentials() {
        let cfg = |u: &str| {
            FleetServerConfig::from_toml(&text(&format!(
                "[notify.telegram]\nbot_token = \"123456:ABC\"\nchat_id = \"1\"\napi_base_url = \"{u}\"\n"
            )))
        };
        assert!(cfg("https://api.telegram.org").is_ok());
        assert!(cfg("https://relay.example.ru/tg/").is_ok());
        for (bad, why) in [
            ("https://relay.example.ru/?x=", "параметров"),
            ("https://relay.example.ru/?", "параметров"),
            ("https://relay.example.ru/#x", "фрагмента"),
            ("https://user:pass@relay.example.ru/", "логина"),
            ("https://user@relay.example.ru/", "логина"),
        ] {
            let err = cfg(bad).err().unwrap_or_default();
            assert!(err.contains("telegram.api_base_url"), "{bad}: {err}");
            assert!(err.contains(why), "{bad}: {err}");
        }
        // У webhook параметры в адресе допустимы.
        assert!(FleetServerConfig::from_toml(&text(
            "[notify.webhook]\nurl = \"https://h.example.ru/hook?key=1\"\n"
        ))
        .is_ok());
    }

    #[test]
    fn public_url_without_credentials_query_and_fragment() {
        let cfg = |u: &str| {
            FleetServerConfig::from_toml(&text(&format!(
                "[notify]\npublic_url = \"{u}\"\n[notify.webhook]\nurl = \"https://h.example.ru\"\n"
            )))
        };
        assert!(cfg("https://fleet.example.ru/").is_ok());
        assert!(cfg("http://10.0.0.5:8080/fleet").is_ok());
        for (bad, why) in [
            ("https://admin:password@fleet.example.ru", "логин и пароль"),
            ("https://admin@fleet.example.ru", "логин и пароль"),
            ("https://fleet.example.ru/?token=secret", "параметров"),
            ("https://fleet.example.ru/#x", "фрагмента"),
            ("ftp://fleet.example.ru", "http://"),
        ] {
            let err = cfg(bad).err().unwrap_or_default();
            assert!(err.contains(why), "{bad}: {err}");
            assert!(
                !err.contains("password") && !err.contains("secret"),
                "{err}"
            );
        }
    }

    #[test]
    fn invalid_configs_are_rejected() {
        for bad in [
            "admin_token_sha256 = \"short\"".to_string(),
            text(&format!("[[points]]\nid = \"магазин\"\ntoken_sha256 = \"{H}\"")),
            text("[[points]]\nid = \"a\"\ntoken_sha256 = \"plain-token\""),
            text(&format!("[[points]]\nid = \"a\"\ntoken_sha256 = \"{H}\"\ngroup = \"nope\"")),
            text(&format!(
                "[[points]]\nid = \"a\"\ntoken_sha256 = \"{H}\"\n[[points]]\nid = \"a\"\ntoken_sha256 = \"{H}\""
            )),
            text("[groups.x]\nupdate_window = { start = \"99:00\", end = \"01:00\" }"),
            text("unknown_field = 1"),
            text("[[points]]\nid = \"a\"\ntoken = \"plaintext-token-in-config\""),
        ] {
            assert!(FleetServerConfig::from_toml(&bad).is_err(), "{bad}");
        }
    }
}
