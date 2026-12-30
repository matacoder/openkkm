//! Диагностический архив (UX-01): состав, отсутствие секретов, обезличивание журналов,
//! предел размера и защита эндпоинта `GET /api/diag/archive`.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use openkkm_core::config::{
    AppConfig, AtolDeviceSettings, AtolOnlineSettings, DeviceConfig, DeviceKind,
    InpasDeviceSettings, ScaleDeviceSettings, ShtrihDeviceSettings, TransportConfig,
};
use openkkm_server::diag_archive::{
    build_archive, build_archive_with_limit, collect_offline, redact_config, REDACTED,
};
use openkkm_server::http::{build_router, csrf_token, AppState, CSRF_HEADER};
use openkkm_server::manager::DeviceManager;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

type TestResult = Result<(), String>;

/// Строковые секреты тестовой конфигурации — ни один не должен попасть в архив.
const STRING_SECRETS: &[&str] = &[
    "SECRET-AUTH-USER-q1",
    "SECRET-AUTH-PASS-q2",
    "SECRET-PERMIT-KEY-q3",
    "SECRET-LM-USER-q4",
    "SECRET-LM-PASS-q5",
    "SECRET-ATOL-ACCESS-q6",
    "SECRET-ATOL-OPER-q7",
    "SECRET-TID-q8",
    "SECRET-URLPASS-q9",
    "SECRET-QUERY-q10",
    "SECRET-LMURL-q11",
    "SECRET-FLEET-TOKEN-q12",
    "SECRET-FLEET-POINT-q13",
    "SECRET-FLEET-PATH-q14",
    "SECRET-AO-LOGIN-q12",
    "SECRET-AO-PASS-q13",
    "SECRET-AO-GROUP-q14",
    "SECRET-AO-ADDR-q15",
    "secret-ao-mail-q16@example.ru",
    "SECRET-AO-URLPASS-q17",
    "SECRET-AO-TOKEN-q18",
];
/// Числовые пароли (ШТРИХ-М, весы).
const NUMERIC_SECRETS: &[u32] = &[918_273, 827_364, 736_455];

/// Персональные данные в журнале — в архиве их быть не должно.
const LOG_PII: &[&str] = &[
    "500100732259",
    "+7 912 345-67-89",
    "ivan.petrov@example.ru",
    "Иванов Иван",
    "010460406000590021N4N57RTCBUZTQ",
    "C:\\Users\\Petrov",
    "+79991234567",
];

fn temp_dir(tag: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("openkkm-diag-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("logs")).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn device(num: u32, kind: DeviceKind) -> DeviceConfig {
    DeviceConfig {
        num_device: num,
        id_device: format!("dev-{num}"),
        name: format!("Устройство {num}"),
        kind,
        enabled: false,
        hardware_id: None,
        auto_managed: false,
        transport: TransportConfig::Tcp {
            host: "192.168.1.50".into(),
            port: 5555,
            timeout_ms: 1000,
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

/// Конфигурация, в которой заполнены все секретные поля.
fn secret_config(data_dir: &std::path::Path) -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.telemetry.enabled = false;
    cfg.server.data_dir = data_dir.display().to_string();
    cfg.server.auth_user = STRING_SECRETS[0].into();
    cfg.server.auth_password = STRING_SECRETS[1].into();
    cfg.permit_regim.api_key = Some(STRING_SECRETS[2].into());
    cfg.permit_regim.lm_chz_user = STRING_SECRETS[3].into();
    cfg.permit_regim.lm_chz_password = STRING_SECRETS[4].into();
    cfg.permit_regim.local_module_url = Some(format!(
        "http://lm:{}@127.0.0.1:5995/api?token={}",
        STRING_SECRETS[8], STRING_SECRETS[9]
    ));
    cfg.permit_regim.lm_chz_url = format!("https://user:{}@127.0.0.1:5995/", STRING_SECRETS[10]);
    cfg.fleet.enabled = true;
    cfg.fleet.token = STRING_SECRETS[11].into();
    cfg.fleet.point_id = STRING_SECRETS[12].into();
    cfg.fleet.server_url = format!(
        "https://fleet:{}@fleet.example.ru:8443/{}?t={}",
        STRING_SECRETS[11], STRING_SECRETS[13], STRING_SECRETS[11]
    );
    let mut atol = device(1, DeviceKind::Atol5);
    atol.atol = Some(AtolDeviceSettings {
        access_password: STRING_SECRETS[5].into(),
        operator_password: STRING_SECRETS[6].into(),
        ..Default::default()
    });
    let mut inpas = device(2, DeviceKind::InpasSmartSale);
    inpas.inpas = Some(InpasDeviceSettings {
        terminal_id: STRING_SECRETS[7].into(),
        ..Default::default()
    });
    let mut shtrih = device(3, DeviceKind::ShtrihM);
    shtrih.shtrih = Some(ShtrihDeviceSettings {
        operator_password: NUMERIC_SECRETS[0],
        admin_password: NUMERIC_SECRETS[1],
        ..Default::default()
    });
    let mut scale = device(4, DeviceKind::Scale);
    scale.scale = Some(ScaleDeviceSettings {
        password: NUMERIC_SECRETS[2],
        ..Default::default()
    });
    let mut cloud = device(5, DeviceKind::AtolOnline);
    cloud.transport = TransportConfig::Virtual;
    cloud.atol_online = Some(AtolOnlineSettings {
        login: STRING_SECRETS[11].into(),
        password: STRING_SECRETS[12].into(),
        group_code: STRING_SECRETS[13].into(),
        inn: "7712345678".into(),
        payment_address: STRING_SECRETS[14].into(),
        company_email: STRING_SECRETS[15].into(),
        api_url: format!(
            "https://user:{}@testonline.example/possystem/v5?token={}",
            STRING_SECRETS[16], STRING_SECRETS[17]
        ),
        test_mode: true,
        ..Default::default()
    });
    cfg.devices = vec![atol, inpas, shtrih, scale, cloud];
    cfg
}

fn write_pii_log(data_dir: &std::path::Path, extra_lines: usize) -> TestResult {
    let mut text = String::new();
    text.push_str(
        "2026-12-26 10:00:00.001 [ERROR  ] ERR    dev=#1 (Касса) cmd=RegisterCheck ms=12 \
         err=\"Ошибка ККТ: ИНН покупателя 500100732259, тел. +7 912 345-67-89\"\n",
    );
    text.push_str(
        "2026-12-26 10:00:01.002 [CHECK  ] OK     dev=#1 (Касса) cmd=RegisterCheck ms=40 \
         warn=\"Кассир Иванов Иван, e-mail ivan.petrov@example.ru\"\n",
    );
    text.push_str(
        "2026-12-26 10:00:02.003 [MARKING] OK     код 010460406000590021N4N57RTCBUZTQ\u{1d}2403054002 \
         путь C:\\Users\\Petrov\\AppData\\OpenKKM\n",
    );
    for i in 0..extra_lines {
        text.push_str(&format!(
            "2026-12-26 11:00:00.000 [SYSTEM ] INFO   строка {i}\n"
        ));
    }
    std::fs::write(data_dir.join("logs").join("openkkm-2026-12-26.log"), text)
        .map_err(|e| e.to_string())
}

fn unzip(bytes: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| e.to_string())?;
        let mut text = String::new();
        f.read_to_string(&mut text).map_err(|e| e.to_string())?;
        let name = f.name().map_err(|e| e.to_string())?.to_string();
        out.push((name, text));
    }
    Ok(out)
}

fn assert_no_leaks(files: &[(String, String)]) {
    for (name, text) in files {
        for s in STRING_SECRETS {
            assert!(!text.contains(s), "секрет {s} в {name}");
        }
        for n in NUMERIC_SECRETS {
            assert!(
                !text.contains(&n.to_string()),
                "числовой пароль {n} в {name}"
            );
        }
        for p in LOG_PII {
            assert!(!text.contains(p), "ПДн «{p}» в {name}");
        }
    }
}

#[test]
fn offline_archive_has_all_sections_and_no_secrets_or_pii() -> TestResult {
    let dir = temp_dir("offline")?;
    write_pii_log(&dir, 10)?;
    let cfg = secret_config(&dir);
    let archive = build_archive(&collect_offline(&cfg, Some(dir.clone())))?;
    assert!(archive.file_name.starts_with("openkkm-diag-") && archive.file_name.ends_with(".zip"));
    let files = unzip(&archive.bytes)?;
    let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    for expected in [
        "README.txt",
        "system.json",
        "config.json",
        "devices.json",
        "drivers.json",
        "conflicts.json",
        "alerts.json",
        "journal.json",
        "reconciliation.json",
        "data_dir.json",
        "logs/openkkm-2026-12-26.log",
    ] {
        assert!(names.contains(&expected), "нет {expected} в {names:?}");
    }
    assert_no_leaks(&files);

    let get = |n: &str| {
        files
            .iter()
            .find(|(name, _)| name == n)
            .map(|(_, t)| t.clone())
            .unwrap_or_default()
    };
    // Полезное для поддержки остаётся.
    let config = get("config.json");
    assert!(config.contains(REDACTED) && config.contains("192.168.1.50"));
    assert!(
        config.contains("http://127.0.0.1:5995/[скрыто]"),
        "{config}"
    );
    let log = get("logs/openkkm-2026-12-26.log");
    assert!(
        log.contains("2026-12-26 10:00:00.001") && log.contains("Ошибка ККТ"),
        "{log}"
    );
    for mark in ["[NUM]", "[NAME]", "[CODE]", "[PATH]"] {
        assert!(log.contains(mark), "нет {mark}: {log}");
    }
    assert!(get("data_dir.json").contains("logs/openkkm-2026-12-26.log"));
    assert!(get("system.json").contains(env!("CARGO_PKG_VERSION")));
    assert!(get("alerts.json").contains("Ошибка ККТ"));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn unknown_config_fields_are_hidden_by_default() -> TestResult {
    let cfg = secret_config(std::path::Path::new("/var/lib/openkkm"));
    let redacted = redact_config(&cfg);
    let text = redacted.to_string();
    for s in STRING_SECRETS {
        assert!(!text.contains(s), "секрет {s}");
    }
    assert_eq!(redacted["server"]["auth_password"], REDACTED);
    assert_eq!(redacted["server"]["port"], cfg.server.port);
    assert_eq!(redacted["devices"][2]["shtrih"]["admin_password"], REDACTED);
    assert_eq!(redacted["devices"][0]["kind"], "Atol5");
    // [fleet]: токен и идентификатор точки скрыты, от адреса — только схема, хост и порт.
    assert_eq!(redacted["fleet"]["token"], REDACTED);
    assert_eq!(redacted["fleet"]["point_id"], REDACTED);
    assert_eq!(redacted["fleet"]["enabled"], true);
    assert_eq!(redacted["fleet"]["interval_secs"], cfg.fleet.interval_secs);
    assert_eq!(redacted["fleet"]["send_serial_number"], false);
    assert_eq!(
        redacted["fleet"]["server_url"],
        format!("https://fleet.example.ru:8443/{REDACTED}")
    );
    // Облачная касса: учётные данные, ИНН, место расчётов и почта скрыты; режимы видны.
    let cloud = &redacted["devices"][4]["atol_online"];
    for key in [
        "login",
        "password",
        "group_code",
        "inn",
        "payment_address",
        "company_email",
    ] {
        assert_eq!(cloud[key], REDACTED, "{key}");
    }
    assert!(!text.contains("7712345678"), "ИНН организации в архиве");
    assert_eq!(cloud["test_mode"], true);
    assert_eq!(cloud["request_timeout_ms"], 30_000);
    assert_eq!(
        cloud["api_url"],
        format!("https://testonline.example/{REDACTED}")
    );
    assert_eq!(redacted["devices"][4]["kind"], "AtolOnline");
    Ok(())
}

/// Псевдослучайные строки (плохо сжимаются): журнал заметно больше предела архива.
fn write_big_log(data_dir: &std::path::Path, lines: usize) -> TestResult {
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let mut text = String::with_capacity(lines * 120);
    for i in 0..lines {
        text.push_str(&format!("2026-12-26 12:00:00.000 [SYSTEM ] INFO   {i} "));
        for _ in 0..12 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            text.push_str(&format!("{:x}g ", x & 0xffff_ffff));
        }
        text.push('\n');
    }
    std::fs::write(data_dir.join("logs").join("openkkm-2026-12-26.log"), text)
        .map_err(|e| e.to_string())
}

#[test]
fn archive_respects_size_limit_and_truncates_logs() -> TestResult {
    let dir = temp_dir("limit")?;
    write_big_log(&dir, 60_000)?;
    let cfg = secret_config(&dir);
    let snap = collect_offline(&cfg, Some(dir.clone()));
    let limit = 256 * 1024;
    let archive = build_archive_with_limit(&snap, limit, 50_000)?;
    assert!(
        archive.bytes.len() <= limit,
        "{} > {limit}",
        archive.bytes.len()
    );
    assert!(archive.logs_truncated && archive.log_lines < 50_000);
    let files = unzip(&archive.bytes)?;
    assert!(files.iter().any(|(n, _)| n == "config.json"));
    let readme = files
        .iter()
        .find(|(n, _)| n == "README.txt")
        .map(|(_, t)| t.clone())
        .unwrap_or_default();
    assert!(readme.contains("журналы обрезаны"), "{readme}");

    // По умолчанию — не больше 10 МБ и не больше LOG_TAIL_LINES строк.
    let full = build_archive(&snap)?;
    assert!(full.bytes.len() <= openkkm_server::diag_archive::MAX_ARCHIVE_BYTES);
    assert!(full.log_lines <= openkkm_server::diag_archive::LOG_TAIL_LINES);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

const BASIC: &str = "Basic ";

fn app(dir: &std::path::Path) -> Result<(axum::Router, Arc<DeviceManager>, String), String> {
    let mut cfg = AppConfig::default();
    cfg.telemetry.enabled = false;
    cfg.server.allow_emulator = true;
    cfg.server.data_dir = dir.display().to_string();
    cfg.server.allowed_origins = vec!["https://crm.example.ru".into()];
    cfg.server.auth_user = STRING_SECRETS[0].into();
    cfg.server.auth_password = STRING_SECRETS[1].into();
    cfg.permit_regim.api_key = Some(STRING_SECRETS[2].into());
    cfg.permit_regim.lm_chz_password = STRING_SECRETS[4].into();
    let auth = {
        use base64::Engine;
        format!(
            "{BASIC}{}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", STRING_SECRETS[0], STRING_SECRETS[1]))
        )
    };
    let (user, pass) = (
        cfg.server.auth_user.clone(),
        cfg.server.auth_password.clone(),
    );
    let mgr = DeviceManager::new(cfg, None).map_err(|e| e.to_string())?;
    let app = build_router(AppState {
        manager: mgr.clone(),
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: user,
        auth_password: pass,
        shutdown_tx: None,
    });
    Ok((app, mgr, auth))
}

fn get(headers: &[(&str, &str)]) -> Result<Request<Body>, String> {
    let mut b = Request::builder().method("GET").uri("/api/diag/archive");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::empty()).map_err(|e| e.to_string())
}

async fn send(app: &axum::Router, req: Request<Body>) -> Result<axum::response::Response, String> {
    match app.clone().oneshot(req).await {
        Ok(r) => Ok(r),
    }
}

#[tokio::test]
async fn endpoint_returns_zip_only_to_trusted_requests() -> TestResult {
    let dir = temp_dir("http")?;
    write_pii_log(&dir, 5)?;
    let (app, mgr, auth) = app(&dir)?;
    let auth = auth.as_str();
    let csrf = csrf_token();

    // Чек в журнале команд: в сводку не попадают IdCommand, товар и суммы.
    let check = Request::builder()
        .method("POST")
        .uri("/Execute")
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .body(Body::from(
            r#"{"Command":"RegisterCheck","NumDevice":1,"IdCommand":"ORDER-SECRET-4711",
               "CashierName":"Иванов Иван","ElectronicPayment":1234.56,
               "CheckStrings":[{"Register":{"Name":"Молоко отборное","Quantity":1,"Price":1234.56,
               "Amount":1234.56,"Tax":-1}}]}"#,
        ))
        .map_err(|e| e.to_string())?;
    let _ = send(&app, check).await?;

    // Программа без Origin с паролем — архив.
    let ok = send(&app, get(&[("Authorization", auth)])?).await?;
    assert_eq!(ok.status(), StatusCode::OK);
    let disposition = ok
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        disposition.starts_with("attachment; filename=\"openkkm-diag-")
            && disposition.ends_with(".zip\""),
        "{disposition}"
    );
    assert_eq!(
        ok.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/zip")
    );
    let body = axum::body::to_bytes(ok.into_body(), 64 * 1024 * 1024)
        .await
        .map_err(|e| e.to_string())?;
    let files = unzip(&body)?;
    assert!(files.iter().any(|(n, _)| n == "devices.json"));
    assert_no_leaks(&files);
    let journal = files
        .iter()
        .find(|(n, _)| n == "journal.json")
        .map(|(_, t)| t.clone())
        .ok_or("нет journal.json")?;
    let summary: serde_json::Value = serde_json::from_str(&journal).map_err(|e| e.to_string())?;
    assert!(summary["total_records"].as_u64() >= Some(1), "{journal}");
    assert_eq!(summary["by_command"]["RegisterCheck"], 1, "{journal}");
    for leak in [
        "ORDER-SECRET-4711",
        "1234.56",
        "1234,56",
        "Молоко",
        "Иванов",
    ] {
        assert!(
            !journal.contains(leak),
            "{leak} в сводке журнала: {journal}"
        );
    }

    // Страница Web UI (тот же источник, CSRF) — архив.
    let ui = send(
        &app,
        get(&[
            ("Authorization", auth),
            ("Origin", "http://127.0.0.1:5893"),
            ("Host", "127.0.0.1:5893"),
            ("Sec-Fetch-Site", "same-origin"),
            (CSRF_HEADER, csrf),
        ])?,
    )
    .await?;
    assert_eq!(ui.status(), StatusCode::OK);

    for (headers, expected, what) in [
        (vec![], StatusCode::UNAUTHORIZED, "без пароля"),
        (
            vec![
                ("Authorization", auth),
                ("Origin", "https://evil.example"),
                (CSRF_HEADER, csrf),
            ],
            StatusCode::UNAUTHORIZED,
            "чужой Origin",
        ),
        (
            vec![("Authorization", auth), ("Origin", "http://localhost:5893")],
            StatusCode::FORBIDDEN,
            "без CSRF",
        ),
        (
            vec![
                ("Authorization", auth),
                ("Origin", "http://localhost:5893"),
                (CSRF_HEADER, "bad"),
            ],
            StatusCode::FORBIDDEN,
            "неверный CSRF",
        ),
        (
            vec![
                ("Authorization", auth),
                ("Origin", "https://crm.example.ru"),
                (CSRF_HEADER, csrf),
            ],
            StatusCode::UNAUTHORIZED,
            "внешний источник разрешён только для кассовых запросов",
        ),
        (
            vec![
                ("Authorization", auth),
                ("Sec-Fetch-Site", "cross-site"),
                (CSRF_HEADER, csrf),
            ],
            StatusCode::FORBIDDEN,
            "навигация со сторонней страницы",
        ),
        (
            vec![("Authorization", auth), ("Sec-Fetch-Site", "same-origin")],
            StatusCode::FORBIDDEN,
            "браузер без CSRF",
        ),
    ] {
        let resp = send(&app, get(&headers)?).await?;
        assert_eq!(resp.status(), expected, "{what}");
        assert!(
            resp.headers().get(header::CONTENT_DISPOSITION).is_none(),
            "архив выдан: {what}"
        );
    }
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Имя устройства с ФИО и телефоном не попадает ни в одну секцию архива (devices,
/// conflicts, alerts, drivers, journal, reconciliation, config).
#[test]
fn device_name_is_hidden_in_every_section() -> TestResult {
    const NAME: &str = "Иванов Иван +79991234567";
    let dir = temp_dir("names")?;
    let mut cfg = secret_config(&dir);
    cfg.devices[0].name = NAME.into();
    cfg.telemetry.endpoint = "https://collector.example/hooks/SECRET_TOKEN".into();
    let mut snap = collect_offline(&cfg, Some(dir.clone()));
    let device = serde_json::json!({ "num_device": 1, "name": NAME, "last_error": format!("{NAME}: нет связи") });
    snap.devices = serde_json::json!([device]);
    snap.conflicts = serde_json::json!({
        "overall": "warn",
        "checks": [{
            "id": "offline-devices",
            "title": "Оффлайн-устройств: 1",
            "severity": "warn",
            "details": format!("№1 {NAME} (нет связи с {NAME})"),
            "recommendation": "Переподключите устройство",
        }],
    });
    snap.alerts = serde_json::json!({ "device_alerts": [{
        "num_device": 1,
        "device_name": NAME,
        "severity": "error",
        "kind": "ofd",
        "message": format!("Неотправленных документов в ОФД: 3. Ошибка ОФД у {NAME}"),
    }]});
    snap.drivers = serde_json::json!({ "drivers": [{ "summary": format!("Драйвер для {NAME}") }] });
    snap.journal = serde_json::json!({ "corruption": format!("строка от {NAME}") });
    snap.reconciliation =
        serde_json::json!({ "atol_fiscal_blocks": [{ "operation": format!("Чек {NAME}") }] });
    let files = unzip(&build_archive(&snap)?.bytes)?;
    assert_no_leaks(&files);
    for (name, text) in &files {
        for leak in ["Иванов", "79991234567", "SECRET_TOKEN"] {
            assert!(!text.contains(leak), "«{leak}» в {name}: {text}");
        }
    }
    let conflicts = files
        .iter()
        .find(|(n, _)| n == "conflicts.json")
        .map(|(_, t)| t.clone())
        .unwrap_or_default();
    assert!(
        conflicts.contains("offline-devices") && conflicts.contains("Переподключите"),
        "{conflicts}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
