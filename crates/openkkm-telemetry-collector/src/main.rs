//! Легковесный сервер приёма анонимной телеметрии и ошибок OpenKKM (для деплоя в Dokploy на openkkm.ru).

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{from_fn, Next};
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
const MAX_BODY: usize = 16 * 1024;

const MAX_RECENT_EVENTS: usize = 500;
const RELEASE_CACHE_TTL: Duration = Duration::from_secs(300);
const LANDING_HTML: &str = include_str!("../assets/landing.html");
const SWAGGER_HTML: &str = include_str!("../assets/swagger.html");
const ROADMAP_HTML: &str = include_str!("../assets/roadmap.html");
const HELP_HTML: &str = include_str!("../assets/help.html");
const ICON_512: &[u8] = include_bytes!("../assets/icon-512.png");
const ICON_192: &[u8] = include_bytes!("../assets/icon-192.png");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../assets/apple-touch-icon.png");
const DENIS_PHOTO: &[u8] = include_bytes!("../assets/denis.jpg");
const MTKV_ICON: &[u8] = include_bytes!("../assets/mtkv-192.png");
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
    dashboard_token: Option<String>,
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
        clean(&mut self.instance_id, 128);
        clean(&mut self.app_version, 64);
        clean(&mut self.os, 32);
        clean(&mut self.arch, 32);
        clean(&mut self.event_type, 48);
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
) {
    let url = format!("https://api.telegram.org/bot{bot}/sendMessage");
    let mut sent = HashMap::<String, Instant>::new();
    while let Some(text) = rx.recv().await {
        sent.retain(|_, t| t.elapsed() < Duration::from_secs(60));
        if sent.contains_key(&text) {
            continue;
        }
        let _ = http
            .post(&url)
            .json(&json!({"chat_id":chat,"text":text}))
            .send()
            .await;
        sent.insert(text, Instant::now());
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
    let state = Arc::new(CollectorState {
        data_file,
        audit_marker_file,
        history: Mutex::new(history),
        disk: Arc::new(AsyncMutex::new(())),
        storage_errors: AtomicU64::new(0),
        alerts,
        dashboard_token: std::env::var("DASHBOARD_TOKEN")
            .ok()
            .filter(|s| !s.is_empty()),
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
        ));
    } else {
        drop(rx);
    }
    spawn_monthly_standards_audit(state.clone());

    let app = collector_router(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("OpenKKM Telemetry Collector listening on http://{addr}");
    if let Ok(listener) = tokio::net::TcpListener::bind(addr).await {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await;
    }
}

fn collector_router(state: Arc<CollectorState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route(
            "/api/v1/events",
            post(ingest_event).layer(axum::extract::DefaultBodyLimit::max(MAX_BODY)),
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

fn check_token(expected: Option<&str>, q: &DashQuery, headers: &HeaderMap) -> bool {
    let Some(token) = expected.filter(|v| !v.trim().is_empty()) else {
        return false;
    };
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, v)| v);
    bearer
        .or_else(|| {
            headers
                .get("x-dashboard-token")
                .and_then(|v| v.to_str().ok())
        })
        .or(q.token.as_deref())
        == Some(token)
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
        if matches!(ev.event_type.as_str(), "error" | "init_error") && !state.alerts.is_closed() {
            let text = format!(
                "⚠️ OpenKKM ошибка (v{} / {})\nТип: {}\nУстройство: {}\nКоманда: {}\nДетали: {}",
                ev.app_version,
                ev.os,
                ev.event_type,
                ev.device_kind.as_deref().unwrap_or("—"),
                ev.command.as_deref().unwrap_or("—"),
                ev.sanitized_message.as_deref().unwrap_or("—"),
            );
            let _ = state.alerts.try_send(text);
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

async fn get_stats(
    State(st): State<Arc<CollectorState>>,
    Query(q): Query<DashQuery>,
    headers: HeaderMap,
) -> Response {
    if !check_token(st.dashboard_token.as_deref(), &q, &headers) {
        return StatusCode::FORBIDDEN.into_response();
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

async fn export_jsonl(
    State(st): State<Arc<CollectorState>>,
    Query(q): Query<DashQuery>,
    headers: HeaderMap,
) -> Response {
    if !check_token(st.dashboard_token.as_deref(), &q, &headers) {
        return StatusCode::FORBIDDEN.into_response();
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

async fn openapi_json() -> impl IntoResponse {
    Json(json!({
        "openapi": "3.1.0",
        "info": {
            "title": "OpenKKM API — Кассовый и эквайринговый сервер на Rust",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Полный справочник API OpenKKM: фискальные чеки ФФД 1.2 (АТОЛ Платформа 5.0), маркировка Честный ЗНАК (Разрешительный режим + ТС ПИоТ), банковский эквайринг INPAS SmartSale (PAX S300 / PAX Q25 / Verifone), Plug & Play автопоиск, проверка драйверов и автообновление.",
            "contact": {
                "name": "Денис Матаков (МТКВ)",
                "url": "https://mtkv.ru",
                "email": "d@mtkv.ru"
            }
        },
        "servers": [
            { "url": "http://127.0.0.1:5893", "description": "Локальный сервер OpenKKM на кассе" }
        ],
        "paths": {
            "/Execute": {
                "post": {
                    "summary": "Выполнение команд ККТ и эквайринга (List, XReport, OpenShift, RegisterCheck, CloseShift, PayByPaymentCard, ReturnPaymentByPaymentCard, Settlement, GetGoodCodeData, GetDataKKT)",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["Command"],
                                    "properties": {
                                        "Command": { "type": "string" },
                                        "NumDevice": { "type": "integer" },
                                        "IdCommand": { "type": "string" }
                                    }
                                }
                            }
                        }
                    },
                    "responses": { "200": { "description": "Результат выполнения команды (Status: 0 = Ок, 5 = AlreadyDone из WAL, 2 = Ошибка)" } }
                }
            },
            "/health": { "get": { "summary": "Статус сервера и подключённых устройств", "responses": { "200": { "description": "OK" } } } },
            "/api/drivers": { "get": { "summary": "Проверка драйверов АТОЛ ДТО 10 (fptr10) и INPAS SmartSale", "responses": { "200": { "description": "Диагностический отчёт" } } } },
            "/api/devices": { "get": { "summary": "Список настроенных устройств", "responses": { "200": { "description": "Устройства" } } } },
            "/api/discover": { "post": { "summary": "Plug & Play поиск касс и терминалов (USB + LAN)", "responses": { "200": { "description": "Найденное оборудование" } } } },
            "/api/browsers": { "get": { "summary": "Статус браузеров Chrome / Яндекс / Edge и расширения", "responses": { "200": { "description": "Статус браузеров" } } } },
            "/api/browsers/install": { "post": { "summary": "Установка расширения Manifest V3 и Native Host в HKCU без прав админа", "responses": { "200": { "description": "OK" } } } },
            "/api/autostart": { "get": { "summary": "Статус автозапуска без прав администратора", "responses": { "200": { "description": "OK" } } } },
            "/api/telemetry": { "get": { "summary": "Статус анонимной отправки ошибок (Opt-Out)", "responses": { "200": { "description": "OK" } } } },
            "/api/update/status": { "get": { "summary": "Статус автообновления (GitHub Releases + SHA-256)", "responses": { "200": { "description": "OK" } } } }
        }
    }))
}

/// Public landing page; `/?token=<DASHBOARD_TOKEN>` keeps opening the dashboard.
async fn home(
    state: State<Arc<CollectorState>>,
    query: Query<DashQuery>,
    headers: HeaderMap,
) -> Response {
    if query.token.is_none() {
        return Html(LANDING_HTML).into_response();
    }
    dashboard_page(state, query, headers).await
}

async fn dashboard_page(
    State(st): State<Arc<CollectorState>>,
    Query(q): Query<DashQuery>,
    headers: HeaderMap,
) -> Response {
    if !check_token(st.dashboard_token.as_deref(), &q, &headers) {
        return (StatusCode::FORBIDDEN, "Доступ запрещён").into_response();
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
.err{color:var(--err);font-weight:600}.ok{color:var(--ok);font-weight:600}</style></head>
<body><h1>OpenKKM — Анонимная наблюдаемость (openkkm.ru)</h1>
<div class="bar"><span id="sum">Загрузка...</span><a class="btn" id="exp" href="#">Скачать JSONL</a></div>
<table><thead><tr><th>Время (UTC)</th><th>Тип</th><th>Версия</th><th>Устройство</th><th>Команда</th><th>Сообщение (без ПДн)</th></tr></thead><tbody id="tb"></tbody></table>
<script src="/dashboard.js"></script></body></html>"##)).into_response()
}

const DASHBOARD_JS: &str = r##"
const sp = new URLSearchParams(location.search);
if (sp.get('theme') === 'light') document.documentElement.setAttribute('data-theme', 'light');
const tok = sp.get('token');
if (tok) {
  sp.delete('token');
  history.replaceState(null, '', location.pathname + (sp.size ? '?' + sp : ''));
}
let token = tok;
async function request(path) {
  const send = () => fetch(path, {headers: token ? {'X-Dashboard-Token': token} : {}, cache:'no-store'});
  let response = await send();
  if (response.status === 403 && !token) {
    token = prompt('Введите токен панели мониторинга');
    if (token) response = await send();
  }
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
async function load(){
  const d = await (await request('/api/v1/stats')).json();
  document.getElementById('sum').textContent = `Всего событий: ${d.total} • Активных касс (24ч): ${d.active_instances_24h} • Версии: ${JSON.stringify(d.by_version)} • По типам: ${JSON.stringify(d.by_type)}`;
  const tb = document.getElementById('tb'); tb.replaceChildren();
  for(const e of d.recent){
    const tr = document.createElement('tr');
    const cls = (e.event_type === 'error' || e.event_type === 'init_error') ? 'err' : 'ok';
    [e.timestamp, e.event_type, 'v' + e.app_version + ' (' + e.os + ')', e.device_kind, e.command, e.sanitized_message].forEach((value,i) => {
      const td = document.createElement('td');
      td.textContent = value || '—';
      if (i === 1) td.className = cls;
      tr.appendChild(td);
    });
    tb.appendChild(tr);
  }
}
async function refresh() {
  try { await load(); setTimeout(refresh, 5000); }
  catch { document.getElementById('sum').textContent = 'Не удалось загрузить статистику'; }
}
refresh();
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_data_is_valid() -> Result<(), Box<dyn std::error::Error>> {
        for html in [LANDING_HTML, HELP_HTML, ROADMAP_HTML] {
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

    async fn test_server(
        data_file: PathBuf,
    ) -> std::io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let app = collector_router(Arc::new(CollectorState {
            data_file,
            audit_marker_file: PathBuf::new(),
            history: Mutex::default(),
            disk: Arc::default(),
            storage_errors: AtomicU64::default(),
            alerts: mpsc::channel(1).0,
            dashboard_token: None,
            telegram_bot_token: None,
            telegram_chat_id: None,
            github_repo: String::new(),
            github_token: None,
            latest_release_cache: AsyncMutex::default(),
            http: reqwest::Client::new(),
        }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok((addr, server))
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
            if path == "/sitemap.xml" {
                assert!(!body.contains("/dashboard"));
                assert_eq!(body.matches("<url>").count(), 5);
            }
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
            ("/api/v1/stats", StatusCode::FORBIDDEN),
            ("/api/v1/standards-audit", StatusCode::OK),
            ("/dashboard", StatusCode::FORBIDDEN),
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
        let q = DashQuery {
            token: Some("secret".into()),
        };
        let mut h = HeaderMap::new();
        for token in [None, Some(""), Some("  ")] {
            assert!(!check_token(token, &q, &h));
        }
        assert!(check_token(Some("secret"), &q, &h));
        let q = DashQuery { token: None };
        assert!(!check_token(Some("secret"), &q, &h));
        h.insert(
            "x-dashboard-token",
            header::HeaderValue::from_static("secret"),
        );
        assert!(check_token(Some("secret"), &q, &h));
        h.clear();
        h.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static("Bearer secret"),
        );
        assert!(check_token(Some("secret"), &q, &h));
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
            latency_ms: Some(120),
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
