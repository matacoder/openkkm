use crate::manager::{DeviceManager, WizardDeviceCandidate};
use crate::swagger::{openapi_spec, SWAGGER_HTML};
use crate::ui::INDEX_HTML;
use crate::updater::AutoUpdater;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use futures_util::stream::Stream;
use openkkm_core::api::{CommandRequest, CommandResponse, ExecuteStatus};
use openkkm_core::config::DeviceConfig;
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

#[derive(Clone)]
pub struct AppState {
    pub manager: Arc<DeviceManager>,
    pub updater: Arc<AutoUpdater>,
    pub auth_user: String,
    pub auth_password: String,
    pub shutdown_tx: Option<watch::Sender<bool>>,
}

fn is_local_origin(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

impl AppState {
    async fn check_basic_auth(&self, headers: &HeaderMap) -> bool {
        let cfg = self.manager.config_snapshot().await;
        // Always take (user, pass) pair from the same source so a CLI/env password is never
        // shadowed by an empty config password.
        let (user, pass) = if !cfg.server.auth_user.is_empty() || !cfg.server.auth_password.is_empty() {
            (cfg.server.auth_user, cfg.server.auth_password)
        } else {
            (self.auth_user.clone(), self.auth_password.clone())
        };

        // Also enforce optional CORS origin allowlist when configured (always allowing exact localhost UI)
        if !cfg.server.allowed_origins.is_empty() {
            if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
                let allowed = is_local_origin(origin)
                    || cfg
                        .server
                        .allowed_origins
                        .iter()
                        .any(|o| o.trim().eq_ignore_ascii_case(origin));
                if !allowed {
                    return false;
                }
            }
        }

        if user.is_empty() && pass.is_empty() {
            return true;
        }
        let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let (scheme, b64) = match auth.split_once(' ') {
            Some(parts) => parts,
            None => return false,
        };
        if !scheme.eq_ignore_ascii_case("Basic") {
            return false;
        }
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else {
            return false;
        };
        let Ok(pair) = String::from_utf8(decoded) else {
            return false;
        };
        pair == format!("{user}:{pass}")
    }
}

pub fn build_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::mirror_request())
        .allow_credentials(true)
        .allow_private_network(true)
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers(AllowHeaders::mirror_request());

    Router::new()
        .route("/", get(ui_index))
        .route("/setup", get(ui_index))
        .route("/swagger", get(swagger_ui))
        .route("/openapi.json", get(swagger_json))
        .route("/Execute", post(execute_handler))
        .route("/execute", post(execute_handler))
        .route("/Execute/sync", post(execute_handler))
        .route("/Execute/async", post(execute_async_handler))
        .route("/health", get(health_handler))
        .route("/api/devices", get(list_devices).post(upsert_device))
        .route("/api/devices/{num}", delete(delete_device))
        .route("/api/discover", post(discover_now))
        .route("/api/diagnostics", get(get_diagnostics))
        .route("/api/diagnostics/fix", post(fix_diagnostics))
        .route("/api/drivers", get(get_drivers))
        .route("/api/browsers", get(get_browsers))
        .route("/api/browsers/install", post(install_browsers))
        .route("/api/browsers/open-folder", post(open_browser_folder))
        .route("/api/browsers/open-page/{id}", post(open_browser_page))
        .route("/api/wizard/status", get(wizard_status))
        .route("/api/wizard/scan", post(wizard_scan))
        .route("/api/wizard/apply-devices", post(wizard_apply_devices))
        .route("/api/wizard/apply-system", post(wizard_apply_system))
        .route("/api/wizard/complete", post(wizard_complete))
        .route("/api/ports", get(list_ports))
        .route("/api/history", get(list_history))
        .route("/api/logs", get(get_logs))
        .route("/api/logs/download/{file}", get(download_log_file))
        .route("/api/logs/open-folder", post(open_logs_folder))
        .route("/api/events/stream", get(events_sse_stream))
        .route("/api/alerts", get(list_alerts))
        .route("/api/permit-regim", get(get_permit_regim).post(set_permit_regim))
        .route("/api/permit-regim/init-lm", post(init_lm_chz_handler))
        .route("/api/security", get(get_security).post(set_security))
        .route("/api/tls/install-cert", post(install_tls_cert))
        .route("/api/telemetry", get(get_telemetry).post(set_telemetry))
        .route("/api/autostart", get(get_autostart).post(set_autostart))
        .route("/api/shortcuts", get(get_shortcuts).post(create_shortcuts))
        .route("/api/update/status", get(update_status))
        .route("/api/update/config", post(update_config))
        .route("/api/update/check", post(update_check))
        .route("/api/update/apply", post(update_apply))
        .route("/api/shutdown", post(graceful_shutdown_handler))
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(330),
        ))
        .with_state(state)
}

async fn ui_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn swagger_ui() -> Html<&'static str> {
    Html(SWAGGER_HTML)
}

async fn swagger_json(State(state): State<AppState>) -> impl IntoResponse {
    let port = state.manager.config_snapshot().await.server.port;
    Json(openapi_spec(port))
}

async fn get_drivers() -> impl IntoResponse {
    let report = tokio::task::spawn_blocking(crate::drivers::diagnose_drivers)
        .await
        .unwrap_or_else(|_| crate::drivers::diagnose_drivers());
    Json(report)
}

async fn get_browsers() -> impl IntoResponse {
    let status = tokio::task::spawn_blocking(crate::browsers::inspect_browsers)
        .await
        .unwrap_or_else(|_| crate::browsers::inspect_browsers());
    Json(status)
}

async fn install_browsers(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let port = state.manager.config_snapshot().await.server.port;
    match crate::browsers::install_browser_integration(port) {
        Ok(st) => Json(json!({ "ok": true, "status": st })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn open_browser_folder(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match crate::browsers::open_extension_folder() {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn open_browser_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match crate::browsers::open_browser_extensions_page(&id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn wizard_status(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.manager.config_snapshot().await;
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "port": cfg.server.port,
        "onboarding_completed": cfg.server.onboarding_completed,
        "auto_start": cfg.server.auto_start,
        "updater_enabled": cfg.updater.enabled,
        "telemetry_enabled": state.manager.telemetry().is_enabled(),
    }))
}

async fn wizard_scan(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let candidates = state.manager.scan_wizard_candidates().await;
    Json(json!({ "ok": true, "candidates": candidates })).into_response()
}

#[derive(serde::Deserialize)]
struct WizardApplyDevicesBody {
    devices: Vec<WizardDeviceCandidate>,
}

async fn wizard_apply_devices(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<WizardApplyDevicesBody>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.manager.apply_wizard_devices(body.devices).await {
        Ok(count) => Json(json!({ "ok": true, "count": count })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct WizardApplySystemBody {
    auto_start: bool,
    updater_enabled: bool,
    telemetry_enabled: bool,
}

async fn wizard_apply_system(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<WizardApplySystemBody>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state
        .manager
        .apply_wizard_system(body.auto_start, body.updater_enabled, body.telemetry_enabled)
        .await
    {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn wizard_complete(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.manager.mark_onboarding_completed().await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Strip `null` values and coerce forgiving JSON types (e.g. `"NumDevice": "1"`, `"Tax": "20"`,
/// `"Quantity": "1.5"`, `"IsFiscalCheck": "true"`, `"Timeout": -1`) so third-party CRM/1C/browser
/// integrations never fail with strict deserialization errors.
fn normalize_execute_json(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                normalize_execute_json(item);
            }
        }
        serde_json::Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            for (k, v) in map.iter_mut() {
                normalize_execute_json(v);
                coerce_field_value(k, v);
            }
        }
        _ => {}
    }
}

fn coerce_field_value(key: &str, v: &mut serde_json::Value) {
    const INT_FIELDS: &[&str] = &[
        "NumDevice",
        "TypeCheck",
        "Tax",
        "Department",
        "SignMethodCalculation",
        "SignCalculationObject",
        "MeasureOfQuantity",
        "PackageQuantity",
        "NumberCopies",
        "NumDeviceByProcessing",
        "AgentSign",
        "CorrectionType",
        "Font",
        "Intensity",
        "Teg",
        "FiscalNumber",
        "FiscalDocNumberRef",
        "TimeZone",
        "Method",
        "SetFfdVersion",
    ];
    const UNSIGNED_CLAMP_FIELDS: &[&str] = &["Timeout", "WaitTimeout"];
    const FLOAT_FIELDS: &[&str] = &[
        "Quantity",
        "Price",
        "Amount",
        "Sum",
        "Cash",
        "ElectronicPayment",
        "AdvancePayment",
        "Credit",
        "CashProvision",
        "CashLessType1",
        "CashLessType2",
        "CashLessType3",
        "SumTaxNone",
        "SumTax22",
        "SumTax20",
        "SumTax18",
        "SumTax10",
        "SumTax5",
        "SumTax7",
        "SumTax0",
        "SumTax122",
        "SumTax120",
        "SumTax118",
        "SumTax110",
        "SumTax105",
        "SumTax107",
        "ExciseAmount",
        "Skidka",
        "TareWeight",
    ];
    const BOOL_FIELDS: &[&str] = &[
        "IsFiscalCheck",
        "NotPrint",
        "CancelOpenedCheck",
        "RunAsAddIn",
        "InternetMode",
        "Detailed",
        "PayByProcessing",
        "PrintSlipAfterCheck",
        "PrintSlipForCashier",
        "OnSBP",
        "Active",
        "OnOff",
        "EndPage",
        "AcceptOnBad",
        "ContainsSerialNumber",
        "WaitForResult",
        "Print",
        "PrintInHeader",
        "Sound",
    ];

    if UNSIGNED_CLAMP_FIELDS.contains(&key) {
        if let Some(s) = v.as_str() {
            if let Ok(n) = s.trim().replace(',', ".").parse::<f64>() {
                *v = json!(if n <= 0.0 { 0u64 } else { n.round() as u64 });
            }
        } else if let Some(n) = v.as_i64() {
            if n < 0 {
                *v = json!(0u64);
            }
        } else if let Some(n) = v.as_f64() {
            *v = json!(if n <= 0.0 { 0u64 } else { n.round() as u64 });
        }
        return;
    }

    if INT_FIELDS.contains(&key) {
        if let Some(s) = v.as_str() {
            let trimmed = s.trim().replace(',', ".");
            if let Ok(i) = trimmed.parse::<i64>() {
                *v = json!(i);
            } else if let Ok(f) = trimmed.parse::<f64>() {
                *v = json!(f.round() as i64);
            }
        } else if let Some(f) = v.as_f64() {
            if v.as_i64().is_none() && v.as_u64().is_none() {
                *v = json!(f.round() as i64);
            }
        }
        return;
    }

    if FLOAT_FIELDS.contains(&key) {
        if let Some(s) = v.as_str() {
            if let Ok(f) = s.trim().replace(',', ".").parse::<f64>() {
                *v = json!(f);
            }
        }
        return;
    }

    if BOOL_FIELDS.contains(&key) {
        if let Some(s) = v.as_str() {
            match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => *v = json!(true),
                "false" | "0" | "no" => *v = json!(false),
                _ => {}
            }
        } else if let Some(n) = v.as_i64() {
            *v = json!(n != 0);
        }
    }
}

fn parse_execute_request(raw_body: &str) -> std::result::Result<CommandRequest, (String, String)> {
    let cleaned = raw_body.trim_start_matches('\u{feff}').trim();
    let mut val: serde_json::Value = serde_json::from_str(cleaned)
        .map_err(|e| ("Execute".to_string(), format!("Некорректный JSON команды: {e}")))?;
    let cmd_hint = val
        .get("Command")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Execute")
        .to_string();
    normalize_execute_json(&mut val);
    serde_json::from_value::<CommandRequest>(val)
        .map_err(|e| (cmd_hint, format!("Некорректный формат команды: {e}")))
}

async fn execute_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        state
            .manager
            .audit()
            .log_system("WARN", "POST /Execute отклонён: 401 Basic Auth / CORS origin");
        state.manager.telemetry().report_error(
            None,
            "Execute",
            "http_auth",
            "HTTP 401 Basic Auth or AllowedOrigin rejected on POST /Execute",
            0,
        );
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"OpenKKM\"")],
            Json(CommandResponse::error(
                "",
                "",
                0,
                ExecuteStatus::Error,
                "Ошибка авторизации (HTTP Basic Auth)",
            )),
        )
            .into_response();
    }

    let req: CommandRequest = match parse_execute_request(&body) {
        Ok(r) => r,
        Err((cmd_hint, err_msg)) => {
            state
                .manager
                .audit()
                .log_system("ERROR", &format!("POST /Execute ({cmd_hint}): {err_msg}"));
            state
                .manager
                .telemetry()
                .report_error(None, &cmd_hint, "json_parse", &err_msg, 0);
            return (
                StatusCode::OK,
                Json(CommandResponse::error(
                    cmd_hint,
                    "",
                    0,
                    ExecuteStatus::Error,
                    err_msg,
                )),
            )
                .into_response();
        }
    };

    let resp = state.manager.execute_command(req).await;
    (StatusCode::OK, Json(resp)).into_response()
}

async fn execute_async_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut req: CommandRequest = match parse_execute_request(&body) {
        Ok(r) => r,
        Err((cmd_hint, err_msg)) => {
            return (
                StatusCode::OK,
                Json(CommandResponse::error(
                    cmd_hint,
                    "",
                    0,
                    ExecuteStatus::Error,
                    err_msg,
                )),
            )
                .into_response();
        }
    };
    if req
        .id_command
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
    {
        req.wait_timeout = Some(0);
    }
    let resp = state.manager.execute_command(req).await;
    (StatusCode::OK, Json(resp)).into_response()
}

async fn health_handler(State(state): State<AppState>) -> impl IntoResponse {
    let snapshots = state.manager.snapshots();
    Json(json!({
        "status": "ok",
        "server": "OpenKKM",
        "version": env!("CARGO_PKG_VERSION"),
        "devices": snapshots,
        "alerts": state.manager.ofd_fn_alerts(),
    }))
}

async fn list_devices(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cfg = state.manager.config_snapshot().await;
    let snaps = state.manager.snapshots();
    Json(json!({ "configs": cfg.devices, "snapshots": snaps })).into_response()
}

async fn upsert_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(cfg): Json<DeviceConfig>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.manager.upsert_device(cfg).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn delete_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(num): Path<u32>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.manager.remove_device(num).await {
        Ok(existed) => (StatusCode::OK, Json(json!({ "ok": true, "removed": existed }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn discover_now(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let found = state.manager.run_discovery_once().await;
    Json(json!({ "ok": true, "discovered": found })).into_response()
}

async fn list_ports() -> impl IntoResponse {
    let ports = openkkm_transport::list_serial_ports();
    Json(json!({ "ports": ports }))
}

async fn list_history(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let records = state.manager.recent_commands(50);
    Json(json!({ "records": records })).into_response()
}

#[derive(serde::Deserialize)]
struct LogsQuery {
    file: Option<String>,
    filter: Option<String>,
    limit: Option<usize>,
}

async fn get_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LogsQuery>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let snap = state.manager.audit().read_snapshot(
        q.file.as_deref(),
        q.filter.as_deref().unwrap_or("all"),
        q.limit.unwrap_or(300),
    );
    Json(snap).into_response()
}

async fn download_log_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(file): Path<String>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.manager.audit().read_file_bytes(&file) {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{file}\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn open_logs_folder(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.manager.audit().open_folder() {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn get_diagnostics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let report = crate::diagnostics::run_diagnostics(&state.manager).await;
    Json(report).into_response()
}

async fn fix_diagnostics(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<crate::diagnostics::DiagnosticFixRequest>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let res = crate::diagnostics::apply_diagnostic_fix(&state.manager, req).await;
    Json(res).into_response()
}

#[derive(serde::Deserialize)]
struct TelemetryToggleBody {
    enabled: bool,
}

async fn get_telemetry(State(state): State<AppState>) -> impl IntoResponse {
    let tel = state.manager.telemetry();
    Json(json!({
        "enabled": tel.is_enabled(),
        "endpoint": tel.endpoint(),
        "instance_id": tel.instance_id(),
    }))
}

async fn set_telemetry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TelemetryToggleBody>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.manager.set_telemetry_enabled(body.enabled).await {
        Ok(()) => Json(json!({ "ok": true, "enabled": body.enabled })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn get_autostart() -> impl IntoResponse {
    Json(crate::autostart::check_autostart())
}

async fn set_autostart(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TelemetryToggleBody>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.manager.set_autostart_enabled(body.enabled).await {
        Ok(st) => Json(json!({ "ok": true, "status": st })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn update_status(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.updater.status().await)
}

#[derive(serde::Deserialize)]
struct UpdateConfigBody {
    auto_apply: bool,
    auto_apply_only_when_shift_closed: Option<bool>,
    check_interval_hours: Option<u64>,
}

async fn update_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<UpdateConfigBody>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut cfg = state.updater.config_snapshot().await;
    cfg.auto_apply = body.auto_apply;
    if let Some(only_closed) = body.auto_apply_only_when_shift_closed {
        cfg.auto_apply_only_when_shift_closed = only_closed;
    }
    if let Some(hours) = body.check_interval_hours {
        cfg.check_interval_hours = hours.clamp(1, 168);
    }
    state.updater.update_config(cfg.clone()).await;
    match state.manager.update_updater_config(cfg).await {
        Ok(()) => Json(json!({ "ok": true, "status": state.updater.status().await })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Real-time Server-Sent Events (SSE) stream of barcode scans, device status changes, and updates.
async fn events_sse_stream(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.manager.subscribe_events();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let payload = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
                    return Some((Ok(Event::default().event("openkkm").data(payload)), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping"))
}

async fn update_check(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(state.updater.check_now().await).into_response()
}

async fn update_apply(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.updater.apply_update().await {
        Ok(st) => {
            let restarting = st.staged_restart_required && state.shutdown_tx.is_some();
            if restarting {
                if let Some(tx) = state.shutdown_tx.clone() {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        let _ = tx.send(true);
                    });
                }
            }
            let message = if restarting {
                "Обновление установлено — перезапускаем OpenKKM…"
            } else if st.staged_restart_required {
                "Обновление установлено на диск — перезапустите OpenKKM"
            } else {
                "Уже установлена актуальная версия"
            };
            Json(json!({
                "ok": true,
                "restarting": restarting,
                "message": message,
                "status": st
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn graceful_shutdown_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    // Allow same-machine takeover requests (from a newly launched OpenKKM executable)
    // or authenticated admin requests; reject cross-origin browser calls.
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let is_takeover = headers
        .get("x-openkkm-takeover")
        .and_then(|v| v.to_str().ok())
        == Some("1");
    if !is_takeover && !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(tx) = state.shutdown_tx.clone() {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = tx.send(true);
        });
        Json(json!({ "ok": true, "message": "Останавливаем OpenKKM…" })).into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "Перезапуск недоступен в этом режиме" })),
        )
            .into_response()
    }
}

async fn list_alerts(State(state): State<AppState>) -> impl IntoResponse {
    Json(json!({ "alerts": state.manager.ofd_fn_alerts() }))
}

async fn get_permit_regim(State(state): State<AppState>) -> impl IntoResponse {
    let mut cfg = state.manager.permit_regim_config().await;
    // Mask stored API key & LM password partially in GET responses
    let has_key = cfg.api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
    if has_key {
        cfg.api_key = Some("••••••••".to_string());
    }
    let has_lm_pass = !cfg.lm_chz_password.is_empty();
    if has_lm_pass {
        cfg.lm_chz_password = "••••••••".to_string();
    }
    Json(json!({ "config": cfg, "has_api_key": has_key, "has_lm_password": has_lm_pass }))
}

#[derive(serde::Deserialize)]
struct PermitRegimUpdateBody {
    enabled: bool,
    sandbox: bool,
    api_key: Option<String>,
    local_module_url: Option<String>,
    lm_chz_enabled: Option<bool>,
    lm_chz_url: Option<String>,
    lm_chz_user: Option<String>,
    lm_chz_password: Option<String>,
    timeout_ms: Option<u64>,
}

async fn set_permit_regim(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PermitRegimUpdateBody>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let current = state.manager.permit_regim_config().await;
    let api_key = match body.api_key {
        Some(ref k) if k == "••••••••" => current.api_key,
        Some(k) if !k.trim().is_empty() => Some(k.trim().to_string()),
        _ => None,
    };
    let lm_chz_password = match body.lm_chz_password {
        Some(ref p) if p == "••••••••" => current.lm_chz_password,
        Some(p) => p,
        None => current.lm_chz_password,
    };
    let next = openkkm_core::config::PermitRegimConfig {
        enabled: body.enabled,
        sandbox: body.sandbox,
        api_key,
        local_module_url: body
            .local_module_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        lm_chz_enabled: body.lm_chz_enabled.unwrap_or(current.lm_chz_enabled),
        lm_chz_url: body
            .lm_chz_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(current.lm_chz_url),
        lm_chz_user: body
            .lm_chz_user
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(current.lm_chz_user),
        lm_chz_password,
        timeout_ms: body.timeout_ms.unwrap_or(current.timeout_ms).clamp(500, 10000),
    };
    match state.manager.update_permit_regim(next).await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn init_lm_chz_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.manager.init_lm_chz().await {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn get_security(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.manager.config_snapshot().await;
    Json(json!({
        "auth_user": cfg.server.auth_user,
        "has_password": !cfg.server.auth_password.is_empty(),
        "allowed_origins": cfg.server.allowed_origins,
        "https_port": cfg.server.https_port,
        "tls_cert_path": cfg.server.tls_cert_path,
    }))
}

#[derive(serde::Deserialize)]
struct SecurityUpdateBody {
    auth_user: String,
    auth_password: Option<String>,
    allowed_origins: Vec<String>,
    https_port: Option<u16>,
}

async fn set_security(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SecurityUpdateBody>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let current = state.manager.config_snapshot().await;
    let pass = match body.auth_password {
        Some(ref p) if p == "••••••••" => current.server.auth_password,
        Some(p) => p,
        None => current.server.auth_password,
    };
    let origins: Vec<String> = body
        .allowed_origins
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    match state
        .manager
        .update_security(body.auth_user.trim().to_string(), pass, origins, body.https_port)
        .await
    {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn get_shortcuts() -> impl IntoResponse {
    let st = tokio::task::spawn_blocking(crate::autostart::check_shortcuts)
        .await
        .unwrap_or_else(|_| crate::autostart::check_shortcuts());
    Json(st)
}

async fn create_shortcuts(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let res = tokio::task::spawn_blocking(crate::autostart::ensure_desktop_shortcuts).await;
    match res {
        Ok(Ok(st)) => Json(json!({ "ok": true, "status": st })).into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct TlsInstallBody {
    https_port: Option<u16>,
}

async fn install_tls_cert(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TlsInstallBody>,
) -> Response {
    if !state.check_basic_auth(&headers).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let port = body.https_port.unwrap_or(5894);
    match state.manager.install_trusted_https_cert(port).await {
        Ok(res) => Json(json!({ "ok": true, "result": res })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_execute_request;

    #[test]
    fn parses_forgiving_third_party_execute_json() {
        let raw = "\u{feff}{\
            \"Command\": \"RegisterCheck\",\
            \"NumDevice\": null,\
            \"IsFiscalCheck\": \"true\",\
            \"TypeCheck\": \"0\",\
            \"Timeout\": -1,\
            \"ElectronicPayment\": \"450,50\",\
            \"CheckStrings\": [\
                {\
                    \"Register\": {\
                        \"Name\": \"Аренда корта\",\
                        \"Quantity\": \"1,5\",\
                        \"Price\": \"300.00\",\
                        \"Amount\": null,\
                        \"Tax\": \"20\",\
                        \"SignMethodCalculation\": 4.0,\
                        \"SignCalculationObject\": \"4\"\
                    }\
                }\
            ]\
        }";
        let req = parse_execute_request(raw);
        assert!(req.is_ok(), "unexpected error: {:?}", req.err());
        if let Ok(r) = req {
            assert_eq!(r.command, "RegisterCheck");
            assert_eq!(r.num_device, 0);
            assert_eq!(r.is_fiscal_check, Some(true));
            assert_eq!(r.type_check, Some(0));
            assert_eq!(r.timeout, Some(0));
            assert_eq!(r.electronic_payment, Some(450.5));
            let reg = r
                .check_strings
                .as_ref()
                .and_then(|v| v.first())
                .and_then(|c| c.register.as_ref());
            assert!(reg.is_some());
            if let Some(item) = reg {
                assert_eq!(item.quantity, 1.5);
                assert_eq!(item.price, 300.0);
                assert_eq!(item.amount, 0.0);
                assert_eq!(item.tax, Some(20));
                assert_eq!(item.sign_method_calculation, Some(4));
                assert_eq!(item.sign_calculation_object, Some(4));
            }
        }
    }
}
