//! Регрессионные тесты безопасности фискальных операций: неизвестный исход, повторы,
//! дедупликация без IdCommand, перепривязка слотов, журнал команд.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use openkkm_core::api::{CommandResponse, ExecuteStatus};
use openkkm_core::config::{AppConfig, DeviceConfig, DeviceKind, TransportConfig};
use openkkm_server::http::{build_router, AppState};
use openkkm_server::manager::DeviceManager;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn post_at(
    app: &axum::Router,
    path: &str,
    payload: Value,
) -> Result<CommandResponse, Box<dyn std::error::Error>> {
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header("Content-Type", "application/json")
        .body(Body::from(payload.to_string()))?;
    let resp = app.clone().oneshot(req).await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn post(
    app: &axum::Router,
    payload: Value,
) -> Result<CommandResponse, Box<dyn std::error::Error>> {
    post_at(app, "/Execute", payload).await
}

fn router(manager: Arc<DeviceManager>) -> axum::Router {
    build_router(AppState {
        manager,
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: None,
    })
}

fn base_config(data_dir: &str) -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.server.allow_emulator = true;
    cfg.server.data_dir = data_dir.to_owned();
    cfg.telemetry.enabled = false;
    cfg
}

fn temp_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("openkkm-fs-{}", uuid::Uuid::new_v4()))
}

fn sale() -> Value {
    json!({"Command":"RegisterCheck","NumDevice":1,"PayByProcessing":true,"TaxVariant":0,
        "ElectronicPayment":10.0,"PrintSlipAfterCheck":false,
        "CheckStrings":[{"Register":{"Name":"Товар","Quantity":2,"Price":5,"Tax":22}}]})
}

fn total_commands(mgr: &DeviceManager, num: u32) -> u64 {
    mgr.snapshots()
        .iter()
        .find(|s| s.num_device == num)
        .map(|s| s.total_commands)
        .unwrap_or_default()
}

/// Слот 1 — АТОЛ на несуществующем COM-порту (проверка чека работает, связи нет).
fn atol_without_port(cfg: &mut AppConfig) {
    if let Some(d) = cfg.devices.iter_mut().find(|d| d.num_device == 1) {
        d.kind = DeviceKind::Atol5;
        d.transport = TransportConfig::Serial {
            port: "COM250".into(),
            baud_rate: 115200,
            timeout_ms: 300,
        };
    }
}

/// АТОЛ на TCP-порту, который принимает соединение и никогда не отвечает.
fn hung_atol(num: u32, port: u16, timeout_ms: u64) -> DeviceConfig {
    DeviceConfig {
        num_device: num,
        id_device: format!("hung-{num}"),
        name: "Зависшая ККТ".into(),
        kind: DeviceKind::Atol5,
        enabled: true,
        hardware_id: None,
        auto_managed: false,
        transport: TransportConfig::Tcp {
            host: "127.0.0.1".into(),
            port,
            timeout_ms,
        },
        atol: None,
        dreamkas: None,
        shtrih: None,
        inpas: None,
        sberbank: None,
        scale: None,
        atol_online: None,
    }
}

// П.1: незавершённая команда после перезапуска — Status=1 + Indeterminate, а не Status=2.
#[tokio::test]
async fn interrupted_command_is_indeterminate_not_error() -> TestResult {
    let dir = temp_dir();
    {
        let store = openkkm_core::idempotency::CommandStore::open(
            Some(dir.join("commands_wal.jsonl")),
            100,
        )?;
        store.try_begin("lost", "RegisterCheck", 1).await?;
    }
    let mgr = DeviceManager::new(base_config(&dir.to_string_lossy()), None)?;
    let app = router(mgr.clone());
    let r = post(&app, json!({"Command":"GetRezult","IdCommand":"lost"})).await?;
    let inner = r.rezult.ok_or("нет Rezult")?;
    assert_eq!(inner.status, ExecuteStatus::Run);
    assert!(inner.indeterminate && inner.requires_reconciliation);
    assert_eq!(inner.error_kind.as_deref(), Some("Indeterminate"));
    // Сериализация: добавочные поля видны клиенту.
    let raw = serde_json::to_value(&*inner)?;
    assert_eq!(raw["Indeterminate"], json!(true));
    assert_eq!(raw["Status"], json!(1));
    // Конфликт IdCommand отличим от прочих ошибок.
    let conflict = post(&app, json!({"Command":"OpenShift","IdCommand":"lost"})).await?;
    assert_eq!(conflict.error_kind.as_deref(), Some("IdCommandConflict"));
    assert!(!conflict.indeterminate);
    mgr.shutdown_all().await;
    drop(app);
    drop(mgr);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

// П.2: повтор того же чека с другим ожиданием (и через /Execute/async) — не конфликт.
#[tokio::test]
async fn retry_with_other_wait_timeout_is_not_a_conflict() -> TestResult {
    let mgr = DeviceManager::new(base_config(""), None)?;
    let app = router(mgr.clone());
    let mut body = sale();
    body["IdCommand"] = json!("same-check");
    body["WaitTimeout"] = json!(5);
    let first = post_at(&app, "/Execute/async", body.clone()).await?;
    assert!(first.error.is_empty(), "{}", first.error);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let r = post(
                &app,
                json!({"Command":"GetRezult","IdCommand":"same-check"}),
            )
            .await;
            if r.is_ok_and(|r| r.rezult.is_some_and(|v| v.status == ExecuteStatus::Ok)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    body["WaitTimeout"] = json!(60);
    body["Timeout"] = json!(90);
    let retry = post(&app, body).await?;
    assert_eq!(retry.status, ExecuteStatus::Ok, "{}", retry.error);
    assert!(retry.check_number.is_some());
    assert_eq!(total_commands(&mgr, 1), 1);
    mgr.shutdown_all().await;
    Ok(())
}

// П.4: рестарт между одобрением банка и фискализацией — GetRezult и повтор с тем же IdCommand
// возвращают Indeterminate с RRN/UniversalID, оплата и чек не повторяются.
#[tokio::test]
async fn restart_after_bank_approval_returns_payment_data() -> TestResult {
    let dir = temp_dir();
    let cfg = base_config(&dir.to_string_lossy());
    let mgr = DeviceManager::new(cfg.clone(), None)?;
    let mut body = sale();
    body["IdCommand"] = json!("approved-1");
    let req: openkkm_core::CommandRequest = serde_json::from_value(body.clone())?;
    let done = mgr.execute_command(req).await;
    assert_eq!(done.status, ExecuteStatus::Ok, "{}", done.error);
    mgr.shutdown_all().await;
    drop(mgr);
    // Обрезаем журнал до записи стадии AcquiringApproved (как при падении до фискализации).
    let wal_path = dir.join("commands_wal.jsonl");
    let wal = std::fs::read_to_string(&wal_path)?;
    let mut kept = String::new();
    for line in wal.lines() {
        kept.push_str(line);
        kept.push('\n');
        if line.contains("AcquiringApproved") {
            break;
        }
    }
    assert!(kept.contains("AcquiringApproved"));
    std::fs::write(&wal_path, kept)?;

    let restored = DeviceManager::new(cfg, None)?;
    let app = router(restored.clone());
    let rez = post(
        &app,
        json!({"Command":"GetRezult","IdCommand":"approved-1"}),
    )
    .await?;
    let replay = post(&app, body).await?;
    for r in [rez.rezult.as_deref().ok_or("нет Rezult")?, &replay] {
        assert_eq!(r.status, ExecuteStatus::Run);
        assert!(r.indeterminate && r.requires_reconciliation);
        assert!(
            r.error.contains("оплата одобрена банком, чек не пробит"),
            "{}",
            r.error
        );
        assert_eq!(r.rrn_code, done.rrn_code);
        assert_eq!(r.universal_id, done.universal_id);
        assert!(r.rezult_processing.is_some());
    }
    assert_eq!(total_commands(&restored, 1), 0);
    assert_eq!(total_commands(&restored, 2), 0);
    restored.shutdown_all().await;
    drop(app);
    drop(restored);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

// П.5: идентичная денежная команда без IdCommand, пока первая выполняется, не запускается второй раз.
#[tokio::test]
async fn duplicate_without_id_while_in_flight_is_not_executed_twice() -> TestResult {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let mgr = DeviceManager::new(base_config(""), None)?;
    mgr.upsert_device(hung_atol(3, port, 3000)).await?;
    let app = router(mgr.clone());
    let body = json!({"Command":"RegisterCheck","NumDevice":3,"TaxVariant":0,"Cash":10.0,
        "CheckStrings":[{"Register":{"Name":"Кофе","Quantity":1,"Price":10,"Tax":22}}]});
    let first = post_at(&app, "/Execute/async", body.clone()).await?;
    let second = post_at(&app, "/Execute/async", body).await?;
    assert_eq!(second.status, ExecuteStatus::Run);
    assert_eq!(
        second.id_command, first.id_command,
        "второй запрос запустил новую операцию"
    );
    assert!(
        second.warning.contains("без IdCommand"),
        "{}",
        second.warning
    );
    drop(listener);
    mgr.shutdown_all().await;
    Ok(())
}

// П.5: завершённая идентичная команда без IdCommand выполняется (два одинаковых кофе),
// но ответ предупреждает о возможном дубле.
#[tokio::test]
async fn repeated_completed_sale_without_id_warns() -> TestResult {
    let mgr = DeviceManager::new(base_config(""), None)?;
    let app = router(mgr.clone());
    let mut body = sale();
    body["PayByProcessing"] = json!(false);
    let first = post(&app, body.clone()).await?;
    assert_eq!(first.status, ExecuteStatus::Ok, "{}", first.error);
    assert!(first.warning.is_empty(), "{}", first.warning);
    let second = post(&app, body).await?;
    assert_eq!(second.status, ExecuteStatus::Ok);
    assert_ne!(second.id_command, first.id_command);
    assert!(
        second.warning.contains("Идентичный запрос без IdCommand"),
        "{}",
        second.warning
    );
    mgr.shutdown_all().await;
    Ok(())
}

// П.7: чек, который ККТ не примет (неверный AgentSign), отклоняется ДО списания с карты.
#[tokio::test]
async fn invalid_check_is_rejected_before_acquiring() -> TestResult {
    let mut cfg = base_config("");
    atol_without_port(&mut cfg);
    let mgr = DeviceManager::new(cfg, None)?;
    let app = router(mgr.clone());
    let mut body = sale();
    body["AgentSign"] = json!(7);
    let resp = post(&app, body).await?;
    assert_eq!(resp.status, ExecuteStatus::Error);
    assert_eq!(
        resp.error_kind.as_deref(),
        Some("InvalidRequest"),
        "{}",
        resp.error
    );
    assert!(resp.rezult_processing.is_none());
    assert_eq!(
        total_commands(&mgr, 2),
        0,
        "эквайринг выполнен до проверки чека"
    );
    mgr.shutdown_all().await;
    Ok(())
}

// STD-06: реквизиты 2027 года, которые касса не поддерживает, отклоняются ДО списания с
// карты — с причиной и порядком действий.
#[tokio::test]
async fn unsupported_2027_requisites_are_rejected_before_acquiring() -> TestResult {
    let mut cfg = base_config("");
    atol_without_port(&mut cfg);
    let mgr = DeviceManager::new(cfg, None)?;
    let app = router(mgr.clone());
    let mut ausn = sale();
    ausn["TaxVariant"] = json!("ausn_income");
    let mut currency = sale();
    currency["CheckStrings"][0]["Register"]["DigitalCurrency"] = json!(true);
    for (body, text) in [(ausn, "АУСН"), (currency, "цифровая валюта")] {
        let resp = post(&app, body).await?;
        assert_eq!(resp.status, ExecuteStatus::Error);
        assert_eq!(resp.error_kind.as_deref(), Some("InvalidRequest"));
        for part in [
            "Чек не пробит, деньги с карты не списаны",
            text,
            "Что сделать: 1) ",
        ] {
            assert!(resp.error.contains(part), "{}", resp.error);
        }
        assert!(resp.rezult_processing.is_none());
    }
    assert_eq!(total_commands(&mgr, 2), 0, "эквайринг выполнен до отказа");
    mgr.shutdown_all().await;
    Ok(())
}

// STD-06: эмулятор принимает реквизиты 2027 года, DistanceSale без кода маркировки — ошибка.
#[tokio::test]
async fn emulator_accepts_2027_requisites() -> TestResult {
    let mgr = DeviceManager::new(base_config(""), None)?;
    let app = router(mgr.clone());
    let mut body = sale();
    body["PayByProcessing"] = json!(false);
    body["TaxVariant"] = json!("ausn_income_outcome");
    // Логические поля принимаются и строкой, как остальные поля /Execute.
    body["CheckStrings"][0]["Register"]["DigitalCurrency"] = json!("true");
    let resp = post(&app, body.clone()).await?;
    assert_eq!(resp.status, ExecuteStatus::Ok, "{}", resp.error);
    let stored = post(
        &app,
        json!({"Command":"GetDataCheck","NumDevice":1,"FiscalNumber":resp.check_number}),
    )
    .await?;
    let check = stored.check.ok_or("нет чека в архиве")?;
    assert_eq!(check.tax_variant.as_deref(), Some("ausn_income_outcome"));
    assert!(check.items.iter().all(|i| i.digital_currency));

    body["CheckStrings"][0]["Register"]["DistanceSale"] = json!(true);
    let resp = post(&app, body).await?;
    assert_eq!(resp.status, ExecuteStatus::Error);
    assert!(resp.error.contains("DistanceSale"), "{}", resp.error);
    mgr.shutdown_all().await;
    Ok(())
}

// Ревью: АТОЛ без связи (ККТ не определена) — чек отклоняется ДО списания с карты, а не
// после одобрения оплаты. Сценарий «оплата одобрена, ККТ не пробила чек» проверяется
// модульным тестом менеджера `fiscal_failure_after_approval_requires_reconciliation`.
#[tokio::test]
async fn unreachable_kkt_is_rejected_before_acquiring() -> TestResult {
    let mut cfg = base_config("");
    atol_without_port(&mut cfg);
    let mgr = DeviceManager::new(cfg, None)?;
    let app = router(mgr.clone());
    let mut body = sale();
    body["IdCommand"] = json!("paid-no-check");
    let resp = post(&app, body).await?;
    assert_eq!(
        total_commands(&mgr, 2),
        0,
        "эквайринг выполнен до проверки ККТ"
    );
    assert_eq!(resp.status, ExecuteStatus::Error, "{}", resp.error);
    assert!(!resp.indeterminate);
    assert!(
        resp.error.contains("не удалось определить ККТ"),
        "{}",
        resp.error
    );
    assert!(resp.rezult_processing.is_none());
    mgr.shutdown_all().await;
    Ok(())
}

// П.8: отрицательная/нулевая сумма прямой эквайринговой команды — до вызова терминала.
#[tokio::test]
async fn bad_acquiring_amount_never_reaches_terminal() -> TestResult {
    let mgr = DeviceManager::new(base_config(""), None)?;
    let app = router(mgr.clone());
    for (cmd, amount) in [
        ("PayByPaymentCard", json!(-5.0)),
        ("ReturnPaymentByPaymentCard", json!(-0.01)),
        ("PayByPaymentCard", json!(0)),
        ("CancelPaymentByPaymentCard", json!(-1)),
    ] {
        let r = post(&app, json!({"Command":cmd,"NumDevice":2,"Amount":amount})).await?;
        assert_eq!(r.status, ExecuteStatus::Error, "{cmd} {amount}");
        assert_eq!(r.error_kind.as_deref(), Some("InvalidRequest"));
    }
    assert_eq!(total_commands(&mgr, 2), 0);
    let ok = post(
        &app,
        json!({"Command":"PayByPaymentCard","NumDevice":2,"Amount":12.5}),
    )
    .await?;
    assert_eq!(ok.status, ExecuteStatus::Ok, "{}", ok.error);
    mgr.shutdown_all().await;
    Ok(())
}

// П.12: терминал с чужим TID не перехватывает офлайн-слот 2.
#[tokio::test]
async fn foreign_tid_does_not_take_over_slot() -> TestResult {
    let mgr = DeviceManager::new(base_config(""), None)?;
    let terminal = |tid: &str, host: &str| openkkm_discovery::DiscoveredDevice {
        kind: DeviceKind::InpasSmartSale,
        display_name: format!("INPAS (TID {tid})"),
        hardware_id: format!("inpas:{tid}"),
        transport: TransportConfig::Tcp {
            host: host.into(),
            port: 5555,
            timeout_ms: 300,
        },
        serial_number: None,
        terminal_id: Some(tid.into()),
        mac_address: None,
        usb_vid_pid: None,
        firmware_version: None,
    };
    assert_eq!(
        mgr.apply_discovered_devices(&[terminal("11111111", "192.0.2.10")])
            .await,
        vec![2]
    );
    // Слот 2 офлайн (адрес недоступен). Найден другой терминал на другом адресе.
    let slots = mgr
        .apply_discovered_devices(&[terminal("22222222", "192.0.2.20")])
        .await;
    assert_ne!(slots, vec![2], "чужой TID перепривязал слот 2");
    let snap = mgr.config_snapshot().await;
    let slot2 = snap
        .devices
        .iter()
        .find(|d| d.num_device == 2)
        .ok_or("нет слота 2")?;
    assert_eq!(slot2.hardware_id.as_deref(), Some("inpas:11111111"));
    assert!(matches!(&slot2.transport, TransportConfig::Tcp { host, .. } if host == "192.0.2.10"));
    mgr.shutdown_all().await;
    Ok(())
}

// П.12: слот с временным идентификатором уточняется на том же транспорте без дубликата.
#[tokio::test]
async fn provisional_slot_is_upgraded_in_place() -> TestResult {
    let mgr = DeviceManager::new(base_config(""), None)?;
    let transport = TransportConfig::Tcp {
        host: "192.0.2.30".into(),
        port: 5555,
        timeout_ms: 300,
    };
    let dev = |hw: &str, tid: Option<&str>| openkkm_discovery::DiscoveredDevice {
        kind: DeviceKind::InpasSmartSale,
        display_name: "INPAS".into(),
        hardware_id: hw.into(),
        transport: transport.clone(),
        serial_number: None,
        terminal_id: tid.map(Into::into),
        mac_address: None,
        usb_vid_pid: None,
        firmware_version: None,
    };
    assert_eq!(
        mgr.apply_discovered_devices(&[dev("inpas:tcp://192.0.2.30:5555", None)])
            .await,
        vec![2]
    );
    assert_eq!(
        mgr.apply_discovered_devices(&[dev("inpas:33333333", Some("33333333"))])
            .await,
        vec![2]
    );
    let snap = mgr.config_snapshot().await;
    assert_eq!(snap.devices.len(), 2);
    assert_eq!(
        snap.devices
            .iter()
            .find(|d| d.num_device == 2)
            .and_then(|d| d.hardware_id.as_deref()),
        Some("inpas:33333333")
    );
    mgr.shutdown_all().await;
    Ok(())
}

// П.13: OnOffUnut не блокирует сервер, пока идёт долгая операция, — быстрый отказ «занято».
#[tokio::test]
async fn on_off_unit_times_out_with_busy_error() -> TestResult {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let mgr = DeviceManager::new(base_config(""), None)?;
    mgr.upsert_device(hung_atol(3, port, 4_000)).await?;
    let app = router(mgr.clone());
    let long = post_at(
        &app,
        "/Execute/async",
        json!({"Command":"OpenShift","NumDevice":3,"IdCommand":"long-op"}),
    )
    .await?;
    assert_eq!(long.status, ExecuteStatus::Run);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let resp = tokio::time::timeout(
        Duration::from_secs(6),
        post(
            &app,
            json!({"Command":"OnOffUnut","NumDevice":2,"OnOff":false}),
        ),
    )
    .await??;
    assert_eq!(resp.status, ExecuteStatus::Error);
    assert_eq!(
        resp.error_kind.as_deref(),
        Some("DeviceBusy"),
        "{}",
        resp.error
    );
    assert!(resp.error.contains("занято"));
    drop(listener);
    mgr.shutdown_all().await;
    Ok(())
}

// П.14в: второй экземпляр сервера с тем же data_dir не стартует.
#[tokio::test]
async fn second_manager_with_same_data_dir_fails() -> TestResult {
    let dir = temp_dir();
    let cfg = base_config(&dir.to_string_lossy());
    let first = DeviceManager::new(cfg.clone(), None)?;
    let second = DeviceManager::new(cfg, None);
    assert!(
        matches!(&second, Err(e) if e.to_string().contains("другим процессом")),
        "второй экземпляр открыл тот же журнал"
    );
    first.shutdown_all().await;
    drop(first);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

// Безопасность: путь к ДТО 10 / pilot_nt из API принимается только из доверенных каталогов.
#[tokio::test]
async fn untrusted_native_library_path_is_rejected_by_manager() -> TestResult {
    let mut cfg = AppConfig::default();
    cfg.telemetry.enabled = false;
    cfg.server.allow_emulator = true;
    cfg.server.data_dir = String::new();
    let mgr = DeviceManager::new(cfg, None)?;

    let mut atol = hung_atol(7, 1, 300);
    atol.atol = Some(openkkm_core::config::AtolDeviceSettings {
        dto10_library_path: Some(r"\\attacker\share\fptr10.dll".into()),
        ..Default::default()
    });
    let err = mgr.upsert_device(atol).await;
    assert!(err.is_err(), "UNC-путь к fptr10 должен отклоняться");

    let mut sber = hung_atol(8, 1, 300);
    sber.kind = DeviceKind::SberbankPilot;
    sber.sberbank = Some(openkkm_core::config::SberbankDeviceSettings {
        pilot_library_path: Some("C:/Users/Public/Downloads/pilot_nt.dll".into()),
        ..Default::default()
    });
    let err = mgr.upsert_device(sber).await;
    assert!(err.is_err(), "pilot_nt из Downloads должен отклоняться");
    Ok(())
}

// Остановка через /api/shutdown отклоняется (409), пока выполняется меняющая состояние команда.
#[tokio::test]
async fn shutdown_is_refused_while_command_is_running() -> TestResult {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let mgr = DeviceManager::new(base_config(""), None)?;
    mgr.upsert_device(hung_atol(3, port, 600)).await?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: Some(shutdown_tx),
    });
    let shutdown = || {
        Request::builder()
            .method("POST")
            .uri("/api/shutdown")
            .body(Body::empty())
    };
    let long = post_at(
        &app,
        "/Execute/async",
        json!({"Command":"OpenShift","NumDevice":3,"IdCommand":"shutdown-op"}),
    )
    .await?;
    assert_eq!(long.status, ExecuteStatus::Run);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mgr.has_active_command());
    let resp = app.clone().oneshot(shutdown()?).await?;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024).await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    assert!(body["error"]
        .as_str()
        .is_some_and(|s| s.contains("фискальная или банковская")));
    assert!(!*shutdown_rx.borrow());

    // После завершения команды остановка разрешена (зависшая ККТ отпускает её по тайм-аутам).
    drop(listener);
    for _ in 0..600 {
        if !mgr.has_active_command() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!mgr.has_active_command());
    let resp = app.clone().oneshot(shutdown()?).await?;
    assert_eq!(resp.status(), StatusCode::OK);
    mgr.shutdown_all().await;
    Ok(())
}

// Ревью: /api/shutdown проверял операции один раз и 120 мс до остановки принимал новые
// команды. Теперь приём закрывается сразу, принятые команды дожидаются, а при отказе
// приём открывается снова.
#[tokio::test]
async fn shutdown_closes_command_intake_and_waits_for_accepted() -> TestResult {
    let mgr = DeviceManager::new(base_config(""), None)?;
    let updater = openkkm_server::updater::AutoUpdater::new(Default::default());
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: updater.clone(),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: Some(shutdown_tx),
    });
    let shutdown = || {
        Request::builder()
            .method("POST")
            .uri("/api/shutdown")
            .body(Body::empty())
    };

    // Принятая команда, не завершившаяся за отведённое время: остановка — 409,
    // приём команд снова открыт.
    let permit = updater.gate().enter();
    assert!(permit.is_some());
    let resp = app.clone().oneshot(shutdown()?).await?;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(!*shutdown_rx.borrow());
    assert!(
        !updater.gate().is_installing(),
        "приём команд не открыт обратно"
    );

    // Команда завершается, пока остановка ждёт: остановка проходит.
    let release = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(permit);
    };
    let (resp, ()) = tokio::join!(app.clone().oneshot(shutdown()?), release);
    assert_eq!(resp?.status(), StatusCode::OK);

    // Сразу после ответа новые команды отклоняются, а не начинаются.
    let mut body = sale();
    body["IdCommand"] = json!("after-shutdown");
    let refused = post(&app, body).await?;
    assert_eq!(refused.status, ExecuteStatus::Error);
    assert!(
        refused.error.contains("останавливается"),
        "{}",
        refused.error
    );
    assert_eq!(
        refused.error_kind.as_deref(),
        Some(openkkm_core::api::ERROR_KIND_BUSY)
    );
    mgr.shutdown_all().await;
    Ok(())
}

// Ревью: числовой IdCommand (1С может передать число) отклонялся при разборе /Execute.
#[tokio::test]
async fn numeric_id_command_is_accepted() -> TestResult {
    let mgr = DeviceManager::new(base_config(""), None)?;
    let app = router(mgr.clone());
    let mut body = sale();
    body["PayByProcessing"] = json!(false);
    body["IdCommand"] = json!(12345);
    let resp = post(&app, body.clone()).await?;
    assert_eq!(resp.status, ExecuteStatus::Ok, "{}", resp.error);
    assert_eq!(resp.id_command, "12345");
    // Повтор с тем же числом — сохранённый результат, а не второй чек.
    let again = post(&app, body).await?;
    assert_eq!(again.id_command, "12345");
    assert_eq!(again.check_number, resp.check_number);
    let rezult = post(&app, json!({"Command":"GetRezult","IdCommand":12345})).await?;
    assert_eq!(rezult.status, ExecuteStatus::Ok, "{}", rezult.error);
    mgr.shutdown_all().await;
    Ok(())
}

// Ревью (критично): IdCommand, сгенерированный Native Messaging хостом (заголовок
// X-OpenKKM-Auto-Id: 1), — автоматический: повтор с новым сгенерированным IdCommand
// не запускает вторую операцию, а возвращает статус первой с её IdCommand.
#[tokio::test]
async fn addin_generated_id_is_deduplicated_by_body() -> TestResult {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let mgr = DeviceManager::new(base_config(""), None)?;
    mgr.upsert_device(hung_atol(3, port, 3000)).await?;
    let app = router(mgr.clone());
    let send = |id: &'static str| {
        let app = app.clone();
        async move {
            let body = json!({"Command":"RegisterCheck","NumDevice":3,"TaxVariant":0,"Cash":10.0,
                "IdCommand": id,
                "CheckStrings":[{"Register":{"Name":"Кофе","Quantity":1,"Price":10,"Tax":22}}]});
            let req = Request::builder()
                .method("POST")
                .uri("/Execute/async")
                .header("Content-Type", "application/json")
                .header(openkkm_core::api::AUTO_ID_HEADER, "1")
                .body(Body::from(body.to_string()))?;
            let resp = app.oneshot(req).await?;
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
            Ok::<CommandResponse, Box<dyn std::error::Error>>(serde_json::from_slice(&bytes)?)
        }
    };
    let first = send("addin-a").await?;
    assert_eq!(first.id_command, "addin-a");
    let second = send("addin-b").await?;
    assert_eq!(second.status, ExecuteStatus::Run);
    assert_eq!(
        second.id_command, "addin-a",
        "повтор запустил новую операцию"
    );
    drop(listener);
    mgr.shutdown_all().await;
    Ok(())
}

// Ревью: повтор без IdCommand получал в расширении новый IdCommand B, сервер распознавал
// выполняющуюся команду A и возвращал её статус, но B нигде не регистрировал: при потере
// этого ответа учётная система (знающая только B) получала на GetRezult(B) «не найдено».
// Теперь B регистрируется в журнале как псевдоним A — GetRezult(B) возвращает результат A,
// в том числе после перезапуска сервера.
#[tokio::test]
async fn addin_repeat_id_is_alias_of_original_in_journal() -> TestResult {
    let dir = temp_dir();
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let mgr = DeviceManager::new(base_config(&dir.to_string_lossy()), None)?;
    mgr.upsert_device(hung_atol(3, port, 3000)).await?;
    let app = router(mgr.clone());
    let send = |id: &'static str| {
        let app = app.clone();
        async move {
            let body = json!({"Command":"RegisterCheck","NumDevice":3,"TaxVariant":0,"Cash":10.0,
                "IdCommand": id,
                "CheckStrings":[{"Register":{"Name":"Кофе","Quantity":1,"Price":10,"Tax":22}}]});
            let req = Request::builder()
                .method("POST")
                .uri("/Execute/async")
                .header("Content-Type", "application/json")
                .header(openkkm_core::api::AUTO_ID_HEADER, "1")
                .body(Body::from(body.to_string()))?;
            let resp = app.oneshot(req).await?;
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
            Ok::<CommandResponse, Box<dyn std::error::Error>>(serde_json::from_slice(&bytes)?)
        }
    };
    let first = send("addin-alias-a").await?;
    assert_eq!(first.id_command, "addin-alias-a");
    let second = send("addin-alias-b").await?;
    assert_eq!(second.id_command, "addin-alias-a", "{second:?}");
    assert!(
        second.warning.contains("addin-alias-b"),
        "{}",
        second.warning
    );
    // Ответ на повтор потерян: учётная система знает только IdCommand повтора.
    let rezult = post(
        &app,
        json!({"Command":"GetRezult","IdCommand":"addin-alias-b"}),
    )
    .await?;
    assert_eq!(rezult.status, ExecuteStatus::Ok, "{}", rezult.error);
    let inner = rezult.rezult.ok_or("нет Rezult")?;
    assert_eq!(inner.id_command, "addin-alias-a");
    assert_eq!(inner.command, "RegisterCheck");
    // Повтор с тем же IdCommand повтора — снова статус исходной команды, без новой операции.
    let third = send("addin-alias-b").await?;
    assert_eq!(third.id_command, "addin-alias-a", "{third:?}");
    mgr.shutdown_all().await;
    drop(app);
    drop(mgr);
    drop(listener);
    // Псевдоним сохранён в журнале и переживает перезапуск (копия журнала: блокировку
    // каталога держит ещё не завершившаяся задача зависшей команды).
    let restarted = temp_dir();
    std::fs::create_dir_all(&restarted)?;
    std::fs::copy(
        dir.join("commands_wal.jsonl"),
        restarted.join("commands_wal.jsonl"),
    )?;
    let mgr = DeviceManager::new(base_config(&restarted.to_string_lossy()), None)?;
    let app = router(mgr.clone());
    let rezult = post(
        &app,
        json!({"Command":"GetRezult","IdCommand":"addin-alias-b"}),
    )
    .await?;
    assert_eq!(rezult.status, ExecuteStatus::Ok, "{}", rezult.error);
    let inner = rezult.rezult.ok_or("нет Rezult")?;
    assert_eq!(inner.id_command, "addin-alias-a");
    mgr.shutdown_all().await;
    drop(app);
    drop(mgr);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(restarted);
    Ok(())
}

// Ревью: повтор B без IdCommand, пришедший одновременно с исходной командой A, пока A
// зарезервирована, но ещё не записана в журнал, получал «выполняется» с IdCommand=A, а
// псевдоним B не регистрировался (записи A ещё нет): GetRezult(B) — «не найдено», повтор с
// явным B после завершения A — вторая операция. Псевдоним регистрируется после записи A.
#[tokio::test]
async fn parallel_repeat_without_id_is_aliased_before_original_registered() -> TestResult {
    let dir = temp_dir();
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let mgr = DeviceManager::new(base_config(&dir.to_string_lossy()), None)?;
    mgr.upsert_device(hung_atol(3, port, 500)).await?;
    let app = router(mgr.clone());
    let send = |name: String, id: String, auto: bool| {
        let app = app.clone();
        async move {
            let body = json!({"Command":"RegisterCheck","NumDevice":3,"TaxVariant":0,"Cash":10.0,
                "IdCommand": id,
                "CheckStrings":[{"Register":{"Name":name,"Quantity":1,"Price":10,"Tax":22}}]});
            let mut req = Request::builder()
                .method("POST")
                .uri("/Execute/async")
                .header("Content-Type", "application/json");
            if auto {
                req = req.header(openkkm_core::api::AUTO_ID_HEADER, "1");
            }
            let req = req
                .body(Body::from(body.to_string()))
                .map_err(|e| e.to_string())?;
            let Ok(resp) = app.oneshot(req).await;
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::from_slice::<CommandResponse>(&bytes).map_err(|e| e.to_string())
        }
    };
    // Пары одинаковых запросов без IdCommand отправляются одновременно.
    let pairs = 10;
    let mut tasks = Vec::new();
    for i in 0..pairs {
        let name = format!("Кофе {i}");
        for side in ["a", "b"] {
            let id = format!("par-{i}-{side}");
            tasks.push((i, id.clone(), tokio::spawn(send(name.clone(), id, true))));
        }
    }
    let mut responses = std::collections::HashMap::new();
    for (i, id, task) in tasks {
        responses.insert(id, (i, task.await??));
    }
    for i in 0..pairs {
        let (a_id, b_id) = (format!("par-{i}-a"), format!("par-{i}-b"));
        let ra = &responses.get(&a_id).ok_or("нет ответа")?.1;
        let rb = &responses.get(&b_id).ok_or("нет ответа")?.1;
        // Одна из команд — исходная, другая — её повтор.
        let (original, repeat_id) = if ra.id_command == a_id {
            (a_id.clone(), b_id.clone())
        } else {
            (b_id.clone(), a_id.clone())
        };
        assert_eq!(ra.id_command, original, "{i}: {ra:?}");
        assert_eq!(rb.id_command, original, "{i}: {rb:?}");
        let rezult = post(
            &app,
            json!({"Command":"GetRezult","IdCommand": repeat_id.clone()}),
        )
        .await?;
        assert_eq!(rezult.status, ExecuteStatus::Ok, "{i}: {}", rezult.error);
        let inner = rezult.rezult.ok_or("нет Rezult")?;
        assert_eq!(inner.id_command, original, "{i}");
        // Повтор с явным IdCommand повтора — результат исходной команды, а не новая операция.
        let explicit = send(format!("Кофе {i}"), repeat_id, false).await?;
        assert_eq!(explicit.id_command, original, "{i}: {explicit:?}");
    }
    drop(listener);
    mgr.shutdown_all().await;
    Ok(())
}

/// Во время установки обновления (барьер закрыт после повторной проверки касс) новая
/// оплата не начинается, а после снятия барьера команды снова принимаются.
#[tokio::test]
async fn execute_is_rejected_while_update_is_being_installed() -> TestResult {
    let dir = temp_dir();
    let mgr = DeviceManager::new(base_config(&dir.to_string_lossy()), None)?;
    let updater = openkkm_server::updater::AutoUpdater::new(Default::default());
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: updater.clone(),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: None,
    });
    let lock = updater
        .acquire_install_lock(true, mgr.as_ref())
        .await
        .map_err(|e| e.to_string())?;
    let resp = post(&app, sale()).await?;
    assert_eq!(resp.status, ExecuteStatus::Error);
    assert!(
        resp.error.contains("Идёт установка обновления"),
        "{}",
        resp.error
    );
    assert_eq!(total_commands(&mgr, 1), 0, "оплата не должна начаться");
    drop(lock);
    let ok = post(&app, json!({"Command":"GetDataKKT","NumDevice":1})).await?;
    assert_eq!(ok.status, ExecuteStatus::Ok);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
