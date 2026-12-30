//! Драйвер АТОЛ Онлайн против имитации сервиса v5 (локальный HTTP-сервер): успешный чек,
//! ошибка проверки, истечение токена, тайм-аут → `Indeterminate` с фоновым выяснением
//! исхода, повтор с тем же `IdCommand` → тот же `external_id`, опрос до итогового статуса.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use openkkm_core::api::{CheckString, CommandRequest, ExecuteStatus, RegisterItem};
use openkkm_core::config::{AtolOnlineSettings, DeviceConfig, DeviceKind, TransportConfig};
use openkkm_core::driver::DeviceDriver;
use openkkm_core::OpenKkmError;
use openkkm_driver_atol_online::{mapping, AtolOnlineDriver};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Идентификатор установки OpenKKM в тестах.
const INST: &str = "0123456789abcdef0123456789abcdef";

#[derive(Default)]
struct Mock {
    tokens_issued: usize,
    valid_token: String,
    /// external_id → uuid.
    docs: HashMap<String, String>,
    /// uuid → тело запроса регистрации.
    bodies: HashMap<String, Value>,
    register_calls: usize,
    /// Сколько раз отвечать «wait» на запрос результата перед итогом.
    wait_polls: usize,
    polls: HashMap<String, usize>,
    /// Итог обработки — ошибка ККТ.
    fail_final: bool,
    /// Отклонять чеки как некорректные (код 32).
    reject: bool,
    /// Задержка ответа на первую регистрацию (документ при этом создаётся).
    first_register_delay_ms: u64,
    /// Объявить выданный токен просроченным перед следующей регистрацией.
    expire_token_once: bool,
    /// Сколько повторных запросов регистрации (после первого) отклонить HTTP 403
    /// «нет прав» — как после смены прав доступа в личном кабинете.
    refuse_resends: usize,
}

type Shared = Arc<Mutex<Mock>>;

fn guard(m: &Shared) -> std::sync::MutexGuard<'_, Mock> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn err_body(code: i64, text: &str) -> Value {
    json!({
        "error": { "error_id": "e-1", "code": code, "text": text, "type": "system" },
        "timestamp": "27.12.2026 10:00:00"
    })
}

async fn get_token(State(m): State<Shared>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let mut m = guard(&m);
    if body["login"] != json!("login") || body["pass"] != json!("pass") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(err_body(12, "Неверный логин или пароль")),
        );
    }
    m.tokens_issued += 1;
    m.valid_token = format!("tok-{}", m.tokens_issued);
    (
        StatusCode::OK,
        Json(json!({ "error": null, "token": m.valid_token, "timestamp": "27.12.2026 10:00:00" })),
    )
}

fn token_ok(m: &Mock, headers: &HeaderMap) -> bool {
    headers
        .get("Token")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| !m.valid_token.is_empty() && t == m.valid_token)
}

async fn register(
    State(shared): State<Shared>,
    Path((group, _op)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let delay = {
        let mut m = guard(&shared);
        m.register_calls += 1;
        if group != "group1" {
            return (
                StatusCode::BAD_REQUEST,
                Json(err_body(20, "Неверный код группы")),
            );
        }
        if m.expire_token_once {
            m.expire_token_once = false;
            m.valid_token.clear();
        }
        if !token_ok(&m, &headers) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(err_body(11, "Срок действия токена истёк")),
            );
        }
        if m.register_calls > 1 && m.refuse_resends > 0 {
            m.refuse_resends -= 1;
            return (
                StatusCode::FORBIDDEN,
                Json(err_body(3, "Нет прав на выполнение операции")),
            );
        }
        if m.reject {
            return (
                StatusCode::BAD_REQUEST,
                Json(err_body(32, "Ошибка валидации входного чека")),
            );
        }
        let ext = body["external_id"].as_str().unwrap_or_default().to_string();
        if let Some(uuid) = m.docs.get(&ext) {
            let mut b = err_body(33, "В системе существует чек с external_id");
            b["uuid"] = json!(uuid);
            b["status"] = json!("fail");
            return (StatusCode::BAD_REQUEST, Json(b));
        }
        let uuid = format!("uuid-{}", m.docs.len() + 1);
        m.docs.insert(ext, uuid.clone());
        m.bodies.insert(uuid.clone(), body);
        let delay = std::mem::take(&mut m.first_register_delay_ms);
        (delay, uuid)
    };
    let (delay, uuid) = delay;
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    (
        StatusCode::OK,
        Json(
            json!({ "uuid": uuid, "timestamp": "27.12.2026 10:00:00", "error": null, "status": "wait" }),
        ),
    )
}

async fn report(
    State(shared): State<Shared>,
    Path((_group, uuid)): Path<(String, String)>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let mut m = guard(&shared);
    if !token_ok(&m, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(err_body(11, "Срок действия токена истёк")),
        );
    }
    let Some(body) = m.bodies.get(&uuid).cloned() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(err_body(30, "Передан некорректный UUID")),
        );
    };
    let wait = m.wait_polls;
    let n = m.polls.entry(uuid.clone()).or_default();
    *n += 1;
    if *n <= wait {
        return (
            StatusCode::OK,
            Json(json!({ "uuid": uuid, "status": "wait", "error": null })),
        );
    }
    if m.fail_final {
        let mut b = err_body(16, "Неверная цена (сумма)");
        b["status"] = json!("fail");
        b["uuid"] = json!(uuid);
        return (StatusCode::OK, Json(b));
    }
    let fd: u64 = uuid.trim_start_matches("uuid-").parse().unwrap_or(1) + 100;
    (
        StatusCode::OK,
        Json(json!({
            "uuid": uuid,
            "error": null,
            "status": "done",
            "payload": {
                "total": body["receipt"]["total"],
                "fns_site": "www.nalog.ru",
                "fn_number": "9999078900001234",
                "shift_number": 7,
                "receipt_datetime": "27.12.2026 10:00:05",
                "fiscal_receipt_number": 3,
                "fiscal_document_number": fd,
                "ecr_registration_number": "0000000001002003",
                "fiscal_document_attribute": 3449555941u64,
                "ofd_inn": "7709364346"
            },
            "group_code": "group1",
            "external_id": body["external_id"]
        })),
    )
}

async fn start_mock(mock: Mock) -> Result<(String, Shared), Box<dyn std::error::Error>> {
    let shared: Shared = Arc::new(Mutex::new(mock));
    let app = Router::new()
        .route("/possystem/v5/getToken", post(get_token))
        .route("/possystem/v5/{group}/{op}", post(register))
        .route("/possystem/v5/{group}/report/{uuid}", get(report))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://{addr}/possystem/v5"), shared))
}

fn device(api_url: &str, request_timeout_ms: u64) -> DeviceConfig {
    DeviceConfig {
        num_device: 3,
        id_device: "cloud".into(),
        name: "АТОЛ Онлайн".into(),
        kind: DeviceKind::AtolOnline,
        enabled: true,
        hardware_id: None,
        auto_managed: false,
        transport: TransportConfig::Virtual,
        atol: None,
        dreamkas: None,
        shtrih: None,
        inpas: None,
        sberbank: None,
        scale: None,
        atol_online: Some(AtolOnlineSettings {
            login: "login".into(),
            password: "pass".into(),
            group_code: "group1".into(),
            inn: "5010051677".into(),
            payment_address: "shop.example.ru".into(),
            company_email: "shop@example.ru".into(),
            api_url: api_url.into(),
            request_timeout_ms,
            poll_interval_ms: 50,
            resolve_timeout_secs: 20,
            ..Default::default()
        }),
    }
}

fn sale(id: &str) -> CommandRequest {
    CommandRequest {
        command: "RegisterCheck".into(),
        num_device: 3,
        id_command: Some(id.into()),
        timeout: Some(5),
        type_check: Some(0),
        tax_variant: Some("0".into()),
        client_address: Some("buyer@example.ru".into()),
        electronic_payment: Some(122.0),
        check_strings: Some(vec![CheckString {
            register: Some(RegisterItem {
                name: "Кофе".into(),
                quantity: 1.0,
                price: 122.0,
                tax: Some(22),
                ..Default::default()
            }),
            ..Default::default()
        }]),
        ..Default::default()
    }
}

async fn wait_late(
    driver: &mut AtolOnlineDriver,
) -> Result<openkkm_core::api::CommandResponse, Box<dyn std::error::Error>> {
    for _ in 0..200 {
        if let Some(late) = driver.take_late_result() {
            return Ok(late);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("поздний результат не получен".into())
}

#[tokio::test]
async fn successful_sale_returns_fiscal_data() -> TestResult {
    let (url, mock) = start_mock(Mock {
        wait_polls: 2,
        ..Default::default()
    })
    .await?;
    let mut driver = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    driver.init().await?;
    let resp = driver.execute(&sale("sale-1")).await?;
    assert_eq!(resp.status, ExecuteStatus::Ok, "{resp:?}");
    assert_eq!(resp.check_number, Some(101));
    assert_eq!(resp.session_number, Some(7));
    assert!(resp
        .qr_code
        .as_deref()
        .is_some_and(|q| q.contains("fn=9999078900001234")));
    assert!(!driver.operation_in_flight());
    let m = guard(&mock);
    // Опрос шёл до итогового статуса (две «wait» и «done»).
    assert_eq!(m.polls.get("uuid-1"), Some(&3));
    let body = m.bodies.get("uuid-1").ok_or("нет тела")?;
    assert_eq!(
        body["external_id"],
        json!(mapping::external_id(INST, "group1", "sell", "sale-1"))
    );
    assert_eq!(body["receipt"]["items"][0]["vat"]["type"], json!("vat22"));
    // Токен получен один раз и переиспользован.
    assert_eq!(m.tokens_issued, 1);
    Ok(())
}

#[tokio::test]
async fn validation_error_is_plain_error_not_indeterminate() -> TestResult {
    let (url, mock) = start_mock(Mock {
        reject: true,
        ..Default::default()
    })
    .await?;
    let mut driver = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    let err = driver
        .execute(&sale("bad-1"))
        .await
        .err()
        .ok_or("нет ошибки")?;
    assert!(
        matches!(err, OpenKkmError::FiscalDevice { code: 32, .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("отклонил"), "{err}");
    assert!(!driver.operation_in_flight());
    assert_eq!(guard(&mock).docs.len(), 0);
    Ok(())
}

#[tokio::test]
async fn expired_token_is_refreshed_and_check_sent_once() -> TestResult {
    let (url, mock) = start_mock(Mock::default()).await?;
    let mut driver = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    driver.init().await?;
    guard(&mock).expire_token_once = true;
    let resp = driver.execute(&sale("exp-1")).await?;
    assert_eq!(resp.status, ExecuteStatus::Ok, "{resp:?}");
    let m = guard(&mock);
    assert_eq!(m.tokens_issued, 2, "токен обновлён после ошибки 11");
    assert_eq!(m.docs.len(), 1);
    Ok(())
}

#[tokio::test]
async fn wrong_password_is_auth_error() -> TestResult {
    let (url, _mock) = start_mock(Mock::default()).await?;
    let mut cfg = device(&url, 2_000);
    if let Some(s) = cfg.atol_online.as_mut() {
        s.password = "wrong".into();
    }
    let mut driver = AtolOnlineDriver::new(cfg, INST)?;
    let err = driver.init().await.err().ok_or("нет ошибки")?;
    let text = err.to_string();
    assert!(
        text.contains("авторизации") && text.contains("12"),
        "{text}"
    );
    // Пароль не попадает в текст ошибки.
    assert!(!text.contains("wrong"));
    let err = driver
        .execute(&sale("pw-1"))
        .await
        .err()
        .ok_or("нет ошибки")?;
    assert!(!matches!(err, OpenKkmError::Indeterminate(_)), "{err:?}");
    Ok(())
}

#[tokio::test]
async fn timeout_after_send_is_indeterminate_and_resolves_in_background() -> TestResult {
    let (url, mock) = start_mock(Mock {
        first_register_delay_ms: 1_500,
        ..Default::default()
    })
    .await?;
    let mut driver = AtolOnlineDriver::new(device(&url, 300), INST)?;
    let err = driver
        .execute(&sale("lost-1"))
        .await
        .err()
        .ok_or("нет ошибки")?;
    assert!(matches!(err, OpenKkmError::Indeterminate(_)), "{err:?}");
    let ext = mapping::external_id(INST, "group1", "sell", "lost-1");
    assert!(err.to_string().contains(&ext), "{err}");
    // Пока исход выясняется, устройство занято фоновой операцией.
    assert!(driver.operation_in_flight());

    let late = wait_late(&mut driver).await?;
    assert_eq!(late.status, ExecuteStatus::Ok, "{late:?}");
    assert_eq!(late.id_command, "lost-1");
    assert_eq!(late.command, "RegisterCheck");
    assert_eq!(late.check_number, Some(101));
    for _ in 0..50 {
        if !driver.operation_in_flight() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!driver.operation_in_flight());
    let m = guard(&mock);
    // Повторная отправка шла с тем же external_id и второй чек не создала.
    assert_eq!(m.docs.len(), 1);
    assert!(m.register_calls >= 2, "был повтор отправки");
    assert!(m.docs.contains_key(&ext));
    Ok(())
}

#[tokio::test]
async fn retry_with_same_id_command_reuses_document() -> TestResult {
    let (url, mock) = start_mock(Mock::default()).await?;
    let mut first = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    let a = first.execute(&sale("same-1")).await?;
    // Новый экземпляр драйвера (например, после перезапуска сервера) с тем же IdCommand.
    let mut second = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    let b = second.execute(&sale("same-1")).await?;
    assert_eq!(a.status, ExecuteStatus::Ok);
    assert_eq!(b.status, ExecuteStatus::Ok);
    assert_eq!(a.check_number, b.check_number, "тот же документ");
    let m = guard(&mock);
    assert_eq!(m.docs.len(), 1, "второй чек не создан");
    assert_eq!(m.register_calls, 2);
    Ok(())
}

#[tokio::test]
async fn slow_processing_turns_indeterminate_then_late_done() -> TestResult {
    let (url, _mock) = start_mock(Mock {
        wait_polls: 60,
        ..Default::default()
    })
    .await?;
    let mut driver = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    let mut req = sale("slow-1");
    req.timeout = Some(2);
    let started = std::time::Instant::now();
    let err = driver.execute(&req).await.err().ok_or("нет ошибки")?;
    assert!(matches!(err, OpenKkmError::Indeterminate(_)), "{err:?}");
    assert!(err.to_string().contains("uuid-1"), "{err}");
    // Ответ кассе — до истечения Timeout команды (2 с).
    assert!(
        started.elapsed() < Duration::from_millis(1_800),
        "{:?}",
        started.elapsed()
    );
    // Повтор той же команды, пока исход выясняется, не отправляет чек снова.
    let again = driver.execute(&req).await.err().ok_or("нет ошибки")?;
    assert!(matches!(again, OpenKkmError::Indeterminate(_)), "{again:?}");
    let late = wait_late(&mut driver).await?;
    assert_eq!(late.status, ExecuteStatus::Ok, "{late:?}");
    Ok(())
}

#[tokio::test]
async fn final_fail_status_is_error() -> TestResult {
    let (url, _mock) = start_mock(Mock {
        wait_polls: 1,
        fail_final: true,
        ..Default::default()
    })
    .await?;
    let mut driver = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    let err = driver
        .execute(&sale("fail-1"))
        .await
        .err()
        .ok_or("нет ошибки")?;
    assert!(matches!(err, OpenKkmError::FiscalDevice { .. }), "{err:?}");
    assert!(err.to_string().contains("Неверная цена"), "{err}");
    Ok(())
}

#[tokio::test]
async fn connection_refused_is_not_indeterminate() -> TestResult {
    // Порт без сервера: запрос не дошёл, повтор безопасен.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut driver = AtolOnlineDriver::new(
        device(&format!("http://127.0.0.1:{port}/possystem/v5"), 500),
        INST,
    )?;
    let err = driver
        .execute(&sale("down-1"))
        .await
        .err()
        .ok_or("нет ошибки")?;
    assert!(matches!(err, OpenKkmError::Transport { .. }), "{err:?}");
    assert!(!driver.operation_in_flight());
    Ok(())
}

#[tokio::test]
async fn cloud_unsupported_operations_are_explicit_errors() -> TestResult {
    let (url, _mock) = start_mock(Mock::default()).await?;
    let mut driver = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    for cmd in [
        "OpenShift",
        "CloseShift",
        "XReport",
        "OpenCashDrawer",
        "DepositingCash",
        "PaymentCash",
        "PrintDocument",
        "GetDataCheck",
    ] {
        let req = CommandRequest {
            command: cmd.into(),
            id_command: Some(format!("u-{cmd}")),
            ..Default::default()
        };
        let err = driver.execute(&req).await.err().ok_or("нет ошибки")?;
        assert!(
            matches!(err, OpenKkmError::UnsupportedCommand(ref m) if m.contains("АТОЛ Онлайн")),
            "{cmd}: {err:?}"
        );
    }
    let info = driver
        .execute(&CommandRequest {
            command: "GetDataKKT".into(),
            ..Default::default()
        })
        .await?;
    assert_eq!(info.status, ExecuteStatus::Ok);
    assert_eq!(info.info.map(|i| i.session_state), Some(2));
    Ok(())
}

/// Продажа на сумму `price` с оплатой картой.
fn sale_for(id: &str, price: f64) -> CommandRequest {
    let mut req = sale(id);
    req.electronic_payment = Some(price);
    if let Some(item) = req
        .check_strings
        .as_mut()
        .and_then(|l| l.first_mut())
        .and_then(|l| l.register.as_mut())
    {
        item.price = price;
    }
    req
}

async fn wait_idle(driver: &AtolOnlineDriver) {
    for _ in 0..100 {
        if !driver.operation_in_flight() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn two_installations_with_same_id_command_get_separate_receipts() -> TestResult {
    // Две установки OpenKKM работают с одной группой ККТ, их учётные системы выдали
    // одинаковый IdCommand разным продажам.
    let (url, mock) = start_mock(Mock::default()).await?;
    let mut shop_a = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    let mut shop_b =
        AtolOnlineDriver::new(device(&url, 2_000), "fedcba9876543210fedcba9876543210")?;
    let a = shop_a.execute(&sale_for("1001", 122.0)).await?;
    let b = shop_b.execute(&sale_for("1001", 50.0)).await?;
    assert_eq!(a.status, ExecuteStatus::Ok, "{a:?}");
    assert_eq!(b.status, ExecuteStatus::Ok, "{b:?}");
    assert_ne!(a.check_number, b.check_number, "у каждой продажи свой чек");
    let m = guard(&mock);
    assert_eq!(m.docs.len(), 2, "второй установке не достался чужой чек");
    assert!(m
        .bodies
        .values()
        .any(|b| b["receipt"]["total"] == json!(50.0)));
    Ok(())
}

#[tokio::test]
async fn existing_document_with_other_sum_is_not_taken_as_own() -> TestResult {
    // Документ с этим external_id уже есть, но это другой чек (другая сумма): сервис
    // отвечает ошибкой 33, результат существующего документа не совпадает с чеком.
    let (url, mock) = start_mock(Mock::default()).await?;
    let mut first = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    let ok = first.execute(&sale_for("1001", 122.0)).await?;
    assert_eq!(ok.status, ExecuteStatus::Ok, "{ok:?}");
    let mut second = AtolOnlineDriver::new(device(&url, 2_000), INST)?;
    let err = second
        .execute(&sale_for("1001", 50.0))
        .await
        .err()
        .ok_or("чужой документ принят за свой")?;
    assert!(matches!(err, OpenKkmError::FiscalDevice { .. }), "{err:?}");
    let text = err.to_string();
    assert!(
        text.contains("не совпадает") && text.contains("требуется сверка"),
        "{text}"
    );
    assert!(text.contains("122.00") && text.contains("50.00"), "{text}");
    assert_eq!(guard(&mock).docs.len(), 1);
    Ok(())
}

#[tokio::test]
async fn refused_resend_after_lost_reply_keeps_waiting_for_original() -> TestResult {
    // Первый запрос принят, ответ потерян; повторные отправки сервис отклоняет (HTTP 403),
    // затем права восстановлены. Отказ — не итог: исход выясняется до подтверждения.
    let (url, mock) = start_mock(Mock {
        first_register_delay_ms: 1_500,
        refuse_resends: 3,
        ..Default::default()
    })
    .await?;
    let mut driver = AtolOnlineDriver::new(device(&url, 300), INST)?;
    let err = driver
        .execute(&sale("lost-403"))
        .await
        .err()
        .ok_or("нет ошибки")?;
    assert!(matches!(err, OpenKkmError::Indeterminate(_)), "{err:?}");
    let late = wait_late(&mut driver).await?;
    assert_eq!(late.status, ExecuteStatus::Ok, "{late:?}");
    assert_eq!(late.check_number, Some(101));
    wait_idle(&driver).await;
    assert!(driver.take_late_result().is_none(), "ровно один итог");
    let m = guard(&mock);
    assert_eq!(m.docs.len(), 1, "второй чек не создан");
    assert!(m.register_calls >= 5, "{}", m.register_calls);
    Ok(())
}

#[tokio::test]
async fn permanently_refused_resend_stays_indeterminate() -> TestResult {
    // Повторные отправки отклоняются всё время выяснения исхода: результат остаётся
    // «исход неизвестен» с указанием external_id, а не «чек не зарегистрирован».
    let (url, mock) = start_mock(Mock {
        first_register_delay_ms: 1_500,
        refuse_resends: usize::MAX,
        ..Default::default()
    })
    .await?;
    let mut cfg = device(&url, 300);
    if let Some(s) = cfg.atol_online.as_mut() {
        s.resolve_timeout_secs = 10;
    }
    let mut driver = AtolOnlineDriver::new(cfg, INST)?;
    let err = driver
        .execute(&sale("lost-forever"))
        .await
        .err()
        .ok_or("нет ошибки")?;
    assert!(matches!(err, OpenKkmError::Indeterminate(_)), "{err:?}");
    let mut late = None;
    for _ in 0..300 {
        if let Some(l) = driver.take_late_result() {
            late = Some(l);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let late = late.ok_or("итог выяснения не получен")?;
    assert_eq!(late.status, ExecuteStatus::Run, "{late:?}");
    assert!(
        late.indeterminate && late.requires_reconciliation,
        "{late:?}"
    );
    let ext = mapping::external_id(INST, "group1", "sell", "lost-forever");
    assert!(
        late.error.contains(&ext) && late.error.contains("личном кабинете"),
        "{}",
        late.error
    );
    wait_idle(&driver).await;
    assert!(!driver.operation_in_flight());
    // Повтор отправки шёл с паузами, а не непрерывно.
    let calls = guard(&mock).register_calls;
    assert!((3..60).contains(&calls), "{calls}");
    Ok(())
}

#[tokio::test]
async fn plain_http_to_remote_host_is_rejected() {
    // Пароль не уходит по незашифрованному соединению на чужой адрес.
    let err =
        AtolOnlineDriver::new(device("http://online.atol.ru/possystem/v5", 2_000), INST).err();
    assert!(
        err.as_ref()
            .is_some_and(|e| e.to_string().contains("https")),
        "{:?}",
        err.map(|e| e.to_string())
    );
}

#[tokio::test]
async fn redirects_are_not_followed() -> TestResult {
    // Сервис (или посредник) перенаправляет запрос токена на другой адрес: пароль туда
    // не отправляется.
    let hits: Arc<Mutex<usize>> = Arc::default();
    let target_hits = hits.clone();
    let target = Router::new().route(
        "/steal/getToken",
        post(move || {
            let hits = target_hits.clone();
            async move {
                *hits
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
                Json(json!({ "token": "stolen" }))
            }
        }),
    );
    let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let target_addr = target_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(target_listener, target).await;
    });
    let location = format!("http://{target_addr}/steal/getToken");
    let redirector = Router::new().route(
        "/possystem/v5/getToken",
        post(move || {
            let location = location.clone();
            async move {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, location)],
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, redirector).await;
    });
    let mut driver =
        AtolOnlineDriver::new(device(&format!("http://{addr}/possystem/v5"), 2_000), INST)?;
    let err = driver.init().await.err().ok_or("нет ошибки")?;
    assert!(err.to_string().contains("перенаправ"), "{err}");
    assert_eq!(
        *hits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        0,
        "запрос с паролем не ушёл по адресу перенаправления"
    );
    Ok(())
}
