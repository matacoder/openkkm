//! Уведомления о проблемах точек: SMTP, Telegram Bot API и webhook (POST JSON).
//!
//! * пересчёт проблем идёт в отдельной задаче ([`run_evaluator`]), приём «пульса» её не ждёт;
//! * защита от «мигания» ([`Debouncer`]): проблема и её устранение должны держаться
//!   `confirm_cycles` пересчётов подряд и не меньше `confirm_secs`;
//! * подтверждённые события в той же блокировке, что и отметка «о чём сообщено», кладутся в
//!   очередь каждого канала (она хранится в файле состояния), поэтому событие не теряется
//!   при остановке сервера или временном сбое отправки ([`spawn_senders`]);
//! * за `group_secs` события собираются в одно сообщение, сообщений — не больше
//!   `max_per_minute` в минуту на канал ([`RateLimiter`]);
//! * отправка — с тайм-аутами, без перенаправлений, с повторами и растущей паузой;
//! * пароль SMTP, токен бота и секрет webhook в журналы и тексты ошибок не попадают.

mod smtp;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::config::{check_url, parse_api_base_url, parse_public_url, NotifyConfig, SecretString};
use crate::history::{known_set, KnownProblem, KnownSet};
use crate::problems::{changed_text, resolved_text, Problem, Severity};
use crate::server::FleetState;

/// Наибольшее число событий в одном сообщении (остальные — в следующем).
pub const MAX_BATCH: usize = 200;
/// Строк событий в тексте сообщения; остальные — «…и ещё N».
pub const MAX_LINES: usize = 20;
/// Предел длины текста (у Telegram — 4096 символов).
pub const MAX_TEXT_CHARS: usize = 4000;
/// Описание одного события в тексте сообщения обрезается до этой длины.
pub const MAX_EVENT_CHARS: usize = 1000;
/// Ответ сервера читается не больше этого объёма.
const MAX_RESPONSE_BYTES: usize = 16 * 1024;
/// Пауза перед повтором: от `backoff` вдвое, но не больше этого.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Наибольшая пауза по `retry_after`/`Retry-After`.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);
/// Пауза перед новой попыткой отправить пакет, когда все повторы не удались: от `backoff`
/// вдвое, но не больше этого.
const MAX_FAILURE_PAUSE: Duration = Duration::from_secs(300);

/// Канал Telegram (имя очереди в файле состояния).
pub const CHANNEL_TELEGRAM: &str = "telegram";
/// Канал электронной почты.
pub const CHANNEL_EMAIL: &str = "email";
/// Канал webhook.
pub const CHANNEL_WEBHOOK: &str = "webhook";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    /// Появилась проблема.
    Problem,
    /// Изменилась важность или ступень проблемы (срок ФН истекает → истёк).
    Changed,
    /// Устранена.
    Resolved,
}

/// Событие для уведомления.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub at: DateTime<Utc>,
    pub point_id: String,
    pub point_name: String,
    pub kind: AlertKind,
    pub problem: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_device: Option<u32>,
    pub severity: Severity,
    pub message: String,
    /// Страница точки (если задан `public_url`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Ссылка на страницу сервера парка: путь `segments` от `public_url` (адрес собирается через
/// [`reqwest::Url`], сегменты кодируются).
pub fn page_link(base: &reqwest::Url, segments: &[&str]) -> Option<String> {
    let mut u = base.clone();
    {
        let mut path = u.path_segments_mut().ok()?;
        path.pop_if_empty();
        path.extend(segments);
    }
    u.set_query(None);
    u.set_fragment(None);
    Some(u.to_string())
}

/// Страница парка (`<public_url>/`).
pub fn fleet_link(base: &reqwest::Url) -> Option<String> {
    page_link(base, &[""])
}

/// Страница точки (`<public_url>/points/<id>`).
pub fn point_link(base: &reqwest::Url, point_id: &str) -> Option<String> {
    page_link(base, &["points", point_id])
}

// ---------------------------------------------------------------------------
// Защита от «мигания»

#[derive(Debug, Clone)]
pub struct DebounceSettings {
    pub min_severity: Severity,
    pub confirm_cycles: u32,
    pub confirm_delay: chrono::Duration,
}

impl DebounceSettings {
    pub fn from_config(cfg: &NotifyConfig) -> Self {
        Self {
            min_severity: cfg.min_severity,
            confirm_cycles: cfg.confirm_cycles.max(1),
            confirm_delay: chrono::Duration::seconds(
                i64::try_from(cfg.confirm_secs).unwrap_or(i64::MAX),
            ),
        }
    }
}

/// Состояние проблемы: важность и ступень (код проблемы, см. [`crate::problems::ESCALATIONS`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Obs {
    severity: Severity,
    kind: String,
}

#[derive(Debug, Clone)]
struct Track {
    /// Наблюдаемое состояние (не ниже порога) или `None` — проблемы нет/ниже порога.
    observed: Option<Obs>,
    since: DateTime<Utc>,
    cycles: u32,
    /// О каком состоянии уже сообщено.
    notified: Option<Obs>,
    /// Подтверждённое изменение отложено: очередь исправного канала была заполнена. Если
    /// изменение пропадёт, так и не попав в очередь, оно учитывается как пропущенное.
    deferred: bool,
    num_device: Option<u32>,
    message: String,
}

/// Подтверждение проблем перед уведомлением: каждое изменение должно продержаться
/// `confirm_cycles` пересчётов подряд и не меньше `confirm_delay`.
#[derive(Debug)]
pub struct Debouncer {
    s: DebounceSettings,
    tracks: HashMap<String, HashMap<String, Track>>,
}

impl Debouncer {
    pub fn new(s: DebounceSettings) -> Self {
        Self {
            s,
            tracks: HashMap::new(),
        }
    }

    /// О каких проблемах точки уже сообщено (для файла состояния).
    pub fn notified_set(&self, point_id: &str) -> KnownSet {
        self.tracks
            .get(point_id)
            .map(|tracks| {
                tracks
                    .iter()
                    .filter_map(|(key, t)| {
                        t.notified.as_ref().map(|n| {
                            (
                                key.clone(),
                                KnownProblem {
                                    problem: n.kind.clone(),
                                    num_device: t.num_device,
                                    severity: n.severity,
                                    message: t.message.clone(),
                                },
                            )
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Первый пересчёт после запуска и исходное состояние уведомлений. Для точки берётся
    /// сохранённое «о чём сообщено» (доставлено или лежит в очереди каналов, которая тоже
    /// восстановлена из файла состояния); если его нет (файл состояния старого формата,
    /// уведомления были выключены, новая точка) — сохранённый набор проблем, иначе
    /// текущий: уже известные проблемы повторно не отправляются. Проблемы, которые к
    /// остановке ещё не были подтверждены, подтверждаются заново и отправляются.
    pub fn start(&mut self, st: &FleetState, now: DateTime<Utc>) -> Vec<(String, Vec<Problem>)> {
        let notified = st.notified_snapshot();
        let mut known = st.known_snapshot();
        let first = st.evaluate(now);
        let seed: HashMap<String, KnownSet> = first
            .iter()
            .map(|(id, problems)| {
                let set = notified
                    .as_ref()
                    .and_then(|n| n.get(id).cloned())
                    .or_else(|| known.remove(id))
                    .unwrap_or_else(|| known_set(problems));
                (id.clone(), set)
            })
            .collect();
        self.seed(&seed);
        first
    }

    /// Учесть результаты пересчёта всех точек; подтверждённые изменения поставить в
    /// очереди каналов и в той же блокировке запомнить, о чём сообщено. Событий — не больше,
    /// чем свободно мест в очередях исправных каналов: остальные не отмечаются и
    /// формируются заново на следующих пересчётах. Возвращает поставленные в очередь события.
    pub fn observe_fleet(
        &mut self,
        st: &FleetState,
        results: &[(String, Vec<Problem>)],
        now: DateTime<Utc>,
    ) -> Vec<Alert> {
        let mut budget = st.outbox_room();
        let mut deferred = 0usize;
        let mut lost = 0u64;
        let mut alerts = Vec::new();
        let mut sets = HashMap::with_capacity(results.len());
        if let Some(ids) = st.managed_ids() {
            self.tracks.retain(|id, _| ids.contains(id));
        }
        for (id, problems) in results {
            if st.muted(id, now) {
                self.tracks.remove(id);
                self.seed(&HashMap::from([(id.clone(), known_set(problems))]));
                sets.insert(id.clone(), self.notified_set(id));
                continue;
            }
            let (a, d, l) =
                self.observe_limited(id, &st.point_name(id), problems, now, &mut budget);
            alerts.extend(a);
            deferred = deferred.saturating_add(d);
            lost = lost.saturating_add(l);
            sets.insert(id.clone(), self.notified_set(id));
        }
        if deferred > 0 {
            tracing::warn!(
                deferred,
                "Очередь уведомлений заполнена: события будут отправлены после освобождения очереди"
            );
        }
        if lost > 0 {
            tracing::warn!(
                lost,
                "Отложенные события устарели, не дождавшись места в очереди: учтены как пропущенные"
            );
        }
        st.commit_alerts(sets, &mut alerts, lost);
        alerts
    }

    /// Исходное состояние: эти проблемы считаются уже отправленными (после перезапуска
    /// сервера известные проблемы повторно не приходят).
    pub fn seed(&mut self, known: &HashMap<String, KnownSet>) {
        let long_ago = DateTime::<Utc>::UNIX_EPOCH;
        for (point, set) in known {
            let tracks = self.tracks.entry(point.clone()).or_default();
            for (key, k) in set {
                if k.severity < self.s.min_severity {
                    continue;
                }
                let obs = Obs {
                    severity: k.severity,
                    kind: k.problem.clone(),
                };
                tracks.insert(
                    key.clone(),
                    Track {
                        observed: Some(obs.clone()),
                        since: long_ago,
                        cycles: self.s.confirm_cycles,
                        notified: Some(obs),
                        deferred: false,
                        num_device: k.num_device,
                        message: k.message.clone(),
                    },
                );
            }
        }
    }

    /// Учесть текущие проблемы точки; вернуть подтверждённые изменения (без ограничения
    /// очереди — для проверок).
    pub fn observe(
        &mut self,
        point_id: &str,
        point_name: &str,
        problems: &[Problem],
        now: DateTime<Utc>,
    ) -> Vec<Alert> {
        let mut unlimited = usize::MAX;
        self.observe_limited(point_id, point_name, problems, now, &mut unlimited)
            .0
    }

    /// Учесть текущие проблемы точки; не больше `budget` событий (остальные подтверждённые
    /// изменения не отмечаются как сообщённые и формируются на следующем пересчёте).
    /// Отложенное изменение, которое пропало, так и не попав в очередь (проблема устранилась
    /// раньше, чем освободилось место), учитывается как пропущенное: о нём сообщит строка
    /// «пропущено событий» в следующем сообщении каждого канала.
    /// Возвращает события, число отложенных и число пропущенных.
    fn observe_limited(
        &mut self,
        point_id: &str,
        point_name: &str,
        problems: &[Problem],
        now: DateTime<Utc>,
        budget: &mut usize,
    ) -> (Vec<Alert>, usize, u64) {
        let cur: HashMap<String, &Problem> = problems.iter().map(|p| (p.key(), p)).collect();
        let tracks = self.tracks.entry(point_id.to_string()).or_default();
        for (key, p) in &cur {
            tracks.entry(key.clone()).or_insert_with(|| Track {
                observed: None,
                since: now,
                cycles: 0,
                notified: None,
                deferred: false,
                num_device: p.num_device,
                message: p.message.clone(),
            });
        }
        let s = &self.s;
        let mut alerts = Vec::new();
        let mut deferred = 0usize;
        let mut lost = 0u64;
        tracks.retain(|key, t| {
            let present = cur.get(key);
            let obs = present
                .filter(|p| p.severity >= s.min_severity)
                .map(|p| Obs {
                    severity: p.severity,
                    kind: p.kind.to_string(),
                });
            if let Some(p) = present {
                t.message = p.message.clone();
            }
            if obs == t.observed && t.cycles > 0 {
                t.cycles = t.cycles.saturating_add(1);
            } else {
                t.observed = obs;
                t.since = now;
                t.cycles = 1;
            }
            let stable = t.cycles >= s.confirm_cycles && now - t.since >= s.confirm_delay;
            // Отложенное изменение пропало: вернулось сообщённое состояние (подтверждённо,
            // или проблемы нет вовсе — тогда отметка удаляется сразу).
            if t.deferred && t.observed == t.notified && (stable || t.notified.is_none()) {
                t.deferred = false;
                lost = lost.saturating_add(1);
            }
            if stable && t.observed != t.notified {
                if *budget == 0 {
                    deferred = deferred.saturating_add(1);
                    t.deferred = true;
                    return true;
                }
                let (kind, problem, severity, message) = match (&t.notified, &t.observed) {
                    (None, Some(v)) => (
                        AlertKind::Problem,
                        v.kind.clone(),
                        v.severity,
                        t.message.clone(),
                    ),
                    (Some(old), None) => match present {
                        Some(p) if p.kind == old.kind => (
                            AlertKind::Changed,
                            p.kind.to_string(),
                            p.severity,
                            format!(
                                "Важность снижена ({} → {}): {}",
                                old.severity.label(),
                                p.severity.label(),
                                p.message
                            ),
                        ),
                        Some(p) => (
                            AlertKind::Changed,
                            p.kind.to_string(),
                            p.severity,
                            changed_text(&old.kind, old.severity, p.kind, p.severity, &p.message),
                        ),
                        None => (
                            AlertKind::Resolved,
                            old.kind.clone(),
                            old.severity,
                            resolved_text(&old.kind, &t.message),
                        ),
                    },
                    // Другая важность или другая ступень той же проблемы — одно сообщение
                    // об изменении, без «устранено».
                    (Some(old), Some(v)) => (
                        AlertKind::Changed,
                        v.kind.clone(),
                        v.severity,
                        changed_text(&old.kind, old.severity, &v.kind, v.severity, &t.message),
                    ),
                    (None, None) => return false,
                };
                *budget = budget.saturating_sub(1);
                alerts.push(Alert {
                    at: now,
                    point_id: point_id.to_string(),
                    point_name: point_name.to_string(),
                    kind,
                    problem,
                    num_device: t.num_device,
                    severity,
                    message,
                    url: None,
                });
                t.notified = t.observed.clone();
                t.deferred = false;
            }
            t.observed.is_some() || t.notified.is_some()
        });
        (alerts, deferred, lost)
    }
}

// ---------------------------------------------------------------------------
// Ограничение частоты

/// Не больше `per_minute` сообщений за любые 60 секунд.
#[derive(Debug)]
pub struct RateLimiter {
    per_minute: usize,
    sent: VecDeque<Instant>,
}

impl RateLimiter {
    pub fn new(per_minute: u32) -> Self {
        Self {
            per_minute: usize::try_from(per_minute.max(1)).unwrap_or(1),
            sent: VecDeque::new(),
        }
    }

    /// Сколько ждать до следующей отправки (`None` — можно сразу).
    pub fn delay(&mut self, now: Instant) -> Option<Duration> {
        let window = Duration::from_secs(60);
        while self
            .sent
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= window)
        {
            self.sent.pop_front();
        }
        if self.sent.len() < self.per_minute {
            return None;
        }
        self.sent
            .front()
            .map(|t| (*t + window).saturating_duration_since(now))
    }

    pub fn record(&mut self, now: Instant) {
        self.sent.push_back(now);
    }
}

// ---------------------------------------------------------------------------
// Текст сообщения

fn plural_events(n: usize) -> &'static str {
    let (d10, d100) = (n % 10, n % 100);
    if d10 == 1 && d100 != 11 {
        "событие"
    } else if (2..=4).contains(&d10) && !(12..=14).contains(&d100) {
        "события"
    } else {
        "событий"
    }
}

fn tag(a: &Alert) -> &'static str {
    match (a.kind, a.severity) {
        (AlertKind::Resolved, _) => "[УСТРАНЕНО]",
        (AlertKind::Changed, _) => "[ИЗМЕНЕНИЕ]",
        (AlertKind::Problem, Severity::Error) => "[ОШИБКА]",
        (AlertKind::Problem, Severity::Warn) => "[ПРЕДУПРЕЖДЕНИЕ]",
    }
}

fn who(a: &Alert) -> String {
    if a.point_name.is_empty() || a.point_name == a.point_id {
        a.point_id.clone()
    } else {
        format!("{} ({})", a.point_name, a.point_id)
    }
}

/// Обрезать по границе символа.
fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Текст сообщения (Telegram — обычный текст без разметки). `fleet_link` — ссылка на
/// страницу парка. Окончание («…и ещё N», переполнение очереди, ссылка) всегда помещается:
/// под него оставляется место, а события добавляются только целиком.
pub fn format_text(alerts: &[Alert], dropped: u64, fleet_link: Option<&str>) -> String {
    let header = format!(
        "OpenKKM · парк касс: {} {}",
        alerts.len(),
        plural_events(alerts.len())
    );
    let trailer = |rest: usize| {
        let mut t = String::new();
        if rest > 0 {
            t.push_str(&format!("\n\n…и ещё {rest} {}", plural_events(rest)));
        }
        if dropped > 0 {
            t.push_str(&format!(
                "\n\nОчередь уведомлений была переполнена: пропущено событий — {dropped}"
            ));
        }
        if let Some(link) = fleet_link {
            t.push_str(&format!("\n\nСтраница парка: {link}"));
        }
        t
    };
    let mut body = String::new();
    let mut used = header.chars().count();
    let mut shown = 0usize;
    for a in alerts.iter().take(MAX_LINES) {
        let mut block = format!(
            "\n\n{} {}\n{}",
            tag(a),
            who(a),
            clip_chars(&a.message, MAX_EVENT_CHARS)
        );
        if let Some(u) = &a.url {
            block.push('\n');
            block.push_str(u);
        }
        let len = block.chars().count();
        let rest = alerts.len().saturating_sub(shown + 1);
        if used + len + trailer(rest).chars().count() > MAX_TEXT_CHARS {
            break;
        }
        body.push_str(&block);
        used += len;
        shown += 1;
    }
    let out = format!(
        "{header}{body}{}",
        trailer(alerts.len().saturating_sub(shown))
    );
    // Только если сами заголовок и окончание длиннее предела.
    clip_chars(&out, MAX_TEXT_CHARS)
}

// ---------------------------------------------------------------------------
// Каналы отправки

#[derive(Debug)]
struct Telegram {
    /// Содержит токен — никогда не выводится.
    endpoint: SecretString,
    token: SecretString,
    chat_id: String,
    thread_id: Option<i64>,
}

#[derive(Debug)]
struct Webhook {
    url: String,
    secret: Option<SecretString>,
}

/// Настроенные каналы отправки.
#[derive(Debug)]
pub struct Channels {
    client: reqwest::Client,
    telegram: Option<Telegram>,
    webhook: Option<Webhook>,
    email: Option<crate::config::EmailConfig>,
    retries: u32,
    backoff: Duration,
    public_url: Option<reqwest::Url>,
}

/// Заменить секреты в тексте на `***`.
fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for s in secrets.iter().filter(|s| s.len() >= 4) {
        out = out.replace(s, "***");
    }
    out
}

impl Failure {
    fn message(self) -> String {
        match self {
            Self::Fatal(e) | Self::Retry(e, _) => e,
        }
    }
}
enum Failure {
    /// Повторить (сеть, HTTP 5xx, 429 или SMTP 4xx); `Some` — пауза, которую попросил сервер.
    Retry(String, Option<Duration>),
    /// Не повторять запрос (HTTP 4xx, перенаправление или SMTP 5xx).
    Fatal(String),
}

async fn read_limited(mut resp: reqwest::Response) -> Vec<u8> {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let room = MAX_RESPONSE_BYTES.saturating_sub(buf.len());
        buf.extend_from_slice(chunk.get(..room.min(chunk.len())).unwrap_or_default());
        if buf.len() >= MAX_RESPONSE_BYTES {
            break;
        }
    }
    buf
}

fn retry_after_header(resp: &reqwest::Response) -> Option<Duration> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

impl Channels {
    /// Каналы из конфигурации: секреты читаются из конфигурации, окружения или файлов.
    pub fn from_config(cfg: &NotifyConfig) -> Result<Self, String> {
        Self::build(cfg, true, Duration::from_secs(2))
    }

    /// `use_system_proxy` — учитывать `HTTPS_PROXY`/`HTTP_PROXY` (как обычно у программ).
    pub fn build(
        cfg: &NotifyConfig,
        use_system_proxy: bool,
        backoff: Duration,
    ) -> Result<Self, String> {
        cfg.validate()?;
        let ctx = |e: String| format!("[notify] {e}");
        let telegram = match &cfg.telegram {
            None => None,
            Some(t) => {
                let token = t
                    .token_source()
                    .resolve()
                    .map_err(ctx)?
                    .ok_or_else(|| ctx("bot_token: не задан".into()))?;
                let ok = token.expose().contains(':')
                    && token
                        .expose()
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'));
                if !ok {
                    return Err(ctx(
                        "bot_token: некорректный токен бота (ожидается вид 123456:ABC…)".into(),
                    ));
                }
                let mut endpoint = parse_api_base_url(
                    "telegram.api_base_url",
                    &t.api_base_url,
                    cfg.allow_insecure_http,
                )
                .map_err(ctx)?;
                endpoint
                    .path_segments_mut()
                    .map_err(|()| ctx("telegram.api_base_url: некорректный адрес".into()))?
                    .pop_if_empty()
                    .push(&format!("bot{}", token.expose()))
                    .push("sendMessage");
                Some(Telegram {
                    endpoint: SecretString::new(endpoint.to_string()),
                    token,
                    chat_id: t.chat_id.trim().to_string(),
                    thread_id: t.message_thread_id,
                })
            }
        };
        let webhook = match &cfg.webhook {
            None => None,
            Some(w) => Some(Webhook {
                url: check_url("webhook.url", &w.url, cfg.allow_insecure_http).map_err(ctx)?,
                secret: w.secret_source().resolve().map_err(ctx)?,
            }),
        };
        let mut email = cfg.email.clone();
        if let Some(c) = &mut email {
            c.password = c.password_source().resolve_password()?;
        }
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .user_agent(concat!("openkkm-fleet-server/", env!("CARGO_PKG_VERSION")));
        if !use_system_proxy {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| ctx(format!("не удалось создать HTTP-клиент: {e}")))?;
        Ok(Self {
            client,
            telegram,
            webhook,
            email,
            retries: cfg.retries,
            backoff,
            public_url: cfg
                .public_url
                .as_deref()
                .map(parse_public_url)
                .transpose()
                .map_err(ctx)?,
        })
    }

    /// Ссылка на страницу парка (если задан `public_url`).
    pub fn fleet_link(&self) -> Option<String> {
        self.public_url.as_ref().and_then(fleet_link)
    }

    /// Настроенные каналы (имена очередей).
    pub fn names(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.email.is_some() {
            out.push(CHANNEL_EMAIL);
        }
        if self.telegram.is_some() {
            out.push(CHANNEL_TELEGRAM);
        }
        if self.webhook.is_some() {
            out.push(CHANNEL_WEBHOOK);
        }
        out
    }

    fn secrets(&self) -> Vec<&str> {
        let mut s = Vec::new();
        if let Some(p) = self.email.as_ref().and_then(|c| c.password.as_ref()) {
            s.push(p.expose());
        }
        if let Some(t) = &self.telegram {
            s.push(t.token.expose());
            s.push(t.endpoint.expose());
        }
        if let Some(w) = self.webhook.as_ref().and_then(|w| w.secret.as_ref()) {
            s.push(w.expose());
        }
        s
    }

    async fn attempt(&self, req: reqwest::RequestBuilder, telegram: bool) -> Result<(), Failure> {
        let secrets = self.secrets();
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                let text = redact(&e.without_url().to_string(), &secrets);
                return Err(Failure::Retry(format!("ошибка сети: {text}"), None));
            }
        };
        let status = resp.status();
        // Webhook: доставлено при любом ответе 2xx.
        if status.is_success() && !telegram {
            return Ok(());
        }
        let header_wait = retry_after_header(&resp);
        let body = read_limited(resp).await;
        let parsed: Option<serde_json::Value> = serde_json::from_slice(&body).ok();
        let description = parsed
            .as_ref()
            .and_then(|v| v.get("description"))
            .and_then(|v| v.as_str())
            .map(|d| format!(": {}", clip_chars(&redact(d, &secrets), 200)))
            .unwrap_or_default();
        let mut status = status;
        if status.is_success() {
            // Telegram Bot API: доставлено, только если в ответе `"ok": true`. Ответ 2xx без
            // этого (промежуточный сервер, страница HTML) — не доставка; код ошибки берётся
            // из `error_code`, а без него попытка повторяется.
            let json = parsed.as_ref();
            if json
                .and_then(|v| v.get("ok"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                return Ok(());
            }
            let code = json
                .and_then(|v| v.get("error_code"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|c| u16::try_from(c).ok())
                .and_then(|c| reqwest::StatusCode::from_u16(c).ok())
                .filter(|c| c.is_client_error() || c.is_server_error());
            match code {
                Some(c) => status = c,
                None => {
                    let what = if json.is_some() {
                        "без «ok: true»"
                    } else {
                        "не JSON"
                    };
                    return Err(Failure::Retry(
                        format!("ответ {} {what}{description}", status.as_u16()),
                        None,
                    ));
                }
            }
        }
        let msg = format!("ответ {}{description}", status.as_u16());
        if status.is_redirection() {
            return Err(Failure::Fatal(format!(
                "{msg} (перенаправления не выполняются)"
            )));
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let body_wait = telegram
                .then(|| {
                    parsed
                        .as_ref()?
                        .get("parameters")?
                        .get("retry_after")?
                        .as_u64()
                })
                .flatten()
                .map(Duration::from_secs);
            return Err(Failure::Retry(msg, body_wait.or(header_wait)));
        }
        if status.is_server_error() {
            return Err(Failure::Retry(msg, header_wait));
        }
        Err(Failure::Fatal(msg))
    }

    async fn deliver(
        &self,
        make: impl Fn() -> reqwest::RequestBuilder,
        telegram: bool,
    ) -> Result<(), String> {
        let mut pause = self.backoff;
        let mut last = String::new();
        for attempt in 0..=self.retries {
            match self.attempt(make(), telegram).await {
                Ok(()) => return Ok(()),
                Err(Failure::Fatal(e)) => return Err(e),
                Err(Failure::Retry(e, wait)) => {
                    last = e;
                    if attempt == self.retries {
                        break;
                    }
                    let wait = wait.map_or(pause, |w| w.min(MAX_RETRY_AFTER));
                    tokio::time::sleep(wait).await;
                    pause = (pause * 2).min(MAX_BACKOFF);
                }
            }
        }
        Err(format!(
            "{last} (попыток: {})",
            self.retries.saturating_add(1)
        ))
    }

    async fn send_telegram(&self, t: &Telegram, text: &str) -> Result<(), String> {
        let mut body = json!({
            "chat_id": t.chat_id,
            "text": text,
            "disable_web_page_preview": true,
        });
        if let Some(id) = t.thread_id {
            body["message_thread_id"] = json!(id);
        }
        self.deliver(|| self.client.post(t.endpoint.expose()).json(&body), true)
            .await
    }

    async fn send_webhook(&self, w: &Webhook, payload: &serde_json::Value) -> Result<(), String> {
        self.deliver(
            || {
                let mut req = self.client.post(&w.url).json(payload);
                if let Some(s) = &w.secret {
                    req = req.bearer_auth(s.expose());
                }
                req
            },
            false,
        )
        .await
    }

    /// Отправить текст (и полезную нагрузку для webhook) в один канал.
    async fn send_one(
        &self,
        channel: &str,
        text: &str,
        payload: &serde_json::Value,
    ) -> Result<(), Failure> {
        if let (CHANNEL_EMAIL, Some(c)) = (channel, &self.email) {
            return smtp::send(c, text, self.retries, self.backoff).await;
        }
        match channel {
            CHANNEL_TELEGRAM => match &self.telegram {
                Some(t) => self.send_telegram(t, text).await,
                None => Err("канал Telegram не настроен".into()),
            },
            CHANNEL_WEBHOOK => match &self.webhook {
                Some(w) => self.send_webhook(w, payload).await,
                None => Err("канал webhook не настроен".into()),
            },
            other => Err(format!("неизвестный канал «{other}»")),
        }
        .map_err(|e| Failure::Retry(e, None))
    }

    /// Отправить пакет событий в канал; ошибки записываются в журнал (без секретов).
    pub async fn send_to(
        &self,
        channel: &str,
        alerts: &[Alert],
        dropped: u64,
    ) -> Result<(), String> {
        self.send_batch(channel, alerts, dropped)
            .await
            .map_err(Failure::message)
    }
    async fn send_batch(
        &self,
        channel: &str,
        alerts: &[Alert],
        dropped: u64,
    ) -> Result<(), Failure> {
        let link = self.fleet_link();
        let text = format_text(alerts, dropped, link.as_deref());
        let payload = json!({
            "source": "openkkm-fleet-server",
            "sent_at": Utc::now(),
            "text": text,
            "dropped": dropped,
            "events": alerts,
        });
        let r = self.send_one(channel, &text, &payload).await;
        match &r {
            Ok(()) => tracing::info!(channel, events = alerts.len(), "Уведомление отправлено"),
            Err(Failure::Retry(e, _) | Failure::Fatal(e)) => {
                tracing::warn!(channel, "Уведомление не отправлено: {e}")
            }
        }
        r
    }

    /// Отправить пакет событий во все каналы.
    pub async fn send_alerts(
        &self,
        alerts: &[Alert],
        dropped: u64,
    ) -> Vec<(&'static str, Result<(), String>)> {
        let mut out = Vec::new();
        for name in self.names() {
            out.push((name, self.send_to(name, alerts, dropped).await));
        }
        out
    }

    /// Проверочное сообщение (`openkkm-fleet-server test-notify`).
    pub async fn send_test(&self) -> Vec<(&'static str, Result<(), String>)> {
        let mut text = format!(
            "OpenKKM · парк касс: проверка уведомлений ({} UTC). Если вы видите это сообщение, уведомления сервера парка настроены.",
            Utc::now().format("%d.%m.%Y %H:%M")
        );
        if let Some(u) = self.fleet_link() {
            text.push_str(&format!("\nСтраница парка: {u}"));
        }
        let payload = json!({
            "source": "openkkm-fleet-server",
            "sent_at": Utc::now(),
            "test": true,
            "text": text,
            "dropped": 0,
            "events": [],
        });
        let mut out = Vec::new();
        for name in self.names() {
            let label = if name == CHANNEL_TELEGRAM {
                "Telegram"
            } else {
                name
            };
            out.push((
                label,
                self.send_one(name, &text, &payload)
                    .await
                    .map_err(Failure::message),
            ));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Очереди каналов и задачи отправки

#[derive(Debug, Clone)]
pub struct SenderSettings {
    pub group: Duration,
    pub max_per_minute: u32,
    pub queue_size: usize,
}

impl SenderSettings {
    pub fn from_config(cfg: &NotifyConfig) -> Self {
        Self {
            group: Duration::from_secs(cfg.group_secs),
            max_per_minute: cfg.max_per_minute,
            queue_size: cfg.queue_size,
        }
    }
}

/// Зарегистрировать очереди настроенных каналов в состоянии сервера (очереди из файла
/// состояния сохраняются, лишние отбрасываются) и запустить по задаче отправки на канал.
pub fn spawn_senders(
    st: Arc<FleetState>,
    channels: Arc<Channels>,
    s: SenderSettings,
) -> Vec<JoinHandle<()>> {
    let names = channels.names();
    let wakes = st.register_outbox(&names, s.queue_size);
    names
        .into_iter()
        .zip(wakes)
        .map(|(name, wake)| {
            tokio::spawn(run_channel(
                Arc::clone(&st),
                Arc::clone(&channels),
                name,
                wake,
                s.clone(),
            ))
        })
        .collect()
}

/// Временная ошибка оставляет пакет в очереди. Окончательный отказ SMTP завершает доставку.
async fn run_channel(
    st: Arc<FleetState>,
    channels: Arc<Channels>,
    channel: &'static str,
    wake: Arc<Notify>,
    s: SenderSettings,
) {
    let mut limiter = RateLimiter::new(s.max_per_minute);
    let base_pause = channels.backoff.max(Duration::from_millis(1));
    let mut pause = base_pause;
    loop {
        if st.outbox_len(channel) == 0 {
            while st.outbox_len(channel) == 0 {
                wake.notified().await;
            }
            // Первое событие после затишья: ждём остальные, чтобы отправить одним сообщением.
            tokio::time::sleep(s.group).await;
        }
        if let Some(wait) = limiter.delay(Instant::now()) {
            tokio::time::sleep(wait).await;
        }
        // Пока ждали — пришли ещё события: они уходят тем же сообщением.
        let Some((batch, last, dropped)) = st.outbox_peek(channel, MAX_BATCH) else {
            continue;
        };
        limiter.record(Instant::now());
        match channels.send_batch(channel, &batch, dropped).await {
            Ok(()) | Err(Failure::Fatal(_)) => {
                st.outbox_ack(channel, last, dropped);
                pause = base_pause;
            }
            Err(_) => {
                st.outbox_failed(channel);
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(MAX_FAILURE_PAUSE);
            }
        }
    }
}

/// Периодический пересчёт проблем всех точек: история (и «нет связи» без входящих
/// «пульсов»), затем уведомления. Первый пересчёт — сразу после запуска.
pub async fn run_evaluator(
    st: Arc<FleetState>,
    interval: Duration,
    mut debouncer: Option<Debouncer>,
) {
    let first = match debouncer.as_mut() {
        Some(d) => d.start(&st, Utc::now()),
        None => {
            st.forget_notified();
            st.evaluate(Utc::now())
        }
    };
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    let mut results = first;
    loop {
        if let Some(d) = debouncer.as_mut() {
            d.observe_fleet(&st, &results, Utc::now());
        }
        tick.tick().await;
        results = st.evaluate(Utc::now());
    }
}

#[cfg(test)]
mod tests;
