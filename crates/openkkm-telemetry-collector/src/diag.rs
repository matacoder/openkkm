//! Приём диагностического снимка (`diag`) события `diag_snapshot`: только ключи белого
//! списка; каждое строковое поле проверяется своим строгим правилом (перечень значений,
//! версия из цифр, `COMn`, имя файла компонента производителя); ограниченный размер.
//! Неизвестные ключи и значения неподходящего вида отбрасываются — на случай ошибки клиента или подделки запроса.

use serde_json::{Map, Value};

/// Предел размера очищенного снимка в JSON, байт.
pub const MAX_DIAG_BYTES: usize = 4096;
/// Предел числа элементов списка.
const MAX_LIST: usize = 16;

#[derive(Clone, Copy)]
enum Spec {
    /// Версия PowerShell, CLR или файла: массив из 1–4 целых до 65535.
    VersionArray,
    /// Версия ОС: массив из 1–4 целых до `u32::MAX`.
    OsVersionArray,
    /// Версия OpenKKM (`0.8.2`, `0.9.0-rc.1`).
    AppVersion,
    /// Имя порта `COMn`, `tty`, `other`.
    ComPort,
    /// Целое число.
    Int,
    Bool,
    Obj(&'static [(&'static str, Spec)]),
    /// Одно из перечисленных значений.
    OneOf(&'static [&'static str]),
    /// Список значений из перечня.
    OneOfList(&'static [&'static str]),
    /// Имя файла известного компонента производителя (DualConnector, АТОЛ, OpenKKM).
    VendorExe,
    /// Список объектов.
    ObjList(&'static [(&'static str, Spec)]),
}

const BITNESS: &[&str] = &["x86", "x64", "unknown"];
const STAGES: &[&str] = &[
    "trust",
    "load",
    "init",
    "fields",
    "exchange",
    "bridge",
    "input",
    "worker_spawn",
    "worker_io",
    "worker_exit",
    "worker_json",
    "worker_timeout",
    "worker_output_too_large",
    "other",
];
const CONFLICTS: &[&str] = &[
    "atol_web_server",
    "dualconnector_service",
    "watchdog",
    "duplicate_openkkm",
    "foreign_http_server",
];
const CHECK_IDS: &[&str] = &[
    "svc-atol-web",
    "svc-watchdog",
    "svc-dc",
    "dc-used",
    "dc-http-switch",
    "dc-dll-switch",
    "busy-com",
    "port-owner",
    "proc",
    "slot-numbering",
    "offline-devices",
    "all-clear",
    "disabled-programs",
    "other",
];
const DEVICE_KINDS: &[&str] = &[
    "Atol5",
    "DreamkasPirit",
    "ShtrihM",
    "InpasSmartSale",
    "SberbankPilot",
    "Scale",
    "BarcodeScanner",
    "KktEmulator",
    "GateEmulator",
    "AtolOnline",
    "Acquiring",
    "Other",
];

const BRIDGE: &[(&str, Spec)] = &[
    ("powershell", Spec::OneOf(BITNESS)),
    ("process", Spec::OneOf(BITNESS)),
    ("ps_version", Spec::VersionArray),
    ("clr_version", Spec::VersionArray),
    ("stage", Spec::OneOf(STAGES)),
    ("code", Spec::Int),
    ("bad_image_format", Spec::Bool),
    ("bitness_retry", Spec::Bool),
];

const DC_DLL: &[(&str, Spec)] = &[
    ("found", Spec::Bool),
    (
        "location",
        Spec::OneOf(&[
            "ProgramFiles",
            "ProgramFilesX86",
            "Windows",
            "AppDir",
            "Other",
        ]),
    ),
    ("file_version", Spec::VersionArray),
    (
        "pe",
        Spec::OneOf(&[
            "x86",
            "x64",
            "arm64",
            "any_cpu",
            "any_cpu32_preferred",
            "unknown",
        ]),
    ),
    ("dotnet", Spec::Bool),
    ("bridge", Spec::Obj(BRIDGE)),
];

const DC_SERVICE: &[(&str, Spec)] = &[
    (
        "state",
        Spec::OneOf(&["not_installed", "stopped", "running"]),
    ),
    ("process_running", Spec::Bool),
    ("http_port", Spec::Int),
    ("http_answers", Spec::Bool),
];

const COM_PORT: &[(&str, Spec)] = &[
    ("port", Spec::ComPort),
    ("lock", Spec::OneOf(&["free", "locked", "not_checked"])),
    (
        "locker",
        Spec::OneOf(&[
            "none",
            "openkkm_self",
            "dualconnector",
            "atol_web_server",
            "watchdog",
            "duplicate_openkkm",
            "foreign_http_server",
            "unknown",
        ]),
    ),
    ("locker_process", Spec::VendorExe),
];

const CHECK: &[(&str, Spec)] = &[
    ("id", Spec::OneOf(CHECK_IDS)),
    ("severity", Spec::OneOf(&["warn", "error"])),
];

const ROOT: &[(&str, Spec)] = &[
    ("schema", Spec::Int),
    (
        "trigger",
        Spec::OneOf(&["init_error", "repeated_failures", "indeterminate"]),
    ),
    ("device_kind", Spec::OneOf(DEVICE_KINDS)),
    (
        "transport",
        Spec::OneOf(&["usb", "serial", "tcp", "dc_http", "dc_dll", "virtual"]),
    ),
    (
        "failure",
        Spec::OneOf(&[
            "init",
            "protocol",
            "transport",
            "timeout",
            "indeterminate",
            "other",
        ]),
    ),
    ("consecutive_failures", Spec::Int),
    ("driver_stage", Spec::OneOf(STAGES)),
    ("exchange_code", Spec::Int),
    ("dc_dll", Spec::Obj(DC_DLL)),
    ("dc_service", Spec::Obj(DC_SERVICE)),
    ("com_port", Spec::Obj(COM_PORT)),
    ("conflicts", Spec::OneOfList(CONFLICTS)),
    ("failing_checks", Spec::ObjList(CHECK)),
    ("app_version", Spec::AppVersion),
    (
        "os",
        Spec::OneOf(&[
            "windows", "linux", "macos", "freebsd", "netbsd", "openbsd", "android", "ios",
        ]),
    ),
    ("os_version", Spec::OsVersionArray),
    (
        "arch",
        Spec::OneOf(&[
            "x86_64",
            "x86",
            "aarch64",
            "arm",
            "riscv64",
            "loongarch64",
            "powerpc64",
            "s390x",
        ]),
    ),
];

/// Предел части версии PowerShell, CLR и файла PE.
const MAX_VERSION_PART: u64 = 65_535;
/// Предел части версии ОС (номер сборки).
const MAX_OS_VERSION_PART: u64 = u32::MAX as u64;

/// Версия — массив из 1–4 неотрицательных целых, каждое не больше `max`. Строки,
/// вложенные значения, отрицательные и дробные числа не принимаются.
fn version_array(v: &Value, max: u64) -> Option<Value> {
    let items = v.as_array()?;
    if !(1..=4).contains(&items.len()) {
        return None;
    }
    let nums: Vec<u64> = items
        .iter()
        .map(|i| i.as_u64().filter(|n| *n <= max))
        .collect::<Option<_>>()?;
    Some(Value::from(nums))
}

/// Массив чисел версии через точку (для сводки).
fn dotted(v: Option<&Value>) -> Option<String> {
    let parts: Vec<String> = v?
        .as_array()?
        .iter()
        .map(|n| n.as_u64().map(|n| n.to_string()))
        .collect::<Option<_>>()?;
    (!parts.is_empty()).then(|| parts.join("."))
}

/// Версия OpenKKM: `a.b.c` (до 4 цифр в части) и необязательный суффикс `-rc.1`.
fn app_version(v: &Value) -> Option<Value> {
    let s = v.as_str()?;
    let (core, suffix) = s.split_once('-').unwrap_or((s, ""));
    let parts: Vec<&str> = core.split('.').collect();
    let ok = parts.len() == 3
        && parts
            .iter()
            .all(|p| (1..=4).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        && (suffix.is_empty()
            || (suffix.len() <= 16
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'.' || b.is_ascii_digit())
                && suffix.bytes().filter(u8::is_ascii_digit).count() <= 3));
    ok.then(|| Value::String(s.to_string()))
}

/// Имя порта: `COMn` (до 3 цифр), `tty` или `other`.
fn com_port(v: &Value) -> Option<Value> {
    let s = v.as_str()?;
    let ok = matches!(s, "tty" | "other")
        || s.strip_prefix("COM")
            .is_some_and(|n| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()));
    ok.then(|| Value::String(s.to_string()))
}

/// Имя файла известного компонента производителя: `DCService.exe`, `fptr10_web.exe` …
/// Латиница, цифры (всего не больше 3), пробел, `._-`; до 40 символов.
fn vendor_exe(v: &Value) -> Option<Value> {
    const PREFIXES: &[&str] = &[
        "dualconnector",
        "dc",
        "openkkm",
        "atol",
        "fptr",
        "webrequestskkt",
    ];
    let s = v.as_str()?;
    let low = s.to_ascii_lowercase();
    let ok = (5..=40).contains(&s.len())
        && low.ends_with(".exe")
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
        && s.bytes().filter(u8::is_ascii_digit).count() <= 3
        && PREFIXES.iter().any(|p| low.starts_with(p));
    ok.then(|| Value::String(s.to_string()))
}

fn one_of(v: &Value, allowed: &[&str]) -> Option<Value> {
    let s = v.as_str()?;
    allowed.contains(&s).then(|| Value::String(s.to_string()))
}

fn clean(v: &Value, spec: Spec) -> Option<Value> {
    match spec {
        Spec::VersionArray => version_array(v, MAX_VERSION_PART),
        Spec::OsVersionArray => version_array(v, MAX_OS_VERSION_PART),
        Spec::AppVersion => app_version(v),
        Spec::ComPort => com_port(v),
        Spec::Int => v
            .as_i64()
            .filter(|n| (-99_999..=99_999).contains(n))
            .map(Value::from),
        Spec::Bool => v.as_bool().map(Value::Bool),
        Spec::Obj(fields) => clean_obj(v, fields),
        Spec::OneOf(allowed) => one_of(v, allowed),
        Spec::VendorExe => vendor_exe(v),
        Spec::OneOfList(allowed) => {
            let items: Vec<Value> = v
                .as_array()?
                .iter()
                .filter_map(|i| one_of(i, allowed))
                .take(MAX_LIST)
                .collect();
            Some(Value::Array(items))
        }
        Spec::ObjList(fields) => {
            let items: Vec<Value> = v
                .as_array()?
                .iter()
                .filter_map(|i| clean_obj(i, fields))
                .take(MAX_LIST)
                .collect();
            Some(Value::Array(items))
        }
    }
}

fn clean_obj(v: &Value, fields: &[(&str, Spec)]) -> Option<Value> {
    let src = v.as_object()?;
    let mut out = Map::new();
    for (key, spec) in fields {
        if let Some(value) = src.get(*key).and_then(|x| clean(x, *spec)) {
            out.insert((*key).to_string(), value);
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// Очищенный снимок или `None`, если он пуст или больше [`MAX_DIAG_BYTES`].
pub fn sanitize_diag(raw: &Value) -> Option<Value> {
    let cleaned = clean_obj(raw, ROOT)?;
    let len = serde_json::to_vec(&cleaned).map_or(usize::MAX, |v| v.len());
    (len <= MAX_DIAG_BYTES).then_some(cleaned)
}

fn s<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter().try_fold(v, |acc, k| acc.get(k))?.as_str()
}

/// Однострочная сводка снимка для алерта (из уже очищенного снимка).
pub fn summary(diag: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    match s(diag, &["transport"]) {
        Some("dc_dll") => {
            let ver = dotted(diag.pointer("/dc_dll/file_version")).unwrap_or_else(|| "?".into());
            let mut p = format!("DC-DLL v{ver}");
            if let Some(pe) = s(diag, &["dc_dll", "pe"]) {
                p.push_str(&format!(", {pe}"));
            }
            if let Some(ps) = s(diag, &["dc_dll", "bridge", "powershell"]) {
                p.push_str(&format!(", PowerShell {ps}"));
            }
            parts.push(p);
        }
        Some(t) => parts.push(t.to_string()),
        None => {}
    }
    if let Some(stage) = s(diag, &["driver_stage"]) {
        let code = diag
            .get("exchange_code")
            .and_then(Value::as_i64)
            .map(|c| format!(" код {c}"))
            .unwrap_or_default();
        parts.push(format!("этап {stage}{code}"));
    }
    if let Some(state) = s(diag, &["dc_service", "state"]) {
        let text = match state {
            "running" => "запущена",
            "stopped" => "остановлена",
            "not_installed" => "не установлена",
            _ => "?",
        };
        let http = match diag
            .pointer("/dc_service/http_answers")
            .and_then(Value::as_bool)
        {
            Some(true) => ", HTTP отвечает",
            Some(false) => ", HTTP не отвечает",
            None => "",
        };
        parts.push(format!("служба: {text}{http}"));
    }
    if let Some(port) = s(diag, &["com_port", "port"]) {
        let state = match s(diag, &["com_port", "lock"]) {
            Some("locked") => {
                let who = match s(diag, &["com_port", "locker"]) {
                    Some("openkkm_self") => "OpenKKM".to_string(),
                    Some("dualconnector") => "DualConnector".to_string(),
                    Some("atol_web_server") => "АТОЛ Web-сервер".to_string(),
                    Some("watchdog") => "WatchDog".to_string(),
                    Some("duplicate_openkkm") => "вторая копия OpenKKM".to_string(),
                    Some("foreign_http_server") => "сторонний HTTP-сервер".to_string(),
                    _ => "другой процесс".to_string(),
                };
                format!("занят: {who}")
            }
            Some("free") => "свободен".to_string(),
            _ => "не проверялся".to_string(),
        };
        parts.push(format!("{port} {state}"));
    }
    if let Some(list) = diag.get("conflicts").and_then(Value::as_array) {
        let names: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            parts.push(format!("конфликты: {}", names.join("/")));
        }
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "schema": 1,
            "trigger": "repeated_failures",
            "device_kind": "InpasSmartSale",
            "transport": "dc_dll",
            "failure": "protocol",
            "consecutive_failures": 3,
            "driver_stage": "exchange",
            "exchange_code": 13,
            "dc_dll": {
                "found": true, "location": "ProgramFilesX86", "file_version": [1, 4, 2, 10],
                "pe": "x86", "dotnet": true,
                "bridge": {"powershell": "x86", "process": "x86", "ps_version": [5, 1, 26100, 1],
                           "clr_version": [4, 0, 30319, 42000], "stage": "exchange", "code": 13,
                           "bad_image_format": false, "bitness_retry": false}
            },
            "dc_service": {"state": "running", "process_running": true, "http_port": 9015, "http_answers": false},
            "com_port": {"port": "COM6", "lock": "locked", "locker": "unknown"},
            "conflicts": ["dualconnector_service"],
            "failing_checks": [{"id": "busy-com", "severity": "error"}],
            "app_version": "0.8.1", "os": "windows", "os_version": [10, 26100], "arch": "x86_64"
        })
    }

    #[test]
    fn keeps_whitelisted_fields() {
        let raw = sample();
        assert_eq!(sanitize_diag(&raw), Some(raw));
    }

    #[test]
    fn strips_unknown_keys_and_bad_values() {
        let mut raw = sample();
        raw["user_path"] = json!("C:\\Users\\Иван\\x");
        raw["dc_dll"]["path"] = json!("C:\\Program Files (x86)\\INPAS");
        raw["dc_dll"]["file_version"] = json!("1.0 <script>alert(1)</script>");
        raw["com_port"]["locker_process"] = json!("Иванов Касса.exe");
        raw["driver_stage"] = json!("x".repeat(200));
        raw["exchange_code"] = json!(4_276_380_012_345_678_i64);
        raw["consecutive_failures"] = json!("много");
        raw["conflicts"] = json!(["watchdog", "AcmeKassa", "ИНН", "4276380012345678", {"a": 1}]);
        raw["trigger"] = json!("AcmeKassa");
        raw["failing_checks"] = json!([{"id": "proc", "severity": "error", "pid": 4242}]);
        raw["device_kind"] = json!("SN0821234567");
        let clean = sanitize_diag(&raw).unwrap_or_default();
        let text = clean.to_string();
        for leak in [
            "user_path",
            "Иван",
            "Program Files",
            "<script",
            "Касса",
            "4276380012345678",
            "ИНН",
            "4242",
            "0821234567",
            "много",
            "Acme",
        ] {
            assert!(!text.contains(leak), "утечка {leak}: {text}");
        }
        assert!(clean.get("driver_stage").is_none());
        assert!(clean.get("exchange_code").is_none());
        assert_eq!(clean["conflicts"], json!(["watchdog"]));
        assert!(clean.get("trigger").is_none());
        assert_eq!(
            clean["failing_checks"],
            json!([{"id": "proc", "severity": "error"}])
        );
        assert_eq!(clean["dc_dll"]["pe"], json!("x86"));
    }

    #[test]
    fn locker_process_only_for_vendor_components() {
        for (name, kept) in [
            ("DCService.exe", true),
            ("DualConnector.exe", true),
            ("fptr10_web.exe", true),
            ("AcmeKassaServer.exe", false),
            ("DCService", false),
        ] {
            let mut raw = sample();
            raw["com_port"]["locker_process"] = json!(name);
            let clean = sanitize_diag(&raw).unwrap_or_default();
            assert_eq!(
                clean["com_port"].get("locker_process").is_some(),
                kept,
                "{name}"
            );
        }
    }

    #[test]
    fn rejects_non_objects_empty_and_oversized() {
        assert_eq!(sanitize_diag(&json!("строка")), None);
        assert_eq!(sanitize_diag(&json!([1, 2])), None);
        assert_eq!(sanitize_diag(&json!({"unknown": 1})), None);
        // Длинные списки обрезаются, итог укладывается в предел.
        let mut raw = sample();
        raw["failing_checks"] = Value::Array(
            (0..1000)
                .map(|_| json!({"id": "port-owner", "severity": "error"}))
                .collect(),
        );
        let clean = sanitize_diag(&raw).unwrap_or_default();
        assert_eq!(
            clean["failing_checks"].as_array().map(Vec::len),
            Some(MAX_LIST)
        );
        assert!(clean.to_string().len() <= MAX_DIAG_BYTES);
    }

    #[test]
    fn one_line_summary() {
        let line = summary(&sample());
        assert_eq!(
            line,
            "DC-DLL v1.4.2.10, x86, PowerShell x86, этап exchange код 13, служба: запущена, \
             HTTP не отвечает, COM6 занят: другой процесс, конфликты: dualconnector_service"
        );
        assert!(!line.contains('\n'));
        assert_eq!(summary(&json!({})), "");
    }

    /// Ревью: `com_port.port` и другие строковые поля принимали IP-адреса и номера карт.
    #[test]
    fn every_string_field_rejects_ips_cards_emails_and_paths() {
        let hostile = [
            "192.168.1.25",
            "4276 1234 5678 9012",
            "4276123456789012",
            "ivan@example.ru",
            "C:\\Users\\Иван\\x.dll",
            "/home/ivan",
            "https://gateway.example/dc?token=SecretKey",
            "COM6 ",
            "COM1234",
            "DC 4276 1234.exe",
            "dc@x.exe",
        ];
        let fields: &[&[&str]] = &[
            &["trigger"],
            &["device_kind"],
            &["transport"],
            &["failure"],
            &["driver_stage"],
            &["app_version"],
            &["os"],
            &["os_version"],
            &["arch"],
            &["dc_dll", "location"],
            &["dc_dll", "file_version"],
            &["dc_dll", "pe"],
            &["dc_dll", "bridge", "powershell"],
            &["dc_dll", "bridge", "process"],
            &["dc_dll", "bridge", "ps_version"],
            &["dc_dll", "bridge", "clr_version"],
            &["dc_dll", "bridge", "stage"],
            &["dc_service", "state"],
            &["com_port", "port"],
            &["com_port", "lock"],
            &["com_port", "locker"],
            &["com_port", "locker_process"],
        ];
        for path in fields {
            for value in hostile {
                let mut raw = sample();
                let mut slot = &mut raw;
                for key in &path[..path.len() - 1] {
                    slot = &mut slot[*key];
                }
                if let Some(last) = path.last() {
                    slot[*last] = json!(value);
                }
                let clean = sanitize_diag(&raw).unwrap_or_default();
                let mut got = &clean;
                for key in *path {
                    got = &got[*key];
                }
                assert!(got.is_null(), "{path:?} принял {value}: {got}");
            }
        }
        for value in hostile {
            let mut raw = sample();
            raw["conflicts"] = json!([value]);
            raw["failing_checks"] = json!([{"id": value, "severity": value}]);
            let clean = sanitize_diag(&raw).unwrap_or_default();
            assert_eq!(clean["conflicts"], json!([]));
            assert_eq!(clean["failing_checks"], json!([]));
        }
        // Допустимые значения проходят.
        for (port, ok) in [
            ("COM6", true),
            ("COM123", true),
            ("tty", true),
            ("com6", false),
        ] {
            assert_eq!(com_port(&json!(port)).is_some(), ok, "{port}");
        }
        // Версии — только массивы из 1–4 неотрицательных целых в пределах.
        for (v, ok) in [
            (json!([5, 1, 26100, 1]), true),
            (json!([4, 0, 30319, 42000]), true),
            (json!([1, 4, 2, 10]), true),
            (json!([2]), true),
            (json!([65535, 0]), true),
            (json!([65536, 0]), false),
            (json!("5.1.26100.1"), false),
            (json!([]), false),
            (json!([1, 2, 3, 4, 5]), false),
            (json!([1, -1]), false),
            (json!([1.5]), false),
            (json!([1, "2"]), false),
            (json!([[1], 2]), false),
            (json!({"major": 1}), false),
            (json!([1e30]), false),
            (json!([u64::MAX]), false),
        ] {
            assert_eq!(version_array(&v, MAX_VERSION_PART).is_some(), ok, "{v}");
        }
        assert!(version_array(&json!([10, 4_000_000_000_u64]), MAX_OS_VERSION_PART).is_some());
        assert!(version_array(&json!([10, 5_000_000_000_u64]), MAX_OS_VERSION_PART).is_none());
        assert_eq!(dotted(Some(&json!([1, 4, 2, 10]))), Some("1.4.2.10".into()));
        assert_eq!(dotted(Some(&json!("1.4"))), None);
        for (v, ok) in [
            ("0.8.2", true),
            ("0.9.0-rc.1", true),
            ("0.8.2-4276123", false),
        ] {
            assert_eq!(app_version(&json!(v)).is_some(), ok, "{v}");
        }
    }
}
