//! Легковесный сервер приёма анонимной телеметрии и ошибок OpenKKM (для деплоя в Dokploy на openkkm.mtkv.ru).

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8080);
    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "data".to_string());
    let _ = std::fs::create_dir_all(&data_dir);

    let state = Arc::new(CollectorState {
        data_file: PathBuf::from(data_dir).join("telemetry_events.jsonl"),
        recent: Mutex::new(VecDeque::with_capacity(500)),
        total_events: Mutex::new(0),
        dashboard_token: std::env::var("DASHBOARD_TOKEN").ok().filter(|s| !s.is_empty()),
        telegram_bot_token: std::env::var("TELEGRAM_BOT_TOKEN").ok().filter(|s| !s.is_empty()),
        telegram_chat_id: std::env::var("TELEGRAM_CHAT_ID").ok().filter(|s| !s.is_empty()),
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new()),
    });

    let app = Router::new()
        .route("/health", get(health))
        .route("/api/v1/events", post(ingest_event))
        .route("/api/v1/stats", get(get_stats))
        .route("/", get(dashboard))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("OpenKKM Telemetry Collector listening on http://{addr}");
    if let Ok(listener) = tokio::net::TcpListener::bind(addr).await {
        let _ = axum::serve(listener, app).await;
    }
}

async fn health(State(st): State<Arc<CollectorState>>) -> impl IntoResponse {
    let total = st.total_events.lock().map(|g| *g).unwrap_or(0);
    Json(json!({ "status": "ok", "service": "openkkm-telemetry-collector", "events_received": total }))
}

async fn ingest_event(
    State(st): State<Arc<CollectorState>>,
    Json(ev): Json<IncomingEvent>,
) -> impl IntoResponse {
    if let Ok(mut total) = st.total_events.lock() {
        *total += 1;
    }
    if let Ok(mut q) = st.recent.lock() {
        if q.len() >= 500 {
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
    if ev.event_type == "error" {
        if let (Some(bot), Some(chat)) = (&st.telegram_bot_token, &st.telegram_chat_id) {
            let url = format!("https://api.telegram.org/bot{bot}/sendMessage");
            let text = format!(
                "⚠️ OpenKKM ошибка (v{} / {})\nУстройство: {}\nКоманда: {}\nДетали: {}",
                ev.app_version,
                ev.os,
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
    if let Some(ref expected) = st.dashboard_token {
        if q.token.as_deref() != Some(expected.as_str()) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }
    let list: Vec<IncomingEvent> = st
        .recent
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default();
    let mut by_type: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_device: BTreeMap<String, usize> = BTreeMap::new();
    for ev in &list {
        *by_type.entry(ev.event_type.clone()).or_default() += 1;
        if let Some(ref dk) = ev.device_kind {
            *by_device.entry(dk.clone()).or_default() += 1;
        }
    }
    Json(json!({
        "total": st.total_events.lock().map(|g| *g).unwrap_or(0),
        "by_type": by_type,
        "by_device": by_device,
        "recent": list,
    }))
    .into_response()
}

async fn dashboard(
    State(st): State<Arc<CollectorState>>,
    Query(q): Query<DashQuery>,
) -> Response {
    if let Some(ref expected) = st.dashboard_token {
        if q.token.as_deref() != Some(expected.as_str()) {
            return (StatusCode::UNAUTHORIZED, "Требуется параметр ?token=...").into_response();
        }
    }
    Html(r##"<!DOCTYPE html>
<html lang="ru"><head><meta charset="UTF-8"><title>OpenKKM — Мониторинг ошибок</title>
<style>body{font-family:system-ui,sans-serif;background:#0b1120;color:#e2e8f0;margin:0;padding:24px}
h1{font-size:20px;color:#38bdf8}table{width:100%;border-collapse:collapse;font-size:13px;margin-top:16px}
th,td{padding:8px;border-bottom:1px solid #25324b;text-align:left}th{color:#94a3b8}</style></head>
<body><h1>OpenKKM — Анонимная наблюдаемость (openkkm.mtkv.ru)</h1>
<div id="sum">Загрузка...</div>
<table><thead><tr><th>Время (UTC)</th><th>Тип</th><th>Версия</th><th>Устройство</th><th>Команда</th><th>Сообщение (без ПДн)</th></tr></thead><tbody id="tb"></tbody></table>
<script>
const tok = new URLSearchParams(location.search).get('token');
const qs = tok ? '?token=' + encodeURIComponent(tok) : '';
async function load(){
  const d = await fetch('/api/v1/stats'+qs).then(r=>r.json());
  document.getElementById('sum').textContent = 'Всего событий: ' + d.total + ' • По типам: ' + JSON.stringify(d.by_type);
  const tb = document.getElementById('tb'); tb.innerHTML='';
  for(const e of d.recent){
    const tr = document.createElement('tr');
    tr.innerHTML = `<td>${e.timestamp}</td><td>${e.event_type}</td><td>v${e.app_version} (${e.os})</td><td>${e.device_kind||'—'}</td><td>${e.command||'—'}</td><td>${e.sanitized_message||'—'}</td>`;
    tb.appendChild(tr);
  }
}
load(); setInterval(load, 5000);
</script></body></html>"##).into_response()
}
