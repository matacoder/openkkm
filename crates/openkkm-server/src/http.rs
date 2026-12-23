use crate::manager::{DeviceManager, WizardDeviceCandidate};
use crate::swagger::{openapi_spec, SWAGGER_HTML};
use crate::ui::INDEX_HTML;
use crate::updater::AutoUpdater;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use openkkm_core::api::{CommandRequest, CommandResponse, ExecuteStatus};
use openkkm_core::config::DeviceConfig;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tower_http::cors::{Any, CorsLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

#[derive(Clone)]
pub struct AppState {
    pub manager: Arc<DeviceManager>,
    pub updater: Arc<AutoUpdater>,
    pub auth_user: String,
    pub auth_password: String,
}

impl AppState {
    fn check_basic_auth(&self, headers: &HeaderMap) -> bool {
        if self.auth_user.is_empty() && self.auth_password.is_empty() {
            return true;
        }
        let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let Some(b64) = auth.strip_prefix("Basic ") else {
            return false;
        };
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else {
            return false;
        };
        let Ok(pair) = String::from_utf8(decoded) else {
            return false;
        };
        pair == format!("{}:{}", self.auth_user, self.auth_password)
    }
}

pub fn build_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::ACCEPT,
        ]);

    Router::new()
        .route("/", get(ui_index))
        .route("/setup", get(ui_index))
        .route("/swagger", get(swagger_ui))
        .route("/openapi.json", get(swagger_json))
        .route("/Execute", post(execute_handler))
        .route("/execute", post(execute_handler))
        .route("/health", get(health_handler))
        .route("/api/devices", get(list_devices).post(upsert_device))
        .route("/api/devices/{num}", delete(delete_device))
        .route("/api/discover", post(discover_now))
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
        .route("/api/telemetry", get(get_telemetry).post(set_telemetry))
        .route("/api/autostart", get(get_autostart).post(set_autostart))
        .route("/api/update/status", get(update_status))
        .route("/api/update/check", post(update_check))
        .route("/api/update/apply", post(update_apply))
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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

async fn execute_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !state.check_basic_auth(&headers) {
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

    let req: CommandRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::OK,
                Json(CommandResponse::error(
                    "",
                    "",
                    0,
                    ExecuteStatus::Error,
                    format!("Некорректный JSON команды: {e}"),
                )),
            )
                .into_response();
        }
    };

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
    }))
}

async fn list_devices(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let records = state.manager.recent_commands(50);
    Json(json!({ "records": records })).into_response()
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
    if !state.check_basic_auth(&headers) {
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
    if !state.check_basic_auth(&headers) {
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

async fn update_check(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(state.updater.check_now().await).into_response()
}

async fn update_apply(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.check_basic_auth(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.updater.apply_update().await {
        Ok(st) => Json(json!({ "ok": true, "status": st })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}
