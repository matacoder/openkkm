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
use openkkm_core::config::{AppConfig, DeviceConfig};
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;

/// Предельное время обработки HTTP-запроса, кроме `/Execute`, с.
const API_HTTP_TIMEOUT_SECS: u64 = 330;
/// Предельное время обработки HTTP-запроса `/Execute`, с: больше предельного времени ответа
/// менеджера (`EXECUTE_RESPONSE_DEADLINE_SECS`), который сам отвечает «выполняется».
pub const EXECUTE_HTTP_TIMEOUT_SECS: u64 = crate::manager::EXECUTE_RESPONSE_DEADLINE_SECS + 30;
/// Запас ожидания ответа менеджера в обработчике `/Execute` сверх его предельного времени.
const EXECUTE_HANDLER_MARGIN: Duration = Duration::from_secs(15);

fn is_execute_path(path: &str) -> bool {
    matches!(
        path,
        "/Execute" | "/execute" | "/Execute/sync" | "/Execute/async"
    )
}

/// Предельное время обработки запроса по пути: `/Execute` ждёт столько, сколько может
/// выполняться команда (до `MAX_COMMAND_TIMEOUT_SECS`), остальные — `API_HTTP_TIMEOUT_SECS`.
pub fn request_timeout(path: &str) -> Duration {
    Duration::from_secs(if is_execute_path(path) {
        EXECUTE_HTTP_TIMEOUT_SECS
    } else {
        API_HTTP_TIMEOUT_SECS
    })
}

async fn request_timeout_layer(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let limit = request_timeout(request.uri().path());
    match tokio::time::timeout(limit, next.run(request)).await {
        Ok(resp) => resp,
        Err(_) => (
            StatusCode::REQUEST_TIMEOUT,
            "Превышено время обработки запроса",
        )
            .into_response(),
    }
}

#[derive(Clone)]
pub struct AppState {
    pub manager: Arc<DeviceManager>,
    pub updater: Arc<AutoUpdater>,
    pub auth_user: String,
    pub auth_password: String,
    pub shutdown_tx: Option<watch::Sender<bool>>,
}

// ---------------------------------------------------------------------------
// Защита HTTP API: Origin, Host (DNS rebinding), CSRF-токен Web UI, Basic Auth.
//
// Политика (совместима с учётными системами, которые шлют `POST /Execute`):
// * запросы БЕЗ заголовка `Origin` (нативные клиенты 1С, curl, службы) не
//   ограничиваются по источнику — браузер всегда добавляет `Origin` к
//   кросс-доменным и POST-запросам, поэтому подделать «нативный» запрос со
//   страницы нельзя;
// * при пустом списке веб-кассам разрешены любые источники HTTP(S). При
//   непустом — локальные страницы, сам сервер и источники из списка.
//   Расширение OpenKKM передаёт ровно один источник страницы для проверки;
// * для /api/* и страниц с CSRF-токеном CORS доступен только локальным
//   источникам и страницам самого сервера, независимо от списка;
// * `Host` проверяется против DNS rebinding: IP-адреса не перепривязываются,
//   поэтому допустимы всегда (при bind на loopback — только loopback-адреса);
//   доменные имена — `localhost`, `*.localhost`, хосты из `allowed_origins`,
//   а при bind на 0.0.0.0/LAN — ещё имя компьютера или любое имя, если задан
//   пароль Basic Auth (страница злоумышленника не знает пароля);
// * для всех запросов к `/api/*` с Origin действует та же строгая проверка,
//   а для изменений дополнительно требуется заголовок
//   `X-OpenKKM-CSRF`, значение которого встроено в страницу Web UI.
// ---------------------------------------------------------------------------

/// Заголовок CSRF-токена Web UI.
pub const CSRF_HEADER: &str = "x-openkkm-csrf";

/// Случайный CSRF-токен процесса (UUID v4 берёт энтропию из ОС).
pub fn csrf_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| {
        format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        )
    })
}

/// Сравнение за постоянное время (зависит только от длины входных данных).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Проверка пары логин/пароль из заголовка `Authorization: Basic …`
/// за постоянное время и без выделения памяти под эталонную строку.
pub fn basic_auth_matches(header_value: Option<&str>, user: &str, pass: &str) -> bool {
    let Some(auth) = header_value else {
        return false;
    };
    let Some((scheme, b64)) = auth.trim().split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("Basic") {
        return false;
    }
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else {
        return false;
    };
    let Some(pos) = decoded.iter().position(|&b| b == b':') else {
        return false;
    };
    let (u, p) = (&decoded[..pos], &decoded[pos + 1..]);
    // `&` вместо `&&`, чтобы время не зависело от того, какая часть не совпала.
    constant_time_eq(u, user.as_bytes()) & constant_time_eq(p, pass.as_bytes())
}

/// Разбирает `scheme://host[:port]` (без пути). Возвращает (схему, хост в нижнем регистре).
fn origin_scheme_host(origin: &str) -> Option<(&str, String)> {
    let (scheme, rest) = origin.split_once("://")?;
    if rest.is_empty() || rest.contains(['/', '@', '?', '#', ' ']) {
        return None;
    }
    let authority = rest.parse::<axum::http::uri::Authority>().ok()?;
    // Authority допускает пустой хост и не проверяет числовой диапазон порта.
    let host = authority.host();
    if host.is_empty() || (rest != host && authority.port_u16().is_none()) {
        return None;
    }
    Some((scheme, host.to_ascii_lowercase()))
}

/// Проверяет источник расширения без пути, порта и учётных данных.
pub fn is_browser_extension_origin(origin: &str) -> bool {
    let Some((scheme, id)) = origin.split_once("://") else {
        return false;
    };
    if scheme.eq_ignore_ascii_case("chrome-extension") {
        return id.len() == 32
            && id
                .bytes()
                .all(|b| matches!(b.to_ascii_lowercase(), b'a'..=b'p'));
    }
    scheme.eq_ignore_ascii_case("moz-extension")
        && id.len() == 36
        && uuid::Uuid::parse_str(id).is_ok()
}

fn audit_origin(origin: &str) -> String {
    let authority = origin.trim().split_once("://").and_then(|(scheme, rest)| {
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "chrome-extension" | "moz-extension"
        ) {
            return None;
        }
        let host = rest.split(['/', '?', '#']).next()?;
        origin_scheme_host(&format!("{scheme}://{host}"))
            .map(|(_, host)| format!("{scheme}://{host}"))
    });
    authority
        .as_deref()
        .unwrap_or("—")
        .chars()
        .take(120)
        .collect()
}

fn is_http_origin(origin: &str) -> bool {
    origin_scheme_host(origin).is_some_and(|(scheme, _)| scheme == "http" || scheme == "https")
}

/// Локальный источник: `http(s)://localhost|127.0.0.1|[::1]` на любом порту.
pub fn is_local_origin(origin: &str) -> bool {
    match origin_scheme_host(origin) {
        Some((scheme, host)) if scheme == "http" || scheme == "https" => {
            matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
        }
        _ => false,
    }
}

fn normalize_origin(o: &str) -> &str {
    o.trim().trim_end_matches('/')
}

/// Origin совпадает с адресом самого сервера (страница Web UI, открытая по IP/имени в LAN).
pub fn is_same_origin(origin: &str, host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    origin.split_once("://").is_some_and(|(scheme, rest)| {
        (scheme == "http" || scheme == "https") && rest.eq_ignore_ascii_case(host.trim())
    })
}

/// Разрешён ли браузерный источник для `/Execute` и CORS.
pub fn origin_allowed(origin: &str, host: Option<&str>, allowed_origins: &[String]) -> bool {
    let origin = origin.trim();
    if allowed_origins.is_empty() {
        return is_http_origin(origin)
            || is_browser_extension_origin(origin)
            || origin.eq_ignore_ascii_case(&crate::browsers::extension_origin());
    }
    is_local_origin(origin)
        || is_same_origin(origin, host)
        || origin.eq_ignore_ascii_case(&crate::browsers::extension_origin())
        || allowed_origins
            .iter()
            .any(|o| normalize_origin(o).eq_ignore_ascii_case(origin))
}

fn admin_path(path: &str) -> bool {
    path.starts_with("/api/") || matches!(path, "/" | "/setup" | "/swagger")
}

/// Разрешён ли источник для админских запросов `/api/*`.
pub fn admin_origin_allowed(origin: &str, host: Option<&str>) -> bool {
    is_local_origin(origin.trim()) || is_same_origin(origin.trim(), host)
}

fn bind_is_loopback(bind_addr: &str) -> bool {
    let b = crate::service::normalize_bind_host(bind_addr);
    b.eq_ignore_ascii_case("localhost")
        || b.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn machine_hostname() -> Option<String> {
    let from_env = ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()));
    let name = from_env.or_else(|| {
        std::fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })?;
    Some(name.trim().to_ascii_lowercase())
}

/// Проверка заголовка `Host` против DNS rebinding.
pub fn host_allowed(
    host_header: Option<&str>,
    bind_addr: &str,
    allowed_origins: &[String],
    password_set: bool,
) -> bool {
    // HTTP/1.0-клиенты без Host не являются браузерами — rebinding невозможен.
    let Some(raw) = host_header.map(str::trim).filter(|h| !h.is_empty()) else {
        return true;
    };
    let Ok(authority) = raw.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    let host = authority.host().to_ascii_lowercase();
    let loopback_bind = bind_is_loopback(bind_addr);
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        // IP-адрес нельзя перепривязать через DNS.
        return !loopback_bind || ip.is_loopback();
    }
    let host = host.trim_end_matches('.');
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    if allowed_origins
        .iter()
        .filter_map(|o| origin_scheme_host(normalize_origin(o)))
        .any(|(_, h)| h == host)
    {
        return true;
    }
    if loopback_bind {
        return false;
    }
    if password_set {
        return true;
    }
    machine_hostname().is_some_and(|name| {
        let domain = std::env::var("USERDNSDOMAIN").ok();
        host_is_this_machine(host, &name, domain.as_deref())
    })
}

/// Имя хоста указывает на этот компьютер: точное имя, `имя.local` или полное доменное имя
/// (`имя.домен`, если домен известен, либо имя из `/etc/hostname`, если оно уже полное).
/// Произвольный домен с тем же первым сегментом (`pc1.evil.com`) не доверяется — иначе
/// DNS rebinding через такой домен прошёл бы проверку Host и Origin.
pub fn host_is_this_machine(host: &str, machine_name: &str, dns_domain: Option<&str>) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let name = machine_name
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() || name.is_empty() {
        return false;
    }
    let short = name.split('.').next().unwrap_or(&name).to_owned();
    let mut accepted = vec![name.clone(), short.clone(), format!("{short}.local")];
    if let Some(domain) = dns_domain
        .map(|d| d.trim().trim_matches('.').to_ascii_lowercase())
        .filter(|d| !d.is_empty())
    {
        accepted.push(format!("{short}.{domain}"));
    }
    accepted.contains(&host)
}

fn is_mutating(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// Итог проверки запроса до Basic Auth.
#[derive(Debug, PartialEq, Eq)]
pub enum RequestGuard {
    Allowed,
    BadHost,
    BadOrigin,
    /// Запрос от расширения OpenKKM без исходной страницы или со страницы, которой нет
    /// в текущем списке разрешённых источников.
    BadPageOrigin,
    BadCsrf,
}

/// Заголовок, в котором расширение OpenKKM передаёт источник страницы (`sender.origin`).
/// Список страниц, вшитый в расширение при установке, мог устареть: сервер сверяет
/// страницу с текущим `allowed_origins`.
pub const PAGE_ORIGIN_HEADER: &str = "x-openkkm-page-origin";

fn extension_page_origin_allowed(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    let mut values = headers.get_all(PAGE_ORIGIN_HEADER).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    let Ok(page) = value.to_str() else {
        return false;
    };
    if allowed_origins.is_empty() {
        return is_http_origin(page)
            || page.eq_ignore_ascii_case(&crate::browsers::extension_origin());
    }
    let page = page.trim();
    is_local_origin(page)
        || page.eq_ignore_ascii_case(&crate::browsers::extension_origin())
        || allowed_origins
            .iter()
            .any(|o| normalize_origin(o).eq_ignore_ascii_case(page))
}

/// Проверка Host/Origin/CSRF (без Basic Auth) — вынесена для тестов.
pub fn guard_request(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    bind_addr: &str,
    allowed_origins: &[String],
    password_set: bool,
) -> RequestGuard {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if !host_allowed(host, bind_addr, allowed_origins, password_set) {
        return RequestGuard::BadHost;
    }
    let mut origins = headers.get_all(header::ORIGIN).iter().peekable();
    let has_origin = origins.peek().is_some();
    for value in origins {
        let Ok(origin) = value.to_str() else {
            return RequestGuard::BadOrigin;
        };
        if admin_path(path) && *method != Method::OPTIONS {
            if !admin_origin_allowed(origin, host) {
                return RequestGuard::BadOrigin;
            }
            continue;
        }
        if !origin_allowed(origin, host, allowed_origins) {
            return RequestGuard::BadOrigin;
        }
        if *method != Method::OPTIONS
            && origin
                .trim()
                .eq_ignore_ascii_case(&crate::browsers::extension_origin())
            && !extension_page_origin_allowed(headers, allowed_origins)
        {
            return RequestGuard::BadPageOrigin;
        }
    }
    if has_origin && path.starts_with("/api/") && is_mutating(method) {
        let ok = headers
            .get(CSRF_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| constant_time_eq(t.trim().as_bytes(), csrf_token().as_bytes()));
        if !ok {
            return RequestGuard::BadCsrf;
        }
    }
    RequestGuard::Allowed
}

/// Встраивает CSRF-токен в HTML страницы (мета-тег читает `apiFetch`).
pub fn with_csrf_meta(html: &str) -> String {
    html.replacen(
        "<head>",
        &format!(
            "<head>\n<meta name=\"openkkm-csrf\" content=\"{}\" />",
            csrf_token()
        ),
        1,
    )
}

/// Заголовки безопасности для всех ответов (запрет встраивания во фреймы, MIME-sniffing).
async fn security_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut resp = next.run(request).await;
    let h = resp.headers_mut();
    h.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static("frame-ancestors 'none'"),
    );
    h.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    resp
}

fn reject(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(CommandResponse::error(
            "",
            "",
            0,
            ExecuteStatus::Error,
            message,
        )),
    )
        .into_response()
}

/// HTTP 401. `WWW-Authenticate: Basic` — только при включённой авторизации: без пароля
/// (отказ по Origin) браузер иначе показал бы окно ввода пароля, который не поможет.
fn reject_unauthorized(message: &str, basic_challenge: bool) -> Response {
    let mut resp = reject(StatusCode::UNAUTHORIZED, message);
    if basic_challenge {
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Basic realm=\"OpenKKM\""),
        );
    }
    resp
}

impl AppState {
    async fn effective_credentials(&self) -> (String, String, String, Vec<String>) {
        let cfg = self.manager.config_snapshot().await;
        let (user, pass) = if self.uses_startup_credentials(&cfg) {
            (self.auth_user.clone(), self.auth_password.clone())
        } else {
            (cfg.server.auth_user, cfg.server.auth_password)
        };
        (user, pass, cfg.server.bind_addr, cfg.server.allowed_origins)
    }

    /// Действует ли стартовая пара `AppState` вместо пары конфигурации.
    ///
    /// Приоритет: пара из конфигурации, если она задана или сохранена через Web UI в этом
    /// сеансе (в том числе явно пустая — тогда авторизация отключена, как показывает UI);
    /// иначе — стартовая пара. Пара всегда берётся целиком из одного источника.
    fn uses_startup_credentials(&self, cfg: &AppConfig) -> bool {
        cfg.server.auth_user.is_empty()
            && cfg.server.auth_password.is_empty()
            && !self.manager.security_updated_at_runtime()
            && !(self.auth_user.is_empty() && self.auth_password.is_empty())
    }
}

async fn authorize(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let (user, pass, bind_addr, allowed_origins) = state.effective_credentials().await;
    let auth_enabled = !(user.is_empty() && pass.is_empty());
    let guard = guard_request(
        request.method(),
        request.uri().path(),
        request.headers(),
        &bind_addr,
        &allowed_origins,
        !pass.is_empty(),
    );
    match guard {
        RequestGuard::Allowed => {}
        RequestGuard::BadHost => {
            state.manager.audit().log_system(
                "WARN",
                "Запрос отклонён: недопустимый заголовок Host (защита от DNS rebinding)",
            );
            return reject(
                StatusCode::FORBIDDEN,
                "Недопустимый заголовок Host. Откройте OpenKKM по адресу localhost/IP или добавьте домен в разрешённые источники",
            );
        }
        RequestGuard::BadOrigin => {
            let telemetry = state.manager.telemetry();
            let origin = audit_origin(
                request
                    .headers()
                    .get(header::ORIGIN)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default(),
            );
            if telemetry.is_verbose() {
                telemetry.record_verbose_command(
                    "Other",
                    "Other",
                    0,
                    "BadOrigin",
                    format!(
                        "Отклонён Origin={} path={} method={}",
                        origin,
                        request.uri().path(),
                        request.method()
                    ),
                );
            }
            state.manager.audit().log_system(
                "WARN",
                &format!(
                    "Запрос отклонён: источник (Origin) «{origin}» не входит в список разрешённых"
                ),
            );
            return reject_unauthorized("Ошибка авторизации или недопустимый Origin", auth_enabled);
        }
        RequestGuard::BadPageOrigin => {
            state.manager.audit().log_system(
                "WARN",
                "Запрос расширения OpenKKM отклонён: страница не входит в список разрешённых источников",
            );
            return reject_unauthorized(
                "Страница не входит в список разрешённых источников OpenKKM. Добавьте её в настройках \
                 безопасности; если расширение установлено старой версией — переустановите его \
                 в разделе «Браузеры»",
                auth_enabled,
            );
        }
        RequestGuard::BadCsrf => {
            state.manager.audit().log_system(
                "WARN",
                "Запрос отклонён: отсутствует или неверен CSRF-токен Web UI",
            );
            return reject(
                StatusCode::FORBIDDEN,
                "Неверный CSRF-токен. Обновите страницу настроек OpenKKM",
            );
        }
    }
    // Захват порта новым экземпляром: вместо Basic Auth — только токен захвата этого
    // экземпляра, только `POST /api/shutdown`, только с этой же машины и не из браузера.
    if let Some(presented) = request.headers().get(crate::service::TAKEOVER_HEADER) {
        let from_loopback = request
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .is_some_and(|c| c.0.ip().to_canonical().is_loopback());
        let accepted = request.uri().path() == "/api/shutdown"
            && *request.method() == Method::POST
            && !request.headers().contains_key(header::ORIGIN)
            && from_loopback
            && presented
                .to_str()
                .is_ok_and(|t| state.manager.takeover_token_matches(t));
        if !accepted {
            state.manager.audit().log_system(
                "WARN",
                "Запрос захвата порта отклонён: неверный токен, не POST /api/shutdown или не с этой машины",
            );
            return reject(StatusCode::FORBIDDEN, "Захват порта отклонён");
        }
        return next.run(request).await;
    }
    let auth_ok = !auth_enabled
        || basic_auth_matches(
            request
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            &user,
            &pass,
        );
    if !auth_ok {
        state.manager.audit().log_system(
            "WARN",
            "Запрос отклонён при проверке авторизации или Origin",
        );
        return reject_unauthorized("Ошибка авторизации или недопустимый Origin", true);
    }
    let extension_post = request.method() == Method::POST
        && matches!(
            request.uri().path(),
            "/Execute" | "/execute" | "/Execute/sync" | "/Execute/async"
        )
        && request
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|o| is_browser_extension_origin(o.trim()));
    let mut response = next.run(request).await;
    if extension_post {
        response.headers_mut().insert(
            "access-control-allow-private-network",
            axum::http::HeaderValue::from_static("true"),
        );
    }
    response
}

pub fn build_router(state: AppState) -> Router {
    // Настройки автообновления, сохранённые любой страницей, применяются к этому экземпляру.
    state.manager.attach_updater(state.updater.clone());
    let cors_mgr = state.manager.clone();
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::async_predicate(
            move |origin: header::HeaderValue, parts: &axum::http::request::Parts| {
                let path = parts.uri.path();
                let admin = admin_path(path);
                let mgr = cors_mgr.clone();
                let host = parts
                    .headers
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                async move {
                    let Ok(origin) = origin.to_str() else {
                        return false;
                    };
                    if admin {
                        return admin_origin_allowed(origin, host.as_deref());
                    }
                    let cfg = mgr.config_snapshot().await;
                    origin_allowed(origin, host.as_deref(), &cfg.server.allowed_origins)
                }
            },
        ))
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
        .route("/Execute/async", post(execute_handler))
        .route("/api/devices", get(list_devices).post(upsert_device))
        .route("/api/devices/{num}", delete(delete_device))
        .route(
            "/api/devices/{num}/restart-link",
            post(restart_terminal_link),
        )
        .route("/api/discover", post(discover_now))
        .route("/api/diagnostics", get(get_diagnostics))
        .route("/api/diagnostics/fix", post(fix_diagnostics))
        .route("/api/diag/archive", get(diag_archive_handler))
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
        .route(
            "/api/permit-regim",
            get(get_permit_regim).post(set_permit_regim),
        )
        .route("/api/permit-regim/init-lm", post(init_lm_chz_handler))
        .route("/api/security", get(get_security).post(set_security))
        .route("/api/tls/install-cert", post(install_tls_cert))
        .route("/api/telemetry/diag-now", post(diag_now))
        .route("/api/telemetry", get(get_telemetry).post(set_telemetry))
        .route("/sbp-display", get(sbp_display))
        .route("/api/sbp", get(get_sbp).post(set_sbp))
        .route("/api/sbp/active", get(active_sbp))
        .route("/api/sbp/emulator/{qr_id}/pay", post(pay_emulator))
        .route("/api/sbp/emulator/{qr_id}/cancel", post(cancel_emulator))
        .route("/api/fleet", get(get_fleet).post(set_fleet))
        .route("/api/fleet/test", post(test_fleet))
        .route("/api/autostart", get(get_autostart).post(set_autostart))
        .route("/api/shortcuts", get(get_shortcuts).post(create_shortcuts))
        .route("/api/update/status", get(update_status))
        .route("/api/update/config", post(update_config))
        .route("/api/update/check", post(update_check))
        .route("/api/update/apply", post(update_apply))
        .route("/api/shutdown", post(graceful_shutdown_handler))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authorize,
        ))
        .route("/health", get(health_handler))
        .layer(cors)
        .layer(axum::middleware::from_fn(security_headers))
        .layer(TraceLayer::new_for_http())
        .layer(axum::middleware::from_fn(request_timeout_layer))
        .with_state(state)
}

fn html_with_csrf(html: &str) -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Html(with_csrf_meta(html)),
    )
        .into_response()
}

async fn ui_index() -> Response {
    html_with_csrf(INDEX_HTML)
}

async fn swagger_ui() -> Response {
    html_with_csrf(SWAGGER_HTML)
}

async fn swagger_json(State(state): State<AppState>) -> Response {
    let port = state.manager.config_snapshot().await.server.port;
    match openapi_spec(port) {
        Ok(spec) => Json(spec).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Встроенная спецификация повреждена: {e}"),
        )
            .into_response(),
    }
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

async fn install_browsers(State(state): State<AppState>) -> Response {
    let cfg = state.manager.config_snapshot().await;
    match crate::browsers::install_browser_integration_with_origins(
        cfg.server.port,
        &cfg.server.allowed_origins,
    ) {
        Ok(st) => Json(json!({ "ok": true, "status": st })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn open_browser_folder(State(_): State<AppState>) -> Response {
    match crate::browsers::open_extension_folder() {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn open_browser_page(State(_): State<AppState>, Path(id): Path<String>) -> Response {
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
    // Автозапуск — фактическое состояние ОС (флаг конфигурации может с ним расходиться,
    // например юнит systemd включён установщиком). Не удалось прочитать — флаг конфигурации.
    let mgr = Arc::clone(&state.manager);
    let auto_start = match tokio::task::spawn_blocking(move || mgr.autostart_actual()).await {
        Ok(Ok(enabled)) => enabled,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "Не удалось определить состояние автозапуска");
            cfg.server.auto_start
        }
        Err(e) => {
            tracing::warn!(error = %e, "Проверка автозапуска прервана");
            cfg.server.auto_start
        }
    };
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "port": cfg.server.port,
        "onboarding_completed": cfg.server.onboarding_completed,
        "auto_start": auto_start,
        "updater_enabled": cfg.updater.enabled,
        "telemetry_enabled": state.manager.telemetry().is_enabled(),
    }))
}

async fn wizard_scan(State(state): State<AppState>) -> Response {
    let mut candidates = state.manager.scan_wizard_candidates().await;
    for c in &mut candidates {
        mask_device_secrets(std::slice::from_mut(&mut c.config));
    }
    Json(json!({ "ok": true, "candidates": candidates })).into_response()
}

#[derive(serde::Deserialize)]
struct WizardApplyDevicesBody {
    devices: Vec<WizardDeviceCandidate>,
}

async fn wizard_apply_devices(
    State(state): State<AppState>,
    Json(mut body): Json<WizardApplyDevicesBody>,
) -> Response {
    let current = state.manager.config_snapshot().await;
    for c in &mut body.devices {
        if let Err(e) = restore_device_secrets(&mut c.config, &current.devices) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": e })),
            )
                .into_response();
        }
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
    Json(body): Json<WizardApplySystemBody>,
) -> Response {
    match state
        .manager
        .apply_wizard_system(
            body.auto_start,
            body.updater_enabled,
            body.telemetry_enabled,
        )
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

async fn wizard_complete(State(state): State<AppState>) -> Response {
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
        "DigitalRuble",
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
        "IsInternet",
        "Detailed",
        "PayByProcessing",
        "PrintSlipAfterCheck",
        "PrintSlipForCashier",
        "OnSBP",
        "Active",
        "OnOff",
        "EndPage",
        "AcceptOnBad",
        "DistanceSale",
        "DigitalCurrency",
        "ContainsSerialNumber",
        "WaitForResult",
        "Print",
        "PrintInHeader",
        "Sound",
    ];

    let timeout = UNSIGNED_CLAMP_FIELDS.contains(&key);
    if timeout || INT_FIELDS.contains(&key) || (key == "TaxVariant" && v.is_number()) {
        let raw = v
            .as_str()
            .map(|s| s.trim().replace(',', "."))
            .unwrap_or_else(|| v.to_string());
        let integer = match raw.split_once('.') {
            Some((whole, fraction))
                if !fraction.is_empty() && fraction.bytes().all(|b| b == b'0') =>
            {
                whole
            }
            _ => &raw,
        };
        if let Ok(n) = integer.parse::<i64>() {
            *v = json!(if timeout { n.max(0) } else { n });
        } else if let Ok(n) = integer.parse::<u64>() {
            *v = json!(n);
        }
        return;
    }

    if FLOAT_FIELDS.contains(&key) {
        if let Some(s) = v.as_str() {
            if let Ok(f) = s.trim().replace(',', ".").parse::<f64>() {
                if f.is_finite() {
                    *v = json!(f);
                }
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

fn parse_execute_request(
    raw_body: &str,
) -> std::result::Result<CommandRequest, (String, String, String)> {
    let cleaned = openkkm_core::api::strip_leading_boms_str(raw_body).trim();
    let mut val: serde_json::Value = serde_json::from_str(cleaned).map_err(|e| {
        (
            "Execute".to_string(),
            String::new(),
            format!("Некорректный JSON команды: {e}"),
        )
    })?;
    let cmd_hint = val
        .get("Command")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Execute")
        .to_string();
    let cmd_hint = crate::telemetry::sanitize_command_name(&cmd_hint);
    let id = match val.get("IdCommand") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    normalize_execute_json(&mut val);
    if let Some(flag) = val.get("IsInternet").cloned() {
        if flag != false || val.get("InternetMode").is_none() {
            val["InternetMode"] = flag;
        }
    }
    serde_json::from_value::<CommandRequest>(val)
        .map_err(|e| (cmd_hint, id, format!("Некорректный формат команды: {e}")))
}

async fn execute_handler(
    State(state): State<AppState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: String,
) -> Response {
    // IdCommand сгенерирован Native Messaging хостом, а не учётной системой: повтор после
    // потери ответа распознаётся по отпечатку тела, как запрос без IdCommand.
    let client_auto_id = headers
        .get(openkkm_core::api::AUTO_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "1");
    let mut req: CommandRequest = match parse_execute_request(&body) {
        Ok(r) => r,
        Err((cmd_hint, id, err_msg)) => {
            state
                .manager
                .audit()
                .log_system("ERROR", &format!("POST /Execute ({cmd_hint}): {err_msg}"));
            state
                .manager
                .telemetry()
                .report_error(None, &cmd_hint, "json_parse", &err_msg, 0);
            // Status=2 сохранён для совместимости; вид ошибки — запрос отклонён до выполнения.
            let mut resp = CommandResponse::error(cmd_hint, id, 0, ExecuteStatus::Error, err_msg);
            resp.error_kind = Some(openkkm_core::api::ERROR_KIND_INVALID.into());
            return (StatusCode::OK, Json(resp)).into_response();
        }
    };

    // Во время установки обновления или остановки сервера новые команды не начинаются:
    // проверка «нет операций в полёте» уже выполнена.
    // GetRezult только читает журнал команд: во время остановки (пока сервер дожидается
    // принятых команд) учётная система узнаёт по нему результат асинхронной команды.
    let permit = state.updater.gate().enter();
    if permit.is_none() && req.command != "GetRezult" {
        let mut resp = CommandResponse::error(
            req.command.clone(),
            req.id_command.clone().unwrap_or_default(),
            req.num_device,
            ExecuteStatus::Error,
            state.updater.gate().refusal_message(),
        );
        resp.error_kind = Some(openkkm_core::api::ERROR_KIND_BUSY.into());
        return (StatusCode::OK, Json(resp)).into_response();
    }
    if uri.path() == "/Execute/async" {
        req.wait_timeout = Some(0);
    }
    // Менеджер сам отвечает «выполняется» по своему предельному времени; здесь — страховка:
    // клиент не получает Status=2 с пустым IdCommand, пока операция продолжается.
    let fallback = crate::manager::still_running_response(
        req.command.clone(),
        req.id_command.clone().unwrap_or_default(),
        req.num_device,
    );
    let limit = state.manager.execute_deadline() + EXECUTE_HANDLER_MARGIN;
    let resp = tokio::time::timeout(
        limit,
        state.manager.execute_command_with(req, client_auto_id),
    )
    .await
    .unwrap_or(fallback);
    (StatusCode::OK, Json(resp)).into_response()
}

async fn health_handler() -> impl IntoResponse {
    Json(json!({"status":"ok","server":"OpenKKM","version":env!("CARGO_PKG_VERSION")}))
}

/// Маска сохранённого пароля устройства в ответах веб-интерфейсу.
pub const DEVICE_SECRET_MASK: &str = "••••••••";

/// Пароль устройства не возвращается веб-интерфейсу: вместо него — маска.
pub fn mask_device_secrets(devices: &mut [DeviceConfig]) {
    for d in devices {
        if let Some(s) = d.dreamkas.as_mut().filter(|s| !s.comm_password.is_empty()) {
            s.comm_password = DEVICE_SECRET_MASK.to_string();
        }
        if let Some(s) = d.atol_online.as_mut().filter(|s| !s.password.is_empty()) {
            s.password = DEVICE_SECRET_MASK.to_string();
        }
    }
}

#[test]
fn dreamkas_password_is_bound_to_endpoint() -> Result<(), Box<dyn std::error::Error>> {
    let cfg: DeviceConfig = serde_json::from_value(
        json!({"num_device":1,"id_device":"П","name":"ККТ","kind":"DreamkasPirit","transport":{"type":"tcp","host":"localhost","port":7778},"dreamkas":{"comm_password":"1234"}}),
    )?;
    let mut masked = cfg.clone();
    mask_device_secrets(std::slice::from_mut(&mut masked));
    assert_eq!(
        masked.dreamkas.as_ref().map(|s| s.comm_password.as_str()),
        Some(DEVICE_SECRET_MASK)
    );
    let mut restored = masked.clone();
    restore_device_secrets(&mut restored, std::slice::from_ref(&cfg))?;
    assert_eq!(
        restored.dreamkas.as_ref().map(|s| s.comm_password.as_str()),
        Some("1234")
    );
    if let openkkm_core::TransportConfig::Tcp { port, .. } = &mut masked.transport {
        *port = 7779
    }
    assert!(restore_device_secrets(&mut masked, &[cfg]).is_err());
    Ok(())
}

/// Маска вместо пароля облачной кассы при сохранении означает «пароль не менялся».
///
/// Сохранённый пароль переносится, только если адрес API и логин те же, что у сохранённого
/// устройства этого слота: иначе клиент, которому разрешено менять устройства, мог бы
/// указать свой адрес и получить пароль при подключении. При смене адреса или логина пароль
/// нужно ввести заново — ошибка с пояснением.
pub fn restore_device_secrets(
    cfg: &mut DeviceConfig,
    current: &[DeviceConfig],
) -> Result<(), String> {
    let num = cfg.num_device;
    if let Some(s) = cfg
        .dreamkas
        .as_mut()
        .filter(|s| s.comm_password == DEVICE_SECRET_MASK)
    {
        use openkkm_core::TransportConfig::{Serial, Tcp};
        let stored = current
            .iter()
            .find(|d| {
                d.num_device == num
                    && d.kind == cfg.kind
                    && match (&d.transport, &cfg.transport) {
                        (Serial { port: a, .. }, Serial { port: b, .. }) => a == b,
                        (
                            Tcp {
                                host: a, port: p, ..
                            },
                            Tcp {
                                host: b, port: q, ..
                            },
                        ) => a == b && p == q,
                        _ => false,
                    }
            })
            .and_then(|d| d.dreamkas.as_ref())
            .ok_or("Введите пароль связи Пирит для этого адреса заново")?;
        s.comm_password.clone_from(&stored.comm_password);
    }
    let Some(s) = cfg.atol_online.as_mut() else {
        return Ok(());
    };
    if s.password != DEVICE_SECRET_MASK {
        return Ok(());
    }
    let stored = current
        .iter()
        .find(|d| d.num_device == num)
        .and_then(|d| d.atol_online.as_ref())
        .filter(|c| !c.password.is_empty());
    let Some(stored) = stored else {
        return Err(
            "Введите пароль облачной кассы АТОЛ Онлайн: сохранённого пароля для этого \
             устройства нет"
                .into(),
        );
    };
    if stored.normalized_base_url() != s.normalized_base_url() {
        return Err(
            "Адрес API АТОЛ Онлайн изменён: введите пароль облачной кассы заново, \
             сохранённый пароль для нового адреса не используется"
                .into(),
        );
    }
    if stored.login.trim() != s.login.trim() {
        return Err(
            "Логин АТОЛ Онлайн изменён: введите пароль облачной кассы заново, сохранённый \
             пароль для нового логина не используется"
                .into(),
        );
    }
    s.password.clone_from(&stored.password);
    Ok(())
}

async fn list_devices(State(state): State<AppState>) -> Response {
    let mut cfg = state.manager.config_snapshot().await;
    mask_device_secrets(&mut cfg.devices);
    let snaps = state.manager.snapshots();
    Json(json!({
        "configs": cfg.devices,
        "snapshots": snaps,
        "restart_link_supported": cfg!(windows),
    }))
    .into_response()
}

async fn upsert_device(
    State(state): State<AppState>,
    Json(mut cfg): Json<DeviceConfig>,
) -> Response {
    let current = state.manager.config_snapshot().await;
    if let Err(e) = restore_device_secrets(&mut cfg, &current.devices) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response();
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

async fn delete_device(State(state): State<AppState>, Path(num): Path<u32>) -> Response {
    match state.manager.remove_device(num).await {
        Ok(existed) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "removed": existed })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Перезапуск связи с банковским терминалом (служба DualConnector и USB-устройство порта).
async fn restart_terminal_link(State(state): State<AppState>, Path(num): Path<u32>) -> Response {
    use crate::terminal_restart::RestartRefusal;
    let report =
        crate::terminal_restart::restart_terminal_link(Arc::clone(&state.manager), num).await;
    let status = match report.refusal {
        None => StatusCode::OK,
        Some(RestartRefusal::Unsupported | RestartRefusal::NotTerminal) => StatusCode::BAD_REQUEST,
        Some(RestartRefusal::NotFound) => StatusCode::NOT_FOUND,
        Some(RestartRefusal::Busy) => StatusCode::CONFLICT,
    };
    let mut body = serde_json::to_value(&report).unwrap_or_else(|_| json!({ "ok": false }));
    if report.refusal.is_some() {
        body["error"] = json!(report.message);
    }
    (status, Json(body)).into_response()
}

async fn discover_now(State(state): State<AppState>) -> Response {
    let found = state.manager.run_discovery_manual().await;
    Json(json!({ "ok": true, "discovered": found })).into_response()
}

async fn list_ports() -> impl IntoResponse {
    let ports = openkkm_transport::list_serial_ports();
    Json(json!({ "ports": ports }))
}

async fn list_history(State(state): State<AppState>) -> Response {
    let records = state.manager.recent_commands(50);
    Json(json!({ "records": records })).into_response()
}

#[derive(serde::Deserialize)]
struct LogsQuery {
    file: Option<String>,
    filter: Option<String>,
    limit: Option<usize>,
}

async fn get_logs(State(state): State<AppState>, Query(q): Query<LogsQuery>) -> Response {
    let snap = state.manager.audit().read_snapshot(
        q.file.as_deref(),
        q.filter.as_deref().unwrap_or("all"),
        q.limit.unwrap_or(300),
    );
    Json(snap).into_response()
}

/// Диагностический архив (UX-01). Кроме общей защиты API, из браузера — только со страницы
/// OpenKKM этого компьютера и с CSRF-токеном (см. [`crate::diag_archive::check_browser_request`]).
async fn diag_archive_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(message) = crate::diag_archive::check_browser_request(&headers) {
        state.manager.audit().log_system(
            "WARN",
            &format!("Запрос диагностического архива отклонён: {message}"),
        );
        return reject(StatusCode::FORBIDDEN, message);
    }
    match crate::diag_archive::build_for_manager(&state.manager).await {
        Ok(archive) => {
            state.manager.audit().log_system(
                "INFO",
                &format!(
                    "Сформирован диагностический архив {} ({} байт)",
                    archive.file_name,
                    archive.bytes.len()
                ),
            );
            (
                [
                    (header::CONTENT_TYPE, "application/zip".to_string()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{}\"", archive.file_name),
                    ),
                    (header::CACHE_CONTROL, "no-store".to_string()),
                ],
                archive.bytes,
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn download_log_file(State(state): State<AppState>, Path(file): Path<String>) -> Response {
    match state.manager.audit().read_file_bytes(&file) {
        Ok(bytes) => (
            [
                (
                    header::CONTENT_TYPE,
                    "text/plain; charset=utf-8".to_string(),
                ),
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

async fn open_logs_folder(State(state): State<AppState>) -> Response {
    match state.manager.audit().open_folder() {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn get_diagnostics(State(state): State<AppState>) -> Response {
    let report = crate::diagnostics::run_diagnostics(&state.manager).await;
    Json(report).into_response()
}

async fn fix_diagnostics(
    State(state): State<AppState>,
    Json(req): Json<crate::diagnostics::DiagnosticFixRequest>,
) -> Response {
    let res = crate::diagnostics::apply_diagnostic_fix(&state.manager, req).await;
    Json(res).into_response()
}

#[derive(serde::Deserialize)]
struct TelemetryToggleBody {
    enabled: bool,
}

#[derive(serde::Deserialize)]
struct TelemetrySettings {
    enabled: bool,
    verbose_diagnostics: Option<bool>,
    diagnostic_label: Option<String>,
}

async fn diag_now(State(state): State<AppState>) -> Response {
    match state.manager.send_full_diagnostic_snapshot().await {
        Ok(()) => Json(json!({"ok":true})).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok":false,"error":e.to_string()})),
        )
            .into_response(),
    }
}

async fn get_telemetry(State(state): State<AppState>) -> impl IntoResponse {
    let tel = state.manager.telemetry();
    Json(json!({
        "enabled": tel.is_enabled(),
        "endpoint": tel.endpoint(),
        "instance_id": tel.instance_id(),
        "verbose_diagnostics": tel.is_verbose(),
        "diagnostic_label": tel.diagnostic_label(),
    }))
}

/// Состояние мониторинга парка (FLT-01). Токен точки не возвращается никогда.
async fn get_fleet(State(state): State<AppState>) -> Response {
    Json(fleet_view(&state, state.manager.fleet_status().await).await).into_response()
}

/// Состояние мониторинга парка и окна автоустановки, как его применяет автообновление.
async fn fleet_view(state: &AppState, status: crate::fleet::FleetStatus) -> serde_json::Value {
    let upd = state.updater.status().await;
    let mut v = serde_json::to_value(status).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("autoupdate_window".into(), json!(upd.update_window));
        obj.insert(
            "autoupdate_deferred".into(),
            json!(upd.deferred_until_update_window),
        );
    }
    v
}

/// Сохранить `[fleet]` и применить без перезапуска. Токен в ответ не попадает; пустой
/// токен — действующий сохраняется.
async fn set_fleet(
    State(state): State<AppState>,
    Json(body): Json<crate::fleet::FleetSettingsUpdate>,
) -> Response {
    match state.manager.save_fleet(&body).await {
        Ok(status) => {
            let view = fleet_view(&state, status).await;
            Json(json!({ "ok": true, "status": view })).into_response()
        }
        Err(crate::fleet::FleetSaveError::Invalid(e)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response(),
        Err(crate::fleet::FleetSaveError::Save(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("Не удалось сохранить настройки: {e}") })),
        )
            .into_response(),
    }
}

/// Проверка связи: один «пульс» сейчас (ограничен по времени). Тело (необязательно) —
/// несохранённые значения формы в формате `POST /api/fleet`.
async fn test_fleet(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    let update = if body.iter().all(u8::is_ascii_whitespace) {
        crate::fleet::FleetSettingsUpdate::default()
    } else {
        match serde_json::from_slice::<crate::fleet::FleetSettingsUpdate>(&body) {
            Ok(u) => u,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": "Некорректный запрос проверки связи" })),
                )
                    .into_response()
            }
        }
    };
    Json(state.manager.test_fleet(&update).await).into_response()
}

async fn set_telemetry(
    State(state): State<AppState>,
    Json(body): Json<TelemetrySettings>,
) -> Response {
    match state
        .manager
        .set_telemetry_settings(
            body.enabled,
            body.verbose_diagnostics,
            body.diagnostic_label,
        )
        .await
    {
        Ok(()) => Json(json!({ "ok": true, "enabled": body.enabled })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn get_autostart() -> Response {
    // Состояние, которое не удалось определить, — ошибка, а не «выключен».
    match tokio::task::spawn_blocking(crate::autostart::check_autostart).await {
        Ok(Ok(st)) => Json(st).into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("Проверка автозапуска прервана: {e}") })),
        )
            .into_response(),
    }
}

async fn set_autostart(
    State(state): State<AppState>,
    Json(body): Json<TelemetryToggleBody>,
) -> Response {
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
    Json(body): Json<UpdateConfigBody>,
) -> Response {
    // Изменяются только переданные поля сохранённой конфигурации: прочие (`enabled`,
    // сохранённый мастером) берутся из неё же, а не из снимка автообновления. Сначала на
    // диск, потом в память: при ошибке записи автообновление работает с прежними.
    // Сохранённые настройки применяются к автообновлению внутри сохранения, под той же
    // блокировкой конфигурации; повторное применение здесь, после её освобождения,
    // могло бы затереть более новые настройки, сохранённые параллельно (мастером).
    let patched = state
        .manager
        .patch_updater_config(|cfg| {
            cfg.auto_apply = body.auto_apply;
            if let Some(only_closed) = body.auto_apply_only_when_shift_closed {
                cfg.auto_apply_only_when_shift_closed = only_closed;
            }
            if let Some(hours) = body.check_interval_hours {
                cfg.check_interval_hours = hours.clamp(1, 168);
            }
        })
        .await;
    match patched {
        Ok(_) => {
            Json(json!({ "ok": true, "status": state.updater.status().await })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn sbp_display() -> Html<&'static str> {
    Html(include_str!("sbp_display.html"))
}
async fn get_sbp(State(state): State<AppState>) -> Response {
    let mut c = state.manager.config_snapshot().await.sbp;
    c.secret_token.clear();
    let mut data = json!(c);
    if let Some(obj) = data.as_object_mut() {
        obj.remove("secret_token");
    }
    Json(data).into_response()
}
async fn set_sbp(State(state): State<AppState>, Json(input): Json<serde_json::Value>) -> Response {
    let Ok(c) = serde_json::from_value(input) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Неверный формат настроек СБП"})),
        )
            .into_response();
    };
    match state.manager.save_sbp(c).await {
        Ok(()) => Json(json!({"ok":true})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error":e}))).into_response(),
    }
}
async fn active_sbp(State(state): State<AppState>) -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(state.manager.active_sbp().await),
    )
        .into_response()
}
async fn pay_emulator(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    emulate(state, id, headers, false).await
}
async fn cancel_emulator(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    emulate(state, id, headers, true).await
}
async fn emulate(state: AppState, id: String, headers: HeaderMap, cancel: bool) -> Response {
    // При наличии Origin общий фильтр уже проверил CSRF. Для эмулятора Origin обязателен.
    if !headers
        .get(header::ORIGIN)
        .and_then(|h| h.to_str().ok())
        .is_some_and(is_local_origin)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    match state.manager.emulate_sbp(&id, cancel).await {
        Ok(status) => Json(json!({"status":status})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error":e}))).into_response(),
    }
}
/// События устройств, платежей СБП и обновлений.
async fn events_sse_stream(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.manager.subscribe_events();
    // Поток завершается по сигналу остановки сервера: иначе graceful shutdown ждал бы
    // закрытия вкладки Web UI и не доходил до остановки устройств.
    let stopping = state.manager.subscribe_stopping();
    let stream =
        futures_util::stream::unfold((rx, stopping), |(mut rx, mut stopping)| async move {
            loop {
                let next = tokio::select! {
                    ev = rx.recv() => ev,
                    _ = stopping.wait_for(|v| *v) => return None,
                };
                match next {
                    Ok(ev) => {
                        let payload =
                            serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
                        return Some((
                            Ok(Event::default().event("openkkm").data(payload)),
                            (rx, stopping),
                        ));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    )
}

async fn update_check(State(state): State<AppState>) -> Response {
    Json(state.updater.check_now().await).into_response()
}

async fn update_apply(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    let force = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .is_some_and(|v| v["force"] == true);
    // Смена и операции в полёте проверяются до скачивания и повторно перед заменой
    // бинарника; `force` пропускает только проверку смены.
    match state
        .updater
        .apply_update(force, state.manager.as_ref())
        .await
    {
        Ok((st, lock)) => {
            let restarting = st.staged_restart_required && state.shutdown_tx.is_some();
            if restarting {
                if let Some(tx) = state.shutdown_tx.clone() {
                    // Барьер остаётся закрытым до выхода: новые команды получают отказ.
                    if let Some(lock) = lock {
                        state.updater.hold_until_exit(lock);
                    }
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
        Err(e) => match crate::updater::safety_refusal_message(&e) {
            Some(msg) => (
                StatusCode::CONFLICT,
                Json(json!({ "ok": false, "error": msg })),
            )
                .into_response(),
            None => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response(),
        },
    }
}

async fn graceful_shutdown_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(tx) = state.shutdown_tx.clone() {
        // Остановка во время оплаты или печати чека оставила бы операцию с неизвестным
        // исходом: приём команд закрывается, принятые дожидаются, проверка повторяется.
        if let Err(msg) = state
            .updater
            .close_for_shutdown(state.manager.as_ref())
            .await
        {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "ok": false, "error": msg })),
            )
                .into_response();
        }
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
    Json(body): Json<PermitRegimUpdateBody>,
) -> Response {
    // Текущие настройки и замаскированные секреты берутся под блокировкой сохранения.
    match state
        .manager
        .patch_permit_regim(move |current| permit_from_body(body, current.clone()))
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

/// Новые настройки разрешительного режима из тела запроса: незаданные поля и замаскированные
/// секреты берутся из `current`.
fn permit_from_body(
    body: PermitRegimUpdateBody,
    current: openkkm_core::config::PermitRegimConfig,
) -> openkkm_core::config::PermitRegimConfig {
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
    openkkm_core::config::PermitRegimConfig {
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
        timeout_ms: body
            .timeout_ms
            .unwrap_or(current.timeout_ms)
            .clamp(500, 10000),
    }
}

async fn init_lm_chz_handler(State(state): State<AppState>) -> Response {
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
    #[cfg(windows)]
    let trusted = match cfg.server.tls_cert_path.clone() {
        Some(path) => {
            tokio::task::spawn_blocking(move || crate::tls::trusted_by_current_user(&path))
                .await
                .unwrap_or(false)
        }
        None => false,
    };
    // В Linux пользователь добавляет сертификат в хранилище своего браузера вручную.
    #[cfg(not(windows))]
    let trusted = false;
    // Показываем действующую пару: если она задана параметрами запуска, UI не должен
    // выглядеть как «пароль не задан».
    let startup = state.uses_startup_credentials(&cfg);
    let (user, has_password) = if startup {
        (state.auth_user.clone(), !state.auth_password.is_empty())
    } else {
        (
            cfg.server.auth_user.clone(),
            !cfg.server.auth_password.is_empty(),
        )
    };
    Json(json!({
        "auth_user": user,
        "has_password": has_password,
        "credentials_from_startup": startup,
        "allowed_origins": cfg.server.allowed_origins,
        "https_port": cfg.server.https_port,
        "tls_cert_path": cfg.server.tls_cert_path,
        "trusted_installed": trusted,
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
    Json(body): Json<SecurityUpdateBody>,
) -> Response {
    let current = state.manager.config_snapshot().await;
    // Неизменённый пароль (маска или отсутствие поля) — действующий, в том числе стартовый:
    // сохранение других настроек не должно молча отключать авторизацию.
    let current_pass = if state.uses_startup_credentials(&current) {
        state.auth_password.clone()
    } else {
        current.server.auth_password
    };
    let pass = match body.auth_password {
        Some(ref p) if p == "••••••••" => current_pass,
        Some(p) => p,
        None => current_pass,
    };
    let origins: Vec<String> = body
        .allowed_origins
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    match state
        .manager
        .update_security(
            body.auth_user.trim().to_string(),
            pass,
            origins,
            body.https_port,
        )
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

async fn create_shortcuts(State(_): State<AppState>) -> Response {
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
    Json(body): Json<TlsInstallBody>,
) -> Response {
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

    /// Номер в шапке виден до ответа сервера, поэтому он должен совпадать с версией сборки.
    #[test]
    fn ui_header_shows_current_version() {
        assert!(super::INDEX_HTML.contains(concat!(
            r#"id="ver-pill" class="badge">v"#,
            env!("CARGO_PKG_VERSION"),
            "</span>"
        )));
    }

    #[test]
    fn audit_origin_omits_secrets_and_limits_length() {
        use super::audit_origin;
        assert_eq!(
            audit_origin("https://example.org:443/path?key=secret#token"),
            "https://example.org"
        );
        assert_eq!(audit_origin("https://user:secret@example.org"), "—");
        assert_eq!(
            audit_origin("chrome-extension://bad/x"),
            "chrome-extension://bad"
        );
        assert_eq!(
            audit_origin(&format!("https://{}", "a".repeat(150))).len(),
            120
        );
    }

    /// Ревью: настройки автообновления применялись в памяти до сохранения на диск — при
    /// ошибке записи сервер работал с несохранёнными настройками (после перезапуска они
    /// молча возвращались).
    #[tokio::test]
    async fn update_config_is_not_applied_when_save_fails(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use super::*;
        let dir = std::env::temp_dir().join(format!("openkkm-updcfg-{}", uuid::Uuid::new_v4()));
        let cfg_path = dir.join("openkkm.toml");
        // Каталог на месте файла конфигурации — запись завершится ошибкой.
        std::fs::create_dir_all(&cfg_path)?;
        let mut cfg = openkkm_core::config::AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        cfg.updater.auto_apply = false;
        let updater = crate::updater::AutoUpdater::new(cfg.updater.clone());
        let manager = DeviceManager::new(cfg, Some(cfg_path))?;
        let state = AppState {
            manager: manager.clone(),
            updater: updater.clone(),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: None,
        };
        let body = UpdateConfigBody {
            auto_apply: true,
            auto_apply_only_when_shift_closed: Some(false),
            check_interval_hours: Some(5),
        };
        let resp = update_config(State(state), Json(body)).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let applied = updater.config_snapshot().await;
        assert!(!applied.auto_apply);
        assert!(applied.auto_apply_only_when_shift_closed);
        assert!(!updater.status().await.auto_apply);
        assert!(!manager.config_snapshot().await.updater.auto_apply);
        manager.shutdown_all().await;
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    /// Ревью: обработчик повторно применял настройки к автообновлению после освобождения
    /// блокировки конфигурации — параллельно сохранённые мастером настройки затирались
    /// устаревшими. Применение — ровно одно, внутри сохранения.
    #[tokio::test]
    async fn update_config_is_applied_once_inside_save(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use super::*;
        use std::sync::atomic::Ordering::SeqCst;
        let dir = std::env::temp_dir().join(format!("openkkm-updcfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let cfg_path = dir.join("openkkm.toml");
        let mut cfg = openkkm_core::config::AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        cfg.updater.auto_apply = false;
        let updater = crate::updater::AutoUpdater::new(cfg.updater.clone());
        let manager = DeviceManager::new(cfg, Some(cfg_path))?;
        manager.attach_updater(updater.clone());
        let state = AppState {
            manager: manager.clone(),
            updater: updater.clone(),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: None,
        };
        let body = UpdateConfigBody {
            auto_apply: true,
            auto_apply_only_when_shift_closed: Some(false),
            check_interval_hours: Some(5),
        };
        let resp = update_config(State(state), Json(body)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(updater.config_applies.load(SeqCst), 1);
        let applied = updater.config_snapshot().await;
        assert!(applied.auto_apply && !applied.auto_apply_only_when_shift_closed);
        assert_eq!(applied.check_interval_hours, 5);
        manager.shutdown_all().await;
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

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
