//! Легковесный сервер приёма анонимной телеметрии и ошибок OpenKKM (для деплоя в Dokploy на openkkm.mtkv.ru).

use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_RECENT_EVENTS: usize = 500;
const LANDING_HTML: &str = include_str!("../assets/landing.html");
const ICON_512: &[u8] = include_bytes!("../assets/icon-512.png");
const ICON_192: &[u8] = include_bytes!("../assets/icon-192.png");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../assets/apple-touch-icon.png");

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
    recent: Mutex<VecDeque<IncomingEvent>>,
    total_events: Mutex<u64>,
    dashboard_token: Option<String>,
    telegram_bot_token: Option<String>,
    telegram_chat_id: Option<String>,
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

    let (initial_recent, initial_total) = load_existing_events(&data_file);
    tracing::info!(
        loaded_recent = initial_recent.len(),
        total_events = initial_total,
        file = %data_file.display(),
        "Restored telemetry history from disk"
    );

    let state = Arc::new(CollectorState {
        data_file,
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
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new()),
    });

    let app = Router::new()
        .route("/health", get(health))
        .route("/api/v1/events", post(ingest_event))
        .route("/api/v1/stats", get(get_stats))
        .route("/api/v1/export", get(export_jsonl))
        .route("/", get(home))
        .route("/icon-512.png", get(|| png(ICON_512)))
        .route("/icon-192.png", get(|| png(ICON_192)))
        .route("/apple-touch-icon.png", get(|| png(APPLE_TOUCH_ICON)))
        .route("/favicon.ico", get(|| png(ICON_192)))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("OpenKKM Telemetry Collector listening on http://{addr}");
    if let Ok(listener) = tokio::net::TcpListener::bind(addr).await {
        let _ = axum::serve(listener, app).await;
    }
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

async fn png(bytes: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        bytes,
    )
        .into_response()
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
<style>body{font-family:system-ui,sans-serif;background:#0b1120;color:#e2e8f0;margin:0;padding:24px}
h1{font-size:20px;color:#38bdf8;margin:0 0 12px}
.bar{display:flex;gap:16px;flex-wrap:wrap;align-items:center;margin-bottom:14px;font-size:13px;color:#94a3b8}
a.btn{background:#0284c7;color:#fff;padding:6px 12px;border-radius:6px;text-decoration:none;font-size:12px}
table{width:100%;border-collapse:collapse;font-size:13px;margin-top:8px}
th,td{padding:8px;border-bottom:1px solid #25324b;text-align:left}th{color:#94a3b8}
.err{color:#f87171;font-weight:600}.ok{color:#4ade80}</style></head>
<body><h1>OpenKKM — Анонимная наблюдаемость (openkkm.mtkv.ru)</h1>
<div class="bar"><span id="sum">Загрузка...</span><a class="btn" id="exp" href="#">Скачать JSONL</a></div>
<table><thead><tr><th>Время (UTC)</th><th>Тип</th><th>Версия</th><th>Устройство</th><th>Команда</th><th>Сообщение (без ПДн)</th></tr></thead><tbody id="tb"></tbody></table>
<script>
const tok = new URLSearchParams(location.search).get('token');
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
}
