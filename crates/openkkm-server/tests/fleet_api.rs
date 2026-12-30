//! Настройка мониторинга парка (FLT-01) из веб-интерфейса: `GET/POST /api/fleet`,
//! `POST /api/fleet/test`. Защита как у остальных изменяющих запросов, токен точки не
//! возвращается, изменения применяются без перезапуска, выключение снимает ограничение
//! автоустановки окном сервера парка.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use openkkm_core::config::AppConfig;
use openkkm_server::http::{build_router, csrf_token, AppState, CSRF_HEADER};
use openkkm_server::manager::DeviceManager;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TOKEN: &str = "SECRET-FLEET-TOKEN-0123456789abcdef";
/// admin:secret
const AUTH: &str = "Basic YWRtaW46c2VjcmV0";

struct Harness {
    app: axum::Router,
    mgr: Arc<DeviceManager>,
    updater: Arc<openkkm_server::updater::AutoUpdater>,
    dir: PathBuf,
    config_path: PathBuf,
}

impl Harness {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("openkkm-fleet-ui-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let config_path = dir.join("openkkm.toml");
        let mut cfg = AppConfig::default();
        cfg.telemetry.enabled = false;
        cfg.server.allow_emulator = true;
        cfg.server.data_dir = dir.join("data").to_string_lossy().into_owned();
        cfg.server.auth_user = "admin".into();
        cfg.server.auth_password = "secret".into();
        cfg.save(&config_path)?;
        let mgr = DeviceManager::new(cfg.clone(), Some(config_path.clone()))?;
        let updater = openkkm_server::updater::AutoUpdater::new(Default::default());
        let app = build_router(AppState {
            manager: mgr.clone(),
            updater: updater.clone(),
            auth_user: cfg.server.auth_user.clone(),
            auth_password: cfg.server.auth_password.clone(),
            shutdown_tx: None,
        });
        Ok(Self {
            app,
            mgr,
            updater,
            dir,
            config_path,
        })
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("Host", "127.0.0.1:5893");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some(v) => b
                .header("Content-Type", "application/json")
                .body(Body::from(v.to_string()))?,
            None => b.body(Body::empty())?,
        };
        let res = self.app.clone().oneshot(req).await?;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await?;
        Ok((status, String::from_utf8(bytes.to_vec())?))
    }

    /// Запрос страницы Web UI: пароль, тот же источник, CSRF-токен.
    async fn ui(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value, String), Box<dyn std::error::Error>> {
        let (status, text) = self
            .call(
                method,
                uri,
                &[
                    ("Authorization", AUTH),
                    ("Origin", "http://127.0.0.1:5893"),
                    (CSRF_HEADER, csrf_token()),
                ],
                body,
            )
            .await?;
        let v = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok((status, v, text))
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(&self.config_path).unwrap_or_default()
    }

    /// Все файлы каталога данных (журналы, журнал аудита) одной строкой.
    fn data_text(&self) -> String {
        fn walk(p: &std::path::Path, out: &mut String) {
            let Ok(rd) = std::fs::read_dir(p) else { return };
            for e in rd.flatten() {
                let path = e.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if let Ok(bytes) = std::fs::read(&path) {
                    out.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
        }
        let mut out = String::new();
        walk(&self.dir.join("data"), &mut out);
        out
    }

    async fn finish(self) {
        self.mgr.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Минимальный сервер парка: записывает запросы, отвечает окном обновлений.
async fn fake_fleet_server(
) -> Result<(std::net::SocketAddr, Arc<Mutex<Vec<String>>>), std::io::Error> {
    const RESPONSE: &str = r#"{"accepted":true,"server_time":"2026-12-27T12:00:00Z","update_window":{"days":[1],"start":"02:00","end":"05:00"}}"#;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_w = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let mut buf = vec![0u8; 64 * 1024];
            let mut total = 0;
            while let Ok(n) = s.read(&mut buf[total..]).await {
                if n == 0 {
                    break;
                }
                total += n;
                let text = String::from_utf8_lossy(&buf[..total]).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if body.len() >= len {
                        if let Ok(mut v) = seen_w.lock() {
                            v.push(text.clone());
                        }
                        break;
                    }
                }
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{RESPONSE}",
                RESPONSE.len()
            );
            let _ = s.write_all(reply.as_bytes()).await;
        }
    });
    Ok((addr, seen))
}

fn requests_from(seen: &Arc<Mutex<Vec<String>>>, point: &str) -> usize {
    let marker = format!("\"point_id\":\"{point}\"");
    seen.lock()
        .map(|v| v.iter().filter(|r| r.contains(&marker)).count())
        .unwrap_or_default()
}

fn settings(url: &str, point: &str, token: &str) -> Value {
    json!({
        "enabled": true,
        "server_url": url,
        "point_id": point,
        "token": token,
        "interval_secs": 60,
        "send_serial_number": false,
        "respect_update_window": true,
        "allow_insecure_http": true
    })
}

#[tokio::test]
async fn saving_requires_password_and_csrf() -> TestResult {
    let h = Harness::new()?;
    let body = settings("https://fleet.example.ru", "msk-001", TOKEN);
    let csrf = csrf_token();
    for (headers, expected, what) in [
        (vec![], StatusCode::UNAUTHORIZED, "без пароля"),
        (
            vec![("Origin", "http://127.0.0.1:5893"), (CSRF_HEADER, csrf)],
            StatusCode::UNAUTHORIZED,
            "без пароля из браузера",
        ),
        (
            vec![("Authorization", AUTH), ("Origin", "http://127.0.0.1:5893")],
            StatusCode::FORBIDDEN,
            "без CSRF",
        ),
        (
            vec![
                ("Authorization", AUTH),
                ("Origin", "http://127.0.0.1:5893"),
                (CSRF_HEADER, "bad"),
            ],
            StatusCode::FORBIDDEN,
            "неверный CSRF",
        ),
        (
            vec![
                ("Authorization", AUTH),
                ("Origin", "https://evil.example"),
                (CSRF_HEADER, csrf),
            ],
            StatusCode::UNAUTHORIZED,
            "чужой Origin",
        ),
    ] {
        for uri in ["/api/fleet", "/api/fleet/test"] {
            let (status, _) = h.call("POST", uri, &headers, Some(body.clone())).await?;
            assert_eq!(status, expected, "{uri}: {what}");
        }
    }
    // Ничего не сохранено.
    assert!(!h.config_text().contains(TOKEN));
    assert!(!h.mgr.config_snapshot().await.fleet.enabled);
    let (status, v, _) = h.ui("POST", "/api/fleet", Some(body)).await?;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["ok"], true);
    h.finish().await;
    Ok(())
}

#[tokio::test]
async fn invalid_settings_are_rejected_in_russian_and_not_saved() -> TestResult {
    let h = Harness::new()?;
    let before = h.config_text();
    let mut insecure = settings("http://fleet.example.ru", "msk-001", TOKEN);
    insecure["allow_insecure_http"] = json!(false);
    for (body, needle) in [
        (insecure, "https://"),
        (
            settings("https://fleet.example.ru", "магазин 1", TOKEN),
            "point_id",
        ),
        (
            settings("https://fleet.example.ru", "msk-001", "short"),
            "токен",
        ),
        (settings("", "msk-001", TOKEN), "server_url"),
        (
            json!({"enabled": true, "server_url": "https://f.example.ru", "point_id": "msk-001",
                   "token": TOKEN, "interval_secs": 5}),
            "от 60 до 3600",
        ),
    ] {
        let (status, v, text) = h.ui("POST", "/api/fleet", Some(body)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert_eq!(v["ok"], false);
        let err = v["error"].as_str().unwrap_or_default();
        assert!(err.contains(needle), "{err}");
        assert!(err.starts_with("Мониторинг парка"), "{err}");
        assert!(!text.contains(TOKEN), "{text}");
    }
    assert_eq!(h.config_text(), before);
    assert!(!h.mgr.config_snapshot().await.fleet.enabled);
    h.finish().await;
    Ok(())
}

#[tokio::test]
async fn token_is_never_returned_and_kept_when_empty() -> TestResult {
    let h = Harness::new()?;
    let (status, v, text) = h
        .ui(
            "POST",
            "/api/fleet",
            Some(settings(
                "https://fleet.example.ru/secret-path",
                "msk-001",
                TOKEN,
            )),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        !text.contains(TOKEN) && !text.contains("secret-path"),
        "{text}"
    );
    assert_eq!(v["status"]["token_set"], true);
    assert_eq!(v["status"]["server"], "https://fleet.example.ru");
    assert_eq!(v["status"]["active"], true);
    assert!(
        h.config_text().contains(TOKEN),
        "токен сохраняется в openkkm.toml"
    );

    // Пустой токен и показанный адрес (без пути) — действующие сохраняются.
    let (status, _, text) = h
        .ui(
            "POST",
            "/api/fleet",
            Some(
                json!({"enabled": true, "server_url": "https://fleet.example.ru",
                        "point_id": "msk-002", "token": "", "interval_secs": 120}),
            ),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    let saved = AppConfig::load_or_default(&h.config_path)?.fleet;
    assert_eq!(saved.token, TOKEN);
    assert_eq!(saved.server_url, "https://fleet.example.ru/secret-path");
    assert_eq!(saved.point_id, "msk-002");
    assert_eq!(saved.interval_secs, 120);
    // Прочие разделы конфигурации не затронуты.
    let full = AppConfig::load_or_default(&h.config_path)?;
    assert_eq!(full.server.auth_user, "admin");

    let (_, v, text) = h.ui("GET", "/api/fleet", None).await?;
    assert!(
        !text.contains(TOKEN) && !text.contains("secret-path"),
        "{text}"
    );
    assert_eq!(v["point_id"], "msk-002");
    assert_eq!(v["interval_secs"], 120);

    // Ни журналы, ни журнал аудита токен не содержат; в аудите есть запись об изменении.
    let data = h.data_text();
    assert!(!data.contains(TOKEN));
    assert!(data.contains("Мониторинг парка включён"), "{data}");
    h.finish().await;
    Ok(())
}

#[tokio::test]
async fn disabling_releases_update_window_gating() -> TestResult {
    let h = Harness::new()?;
    // Включён и соблюдает окно: автоустановка ждёт первого ответа сервера парка
    // (сервер недоступен — ответа не будет).
    let (status, v, _) = h
        .ui(
            "POST",
            "/api/fleet",
            Some(settings("https://fleet.invalid", "msk-001", TOKEN)),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        v["status"]["autoupdate_window"],
        "ожидается от сервера парка"
    );
    assert!(!h.updater.update_window_allows(chrono::Utc::now()));

    // Без соблюдения окна — ограничения нет.
    let (_, v, _) = h
        .ui(
            "POST",
            "/api/fleet",
            Some(json!({"respect_update_window": false})),
        )
        .await?;
    assert_eq!(v["status"]["autoupdate_window"], Value::Null);
    assert!(h.updater.update_window_allows(chrono::Utc::now()));

    // Снова соблюдает — снова ждёт; выключение снимает ограничение.
    h.ui(
        "POST",
        "/api/fleet",
        Some(json!({"respect_update_window": true})),
    )
    .await?;
    assert!(!h.updater.update_window_allows(chrono::Utc::now()));
    let (_, v, _) = h
        .ui("POST", "/api/fleet", Some(json!({"enabled": false})))
        .await?;
    assert_eq!(v["status"]["enabled"], false);
    assert_eq!(v["status"]["active"], false);
    assert_eq!(v["status"]["autoupdate_window"], Value::Null);
    assert_eq!(v["status"]["autoupdate_deferred"], false);
    assert!(h.updater.update_window_allows(chrono::Utc::now()));
    let (_, upd) = h
        .call(
            "GET",
            "/api/update/status",
            &[("Authorization", AUTH)],
            None,
        )
        .await?;
    let upd: Value = serde_json::from_str(&upd)?;
    assert_eq!(upd["deferred_until_update_window"], false);
    assert_eq!(upd["update_window"], Value::Null);
    h.finish().await;
    Ok(())
}

/// Новые настройки применяются без перезапуска: прежняя отправка останавливается, новая
/// отправляет «пульс» на новый адрес; двух отправок одновременно нет.
#[tokio::test]
async fn reconfigure_restarts_single_sender() -> TestResult {
    let h = Harness::new()?;
    let (addr, seen) = fake_fleet_server().await?;
    let url = format!("http://{addr}");
    let (status, _, _) = h
        .ui("POST", "/api/fleet", Some(settings(&url, "point-a", TOKEN)))
        .await?;
    assert_eq!(status, StatusCode::OK);
    tokio::time::sleep(openkkm_server::fleet::RECONFIGURE_DELAY + Duration::from_secs(2)).await;
    assert_eq!(requests_from(&seen, "point-a"), 1);
    let (_, v, _) = h.ui("GET", "/api/fleet", None).await?;
    assert!(v["last_success_at"].is_string(), "{v}");
    assert_eq!(v["update_window"], "пн 02:00–05:00 (UTC+3)");
    assert_eq!(v["autoupdate_window"], "пн 02:00–05:00 (UTC+3)");

    let (status, _, _) = h
        .ui("POST", "/api/fleet", Some(json!({"point_id": "point-b"})))
        .await?;
    assert_eq!(status, StatusCode::OK);
    // Новая точка: окно прежней не действует до ответа сервера.
    let (_, v, _) = h.ui("GET", "/api/fleet", None).await?;
    assert_eq!(v["point_id"], "point-b");
    assert_eq!(v["last_success_at"], Value::Null);
    assert_eq!(v["autoupdate_window"], "ожидается от сервера парка");
    tokio::time::sleep(openkkm_server::fleet::RECONFIGURE_DELAY + Duration::from_secs(2)).await;
    assert_eq!(requests_from(&seen, "point-b"), 1);
    assert_eq!(
        requests_from(&seen, "point-a"),
        1,
        "прежняя отправка не остановлена"
    );

    // Выключение: обращений больше нет.
    h.ui("POST", "/api/fleet", Some(json!({"enabled": false})))
        .await?;
    let total = seen.lock().map(|v| v.len()).unwrap_or_default();
    tokio::time::sleep(openkkm_server::fleet::RECONFIGURE_DELAY + Duration::from_secs(1)).await;
    assert_eq!(seen.lock().map(|v| v.len()).unwrap_or_default(), total);
    h.finish().await;
    Ok(())
}

#[tokio::test]
async fn test_endpoint_sends_one_heartbeat() -> TestResult {
    let h = Harness::new()?;
    let (addr, seen) = fake_fleet_server().await?;
    // Несохранённые значения формы: мониторинг ещё выключен.
    let mut form = settings(&format!("http://{addr}"), "msk-test", TOKEN);
    form["enabled"] = json!(false);
    let (status, v, text) = h.ui("POST", "/api/fleet/test", Some(form)).await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["update_window"], "пн 02:00–05:00 (UTC+3)");
    assert!(!text.contains(TOKEN));
    let reqs = seen.lock().map(|v| v.clone()).unwrap_or_default();
    assert_eq!(reqs.len(), 1);
    assert!(reqs
        .iter()
        .all(|r| r.to_ascii_lowercase().contains(&format!(
            "authorization: bearer {}",
            TOKEN.to_ascii_lowercase()
        ))));
    // Проверка ничего не сохраняет и автоустановку не ограничивает.
    assert!(!h.config_text().contains(TOKEN));
    assert!(h.updater.update_window_allows(chrono::Utc::now()));

    // Сохранённые настройки с пустым токеном в форме — действующий токен.
    h.ui(
        "POST",
        "/api/fleet",
        Some(settings(&format!("http://{addr}"), "msk-test", TOKEN)),
    )
    .await?;
    let (_, v, _) = h
        .ui("POST", "/api/fleet/test", Some(json!({"token": ""})))
        .await?;
    assert_eq!(v["ok"], true, "{v}");

    // Закрытый порт — понятная ошибка, без токена.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        l.local_addr()?
    };
    let (status, v, text) = h
        .ui(
            "POST",
            "/api/fleet/test",
            Some(json!({"server_url": format!("http://{closed}"), "token": TOKEN})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"], "Нет соединения с сервером парка");
    assert!(!text.contains(TOKEN));
    // Неверные настройки — ошибка без обращения к сети.
    let (_, v, _) = h
        .ui(
            "POST",
            "/api/fleet/test",
            Some(json!({"point_id": "точка 1"})),
        )
        .await?;
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().is_some_and(|e| e.contains("point_id")));
    assert!(!h.data_text().contains(TOKEN));
    h.finish().await;
    Ok(())
}

/// Ревью: при пустом поле токена сохранённый токен уходил на любой новый адрес — и при
/// проверке связи, и при сохранении. Теперь при смене сервера токен вводится заново.
#[tokio::test]
async fn saved_token_is_not_sent_to_a_new_server() -> TestResult {
    let h = Harness::new()?;
    let (status, _, _) = h
        .ui(
            "POST",
            "/api/fleet",
            Some(settings("https://fleet.invalid", "msk-001", TOKEN)),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let before = h.config_text();
    let (evil, seen) = fake_fleet_server().await?;
    let evil_url = format!("http://{evil}");
    for body in [
        json!({"server_url": evil_url}),
        json!({"server_url": evil_url, "token": ""}),
        json!({"server_url": evil_url, "token": "   "}),
    ] {
        let (status, v, text) = h.ui("POST", "/api/fleet/test", Some(body.clone())).await?;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(v["ok"], false, "{v}");
        assert!(
            v["error"]
                .as_str()
                .is_some_and(|e| e.contains("введите токен точки заново")),
            "{v}"
        );
        assert!(!text.contains(TOKEN));
        let (status, v, text) = h.ui("POST", "/api/fleet", Some(body)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert!(
            v["error"]
                .as_str()
                .is_some_and(|e| e.contains("введите токен точки заново")),
            "{v}"
        );
        assert!(!text.contains(TOKEN));
    }
    assert_eq!(
        seen.lock().map(|v| v.len()).unwrap_or_default(),
        0,
        "токен ушёл на новый сервер"
    );
    assert_eq!(h.config_text(), before, "ничего не сохранено");
    // С введённым токеном — проверка идёт, новый токен уходит на новый сервер.
    const NEW_TOKEN: &str = "NEW-FLEET-TOKEN-0123456789abcdef";
    let (_, v, _) = h
        .ui(
            "POST",
            "/api/fleet/test",
            Some(json!({"server_url": evil_url, "token": NEW_TOKEN})),
        )
        .await?;
    assert_eq!(v["ok"], true, "{v}");
    let reqs = seen.lock().map(|v| v.clone()).unwrap_or_default();
    assert_eq!(reqs.len(), 1);
    assert!(reqs
        .iter()
        .all(|r| !r.contains(TOKEN) && r.contains(NEW_TOKEN)));
    h.finish().await;
    Ok(())
}

/// Ревью: частичное изменение считалось от снимка в памяти, и раздел `[fleet]` на диске
/// заменялся целиком — токен, изменённый в файле администратором, затирался прежним.
#[tokio::test]
async fn partial_update_keeps_fields_edited_on_disk() -> TestResult {
    let h = Harness::new()?;
    let (addr, seen) = fake_fleet_server().await?;
    let mut form = settings(&format!("http://{addr}"), "msk-disk", TOKEN);
    form["enabled"] = json!(false);
    let (status, _, _) = h.ui("POST", "/api/fleet", Some(form)).await?;
    assert_eq!(status, StatusCode::OK);
    // Администратор меняет токен прямо в файле.
    const DISK_TOKEN: &str = "DISK-FLEET-TOKEN-0123456789abcdef";
    let mut disk = AppConfig::load_or_default(&h.config_path)?;
    disk.fleet.token = DISK_TOKEN.into();
    disk.save(&h.config_path)?;
    // Из веб-интерфейса меняют только интервал и включают мониторинг.
    let (status, _, text) = h
        .ui(
            "POST",
            "/api/fleet",
            Some(json!({"enabled": true, "interval_secs": 120, "token": ""})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    let saved = AppConfig::load_or_default(&h.config_path)?.fleet;
    assert_eq!(saved.token, DISK_TOKEN, "токен с диска затёрт");
    assert_eq!(saved.interval_secs, 120);
    assert!(saved.enabled);
    assert_eq!(h.mgr.config_snapshot().await.fleet.token, DISK_TOKEN);
    // Отправка запущена с тем, что сохранено.
    tokio::time::sleep(openkkm_server::fleet::RECONFIGURE_DELAY + Duration::from_secs(2)).await;
    let reqs = seen.lock().map(|v| v.clone()).unwrap_or_default();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert!(reqs
        .iter()
        .all(|r| r.contains(DISK_TOKEN) && !r.contains(TOKEN)));
    let (_, v, text) = h.ui("GET", "/api/fleet", None).await?;
    assert!(!text.contains(DISK_TOKEN));
    assert!(v["last_success_at"].is_string(), "{v}");
    h.finish().await;
    Ok(())
}

/// Ревью: «Проверить связь» и сразу «Сохранить» — первый «пульс» новой отправки через
/// 3 с получал 429 (сервер парка принимает не чаще раза в 5 с). Теперь — не раньше 6 с.
#[tokio::test]
async fn save_right_after_test_waits_server_min_gap() -> TestResult {
    let h = Harness::new()?;
    let (addr, seen) = fake_fleet_server().await?;
    let form = settings(&format!("http://{addr}"), "msk-gap", TOKEN);
    let (_, v, _) = h.ui("POST", "/api/fleet/test", Some(form.clone())).await?;
    assert_eq!(v["ok"], true, "{v}");
    let tested = std::time::Instant::now();
    let (status, _, _) = h.ui("POST", "/api/fleet", Some(form)).await?;
    assert_eq!(status, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(4500).saturating_sub(tested.elapsed())).await;
    assert_eq!(
        requests_from(&seen, "msk-gap"),
        1,
        "«пульс» раньше 5 с после проверки"
    );
    tokio::time::sleep(Duration::from_millis(8500).saturating_sub(tested.elapsed())).await;
    assert_eq!(requests_from(&seen, "msk-gap"), 2);
    h.finish().await;
    Ok(())
}

/// Ревью: при повреждённом `openkkm.toml` (незакрытая кавычка в строке токена) ошибка
/// разбора с фрагментом файла — то есть с токеном — возвращалась в ответе `POST /api/fleet`.
#[tokio::test]
async fn broken_config_error_does_not_leak_token() -> TestResult {
    let h = Harness::new()?;
    let (status, _, _) = h
        .ui(
            "POST",
            "/api/fleet",
            Some(settings("https://fleet.example.ru", "msk-001", TOKEN)),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    // Кавычка после токена потеряна (например, правка файла вручную).
    let text = h.config_text();
    let broken = text.replace(&format!("\"{TOKEN}\""), &format!("\"{TOKEN}"));
    assert_ne!(text, broken, "строка токена не найдена");
    std::fs::write(&h.config_path, &broken)?;
    let (status, v, body) = h
        .ui("POST", "/api/fleet", Some(json!({"interval_secs": 120})))
        .await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(v["ok"], false);
    let err = v["error"].as_str().unwrap_or_default();
    assert!(err.contains("строка "), "{err}");
    assert!(!body.contains(TOKEN), "{body}");
    assert!(!body.contains("SECRET-FLEET"), "{body}");
    // Повреждённый файл не перезаписан, а ни журналы, ни аудит токена не содержат.
    assert_eq!(h.config_text(), broken);
    let (_, _, body) = h
        .ui("POST", "/api/fleet/test", Some(json!({"token": ""})))
        .await?;
    assert!(!body.contains(TOKEN), "{body}");
    assert!(!h.data_text().contains(TOKEN));
    h.finish().await;
    Ok(())
}

/// Ревью: адрес с портом 99999 сохранялся (ручная проверка его пропускала), включалось
/// ожидание первого ответа, но HTTP-клиент такой адрес не принимает — автоустановка
/// оставалась заблокированной навсегда. Так же с токеном, недопустимым в заголовке.
#[tokio::test]
async fn unsendable_address_or_token_is_not_saved() -> TestResult {
    let h = Harness::new()?;
    let before = h.config_text();
    for (body, needle) in [
        (
            settings("https://fleet.example.ru:99999", "msk-001", TOKEN),
            "server_url",
        ),
        (
            settings(
                "https://fleet.example.ru",
                "msk-001",
                "SECRET-FLEET-TOKEN-0123456789\u{1}abcdef",
            ),
            "недопустимые символы",
        ),
    ] {
        let (status, v, text) = h.ui("POST", "/api/fleet", Some(body.clone())).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert!(
            v["error"].as_str().is_some_and(|e| e.contains(needle)),
            "{v}"
        );
        assert!(!text.contains("SECRET-FLEET"), "{text}");
        let (_, v, _) = h.ui("POST", "/api/fleet/test", Some(body)).await?;
        assert_eq!(v["ok"], false, "{v}");
    }
    assert_eq!(h.config_text(), before);
    assert!(!h.mgr.config_snapshot().await.fleet.enabled);
    assert!(h.updater.update_window_allows(chrono::Utc::now()));
    h.finish().await;
    Ok(())
}

/// Ревью: две проверки связи подряд получали 429. Теперь вторая ждёт промежутка после
/// первой (сервер видит не чаще раза в 6 с).
#[tokio::test]
async fn two_quick_tests_do_not_hit_rate_limit() -> TestResult {
    let h = Harness::new()?;
    let (addr, seen) = fake_fleet_server().await?;
    let form = settings(&format!("http://{addr}"), "msk-twice", TOKEN);
    let started = std::time::Instant::now();
    let (_, a, _) = h.ui("POST", "/api/fleet/test", Some(form.clone())).await?;
    assert_eq!(a["ok"], true, "{a}");
    let (_, b, _) = h.ui("POST", "/api/fleet/test", Some(form)).await?;
    assert_eq!(b["ok"], true, "{b}");
    assert!(
        started.elapsed() >= Duration::from_millis(5900),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(requests_from(&seen, "msk-twice"), 2);
    h.finish().await;
    Ok(())
}
