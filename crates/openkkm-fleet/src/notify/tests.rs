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
        Some("https://fleet.example.ru/"),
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
    let text = format_text(&[long], 0, None);
    assert!(text.chars().count() <= MAX_TEXT_CHARS);
    assert!(text.contains(&format!("{}…", "Я".repeat(MAX_EVENT_CHARS - 1))));
    assert_eq!(plural_events(1), "событие");
    assert_eq!(plural_events(11), "событий");
    assert_eq!(plural_events(22), "события");
}

#[test]
fn long_text_keeps_trailer_and_whole_events() {
    // 15 событий по ~600 символов не помещаются в 4000: окончание сохраняется целиком.
    let many: Vec<Alert> = (0..15)
        .map(|i| {
            let mut a = alert(&format!("p-{i}"), AlertKind::Problem);
            a.message = format!("событие {i}: {}", "ж".repeat(600));
            a
        })
        .collect();
    let text = format_text(&many, 7, Some("https://fleet.example.ru/"));
    assert!(text.chars().count() <= MAX_TEXT_CHARS);
    let shown = (0..15)
        .filter(|i| text.contains(&format!("(p-{i})\n")))
        .count();
    assert!(shown > 0 && shown < 15, "{shown}");
    let rest = 15 - shown;
    assert!(
        text.contains(&format!("…и ещё {rest} {}", plural_events(rest))),
        "{text}"
    );
    assert!(text.contains("пропущено событий — 7"));
    assert!(text.ends_with("Страница парка: https://fleet.example.ru/"));
    // Каждое показанное событие — целиком, вместе со ссылкой.
    for i in 0..shown {
        assert!(text.contains(&format!(
            "событие {i}: {}\nhttps://fleet.example.ru/points/p-{i}",
            "ж".repeat(600)
        )));
    }
}

#[test]
fn links_are_built_from_parsed_url() -> Result<(), String> {
    let base = crate::config::parse_public_url("https://fleet.example.ru/kkm")?;
    assert_eq!(
        fleet_link(&base).as_deref(),
        Some("https://fleet.example.ru/kkm/")
    );
    assert_eq!(
        point_link(&base, "msk-001").as_deref(),
        Some("https://fleet.example.ru/kkm/points/msk-001")
    );
    let root = crate::config::parse_public_url("https://fleet.example.ru/")?;
    assert_eq!(
        point_link(&root, "a b").as_deref(),
        Some("https://fleet.example.ru/points/a%20b")
    );
    assert_eq!(
        fleet_link(&root).as_deref(),
        Some("https://fleet.example.ru/")
    );
    Ok(())
}

#[test]
fn escalation_is_one_change_without_resolved() {
    let mut d = Debouncer::new(settings(1, 0));
    let expiring = [p(
        "fn_expiring",
        Some(1),
        Severity::Error,
        "ФН истекает через 1 дн.",
    )];
    let expired = [p("fn_expired", Some(1), Severity::Error, "срок ФН истёк")];
    assert_eq!(d.observe("a", "a", &expiring, t(0)).len(), 1);
    let alerts = d.observe("a", "a", &expired, t(1));
    assert_eq!(
        alerts
            .iter()
            .map(|a| (a.kind, a.problem.as_str()))
            .collect::<Vec<_>>(),
        [(AlertKind::Changed, "fn_expired")]
    );
    assert!(alerts
        .iter()
        .all(|a| a.message == "Ухудшение: срок ФН истёк"));
    assert!(d.observe("a", "a", &expired, t(2)).is_empty());
    assert_eq!(
        d.notified_set("a")
            .get("fn_expiring#1")
            .map(|k| k.problem.as_str()),
        Some("fn_expired")
    );

    // Устройство: работает с ошибками → нет связи (min_severity = warn).
    let mut d = Debouncer::new(DebounceSettings {
        min_severity: Severity::Warn,
        ..settings(1, 0)
    });
    let degraded = [p(
        "device_degraded",
        Some(2),
        Severity::Warn,
        "работает с ошибками",
    )];
    let offline = [p("device_offline", Some(2), Severity::Error, "нет связи")];
    d.observe("a", "a", &degraded, t(0));
    let kinds: Vec<_> = d
        .observe("a", "a", &offline, t(1))
        .into_iter()
        .map(|a| (a.kind, a.message))
        .collect();
    assert_eq!(
        kinds,
        [(AlertKind::Changed, "Ухудшение: нет связи".to_string())]
    );
    let kinds: Vec<_> = d
        .observe("a", "a", &degraded, t(2))
        .into_iter()
        .map(|a| a.kind)
        .collect();
    assert_eq!(kinds, [AlertKind::Changed], "улучшение — не «устранено»");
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
    /// Ответы как есть (код, тело) — раньше `statuses`.
    raw: Arc<Mutex<VecDeque<(u16, &'static str)>>>,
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
    if let Some((code, text)) = f.raw.lock().ok().and_then(|mut r| r.pop_front()) {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::OK);
        return (status, text).into_response();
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

fn push_raw(f: &Fake, replies: &[(u16, &'static str)]) {
    if let Ok(mut r) = f.raw.lock() {
        r.extend(replies.iter().copied());
    }
}

#[tokio::test]
async fn telegram_success_requires_ok_true() -> TestResult {
    // 200 без «ok: true» (HTML промежуточного сервера, «ok: false» без кода) — не доставка,
    // попытка повторяется; затем настоящий ответ Bot API.
    let (base, f) = fake(&[]).await?;
    push_raw(
        &f,
        &[
            (200, "<html>шлюз</html>"),
            (200, r#"{"ok":false,"description":"нет"}"#),
        ],
    );
    let ch = channels(&telegram_cfg(&base))?;
    let r = ch.send_test().await;
    assert!(r.iter().all(|(_, r)| r.is_ok()), "{r:?}");
    assert_eq!(f.reqs().len(), 3);

    // Все попытки — 200 без «ok: true»: не доставлено.
    let (base, f) = fake(&[]).await?;
    push_raw(&f, &[(200, "<html></html>"), (200, "{}"), (200, "")]);
    let r = channels(&telegram_cfg(&base))?.send_test().await;
    let err = r
        .first()
        .and_then(|(_, r)| r.clone().err())
        .ok_or("ожидалась ошибка")?;
    assert_eq!(f.reqs().len(), 3, "{err}");

    // 200 с «ok: false» и error_code 400 — не повторяется; 429 — повторяется.
    let (base, f) = fake(&[]).await?;
    push_raw(
        &f,
        &[(
            200,
            r#"{"ok":false,"error_code":400,"description":"Bad Request"}"#,
        )],
    );
    let r = channels(&telegram_cfg(&base))?.send_test().await;
    let err = r
        .first()
        .and_then(|(_, r)| r.clone().err())
        .ok_or("ожидалась ошибка")?;
    assert!(err.contains("400"), "{err}");
    assert_eq!(f.reqs().len(), 1);
    let (base, f) = fake(&[]).await?;
    push_raw(
        &f,
        &[(
            200,
            r#"{"ok":false,"error_code":429,"parameters":{"retry_after":0}}"#,
        )],
    );
    let r = channels(&telegram_cfg(&base))?.send_test().await;
    assert!(r.iter().all(|(_, r)| r.is_ok()), "{r:?}");
    assert_eq!(f.reqs().len(), 2);

    // Webhook: любой ответ 2xx — доставка.
    let (base, f) = fake(&[]).await?;
    push_raw(&f, &[(204, "")]);
    let r = channels(&format!("[notify.webhook]\nurl = \"{base}/hook\"\n"))?
        .send_test()
        .await;
    assert!(r.iter().all(|(_, r)| r.is_ok()), "{r:?}");
    assert_eq!(f.reqs().len(), 1);
    Ok(())
}

#[tokio::test]
async fn telegram_endpoint_is_built_from_segments() -> TestResult {
    let (base, f) = fake(&[]).await?;
    let ch = channels(&format!(
        "[notify.telegram]\nbot_token = \"{BOT_TOKEN}\"\nchat_id = \"1\"\napi_base_url = \"{base}/relay/tg\"\n"
    ))?;
    ch.send_test().await;
    assert_eq!(
        f.reqs().first().map(|r| r.path.clone()),
        Some(format!("/relay/tg/bot{BOT_TOKEN}/sendMessage"))
    );
    // Параметры и фрагмент в адресе Bot API отклоняются: токен не попадает в параметры.
    for bad in [format!("{base}/?x="), format!("{base}/#x")] {
        let err = channels(&format!(
            "[notify.telegram]\nbot_token = \"{BOT_TOKEN}\"\nchat_id = \"1\"\napi_base_url = \"{bad}\"\n"
        ))
        .err()
        .unwrap_or_default();
        assert!(err.contains("telegram.api_base_url"), "{bad}: {err}");
    }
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

/// Состояние сервера с точками `p-0`…`p-2` и разделом `[notify]` (каналы — в `extra`).
fn fleet(extra: &str) -> Result<Arc<FleetState>, String> {
    let mut text = format!("admin_token_sha256 = \"{}\"\n", "a".repeat(64));
    for i in 0..3 {
        text.push_str(&format!(
            "[[points]]\nid = \"p-{i}\"\ntoken_sha256 = \"{}\"\n",
            "b".repeat(64)
        ));
    }
    text.push_str(&format!(
        "[notify]\nallow_insecure_http = true\nretries = 2\npublic_url = \"https://fleet.example.ru/\"\n{extra}"
    ));
    Ok(FleetState::new(FleetServerConfig::from_toml(&text)?))
}

fn fleet_channels(st: &FleetState) -> Result<Arc<Channels>, String> {
    let n = st.config().notify.as_ref().ok_or("нет [notify]")?;
    Ok(Arc::new(Channels::build(
        n,
        false,
        Duration::from_millis(10),
    )?))
}

fn senders(group_ms: u64, max_per_minute: u32) -> SenderSettings {
    SenderSettings {
        group: Duration::from_millis(group_ms),
        max_per_minute,
        queue_size: 100,
    }
}

async fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..250 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    done()
}

fn texts(f: &Fake) -> Vec<String> {
    f.reqs()
        .iter()
        .map(|r| r.body["text"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn sender_groups_events_and_respects_rate_limit() -> TestResult {
    let (base, f) = fake(&[]).await?;
    let st = fleet(&telegram_cfg(&base))?;
    let tasks = spawn_senders(Arc::clone(&st), fleet_channels(&st)?, senders(200, 1));
    let mut alerts: Vec<Alert> = (0..3)
        .map(|i| Alert {
            url: None,
            ..alert(&format!("p-{i}"), AlertKind::Problem)
        })
        .collect();
    st.commit_alerts(HashMap::new(), &mut alerts, 0);
    assert!(wait_for(|| !f.reqs().is_empty()).await);
    let reqs = f.reqs();
    assert_eq!(reqs.len(), 1, "три события — одно сообщение");
    let text = texts(&f).concat();
    assert!(text.contains("3 события") && text.contains("p-2"), "{text}");
    assert!(
        text.contains("https://fleet.example.ru/points/p-0"),
        "ссылка на страницу точки: {text}"
    );
    assert!(
        wait_for(|| st.outbox_len(CHANNEL_TELEGRAM) == 0).await,
        "доставленное удаляется из очереди"
    );
    // Второе сообщение — не раньше чем через минуту (max_per_minute = 1).
    st.commit_alerts(HashMap::new(), &mut [alert("p-9", AlertKind::Resolved)], 0);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(f.reqs().len(), 1);
    assert_eq!(st.outbox_len(CHANNEL_TELEGRAM), 1, "событие ждёт в очереди");
    for t in tasks {
        t.abort();
    }
    Ok(())
}

#[tokio::test]
async fn failed_delivery_stays_queued_and_is_retried() -> TestResult {
    // retries = 2: первый пакет не доставлен ни с одной из трёх попыток.
    let (base, f) = fake(&[503, 503, 503]).await?;
    let st = fleet(&telegram_cfg(&base))?;
    let tasks = spawn_senders(Arc::clone(&st), fleet_channels(&st)?, senders(0, 60));
    st.commit_alerts(HashMap::new(), &mut [alert("p-0", AlertKind::Problem)], 0);
    assert!(wait_for(|| f.reqs().len() >= 4).await, "{}", f.reqs().len());
    assert!(wait_for(|| st.outbox_len(CHANNEL_TELEGRAM) == 0).await);
    assert!(texts(&f).iter().all(|t| t.contains("Магазин p-0")));
    for t in tasks {
        t.abort();
    }
    Ok(())
}

#[tokio::test]
async fn undelivered_events_survive_restart() -> TestResult {
    let dir = std::env::temp_dir().join(format!(
        "openkkm-fleet-outbox-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("state.json");
    // Канал недоступен: сервер останавливается, пока событие не доставлено.
    let (base, f) = fake(&[503; 50]).await?;
    let st = fleet(&telegram_cfg(&base))?;
    let tasks = spawn_senders(Arc::clone(&st), fleet_channels(&st)?, senders(0, 60));
    let mut d = Debouncer::new(settings(1, 0));
    let results = vec![(
        "p-0".to_string(),
        vec![p("offline", None, Severity::Error, "Нет связи")],
    )];
    assert_eq!(d.observe_fleet(&st, &results, t(0)).len(), 1);
    assert!(wait_for(|| !f.reqs().is_empty()).await);
    crate::server::stop_and_persist(&st, tasks, &path).await?;
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    assert_eq!(raw["outbox"]["telegram"]["events"][0]["point_id"], "p-0");

    // Перезапуск: канал снова работает, недоставленное уходит сразу.
    let (base, f2) = fake(&[]).await?;
    let restarted = fleet(&telegram_cfg(&base))?;
    restarted.load(&path)?;
    assert_eq!(restarted.outbox_len(CHANNEL_TELEGRAM), 1);
    let tasks = spawn_senders(
        Arc::clone(&restarted),
        fleet_channels(&restarted)?,
        senders(0, 60),
    );
    assert!(wait_for(|| !f2.reqs().is_empty()).await);
    let text = texts(&f2).concat();
    assert!(text.contains("[ОШИБКА] p-0\nНет связи"), "{text}");
    assert!(wait_for(|| restarted.outbox_len(CHANNEL_TELEGRAM) == 0).await);
    // Отправленное после перезапуска заново не формируется.
    let mut d = Debouncer::new(settings(1, 0));
    d.seed(&restarted.notified_snapshot().unwrap_or_default());
    assert!(d.observe_fleet(&restarted, &results, t(1)).is_empty());
    for t in tasks {
        t.abort();
    }
    // Канал убран из конфигурации — его очередь отбрасывается.
    restarted.commit_alerts(HashMap::new(), &mut [alert("p-1", AlertKind::Problem)], 0);
    assert_eq!(restarted.outbox_len(CHANNEL_TELEGRAM), 1);
    restarted.register_outbox(&[CHANNEL_WEBHOOK], 100);
    assert_eq!(restarted.outbox_len(CHANNEL_TELEGRAM), 0);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn full_queue_defers_events_instead_of_losing_them() -> Result<(), String> {
    const T: &str = CHANNEL_TELEGRAM;
    let st = fleet(&telegram_cfg("http://127.0.0.1:9"))?;
    let _wakes = st.register_outbox(&[T], 10);
    let mut d = Debouncer::new(settings(1, 0));
    let results: Vec<(String, Vec<Problem>)> = (0..15)
        .map(|i| {
            (
                format!("x-{i}"),
                vec![p("offline", None, Severity::Error, "Нет связи")],
            )
        })
        .collect();
    assert_eq!(d.observe_fleet(&st, &results, t(0)).len(), 10);
    assert_eq!(st.outbox_len(T), 10);
    assert!(
        d.observe_fleet(&st, &results, t(1)).is_empty(),
        "очередь заполнена — события откладываются"
    );
    let notified = st.notified_snapshot().unwrap_or_default();
    assert_eq!(
        notified.values().filter(|s| !s.is_empty()).count(),
        10,
        "отложенные не отмечены как сообщённые"
    );
    // Доставлено 10 — остальные 5 формируются на следующем пересчёте.
    let (batch, last, dropped) = st.outbox_peek(T, MAX_BATCH).ok_or("пусто")?;
    assert_eq!((batch.len(), dropped), (10, 0));
    st.outbox_ack(T, last, dropped);
    assert_eq!(d.observe_fleet(&st, &results, t(2)).len(), 5);
    // Канал неисправен: его очередь не задерживает события (иначе один сломанный канал
    // остановил бы все), самые старые отбрасываются с учётом в следующем сообщении.
    st.outbox_failed(T);
    let healed: Vec<(String, Vec<Problem>)> = results
        .iter()
        .map(|(id, _)| (id.clone(), Vec::new()))
        .collect();
    assert_eq!(d.observe_fleet(&st, &healed, t(3)).len(), 15);
    assert_eq!(st.outbox_len(T), 10);
    let (_, _, dropped) = st.outbox_peek(T, MAX_BATCH).ok_or("пусто")?;
    assert_eq!(dropped, 10);
    Ok(())
}

#[test]
fn deferred_event_that_disappears_is_counted_as_dropped() -> TestResult {
    const T: &str = CHANNEL_TELEGRAM;
    let st = fleet(&telegram_cfg("http://127.0.0.1:9"))?;
    let _wakes = st.register_outbox(&[T], 10);
    let mut d = Debouncer::new(settings(2, 0));
    let offline = || vec![p("offline", None, Severity::Error, "Нет связи")];
    // Очередь исправного канала заполнена (отправка ограничена max_per_minute).
    let mut results: Vec<(String, Vec<Problem>)> =
        (0..10).map(|i| (format!("x-{i}"), offline())).collect();
    d.observe_fleet(&st, &results, t(0));
    assert_eq!(d.observe_fleet(&st, &results, t(1)).len(), 10);
    // Точка y пропала, проблема подтверждена, но места нет — событие отложено…
    results.push(("y".to_string(), offline()));
    assert!(d.observe_fleet(&st, &results, t(2)).is_empty());
    assert!(d.observe_fleet(&st, &results, t(3)).is_empty());
    let dropped = |st: &FleetState| st.outbox_peek(T, MAX_BATCH).map(|(_, _, n)| n);
    assert_eq!(
        dropped(&st),
        Some(0),
        "пока проблема есть — только отложено"
    );
    // …и точка вернулась раньше, чем освободилось место: событие учтено как пропущенное.
    if let Some((_, problems)) = results.last_mut() {
        problems.clear();
    }
    assert!(d.observe_fleet(&st, &results, t(4)).is_empty());
    assert_eq!(dropped(&st), Some(1));
    assert!(d.observe_fleet(&st, &results, t(5)).is_empty());
    assert_eq!(dropped(&st), Some(1), "учитывается один раз");

    // Счётчик сохраняется вместе с очередью.
    let dir = std::env::temp_dir().join(format!(
        "openkkm-fleet-lost-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("state.json");
    st.persist_if_dirty(&path)?;
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(raw["outbox"][T]["dropped"], 1);

    // Отложено устранение уже сообщённой проблемы, а проблема вернулась — тоже пропуск.
    let (batch, last, n) = st.outbox_peek(T, MAX_BATCH).ok_or("пусто")?;
    assert_eq!(batch.len(), 10);
    st.outbox_ack(T, last, n);
    let mut d = Debouncer::new(settings(1, 0));
    let mut points: Vec<(String, Vec<Problem>)> =
        (0..10).map(|i| (format!("z-{i}"), offline())).collect();
    points.push(("w".to_string(), offline()));
    assert_eq!(d.observe_fleet(&st, &points, t(10)).len(), 10);
    assert_eq!(d.observe_fleet(&st, &points, t(11)).len(), 0);
    let (batch, last, n) = st.outbox_peek(T, MAX_BATCH).ok_or("пусто")?;
    st.outbox_ack(T, last, n);
    assert_eq!(batch.len(), 10);
    assert_eq!(d.observe_fleet(&st, &points, t(12)).len(), 1, "w сообщена");
    // Заполнить очередь снова.
    let fill: Vec<(String, Vec<Problem>)> = (0..9).map(|i| (format!("v-{i}"), offline())).collect();
    assert_eq!(d.observe_fleet(&st, &fill, t(13)).len(), 9);
    assert_eq!(st.outbox_len(T), 10);
    let mut w = vec![("w".to_string(), Vec::new())];
    assert!(
        d.observe_fleet(&st, &w, t(14)).is_empty(),
        "устранение отложено"
    );
    if let Some((_, problems)) = w.last_mut() {
        *problems = offline();
    }
    assert!(d.observe_fleet(&st, &w, t(15)).is_empty());
    assert_eq!(dropped(&st), Some(1));
    Ok(())
}

fn email_cfg(port: u16) -> String {
    format!(
        r#"[notify.email]
smtp_host="127.0.0.1"
smtp_port={port}
tls="none"
from="fleet@example.org"
to=["a@example.org","b@example.org"]
username="sender"
password="secret-pass"
"#
    )
}

#[test]
fn email_defaults_and_injection() -> TestResult {
    let base = email_cfg(123)
        .replace("smtp_port=123\n", "")
        .replace("tls=\"none\"\n", "");
    for (mode, port) in [("", 587), ("tls", 465), ("none", 25)] {
        let text = if mode.is_empty() {
            base.clone()
        } else {
            format!("{base}tls=\"{mode}\"")
        };
        let cfg = notify_cfg(&text)?.email.ok_or("нет почты")?;
        assert_eq!(cfg.smtp_port, port);
        assert!(!format!("{cfg:?}").contains("secret-pass"));
    }
    for field in [
        "127.0.0.1",
        "sender",
        "fleet@example.org",
        "a@example.org",
        "secret-pass",
    ] {
        for ctl in [r"\r", r"\n", r"\u0000"] {
            let err = notify_cfg(&base.replace(field, &format!("{field}{ctl}")))
                .err()
                .ok_or("принят управляющий символ")?;
            assert!(!err.contains("secret-pass"));
        }
    }
    for extra in [
        "subject_prefix=\"x\\nBcc: y\"",
        "password_env=\"X\"",
        "unknown=1",
        "smtp_port=0",
    ] {
        assert!(notify_cfg(&format!("{base}{extra}")).is_err());
    }
    let mut cfg = notify_cfg(&email_cfg(123))?;
    cfg.allow_insecure_http = false;
    assert!(cfg.validate().is_err());
    assert_eq!(smtp::stuff(".один\r\n..два\r\n."), "..один\r\n...два\r\n..");
    Ok(())
}

#[tokio::test]
async fn smtp_protocol_retries_and_redaction() -> TestResult {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let ch = channels(&email_cfg(listener.local_addr()?.port()))?;
    let server = tokio::spawn(async move {
        for status in [451, 235, 535] {
            let (socket, _) = listener.accept().await?;
            let mut socket = BufReader::new(socket);
            socket.write_all(b"220 localhost\r\n").await?;
            let mut buf = String::new();
            socket.read_line(&mut buf).await?;
            assert!(buf.starts_with("EHLO "));
            socket
                .write_all(b"250-localhost\r\n250 AUTH PLAIN LOGIN\r\n")
                .await?;
            buf.clear();
            socket.read_line(&mut buf).await?;
            assert_eq!(
                buf,
                format!("AUTH PLAIN {}\r\n", B64.encode(b"\0sender\0secret-pass"))
            );
            socket
                .write_all(format!("{status} secret-pass\r\n").as_bytes())
                .await?;
            if status != 235 {
                continue;
            }
            for (cmd, code) in [
                ("MAIL FROM:<fleet@example.org>", 250),
                ("RCPT TO:<a@example.org>", 250),
                ("RCPT TO:<b@example.org>", 250),
                ("DATA", 354),
            ] {
                buf.clear();
                socket.read_line(&mut buf).await?;
                assert_eq!(buf, format!("{cmd}\r\n"));
                socket
                    .write_all(format!("{code} OK\r\n").as_bytes())
                    .await?;
            }
            buf.clear();
            while !buf.ends_with("\r\n.\r\n") {
                assert_ne!(socket.read_line(&mut buf).await?, 0);
            }
            let (headers, body) = buf.split_once("\r\n\r\n").ok_or("нет тела")?;
            assert!(headers.contains("Content-Transfer-Encoding: base64"));
            let encoded = headers
                .split("Subject: =?UTF-8?B?")
                .nth(1)
                .and_then(|v| v.split("?=").next())
                .ok_or("нет темы")?;
            assert!(String::from_utf8(B64.decode(encoded)?)?.contains("[OpenKKM Парк]"));
            assert!(String::from_utf8(
                B64.decode(body.trim_end_matches("\r\n.\r\n").replace("\r\n", ""))?
            )?
            .contains("проверка уведомлений"));
            socket.write_all(b"250 OK\r\n").await?;
            buf.clear();
            socket.read_line(&mut buf).await?;
            assert_eq!(buf, "QUIT\r\n");
            socket.write_all(b"221 OK\r\n").await?;
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    });
    let mut result = ch.send_test().await;
    result.pop().ok_or("нет результата")?.1?;
    let err = ch
        .send_test()
        .await
        .pop()
        .ok_or("нет результата")?
        .1
        .err()
        .ok_or("ожидался отказ")?;
    assert!(err.contains("535") && !err.contains("secret-pass"));
    server.await?.map_err(|e| e.to_string())?;
    Ok(())
}

#[tokio::test]
async fn smtp_outbox_survives_restart_and_stops_on_permanent_failure() -> TestResult {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let cfg = email_cfg(listener.local_addr()?.port());
    let st = fleet(&cfg)?;
    let tasks = spawn_senders(st.clone(), fleet_channels(&st)?, senders(0, 60));
    st.commit_alerts(HashMap::new(), &mut [alert("p-0", AlertKind::Problem)], 0);
    for _ in 0..3 {
        let (mut socket, _) =
            tokio::time::timeout(Duration::from_secs(3), listener.accept()).await??;
        socket.write_all(b"421 busy\r\n").await?;
    }
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    let path = std::env::temp_dir().join(crate::auth::generate_token()?);
    st.persist_if_dirty(&path)?;
    let restarted = fleet(&cfg)?;
    restarted.load(&path)?;
    std::fs::remove_file(path)?;
    assert_eq!(restarted.outbox_len(CHANNEL_EMAIL), 1);
    let tasks = spawn_senders(
        restarted.clone(),
        fleet_channels(&restarted)?,
        senders(0, 60),
    );
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await??;
    socket.write_all(b"554 rejected\r\n").await?;
    assert!(wait_for(|| restarted.outbox_len(CHANNEL_EMAIL) == 0).await);
    for task in tasks {
        task.abort();
    }
    Ok(())
}

#[tokio::test]
async fn smtp_starttls_refusal_never_sends_credentials() -> TestResult {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let ch =
        channels(&email_cfg(listener.local_addr()?.port()).replace("\"none\"", "\"starttls\""))?;
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await?;
        let mut io = BufReader::new(socket);
        io.write_all(b"220 localhost\r\n").await?;
        let mut line = String::new();
        io.read_line(&mut line).await?;
        assert!(line.starts_with("EHLO "));
        io.write_all(b"250-STARTTLS\r\n250 AUTH PLAIN\r\n").await?;
        line.clear();
        io.read_line(&mut line).await?;
        assert_eq!(line, "STARTTLS\r\n");
        io.write_all(b"502 unavailable\r\n").await?;
        line.clear();
        assert_eq!(io.read_line(&mut line).await?, 0);
        Ok::<_, std::io::Error>(())
    });
    let outcome = ch.send_test().await.pop().ok_or("нет результата")?.1;
    assert!(outcome.is_err_and(|e| e.contains("502")));
    server.await??;
    Ok(())
}
