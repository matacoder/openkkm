//! Уведомления о проблемах точек: Telegram Bot API и webhook (POST JSON).
//!
//! * пересчёт проблем идёт в отдельной задаче ([`run_evaluator`]), приём «пульса» её не ждёт;
//! * защита от «мигания» ([`Debouncer`]): проблема и её устранение должны держаться
//!   `confirm_cycles` пересчётов подряд и не меньше `confirm_secs`;
//! * события копятся в ограниченной очереди ([`Notifier`]), за `group_secs` собираются
//!   в одно сообщение, сообщений — не больше `max_per_minute` ([`RateLimiter`]);
//! * отправка — с тайм-аутами, без перенаправлений, с повторами и растущей паузой;
//! * токен бота и секрет webhook в журналы и тексты ошибок не попадают.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::config::{check_url, NotifyConfig, SecretString};
use crate::history::{known_set, KnownProblem, KnownSet};
use crate::problems::{resolved_text, Problem, Severity};
use crate::server::FleetState;

/// Наибольшее число событий в одном сообщении (остальные — в следующем).
pub const MAX_BATCH: usize = 200;
/// Строк событий в тексте сообщения; остальные — «…и ещё N».
pub const MAX_LINES: usize = 20;
/// Предел длины текста (у Telegram — 4096 символов).
pub const MAX_TEXT_CHARS: usize = 4000;
/// Ответ сервера читается не больше этого объёма.
const MAX_RESPONSE_BYTES: usize = 16 * 1024;
/// Пауза перед повтором: от `backoff` вдвое, но не больше этого.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Наибольшая пауза по `retry_after`/`Retry-After`.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    /// Появилась проблема.
    Problem,
    /// Изменилась важность.
    Changed,
    /// Устранена.
    Resolved,
}

/// Событие для уведомления.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Alert {
    pub at: DateTime<Utc>,
    pub point_id: String,
    pub point_name: String,
    pub kind: AlertKind,
    pub problem: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_device: Option<u32>,
    pub severity: Severity,
    pub message: String,
    /// Страница точки (если задан `public_url`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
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

#[derive(Debug, Clone)]
struct Track {
    /// Наблюдаемая важность (не ниже порога) или `None` — проблемы нет/ниже порога.
    observed: Option<Severity>,
    since: DateTime<Utc>,
    cycles: u32,
    /// О какой важности уже сообщено.
    notified: Option<Severity>,
    problem: String,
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
                        t.notified.map(|severity| {
                            (
                                key.clone(),
                                KnownProblem {
                                    problem: t.problem.clone(),
                                    num_device: t.num_device,
                                    severity,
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
    /// сохранённое «о чём сообщено»; если его нет (файл состояния старого формата,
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

    /// Учесть результаты пересчёта всех точек; вернуть подтверждённые изменения и
    /// запомнить в состоянии сервера, о чём сообщено.
    pub fn observe_fleet(
        &mut self,
        st: &FleetState,
        results: &[(String, Vec<Problem>)],
        now: DateTime<Utc>,
    ) -> Vec<Alert> {
        let mut alerts = Vec::new();
        let mut sets = HashMap::with_capacity(results.len());
        for (id, problems) in results {
            alerts.extend(self.observe(id, &st.point_name(id), problems, now));
            sets.insert(id.clone(), self.notified_set(id));
        }
        st.record_notified(sets);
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
                tracks.insert(
                    key.clone(),
                    Track {
                        observed: Some(k.severity),
                        since: long_ago,
                        cycles: self.s.confirm_cycles,
                        notified: Some(k.severity),
                        problem: k.problem.clone(),
                        num_device: k.num_device,
                        message: k.message.clone(),
                    },
                );
            }
        }
    }

    /// Учесть текущие проблемы точки; вернуть подтверждённые изменения для отправки.
    pub fn observe(
        &mut self,
        point_id: &str,
        point_name: &str,
        problems: &[Problem],
        now: DateTime<Utc>,
    ) -> Vec<Alert> {
        let cur: HashMap<String, &Problem> = problems.iter().map(|p| (p.key(), p)).collect();
        let tracks = self.tracks.entry(point_id.to_string()).or_default();
        for (key, p) in &cur {
            tracks.entry(key.clone()).or_insert_with(|| Track {
                observed: None,
                since: now,
                cycles: 0,
                notified: None,
                problem: p.kind.to_string(),
                num_device: p.num_device,
                message: p.message.clone(),
            });
        }
        let s = &self.s;
        let mut alerts = Vec::new();
        tracks.retain(|key, t| {
            let present = cur.get(key);
            let obs = present.map(|p| p.severity).filter(|v| *v >= s.min_severity);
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
            if stable && t.observed != t.notified {
                let (kind, severity, message) = match (t.notified, t.observed) {
                    (None, Some(v)) => (AlertKind::Problem, v, t.message.clone()),
                    (Some(old), None) => match present {
                        Some(p) => (
                            AlertKind::Changed,
                            p.severity,
                            format!(
                                "Важность снижена ({} → {}): {}",
                                old.label(),
                                p.severity.label(),
                                p.message
                            ),
                        ),
                        None => (
                            AlertKind::Resolved,
                            old,
                            resolved_text(&t.problem, &t.message),
                        ),
                    },
                    (Some(old), Some(v)) => (
                        AlertKind::Changed,
                        v,
                        format!(
                            "Важность изменилась ({} → {}): {}",
                            old.label(),
                            v.label(),
                            t.message
                        ),
                    ),
                    (None, None) => (AlertKind::Resolved, s.min_severity, String::new()),
                };
                alerts.push(Alert {
                    at: now,
                    point_id: point_id.to_string(),
                    point_name: point_name.to_string(),
                    kind,
                    problem: t.problem.clone(),
                    num_device: t.num_device,
                    severity,
                    message,
                    url: None,
                });
                t.notified = t.observed;
            }
            t.observed.is_some() || t.notified.is_some()
        });
        alerts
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

/// Текст сообщения (Telegram — обычный текст без разметки).
pub fn format_text(alerts: &[Alert], dropped: u64, public_url: Option<&str>) -> String {
    let mut out = format!(
        "OpenKKM · парк касс: {} {}",
        alerts.len(),
        plural_events(alerts.len())
    );
    for a in alerts.iter().take(MAX_LINES) {
        out.push_str(&format!("\n\n{} {}\n{}", tag(a), who(a), a.message));
        if let Some(u) = &a.url {
            out.push('\n');
            out.push_str(u);
        }
    }
    if alerts.len() > MAX_LINES {
        let rest = alerts.len() - MAX_LINES;
        out.push_str(&format!("\n\n…и ещё {rest} {}", plural_events(rest)));
    }
    if dropped > 0 {
        out.push_str(&format!(
            "\n\nОчередь уведомлений была переполнена: пропущено событий — {dropped}"
        ));
    }
    if let Some(base) = public_url {
        out.push_str(&format!("\n\nСтраница парка: {base}/"));
    }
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
    retries: u32,
    backoff: Duration,
    public_url: Option<String>,
}

/// Заменить секреты в тексте на `***`.
fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for s in secrets.iter().filter(|s| s.len() >= 4) {
        out = out.replace(s, "***");
    }
    out
}

enum Failure {
    /// Повторить (сеть, 5xx, 429); `Some` — пауза, которую попросил сервер.
    Retry(String, Option<Duration>),
    /// Не повторять (4xx, перенаправление).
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
                let base = check_url(
                    "telegram.api_base_url",
                    &t.api_base_url,
                    cfg.allow_insecure_http,
                )
                .map_err(ctx)?;
                Some(Telegram {
                    endpoint: SecretString::new(format!(
                        "{}/bot{}/sendMessage",
                        base.trim_end_matches('/'),
                        token.expose()
                    )),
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
            retries: cfg.retries,
            backoff,
            public_url: cfg
                .public_url
                .as_deref()
                .map(|u| u.trim().trim_end_matches('/').to_string()),
        })
    }

    pub fn public_url(&self) -> Option<&str> {
        self.public_url.as_deref()
    }

    fn secrets(&self) -> Vec<&str> {
        let mut s = Vec::new();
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
        if status.is_success() {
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

    /// Отправить текст (и полезную нагрузку для webhook) во все каналы.
    async fn send_all(
        &self,
        text: &str,
        payload: &serde_json::Value,
    ) -> Vec<(&'static str, Result<(), String>)> {
        let mut out = Vec::new();
        if let Some(t) = &self.telegram {
            out.push(("Telegram", self.send_telegram(t, text).await));
        }
        if let Some(w) = &self.webhook {
            out.push(("webhook", self.send_webhook(w, payload).await));
        }
        out
    }

    /// Отправить пакет событий; ошибки записываются в журнал (без секретов).
    pub async fn send_alerts(
        &self,
        alerts: &[Alert],
        dropped: u64,
    ) -> Vec<(&'static str, Result<(), String>)> {
        let text = format_text(alerts, dropped, self.public_url());
        let payload = json!({
            "source": "openkkm-fleet-server",
            "sent_at": Utc::now(),
            "text": text,
            "dropped": dropped,
            "events": alerts,
        });
        let results = self.send_all(&text, &payload).await;
        for (name, r) in &results {
            match r {
                Ok(()) => tracing::info!(
                    channel = name,
                    events = alerts.len(),
                    "Уведомление отправлено"
                ),
                Err(e) => tracing::warn!(channel = name, "Уведомление не отправлено: {e}"),
            }
        }
        results
    }

    /// Проверочное сообщение (`openkkm-fleet-server test-notify`).
    pub async fn send_test(&self) -> Vec<(&'static str, Result<(), String>)> {
        let mut text = format!(
            "OpenKKM · парк касс: проверка уведомлений ({} UTC). Если вы видите это сообщение, уведомления сервера парка настроены.",
            Utc::now().format("%d.%m.%Y %H:%M")
        );
        if let Some(u) = self.public_url() {
            text.push_str(&format!("\nСтраница парка: {u}/"));
        }
        let payload = json!({
            "source": "openkkm-fleet-server",
            "sent_at": Utc::now(),
            "test": true,
            "text": text,
            "dropped": 0,
            "events": [],
        });
        self.send_all(&text, &payload).await
    }
}

// ---------------------------------------------------------------------------
// Очередь и задача отправки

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

/// Постановка событий в ограниченную очередь отправки (никогда не ждёт).
#[derive(Debug, Clone)]
pub struct Notifier {
    tx: mpsc::Sender<Alert>,
    dropped: Arc<AtomicU64>,
    public_url: Option<String>,
}

impl Notifier {
    /// Запустить задачу отправки.
    pub fn spawn(channels: Arc<Channels>, s: SenderSettings) -> Self {
        let (tx, rx) = mpsc::channel(s.queue_size.max(1));
        let dropped = Arc::new(AtomicU64::new(0));
        let public_url = channels.public_url().map(str::to_string);
        tokio::spawn(run_sender(rx, channels, s, Arc::clone(&dropped)));
        Self {
            tx,
            dropped,
            public_url,
        }
    }

    pub fn push(&self, mut alert: Alert) {
        if let Some(base) = &self.public_url {
            alert.url = Some(format!("{base}/points/{}", alert.point_id));
        }
        match self.tx.try_send(alert) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                if self.dropped.fetch_add(1, Ordering::AcqRel) == 0 {
                    tracing::warn!("Очередь уведомлений переполнена, новые события отбрасываются");
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

async fn run_sender(
    mut rx: mpsc::Receiver<Alert>,
    channels: Arc<Channels>,
    s: SenderSettings,
    dropped: Arc<AtomicU64>,
) {
    let mut limiter = RateLimiter::new(s.max_per_minute);
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        let deadline = Instant::now() + s.group;
        while batch.len() < MAX_BATCH {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(a)) => batch.push(a),
                Ok(None) | Err(_) => break,
            }
        }
        if let Some(wait) = limiter.delay(Instant::now()) {
            tokio::time::sleep(wait).await;
        }
        // Пока ждали — пришли ещё события: они уходят тем же сообщением.
        while batch.len() < MAX_BATCH {
            match rx.try_recv() {
                Ok(a) => batch.push(a),
                Err(_) => break,
            }
        }
        limiter.record(Instant::now());
        let lost = dropped.swap(0, Ordering::AcqRel);
        channels.send_alerts(&batch, lost).await;
    }
}

/// Уведомления, подключённые к пересчёту проблем.
pub struct Watch {
    pub debouncer: Debouncer,
    pub notifier: Notifier,
}

/// Периодический пересчёт проблем всех точек: история (и «нет связи» без входящих
/// «пульсов»), затем уведомления. Первый пересчёт — сразу после запуска.
pub async fn run_evaluator(st: Arc<FleetState>, interval: Duration, mut watch: Option<Watch>) {
    let first = match watch.as_mut() {
        Some(w) => w.debouncer.start(&st, Utc::now()),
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
        if let Some(w) = watch.as_mut() {
            for a in w.debouncer.observe_fleet(&st, &results, Utc::now()) {
                w.notifier.push(a);
            }
        }
        tick.tick().await;
        results = st.evaluate(Utc::now());
    }
}

#[cfg(test)]
mod tests;
