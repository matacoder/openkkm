//! Легковесный сервер приёма анонимной телеметрии и ошибок OpenKKM (для деплоя в Dokploy на openkkm.ru).

mod diag;
#[path = "../../pan.rs"]
mod pan;
mod security;

use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
const MAX_FILE: u64 = 10 * 1024 * 1024;
const ARCHIVES: usize = 5;
const MAX_BODY: usize = 64 * 1024;

const MAX_RECENT_EVENTS: usize = 500;
const RELEASE_CACHE_TTL: Duration = Duration::from_secs(300);
const LANDING_HTML: &str = include_str!("../assets/landing.html");
const SWAGGER_HTML: &str = include_str!("../assets/swagger.html");
const FLEET_HTML: &str = include_str!("../assets/fleet.html");
const ROADMAP_HTML: &str = include_str!("../assets/roadmap.html");
const HELP_HTML: &str = include_str!("../assets/help.html");
const ICON_512: &[u8] = include_bytes!("../assets/icon-512.png");
const ICON_192: &[u8] = include_bytes!("../assets/icon-192.png");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../assets/apple-touch-icon.png");
const DENIS_PHOTO: &[u8] = include_bytes!("../assets/denis.jpg");
const MTKV_ICON: &[u8] = include_bytes!("../assets/mtkv-192.png");
const SHOT_FLEET_DASHBOARD: &[u8] = include_bytes!("../assets/shots/fleet-dashboard.png");
const SHOT_FLEET_MANAGE: &[u8] = include_bytes!("../assets/shots/fleet-manage.png");
const SHOT_WIZARD: &[u8] = include_bytes!("../assets/shots/wizard.png");
const SHOT_SETTINGS: &[u8] = include_bytes!("../assets/shots/settings.png");
const SHOT_SWAGGER: &[u8] = include_bytes!("../assets/shots/swagger.png");

const OFFICIAL_STANDARD_URLS: &[(&str, &str)] = &[
    (
        "ФНС России · 54-ФЗ и ККТ",
        "https://www.nalog.gov.ru/rn77/taxation/reference_work/newkkt/",
    ),
    (
        "ФНС России · Реестр ККТ и ФН",
        "https://kkt-online.nalog.gov.ru/",
    ),
    (
        "ЦРПТ · Честный ЗНАК",
        "https://xn--80ajghhoc2aj1c8b.xn--p1ai/",
    ),
    ("ЦРПТ · Сообщество markirovka.ru", "https://markirovka.ru/"),
    ("АТОЛ · Портал интеграции", "https://integration.atol.ru/"),
    ("АТОЛ · Центр загрузок ДТО 10", "https://fs.atol.ru/"),
    (
        "Штрих-М · GitHub fr_drv_ng",
        "https://github.com/shtrih-m/fr_drv_ng",
    ),
    ("INPAS · SmartSale / DualConnector", "https://www.inpas.ru/"),
    ("НСПК · СБП", "https://sbp.nspk.ru/"),
    (
        "GS1 · Стандарт DataMatrix",
        "https://www.gs1.org/standards/barcodes/datamatrix",
    ),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IncomingEvent {
    instance_id: String,
    app_version: String,
    os: String,
    arch: String,
    event_type: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    verbose: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diagnostic_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_detail: Option<String>,

    #[serde(default)]
    device_kind: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    error_category: Option<String>,
    #[serde(default)]
    error_code: Option<String>,
    #[serde(default)]
    sanitized_message: Option<String>,
    #[serde(default)]
    latency_ms: Option<u64>,
    /// Диагностический снимок события `diag_snapshot` (белый список — `diag.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diag: Option<serde_json::Value>,
    #[serde(default = "Utc::now")]
    timestamp: DateTime<Utc>,
}

struct CollectorState {
    data_file: PathBuf,
    audit_marker_file: PathBuf,
    history: Mutex<History>,
    disk: Arc<AsyncMutex<()>>,
    storage_errors: AtomicU64,
    alerts: mpsc::Sender<String>,
    /// Токен дашборда; `None` — дашборд отключён (токен не задан или слишком короткий).
    dashboard_token: Option<String>,
    rate_limiter: security::RateLimiter,
    /// Брать адрес клиента из `X-Forwarded-For` (только за доверенным обратным прокси).
    trust_proxy: bool,
    telegram_bot_token: Option<String>,
    telegram_chat_id: Option<String>,
    github_repo: String,
    github_token: Option<String>,
    latest_release_cache: AsyncMutex<ReleaseCache>,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct DashQuery {
    token: Option<String>,
}

#[derive(Default)]
struct ReleaseCache {
    payload: Option<serde_json::Value>,
    retry_at: Option<Instant>,
}

impl IncomingEvent {
    fn sanitize(&mut self) -> bool {
        fn clean(value: &mut String, limit: usize) {
            *value = value
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(limit)
                .collect();
        }
        if self.verbose {
            if let Some(label) = &mut self.diagnostic_label {
                label.retain(|c| !c.is_control());
                *label = pan::mask_pan_only(label.trim()).chars().take(120).collect();
            }
            if let Some(detail) = &mut self.raw_detail {
                detail.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
                *detail = pan::mask_pan_only(detail).chars().take(16_000).collect();
            }
        } else {
            self.diagnostic_label = None;
            self.raw_detail = None;
        }
        clean(&mut self.instance_id, 128);
        clean(&mut self.app_version, 64);
        clean(&mut self.os, 32);
        clean(&mut self.arch, 32);
        clean(&mut self.event_type, 48);
        // Повторная очистка ПДн на сервере: клиент мог быть старой версии или с ошибкой.
        // Выполняется до удаления управляющих символов, чтобы распознать разделитель GS
        // в кодах маркировки.
        for value in [
            &mut self.device_kind,
            &mut self.command,
            &mut self.error_category,
            &mut self.error_code,
        ]
        .into_iter()
        .flatten()
        {
            *value = security::scrub_pii(value, false);
        }
        if let Some(msg) = &mut self.sanitized_message {
            *msg = security::scrub_pii(msg, true);
        }
        for value in [
            &mut self.device_kind,
            &mut self.command,
            &mut self.error_category,
            &mut self.error_code,
        ]
        .into_iter()
        .flatten()
        {
            clean(value, 96);
        }
        if let Some(msg) = &mut self.sanitized_message {
            clean(msg, 300);
        }
        // У снимка свободного текста нет (этап и код — в самом снимке): текст старого или
        // поддельного клиента не сохраняется и не уходит в Telegram.
        if self.event_type == "diag_snapshot" {
            self.sanitized_message = None;
        }
        // Снимок принимается только у события diag_snapshot.
        self.diag = self
            .diag
            .take()
            .filter(|_| self.event_type == "diag_snapshot")
            .and_then(|d| diag::sanitize_diag(&d));
        self.timestamp = self.timestamp.min(Utc::now());
        [
            &self.instance_id,
            &self.app_version,
            &self.os,
            &self.arch,
            &self.event_type,
        ]
        .iter()
        .all(|v| !v.trim().is_empty())
    }
}

#[derive(Default)]
struct History {
    recent: VecDeque<IncomingEvent>,
    total: u64,
    active: HashMap<String, DateTime<Utc>>,
}

impl History {
    fn record(&mut self, ev: IncomingEvent) {
        self.total += 1;
        let cutoff = Utc::now() - ChronoDuration::hours(24);
        if self.total.is_multiple_of(1024) {
            self.active.retain(|_, t| *t >= cutoff);
        }
        if ev.timestamp >= cutoff {
            let last = self
                .active
                .entry(ev.instance_id.clone())
                .or_insert(ev.timestamp);
            *last = (*last).max(ev.timestamp);
        }
        if self.recent.len() >= MAX_RECENT_EVENTS {
            self.recent.pop_back();
        }
        self.recent.push_front(ev);
    }

    fn active_count(&mut self) -> usize {
        let cutoff = Utc::now() - ChronoDuration::hours(24);
        self.active.retain(|_, t| *t >= cutoff);
        self.active.len()
    }
}

fn segment(path: &Path, n: usize) -> PathBuf {
    if n == 0 {
        path.to_owned()
    } else {
        path.with_extension(format!("jsonl.{n}"))
    }
}

// Старые установки могли накопить файл без ротации. Берём хвост с границы записи.
fn segment_reader(path: &Path) -> std::io::Result<BufReader<File>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len <= MAX_FILE {
        return Ok(BufReader::new(file));
    }
    file.seek(SeekFrom::Start(len - MAX_FILE - 1))?;
    let mut reader = BufReader::new(file);
    reader.skip_until(b'\n')?;
    Ok(reader)
}

fn load_existing_events(path: &Path) -> History {
    let mut history = History::default();
    for n in (0..=ARCHIVES).rev() {
        let Ok(mut reader) = segment_reader(&segment(path, n)) else {
            continue;
        };
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader
                .by_ref()
                .take(MAX_BODY as u64 + 1)
                .read_until(b'\n', &mut line)
            {
                Ok(0) | Err(_) => break,
                _ if line.len() > MAX_BODY => {
                    if !line.ends_with(b"\n") && reader.skip_until(b'\n').is_err() {
                        break;
                    }
                    continue;
                }
                _ => {}
            }
            if let Ok(mut ev) = serde_json::from_slice::<IncomingEvent>(&line) {
                if ev.sanitize() {
                    history.record(ev);
                }
            }
        }
    }
    history
}

fn append_event(path: &Path, event: &IncomingEvent) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    let open = || OpenOptions::new().create(true).append(true).open(path);
    let mut file = open()?;
    if file.metadata()?.len() + line.len() as u64 > MAX_FILE {
        drop(file);
        for n in (0..ARCHIVES).rev() {
            let src = segment(path, n);
            if src.try_exists()? {
                std::fs::rename(src, segment(path, n + 1))?;
            }
        }
        file = open()?;
    }
    file.write_all(&line)
}

async fn telegram_worker(
    mut rx: mpsc::Receiver<String>,
    http: reqwest::Client,
    bot: String,
    chat: String,
    dedup_window: Duration,
) {
    let url = format!("https://api.telegram.org/bot{bot}/sendMessage");
    let mut dedup = security::AlertDedup::new(dedup_window);
    while let Some(text) = rx.recv().await {
        let Some(text) = dedup.admit(&text, Instant::now()) else {
            continue;
        };
        let _ = http
            .post(&url)
            .json(&json!({"chat_id":chat,"text":text}))
            .send()
            .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8080);
    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "data".to_string());
    let _ = tokio::fs::create_dir_all(&data_dir).await;
    let data_file = PathBuf::from(&data_dir).join("telemetry_events.jsonl");
    let audit_marker_file = PathBuf::from(&data_dir).join("last_standards_audit.txt");

    let path = data_file.clone();
    let Ok(history) = tokio::task::spawn_blocking(move || load_existing_events(&path)).await else {
        tracing::error!("Не удалось восстановить историю событий");
        return;
    };
    let (alerts, rx) = mpsc::channel(64);
    let dashboard_token = security::dashboard_token_from(std::env::var("DASHBOARD_TOKEN").ok());
    if dashboard_token.is_none() {
        tracing::warn!(
            "Дашборд отключён: DASHBOARD_TOKEN не задан, слишком короткий (меньше {} символов) или является заглушкой из примера. Приём событий работает.",
            security::MIN_DASHBOARD_TOKEN_LEN
        );
    }
    let rate_limit = env_u64("RATE_LIMIT_PER_MIN")
        .map_or(security::DEFAULT_RATE_LIMIT_PER_MIN, |v| {
            u32::try_from(v).unwrap_or(u32::MAX)
        });
    let trust_proxy = matches!(
        std::env::var("TRUST_PROXY").ok().as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    );
    let dedup_window = env_u64("ALERT_DEDUP_WINDOW_SECS")
        .map_or(security::DEFAULT_ALERT_DEDUP_WINDOW, Duration::from_secs);
    tracing::info!(
        rate_limit_per_min = rate_limit,
        trust_proxy,
        alert_dedup_window_secs = dedup_window.as_secs(),
        "Параметры защиты коллектора"
    );
    let state = Arc::new(CollectorState {
        data_file,
        audit_marker_file,
        history: Mutex::new(history),
        disk: Arc::new(AsyncMutex::new(())),
        storage_errors: AtomicU64::new(0),
        alerts,
        dashboard_token,
        rate_limiter: security::RateLimiter::new(rate_limit),
        trust_proxy,
        telegram_bot_token: std::env::var("TELEGRAM_BOT_TOKEN")
            .ok()
            .filter(|s| !s.is_empty()),
        telegram_chat_id: std::env::var("TELEGRAM_CHAT_ID")
            .ok()
            .filter(|s| !s.is_empty()),
        github_repo: std::env::var("GITHUB_REPO")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "matacoder/openkkm".to_string()),
        github_token: std::env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty()),
        latest_release_cache: AsyncMutex::new(ReleaseCache::default()),
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .user_agent(format!("OpenKKM-Site/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new()),
    });

    if let (Some(bot), Some(chat)) = (&state.telegram_bot_token, &state.telegram_chat_id) {
        tokio::spawn(telegram_worker(
            rx,
            state.http.clone(),
            bot.clone(),
            chat.clone(),
            dedup_window,
        ));
    } else {
        drop(rx);
    }
    spawn_monthly_standards_audit(state.clone());

    let app = collector_router(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("OpenKKM Telemetry Collector listening on http://{addr}");
    if let Ok(listener) = tokio::net::TcpListener::bind(addr).await {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal())
        .await;
    }
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

fn collector_router(state: Arc<CollectorState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route(
            "/api/v1/events",
            post(ingest_event)
                .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
                .layer(from_fn_with_state(state.clone(), ingest_rate_limit)),
        )
        .route("/api/v1/stats", get(get_stats))
        .route("/api/v1/export", get(export_jsonl))
        .route("/api/v1/latest-release", get(latest_release))
        .route("/api/v1/standards-audit", get(standards_audit_info))
        .route("/openapi.json", get(openapi_json))
        .route("/", get(home))
        .route("/dashboard", get(dashboard_page))
        .route(
            "/dashboard.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    DASHBOARD_JS,
                )
            }),
        )
        .route("/icon-512.png", get(|| png(ICON_512)))
        .route("/icon-192.png", get(|| png(ICON_192)))
        .route("/apple-touch-icon.png", get(|| png(APPLE_TOUCH_ICON)))
        .route("/favicon.ico", get(|| png(ICON_192)))
        .route("/mtkv-192.png", get(|| png(MTKV_ICON)))
        .route("/denis.jpg", get(|| image(DENIS_PHOTO, "image/jpeg")))
        .route(
            "/shots/fleet-dashboard.png",
            get(|| png(SHOT_FLEET_DASHBOARD)),
        )
        .route("/shots/fleet-manage.png", get(|| png(SHOT_FLEET_MANAGE)))
        .route("/shots/wizard.png", get(|| png(SHOT_WIZARD)))
        .route("/shots/settings.png", get(|| png(SHOT_SETTINGS)))
        .route("/shots/swagger.png", get(|| png(SHOT_SWAGGER)))
        .with_state(state)
        .merge(public_pages())
        .layer(from_fn(redirect_public_pages))
}

async fn redirect_public_pages(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if !matches!(*req.method(), Method::GET | Method::HEAD)
        || path.starts_with("/api/")
        || path == "/healthz"
        || path == "/health"
        || path.starts_with("/dashboard")
        || !path.starts_with('/')
        || path.starts_with("//")
    {
        return next.run(req).await;
    }

    let headers = req.headers();
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .and_then(|first| first.trim().parse::<axum::http::uri::Authority>().ok())
        .map(|authority| authority.host().to_ascii_lowercase());
    if matches!(
        host.as_deref(),
        Some("www.openkkm.ru" | "openkkm.com" | "www.openkkm.com" | "openkkm.mtkv.ru")
    ) {
        let target = req.uri().path_and_query().map_or("/", |pq| pq.as_str());
        return (
            StatusCode::MOVED_PERMANENTLY,
            [(header::LOCATION, format!("https://openkkm.ru{target}"))],
        )
            .into_response();
    }
    next.run(req).await
}

/// Resolves on SIGTERM (Swarm stopping the old task) or Ctrl+C, so in-flight requests finish.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    tracing::info!("Shutdown signal received, draining connections");
}

const DASHBOARD_DISABLED: &str = "Панель мониторинга отключена: задайте переменную окружения DASHBOARD_TOKEN длиной не менее 16 символов и перезапустите коллектор.";
const DASHBOARD_UNAUTHORIZED: &str = "Требуется авторизация: откройте /dashboard?token=<DASHBOARD_TOKEN> или передайте заголовок Authorization: Bearer <DASHBOARD_TOKEN>.";

fn dashboard_disabled() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CACHE_CONTROL, "no-store")],
        DASHBOARD_DISABLED,
    )
        .into_response()
}

fn dashboard_unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::WWW_AUTHENTICATE, "Bearer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        DASHBOARD_UNAUTHORIZED,
    )
        .into_response()
}

/// Доступ к API дашборда: только `Authorization: Bearer` или cookie сессии.
/// Параметр `?token=` здесь не принимается (он попадает в логи прокси и историю браузера).
fn authorize(st: &CollectorState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(token) = st.dashboard_token.as_deref() else {
        return Err(dashboard_disabled());
    };
    if security::is_authorized(token, headers) {
        Ok(())
    } else {
        Err(dashboard_unauthorized())
    }
}

/// Ограничение частоты приёма событий по IP клиента (ответ 429).
async fn ingest_rate_limit(
    State(st): State<Arc<CollectorState>>,
    req: Request,
    next: Next,
) -> Response {
    let socket = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let ip = security::client_ip(req.headers(), socket, st.trust_proxy);
    if !st.rate_limiter.allow(ip, Instant::now()) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "60")],
            Json(json!({"ok": false, "error": "Слишком много запросов, повторите позже"})),
        )
            .into_response();
    }
    next.run(req).await
}

async fn health(State(st): State<Arc<CollectorState>>) -> impl IntoResponse {
    let total = st.history.lock().map(|g| g.total).unwrap_or(0);
    Json(json!({
        "status": "ok",
        "service": "openkkm-telemetry-collector",
        "version": env!("CARGO_PKG_VERSION"),
        "events_received": total, "storage_errors": st.storage_errors.load(Ordering::Relaxed)
    }))
}

async fn ingest_event(
    State(st): State<Arc<CollectorState>>,
    Json(mut ev): Json<IncomingEvent>,
) -> Response {
    if !ev.sanitize() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let guard = st.disk.clone().lock_owned().await;
    let state = st.clone();
    let result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let _guard = guard;
        append_event(&state.data_file, &ev)?;
        if let Some(text) = alert_text(&ev) {
            if !state.alerts.is_closed() {
                let _ = state.alerts.try_send(text);
            }
        }
        state
            .history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(ev);
        Ok(())
    })
    .await;
    if !matches!(result, Ok(Ok(()))) {
        st.storage_errors.fetch_add(1, Ordering::Relaxed);
        tracing::error!(?result, "Ошибка записи события");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    (StatusCode::ACCEPTED, Json(json!({"ok":true}))).into_response()
}

/// Текст алерта в Telegram для ошибок и диагностических снимков (из очищенного события).
fn alert_text(ev: &IncomingEvent) -> Option<String> {
    if !matches!(
        ev.event_type.as_str(),
        "error" | "init_error" | "diag_snapshot"
    ) {
        return None;
    }
    let mut text = format!(
        "⚠️ OpenKKM ошибка (v{} / {})\nТип: {}\nУстройство: {}\nКоманда: {}\nДетали: {}",
        ev.app_version,
        ev.os,
        ev.event_type,
        ev.device_kind.as_deref().unwrap_or("—"),
        ev.command.as_deref().unwrap_or("—"),
        ev.sanitized_message.as_deref().unwrap_or("—"),
    );
    if let Some(d) = &ev.diag {
        let line = diag::summary(d);
        if !line.is_empty() {
            text.push_str("\nДиагностика: ");
            text.push_str(&line);
        }
    }
    Some(text)
}

async fn get_stats(State(st): State<Arc<CollectorState>>, headers: HeaderMap) -> Response {
    if let Err(denied) = authorize(&st, &headers) {
        return denied;
    }
    let (list, total, active) = {
        let mut h = st.history.lock().unwrap_or_else(|e| e.into_inner());
        (h.recent.clone(), h.total, h.active_count())
    };
    let mut by_type: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_device: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_version: BTreeMap<String, usize> = BTreeMap::new();
    for ev in &list {
        *by_type.entry(ev.event_type.clone()).or_default() += 1;
        *by_version.entry(ev.app_version.clone()).or_default() += 1;
        if let Some(ref dk) = ev.device_kind {
            *by_device.entry(dk.clone()).or_default() += 1;
        }
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "total": total,
            "storage_errors": st.storage_errors.load(Ordering::Relaxed),
            "active_instances_24h": active,
            "by_type": by_type,
            "by_device": by_device,
            "by_version": by_version,
            "recent": list,
        })),
    )
        .into_response()
}

async fn export_jsonl(State(st): State<Arc<CollectorState>>, headers: HeaderMap) -> Response {
    if let Err(denied) = authorize(&st, &headers) {
        return denied;
    }
    let guard = st.disk.clone().lock_owned().await;
    let result = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let _guard = guard;
        let mut body = Vec::new();
        for n in (0..=ARCHIVES).rev() {
            let path = segment(&st.data_file, n);
            if !path.try_exists()? {
                continue;
            }
            segment_reader(&path)?
                .take(MAX_FILE)
                .read_to_end(&mut body)?;
        }
        Ok(body)
    })
    .await;
    match result {
        Ok(Ok(body)) => (
            [
                (header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            body,
        )
            .into_response(),
        _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

fn summarize_release(raw: &serde_json::Value) -> Option<serde_json::Value> {
    let tag_name = raw.get("tag_name")?.as_str()?;
    let assets: Vec<serde_json::Value> = raw
        .get("assets")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    Some(json!({
                        "name": a.get("name")?.as_str()?,
                        "size": a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                        "browser_download_url": a.get("browser_download_url")?.as_str()?,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();

    Some(json!({
        "tag_name": tag_name,
        "name": raw.get("name").and_then(|v| v.as_str()).unwrap_or(tag_name),
        "published_at": raw.get("published_at").and_then(|v| v.as_str()).unwrap_or(""),
        "html_url": raw.get("html_url").and_then(|v| v.as_str()).unwrap_or(""),
        "body": raw.get("body").and_then(|v| v.as_str()).unwrap_or(""),
        "assets": assets,
    }))
}

/// Cached proxy for the latest GitHub release so landing page visitors always see the newest
/// version immediately without hitting GitHub unauthenticated browser rate limits.
async fn latest_release(State(st): State<Arc<CollectorState>>) -> Response {
    let mut cache = st.latest_release_cache.lock().await;
    if cache.retry_at.is_some_and(|t| t > Instant::now()) {
        return release_response(&cache);
    }
    let url = format!(
        "https://api.github.com/repos/{}/releases/latest",
        st.github_repo
    );
    let mut req = st
        .http
        .get(&url)
        .header(header::ACCEPT, "application/vnd.github+json");
    if let Some(ref tok) = st.github_token {
        req = req.bearer_auth(tok);
    }

    let summary = match req
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
    {
        Ok(response) => response
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| summarize_release(&v)),
        Err(_) => None,
    };
    let ttl = if let Some(value) = summary {
        cache.payload = Some(value);
        RELEASE_CACHE_TTL
    } else {
        Duration::from_secs(60)
    };
    cache.retry_at = Some(Instant::now() + ttl);
    release_response(&cache)
}

fn release_response(cache: &ReleaseCache) -> Response {
    match &cache.payload {
        Some(data) => ([(header::CACHE_CONTROL, "public, max-age=60")], Json(data)).into_response(),
        None => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":"Не удалось получить свежий релиз с GitHub"})),
        )
            .into_response(),
    }
}

async fn png(bytes: &'static [u8]) -> Response {
    image(bytes, "image/png").await
}

async fn image(bytes: &'static [u8], mime: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        bytes,
    )
        .into_response()
}

const ROBOTS: &str = "User-agent: *
Allow: /
Disallow: /dashboard
Disallow: /api/

User-agent: OAI-SearchBot
User-agent: GPTBot
User-agent: ChatGPT-User
User-agent: ClaudeBot
User-agent: PerplexityBot
User-agent: Google-Extended
User-agent: Yandex
Allow: /
Disallow: /dashboard
Disallow: /api/

Sitemap: https://openkkm.ru/sitemap.xml
Host: https://openkkm.ru
";

const SITEMAP: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>https://openkkm.ru/</loc><changefreq>weekly</changefreq><priority>1.0</priority></url>
  <url><loc>https://openkkm.ru/fleet</loc><changefreq>weekly</changefreq><priority>0.9</priority></url>
  <url><loc>https://openkkm.ru/help</loc><changefreq>weekly</changefreq><priority>0.9</priority></url>
  <url><loc>https://openkkm.ru/roadmap</loc><changefreq>weekly</changefreq><priority>0.8</priority></url>
  <url><loc>https://openkkm.ru/swagger</loc><changefreq>monthly</changefreq><priority>0.8</priority></url>
  <url><loc>https://openkkm.ru/llms.txt</loc><changefreq>weekly</changefreq><priority>0.6</priority></url>
</urlset>
"#;

fn public_pages() -> Router {
    const MARKDOWN: &str = "text/markdown; charset=utf-8";
    Router::new()
        .route("/swagger", get(swagger_page))
        .route("/fleet", get(fleet_page))
        .route("/roadmap", get(roadmap_page))
        .route("/help", get(help_page))
        .route("/robots.txt", get(|| async { ROBOTS }))
        .route(
            "/sitemap.xml",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                    SITEMAP,
                )
            }),
        )
        .route(
            "/llms.txt",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, MARKDOWN)],
                    include_str!("../assets/llms.txt"),
                )
            }),
        )
        .route(
            "/llms-full.txt",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, MARKDOWN)],
                    include_str!("../assets/llms-full.txt"),
                )
            }),
        )
}

async fn swagger_page() -> Html<&'static str> {
    static PAGE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        SWAGGER_HTML.replacen("</head>", r#"<link rel="canonical" href="https://openkkm.ru/swagger">
<meta property="og:type" content="website">
<meta property="og:locale" content="ru_RU">
<meta property="og:site_name" content="OpenKKM">
<meta property="og:title" content="OpenKKM — справочник API и примеры запросов">
<meta property="og:description" content="Команды POST /Execute для работы с кассами, терминалами и маркировкой. Примеры запросов и ответов в Swagger.">
<meta property="og:url" content="https://openkkm.ru/swagger">
<meta property="og:image" content="https://openkkm.ru/shots/swagger.png">
</head>"#, 1)
    });
    Html(PAGE.as_str())
}

async fn fleet_page() -> Html<&'static str> {
    Html(FLEET_HTML)
}

async fn roadmap_page() -> Html<&'static str> {
    Html(ROADMAP_HTML)
}

async fn help_page() -> Html<&'static str> {
    Html(HELP_HTML)
}

async fn standards_audit_info(State(st): State<Arc<CollectorState>>) -> impl IntoResponse {
    let last_auto_ym = tokio::fs::read_to_string(&st.audit_marker_file)
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let sources: Vec<serde_json::Value> = OFFICIAL_STANDARD_URLS
        .iter()
        .map(|(name, url)| json!({ "name": name, "url": url }))
        .collect();
    Json(json!({
        "schedule": "1-е число каждого месяца, 09:00 МСК (06:00 UTC)",
        "last_full_audit": "2026-12-23",
        "last_auto_notification_month": last_auto_ym,
        "standards_doc": "https://github.com/matacoder/openkkm/blob/main/docs/STANDARDS.md",
        "roadmap_doc": "https://openkkm.ru/roadmap",
        "sources": sources,
    }))
}

/// Раз в час проверяет календарь: 1-го числа каждого месяца после 06:00 UTC (09:00 МСК)
/// проверяет доступность официальных источников и отправляет ежемесячный чек-лист аудита в Telegram.
fn spawn_monthly_standards_audit(st: Arc<CollectorState>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(3600));
        loop {
            ticker.tick().await;
            let now = Utc::now();
            if now.day() != 1 || now.hour() < 6 {
                continue;
            }
            let ym = format!("{:04}-{:02}", now.year(), now.month());
            let already = tokio::fs::read_to_string(&st.audit_marker_file)
                .await
                .ok()
                .map(|s| s.trim() == ym)
                .unwrap_or(false);
            if already {
                continue;
            }

            let mut lines = Vec::new();
            for (name, url) in OFFICIAL_STANDARD_URLS {
                let status = match st.http.head(*url).send().await {
                    Ok(r) => format!("HTTP {}", r.status().as_u16()),
                    Err(_) => "проверить вручную".to_string(),
                };
                lines.push(format!("• {name}: {status}"));
            }

            if let (Some(bot), Some(chat)) = (&st.telegram_bot_token, &st.telegram_chat_id) {
                let text = format!(
                    "📋 OpenKKM: Ежемесячный аудит стандартов РФ ({ym})\n\n\
                     Проверка официальных ресурсов:\n{}\n\n\
                     Чек-лист:\n\
                     1) Новые приказы ФНС (54-ФЗ, ФФД 1.2, НДС)\n\
                     2) ЦРПТ Честный ЗНАК (ЛМ ЧЗ 5995, ТС ПИоТ, новые группы)\n\
                     3) Обновления АТОЛ ДТО 10, Штрих-М, INPAS, Сбербанк, НСПК СБП\n\
                     4) Поиск новых источников и разбор телеметрии\n\
                     5) Обновить docs/STANDARDS.md и /roadmap",
                    lines.join("\n")
                );
                let url = format!("https://api.telegram.org/bot{bot}/sendMessage");
                let _ = st
                    .http
                    .post(&url)
                    .json(&json!({ "chat_id": chat, "text": text }))
                    .send()
                    .await;
            }

            let _ = tokio::fs::write(&st.audit_marker_file, &ym).await;
            tracing::info!(month = %ym, "Monthly standards audit notification completed");
        }
    });
}

/// Контракт v1 HTTP API OpenKKM (docs/openapi/openkkm-v1.yaml в JSON) — тот же документ,
/// что отдаёт сервер OpenKKM по `/openapi.json`.
const OPENAPI_V1_JSON: &str = include_str!("../../openkkm-server/src/openapi_v1.json");

async fn openapi_json() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        OPENAPI_V1_JSON,
    )
}

/// Публичная главная; `/?token=<DASHBOARD_TOKEN>` (старые закладки) ведёт на вход в дашборд.
async fn home(state: State<Arc<CollectorState>>, query: Query<DashQuery>) -> Response {
    if query.token.is_none() {
        return Html(LANDING_HTML).into_response();
    }
    dashboard_page(state, query).await
}

/// Страница дашборда. `?token=` используется только для первичного входа: при совпадении
/// выставляется cookie сессии (HttpOnly; Secure; SameSite=Strict) и выполняется редирект
/// на адрес без токена. Сама страница данных не содержит — данные отдаёт API с проверкой
/// cookie или заголовка Authorization.
async fn dashboard_page(
    State(st): State<Arc<CollectorState>>,
    Query(q): Query<DashQuery>,
) -> Response {
    let Some(expected) = st.dashboard_token.as_deref() else {
        return dashboard_disabled();
    };
    if let Some(given) = q.token.as_deref() {
        if !security::constant_time_eq(given.trim().as_bytes(), expected.as_bytes()) {
            return dashboard_unauthorized();
        }
        return (
            StatusCode::SEE_OTHER,
            [
                (header::SET_COOKIE, security::session_cookie(expected)),
                (header::LOCATION, "/dashboard".to_string()),
                (header::CACHE_CONTROL, "no-store".to_string()),
                (header::REFERRER_POLICY, "no-referrer".to_string()),
            ],
        )
            .into_response();
    }
    ([
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ],
    Html(r##"<!DOCTYPE html>
<html lang="ru"><head><meta charset="UTF-8"><title>OpenKKM — Мониторинг ошибок</title>
<style>
:root{--bg:#fafaf8;--surface:#ffffff;--subtle:#f3f2ee;--ink:#141518;--muted:#5c606b;--line:#e5e4df;--accent:#1d4ed8;--err:#b91c1c;--ok:#15803d}
@media (prefers-color-scheme:dark){:root:not([data-theme="light"]){--bg:#0d0e11;--surface:#14161b;--subtle:#1a1d24;--ink:#f2f3f5;--muted:#9aa0ad;--line:#252832;--accent:#2563eb;--err:#f87171;--ok:#4ade80}}
body{font:14px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",Inter,system-ui,sans-serif;background:var(--bg);color:var(--ink);margin:0;padding:24px 28px}
h1{font-size:18px;letter-spacing:-.01em;margin:0 0 12px}
.bar{display:flex;gap:16px;flex-wrap:wrap;align-items:center;margin-bottom:16px;font-size:13px;color:var(--muted)}
a.btn{background:var(--accent);color:#fff;padding:6px 12px;border-radius:7px;text-decoration:none;font-size:12.5px;font-weight:600}
table{width:100%;border-collapse:collapse;font-size:13px;margin-top:8px;background:var(--surface);border:1px solid var(--line);border-radius:10px;overflow:hidden}
th,td{padding:9px 12px;border-bottom:1px solid var(--line);text-align:left}th{color:var(--muted);background:var(--subtle);font-weight:600}
.err{color:var(--err);font-weight:600}.ok{color:var(--ok);font-weight:600}
summary{cursor:pointer;color:var(--accent);font-size:12px}pre.diag{font:12px/1.4 ui-monospace,Consolas,monospace;white-space:pre-wrap;margin:6px 0 0;max-width:640px}</style></head>
<body><h1>OpenKKM — Анонимная наблюдаемость (openkkm.ru)</h1>
<div class="bar"><span id="sum">Загрузка...</span><a class="btn" id="exp" href="#">Скачать JSONL</a></div>
<table><thead><tr><th>Время (UTC)</th><th>Тип</th><th>Версия</th><th>Устройство</th><th>Команда</th><th>Сообщение (без ПДн)</th></tr></thead><tbody id="tb"></tbody></table>
<script src="/dashboard.js"></script></body></html>"##)).into_response()
}

const DASHBOARD_JS: &str = r##"
const sp = new URLSearchParams(location.search);
if (sp.get('theme') === 'light') document.documentElement.setAttribute('data-theme', 'light');
// Авторизация — cookie сессии (HttpOnly), выданная при входе через /dashboard?token=...
async function request(path) {
  const response = await fetch(path, {credentials: 'same-origin', cache: 'no-store'});
  if (response.status === 401) throw new Error('Сессия не найдена или истекла: откройте /dashboard?token=<DASHBOARD_TOKEN>');
  if (response.status === 503) throw new Error(await response.text());
  if (!response.ok) throw new Error('Ошибка запроса (' + response.status + ')');
  return response;
}
document.getElementById('exp').onclick = async event => {
  event.preventDefault();
  try {
    const link = document.createElement('a');
    link.href = URL.createObjectURL(await (await request('/api/v1/export')).blob());
    link.download = 'events.jsonl';
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 1000);
  } catch { alert('Не удалось скачать события'); }
};
// Версии в снимке — массивы чисел; показываем их через точку (`[1,4,2,10]` → `1.4.2.10`).
function diagVersion(key, value) {
  if (key.endsWith('_version') && Array.isArray(value) && value.every(Number.isInteger)) return value.join('.');
  return value;
}
// Диагностический снимок — свёрнутым блоком; только textContent, без разметки из данных.
function diagDetails(diag) {
  const details = document.createElement('details');
  const summary = document.createElement('summary');
  summary.textContent = 'Диагностика';
  const pre = document.createElement('pre');
  pre.className = 'diag';
  pre.textContent = JSON.stringify(diag, diagVersion, 2);
  details.append(summary, pre);
  return details;
}
async function load(){
  const d = await (await request('/api/v1/stats')).json();
  document.getElementById('sum').textContent = `Всего событий: ${d.total} • Активных касс (24ч): ${d.active_instances_24h} • Версии: ${JSON.stringify(d.by_version)} • По типам: ${JSON.stringify(d.by_type)}`;
  const tb = document.getElementById('tb'); tb.replaceChildren();
  for(const e of d.recent){
    const tr = document.createElement('tr');
    const cls = (e.event_type === 'error' || e.event_type === 'init_error' || e.event_type === 'diag_snapshot') ? 'err' : 'ok';
    [e.timestamp, e.event_type, 'v' + e.app_version + ' (' + e.os + ')' + (e.diagnostic_label ? ' · ' + e.diagnostic_label : ''), e.device_kind, e.command, e.sanitized_message].forEach((value,i) => {
      const td = document.createElement('td');
      td.textContent = value || '—';
      if (i === 1) td.className = cls;
      if (i === 5 && e.diag && typeof e.diag === 'object') td.appendChild(diagDetails(e.diag));
      if (i === 5 && e.raw_detail) {
        const details = document.createElement('details');
        const summary = document.createElement('summary');
        summary.textContent = 'Подробная диагностика';
        const pre = document.createElement('pre');
        pre.style.cssText = 'white-space:pre-wrap;margin:6px 0 0;font-size:12px';
        pre.textContent = e.raw_detail;
        details.append(summary, pre);
        td.appendChild(details);
      }
      tr.appendChild(td);
    });
    tb.appendChild(tr);
  }
}
async function refresh() {
  try { await load(); setTimeout(refresh, 5000); }
  catch (e) { document.getElementById('sum').textContent = 'Не удалось загрузить статистику. ' + (e && e.message ? e.message : ''); }
}
refresh();
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_data_is_valid() -> Result<(), Box<dyn std::error::Error>> {
        for html in [LANDING_HTML, HELP_HTML, ROADMAP_HTML, FLEET_HTML] {
            let mut blocks = html
                .split(r#"<script type="application/ld+json">"#)
                .skip(1)
                .peekable();
            assert!(blocks.peek().is_some());
            for block in blocks {
                let (data, _) = block
                    .split_once("</script>")
                    .ok_or("Не закрыт блок JSON-LD")?;
                let graph: serde_json::Value = serde_json::from_str(data)?;
                assert!(graph["@graph"].is_array());
            }
        }
        Ok(())
    }

    const ROADMAP_MD: &str = include_str!("../../../docs/ROADMAP.md");
    const STANDARDS_MD: &str = include_str!("../../../docs/STANDARDS.md");

    /// Группы плана: якорь на сайте, заголовок в `docs/ROADMAP.md`, подпись статуса.
    const ROADMAP_GROUPS: [(&str, &str, &str); 3] = [
        ("done", "Готово", "Готово"),
        ("check", "Код готов, ждёт проверки", "Ждёт проверки"),
        ("todo", "Ещё не сделано", "Не сделано"),
    ];

    /// Задача плана в виде, общем для сайта и репозитория.
    #[derive(Debug, PartialEq)]
    struct RoadmapTask {
        group: &'static str,
        /// Версии, в которых вышла задача или её код.
        versions: Vec<String>,
        /// Что осталось проверить; пусто, если проверка не нужна.
        check: String,
    }

    type RoadmapTasks = std::collections::BTreeMap<String, RoadmapTask>;

    fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
        Some(text.split_once(start)?.1.split_once(end)?.0)
    }

    fn versions(text: &str) -> Vec<String> {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
            .filter(|word| word.starts_with('v') && word.contains('.'))
            .map(str::to_owned)
            .collect()
    }

    fn add_task(tasks: &mut RoadmapTasks, id: &str, task: RoadmapTask) -> Result<(), String> {
        match tasks.insert(id.to_owned(), task) {
            Some(_) => Err(format!("Задача {id} встречается дважды")),
            None => Ok(()),
        }
    }

    fn site_roadmap(html: &str) -> Result<RoadmapTasks, String> {
        let mut tasks = RoadmapTasks::new();
        for (group, _, label) in ROADMAP_GROUPS {
            let section = between(html, &format!(r#"id="{group}">"#), "</section>")
                .ok_or_else(|| format!("На сайте нет группы {group}"))?;
            for row in section.split("<tr><td>").skip(1) {
                let id = between(row, "<code>", "</code>").ok_or("Строка без номера задачи")?;
                if !row.contains(&format!("</svg>{label}</span>")) {
                    return Err(format!("У задачи {id} на сайте нет статуса «{label}»"));
                }
                let task = RoadmapTask {
                    group,
                    versions: between(row, r#"<span class="ver">"#, "</span>")
                        .map(versions)
                        .unwrap_or_default(),
                    check: between(row, "<b>Осталось проверить:</b>", "</p>")
                        .unwrap_or_default()
                        .trim()
                        .trim_end_matches('.')
                        .to_owned(),
                };
                add_task(&mut tasks, id, task)?;
            }
        }
        // Строка вне трёх групп не должна остаться незамеченной.
        // В таблицах о требованиях 2027 года задач нет, поэтому нет и номеров.
        if html.matches("<tr><td><code>").count() != tasks.len() {
            return Err("На сайте есть задачи вне групп".into());
        }
        Ok(tasks)
    }

    fn repo_roadmap(markdown: &str) -> Result<RoadmapTasks, String> {
        // В Windows git может выдать файл с переносами CRLF.
        let markdown = markdown.replace("\r\n", "\n");
        let mut tasks = RoadmapTasks::new();
        for (group, title, label) in ROADMAP_GROUPS {
            let section = between(&markdown, &format!("\n## {title}\n"), "\n## ")
                .ok_or_else(|| format!("В ROADMAP.md нет раздела «{title}»"))?;
            for row in section.lines().filter(|line| line.starts_with("| **")) {
                let cells: Vec<&str> = row.trim_matches('|').split('|').map(str::trim).collect();
                let id = cells[0].trim_matches('*');
                let status = cells[cells.len() - 1];
                if !status.contains(label) {
                    return Err(format!("У задачи {id} в ROADMAP.md нет статуса «{label}»"));
                }
                let check = if group == "check" { cells[2] } else { "" };
                let task = RoadmapTask {
                    group,
                    versions: versions(status),
                    check: check.to_owned(),
                };
                add_task(&mut tasks, id, task)?;
            }
        }
        if markdown.matches("\n| **").count() != tasks.len() {
            return Err("В ROADMAP.md есть задачи вне групп".into());
        }
        Ok(tasks)
    }

    #[test]
    fn roadmap_page_matches_repository() -> Result<(), String> {
        let site = site_roadmap(ROADMAP_HTML)?;
        let repo = repo_roadmap(ROADMAP_MD)?;
        assert_eq!(site, repo);
        for (group, title, _) in ROADMAP_GROUPS {
            let count = site.values().filter(|task| task.group == group).count();
            assert!(count > 0, "{group}");
            // Числа в итогах и заголовках считаются вручную, поэтому тоже сверяются.
            assert!(
                ROADMAP_HTML.contains(&format!(
                    r##"href="#{group}"><strong>{count}</strong><span>{title}</span>"##
                )),
                "Итог на сайте: {title}"
            );
            assert!(
                ROADMAP_HTML.contains(&format!("<h2>{title} <small>· {count}</small></h2>")),
                "Заголовок на сайте: {title}"
            );
            let link = format!("[{title}](");
            let total = ROADMAP_MD.lines().find(|line| line.contains(&link));
            assert!(
                total.is_some_and(|line| line.ends_with(&format!("| {count} |"))),
                "Итог в ROADMAP.md: {title}"
            );
        }
        for (id, task) in &site {
            assert_eq!(task.versions.is_empty(), task.group == "todo", "{id}");
            assert_eq!(task.check.is_empty(), task.group != "check", "{id}");
        }
        Ok(())
    }

    #[test]
    fn roadmap_check_catches_differences() -> Result<(), String> {
        let repo = repo_roadmap(ROADMAP_MD)?;
        let row = ROADMAP_HTML
            .lines()
            .find(|line| line.contains("<code>OPS-02</code>"))
            .ok_or("Нет строки OPS-02")?;
        // Задача пропала.
        assert_ne!(site_roadmap(&ROADMAP_HTML.replace(row, ""))?, repo);
        // Задача повторилась.
        assert!(site_roadmap(&ROADMAP_HTML.replace(row, &format!("{row}\n{row}"))).is_err());
        // Задача оказалась в другой группе.
        let moved = ROADMAP_HTML
            .replace(r#"id="done""#, r#"id="tmp""#)
            .replace(r#"id="todo""#, r#"id="done""#)
            .replace(r#"id="tmp""#, r#"id="todo""#);
        assert!(site_roadmap(&moved).is_err());
        Ok(())
    }

    #[test]
    fn roadmap_check_accepts_windows_line_endings() -> Result<(), String> {
        let lf = ROADMAP_MD.replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(repo_roadmap(&crlf)?, repo_roadmap(&lf)?);
        Ok(())
    }

    #[test]
    fn roadmap_audit_dates_match_standards() -> Result<(), String> {
        for (site_label, repo_label) in [
            (
                "Последний полный аудит",
                "**Последний полный аудит стандартов:** `",
            ),
            (
                "Последняя внеплановая проверка",
                "**Последняя внеплановая проверка источников:** `",
            ),
        ] {
            let start = format!("<dt>{site_label}</dt><dd>");
            let site = between(ROADMAP_HTML, &start, "</dd>");
            assert!(site.is_some(), "{site_label}");
            assert_eq!(site, between(STANDARDS_MD, repo_label, "`"));
        }
        Ok(())
    }

    /// Номер выпуска одинаков в сборке, плане развития и текстах для поисковых и ИИ-сервисов.
    #[test]
    fn release_version_is_the_same_everywhere() {
        let version = env!("CARGO_PKG_VERSION");
        for (name, text, expected) in [
            (
                "roadmap.html",
                ROADMAP_HTML,
                format!("<h2>OpenKKM v{version}</h2>"),
            ),
            (
                "ROADMAP.md",
                ROADMAP_MD,
                format!("Текущий релиз — **v{version}**"),
            ),
            (
                "llms.txt",
                include_str!("../assets/llms.txt"),
                format!("Выпуск v{version}."),
            ),
            (
                "llms-full.txt",
                include_str!("../assets/llms-full.txt"),
                format!("Выпуск v{version}."),
            ),
        ] {
            assert!(text.contains(&expected), "{name}: нет «{expected}»");
        }
    }

    /// Карточка релиза на сайте повторяет первые пять пунктов описания релиза.
    #[test]
    fn roadmap_release_card_matches_release_notes() -> Result<(), Box<dyn std::error::Error>> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(concat!(
            "../../docs/releases/v",
            env!("CARGO_PKG_VERSION"),
            ".md"
        ));
        let notes: Vec<String> = std::fs::read_to_string(path)?
            .lines()
            .filter_map(|line| line.strip_prefix("- "))
            .take(5)
            .map(|line| line.replace('`', ""))
            .collect();
        let card = between(ROADMAP_HTML, r#"<section class="release">"#, "</section>")
            .ok_or("На сайте нет карточки релиза")?;
        let items: Vec<String> = card
            .split("<li>")
            .skip(1)
            .filter_map(|item| item.split_once("</li>"))
            .map(|(item, _)| item.replace("<code>", "").replace("</code>", ""))
            .collect();
        assert!(!notes.is_empty());
        assert_eq!(items, notes);
        Ok(())
    }

    #[test]
    fn landing_menu_shows_roadmap_third() -> Result<(), String> {
        let menu = between(LANDING_HTML, r#"<div class="nav-links">"#, "</div>")
            .ok_or("Нет меню на главной")?;
        let third = menu.split("<a ").nth(3).ok_or("Мало ссылок")?;
        assert!(third.contains(r#"href="/roadmap""#));
        assert!(!LANDING_HTML.contains(".nav-links{display:none}"));
        Ok(())
    }

    /// Ссылки, скрытые в шапке /roadmap на телефоне, должны оставаться в подвале.
    #[test]
    fn roadmap_footer_keeps_links_hidden_on_phone() -> Result<(), Box<dyn std::error::Error>> {
        let (_, footer) = ROADMAP_HTML.split_once("<footer>").ok_or("Нет подвала")?;
        let hidden: Vec<&str> = ROADMAP_HTML
            .split(r#"<a class="btn opt" href=""#)
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        assert!(hidden.contains(&"/swagger"));
        for href in hidden {
            assert!(footer.contains(&format!(r#"href="{href}""#)), "{href}");
        }
        Ok(())
    }

    /// Цвет полосы статуса совпадает с цветом значка в том же блоке.
    #[test]
    fn roadmap_status_stripe_matches_badge() -> Result<(), Box<dyn std::error::Error>> {
        let (_, rest) = ROADMAP_HTML
            .split_once(r#"<div class="audit-banner "#)
            .ok_or("Нет блока статуса")?;
        let (tone, body) = rest.split_once('"').ok_or("Нет класса блока")?;
        let (_, badge) = body
            .split_once(r#"<span class="badge "#)
            .ok_or("Нет значка статуса")?;
        assert!(badge.starts_with(&format!("{tone}\"")));
        assert!(ROADMAP_HTML.contains(&format!(
            ".audit-banner.{tone} {{ border-left-color: var(--{tone});"
        )));
        Ok(())
    }

    /// Итоговые счётчики стоят после требований 2027 года, прямо перед списком «Готово».
    #[test]
    fn roadmap_totals_stand_right_before_done() -> Result<(), Box<dyn std::error::Error>> {
        let (before, rest) = ROADMAP_HTML
            .split_once(r#"<nav class="totals""#)
            .ok_or("Нет счётчиков")?;
        assert_eq!(before.matches(r#"<table class="req">"#).count(), 2);
        let (_, after) = rest.split_once("</nav>").ok_or("Счётчики не закрыты")?;
        assert!(
            after
                .trim_start()
                .starts_with(r#"<section class="milestone" id="done">"#)
        );
        Ok(())
    }

    const TEST_TOKEN: &str = "test-dashboard-token-0123456789";

    fn test_state(data_file: PathBuf) -> CollectorState {
        CollectorState {
            data_file,
            audit_marker_file: PathBuf::new(),
            history: Mutex::default(),
            disk: Arc::default(),
            storage_errors: AtomicU64::default(),
            alerts: mpsc::channel(1).0,
            dashboard_token: None,
            rate_limiter: security::RateLimiter::new(0),
            trust_proxy: false,
            telegram_bot_token: None,
            telegram_chat_id: None,
            github_repo: String::new(),
            github_token: None,
            latest_release_cache: AsyncMutex::default(),
            http: reqwest::Client::new(),
        }
    }

    async fn serve_state(
        state: CollectorState,
    ) -> std::io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let app = collector_router(Arc::new(state));
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        Ok((addr, server))
    }

    async fn test_server(
        data_file: PathBuf,
    ) -> std::io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
        serve_state(test_state(data_file)).await
    }

    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("openkkm_{name}_{}.jsonl", std::process::id()))
    }

    #[tokio::test]
    async fn dashboard_disabled_without_token_but_ingest_works(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let file = temp_file("no_token");
        let (addr, server) = test_server(file.clone()).await?;
        let client = test_client()?;
        for path in [
            "/dashboard",
            "/dashboard?token=change-me-secret",
            "/?token=change-me-secret",
            "/api/v1/stats",
            "/api/v1/export",
        ] {
            let response = client
                .get(format!("http://{addr}{path}"))
                .bearer_auth("change-me-secret")
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert!(response.text().await?.contains("DASHBOARD_TOKEN"), "{path}");
        }
        let response = client
            .post(format!("http://{addr}/api/v1/events"))
            .json(&sample()?)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let _ = std::fs::remove_file(file);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn openapi_json_serves_contract_v1() -> Result<(), Box<dyn std::error::Error>> {
        let (addr, server) = serve_state(test_state(temp_file("openapi"))).await?;
        let spec: serde_json::Value = test_client()?
            .get(format!("http://{addr}/openapi.json"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(spec["openapi"], "3.1.0");
        assert!(spec["paths"]["/Execute/async"].is_object());
        assert!(!spec.to_string().contains("AlreadyDone из WAL"));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn dashboard_auth_header_cookie_and_query_exchange(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut state = test_state(temp_file("auth"));
        state.dashboard_token = Some(TEST_TOKEN.into());
        let (addr, server) = serve_state(state).await?;
        let client = test_client()?;
        let url = |path: &str| format!("http://{addr}{path}");

        // Без авторизации и с неверным токеном — 401.
        for path in ["/api/v1/stats", "/api/v1/export"] {
            assert_eq!(
                client.get(url(path)).send().await?.status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                client
                    .get(url(path))
                    .bearer_auth("wrong-token-wrong-token-00000")
                    .send()
                    .await?
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            // ?token= не даёт доступа к API (раньше давал).
            let with_query = client
                .get(url(&format!("{path}?token={TEST_TOKEN}")))
                .send()
                .await?;
            assert_eq!(with_query.status(), StatusCode::UNAUTHORIZED, "{path}");
            // Старый заголовок X-Dashboard-Token больше не принимается.
            let legacy = client
                .get(url(path))
                .header("x-dashboard-token", TEST_TOKEN)
                .send()
                .await?;
            assert_eq!(legacy.status(), StatusCode::UNAUTHORIZED, "{path}");
            let ok = client.get(url(path)).bearer_auth(TEST_TOKEN).send().await?;
            assert_eq!(ok.status(), StatusCode::OK, "{path}");
        }

        // Неверный токен при входе — 401 без cookie.
        let wrong = client.get(url("/dashboard?token=wrong")).send().await?;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        assert!(!wrong.headers().contains_key(header::SET_COOKIE));

        // Верный токен — cookie и редирект на адрес без токена.
        for entry in ["/dashboard", "/"] {
            let login = client
                .get(url(&format!("{entry}?token={TEST_TOKEN}")))
                .send()
                .await?;
            assert_eq!(login.status(), StatusCode::SEE_OTHER, "{entry}");
            assert_eq!(login.headers()[header::LOCATION], "/dashboard");
            let cookie = login.headers()[header::SET_COOKIE].to_str()?.to_string();
            for attr in ["HttpOnly", "Secure", "SameSite=Strict"] {
                assert!(cookie.contains(attr), "{attr}");
            }
            assert!(!cookie.contains(TEST_TOKEN));
            let pair = cookie.split(';').next().unwrap_or_default().to_string();
            let stats = client
                .get(url("/api/v1/stats"))
                .header(header::COOKIE, pair)
                .send()
                .await?;
            assert_eq!(stats.status(), StatusCode::OK);
        }

        // Оболочка страницы данных не содержит и открывается без токена в адресе.
        let page = client.get(url("/dashboard")).send().await?;
        assert_eq!(page.status(), StatusCode::OK);
        let js = client
            .get(url("/dashboard.js"))
            .send()
            .await?
            .text()
            .await?;
        assert!(!js.contains("X-Dashboard-Token"));
        assert!(!js.contains("sp.get('token')"));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn ingest_rate_limited_per_ip() -> Result<(), Box<dyn std::error::Error>> {
        let file = temp_file("rate");
        let mut state = test_state(file.clone());
        state.rate_limiter = security::RateLimiter::new(3);
        let (addr, server) = serve_state(state).await?;
        let client = test_client()?;
        let post = || {
            client
                .post(format!("http://{addr}/api/v1/events"))
                .json(&json!({"instance_id":"one","app_version":"1","os":"win","arch":"x64","event_type":"ping"}))
        };
        for _ in 0..3 {
            assert_eq!(post().send().await?.status(), StatusCode::ACCEPTED);
        }
        let limited = post().send().await?;
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(limited.headers().contains_key(header::RETRY_AFTER));
        let _ = std::fs::remove_file(file);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn rate_limit_uses_forwarded_for_only_behind_proxy(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for trust_proxy in [false, true] {
            let file = temp_file(&format!("proxy_{trust_proxy}"));
            let mut state = test_state(file.clone());
            state.rate_limiter = security::RateLimiter::new(1);
            state.trust_proxy = trust_proxy;
            let (addr, server) = serve_state(state).await?;
            let client = test_client()?;
            let mut statuses = Vec::new();
            for ip in ["203.0.113.1", "203.0.113.2"] {
                let response = client
                    .post(format!("http://{addr}/api/v1/events"))
                    .header("x-forwarded-for", ip)
                    .json(&sample()?)
                    .send()
                    .await?;
                statuses.push(response.status());
            }
            let expected = if trust_proxy {
                StatusCode::ACCEPTED
            } else {
                StatusCode::TOO_MANY_REQUESTS
            };
            assert_eq!(statuses, [StatusCode::ACCEPTED, expected]);
            let _ = std::fs::remove_file(file);
            server.abort();
        }
        Ok(())
    }

    #[tokio::test]
    async fn ingest_rejects_oversized_body() -> Result<(), Box<dyn std::error::Error>> {
        let (addr, server) = test_server(temp_file("body")).await?;
        let mut ev = sample()?;
        ev.sanitized_message = Some("я".repeat(MAX_BODY));
        let response = test_client()?
            .post(format!("http://{addr}/api/v1/events"))
            .json(&ev)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn ingest_scrubs_pii_before_storage_and_alert() -> Result<(), Box<dyn std::error::Error>>
    {
        let file = temp_file("pii");
        let (tx, mut rx) = mpsc::channel(4);
        let mut state = test_state(file.clone());
        state.alerts = tx;
        let (addr, server) = serve_state(state).await?;
        let mut ev = sample()?;
        ev.sanitized_message = Some(
            "Ошибка ККТ: кассир Иванов Иван, тел +7 912 000-11-22, ИНН 7707083893, \
             КМ 0104600439931256215abc\u{1d}93xyz, почта ivan@example.ru"
                .into(),
        );
        ev.command = Some("RegisterCheck 4276123456789012".into());
        let response = test_client()?
            .post(format!("http://{addr}/api/v1/events"))
            .json(&ev)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let stored = std::fs::read_to_string(&file)?;
        let alert = rx.recv().await.unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        server.abort();
        for text in [&stored, &alert] {
            for leaked in [
                "Иванов",
                "912",
                "7707083893",
                "0104600439931256215",
                "ivan@example.ru",
                "4276123456789012",
            ] {
                assert!(!text.contains(leaked), "{leaked} в {text}");
            }
            assert!(
                text.contains("Ошибка ККТ: кассир <ФИО>, тел <телефон>"),
                "{text}"
            );
            assert!(text.contains("RegisterCheck <ИНН>") || text.contains("RegisterCheck <число>"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn ingest_diag_snapshot_strips_unknown_and_reaches_alert_and_export(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let file = temp_file("diag");
        let _ = std::fs::remove_file(&file);
        let (tx, mut rx) = mpsc::channel(4);
        let mut state = test_state(file.clone());
        state.alerts = tx;
        state.dashboard_token = Some(TEST_TOKEN.into());
        let (addr, server) = serve_state(state).await?;
        let client = test_client()?;
        let body = json!({
            "instance_id": "one", "app_version": "0.8.1", "os": "windows", "arch": "x86_64",
            "event_type": "diag_snapshot", "device_kind": "InpasSmartSale",
            "command": "Settlement",
            "sanitized_message": "нет связи https://gateway.example/dc?token=SecretKey",
            "diag": {
                "schema": 1, "trigger": "repeated_failures", "transport": "dc_dll",
                "driver_stage": "exchange", "exchange_code": 13,
                "dc_dll": {"found": true, "file_version": [1, 4, 2, 10], "pe": "x86",
                           "path": "C:\\Users\\Иван\\DualConnector.dll",
                           "bridge": {"powershell": "x86"}},
                "dc_service": {"state": "running", "http_answers": true},
                "com_port": {"port": "COM6", "lock": "locked", "locker": "unknown"},
                "hostname": "KASSA-IVANOV", "ip": "10.1.2.3"
            }
        });
        let resp = client
            .post(format!("http://{addr}/api/v1/events"))
            .json(&body)
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        // Старый клиент без поля diag и чужое поле diag у обычной ошибки.
        let mut old = sample()?;
        old.diag = Some(json!({"transport": "serial"}));
        old.sanitized_message = Some(
            "Ошибка транспорта (https://gateway.example/dc?token=SecretKey): нет связи".into(),
        );
        let resp = client
            .post(format!("http://{addr}/api/v1/events"))
            .json(&old)
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let alert = rx.recv().await.unwrap_or_default();
        let export = client
            .get(format!("http://{addr}/api/v1/export"))
            .bearer_auth(TEST_TOKEN)
            .send()
            .await?
            .text()
            .await?;
        let _ = std::fs::remove_file(&file);
        server.abort();
        assert!(
            alert.contains(
                "Диагностика: DC-DLL v1.4.2.10, x86, PowerShell x86, этап exchange код 13, \
                 служба: запущена, HTTP отвечает, COM6 занят: другой процесс"
            ),
            "{alert}"
        );
        assert!(export.contains("<URL>"), "{export}");
        for leak in [
            "Иван",
            "KASSA",
            "10.1.2.3",
            "hostname",
            "path",
            "SecretKey",
            "gateway",
            "token=",
        ] {
            assert!(!export.contains(leak), "{leak} в {export}");
            assert!(!alert.contains(leak), "{leak} в {alert}");
        }
        let lines: Vec<serde_json::Value> = export
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["diag"]["dc_dll"]["pe"], json!("x86"));
        assert!(
            lines[1].get("diag").is_none(),
            "diag только у diag_snapshot"
        );
        // У снимка свободного текста нет, у обычной ошибки адрес заменён целиком.
        assert!(lines[0]["sanitized_message"].is_null());
        assert_eq!(
            lines[1]["sanitized_message"],
            json!("Ошибка транспорта (<URL> нет связи")
        );
        Ok(())
    }

    #[test]
    fn dashboard_renders_diag_as_text_only() {
        assert!(!DASHBOARD_JS.contains("innerHTML"));
        assert!(DASHBOARD_JS.contains("pre.textContent = e.raw_detail"));
        assert!(!DASHBOARD_JS.contains("insertAdjacentHTML"));
        assert!(DASHBOARD_JS.contains("pre.textContent = JSON.stringify(diag, diagVersion, 2)"));
        assert!(DASHBOARD_JS.contains("value.join('.')"));
        assert!(DASHBOARD_JS.contains("createElement('details')"));
    }

    fn test_client() -> reqwest::Result<reqwest::Client> {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
    }

    #[tokio::test]
    async fn public_routes() -> Result<(), Box<dyn std::error::Error>> {
        let (addr, server) = test_server(PathBuf::new()).await?;
        let client = test_client()?;
        for (path, mime, marker) in [
            (
                "/robots.txt",
                "text/plain",
                "Sitemap: https://openkkm.ru/sitemap.xml",
            ),
            (
                "/sitemap.xml",
                "application/xml",
                "<loc>https://openkkm.ru/help</loc>",
            ),
            ("/llms.txt", "text/markdown", "# OpenKKM"),
            ("/llms-full.txt", "text/markdown", "POST /Execute"),
            ("/help", "text/html", "Справка OpenKKM"),
            (
                "/",
                "text/html",
                r#"rel="canonical" href="https://openkkm.ru/""#,
            ),
            (
                "/fleet",
                "text/html",
                r#"rel="canonical" href="https://openkkm.ru/fleet""#,
            ),
            (
                "/roadmap",
                "text/html",
                r#"rel="canonical" href="https://openkkm.ru/roadmap""#,
            ),
            (
                "/swagger",
                "text/html",
                r#"rel="canonical" href="https://openkkm.ru/swagger""#,
            ),
        ] {
            let response = client.get(format!("http://{addr}{path}")).send().await?;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                format!("{mime}; charset=utf-8")
            );
            let body = response.text().await?;
            assert!(body.contains(marker), "{path}");
            assert!(body.contains("https://openkkm.ru"), "{path}");
            if path == "/robots.txt" {
                for agent in [
                    "*",
                    "OAI-SearchBot",
                    "GPTBot",
                    "ChatGPT-User",
                    "ClaudeBot",
                    "PerplexityBot",
                    "Google-Extended",
                    "Yandex",
                ] {
                    assert!(body.split("\n\n").any(|group| group
                        .lines()
                        .any(|line| line == format!("User-agent: {agent}"))
                        && group.contains("Allow: /\nDisallow: /dashboard\nDisallow: /api/")));
                }
                assert!(body.contains("Host: https://openkkm.ru"));
            }
            if path == "/roadmap" {
                assert!(body.contains("Требования к кассам в 2027 году"));
                assert!(body.contains("Готовность касс к 1 марта 2027 года"));
            }
            if path == "/sitemap.xml" {
                assert!(!body.contains("/dashboard"));
                assert!(body.contains("<loc>https://openkkm.ru/fleet</loc>"));
                assert_eq!(body.matches("<url>").count(), 6);
            }
        }
        for (path, expected) in [
            ("/shots/fleet-dashboard.png", SHOT_FLEET_DASHBOARD),
            ("/shots/fleet-manage.png", SHOT_FLEET_MANAGE),
        ] {
            assert!(FLEET_HTML.contains(path));
            let response = client.get(format!("http://{addr}{path}")).send().await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "public, max-age=86400"
            );
            let bytes = response.bytes().await?;
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert!(bytes.as_ref() == expected, "{path}");
        }
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn domain_redirects_and_legacy_telemetry() -> Result<(), Box<dyn std::error::Error>> {
        let file =
            std::env::temp_dir().join(format!("openkkm_domain_{}.jsonl", std::process::id()));
        let (addr, server) = test_server(file.clone()).await?;
        let client = test_client()?;
        let legacy = "openkkm.mtkv.ru";
        let get = |path: &str, host: &str| {
            client
                .get(format!("http://{addr}{path}"))
                .header(header::HOST, host)
        };
        for (request, location) in [
            (get("/", legacy), "https://openkkm.ru/"),
            (
                get("/help?q=atol", "www.openkkm.ru"),
                "https://openkkm.ru/help?q=atol",
            ),
            (get("/", "openkkm.com"), "https://openkkm.ru/"),
            (get("/help", "www.openkkm.com"), "https://openkkm.ru/help"),
            (
                client
                    .head(format!("http://{addr}/roadmap"))
                    .header("x-forwarded-host", "WWW.OpenKKM.ru:443, localhost"),
                "https://openkkm.ru/roadmap",
            ),
        ] {
            let response = request.send().await?;
            assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
            assert_eq!(response.headers()[header::LOCATION], location);
        }
        for host in ["openkkm.ru", "localhost", "127.0.0.1"] {
            assert_eq!(get("/", host).send().await?.status(), StatusCode::OK);
        }
        for (path, status) in [
            ("/healthz", StatusCode::OK),
            ("/api/v1/stats", StatusCode::SERVICE_UNAVAILABLE),
            ("/api/v1/standards-audit", StatusCode::OK),
            ("/dashboard", StatusCode::SERVICE_UNAVAILABLE),
            ("/dashboard.js", StatusCode::OK),
            ("//evil.com", StatusCode::NOT_FOUND),
        ] {
            let response = get(path, legacy).send().await?;
            assert_eq!(response.status(), status, "{path}");
            assert!(!response.headers().contains_key(header::LOCATION));
        }
        let mut event = sample()?;
        event.app_version = "0.6.11".into();
        let response = client
            .post(format!("http://{addr}/api/v1/events"))
            .header(header::HOST, legacy)
            .json(&event)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let history = load_existing_events(&file);
        std::fs::remove_file(file)?;
        assert_eq!(history.total, 1);
        server.abort();
        Ok(())
    }

    #[test]
    fn token_required_even_when_unconfigured() {
        let mut st = test_state(PathBuf::new());
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static("Bearer secret"),
        );
        let disabled = authorize(&st, &h).err().map(|r| r.status());
        assert_eq!(disabled, Some(StatusCode::SERVICE_UNAVAILABLE));
        st.dashboard_token = Some(TEST_TOKEN.into());
        let denied = authorize(&st, &h).err().map(|r| r.status());
        assert_eq!(denied, Some(StatusCode::UNAUTHORIZED));
        h.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static("Bearer test-dashboard-token-0123456789"),
        );
        assert!(authorize(&st, &h).is_ok());
    }

    #[test]
    fn verbose_fields_require_consent() -> serde_json::Result<()> {
        for verbose in [false, true] {
            let mut ev = sample()?;
            ev.verbose = verbose;
            ev.diagnostic_label = Some("Тверь\r".into());
            ev.raw_detail = Some("Слип\r\n\t4276 1111 2222 3333".into());
            assert!(ev.sanitize());
            assert_eq!(ev.diagnostic_label.as_deref(), verbose.then_some("Тверь"));
            assert_eq!(
                ev.raw_detail.as_deref(),
                verbose.then_some("Слип\n\t****3333")
            );
            assert!(!alert_text(&ev).unwrap_or_default().contains("Слип"));
            if !verbose {
                let json = serde_json::to_value(ev)?;
                for key in ["verbose", "diagnostic_label", "raw_detail"] {
                    assert!(json.get(key).is_none());
                }
            }
        }
        Ok(())
    }

    fn sample() -> serde_json::Result<IncomingEvent> {
        serde_json::from_value(
            json!({"instance_id":"one","app_version":"1","os":"win","arch":"x64","event_type":"error"}),
        )
    }

    #[test]
    fn limits_fields() -> serde_json::Result<()> {
        let mut ev = sample()?;
        ev.command = Some("я".repeat(200));
        ev.sanitized_message = Some(format!("Ошибка\n{}", "я".repeat(400)));
        ev.os = "x".repeat(100);
        assert!(ev.sanitize());
        assert_eq!(ev.os.len(), 32);
        assert_eq!(ev.command, Some("я".repeat(96)));
        let msg = ev.sanitized_message.unwrap_or_default();
        assert_eq!(msg.chars().count(), 300);
        assert!(!msg.contains('\n'));
        ev.instance_id = " ".into();
        ev.sanitized_message = None;
        assert!(!ev.sanitize());
        Ok(())
    }

    #[test]
    fn active_index_outlives_recent_queue() -> serde_json::Result<()> {
        let mut h = History::default();
        for i in 0..=MAX_RECENT_EVENTS {
            let mut ev = sample()?;
            ev.instance_id = i.to_string();
            h.record(ev);
        }
        let mut stale = sample()?;
        stale.timestamp -= ChronoDuration::hours(25);
        h.record(stale);
        h.active
            .insert("expired".into(), Utc::now() - ChronoDuration::hours(25));
        assert_eq!(h.active_count(), MAX_RECENT_EVENTS + 1);
        Ok(())
    }

    #[test]
    fn rotates_and_limits_archives() -> std::io::Result<()> {
        let path =
            std::env::temp_dir().join(format!("openkkm_rotation_{}.jsonl", std::process::id()));
        let ev = sample()?;
        for _ in 0..=ARCHIVES {
            File::create(&path)?.set_len(MAX_FILE)?;
            append_event(&path, &ev)?;
        }
        assert!(path.metadata()?.len() < MAX_FILE);
        assert!(segment(&path, ARCHIVES).exists());
        assert!(!segment(&path, ARCHIVES + 1).exists());
        for n in 0..=ARCHIVES {
            std::fs::remove_file(segment(&path, n))?;
        }
        Ok(())
    }

    #[test]
    fn restores_events_from_jsonl_on_restart() {
        let tmp =
            std::env::temp_dir().join(format!("openkkm_col_test_{}.jsonl", std::process::id()));
        let ev = IncomingEvent {
            instance_id: "inst-1".to_string(),
            app_version: "0.1.1".to_string(),
            os: "windows".to_string(),
            arch: "x86_64".to_string(),
            event_type: "error".to_string(),
            device_kind: Some("Atol5".to_string()),
            command: Some("OpenShift".to_string()),
            error_category: Some("transport".to_string()),
            error_code: None,
            sanitized_message: Some("test error".to_string()),
            verbose: false,
            diagnostic_label: None,
            raw_detail: None,
            latency_ms: Some(120),
            diag: None,
            timestamp: Utc::now(),
        };
        let line = serde_json::to_string(&ev).unwrap_or_default();
        let _ = std::fs::write(&tmp, format!("{line}\n{line}\n"));

        let History { recent, total, .. } = load_existing_events(&tmp);
        assert_eq!(total, 2);
        assert_eq!(recent.len(), 2);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn summarizes_github_release_payload() {
        let raw = json!({
            "tag_name": "v0.2.0",
            "name": "OpenKKM v0.2.0",
            "published_at": "2026-12-23T13:34:00Z",
            "html_url": "https://github.com/matacoder/openkkm/releases/tag/v0.2.0",
            "body": "## Что нового\n- Мастер настройки",
            "assets": [{
                "name": "openkkm-server-windows-x86_64.exe",
                "size": 10485760,
                "browser_download_url": "https://example.com/openkkm-server-windows-x86_64.exe"
            }]
        });
        let s = summarize_release(&raw);
        assert!(s.is_some());
        let s = s.unwrap_or_default();
        assert_eq!(s["tag_name"], "v0.2.0");
        assert_eq!(s["assets"][0]["name"], "openkkm-server-windows-x86_64.exe");
    }
}
