use axum::body::Body;
use axum::http::{Request, StatusCode};
use openkkm_core::api::{CommandResponse, ExecuteStatus};
use openkkm_core::config::{AppConfig, DeviceConfig, DeviceKind, TransportConfig};
use openkkm_core::driver::DeviceDriver;
use openkkm_driver_atol::protocol::{encode_frame, unescape_bytes, CMD_ACK, CMD_ADD, CMD_REQ, STATE_RESULT};
use openkkm_driver_atol::Atol5Driver;
use openkkm_driver_inpas::protocol::{tags as inpas_tags, SmartSaleMessage, ACK, NAK};
use openkkm_driver_inpas::InpasDriver;
use openkkm_server::http::{build_router, AppState};
use openkkm_server::manager::DeviceManager;
use openkkm_transport::mock::{MockAction, MockTransport};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

async fn post_execute(app: &axum::Router, payload: Value) -> CommandResponse {
    let req = Request::builder()
        .method("POST")
        .uri("/Execute")
        .header("Content-Type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap_or_else(|_| unreachable!());
    let resp = app
        .clone()
        .oneshot(req)
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap_or_else(|_| unreachable!());
    serde_json::from_slice(&bytes).unwrap_or_else(|_| unreachable!())
}

#[tokio::test]
async fn full_fiscal_bridge_http_lifecycle_and_idempotency() {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = String::new(); // in-memory WAL for test isolation
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: None,
    });

    // 1. List devices
    let list = post_execute(&app, json!({ "Command": "List" })).await;
    assert_eq!(list.status, ExecuteStatus::Ok);
    assert_eq!(list.list_unit.as_ref().map(Vec::len), Some(2));

    // 2. GetServerData
    let srv = post_execute(&app, json!({ "Command": "GetServerData" })).await;
    assert_eq!(srv.status, ExecuteStatus::Ok);
    assert_eq!(
        srv.server_data.as_ref().map(|s| s.server_name.as_str()),
        Some("OpenKKM (Rust)")
    );

    // 3. Parse marking code via GetGoodCodeData
    let mk = post_execute(
        &app,
        json!({
            "Command": "GetGoodCodeData",
            "BarCode": "010463010678999621VI3)2oZSN_nXf\u{001d}91EE06\u{001d}92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk="
        }),
    )
    .await;
    assert_eq!(mk.status, ExecuteStatus::Ok);
    assert_eq!(
        mk.data_product_code.as_ref().map(|d| d.gtin.as_str()),
        Some("04630106789996")
    );

    // 4. Register fiscal check WITH coordinated acquiring (PayByProcessing = true) + FFD 1.2 marking
    let id_cmd = "idemp-check-0001";
    let check_payload = json!({
        "Command": "RegisterCheck",
        "NumDevice": 1,
        "IdCommand": id_cmd,
        "IsFiscalCheck": true,
        "TypeCheck": 0,
        "CashierName": "Тест Кассир",
        "ElectronicPayment": 250.50,
        "PayByProcessing": true,
        "NumDeviceByProcessing": 2,
        "CheckStrings": [
            {
                "Register": {
                    "Name": "Сыр Российский",
                    "Quantity": 1.0,
                    "Price": 250.50,
                    "Amount": 250.50,
                    "Tax": 10,
                    "SignMethodCalculation": 4,
                    "SignCalculationObject": 33,
                    "MeasureOfQuantity": 0,
                    "GoodCodeData": {
                        "BarCode": "010463010678999621VI3)2oZSN_nXf\u{001d}91EE06\u{001d}92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk="
                    }
                }
            }
        ]
    });

    let r1 = post_execute(&app, check_payload.clone()).await;
    assert_eq!(r1.status, ExecuteStatus::Ok);
    assert!(r1.check_number.is_some());
    assert!(r1.qr_code.is_some());
    assert!(r1.rezult_processing.is_some());
    assert_eq!(
        r1.rezult_processing.as_ref().map(|p| p.status),
        Some(ExecuteStatus::Ok)
    );
    assert_eq!(
        r1.rezult_processing.as_ref().map(|p| p.command.as_str()),
        Some("PayByPaymentCard")
    );
    assert!(r1.universal_id.is_some());
    assert!(r1.rrn_code.is_some());
    assert_eq!(r1.marking_code_validation.as_ref().map(Vec::len), Some(1));

    // 5. Idempotency: re-submitting the SAME IdCommand returns the exact stored Status (Ok) and SAME check_number!
    let r2 = post_execute(&app, check_payload).await;
    assert_eq!(r2.status, ExecuteStatus::Ok);
    assert_eq!(r2.check_number, r1.check_number);

    // 6. GetRezult(IdCommand) returns canonical envelope: Command="GetRezult", Status=0, Rezult={...}
    let gr = post_execute(
        &app,
        json!({ "Command": "GetRezult", "IdCommand": id_cmd }),
    )
    .await;
    assert_eq!(gr.command, "GetRezult");
    assert_eq!(gr.status, ExecuteStatus::Ok);
    let inner = gr.rezult.as_deref();
    assert!(inner.is_some(), "GetRezult must carry inner Rezult object");
    assert_eq!(inner.and_then(|r| r.check_number), r1.check_number);
    assert_eq!(inner.map(|r| r.command.as_str()), Some("RegisterCheck"));

    // 7. Concurrent burst: 25 parallel RegisterCheck calls hit the same KKT actor cleanly with zero lost checks
    let mut handles = Vec::new();
    for i in 0..25u32 {
        let app_c = app.clone();
        handles.push(tokio::spawn(async move {
            post_execute(
                &app_c,
                json!({
                    "Command": "RegisterCheck",
                    "NumDevice": 1,
                    "IdCommand": format!("burst-{i}"),
                    "IsFiscalCheck": true,
                    "TypeCheck": 0,
                    "Cash": 10.0,
                    "CheckStrings": [{
                        "Register": {
                            "Name": format!("Item {i}"),
                            "Quantity": 1.0,
                            "Price": 10.0,
                            "Amount": 10.0,
                            "Tax": -1
                        }
                    }]
                }),
            )
            .await
        }));
    }
    let mut check_nums = Vec::new();
    for h in handles {
        let res = h.await.unwrap_or_else(|_| unreachable!());
        assert_eq!(res.status, ExecuteStatus::Ok);
        check_nums.push(res.check_number.unwrap_or(0));
    }
    check_nums.sort_unstable();
    check_nums.dedup();
    assert_eq!(check_nums.len(), 25);

    // 6. Coordinated CloseShiftWithSettlement (Z-report + INPAS Settlement + slip print)
    let eod = post_execute(
        &app,
        json!({
            "Command": "CloseShiftWithSettlement",
            "NumDevice": 1,
            "CashierName": "Тест Кассир",
            "IdCommand": "eod-0001"
        }),
    )
    .await;
    assert_eq!(eod.status, ExecuteStatus::Ok);
    assert!(eod.slip.as_deref().unwrap_or("").contains("СВЕРКА ИТОГОВ"));

    mgr.shutdown_all().await;
}

#[tokio::test]
async fn cors_preflight_mirrors_origin_credentials_custom_headers_and_private_network() {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = String::new();
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: None,
    });

    let req = Request::builder()
        .method("OPTIONS")
        .uri("/Execute")
        .header("Origin", "https://crm.example.ru")
        .header("Access-Control-Request-Method", "POST")
        .header("Access-Control-Request-Headers", "content-type, authorization, x-requested-with")
        .header("Access-Control-Request-Private-Network", "true")
        .body(Body::empty())
        .unwrap_or_else(|_| unreachable!());

    let resp = app.oneshot(req).await.unwrap_or_else(|_| unreachable!());
    assert!(resp.status().is_success());
    let h = resp.headers();
    assert_eq!(
        h.get("access-control-allow-origin").and_then(|v| v.to_str().ok()),
        Some("https://crm.example.ru")
    );
    assert_eq!(
        h.get("access-control-allow-credentials").and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(
        h.get("access-control-allow-private-network").and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let allow_hdrs = h
        .get("access-control-allow-headers")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(allow_hdrs.contains("x-requested-with"));

    mgr.shutdown_all().await;
}

#[tokio::test]
async fn basic_auth_and_allowed_origins_protect_execute_endpoint() {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = String::new();
    cfg.server.auth_user = "cashier".to_string();
    cfg.server.auth_password = "secret".to_string();
    cfg.server.allowed_origins = vec!["https://allowed.example.ru".to_string()];
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: "cashier".to_string(),
        auth_password: "secret".to_string(),
        shutdown_tx: None,
    });

    // 1. Missing Authorization -> 401
    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Execute")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"Command":"List"}"#))
                .unwrap_or_else(|_| unreachable!()),
        )
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Valid Basic Auth (`cashier:secret` = `Y2FzaGllcg==` -> `Y2FzaGllcjtzZWNyZXQ`? compute exact via base64!)
    let auth_header = format!(
        "Basic {}",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "cashier:secret")
    );

    // Disallowed Origin even with valid password -> 401
    let r_bad_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Execute")
                .header("Authorization", &auth_header)
                .header("Origin", "https://evil.example.net")
                .body(Body::from(r#"{"Command":"List"}"#))
                .unwrap_or_else(|_| unreachable!()),
        )
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(r_bad_origin.status(), StatusCode::UNAUTHORIZED);

    // Allowed Origin + valid Basic Auth -> 200 OK
    let r_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Execute")
                .header("Authorization", &auth_header)
                .header("Origin", "https://allowed.example.ru")
                .body(Body::from(r#"{"Command":"List"}"#))
                .unwrap_or_else(|_| unreachable!()),
        )
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(r_ok.status(), StatusCode::OK);

    mgr.shutdown_all().await;
}

#[tokio::test]
async fn forgiving_crm_json_internet_validation_not_found_and_sbp_qr() {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = String::new();
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: None,
    });

    // 1. Real-world messy CRM payload (BOM + nulls + string numbers + comma decimals + negative timeout)
    let raw_messy = "\u{feff}{\
        \"Command\":\"RegisterCheck\",\
        \"NumDevice\":null,\
        \"IdCommand\":\"crm-messy-001\",\
        \"IsFiscalCheck\":\"true\",\
        \"TypeCheck\":\"0\",\
        \"Timeout\":-1,\
        \"InternetMode\":\"true\",\
        \"CashLessType1\":\"450,00\",\
        \"CheckStrings\":[{\"Register\":{\"Name\":\"Аренда\",\"Quantity\":\"1,5\",\"Price\":\"300\",\"Amount\":null,\"Tax\":\"22\"}}]\
    }";
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Execute")
                .header("Content-Type", "text/plain")
                .body(Body::from(raw_messy))
                .unwrap_or_else(|_| unreachable!()),
        )
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap_or_else(|_| unreachable!());
    let parsed: CommandResponse = serde_json::from_slice(&body).unwrap_or_else(|_| unreachable!());
    assert_eq!(parsed.status, ExecuteStatus::Ok);
    // InternetMode=true without PlaceMarket/ClientAddress MUST produce FNS ЕД-7-20/236@ warning!
    assert!(parsed.warning.contains("1187"));
    assert!(parsed.warning.contains("1008"));

    // 2. Missing device returns NotFound (Status = 3)
    let nf = post_execute(&app, json!({ "Command": "XReport", "NumDevice": 99 })).await;
    assert_eq!(nf.status, ExecuteStatus::NotFound);

    // 3. PrintSbpQr works and echoes QR link
    let qr = post_execute(
        &app,
        json!({
            "Command": "PrintSbpQr",
            "NumDevice": 1,
            "Amount": 750.0,
            "CodeQR": "https://qr.nspk.ru/AD100004TEST"
        }),
    )
    .await;
    assert_eq!(qr.status, ExecuteStatus::Ok);
    assert_eq!(qr.qr_code.as_deref(), Some("https://qr.nspk.ru/AD100004TEST"));

    // 4. Disabled acquiring terminal blocks PayByProcessing before printing fiscal receipt!
    let _ = post_execute(
        &app,
        json!({ "Command": "OnOffUnut", "NumDevice": 2, "OnOff": false }),
    )
    .await;
    let declined = post_execute(
        &app,
        json!({
            "Command": "RegisterCheck",
            "NumDevice": 1,
            "IdCommand": "acq-disabled-check",
            "IsFiscalCheck": true,
            "ElectronicPayment": 100.0,
            "PayByProcessing": true,
            "NumDeviceByProcessing": 2,
            "CheckStrings": [{ "Register": { "Name": "Вода", "Quantity": 1, "Price": 100, "Amount": 100 } }]
        }),
    )
    .await;
    assert_eq!(declined.status, ExecuteStatus::Error);
    assert!(declined.check_number.is_none());
    assert!(declined.error.contains("Отказ эквайринга"));

    mgr.shutdown_all().await;
}

#[tokio::test]
async fn updater_config_toggles_and_health_endpoint_work() {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = String::new();
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());
    let updater = openkkm_server::updater::AutoUpdater::new(Default::default());
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: updater.clone(),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: None,
    });

    // Update shift-safe auto-updater settings via HTTP API
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/update/config")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    r#"{"auto_apply":true,"auto_apply_only_when_shift_closed":true,"check_interval_hours":4}"#,
                ))
                .unwrap_or_else(|_| unreachable!()),
        )
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(r.status(), StatusCode::OK);
    let st = updater.status().await;
    assert!(st.auto_apply);
    assert!(st.auto_apply_only_when_shift_closed);

    // Health endpoint returns server version and alerts array
    let h = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/health")
                .body(Body::empty())
                .unwrap_or_else(|_| unreachable!()),
        )
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(h.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(h.into_body(), 1024 * 1024)
        .await
        .unwrap_or_else(|_| unreachable!());
    let val: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| unreachable!());
    assert_eq!(val["server"], "OpenKKM");
    assert_eq!(val["status"], "ok");
    assert!(val["devices"].is_array());
    assert!(val["alerts"].is_array());

    mgr.shutdown_all().await;
}

#[tokio::test]
async fn chaos_atol5_recovers_from_disconnect_and_garbage() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);

    let mock = MockTransport::with_responder("atol5-chaos", move |written| {
        let unesc = unescape_bytes(&written[3..]).unwrap_or_default();
        let tid = unesc[0];
        let cmd = unesc[1];
        if cmd == CMD_ACK {
            return vec![];
        }
        let n = calls_c.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            // First attempt: simulate sudden USB cable glitch (timeout)
            return vec![MockAction::Timeout];
        }
        if cmd == CMD_ADD || cmd == CMD_REQ {
            let mut body = vec![STATE_RESULT];
            body.extend_from_slice(
                br#"{"serialNumber":"0010610999","fnNumber":"9999078900012345","firmwareVersion":"5.12.0","paperPresent":true,"shiftState":"opened"}"#,
            );
            let mut noisy = vec![0xFF, 0x00, 0x13, 0x37]; // garbage before STX
            noisy.extend_from_slice(&encode_frame(tid, &body).unwrap_or_default());
            vec![MockAction::Bytes(noisy)]
        } else {
            vec![]
        }
    });
    // Fail initial connect once, then succeed on automatic backoff retry!
    mock.set_connect_failures(1);
    mock.set_max_read_chunk(4);

    let cfg = DeviceConfig {
        num_device: 1,
        id_device: "atol-chaos-1".to_string(),
        name: "ATOL Chaos".to_string(),
        kind: DeviceKind::Atol5,
        enabled: true,
        hardware_id: Some("atol:0010610999".to_string()),
        auto_managed: true,
        transport: TransportConfig::Virtual,
        atol: None,
        shtrih: None,
        inpas: None,
        sberbank: None,
        scale: None,
    };

    let mut driver = Atol5Driver::new(cfg, Box::new(mock));
    let res = driver.init().await;
    assert!(res.is_ok(), "Atol5Driver should recover cleanly: {res:?}");
    let item = driver.list_item(true);
    assert_eq!(item.kkt_number, "0010610999");
    assert_eq!(item.fn_number, "9999078900012345");
}

#[tokio::test]
async fn chaos_inpas_recovers_from_nak_and_completes_payment() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let att_c = Arc::clone(&attempts);

    let mock = MockTransport::with_responder("inpas-chaos", move |written| {
        if written.len() == 1 && written[0] == ACK {
            return vec![];
        }
        let n = att_c.fetch_add(1, Ordering::SeqCst);
        if n < 2 {
            // Simulate 2x NAKs before terminal accepts frame
            return vec![MockAction::Bytes(vec![NAK])];
        }
        let mut reply = SmartSaleMessage::new();
        reply.set_str(inpas_tags::STATUS, "1");
        reply.set_str(inpas_tags::RESPONSE_CODE_HOST, "00");
        reply.set_str(inpas_tags::REFERENCE_NUMBER, "987654321012");
        reply.set_str(inpas_tags::AUTHORIZATION_CODE, "OK777");
        reply.set_str(inpas_tags::PAN, "2202****9999");
        reply.set_str(inpas_tags::TEXT_RESPONSE, "ОДОБРЕНО");
        reply.set_str(inpas_tags::RECEIPT_DATA_90, "СЛИП INPAS ОДОБРЕНО");

        let mut bytes = vec![ACK];
        bytes.extend_from_slice(&reply.encode_frame().unwrap_or_default());
        vec![MockAction::Bytes(bytes)]
    });
    mock.set_connect_failures(1);
    mock.set_max_read_chunk(7);

    let cfg = DeviceConfig {
        num_device: 2,
        id_device: "inpas-chaos-2".to_string(),
        name: "INPAS Chaos".to_string(),
        kind: DeviceKind::InpasSmartSale,
        enabled: true,
        hardware_id: Some("inpas:95039854".to_string()),
        auto_managed: true,
        transport: TransportConfig::Virtual,
        atol: None,
        shtrih: None,
        inpas: None,
        sberbank: None,
        scale: None,
    };

    let mut driver = InpasDriver::new(cfg, Box::new(mock));
    let req = openkkm_core::CommandRequest {
        command: "PayByPaymentCard".to_string(),
        num_device: 2,
        amount: Some(499.90),
        receipt_number: Some("CHK-42".to_string()),
        id_command: Some("inpas-pay-1".to_string()),
        ..Default::default()
    };

    let resp = driver
        .execute(&req)
        .await
        .unwrap_or_else(|e| unreachable!("INPAS driver failed: {e}"));
    assert_eq!(resp.status, ExecuteStatus::Ok);
    assert_eq!(resp.rrn_code.as_deref(), Some("987654321012"));
    assert_eq!(resp.authorization_code.as_deref(), Some("OK777"));
    assert_eq!(resp.slip.as_deref(), Some("СЛИП INPAS ОДОБРЕНО"));
}

#[tokio::test]
async fn plug_and_play_auto_provisions_and_rebinds_com_and_ip_drift() {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = String::new();
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());

    // Simulate plugging in a real ATOL 55Ф on COM3 and PAX Q25 on 192.168.1.45:5555
    let first_scan = vec![
        openkkm_discovery::DiscoveredDevice {
            kind: DeviceKind::Atol5,
            display_name: "АТОЛ 55Ф (00106225250011)".to_string(),
            hardware_id: "atol:00106225250011".to_string(),
            transport: TransportConfig::Serial {
                port: "COM3".to_string(),
                baud_rate: 115200,
                timeout_ms: 5000,
            },
            serial_number: Some("00106225250011".to_string()),
            terminal_id: None,
            mac_address: None,
            usb_vid_pid: Some("2912:0019".to_string()),
            firmware_version: Some("5.12.0".to_string()),
        },
        openkkm_discovery::DiscoveredDevice {
            kind: DeviceKind::InpasSmartSale,
            display_name: "INPAS: Платежный терминал (TID 95039854)".to_string(),
            hardware_id: "inpas:95039854".to_string(),
            transport: TransportConfig::Tcp {
                host: "192.168.1.45".to_string(),
                port: 5555,
                timeout_ms: 5000,
            },
            serial_number: None,
            terminal_id: Some("95039854".to_string()),
            mac_address: Some("C8:40:52:E4:7E:C5".to_string()),
            usb_vid_pid: None,
            firmware_version: Some("INPAS-SA".to_string()),
        },
    ];

    let slots = mgr.apply_discovered_devices(&first_scan).await;
    // Automatically took slot 1 (KKT) and slot 2 (INPAS), replacing default emulators!
    assert_eq!(slots, vec![1, 2]);
    let snap1 = mgr.config_snapshot().await;
    assert_eq!(snap1.devices.len(), 2);
    assert_eq!(snap1.devices[0].kind, DeviceKind::Atol5);
    assert_eq!(snap1.devices[1].kind, DeviceKind::InpasSmartSale);

    // Simulate Windows reboot moving ATOL to COM7 and DHCP moving PAX Q25 to 192.168.1.89!
    let drifted_scan = vec![
        openkkm_discovery::DiscoveredDevice {
            transport: TransportConfig::Serial {
                port: "COM7".to_string(),
                baud_rate: 115200,
                timeout_ms: 5000,
            },
            ..first_scan[0].clone()
        },
        openkkm_discovery::DiscoveredDevice {
            transport: TransportConfig::Tcp {
                host: "192.168.1.89".to_string(),
                port: 5555,
                timeout_ms: 5000,
            },
            ..first_scan[1].clone()
        },
    ];

    let rebound_slots = mgr.apply_discovered_devices(&drifted_scan).await;
    // Rebound IN PLACE on slots 1 and 2 — no duplicate devices created!
    assert_eq!(rebound_slots, vec![1, 2]);
    let snap2 = mgr.config_snapshot().await;
    assert_eq!(snap2.devices.len(), 2);
    assert!(matches!(
        &snap2.devices[0].transport,
        TransportConfig::Serial { port, .. } if port == "COM7"
    ));
    assert!(matches!(
        &snap2.devices[1].transport,
        TransportConfig::Tcp { host, .. } if host == "192.168.1.89"
    ));

    // Simulate hardware_id changing on the same transport (e.g. COM6 learned TID 95039854):
    // must upgrade slot 2 in-place instead of creating a duplicate slot 3!
    let tid_learned = vec![openkkm_discovery::DiscoveredDevice {
        hardware_id: "inpas:95039854-relearned".to_string(),
        ..drifted_scan[1].clone()
    }];
    let upgraded_slots = mgr.apply_discovered_devices(&tid_learned).await;
    assert_eq!(upgraded_slots, vec![2]);
    assert_eq!(mgr.config_snapshot().await.devices.len(), 2);

    mgr.shutdown_all().await;
}

#[tokio::test]
async fn single_device_slot_fallback_routes_missing_slot_2_to_sole_acquiring_on_slot_3() {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = String::new();
    // Move acquiring emulator from slot 2 to slot 3 (simulating deleted slot 2 + renumbered slot 3)
    if let Some(acq) = cfg.devices.iter_mut().find(|d| d.num_device == 2) {
        acq.num_device = 3;
    }
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());

    // Direct PayByPaymentCard requesting missing NumDevice=2 -> routes to sole acquiring on slot 3!
    let pay = mgr
        .execute_command(
            serde_json::from_value(json!({
                "Command": "PayByPaymentCard",
                "NumDevice": 2,
                "IdCommand": "fallback-pay-1",
                "Amount": 350.0
            }))
            .unwrap_or_else(|_| unreachable!()),
        )
        .await;
    assert_eq!(pay.status, ExecuteStatus::Ok, "err: {}", pay.error);
    assert_eq!(pay.num_device, 3);

    // RegisterCheck with PayByProcessing=true & NumDeviceByProcessing=2 -> also routes to slot 3!
    let chk = mgr
        .execute_command(
            serde_json::from_value(json!({
                "Command": "RegisterCheck",
                "NumDevice": 1,
                "IdCommand": "fallback-chk-1",
                "IsFiscalCheck": true,
                "ElectronicPayment": 350.0,
                "PayByProcessing": true,
                "NumDeviceByProcessing": 2,
                "CheckStrings": [{ "Register": { "Name": "Аренда", "Quantity": 1, "Price": 350, "Amount": 350 } }]
            }))
            .unwrap_or_else(|_| unreachable!()),
        )
        .await;
    assert_eq!(chk.status, ExecuteStatus::Ok, "err: {}", chk.error);

    // Explicitly invalid slot NumDevice=99 still returns NotFound!
    let nf = mgr
        .execute_command(
            serde_json::from_value(json!({ "Command": "PayByPaymentCard", "NumDevice": 99 }))
                .unwrap_or_else(|_| unreachable!()),
        )
        .await;
    assert_eq!(nf.status, ExecuteStatus::NotFound);

    mgr.shutdown_all().await;
}

#[tokio::test]
async fn diagnostics_api_reports_and_rejects_unsafe_service_fix() {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = String::new();
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: None,
    });

    // 1. GET /api/diagnostics returns valid DiagnosticsReport JSON
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/diagnostics")
                .body(Body::empty())
                .unwrap_or_else(|_| unreachable!()),
        )
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap_or_else(|_| unreachable!());
    let v: Value = serde_json::from_slice(&body).unwrap_or_else(|_| unreachable!());
    assert!(v.get("overall").is_some());
    assert!(v.get("checks").and_then(Value::as_array).is_some());

    // 2. POST /api/diagnostics/fix rejects shell-injection service names cleanly
    let bad_fix = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/diagnostics/fix")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"action":"stop_service","target":"foo; calc.exe"}"#,
                ))
                .unwrap_or_else(|_| unreachable!()),
        )
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(bad_fix.status(), StatusCode::OK);
    let body2 = axum::body::to_bytes(bad_fix.into_body(), 1024 * 1024)
        .await
        .unwrap_or_else(|_| unreachable!());
    let v2: Value = serde_json::from_slice(&body2).unwrap_or_else(|_| unreachable!());
    assert_eq!(v2.get("ok").and_then(Value::as_bool), Some(false));

    mgr.shutdown_all().await;
}

#[tokio::test]
async fn blocks_localhost_origin_spoofing_and_handles_async_and_correction_safely() {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = String::new();
    cfg.server.allowed_origins = vec!["https://crm.example.com".to_string()];
    let mgr = DeviceManager::new(cfg, None).unwrap_or_else(|_| unreachable!());
    let updater = openkkm_server::updater::AutoUpdater::new(Default::default());
    let app = build_router(AppState {
        manager: Arc::clone(&mgr),
        updater,
        auth_user: "admin".to_string(),
        auth_password: "secret".to_string(),
        shutdown_tx: None,
    });

    // 1. Spoofed origin "http://localhost.evil.com" MUST be rejected with 401!
    let spoofed = Request::builder()
        .method("POST")
        .uri("/Execute")
        .header("content-type", "application/json")
        .header("origin", "http://localhost.evil.com")
        .header("authorization", "Basic YWRtaW46c2VjcmV0")
        .body(Body::from(r#"{"Command":"List"}"#))
        .unwrap_or_else(|_| unreachable!());
    let resp_spoof = app.clone().oneshot(spoofed).await.unwrap_or_else(|_| unreachable!());
    assert_eq!(resp_spoof.status(), StatusCode::UNAUTHORIZED);

    // 2. Empty password with CLI/env auth_user+auth_password MUST be rejected (no shadowing by empty config)!
    let empty_pw = Request::builder()
        .method("POST")
        .uri("/Execute")
        .header("content-type", "application/json")
        .header("origin", "https://crm.example.com")
        .header("authorization", "Basic YWRtaW46") // "admin:"
        .body(Body::from(r#"{"Command":"List"}"#))
        .unwrap_or_else(|_| unreachable!());
    let resp_empty_pw = app.clone().oneshot(empty_pw).await.unwrap_or_else(|_| unreachable!());
    assert_eq!(resp_empty_pw.status(), StatusCode::UNAUTHORIZED);

    // 3. Valid credentials + allowed origin -> List includes VersionProg and InnKkm!
    let valid_req = Request::builder()
        .method("POST")
        .uri("/Execute")
        .header("content-type", "application/json")
        .header("origin", "https://crm.example.com")
        .header("authorization", "basic YWRtaW46c2VjcmV0") // lowercase scheme per RFC 7235
        .body(Body::from(r#"{"Command":"List"}"#))
        .unwrap_or_else(|_| unreachable!());
    let resp_ok = app.clone().oneshot(valid_req).await.unwrap_or_else(|_| unreachable!());
    assert_eq!(resp_ok.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp_ok.into_body(), 1024 * 1024)
        .await
        .unwrap_or_else(|_| unreachable!());
    let list_res: CommandResponse = serde_json::from_slice(&body).unwrap_or_else(|_| unreachable!());
    assert!(list_res.version_prog.as_deref().unwrap_or("").starts_with("OpenKKM "));

    // 4. WaitTimeout=0 without IdCommand generates a UUID so GetRezult can fetch final result!
    let async_resp = mgr
        .execute_command(serde_json::from_value(json!({
            "Command": "OpenShift",
            "NumDevice": 1,
            "WaitTimeout": 0
        })).unwrap_or_else(|_| unreachable!()))
        .await;
    assert!(!async_resp.id_command.is_empty(), "WaitTimeout=0 without IdCommand must generate UUID");
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    let gr = mgr
        .execute_command(serde_json::from_value(json!({
            "Command": "GetRezult",
            "IdCommand": async_resp.id_command
        })).unwrap_or_else(|_| unreachable!()))
        .await;
    assert_eq!(gr.command, "GetRezult");
    assert_eq!(gr.status, ExecuteStatus::Ok);
    assert_eq!(gr.rezult.as_deref().map(|r| r.status), Some(ExecuteStatus::Ok));

    // 5. Correction receipt (TypeCheck=2) with PayByProcessing=true MUST NOT invoke acquiring terminal!
    let corr = mgr
        .execute_command(serde_json::from_value(json!({
            "Command": "RegisterCheck",
            "NumDevice": 1,
            "IdCommand": "corr-no-acq-1",
            "IsFiscalCheck": true,
            "TypeCheck": 2,
            "PayByProcessing": true,
            "ElectronicPayment": 100.0,
            "CheckStrings": [{ "Register": { "Name": "Коррекция", "Quantity": 1, "Price": 100.0, "Amount": 100.0, "Tax": -1 } }]
        })).unwrap_or_else(|_| unreachable!()))
        .await;
    assert_eq!(corr.status, ExecuteStatus::Ok);
    assert!(corr.rezult_processing.is_none(), "Correction receipt must NEVER trigger card terminal charge!");

    mgr.shutdown_all().await;
}
