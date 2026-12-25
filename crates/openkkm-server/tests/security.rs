//! Регрессионные тесты защиты HTTP API: Origin/CORS, Host (DNS rebinding), CSRF Web UI,
//! заголовки безопасности и Basic Auth.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use openkkm_core::config::AppConfig;
use openkkm_server::http::{
    basic_auth_matches, build_router, csrf_token, guard_request, host_allowed, origin_allowed,
    AppState, RequestGuard, CSRF_HEADER,
};
use openkkm_server::manager::DeviceManager;
use std::sync::Arc;
use tower::ServiceExt;

fn app_with(mutate: impl FnOnce(&mut AppConfig)) -> (axum::Router, Arc<DeviceManager>) {
    let mut cfg = AppConfig::default();
    cfg.server.allow_emulator = true;
    cfg.server.data_dir = String::new();
    mutate(&mut cfg);
    let (user, pass) = (
        cfg.server.auth_user.clone(),
        cfg.server.auth_password.clone(),
    );
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: user,
        auth_password: pass,
        shutdown_tx: None,
    });
    (app, mgr)
}

async fn send(app: &axum::Router, req: Request<Body>) -> axum::response::Response {
    app.clone()
        .oneshot(req)
        .await
        .unwrap_or_else(|_| unreachable!())
}

fn execute(headers: &[(&str, &str)]) -> Request<Body> {
    let mut b = Request::builder().method("POST").uri("/Execute");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::from(r#"{"Command":"List"}"#))
        .unwrap_or_else(|_| unreachable!())
}

#[tokio::test]
async fn empty_allowlist_rejects_foreign_origin_but_keeps_native_and_local_clients() {
    let (app, mgr) = app_with(|_| {});
    // Раньше пустой список пропускал любой Origin (в т.ч. text/plain без preflight).
    let evil = send(
        &app,
        execute(&[
            ("Origin", "https://evil.example"),
            ("Content-Type", "text/plain"),
        ]),
    )
    .await;
    assert_eq!(evil.status(), StatusCode::UNAUTHORIZED);

    for headers in [
        vec![],
        vec![("Origin", "http://localhost:3000")],
        vec![("Origin", "http://127.0.0.1")],
        vec![("Origin", "https://[::1]:8443")],
        vec![("Host", "127.0.0.1:5893")],
    ] {
        let r = send(&app, execute(&headers)).await;
        assert_eq!(r.status(), StatusCode::OK, "{headers:?}");
    }
    // Страница самого сервера, открытая по IP в LAN, — тот же источник.
    let same = send(
        &app,
        execute(&[
            ("Host", "127.0.0.1:5893"),
            ("Origin", "http://127.0.0.1:5893"),
        ]),
    )
    .await;
    assert_eq!(same.status(), StatusCode::OK);
    mgr.shutdown_all().await;
}

#[tokio::test]
async fn cors_reflects_only_allowed_origins() {
    let (app, mgr) =
        app_with(|c| c.server.allowed_origins = vec!["https://crm.example.ru/".into()]);
    let preflight = |origin: &str| {
        Request::builder()
            .method("OPTIONS")
            .uri("/Execute")
            .header("Origin", origin)
            .header("Access-Control-Request-Method", "POST")
            .header(
                "Access-Control-Request-Headers",
                "content-type, authorization",
            )
            .body(Body::empty())
            .unwrap_or_else(|_| unreachable!())
    };
    for (origin, allowed) in [
        ("https://evil.example", false),
        ("http://localhost.evil.example", false),
        ("null", false),
        ("https://crm.example.ru", true),
        ("http://localhost:8080", true),
        ("chrome-extension://gfgegkbibglpojnficdeadglobcinlkf", true),
        ("chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", false),
    ] {
        let resp = send(&app, preflight(origin)).await;
        let acao = resp
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if allowed {
            assert_eq!(acao.as_deref(), Some(origin), "{origin}");
        } else {
            assert_eq!(acao, None, "{origin}");
        }
    }
    mgr.shutdown_all().await;
}

#[tokio::test]
async fn host_header_is_checked_against_dns_rebinding() {
    let (app, mgr) = app_with(|c| c.server.allowed_origins = vec!["https://kassa.corp.ru".into()]);
    for host in ["evil.example:5893", "evil.example", "192.168.1.10:5893"] {
        let r = send(&app, execute(&[("Host", host)])).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{host}");
    }
    for host in [
        "localhost:5893",
        "LOCALHOST",
        "127.0.0.1:5893",
        "[::1]:5893",
        "kassa.corp.ru",
    ] {
        let r = send(&app, execute(&[("Host", host)])).await;
        assert_eq!(r.status(), StatusCode::OK, "{host}");
    }
    mgr.shutdown_all().await;

    // Сервер в LAN без пароля: IP — да, чужой домен — нет.
    let (lan, mgr) = app_with(|c| c.server.bind_addr = "0.0.0.0".into());
    let r = send(&lan, execute(&[("Host", "192.168.1.10:5893")])).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(&lan, execute(&[("Host", "evil.example:5893")])).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    mgr.shutdown_all().await;

    // Сервер в LAN с паролем: любое имя допустимо, но без пароля — 401.
    let (lan_pw, mgr) = app_with(|c| {
        c.server.bind_addr = "0.0.0.0".into();
        c.server.auth_user = "admin".into();
        c.server.auth_password = "secret".into();
    });
    let r = send(&lan_pw, execute(&[("Host", "kassa-pc.example")])).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = send(
        &lan_pw,
        execute(&[
            ("Host", "kassa-pc.example"),
            ("Authorization", "Basic YWRtaW46c2VjcmV0"),
        ]),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    mgr.shutdown_all().await;
}

fn admin_delete(headers: &[(&str, &str)]) -> Request<Body> {
    let mut b = Request::builder().method("DELETE").uri("/api/devices/999");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::empty()).unwrap_or_else(|_| unreachable!())
}

#[tokio::test]
async fn admin_api_requires_local_origin_and_csrf_token_from_browser() {
    let (app, mgr) = app_with(|c| c.server.allowed_origins = vec!["https://crm.example.ru".into()]);
    let token = csrf_token();
    // Нативный клиент без Origin — как раньше.
    assert_eq!(send(&app, admin_delete(&[])).await.status(), StatusCode::OK);
    // Браузер с локального источника без токена — отказ.
    let r = send(&app, admin_delete(&[("Origin", "http://localhost:5893")])).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = send(
        &app,
        admin_delete(&[("Origin", "http://localhost:5893"), (CSRF_HEADER, "wrong")]),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    // С токеном страницы — успех.
    let r = send(
        &app,
        admin_delete(&[("Origin", "http://localhost:5893"), (CSRF_HEADER, token)]),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    // Разрешённый для /Execute внешний источник не может менять настройки даже с токеном.
    let r = send(
        &app,
        admin_delete(&[("Origin", "https://crm.example.ru"), (CSRF_HEADER, token)]),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    // Чтение (GET) из UI токен не требует.
    let r = send(
        &app,
        Request::builder()
            .uri("/api/devices")
            .header("Origin", "http://localhost:5893")
            .body(Body::empty())
            .unwrap_or_else(|_| unreachable!()),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    mgr.shutdown_all().await;
}

#[tokio::test]
async fn ui_page_embeds_csrf_token_and_forbids_framing() {
    let (app, mgr) = app_with(|_| {});
    for path in ["/", "/setup", "/swagger"] {
        let resp = send(
            &app,
            Request::builder()
                .uri(path)
                .body(Body::empty())
                .unwrap_or_else(|_| unreachable!()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let h = resp.headers();
        assert_eq!(h["x-frame-options"], "DENY");
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert!(h["content-security-policy"]
            .to_str()
            .is_ok_and(|v| v.contains("frame-ancestors 'none'")));
        assert_eq!(h["cache-control"], "no-store");
        let body = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let html = String::from_utf8_lossy(&body);
        assert!(
            html.contains(&format!(
                "<meta name=\"openkkm-csrf\" content=\"{}\" />",
                csrf_token()
            )),
            "{path}"
        );
        assert!(html.contains("X-OpenKKM-CSRF"), "{path}");
    }
    // Заголовки есть и у JSON-ответов.
    let r = send(&app, execute(&[])).await;
    assert_eq!(r.headers()["x-frame-options"], "DENY");
    mgr.shutdown_all().await;
}

#[test]
fn basic_auth_comparison() {
    let hdr = |pair: &str| {
        format!(
            "Basic {}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pair)
        )
    };
    assert!(basic_auth_matches(
        Some(&hdr("admin:secret")),
        "admin",
        "secret"
    ));
    assert!(basic_auth_matches(
        Some(&hdr("admin:se:cr:et")),
        "admin",
        "se:cr:et"
    ));
    assert!(basic_auth_matches(Some(&hdr(":pw")), "", "pw"));
    assert!(!basic_auth_matches(
        Some(&hdr("admin:secreT")),
        "admin",
        "secret"
    ));
    assert!(!basic_auth_matches(
        Some(&hdr("admin:secret1")),
        "admin",
        "secret"
    ));
    assert!(!basic_auth_matches(
        Some(&hdr("Admin:secret")),
        "admin",
        "secret"
    ));
    assert!(!basic_auth_matches(
        Some(&hdr("adminsecret")),
        "admin",
        "secret"
    ));
    assert!(!basic_auth_matches(Some("Bearer abc"), "admin", "secret"));
    assert!(!basic_auth_matches(Some("Basic !!!"), "admin", "secret"));
    assert!(!basic_auth_matches(None, "admin", "secret"));
}

#[test]
fn origin_and_host_rules() {
    let allowed = vec!["https://pos.example:8443".to_string()];
    assert!(origin_allowed("https://pos.example:8443", None, &allowed));
    assert!(!origin_allowed("https://pos.example", None, &allowed));
    assert!(!origin_allowed(
        "http://localhost@evil.example",
        None,
        &allowed
    ));
    assert!(!origin_allowed(
        "http://127.0.0.1.evil.example",
        None,
        &allowed
    ));
    assert!(origin_allowed(
        "http://kassa:5893",
        Some("kassa:5893"),
        &allowed
    ));
    assert!(!origin_allowed(
        "http://kassa:5893",
        Some("kassa:5894"),
        &allowed
    ));

    assert!(host_allowed(None, "127.0.0.1", &[], false));
    assert!(host_allowed(
        Some("app.localhost:5893"),
        "127.0.0.1",
        &[],
        false
    ));
    assert!(host_allowed(
        Some("pos.example:8443"),
        "127.0.0.1",
        &allowed,
        false
    ));
    assert!(!host_allowed(
        Some("attacker.example"),
        "127.0.0.1",
        &[],
        true
    ));
    assert!(!host_allowed(Some("10.0.0.5"), "127.0.0.1", &[], false));
    assert!(host_allowed(Some("10.0.0.5"), "0.0.0.0", &[], false));
    assert!(host_allowed(Some("attacker.example"), "0.0.0.0", &[], true));
    assert!(!host_allowed(Some("bad host"), "0.0.0.0", &[], true));

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "origin",
        "http://localhost"
            .parse()
            .unwrap_or_else(|_| unreachable!()),
    );
    assert_eq!(
        guard_request(
            &axum::http::Method::POST,
            "/api/shutdown",
            &headers,
            "127.0.0.1",
            &[],
            false
        ),
        RequestGuard::BadCsrf
    );
    assert_eq!(
        guard_request(
            &axum::http::Method::POST,
            "/Execute",
            &headers,
            "127.0.0.1",
            &[],
            false
        ),
        RequestGuard::Allowed
    );
}
