//! HTTP-сервер парка: приём «пульса» точек, хранение последнего состояния, страница и
//! JSON API списка точек с проблемами.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::auth::{sha256_hex, token_matches};
use crate::config::{FleetServerConfig, PointConfig};
use crate::problems::{detect, Problem, Severity};
use crate::protocol::{
    clip, is_valid_point_id, FleetHeartbeat, HeartbeatResponse, HEARTBEAT_PATH, MAX_DEVICES,
    MAX_HEARTBEAT_BYTES, MAX_TEXT_LEN, SCHEMA_VERSION,
};
use crate::window::UpdateWindow;

/// Не чаще одного «пульса» точки за этот интервал (секунды).
pub const MIN_HEARTBEAT_INTERVAL_SECS: i64 = 5;

/// Последнее принятое состояние точки.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PointState {
    /// Время приёма по часам сервера (не по часам кассы).
    pub received_at: DateTime<Utc>,
    pub heartbeat: FleetHeartbeat,
}

pub struct FleetState {
    cfg: FleetServerConfig,
    index: HashMap<String, usize>,
    store: Mutex<HashMap<String, PointState>>,
    dirty: AtomicBool,
}

impl FleetState {
    pub fn new(cfg: FleetServerConfig) -> Arc<Self> {
        let index = cfg
            .points
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.clone(), i))
            .collect();
        Arc::new(Self {
            cfg,
            index,
            store: Mutex::new(HashMap::new()),
            dirty: AtomicBool::new(false),
        })
    }

    pub fn config(&self) -> &FleetServerConfig {
        &self.cfg
    }

    fn point(&self, id: &str) -> Option<&PointConfig> {
        self.index.get(id).and_then(|i| self.cfg.points.get(*i))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, PointState>> {
        // Отравленный мьютекс: данные — только последнее состояние точек, продолжаем.
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Загрузить сохранённое состояние; точки, которых больше нет в конфигурации, отбрасываются.
    pub fn load(&self, path: &Path) -> Result<usize, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(format!("не удалось прочитать {}: {e}", path.display())),
        };
        let saved: HashMap<String, PointState> = serde_json::from_str(&text)
            .map_err(|e| format!("файл состояния {} повреждён: {e}", path.display()))?;
        let mut store = self.lock();
        for (id, st) in saved {
            if self.index.contains_key(&id) {
                store.insert(id, st);
            }
        }
        Ok(store.len())
    }

    /// Сохранить состояние, если оно менялось (временный файл + переименование).
    pub fn persist_if_dirty(&self, path: &Path) -> Result<bool, String> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        let text = {
            let store = self.lock();
            serde_json::to_string(&*store).map_err(|e| e.to_string())
        };
        let result = text.and_then(|text| {
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, text)
                .and_then(|()| std::fs::rename(&tmp, path))
                .map_err(|e| format!("не удалось записать {}: {e}", path.display()))
        });
        if result.is_err() {
            self.dirty.store(true, Ordering::Release);
        }
        result.map(|()| true)
    }

    fn snapshot(&self) -> HashMap<String, PointState> {
        self.lock().clone()
    }
}

pub fn router(state: Arc<FleetState>) -> Router {
    Router::new()
        .route("/health", get(|| async { Json(json!({ "status": "ok" })) }))
        .route(HEARTBEAT_PATH, post(heartbeat))
        .route("/api/v1/points", get(points_json))
        .route("/", get(points_page))
        .layer(DefaultBodyLimit::max(MAX_HEARTBEAT_BYTES))
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state)
}

async fn security_headers(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    res
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "accepted": false, "error": message }))).into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Токен администратора: `Authorization: Bearer <токен>` или Basic (пароль — токен,
/// имя пользователя любое) — так страницу можно открыть в браузере.
fn admin_token(headers: &HeaderMap) -> Option<String> {
    if let Some(t) = bearer(headers) {
        return Some(t.to_string());
    }
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, data) = v.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .ok()?;
    let text = String::from_utf8(raw).ok()?;
    text.split_once(':').map(|(_, p)| p.to_string())
}

fn authorize_admin(st: &FleetState, headers: &HeaderMap) -> Result<(), Response> {
    let ok = admin_token(headers).is_some_and(|t| token_matches(&t, &st.cfg.admin_token_sha256));
    if ok {
        return Ok(());
    }
    Err((
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            "Basic realm=\"OpenKKM Fleet\", charset=\"UTF-8\"",
        )],
        "Требуется токен администратора сервера парка",
    )
        .into_response())
}

/// Хэш-заглушка для неизвестной точки: время проверки токена не выдаёт, существует ли точка.
fn dummy_hash() -> String {
    sha256_hex("openkkm-fleet-unknown-point")
}

const AUTH_FAILED: &str = "Неверный идентификатор точки или токен";

/// Ограничить длину строк и число устройств; заводской номер — только допустимые символы.
fn normalize(mut hb: FleetHeartbeat) -> FleetHeartbeat {
    hb.openkkm_version = clip(&hb.openkkm_version, 32);
    hb.os = clip(&hb.os, 32);
    hb.arch = clip(&hb.arch, 32);
    hb.devices.truncate(MAX_DEVICES);
    for d in &mut hb.devices {
        d.kind = clip(&d.kind, 32);
        d.model = clip(&d.model, MAX_TEXT_LEN);
        d.firmware = clip(&d.firmware, 64);
        d.ffd_version = clip(&d.ffd_version, 16);
        d.serial = d
            .serial
            .take()
            .map(|s| clip(&s, 32))
            .filter(|s| s.bytes().all(|b| b.is_ascii_alphanumeric()));
        d.serial_hash = d
            .serial_hash
            .take()
            .filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        d.ofd_error = d.ofd_error.take().map(|s| clip(&s, MAX_TEXT_LEN));
        d.last_error = d.last_error.take().map(|s| clip(&s, MAX_TEXT_LEN));
    }
    hb
}

async fn heartbeat(State(st): State<Arc<FleetState>>, headers: HeaderMap, body: Bytes) -> Response {
    if body.len() > MAX_HEARTBEAT_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "Слишком большое сообщение");
    }
    let Ok(hb) = serde_json::from_slice::<FleetHeartbeat>(&body) else {
        return error(StatusCode::BAD_REQUEST, "Некорректное сообщение");
    };
    if hb.schema != SCHEMA_VERSION {
        return error(
            StatusCode::BAD_REQUEST,
            "Неподдерживаемая версия схемы сообщения",
        );
    }
    if hb.devices.len() > MAX_DEVICES {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Слишком много устройств в сообщении",
        );
    }
    let token = bearer(&headers).unwrap_or_default();
    let point = is_valid_point_id(&hb.point_id)
        .then(|| st.point(&hb.point_id))
        .flatten();
    let expected = point.map_or_else(dummy_hash, |p| p.token_sha256.clone());
    let token_ok = token_matches(token, &expected);
    let Some(point) = point.filter(|_| token_ok) else {
        // В журнал — только корректный идентификатор, никогда не токен.
        let id = if is_valid_point_id(&hb.point_id) {
            hb.point_id.as_str()
        } else {
            "<некорректный>"
        };
        tracing::warn!(point_id = id, "Отклонён «пульс»: неверная точка или токен");
        return error(StatusCode::UNAUTHORIZED, AUTH_FAILED);
    };
    let now = Utc::now();
    {
        let mut store = st.lock();
        if let Some(prev) = store.get(&point.id) {
            if now - prev.received_at < Duration::seconds(MIN_HEARTBEAT_INTERVAL_SECS) {
                return error(StatusCode::TOO_MANY_REQUESTS, "Слишком частые сообщения");
            }
        }
        store.insert(
            point.id.clone(),
            PointState {
                received_at: now,
                heartbeat: normalize(hb),
            },
        );
    }
    st.dirty.store(true, Ordering::Release);
    tracing::debug!(point_id = %point.id, "Принят «пульс» точки");
    Json(HeartbeatResponse {
        accepted: true,
        server_time: now,
        update_window: st.cfg.update_window_for(point),
    })
    .into_response()
}

#[derive(Debug, Serialize)]
pub struct PointView {
    pub id: String,
    pub name: String,
    pub group: Option<String>,
    pub received_at: Option<DateTime<Utc>>,
    pub online: bool,
    pub openkkm_version: Option<String>,
    pub os: Option<String>,
    pub devices: Vec<crate::protocol::FleetDevice>,
    pub problems: Vec<Problem>,
    pub update_window: Option<UpdateWindow>,
    pub update_window_open_now: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct FleetView {
    pub generated_at: DateTime<Utc>,
    pub total: usize,
    pub with_problems: usize,
    pub offline: usize,
    pub points: Vec<PointView>,
}

/// Сводка парка: точки с проблемами — первыми (сначала с ошибками), затем по id.
pub fn fleet_view(st: &FleetState, now: DateTime<Utc>) -> FleetView {
    let snapshot = st.snapshot();
    let mut points: Vec<PointView> = st
        .cfg
        .points
        .iter()
        .map(|p| {
            let state = snapshot.get(&p.id);
            let problems = detect(
                state.map(|s| (&s.heartbeat, s.received_at)),
                &st.cfg.thresholds,
                now,
            );
            let window = st.cfg.update_window_for(p);
            PointView {
                id: p.id.clone(),
                name: p.name.clone(),
                group: p.group.clone(),
                received_at: state.map(|s| s.received_at),
                online: state.is_some() && !problems.iter().any(|x| x.kind == "offline"),
                openkkm_version: state.map(|s| s.heartbeat.openkkm_version.clone()),
                os: state.map(|s| s.heartbeat.os.clone()),
                devices: state
                    .map(|s| s.heartbeat.devices.clone())
                    .unwrap_or_default(),
                update_window_open_now: window.as_ref().map(|w| w.allows(now)),
                update_window: window,
                problems,
            }
        })
        .collect();
    let rank = |p: &PointView| match p.problems.first().map(|x| x.severity) {
        Some(Severity::Error) => 0,
        Some(Severity::Warn) => 1,
        None => 2,
    };
    points.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.id.cmp(&b.id)));
    FleetView {
        generated_at: now,
        total: points.len(),
        with_problems: points.iter().filter(|p| !p.problems.is_empty()).count(),
        offline: points.iter().filter(|p| !p.online).count(),
        points,
    }
}

async fn points_json(State(st): State<Arc<FleetState>>, headers: HeaderMap) -> Response {
    if let Err(r) = authorize_admin(&st, &headers) {
        return r;
    }
    Json(fleet_view(&st, Utc::now())).into_response()
}

/// Экранирование для HTML.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

const PAGE_STYLE: &str = "body{font-family:system-ui,sans-serif;margin:16px;color:#1b1f24;background:#f6f7f9}\
h1{font-size:22px;margin:0 0 4px}.muted{color:#5b6470;font-size:13px}\
.sum{display:flex;gap:12px;flex-wrap:wrap;margin:12px 0}.sum div{background:#fff;border:1px solid #d9dde3;border-radius:8px;padding:8px 12px}\
table{border-collapse:collapse;width:100%;background:#fff;font-size:14px}th,td{border-bottom:1px solid #e3e6ea;padding:6px 8px;text-align:left;vertical-align:top}\
th{background:#eef0f3}tr.error td:first-child{border-left:4px solid #c62828}tr.warn td:first-child{border-left:4px solid #e0a100}tr.ok td:first-child{border-left:4px solid #2e7d32}\
.p-error{color:#b71c1c}.p-warn{color:#8a6200}ul{margin:0;padding-left:18px}\
@media (prefers-color-scheme:dark){body{background:#15181c;color:#e3e6ea}table,.sum div{background:#1d2126;border-color:#343a42}th{background:#262b31}td,th{border-color:#343a42}.muted{color:#9aa4b0}.p-error{color:#ff8a80}.p-warn{color:#ffd54f}}";

/// Страница парка (серверная отрисовка, без скриптов).
pub fn render_page(view: &FleetView) -> String {
    let mut rows = String::new();
    for p in &view.points {
        let class = match p.problems.first().map(|x| x.severity) {
            Some(Severity::Error) => "error",
            Some(Severity::Warn) => "warn",
            None => "ok",
        };
        let problems = if p.problems.is_empty() {
            "—".to_string()
        } else {
            let items: String = p
                .problems
                .iter()
                .map(|x| {
                    let c = match x.severity {
                        Severity::Error => "p-error",
                        Severity::Warn => "p-warn",
                    };
                    format!("<li class=\"{c}\">{}</li>", esc(&x.message))
                })
                .collect();
            format!("<ul>{items}</ul>")
        };
        let devices: String = p
            .devices
            .iter()
            .map(|d| {
                let mut parts = vec![format!("№{} {}", d.num_device, esc(&d.kind))];
                if !d.model.is_empty() {
                    parts.push(esc(&d.model));
                }
                parts.push(d.link.label().to_string());
                if !d.firmware.is_empty() {
                    parts.push(format!("прошивка {}", esc(&d.firmware)));
                }
                if d.fiscal {
                    if !d.ffd_version.is_empty() {
                        parts.push(format!("ФФД {}", esc(&d.ffd_version)));
                    }
                    if let Some(end) = d.fn_expires_on {
                        parts.push(format!("ФН до {}", end.format("%d.%m.%Y")));
                    }
                    parts.push(format!("в ОФД не передано: {}", d.ofd_unsent_count));
                }
                format!("<div>{}</div>", parts.join(" · "))
            })
            .collect();
        let seen = p.received_at.map_or_else(
            || "никогда".to_string(),
            |t| t.format("%d.%m.%Y %H:%M UTC").to_string(),
        );
        let window = p.update_window.as_ref().map_or_else(
            || "без ограничений".to_string(),
            |w| {
                let now = if p.update_window_open_now == Some(true) {
                    "открыто"
                } else {
                    "закрыто"
                };
                format!("{} ({now})", esc(&w.describe()))
            },
        );
        rows.push_str(&format!(
            "<tr class=\"{class}\"><td><b>{}</b><div class=\"muted\">{}</div></td><td>{}</td><td>{seen}<div class=\"muted\">OpenKKM {}</div></td><td>{devices}</td><td>{problems}</td><td>{window}</td></tr>",
            esc(&p.id),
            esc(&p.name),
            esc(p.group.as_deref().unwrap_or("—")),
            esc(p.openkkm_version.as_deref().unwrap_or("—")),
        ));
    }
    format!(
        "<!doctype html><html lang=\"ru\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta http-equiv=\"refresh\" content=\"60\"><title>Парк касс OpenKKM</title><style>{PAGE_STYLE}</style></head><body>\
<h1>Парк касс OpenKKM</h1><div class=\"muted\">Обновлено {} UTC · страница обновляется раз в минуту · JSON: /api/v1/points</div>\
<div class=\"sum\"><div>Точек: <b>{}</b></div><div>С проблемами: <b>{}</b></div><div>Нет связи: <b>{}</b></div></div>\
<div style=\"overflow-x:auto\"><table><thead><tr><th>Точка</th><th>Группа</th><th>Последний «пульс»</th><th>Устройства</th><th>Проблемы</th><th>Окно обновлений</th></tr></thead><tbody>{rows}</tbody></table></div></body></html>",
        view.generated_at.format("%d.%m.%Y %H:%M"),
        view.total,
        view.with_problems,
        view.offline,
    )
}

async fn points_page(State(st): State<Arc<FleetState>>, headers: HeaderMap) -> Response {
    if let Err(r) = authorize_admin(&st, &headers) {
        return r;
    }
    Html(render_page(&fleet_view(&st, Utc::now()))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{DeviceLink, FleetDevice};
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const ADMIN: &str = "admin-token-0123456789abcdef";
    const TOKEN_A: &str = "point-token-aaaaaaaaaaaaaaaa";
    const TOKEN_B: &str = "point-token-bbbbbbbbbbbbbbbb";

    fn state() -> Result<Arc<FleetState>, String> {
        let cfg = FleetServerConfig::from_toml(&format!(
            r#"
admin_token_sha256 = "{}"

[groups.msk]
update_window = {{ start = "02:00", end = "05:00" }}

[[points]]
id = "msk-001"
name = "Москва <Тверская>"
token_sha256 = "{}"
group = "msk"

[[points]]
id = "spb-001"
token_sha256 = "{}"
"#,
            sha256_hex(ADMIN),
            sha256_hex(TOKEN_A),
            sha256_hex(TOKEN_B)
        ))?;
        Ok(FleetState::new(cfg))
    }

    fn device() -> FleetDevice {
        FleetDevice {
            num_device: 1,
            kind: "Atol5".into(),
            model: "АТОЛ 30Ф".into(),
            link: DeviceLink::Online,
            fiscal: true,
            serial: None,
            serial_hash: Some("0123456789abcdef".into()),
            firmware: "5.16.2".into(),
            ffd_version: "1.2".into(),
            fn_expires_on: chrono::NaiveDate::from_ymd_opt(2099, 1, 1),
            fn_memory_almost_full: false,
            ofd_unsent_count: 0,
            ofd_oldest_unsent_age_secs: None,
            ofd_error: None,
            last_error: None,
            paper_out: false,
        }
    }

    fn hb(point: &str, devices: Vec<FleetDevice>) -> FleetHeartbeat {
        FleetHeartbeat {
            schema: SCHEMA_VERSION,
            point_id: point.into(),
            openkkm_version: "0.8.0".into(),
            os: "windows".into(),
            arch: "x86_64".into(),
            sent_at: Utc::now(),
            devices,
        }
    }

    fn post(token: Option<&str>, body: Vec<u8>) -> Result<Request<Body>, axum::http::Error> {
        let mut b = Request::post(HEARTBEAT_PATH).header(header::CONTENT_TYPE, "application/json");
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        b.body(Body::from(body))
    }

    async fn call(
        app: &Router,
        req: Request<Body>,
    ) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
        let res = app.clone().oneshot(req).await?;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await?;
        Ok((status, String::from_utf8(bytes.to_vec())?))
    }

    #[tokio::test]
    async fn heartbeat_requires_matching_point_token() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let body = serde_json::to_vec(&hb("msk-001", vec![device()]))?;
        // Без токена, с чужим токеном, неизвестная точка — одинаковый отказ.
        for (token, b) in [
            (None, body.clone()),
            (Some(TOKEN_B), body.clone()),
            (Some(TOKEN_A), serde_json::to_vec(&hb("unknown-1", vec![]))?),
            (Some(TOKEN_A), serde_json::to_vec(&hb("плохой id", vec![]))?),
        ] {
            let (status, text) = call(&app, post(token, b)?).await?;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(text.contains(AUTH_FAILED));
            assert!(!text.contains(TOKEN_A) && !text.contains(TOKEN_B));
        }
        assert!(st.snapshot().is_empty());
        let (status, text) = call(&app, post(Some(TOKEN_A), body)?).await?;
        assert_eq!(status, StatusCode::OK, "{text}");
        let resp: HeartbeatResponse = serde_json::from_str(&text)?;
        assert!(resp.accepted);
        assert_eq!(resp.update_window.map(|w| w.start), Some("02:00".into()));
        assert!(st.snapshot().contains_key("msk-001"));
        Ok(())
    }

    #[tokio::test]
    async fn point_without_window_gets_none() -> TestResult {
        let app = router(state()?);
        let body = serde_json::to_vec(&hb("spb-001", vec![]))?;
        let (status, text) = call(&app, post(Some(TOKEN_B), body)?).await?;
        assert_eq!(status, StatusCode::OK);
        let resp: HeartbeatResponse = serde_json::from_str(&text)?;
        assert_eq!(resp.update_window, None);
        Ok(())
    }

    #[tokio::test]
    async fn size_and_shape_limits() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let big = vec![b' '; MAX_HEARTBEAT_BYTES + 1];
        let (status, _) = call(&app, post(Some(TOKEN_A), big)?).await?;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let (status, _) = call(&app, post(Some(TOKEN_A), b"{not json".to_vec())?).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let mut wrong = hb("msk-001", vec![]);
        wrong.schema = 99;
        let (status, _) = call(&app, post(Some(TOKEN_A), serde_json::to_vec(&wrong)?)?).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let many = hb("msk-001", vec![device(); MAX_DEVICES + 1]);
        let (status, _) = call(&app, post(Some(TOKEN_A), serde_json::to_vec(&many)?)?).await?;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(st.snapshot().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn too_frequent_heartbeats_are_throttled() -> TestResult {
        let app = router(state()?);
        let body = serde_json::to_vec(&hb("msk-001", vec![]))?;
        let (first, _) = call(&app, post(Some(TOKEN_A), body.clone())?).await?;
        let (second, _) = call(&app, post(Some(TOKEN_A), body)?).await?;
        assert_eq!(first, StatusCode::OK);
        assert_eq!(second, StatusCode::TOO_MANY_REQUESTS);
        Ok(())
    }

    #[tokio::test]
    async fn long_fields_are_clipped_and_bad_serials_dropped() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let mut d = device();
        d.model = "М".repeat(5_000);
        d.serial = Some("<script>".into());
        d.serial_hash = Some("not-hex".into());
        let body = serde_json::to_vec(&hb("msk-001", vec![d]))?;
        assert!(body.len() < MAX_HEARTBEAT_BYTES);
        let (status, _) = call(&app, post(Some(TOKEN_A), body)?).await?;
        assert_eq!(status, StatusCode::OK);
        let snap = st.snapshot();
        let saved = snap
            .get("msk-001")
            .and_then(|s| s.heartbeat.devices.first())
            .ok_or("нет устройства")?;
        assert_eq!(saved.model.chars().count(), MAX_TEXT_LEN);
        assert_eq!(saved.serial, None);
        assert_eq!(saved.serial_hash, None);
        Ok(())
    }

    #[tokio::test]
    async fn admin_endpoints_require_admin_token() -> TestResult {
        let app = router(state()?);
        for auth in [
            None,
            Some(format!("Bearer {TOKEN_A}")),
            Some("Basic !!!".to_string()),
        ] {
            let mut b = Request::get("/api/v1/points");
            if let Some(a) = &auth {
                b = b.header(header::AUTHORIZATION, a);
            }
            let (status, _) = call(&app, b.body(Body::empty())?).await?;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{auth:?}");
        }
        let res = app
            .clone()
            .oneshot(Request::get("/").body(Body::empty())?)
            .await?;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(res.headers().contains_key(header::WWW_AUTHENTICATE));

        let req = Request::get("/api/v1/points")
            .header(header::AUTHORIZATION, format!("Bearer {ADMIN}"))
            .body(Body::empty())?;
        let (status, text) = call(&app, req).await?;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(v["total"], 2);
        assert_eq!(v["with_problems"], 2); // обе точки ещё не выходили на связь

        let basic = base64::engine::general_purpose::STANDARD.encode(format!("любой:{ADMIN}"));
        let req = Request::get("/")
            .header(header::AUTHORIZATION, format!("Basic {basic}"))
            .body(Body::empty())?;
        let (status, html) = call(&app, req).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Парк касс OpenKKM"));
        assert!(
            html.contains("Москва &lt;Тверская&gt;"),
            "имя точки экранировано"
        );
        assert!(!html.contains("<Тверская>"));
        Ok(())
    }

    #[tokio::test]
    async fn view_highlights_problems_first() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let mut d = device();
        d.ofd_unsent_count = 7;
        d.ofd_oldest_unsent_age_secs = Some(30 * 3600);
        let body = serde_json::to_vec(&hb("spb-001", vec![d]))?;
        call(&app, post(Some(TOKEN_B), body)?).await?;
        let body = serde_json::to_vec(&hb("msk-001", vec![device()]))?;
        call(&app, post(Some(TOKEN_A), body)?).await?;
        let view = fleet_view(&st, Utc::now());
        assert_eq!(view.with_problems, 1);
        assert_eq!(view.offline, 0);
        let first = view.points.first().ok_or("пусто")?;
        assert_eq!(first.id, "spb-001");
        assert!(first.problems.iter().any(|p| p.kind == "ofd_unsent"));
        let html = render_page(&view);
        assert!(html.contains("class=\"error\""));
        assert!(html.contains("не переданы в ОФД"));
        // Через 31 минуту без «пульса» обе точки — «нет связи».
        let later = fleet_view(&st, Utc::now() + Duration::minutes(31));
        assert_eq!(later.offline, 2);
        Ok(())
    }

    #[tokio::test]
    async fn state_survives_restart_and_drops_removed_points() -> TestResult {
        let dir = std::env::temp_dir().join(format!(
            "openkkm-fleet-state-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("state.json");
        let st = state()?;
        let app = router(Arc::clone(&st));
        let body = serde_json::to_vec(&hb("msk-001", vec![device()]))?;
        call(&app, post(Some(TOKEN_A), body)?).await?;
        assert!(st.persist_if_dirty(&path)?);
        assert!(
            !st.persist_if_dirty(&path)?,
            "без изменений файл не переписывается"
        );
        let text = std::fs::read_to_string(&path)?;
        assert!(!text.contains(TOKEN_A), "токен не сохраняется");
        // Добавим в файл точку, которой нет в конфигурации.
        let mut raw: serde_json::Value = serde_json::from_str(&text)?;
        let copy = raw["msk-001"].clone();
        raw["removed-1"] = copy;
        std::fs::write(&path, raw.to_string())?;
        let fresh = state()?;
        assert_eq!(fresh.load(&path)?, 1);
        assert!(fresh.snapshot().contains_key("msk-001"));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn escaping() {
        assert_eq!(
            esc("<a href=\"x\">'&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
    }
}
