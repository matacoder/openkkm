//! Регрессионные тесты защиты HTTP API: Origin/CORS, Host (DNS rebinding), CSRF Web UI,
//! заголовки безопасности и Basic Auth.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use openkkm_core::config::AppConfig;
use openkkm_server::http::{
    basic_auth_matches, build_router, csrf_token, guard_request, host_allowed,
    host_is_this_machine, origin_allowed, AppState, RequestGuard, CSRF_HEADER, PAGE_ORIGIN_HEADER,
};
use openkkm_server::manager::DeviceManager;
use std::sync::Arc;
use tower::ServiceExt;

fn app_with(mutate: impl FnOnce(&mut AppConfig)) -> (axum::Router, Arc<DeviceManager>) {
    let mut cfg = AppConfig::default();
    cfg.telemetry.enabled = false;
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
async fn empty_allowlist_supports_web_native_and_local_clients() {
    let (app, mgr) = app_with(|_| {});
    for origin in ["https://pos.example.ru", "https://app.buenoscrm.ru"] {
        for host in ["localhost:5893", "127.0.0.1:5893"] {
            let headers = [("Origin", origin), ("Host", host)];
            let request = |method: &str, path: &str| {
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("Origin", origin)
                    .header("Host", host)
            };
            let preflight = request("OPTIONS", "/Execute")
                .header("Access-Control-Request-Method", "POST")
                .header("Access-Control-Request-Private-Network", "true")
                .body(Body::empty())
                .unwrap_or_else(|_| unreachable!());
            let health = request("GET", "/health")
                .body(Body::empty())
                .unwrap_or_else(|_| unreachable!());
            for req in [preflight, execute(&headers), health] {
                let options = req.method() == "OPTIONS";
                let resp = send(&app, req).await;
                assert_eq!(resp.status(), StatusCode::OK);
                assert_eq!(resp.headers()["access-control-allow-origin"], origin);
                if options {
                    assert_eq!(
                        resp.headers()["access-control-allow-private-network"],
                        "true"
                    );
                }
            }
        }
    }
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
async fn invalid_origins_and_foreign_admin_requests_are_rejected() {
    let (app, mgr) = app_with(|_| {});
    for origin in [
        "null",
        "file://",
        "javascript:alert(1)",
        "chrome-extension://bad",
        "chrome-extension://mjeeklofjbnodnnfibjolokichkhcpog/x",
        "chrome-extension://mjeeklofjbnodnnfibjolokichkhcpog:80",
        "chrome-extension://qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq",
        "moz-extension://not-a-uuid",
        "bad",
        "https://bad host",
        "https://:443",
        "https://example.org:bad",
        "https://example.org:65536",
        "https://example.org/path",
    ] {
        let req = execute(&[("Origin", origin)]);
        assert_eq!(
            guard_request(
                req.method(),
                "/Execute",
                req.headers(),
                "127.0.0.1",
                &[],
                false
            ),
            RequestGuard::BadOrigin
        );
        let resp = send(&app, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(!resp.headers().contains_key("access-control-allow-origin"));
    }
    for (method, path) in [
        ("GET", "/api/devices"),
        ("GET", "/api/security"),
        ("POST", "/api/security"),
        ("DELETE", "/api/devices/1"),
        ("OPTIONS", "/api/security"),
        ("GET", "/"),
        ("GET", "/setup"),
        ("GET", "/swagger"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("Origin", "https://evil.example")
            .header("Host", "localhost:5893")
            .body(Body::empty())
            .unwrap_or_else(|_| unreachable!());
        let blocked = path.starts_with("/api/") && method != "OPTIONS";
        if blocked {
            assert_eq!(
                guard_request(req.method(), path, req.headers(), "127.0.0.1", &[], false),
                RequestGuard::BadOrigin
            );
        }
        let resp = send(&app, req).await;
        if blocked {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        assert!(
            !resp.headers().contains_key("access-control-allow-origin"),
            "{method} {path}"
        );
    }
    mgr.shutdown_all().await;
}

#[tokio::test]
async fn browser_extensions_are_limited_to_command_access() -> Result<(), axum::http::Error> {
    let ext = "chrome-extension://mjeeklofjbnodnnfibjolokichkhcpog";
    let crm = "https://app.buenoscrm.ru".to_string();
    assert!(origin_allowed(
        "moz-extension://550e8400-e29b-41d4-a716-446655440000",
        None,
        &[]
    ));
    assert!(origin_allowed(
        &format!(" {} ", ext.to_ascii_uppercase()),
        None,
        &[]
    ));
    for (allowed, accepted) in [
        (vec![], true),
        (vec![crm.clone()], false),
        (vec![crm, ext.into()], true),
    ] {
        let (app, mgr) = app_with(|cfg| cfg.server.allowed_origins = allowed);
        let request = |method: &str, path: &str| {
            Request::builder()
                .method(method)
                .uri(path)
                .header("Origin", ext)
                .header("Host", "localhost:5893")
        };
        let post = execute(&[("Origin", ext), ("Host", "localhost:5893")]);
        if accepted {
            let options = request("OPTIONS", "/Execute")
                .header("Access-Control-Request-Method", "POST")
                .header("Access-Control-Request-Private-Network", "true")
                .body(Body::empty())?;
            for req in [options, post] {
                let resp = send(&app, req).await;
                assert_eq!(resp.status(), StatusCode::OK);
                assert_eq!(resp.headers()["access-control-allow-origin"], ext);
                assert_eq!(
                    resp.headers()["access-control-allow-private-network"],
                    "true"
                );
            }
        } else {
            let resp = send(&app, post).await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            assert!(!resp.headers().contains_key("access-control-allow-origin"));
        }
        for (method, path) in [
            ("GET", "/api/devices"),
            ("POST", "/api/security"),
            ("GET", "/"),
            ("GET", "/setup"),
            ("GET", "/swagger"),
        ] {
            let resp = send(&app, request(method, path).body(Body::empty())?).await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            assert!(!resp.headers().contains_key("access-control-allow-origin"));
        }
        mgr.shutdown_all().await;
    }
    Ok(())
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

// Ревью п.5: доверяется только имя этого компьютера (точное, `.local`, полное доменное),
// а не любой домен с тем же первым сегментом — иначе DNS rebinding через `pc1.evil.com`.
#[test]
fn machine_hostname_match_is_exact() {
    assert!(host_is_this_machine("pc1", "PC1", None));
    assert!(host_is_this_machine("PC1.local", "pc1", None));
    assert!(host_is_this_machine("pc1.corp.ru", "pc1", Some("CORP.RU")));
    assert!(host_is_this_machine("pc1.corp.ru.", "pc1", Some("corp.ru")));
    assert!(!host_is_this_machine("pc1.evil.com", "pc1", None));
    assert!(!host_is_this_machine(
        "pc1.evil.com",
        "pc1",
        Some("corp.ru")
    ));
    assert!(!host_is_this_machine("pc1.local.evil.com", "pc1", None));
    assert!(!host_is_this_machine("xpc1", "pc1", None));
    // Полное имя из /etc/hostname.
    assert!(host_is_this_machine(
        "kassa.shop.lan",
        "kassa.shop.lan",
        None
    ));
    assert!(host_is_this_machine("kassa", "kassa.shop.lan", None));
    assert!(!host_is_this_machine(
        "kassa.evil.com",
        "kassa.shop.lan",
        None
    ));
    assert!(!host_is_this_machine("", "pc1", None));
}

// Ревью п.6: запрос от расширения OpenKKM проверяется по исходной странице и текущему
// списку разрешённых источников (вшитый в расширение список мог устареть).
#[tokio::test]
async fn extension_requests_are_checked_against_current_page_allowlist() {
    let (app, mgr) =
        app_with(|c| c.server.allowed_origins = vec!["https://app.buenoscrm.ru".into()]);
    let ext = openkkm_server::browsers::extension_origin();
    let cases: [(Option<&str>, StatusCode); 5] = [
        (None, StatusCode::UNAUTHORIZED),
        (Some("https://evil.example"), StatusCode::UNAUTHORIZED),
        (Some("https://app.buenoscrm.ru"), StatusCode::OK),
        (Some("http://localhost:3000"), StatusCode::OK),
        (Some(ext.as_str()), StatusCode::OK),
    ];
    for (page, expected) in cases {
        let mut headers = vec![("Origin", ext.as_str())];
        if let Some(p) = page {
            headers.push((PAGE_ORIGIN_HEADER, p));
        }
        let r = send(&app, execute(&headers)).await;
        assert_eq!(r.status(), expected, "{page:?}");
    }
    for (origin, status) in [
        ("https://app.buenoscrm.ru", StatusCode::OK),
        ("https://evil.example", StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(
            send(&app, execute(&[("Origin", origin)])).await.status(),
            status
        );
    }
    // Очистка списка сразу открывает доступ веб-кассам.
    mgr.update_security(String::new(), String::new(), vec![], None)
        .await
        .unwrap_or_else(|_| unreachable!());
    let r = send(
        &app,
        execute(&[
            ("Origin", ext.as_str()),
            (PAGE_ORIGIN_HEADER, "https://app.buenoscrm.ru"),
        ]),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    for headers in [
        vec![("Origin", ext.as_str())],
        vec![("Origin", ext.as_str()), (PAGE_ORIGIN_HEADER, "null")],
    ] {
        let req = execute(&headers);
        assert_eq!(
            guard_request(
                req.method(),
                "/Execute",
                req.headers(),
                "127.0.0.1",
                &[],
                false
            ),
            RequestGuard::BadPageOrigin
        );
        assert_eq!(send(&app, req).await.status(), StatusCode::UNAUTHORIZED);
    }
    // Два значения заголовка — отказ.
    let mut req = execute(&[("Origin", ext.as_str())]);
    for v in ["http://localhost", "https://evil.example"] {
        req.headers_mut().append(
            PAGE_ORIGIN_HEADER,
            v.parse().unwrap_or_else(|_| unreachable!()),
        );
    }
    assert_eq!(send(&app, req).await.status(), StatusCode::UNAUTHORIZED);
    mgr.shutdown_all().await;
}

fn save_security(user: &str, pass: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/security")
        .header("Content-Type", "application/json")
        .header("Origin", "http://localhost:5893")
        .header(CSRF_HEADER, csrf_token())
        .header(
            "Authorization",
            format!(
                "Basic {}",
                base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    "cashier:secret"
                )
            ),
        )
        .body(Body::from(
            serde_json::json!({
                "auth_user": user, "auth_password": pass, "allowed_origins": []
            })
            .to_string(),
        ))
        .unwrap_or_else(|_| unreachable!())
}

// Ревью п.7: явно сохранённая через UI пустая пара отключает авторизацию, а не возвращает
// стартовую пару (раньше 1С получала 401 при пустом пароле в UI).
#[tokio::test]
async fn cleared_credentials_in_ui_take_priority_over_startup_pair() {
    let (app, mgr) = app_with(|c| {
        c.server.auth_user = "cashier".into();
        c.server.auth_password = "secret".into();
    });
    assert_eq!(
        send(&app, execute(&[])).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let r = send(&app, save_security("", "")).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(send(&app, execute(&[])).await.status(), StatusCode::OK);
    mgr.shutdown_all().await;
}

// Ревью п.7: стартовая пара (без пары в конфигурации) видна в UI как заданная, а сохранение
// других настроек с маской пароля её не сбрасывает.
#[tokio::test]
async fn startup_credentials_are_reported_and_kept_on_masked_save() {
    let mut cfg = AppConfig::default();
    cfg.telemetry.enabled = false;
    cfg.server.allow_emulator = true;
    cfg.server.data_dir = String::new();
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: "cashier".into(),
        auth_password: "secret".into(),
        shutdown_tx: None,
    });
    let get = Request::builder()
        .uri("/api/security")
        .header(
            "Authorization",
            format!(
                "Basic {}",
                base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    "cashier:secret"
                )
            ),
        )
        .body(Body::empty())
        .unwrap_or_else(|_| unreachable!());
    let r = send(&app, get).await;
    assert_eq!(r.status(), StatusCode::OK);
    let body = axum::body::to_bytes(r.into_body(), 1 << 20)
        .await
        .unwrap_or_default();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    assert_eq!(v["credentials_from_startup"], true, "{v}");
    assert_eq!(v["has_password"], true, "{v}");
    assert_eq!(v["auth_user"], "cashier");

    let r = send(&app, save_security("cashier", "••••••••")).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        send(&app, execute(&[])).await.status(),
        StatusCode::UNAUTHORIZED
    );
    mgr.shutdown_all().await;
}

/// FLT-01: состояние мониторинга парка в веб-интерфейсе никогда не содержит токен точки и
/// путь адреса сервера парка.
#[tokio::test]
async fn fleet_status_never_returns_token() -> Result<(), Box<dyn std::error::Error>> {
    const TOKEN: &str = "SECRET-FLEET-TOKEN-0123456789";
    let fleet_cfg = |c: &mut AppConfig| {
        c.fleet.enabled = true;
        c.fleet.server_url = "https://fleet.example.ru/secret-path".into();
        c.fleet.point_id = "msk-001".into();
        c.fleet.token = TOKEN.into();
    };
    let (app, mgr) = app_with(fleet_cfg);
    // До запуска отправки (менеджер без агента) и после (агент с ошибкой настроек:
    // http:// запрещён — сетевых обращений нет).
    for attach in [false, true] {
        if attach {
            let mut cfg = AppConfig::default();
            cfg.telemetry.enabled = false;
            fleet_cfg(&mut cfg);
            cfg.fleet.server_url = "http://fleet.example.ru/secret-path".into();
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let source: Arc<dyn openkkm_server::fleet::FleetSource> = mgr.clone();
            mgr.attach_fleet(openkkm_server::fleet::spawn(&cfg.fleet, source, None, rx));
        }
        let req = Request::builder()
            .uri("/api/fleet")
            .header("Host", "127.0.0.1:5893")
            .body(Body::empty())?;
        let res = send(&app, req).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1 << 20).await?;
        let text = String::from_utf8(body.to_vec())?;
        assert!(!text.contains(TOKEN), "{text}");
        assert!(!text.contains("secret-path"), "{text}");
        let v: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(v["enabled"], true);
        assert_eq!(v["point_id"], "msk-001");
        assert_eq!(
            v["server"],
            if attach {
                "http://fleet.example.ru"
            } else {
                "https://fleet.example.ru"
            }
        );
        if attach {
            assert_eq!(v["active"], false);
            assert!(v["config_error"]
                .as_str()
                .is_some_and(|e| e.contains("https://")));
        }
    }
    Ok(())
}

fn restart_link(headers: &[(&str, &str)]) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri("/api/devices/999/restart-link");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::empty()).unwrap_or_else(|_| unreachable!())
}

/// Перезапуск связи с терминалом (UAC, службы, USB) защищён как остальные изменяющие
/// запросы администратора. Устройства №999 нет — до повышения прав дело не доходит.
#[tokio::test]
async fn terminal_restart_link_requires_admin_protection() {
    let (app, mgr) = app_with(|_| {});
    let token = csrf_token();
    for origin in ["https://evil.example", "http://localhost.evil.example"] {
        let r = send(
            &app,
            restart_link(&[("Origin", origin), (CSRF_HEADER, token)]),
        )
        .await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{origin}");
    }
    let r = send(&app, restart_link(&[("Origin", "http://localhost:5893")])).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = send(
        &app,
        restart_link(&[("Origin", "http://localhost:5893"), (CSRF_HEADER, token)]),
    )
    .await;
    // Windows: устройства нет; другие ОС: перезапуск недоступен.
    let expected = if cfg!(windows) {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    assert_eq!(r.status(), expected);
    let body = axum::body::to_bytes(r.into_body(), 64 * 1024)
        .await
        .unwrap_or_default();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().is_some_and(|e| !e.is_empty()), "{v}");
    if !cfg!(windows) {
        assert!(v["error"]
            .as_str()
            .is_some_and(|e| e.contains("только в Windows")));
    }
    mgr.shutdown_all().await;

    let (app, mgr) = app_with(|c| {
        c.server.auth_user = "admin".into();
        c.server.auth_password = "secret".into();
    });
    let r = send(&app, restart_link(&[])).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = send(
        &app,
        restart_link(&[("Authorization", "Basic YWRtaW46d3Jvbmc=")]),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    mgr.shutdown_all().await;
}

#[tokio::test]
async fn diagnostics_require_csrf_and_preserve_legacy_settings(
) -> Result<(), Box<dyn std::error::Error>> {
    let (app, mgr) = app_with(|cfg| cfg.telemetry.enabled = false);
    let path = "/api/telemetry/diag-now";
    let req = Request::post(path)
        .header("Origin", "http://localhost:5893")
        .body(Body::empty())?;
    assert_eq!(send(&app, req).await.status(), StatusCode::FORBIDDEN);
    let req = Request::post(path)
        .header("Origin", "http://localhost:5893")
        .header(CSRF_HEADER, csrf_token())
        .body(Body::empty())?;
    assert_eq!(send(&app, req).await.status(), StatusCode::BAD_REQUEST);
    for body in [
        r#"{"enabled":false,"verbose_diagnostics":true,"diagnostic_label":"Тверь"}"#,
        r#"{"enabled":false}"#,
    ] {
        let req = Request::post("/api/telemetry")
            .header("Content-Type", "application/json")
            .body(Body::from(body))?;
        assert_eq!(send(&app, req).await.status(), StatusCode::OK);
        assert!(mgr.telemetry().is_verbose());
        assert_eq!(mgr.telemetry().diagnostic_label(), "Тверь");
    }
    mgr.shutdown_all().await;
    Ok(())
}
