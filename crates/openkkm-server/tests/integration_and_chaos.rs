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
    assert_eq!(r1.marking_code_validation.as_ref().map(Vec::len), Some(1));

    // 5. Idempotency: re-submitting the SAME IdCommand MUST return AlreadyDone (5) and SAME check_number!
    let r2 = post_execute(&app, check_payload).await;
    assert_eq!(r2.status, ExecuteStatus::AlreadyDone);
    assert_eq!(r2.check_number, r1.check_number);

    // 6. GetRezult(IdCommand) returns the stored result
    let gr = post_execute(
        &app,
        json!({ "Command": "GetRezult", "IdCommand": id_cmd }),
    )
    .await;
    assert_eq!(gr.status, ExecuteStatus::Ok);
    assert_eq!(gr.check_number, r1.check_number);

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

    mgr.shutdown_all().await;
}
