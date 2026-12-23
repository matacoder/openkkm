//! Легковесный сервер приёма анонимной телеметрии и ошибок OpenKKM (для деплоя в Dokploy на openkkm.mtkv.ru).

use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Datelike, DateTime, Duration as ChronoDuration, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

const MAX_RECENT_EVENTS: usize = 500;
const RELEASE_CACHE_TTL: Duration = Duration::from_secs(300);
const LANDING_HTML: &str = include_str!("../assets/landing.html");
const SWAGGER_HTML: &str = include_str!("../assets/swagger.html");
const ROADMAP_HTML: &str = include_str!("../assets/roadmap.html");
const ICON_512: &[u8] = include_bytes!("../assets/icon-512.png");
const ICON_192: &[u8] = include_bytes!("../assets/icon-192.png");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../assets/apple-touch-icon.png");
const DENIS_PHOTO: &[u8] = include_bytes!("../assets/denis.jpg");
const MTKV_ICON: &[u8] = include_bytes!("../assets/mtkv-192.png");
const SHOT_WIZARD: &[u8] = include_bytes!("../assets/shots/wizard.png");
const SHOT_SETTINGS: &[u8] = include_bytes!("../assets/shots/settings.png");
const SHOT_SWAGGER: &[u8] = include_bytes!("../assets/shots/swagger.png");

const OFFICIAL_STANDARD_URLS: &[(&str, &str)] = &[
    ("ФНС России · 54-ФЗ и ККТ", "https://www.nalog.gov.ru/rn77/taxation/reference_work/newkkt/"),
    ("ФНС России · Реестр ККТ и ФН", "https://kkt-online.nalog.gov.ru/"),
    ("ЦРПТ · Честный ЗНАК", "https://xn--80ajghhoc2aj1c8b.xn--p1ai/"),
    ("ЦРПТ · Сообщество markirovka.ru", "https://markirovka.ru/"),
    ("АТОЛ · Портал интеграции", "https://integration.atol.ru/"),
    ("АТОЛ · Центр загрузок ДТО 10", "https://fs.atol.ru/"),
    ("Штрих-М · GitHub fr_drv_ng", "https://github.com/shtrih-m/fr_drv_ng"),
    ("INPAS · SmartSale / DualConnector", "https://www.inpas.ru/"),
    ("НСПК · СБП", "https://sbp.nspk.ru/"),
    ("GS1 · Стандарт DataMatrix", "https://www.gs1.org/standards/barcodes/datamatrix"),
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
    recent: Mutex<VecDeque<IncomingEvent>>,
    total_events: Mutex<u64>,
    dashboard_token: Option<String>,
    telegram_bot_token: Option<String>,
    telegram_chat_id: Option<String>,
    github_repo: String,
    github_token: Option<String>,
    latest_release_cache: RwLock<Option<(Instant, serde_json::Value)>>,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct DashQuery {
    token: Option<String>,
}

fn load_existing_events(path: &Path) -> (VecDeque<IncomingEvent>, u64) {
    let mut recent = VecDeque::with_capacity(MAX_RECENT_EVENTS);
    let mut total = 0u64;
    let Ok(file) = File::open(path) else {
        return (recent, 0);
    };
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<IncomingEvent>(&line) {
            total += 1;
            if recent.len() >= MAX_RECENT_EVENTS {
                recent.pop_back();
            }
            recent.push_front(ev);
        }
    }
    (recent, total)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8080);
    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "data".to_string());
    let _ = std::fs::create_dir_all(&data_dir);
    let data_file = PathBuf::from(&data_dir).join("telemetry_events.jsonl");
    let audit_marker_file = PathBuf::from(&data_dir).join("last_standards_audit.txt");

    let (initial_recent, initial_total) = load_existing_events(&data_file);
    tracing::info!(
        loaded_recent = initial_recent.len(),
        total_events = initial_total,
        file = %data_file.display(),
        "Restored telemetry history from disk"
    );

    let state = Arc::new(CollectorState {
        data_file,
        audit_marker_file,
        recent: Mutex::new(initial_recent),
        total_events: Mutex::new(initial_total),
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
        github_token: std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|s| !s.is_empty()),
        latest_release_cache: RwLock::new(None),
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .user_agent(format!("OpenKKM-Site/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new()),
    });

    spawn_monthly_standards_audit(state.clone());

    let app = Router::new()
        .route("/health", get(health))
        .route("/api/v1/events", post(ingest_event))
        .route("/api/v1/stats", get(get_stats))
        .route("/api/v1/export", get(export_jsonl))
        .route("/api/v1/latest-release", get(latest_release))
        .route("/api/v1/standards-audit", get(standards_audit_info))
        .route("/swagger", get(swagger_page))
        .route("/roadmap", get(roadmap_page))
        .route("/openapi.json", get(openapi_json))
        .route("/", get(home))
        .route("/icon-512.png", get(|| png(ICON_512)))
        .route("/icon-192.png", get(|| png(ICON_192)))
        .route("/apple-touch-icon.png", get(|| png(APPLE_TOUCH_ICON)))
        .route("/favicon.ico", get(|| png(ICON_192)))
        .route("/mtkv-192.png", get(|| png(MTKV_ICON)))
        .route("/denis.jpg", get(|| image(DENIS_PHOTO, "image/jpeg")))
        .route("/shots/wizard.png", get(|| png(SHOT_WIZARD)))
        .route("/shots/settings.png", get(|| png(SHOT_SETTINGS)))
        .route("/shots/swagger.png", get(|| png(SHOT_SWAGGER)))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("OpenKKM Telemetry Collector listening on http://{addr}");
    if let Ok(listener) = tokio::net::TcpListener::bind(addr).await {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await;
    }
}

/// Resolves on SIGTERM (Swarm stopping the old task) or Ctrl+C, so in-flight requests finish.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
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

fn check_token(st: &CollectorState, q: &DashQuery) -> bool {
    match st.dashboard_token {
        Some(ref expected) => q.token.as_deref() == Some(expected.as_str()),
        None => true,
    }
}

async fn health(State(st): State<Arc<CollectorState>>) -> impl IntoResponse {
    let total = st.total_events.lock().map(|g| *g).unwrap_or(0);
    Json(json!({
        "status": "ok",
        "service": "openkkm-telemetry-collector",
        "version": env!("CARGO_PKG_VERSION"),
        "events_received": total
    }))
}

async fn ingest_event(
    State(st): State<Arc<CollectorState>>,
    Json(ev): Json<IncomingEvent>,
) -> impl IntoResponse {
    if let Ok(mut total) = st.total_events.lock() {
        *total += 1;
    }
    if let Ok(mut q) = st.recent.lock() {
        if q.len() >= MAX_RECENT_EVENTS {
            q.pop_back();
        }
        q.push_front(ev.clone());
    }
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&st.data_file)
    {
        if let Ok(line) = serde_json::to_string(&ev) {
            let _ = writeln!(file, "{line}");
        }
    }

    // Optional instant Telegram notification on error events
    if ev.event_type == "error" || ev.event_type == "init_error" {
        if let (Some(bot), Some(chat)) = (&st.telegram_bot_token, &st.telegram_chat_id) {
            let url = format!("https://api.telegram.org/bot{bot}/sendMessage");
            let text = format!(
                "⚠️ OpenKKM ошибка (v{} / {})\nТип: {}\nУстройство: {}\nКоманда: {}\nДетали: {}",
                ev.app_version,
                ev.os,
                ev.event_type,
                ev.device_kind.as_deref().unwrap_or("—"),
                ev.command.as_deref().unwrap_or("—"),
                ev.sanitized_message.as_deref().unwrap_or("—"),
            );
            let http = st.http.clone();
            let chat_id = chat.clone();
            tokio::spawn(async move {
                let _ = http
                    .post(url)
                    .json(&json!({ "chat_id": chat_id, "text": text }))
                    .send()
                    .await;
            });
        }
    }

    (StatusCode::ACCEPTED, Json(json!({ "ok": true })))
}

async fn get_stats(
    State(st): State<Arc<CollectorState>>,
    Query(q): Query<DashQuery>,
) -> Response {
    if !check_token(&st, &q) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let list: Vec<IncomingEvent> = st
        .recent
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default();
    let cutoff = Utc::now() - ChronoDuration::hours(24);
    let mut active_24h: HashSet<String> = HashSet::new();
    let mut by_type: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_device: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_version: BTreeMap<String, usize> = BTreeMap::new();
    for ev in &list {
        *by_type.entry(ev.event_type.clone()).or_default() += 1;
        *by_version.entry(ev.app_version.clone()).or_default() += 1;
        if let Some(ref dk) = ev.device_kind {
            *by_device.entry(dk.clone()).or_default() += 1;
        }
        if ev.timestamp >= cutoff {
            active_24h.insert(ev.instance_id.clone());
        }
    }
    Json(json!({
        "total": st.total_events.lock().map(|g| *g).unwrap_or(0),
        "active_instances_24h": active_24h.len(),
        "by_type": by_type,
        "by_device": by_device,
        "by_version": by_version,
        "recent": list,
    }))
    .into_response()
}

async fn export_jsonl(
    State(st): State<Arc<CollectorState>>,
    Query(q): Query<DashQuery>,
) -> Response {
    if !check_token(&st, &q) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let body = std::fs::read_to_string(&st.data_file).unwrap_or_default();
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "application/x-ndjson; charset=utf-8",
        )],
        body,
    )
        .into_response()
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
    {
        let cache = st.latest_release_cache.read().await;
        if let Some((fetched_at, ref payload)) = *cache {
            if fetched_at.elapsed() < RELEASE_CACHE_TTL {
                return (
                    StatusCode::OK,
                    [(header::CACHE_CONTROL, "public, max-age=300")],
                    Json(payload.clone()),
                )
                    .into_response();
            }
        }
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

    if let Ok(resp) = req.send().await {
        if resp.status().is_success() {
            if let Ok(raw) = resp.json::<serde_json::Value>().await {
                if let Some(summary) = summarize_release(&raw) {
                    let mut cache = st.latest_release_cache.write().await;
                    *cache = Some((Instant::now(), summary.clone()));
                    return (
                        StatusCode::OK,
                        [(header::CACHE_CONTROL, "public, max-age=300")],
                        Json(summary),
                    )
                        .into_response();
                }
            }
        }
    }

    // Fallback to stale cache if GitHub API is temporarily unreachable
    let cache = st.latest_release_cache.read().await;
    if let Some((_, ref stale)) = *cache {
        return (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "public, max-age=60")],
            Json(stale.clone()),
        )
            .into_response();
    }

    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "error": "Не удалось получить свежий релиз с GitHub" })),
    )
        .into_response()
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

async fn swagger_page() -> Html<&'static str> {
    Html(SWAGGER_HTML)
}

async fn roadmap_page() -> Html<&'static str> {
    Html(ROADMAP_HTML)
}

async fn standards_audit_info(State(st): State<Arc<CollectorState>>) -> impl IntoResponse {
    let last_auto_ym = std::fs::read_to_string(&st.audit_marker_file)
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
        "roadmap_doc": "https://openkkm.mtkv.ru/roadmap",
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
            let already = std::fs::read_to_string(&st.audit_marker_file)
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

            let _ = std::fs::write(&st.audit_marker_file, &ym);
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
async fn home(State(st): State<Arc<CollectorState>>, Query(q): Query<DashQuery>) -> Response {
    match q.token {
        None => Html(LANDING_HTML).into_response(),
        Some(_) if check_token(&st, &q) => dashboard(),
        Some(_) => (StatusCode::UNAUTHORIZED, "Неверный токен").into_response(),
    }
}

fn dashboard() -> Response {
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
<body><h1>OpenKKM — Анонимная наблюдаемость (openkkm.mtkv.ru)</h1>
<div class="bar"><span id="sum">Загрузка...</span><a class="btn" id="exp" href="#">Скачать JSONL</a></div>
<table><thead><tr><th>Время (UTC)</th><th>Тип</th><th>Версия</th><th>Устройство</th><th>Команда</th><th>Сообщение (без ПДн)</th></tr></thead><tbody id="tb"></tbody></table>
<script>
const sp = new URLSearchParams(location.search);
if (sp.get('theme') === 'light') document.documentElement.setAttribute('data-theme', 'light');
const tok = sp.get('token');
const qs = tok ? '?token=' + encodeURIComponent(tok) : '';
document.getElementById('exp').href = '/api/v1/export' + qs;
async function load(){
  const d = await fetch('/api/v1/stats'+qs).then(r=>r.json());
  document.getElementById('sum').textContent = `Всего событий: ${d.total} • Активных касс (24ч): ${d.active_instances_24h} • Версии: ${JSON.stringify(d.by_version)} • По типам: ${JSON.stringify(d.by_type)}`;
  const tb = document.getElementById('tb'); tb.innerHTML='';
  for(const e of d.recent){
    const tr = document.createElement('tr');
    const cls = (e.event_type === 'error' || e.event_type === 'init_error') ? 'err' : 'ok';
    tr.innerHTML = `<td>${e.timestamp}</td><td class="${cls}">${e.event_type}</td><td>v${e.app_version} (${e.os})</td><td>${e.device_kind||'—'}</td><td>${e.command||'—'}</td><td>${e.sanitized_message||'—'}</td>`;
    tb.appendChild(tr);
  }
}
load(); setInterval(load, 5000);
</script></body></html>"##).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_events_from_jsonl_on_restart() {
        let tmp = std::env::temp_dir().join(format!(
            "openkkm_col_test_{}.jsonl",
            std::process::id()
        ));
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

        let (recent, total) = load_existing_events(&tmp);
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
