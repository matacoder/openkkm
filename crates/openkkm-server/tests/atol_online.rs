//! Облачная касса АТОЛ Онлайн через `POST /Execute` (имитация сервиса v5): чек, неизвестный
//! исход с последующим итогом в `GetRezult`, повтор с тем же `IdCommand`, отказ в операциях,
//! которых у облачной кассы нет, и маска пароля в API веб-интерфейса.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use openkkm_core::api::{CommandResponse, ExecuteStatus};
use openkkm_core::config::{
    AppConfig, AtolOnlineSettings, DeviceConfig, DeviceKind, TransportConfig,
};
use openkkm_server::http::{
    build_router, mask_device_secrets, restore_device_secrets, AppState, DEVICE_SECRET_MASK,
};
use openkkm_server::manager::DeviceManager;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct Mock {
    docs: HashMap<String, String>,
    /// uuid → итог документа (рубли) и его external_id.
    totals: HashMap<String, (Value, String)>,
    register_calls: usize,
    wait_polls: usize,
    polls: HashMap<String, usize>,
    /// Документ с таким external_id уже есть, но это другой чек на эту сумму: первая же
    /// регистрация получает ошибку 33.
    foreign_total: Option<f64>,
}

type Shared = Arc<Mutex<Mock>>;

fn guard(m: &Shared) -> std::sync::MutexGuard<'_, Mock> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn get_token() -> Json<Value> {
    Json(json!({ "error": null, "token": "tok-1", "timestamp": "27.12.2026 10:00:00" }))
}

async fn register(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut m = guard(&shared);
    m.register_calls += 1;
    if headers.get("Token").and_then(|v| v.to_str().ok()) != Some("tok-1") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":{"code":11,"text":"токен","error_id":"e","type":"system"}})),
        );
    }
    let ext = body["external_id"].as_str().unwrap_or_default().to_string();
    if let Some(foreign) = m.foreign_total.take() {
        let uuid = format!("uuid-{}", m.docs.len() + 1);
        m.docs.insert(ext.clone(), uuid.clone());
        m.totals.insert(uuid, (json!(foreign), ext.clone()));
    }
    if let Some(uuid) = m.docs.get(&ext) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"uuid": uuid, "status":"fail",
                "error":{"code":33,"text":"чек уже существует","error_id":"e","type":"system"}})),
        );
    }
    let uuid = format!("uuid-{}", m.docs.len() + 1);
    m.docs.insert(ext.clone(), uuid.clone());
    m.totals
        .insert(uuid.clone(), (body["receipt"]["total"].clone(), ext));
    (
        StatusCode::OK,
        Json(json!({"uuid": uuid, "status": "wait", "error": null, "timestamp": "t"})),
    )
}

async fn report(
    State(shared): State<Shared>,
    Path((_group, uuid)): Path<(String, String)>,
) -> Json<Value> {
    let mut m = guard(&shared);
    let wait = m.wait_polls;
    let n = m.polls.entry(uuid.clone()).or_default();
    *n += 1;
    if *n <= wait {
        return Json(json!({"uuid": uuid, "status": "wait", "error": null}));
    }
    let (total, ext) = m.totals.get(&uuid).cloned().unwrap_or_default();
    Json(json!({
        "uuid": uuid, "status": "done", "error": null, "external_id": ext,
        "payload": {
            "total": total, "fn_number": "9999078900001234", "shift_number": 7,
            "receipt_datetime": "27.12.2026 10:00:05", "fiscal_receipt_number": 3,
            "fiscal_document_number": 555, "ecr_registration_number": "0000000001002003",
            "fiscal_document_attribute": 3449555941u64
        }
    }))
}

async fn start_mock(wait_polls: usize) -> Result<(String, Shared), Box<dyn std::error::Error>> {
    start_mock_with(Mock {
        wait_polls,
        ..Default::default()
    })
    .await
}

async fn start_mock_with(mock: Mock) -> Result<(String, Shared), Box<dyn std::error::Error>> {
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

fn cloud_device(api_url: &str) -> DeviceConfig {
    DeviceConfig {
        num_device: 1,
        id_device: "cloud-1".into(),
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
            password: "CLOUD-PASS-SECRET".into(),
            group_code: "group1".into(),
            inn: "5010051677".into(),
            payment_address: "shop.example.ru".into(),
            company_email: "shop@example.ru".into(),
            api_url: api_url.into(),
            request_timeout_ms: 2_000,
            poll_interval_ms: 50,
            resolve_timeout_secs: 30,
            ..Default::default()
        }),
    }
}

fn setup(
    api_url: &str,
) -> Result<(Arc<DeviceManager>, axum::Router, std::path::PathBuf), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("openkkm-ao-{}", uuid::Uuid::new_v4()));
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = dir.to_string_lossy().into_owned();
    cfg.telemetry.enabled = false;
    cfg.server.allow_emulator = true;
    // Эмулятор эквайринга (слот 2) — для чека с оплатой картой (`PayByProcessing`).
    let gate: Vec<DeviceConfig> = std::mem::take(&mut cfg.devices)
        .into_iter()
        .filter(|d| d.kind == DeviceKind::GateEmulator)
        .collect();
    cfg.devices = vec![cloud_device(api_url)];
    cfg.devices.extend(gate);
    let mgr = DeviceManager::new(cfg, None)?;
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: None,
    });
    Ok((mgr, app, dir))
}

async fn execute(
    app: &axum::Router,
    payload: Value,
) -> Result<CommandResponse, Box<dyn std::error::Error>> {
    let req = Request::builder()
        .method("POST")
        .uri("/Execute")
        .header("Content-Type", "application/json")
        .body(Body::from(payload.to_string()))?;
    let resp = app.clone().oneshot(req).await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn sale(id: &str, timeout: u64) -> Value {
    json!({
        "Command": "RegisterCheck", "NumDevice": 1, "IdCommand": id, "Timeout": timeout,
        "TypeCheck": 0, "TaxVariant": 0, "ClientAddress": "buyer@example.ru",
        "ElectronicPayment": 122.0,
        "CheckStrings": [{"Register": {"Name": "Кофе", "Quantity": 1, "Price": 122, "Tax": 22}}]
    })
}

#[tokio::test]
async fn register_check_and_safe_retry_through_execute() -> TestResult {
    let (url, mock) = start_mock(1).await?;
    let (mgr, app, dir) = setup(&url)?;
    let r = execute(&app, sale("ao-1", 10)).await?;
    assert_eq!(r.status, ExecuteStatus::Ok, "{r:?}");
    assert_eq!(r.check_number, Some(555));
    // Повтор с тем же IdCommand и телом — сохранённый ответ, в сервис чек не отправляется.
    let again = execute(&app, sale("ao-1", 10)).await?;
    assert_eq!(again.check_number, Some(555));
    {
        let m = guard(&mock);
        assert_eq!(m.register_calls, 1);
        assert_eq!(m.docs.len(), 1);
    }
    // Смена облачной кассы ведётся сервисом — явный отказ, а не имитация успеха.
    let shift = execute(
        &app,
        json!({"Command":"OpenShift","NumDevice":1,"IdCommand":"ao-shift"}),
    )
    .await?;
    assert_eq!(shift.status, ExecuteStatus::Error, "{shift:?}");
    assert!(
        shift.error.contains("АТОЛ Онлайн") && shift.error.contains("смены"),
        "{}",
        shift.error
    );
    let x = execute(
        &app,
        json!({"Command":"XReport","NumDevice":1,"IdCommand":"ao-x"}),
    )
    .await?;
    assert_eq!(x.status, ExecuteStatus::Error);
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn unknown_outcome_is_status_1_and_get_rezult_resolves_it() -> TestResult {
    // 40 ответов «wait» по 50 мс — дольше, чем бюджет команды (Timeout 2 с).
    let (url, mock) = start_mock(40).await?;
    let (mgr, app, dir) = setup(&url)?;
    let first = execute(&app, sale("ao-slow", 2)).await?;
    assert_eq!(first.status, ExecuteStatus::Run, "{first:?}");
    assert!(
        first.indeterminate && first.requires_reconciliation,
        "{first:?}"
    );
    assert_eq!(first.error_kind.as_deref(), Some("Indeterminate"));
    let mut done = None;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let r = execute(&app, json!({"Command":"GetRezult","IdCommand":"ao-slow"})).await?;
        let inner = r.rezult.ok_or("нет Rezult")?;
        if inner.status == ExecuteStatus::Ok && !inner.indeterminate {
            done = Some(inner);
            break;
        }
    }
    let done = done.ok_or("исход не выяснен через GetRezult")?;
    assert_eq!(done.check_number, Some(555));
    assert!(!done.requires_reconciliation);
    assert_eq!(guard(&mock).docs.len(), 1, "второй чек не создан");
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn web_api_masks_cloud_password_and_keeps_it_on_save() -> TestResult {
    let (url, _mock) = start_mock(0).await?;
    let (mgr, app, dir) = setup(&url)?;
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/api/devices").body(Body::empty())?)
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
    let text = String::from_utf8(bytes.to_vec())?;
    assert!(!text.contains("CLOUD-PASS-SECRET"), "{text}");
    assert!(text.contains(DEVICE_SECRET_MASK));

    let current = vec![cloud_device(&url)];
    let mut shown = current.clone();
    mask_device_secrets(&mut shown);
    let mut saved = shown[0].clone();
    restore_device_secrets(&mut saved, &current)?;
    assert_eq!(
        saved.atol_online.map(|s| s.password).as_deref(),
        Some("CLOUD-PASS-SECRET")
    );
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// Сохранение устройства через API веб-интерфейса.
async fn save_device(
    app: &axum::Router,
    cfg: &DeviceConfig,
) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
    let req = Request::builder()
        .method("POST")
        .uri("/api/devices")
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_vec(cfg)?))?;
    let resp = app.clone().oneshot(req).await?;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

#[tokio::test]
async fn masked_password_is_not_carried_to_another_address_or_login() -> TestResult {
    let (url, _mock) = start_mock(0).await?;
    let (mgr, app, dir) = setup(&url)?;
    let current = vec![cloud_device(&url)];
    let mut shown = current.clone();
    mask_device_secrets(&mut shown);

    // Тот же адрес (с другим регистром и «/» в конце) и логин — пароль сохраняется.
    let mut same = shown[0].clone();
    if let Some(s) = same.atol_online.as_mut() {
        s.api_url = format!("{}/", url.replace("http://", "HTTP://"));
    }
    restore_device_secrets(&mut same, &current)?;
    assert_eq!(
        same.atol_online.map(|s| s.password).as_deref(),
        Some("CLOUD-PASS-SECRET")
    );

    // Другой адрес с маской вместо пароля: пароль не подставляется, нужно ввести заново.
    let (other_url, other_mock) = start_mock(0).await?;
    let mut moved = shown[0].clone();
    if let Some(s) = moved.atol_online.as_mut() {
        s.api_url = other_url.clone();
    }
    let (status, body) = save_device(&app, &moved).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let error = body["error"].as_str().unwrap_or_default();
    assert!(error.contains("введите пароль"), "{error}");
    assert!(!body.to_string().contains("CLOUD-PASS-SECRET"));
    // Сохранённая конфигурация не изменилась, на новый адрес ничего не отправлялось.
    let cfg = mgr.config_snapshot().await;
    let stored = cfg
        .devices
        .iter()
        .find(|d| d.num_device == 1)
        .and_then(|d| d.atol_online.as_ref())
        .ok_or("нет устройства")?;
    assert_eq!(stored.api_url, url);
    assert_eq!(stored.password, "CLOUD-PASS-SECRET");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(guard(&other_mock).register_calls, 0);

    // Другой логин с маской — тоже ошибка.
    let mut relogin = shown[0].clone();
    if let Some(s) = relogin.atol_online.as_mut() {
        s.login = "other-login".into();
    }
    let err = restore_device_secrets(&mut relogin, &current)
        .err()
        .ok_or("пароль подставлен для другого логина")?;
    assert!(err.contains("Логин"), "{err}");

    // Новый пароль вместе с новым адресом принимается как есть.
    let mut fresh = moved.clone();
    if let Some(s) = fresh.atol_online.as_mut() {
        s.password = "NEW-PASS".into();
    }
    restore_device_secrets(&mut fresh, &current)?;
    assert_eq!(
        fresh.atol_online.map(|s| s.password).as_deref(),
        Some("NEW-PASS")
    );
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn plain_http_api_url_to_remote_host_is_rejected_on_save() -> TestResult {
    let (url, _mock) = start_mock(0).await?;
    let (mgr, app, dir) = setup(&url)?;
    let mut cfg = cloud_device("http://online.atol.ru/possystem/v5");
    cfg.num_device = 5;
    cfg.id_device = "cloud-5".into();
    let (status, body) = save_device(&app, &cfg).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let error = body["error"].as_str().unwrap_or_default();
    assert!(error.contains("https"), "{error}");
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn installation_id_is_kept_in_data_dir_and_used_in_external_id() -> TestResult {
    let (url, mock) = start_mock(0).await?;
    let (mgr, app, dir) = setup(&url)?;
    let r = execute(&app, sale("ao-inst", 10)).await?;
    assert_eq!(r.status, ExecuteStatus::Ok, "{r:?}");
    let id_file = dir.join(openkkm_driver_atol_online::installation::FILE_NAME);
    let id = std::fs::read_to_string(&id_file)?.trim().to_string();
    assert_eq!(id.len(), 32, "{id}");
    let ext = openkkm_driver_atol_online::mapping::external_id(&id, "group1", "sell", "ao-inst");
    assert!(guard(&mock).docs.contains_key(&ext));
    mgr.shutdown_all().await;
    // Повторный запуск драйвера (перезапуск устройства) берёт тот же идентификатор.
    assert_eq!(
        openkkm_driver_atol_online::installation::load_or_create(&dir)?,
        id
    );
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn foreign_document_after_card_payment_requires_reconciliation() -> TestResult {
    // Оплата картой прошла, а документ с external_id чека уже есть в сервисе и это другой
    // чек (другая сумма): успех не выдаётся, чек отмечается «требуется сверка».
    let (url, mock) = start_mock_with(Mock {
        foreign_total: Some(999.0),
        ..Default::default()
    })
    .await?;
    let (mgr, app, dir) = setup(&url)?;
    let mut body = sale("ao-card", 10);
    body["PayByProcessing"] = json!(true);
    body["NumDeviceByProcessing"] = json!(2);
    body["PrintSlipAfterCheck"] = json!(false);
    let r = execute(&app, body).await?;
    assert_ne!(r.status, ExecuteStatus::Ok, "{r:?}");
    assert!(r.requires_reconciliation, "{r:?}");
    assert!(r.rezult_processing.is_some(), "{r:?}");
    assert!(
        r.error.contains("не совпадает") && r.error.contains("999.00"),
        "{}",
        r.error
    );
    assert!(r.check_number.is_none(), "{r:?}");
    assert_eq!(guard(&mock).docs.len(), 1);

    // Без оплаты картой — ошибка с требованием сверки, а не успех.
    guard(&mock).foreign_total = Some(1.0);
    let cash = execute(&app, sale("ao-cash", 10)).await?;
    assert_eq!(cash.status, ExecuteStatus::Error, "{cash:?}");
    assert!(cash.error.contains("требуется сверка"), "{}", cash.error);
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}
