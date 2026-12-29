use super::*;
use crate::config::FleetServerConfig;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use std::sync::Mutex;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BOT_TOKEN: &str = "123456:ABC-def_secret";
const WEBHOOK_SECRET: &str = "webhook-secret-value";

fn p(kind: &'static str, num: Option<u32>, severity: Severity, message: &str) -> Problem {
    Problem {
        severity,
        kind,
        num_device: num,
        message: message.into(),
    }
}

fn settings(cycles: u32, delay_secs: i64) -> DebounceSettings {
    DebounceSettings {
        min_severity: Severity::Error,
        confirm_cycles: cycles,
        confirm_delay: chrono::Duration::seconds(delay_secs),
    }
}

fn t(i: i64) -> DateTime<Utc> {
    DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::days(20_000) + chrono::Duration::minutes(i)
}

#[test]
fn problem_must_persist_two_cycles() {
    let mut d = Debouncer::new(settings(2, 0));
    let off = [p(
        "device_offline",
        Some(1),
        Severity::Error,
        "нет связи с устройством",
    )];
    assert!(d.observe("a", "Точка А", &off, t(0)).is_empty());
    let alerts = d.observe("a", "Точка А", &off, t(1));
    assert_eq!(alerts.len(), 1);
    let a = alerts
        .first()
        .cloned()
        .unwrap_or_else(|| alert("x", AlertKind::Resolved));
    assert_eq!(a.kind, AlertKind::Problem);
    assert_eq!(a.point_name, "Точка А");
    assert_eq!(a.num_device, Some(1));
    // Повторно не отправляется.
    assert!(d.observe("a", "Точка А", &off, t(2)).is_empty());
    // Устранение тоже подтверждается двумя циклами.
    assert!(d.observe("a", "Точка А", &[], t(3)).is_empty());
    let alerts = d.observe("a", "Точка А", &[], t(4));
    assert_eq!(
        alerts.iter().map(|a| a.kind).collect::<Vec<_>>(),
        [AlertKind::Resolved]
    );
    assert!(alerts.iter().all(|a| a.message.starts_with("Устранено: ")));
    assert!(d.observe("a", "Точка А", &[], t(5)).is_empty());
}

#[test]
fn flapping_problem_is_not_sent() {
    let mut d = Debouncer::new(settings(2, 0));
    let off = [p("offline", None, Severity::Error, "Нет связи")];
    for i in 0..10 {
        let probs: &[Problem] = if i % 2 == 0 { &off } else { &[] };
        assert!(d.observe("a", "a", probs, t(i)).is_empty(), "цикл {i}");
    }
    // Уже отправленная проблема, которая «мигает», не даёт сообщений об устранении.
    let mut d = Debouncer::new(settings(2, 0));
    d.observe("a", "a", &off, t(0));
    assert_eq!(d.observe("a", "a", &off, t(1)).len(), 1);
    for i in 2..10 {
        let probs: &[Problem] = if i % 2 == 0 { &[] } else { &off };
        assert!(d.observe("a", "a", probs, t(i)).is_empty(), "цикл {i}");
    }
}

#[test]
fn confirm_delay_and_min_severity() {
    let mut d = Debouncer::new(settings(1, 300));
    let warn = [p("paper", Some(1), Severity::Warn, "закончилась лента")];
    for i in 0..20 {
        assert!(
            d.observe("a", "a", &warn, t(i)).is_empty(),
            "предупреждения ниже порога"
        );
    }
    let err = [p("fn_expiring", Some(1), Severity::Error, "ФН истекает")];
    assert!(d.observe("a", "a", &err, t(100)).is_empty());
    assert!(d.observe("a", "a", &err, t(104)).is_empty());
    assert_eq!(d.observe("a", "a", &err, t(105)).len(), 1);

    // Предупреждение → ошибка при min_severity = warn: изменение важности.
    let mut d = Debouncer::new(DebounceSettings {
        min_severity: Severity::Warn,
        ..settings(1, 0)
    });
    let w = [p("fn_expiring", Some(1), Severity::Warn, "через 20 дн.")];
    let e = [p("fn_expiring", Some(1), Severity::Error, "через 5 дн.")];
    assert_eq!(
        d.observe("a", "a", &w, t(0)).first().map(|a| a.kind),
        Some(AlertKind::Problem)
    );
    let alerts = d.observe("a", "a", &e, t(1));
    assert_eq!(alerts.first().map(|a| a.kind), Some(AlertKind::Changed));
    assert!(alerts
        .iter()
        .any(|a| a.message.contains("предупреждение → ошибка")));
}

#[test]
fn seeded_problems_are_not_resent() {
    let mut d = Debouncer::new(settings(2, 0));
    let off = [p("offline", None, Severity::Error, "Нет связи")];
    let known = HashMap::from([("a".to_string(), known_set(&off))]);
    d.seed(&known);
    for i in 0..3 {
        assert!(d.observe("a", "a", &off, t(i)).is_empty());
    }
    d.observe("a", "a", &[], t(3));
    let alerts = d.observe("a", "a", &[], t(4));
    assert_eq!(
        alerts.first().map(|a| a.message.as_str()),
        Some("Связь с точкой восстановлена")
    );
}

#[test]
fn rate_limiter_allows_n_per_minute() {
    let base = Instant::now();
    let at = |s: u64| base + Duration::from_secs(s);
    let mut r = RateLimiter::new(2);
    assert_eq!(r.delay(at(0)), None);
    r.record(at(0));
    assert_eq!(r.delay(at(1)), None);
    r.record(at(1));
    assert_eq!(r.delay(at(10)), Some(Duration::from_secs(50)));
    assert_eq!(r.delay(at(60)), None, "окно в 60 с сдвинулось");
}

fn alert(point: &str, kind: AlertKind) -> Alert {
    Alert {
        at: t(0),
        point_id: point.into(),
        point_name: format!("Магазин {point}"),
        kind,
        problem: "device_offline".into(),
        num_device: Some(1),
        severity: Severity::Error,
        message: "Устройство №1: нет связи с устройством".into(),
        url: Some(format!("https://fleet.example.ru/points/{point}")),
    }
}

#[test]
fn text_groups_events_and_limits_length() {
    let text = format_text(
        &[
            alert("msk-001", AlertKind::Problem),
            alert("spb-001", AlertKind::Resolved),
        ],
        3,
        Some("https://fleet.example.ru"),
    );
    assert!(text.starts_with("OpenKKM · парк касс: 2 события"), "{text}");
    assert!(text.contains("[ОШИБКА] Магазин msk-001 (msk-001)"));
    assert!(text.contains("[УСТРАНЕНО] Магазин spb-001 (spb-001)"));
    assert!(text.contains("https://fleet.example.ru/points/msk-001"));
    assert!(text.contains("пропущено событий — 3"));
    assert!(text.ends_with("Страница парка: https://fleet.example.ru/"));

    let many: Vec<Alert> = (0..25)
        .map(|i| alert(&format!("p-{i}"), AlertKind::Problem))
        .collect();
    let text = format_text(&many, 0, None);
    assert!(text.starts_with("OpenKKM · парк касс: 25 событий"));
    assert!(text.contains("…и ещё 5 событий"));
    assert!(!text.contains("p-21"));

    let mut long = alert("x", AlertKind::Problem);
    long.message = "Я".repeat(10_000);
    assert_eq!(
        format_text(&[long], 0, None).chars().count(),
        MAX_TEXT_CHARS
    );
    assert_eq!(plural_events(1), "событие");
    assert_eq!(plural_events(11), "событий");
    assert_eq!(plural_events(22), "события");
}

// ---------------------------------------------------------------------------
// Поддельный HTTP-сервер (без настоящей сети)

#[derive(Debug, Clone)]
struct Req {
    path: String,
    headers: HeaderMap,
    body: serde_json::Value,
}

#[derive(Clone, Default)]
struct Fake {
    reqs: Arc<Mutex<Vec<Req>>>,
    statuses: Arc<Mutex<VecDeque<u16>>>,
}

impl Fake {
    fn reqs(&self) -> Vec<Req> {
        self.reqs.lock().map(|r| r.clone()).unwrap_or_default()
    }
}

async fn fake_handler(
    State(f): State<Fake>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    if let Ok(mut r) = f.reqs.lock() {
        r.push(Req {
            path: uri.path().to_string(),
            headers,
            body,
        });
    }
    let code = f
        .statuses
        .lock()
        .ok()
        .and_then(|mut s| s.pop_front())
        .unwrap_or(200);
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::OK);
    let reply = serde_json::json!({
        "ok": status.is_success(),
        "description": format!("ошибка {code}, токен {BOT_TOKEN}"),
        "parameters": { "retry_after": 0 },
    });
    let mut res = (status, axum::Json(reply)).into_response();
    if status.is_redirection() {
        res.headers_mut().insert(
            axum::http::header::LOCATION,
            axum::http::HeaderValue::from_static("/moved"),
        );
    }
    res
}

async fn fake(statuses: &[u16]) -> Result<(String, Fake), Box<dyn std::error::Error>> {
    let f = Fake::default();
    if let Ok(mut s) = f.statuses.lock() {
        s.extend(statuses.iter().copied());
    }
    let app = axum::Router::new()
        .fallback(fake_handler)
        .with_state(f.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://{addr}"), f))
}

fn notify_cfg(extra: &str) -> Result<NotifyConfig, String> {
    let text = format!(
        "admin_token_sha256 = \"{}\"\n[notify]\nallow_insecure_http = true\nretries = 2\npublic_url = \"https://fleet.example.ru/\"\n{extra}",
        "a".repeat(64)
    );
    FleetServerConfig::from_toml(&text)?
        .notify
        .ok_or_else(|| "нет [notify]".to_string())
}

fn channels(extra: &str) -> Result<Channels, String> {
    Channels::build(&notify_cfg(extra)?, false, Duration::from_millis(10))
}

fn telegram_cfg(base: &str) -> String {
    format!(
        "[notify.telegram]\nbot_token = \"{BOT_TOKEN}\"\nchat_id = \"-1001234567890\"\nmessage_thread_id = 42\napi_base_url = \"{base}/\"\n"
    )
}

#[tokio::test]
async fn telegram_request_shape() -> TestResult {
    let (base, f) = fake(&[]).await?;
    let ch = channels(&telegram_cfg(&base))?;
    let results = ch
        .send_alerts(&[alert("msk-001", AlertKind::Problem)], 0)
        .await;
    assert!(results.iter().all(|(_, r)| r.is_ok()), "{results:?}");
    let reqs = f.reqs();
    assert_eq!(reqs.len(), 1);
    let r = reqs.first().ok_or("нет запроса")?;
    assert_eq!(r.path, format!("/bot{BOT_TOKEN}/sendMessage"));
    assert_eq!(r.body["chat_id"], "-1001234567890");
    assert_eq!(r.body["message_thread_id"], 42);
    assert_eq!(r.body["disable_web_page_preview"], true);
    assert!(
        r.body.get("parse_mode").is_none(),
        "обычный текст без разметки"
    );
    let text = r.body["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("[ОШИБКА] Магазин msk-001 (msk-001)"),
        "{text}"
    );
    assert!(text.contains("Страница парка: https://fleet.example.ru/"));
    assert!(r
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json")));
    Ok(())
}

#[tokio::test]
async fn telegram_retries_and_hides_token() -> TestResult {
    // 500 → 429 → 200: две повторные попытки, затем успех.
    let (base, f) = fake(&[500, 429]).await?;
    let ch = channels(&telegram_cfg(&base))?;
    let r = ch.send_test().await;
    assert!(r.iter().all(|(_, r)| r.is_ok()), "{r:?}");
    assert_eq!(f.reqs().len(), 3);

    // Все попытки неудачны: ошибка без токена.
    let (base, f) = fake(&[503, 503, 503]).await?;
    let ch = channels(&telegram_cfg(&base))?;
    let r = ch.send_test().await;
    let err = r
        .first()
        .and_then(|(_, r)| r.clone().err())
        .ok_or("ожидалась ошибка")?;
    assert_eq!(f.reqs().len(), 3, "retries = 2 → три попытки");
    assert!(
        !err.contains(BOT_TOKEN) && !err.contains("ABC-def"),
        "{err}"
    );
    assert!(err.contains("503"), "{err}");
    assert!(!format!("{ch:?}").contains("ABC-def"), "токен не в Debug");

    // 400 не повторяется, 302 не выполняется.
    let (base, f) = fake(&[400]).await?;
    let r = channels(&telegram_cfg(&base))?.send_test().await;
    assert!(r.iter().all(|(_, r)| r.is_err()));
    assert_eq!(f.reqs().len(), 1);
    let (base, f) = fake(&[302]).await?;
    let r = channels(&telegram_cfg(&base))?.send_test().await;
    let err = r
        .first()
        .and_then(|(_, r)| r.clone().err())
        .unwrap_or_default();
    assert!(err.contains("перенаправления"), "{err}");
    assert_eq!(f.reqs().len(), 1, "по адресу /moved не переходим");

    // Сервер недоступен: ошибка сети без адреса с токеном.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = closed.local_addr()?;
    drop(closed);
    let mut ch = channels(&telegram_cfg(&format!("http://{addr}")))?;
    ch.retries = 0; // на Windows отказ в соединении приходит только через ~2 с
    let r = ch.send_test().await;
    let err = r
        .first()
        .and_then(|(_, r)| r.clone().err())
        .unwrap_or_default();
    assert!(err.contains("ошибка сети"), "{err}");
    assert!(!err.contains("ABC-def"), "{err}");
    Ok(())
}

#[tokio::test]
async fn webhook_posts_json_with_bearer() -> TestResult {
    let (base, f) = fake(&[]).await?;
    let ch = channels(&format!(
        "[notify.webhook]\nurl = \"{base}/hook\"\nsecret = \"{WEBHOOK_SECRET}\"\n"
    ))?;
    let r = ch
        .send_alerts(
            &[
                alert("msk-001", AlertKind::Problem),
                alert("spb-001", AlertKind::Resolved),
            ],
            1,
        )
        .await;
    assert!(r.iter().all(|(_, r)| r.is_ok()), "{r:?}");
    let reqs = f.reqs();
    let req = reqs.first().ok_or("нет запроса")?;
    assert_eq!(req.path, "/hook");
    assert_eq!(
        req.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some(format!("Bearer {WEBHOOK_SECRET}").as_str())
    );
    assert_eq!(req.body["source"], "openkkm-fleet-server");
    assert_eq!(req.body["dropped"], 1);
    assert_eq!(req.body["events"][0]["point_id"], "msk-001");
    assert_eq!(req.body["events"][0]["kind"], "problem");
    assert_eq!(req.body["events"][1]["kind"], "resolved");
    assert_eq!(req.body["events"][0]["severity"], "error");
    assert!(req.body["text"]
        .as_str()
        .is_some_and(|t| t.contains("2 события")));
    Ok(())
}

#[tokio::test]
async fn webhook_url_is_used_exactly_as_given() -> TestResult {
    // Перенаправления не выполняются, поэтому «/alerts/» и «/alerts» — разные адреса.
    let (base, f) = fake(&[]).await?;
    let ch = channels(&format!("[notify.webhook]\nurl = \"{base}/alerts/\"\n"))?;
    let r = ch.send_test().await;
    assert!(r.iter().all(|(_, r)| r.is_ok()), "{r:?}");
    let (base2, f2) = fake(&[]).await?;
    channels(&format!("[notify.webhook]\nurl = \"{base2}/alerts\"\n"))?
        .send_test()
        .await;
    assert_eq!(
        f.reqs().first().map(|r| r.path.clone()).as_deref(),
        Some("/alerts/")
    );
    assert_eq!(
        f2.reqs().first().map(|r| r.path.clone()).as_deref(),
        Some("/alerts")
    );
    Ok(())
}

#[tokio::test]
async fn secrets_from_env_and_file() -> TestResult {
    let dir = std::env::temp_dir().join(format!("openkkm-fleet-notify-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("bot-token");
    std::fs::write(&file, format!("{BOT_TOKEN}\n"))?;
    let (base, f) = fake(&[]).await?;
    let path = file.display().to_string().replace('\\', "/");
    let ch = channels(&format!(
        "[notify.telegram]\nbot_token_file = \"{path}\"\nchat_id = \"@openkkm_alerts\"\napi_base_url = \"{base}\"\n"
    ))?;
    ch.send_test().await;
    assert_eq!(
        f.reqs().first().map(|r| r.path.clone()),
        Some(format!("/bot{BOT_TOKEN}/sendMessage"))
    );
    let _ = std::fs::remove_dir_all(&dir);

    // Переменная окружения не задана — понятная ошибка без значения.
    let err = channels(
        "[notify.telegram]\nbot_token_env = \"OPENKKM_FLEET_TEST_NO_SUCH_VAR\"\nchat_id = \"1\"\n",
    )
    .err()
    .unwrap_or_default();
    assert!(err.contains("OPENKKM_FLEET_TEST_NO_SUCH_VAR"), "{err}");
    // Два источника сразу и отсутствие токена — ошибка конфигурации.
    assert!(notify_cfg(&format!(
        "[notify.telegram]\nbot_token = \"{BOT_TOKEN}\"\nbot_token_env = \"X\"\nchat_id = \"1\"\n"
    ))
    .is_err());
    assert!(notify_cfg("[notify.telegram]\nchat_id = \"1\"\n").is_err());
    // Некорректный токен бота отклоняется (защита адреса запроса).
    assert!(channels("[notify.telegram]\nbot_token = \"a/b?c#d\"\nchat_id = \"1\"\n").is_err());
    Ok(())
}

#[tokio::test]
async fn sender_groups_events_and_respects_rate_limit() -> TestResult {
    let (base, f) = fake(&[]).await?;
    let ch = Arc::new(channels(&telegram_cfg(&base))?);
    let n = Notifier::spawn(
        Arc::clone(&ch),
        SenderSettings {
            group: Duration::from_millis(200),
            max_per_minute: 1,
            queue_size: 100,
        },
    );
    for i in 0..3 {
        n.push(Alert {
            url: None,
            ..alert(&format!("p-{i}"), AlertKind::Problem)
        });
    }
    for _ in 0..100 {
        if !f.reqs().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let reqs = f.reqs();
    assert_eq!(reqs.len(), 1, "три события — одно сообщение");
    let text = reqs
        .first()
        .and_then(|r| r.body["text"].as_str().map(str::to_string))
        .unwrap_or_default();
    assert!(text.contains("3 события") && text.contains("p-2"), "{text}");
    assert!(
        text.contains("https://fleet.example.ru/points/p-0"),
        "ссылка на страницу точки: {text}"
    );
    // Второе сообщение — не раньше чем через минуту (max_per_minute = 1).
    n.push(alert("p-9", AlertKind::Resolved));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(f.reqs().len(), 1);
    Ok(())
}

#[test]
fn queue_overflow_is_counted() -> Result<(), String> {
    let (tx, _rx) = mpsc::channel(2);
    let n = Notifier {
        tx,
        dropped: Arc::new(AtomicU64::new(0)),
        public_url: None,
    };
    for i in 0..5 {
        n.push(alert(&format!("p-{i}"), AlertKind::Problem));
    }
    assert_eq!(n.dropped.load(Ordering::Acquire), 3);
    Ok(())
}
