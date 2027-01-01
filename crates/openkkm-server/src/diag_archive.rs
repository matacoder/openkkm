//! Диагностический архив для поддержки (UX-01).
//!
//! ZIP формируется в памяти и содержит только обезличенные сведения:
//! * `system.json` — версия, сборка, ОС, аптайм;
//! * `config.json` — конфигурация, в которой значения оставлены только у полей из белого
//!   списка, а все остальные (пароли, токены, ключи, логины, ID терминала и любые новые поля)
//!   заменены на `[скрыто]`;
//! * `devices.json`, `drivers.json`, `conflicts.json` — состояние устройств и драйверов без
//!   ИНН, наименования организации, адреса расчётов, регистрационного номера и номера ФН;
//! * `alerts.json` — предупреждения ОФД/ФН и последние ошибки из журнала;
//! * `journal.json` — сводка журнала команд (количества, незавершённые записи — без
//!   содержимого чеков, сумм и IdCommand);
//! * `reconciliation.json` — блокировки фискальных операций до сверки;
//! * `data_dir.json` — список файлов каталога данных с размерами;
//! * `logs/*.log` — последние строки журналов, прошедшие обезличивание телеметрии.
//!
//! Сбор не обращается к акторам устройств: используются снимки состояния, журнал команд
//! читается без блокировки записи, файловые операции выполняются в блокирующем потоке.

use crate::manager::DeviceManager;
use crate::telemetry::{sanitize_error_message, sanitize_free_text};
use axum::http::{header, HeaderMap};
use chrono::{DateTime, Local, Utc};
use openkkm_core::config::AppConfig;
use openkkm_core::driver::DeviceStatusSnapshot;
use openkkm_core::idempotency::CommandStore;
use serde_json::{json, Map, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Предельный размер архива.
pub const MAX_ARCHIVE_BYTES: usize = 10 * 1024 * 1024;
/// Сколько последних строк журналов попадает в архив (суммарно по файлам).
pub const LOG_TAIL_LINES: usize = 5000;
/// Сколько последних файлов журнала просматривается.
const LOG_FILES_MAX: usize = 3;
/// Сколько байт читается с конца каждого файла журнала.
const LOG_READ_BYTES_PER_FILE: u64 = 4 * 1024 * 1024;
/// Предельная длина обезличенной строки журнала.
const LOG_LINE_MAX_CHARS: usize = 1000;
/// Сколько последних записей журнала команд просматривается для сводки (индекс журнала
/// читается под блокировкой чтения — объём ограничен, чтобы не задерживать запись команд).
const JOURNAL_SCAN_LIMIT: usize = 5_000;
/// Сколько файлов каталога данных перечисляется.
const DATA_DIR_MAX_ENTRIES: usize = 2000;
/// Сколько последних ошибок из журнала попадает в `alerts.json`.
const RECENT_ERRORS: usize = 50;
/// Предельное время сбора одного раздела (проверки драйверов и конфликтов).
const SECTION_TIMEOUT: Duration = Duration::from_secs(20);

/// Значение скрытого поля конфигурации.
pub const REDACTED: &str = "[скрыто]";

/// Собранные сведения до упаковки в архив.
#[derive(Debug, Clone)]
pub struct DiagSnapshot {
    pub generated_at: DateTime<Local>,
    pub system: Value,
    pub config: Value,
    pub devices: Value,
    pub drivers: Value,
    pub conflicts: Value,
    pub alerts: Value,
    pub journal: Value,
    pub reconciliation: Value,
    /// Каталог данных (журналы `logs/`, WAL); `None` — данные только в памяти.
    pub data_dir: Option<PathBuf>,
}

/// Имя файла архива: `openkkm-diag-<дата>-<время>.zip`.
pub fn archive_file_name(now: &DateTime<Local>) -> String {
    format!("openkkm-diag-{}.zip", now.format("%Y-%m-%d-%H%M%S"))
}

// ---------------------------------------------------------------------------
// Защита HTTP-эндпоинта
// ---------------------------------------------------------------------------

/// Дополнительная проверка запроса архива сверх общей защиты API (Host, Origin, Basic Auth).
///
/// Архив раскрывает сведения о рабочем месте, поэтому из браузера (есть `Origin` или
/// `Sec-Fetch-Site`) он выдаётся только странице самого сервера или этого компьютера и только
/// с CSRF-токеном Web UI — как изменяющие запросы. Программы без этих заголовков (curl,
/// команда `diag` — она пароль не отправляет) проходят по общим правилам: Basic Auth, если
/// задан пароль.
pub fn check_browser_request(headers: &HeaderMap) -> Result<(), &'static str> {
    let fetch_site = headers.get("sec-fetch-site");
    let has_origin = headers.contains_key(header::ORIGIN);
    if !has_origin && fetch_site.is_none() {
        return Ok(());
    }
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    for value in headers.get_all(header::ORIGIN) {
        let ok = value
            .to_str()
            .is_ok_and(|o| crate::http::admin_origin_allowed(o, host));
        if !ok {
            return Err("Диагностический архив выдаётся только странице OpenKKM этого компьютера");
        }
    }
    if let Some(site) = fetch_site {
        let same = site
            .to_str()
            .is_ok_and(|s| s.trim().eq_ignore_ascii_case("same-origin"));
        if !same {
            return Err("Диагностический архив нельзя запросить со сторонней страницы");
        }
    }
    let csrf_ok = headers
        .get(crate::http::CSRF_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| {
            crate::http::constant_time_eq(t.trim().as_bytes(), crate::http::csrf_token().as_bytes())
        });
    if !csrf_ok {
        return Err("Неверный CSRF-токен. Обновите страницу настроек OpenKKM");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Конфигурация: белый список полей
// ---------------------------------------------------------------------------

/// Поля, значения которых переносятся как есть (флаги, числа, режимы, адреса подключения).
const SAFE_VERBATIM_KEYS: &[&str] = &[
    // [server]
    "bind_addr",
    "port",
    "https_port",
    "default_timeout_secs",
    "allow_emulator",
    "max_command_history",
    "auto_start",
    "onboarding_completed",
    "open_ui_on_start",
    "auto_id_dedup_window_secs",
    "lifecycle_lock_timeout_ms",
    "min_dedup_retention",
    "dedup_completed_without_id",
    // [discovery]
    "enabled",
    "scan_interval_secs",
    "scan_lan",
    "replace_emulators_with_real",
    "inpas_tcp_ports",
    "atol_tcp_ports",
    "serial_baud_rates",
    "probe_unknown_serial",
    "probe_unknown_lan",
    // [telemetry]
    "send_heartbeat",
    // [fleet] (token и point_id — вне списка, скрываются)
    "interval_secs",
    "send_serial_number",
    "respect_update_window",
    "allow_insecure_http",
    // [updater]
    "auto_apply",
    "auto_apply_only_when_shift_closed",
    "github_repo",
    "check_interval_hours",
    "self_install",
    // [permit_regim]
    "sandbox",
    "lm_chz_enabled",
    "timeout_ms",
    // [[devices]]
    "num_device",
    "id_device",
    "kind",
    "auto_managed",
    "type",
    "baud_rate",
    "host",
    "line_length",
    "ffd_version",
    "default_tax_variant",
    "auto_cancel_opened_check",
    "auto_open_shift",
    "close_port_after_command",
    "idle_close_secs",
    "timezone_zone",
    "send_non_cash_details",
    "currency_code",
    "command_timeout_ms",
    "print_slip_on_terminal",
    "auto_print_slip_on_kkt",
    "model_no",
    "protocol",
    // [devices.atol_online] — режимы и тайм-ауты. Логин, пароль, код группы, ИНН, место
    // расчётов и почта отправителя вне белого списка и скрываются.
    "test_mode",
    "request_timeout_ms",
    "poll_interval_ms",
    "resolve_timeout_secs",
    "sno",
];

/// Текстовые поля, которые переносятся после обезличивания (пути, имена, адреса URL).
const SAFE_SANITIZED_KEYS: &[&str] = &[
    "name",
    "data_dir",
    "tls_cert_path",
    "tls_key_path",
    "dll_path",
    "dto10_library_path",
    "pilot_library_path",
    "hardware_id",
    "allowed_origins",
    "endpoint",
    "server_url",
    "local_module_url",
    "lm_chz_url",
    "url",
    "api_url",
];

/// Конфигурация для архива: значения вне белого списка заменены на [`REDACTED`].
///
/// Белый список (а не список секретов) выбран намеренно: новое поле с паролем или токеном,
/// добавленное в конфигурацию позже, в архив не попадёт.
pub fn redact_config(cfg: &AppConfig) -> Value {
    match serde_json::to_value(cfg) {
        Ok(v) => redact_value(None, v),
        Err(e) => json!({ "error": format!("Не удалось прочитать конфигурацию: {e}") }),
    }
}

fn redact_value(key: Option<&str>, value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| {
                    let redacted = redact_value(Some(&k), v);
                    (k, redacted)
                })
                .collect::<Map<String, Value>>(),
        ),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(|v| redact_value(key, v)).collect())
        }
        Value::Null => Value::Null,
        leaf => {
            let k = key.unwrap_or_default();
            if SAFE_VERBATIM_KEYS.contains(&k) {
                leaf
            } else if SAFE_SANITIZED_KEYS.contains(&k) {
                match leaf {
                    Value::String(s) => Value::String(sanitize_config_text(k, &s)),
                    _ => Value::String(REDACTED.into()),
                }
            } else if leaf.as_str().is_some_and(str::is_empty) {
                // Пустое значение показывает, что поле не задано.
                leaf
            } else {
                Value::String(REDACTED.into())
            }
        }
    }
}

/// Оставляет от URL только схему, хост и порт: логин, пароль, параметры запроса и фрагмент
/// убираются, а непустой путь (в нём бывает токен: `/hooks/<токен>`) заменяется на
/// `/[скрыто]`.
fn strip_url_secrets(s: &str) -> String {
    let Some((scheme, rest)) = s.split_once("://") else {
        return s.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let path = tail.split(['?', '#']).next().unwrap_or_default();
    let path = match path {
        "" | "/" => path.to_string(),
        _ => format!("/{REDACTED}"),
    };
    format!("{scheme}://{authority}{path}")
}

fn sanitize_config_text(key: &str, s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let cleaned = strip_url_secrets(s);
    if cleaned.contains("://") {
        // Адрес службы: логин, пароль и параметры уже убраны, IP-адрес нужен поддержке
        // для проверки подключения.
        cleaned
    } else if key.ends_with("_path") || key == "data_dir" {
        redact_profile_names(&cleaned)
    } else {
        sanitize_free_text(&cleaned, 300)
    }
}

/// Заменяет имя профиля пользователя в путях (`C:\Users\<имя>\…`, `/home/<имя>/…`) на
/// `[USER]`; остальной путь сохраняется.
pub fn redact_profile_names(s: &str) -> String {
    let lower = s.to_lowercase();
    if lower.len() != s.len() {
        // Регистр изменил длину (редкие символы) — безопасный вариант обезличивания.
        return sanitize_free_text(s, 1000);
    }
    let mut out = String::with_capacity(s.len());
    let mut pos = 0;
    while let Some((at, plen)) = [r"\users\", "/users/", "/home/"]
        .iter()
        .filter_map(|p| lower[pos..].find(p).map(|i| (pos + i, p.len())))
        .min()
    {
        let name_start = at + plen;
        let name_end = s[name_start..]
            .find(['\\', '/'])
            .map_or(s.len(), |i| name_start + i);
        out.push_str(&s[pos..name_start]);
        out.push_str("[USER]");
        pos = name_end;
    }
    out.push_str(&s[pos..]);
    out
}

// ---------------------------------------------------------------------------
// Устройства, журнал команд, блокировки сверки
// ---------------------------------------------------------------------------

/// Состояние устройств без реквизитов владельца ККТ (ИНН, организация, адрес, РН ККТ,
/// номер ФН). Заводской номер ККТ сохраняется — по нему поддержка находит устройство.
pub fn device_statuses(snaps: &[DeviceStatusSnapshot]) -> Value {
    Value::Array(
        snaps
            .iter()
            .map(|s| {
                let u = &s.unit_info;
                json!({
                    "num_device": s.num_device,
                    "id_device": sanitize_identifier_text(&s.id_device),
                    "name": sanitize_free_text(&s.name, 200),
                    "health": s.health,
                    "last_error": s.last_error.as_deref().map(sanitize_error_message),
                    "last_ok_at": s.last_ok_at,
                    "total_commands": s.total_commands,
                    "failed_commands": s.failed_commands,
                    "unit": {
                        "on_off": u.on_off,
                        "active": u.active,
                        "type_device": u.type_device,
                        "id_type_device": u.id_type_device,
                        "firmware_version": u.firmware_version,
                        "port": sanitize_free_text(&u.port, 100),
                        "name_device": sanitize_free_text(&u.name_device, 200),
                        "kkt_number": u.kkt_number,
                        "tax_variant": u.tax_variant,
                        "bso_mode": u.bso_mode,
                        "service_mode": u.service_mode,
                        "ofd_error": sanitize_error_message(&u.ofd_error),
                        "ofd_num_error_doc": u.ofd_num_error_doc,
                        "ofd_date_error_doc": u.ofd_date_error_doc,
                        "fn_date_end": u.fn_date_end,
                        "fn_mem_overflow": u.fn_mem_overflowl,
                        "fn_is_fiscal": u.fn_is_fiscal,
                        "paper_over": u.paper_over,
                        "ffd_version": u.ffd_version,
                        "ffd_version_fn": u.ffd_version_fn,
                        "ffd_version_kkt": u.ffd_version_kkt,
                        "is_register_check": u.is_register_check,
                    },
                })
            })
            .collect(),
    )
}

/// Идентификатор устройства (GUID или короткое служебное имя) сохраняется как есть — так же,
/// как `id_device` в `config.json`; иначе обезличивается как свободный текст.
fn sanitize_identifier_text(s: &str) -> String {
    let plain = s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '{' | '}' | '.'));
    if plain {
        s.to_string()
    } else {
        sanitize_free_text(s, 100)
    }
}

/// Сводка журнала команд: количества по статусам и командам, незавершённые записи без
/// IdCommand, содержимого чеков и сумм.
pub fn journal_summary(store: &CommandStore) -> Value {
    let records = store.recent(JOURNAL_SCAN_LIMIT);
    let mut by_status: std::collections::BTreeMap<String, usize> = Default::default();
    let mut by_command: std::collections::BTreeMap<String, usize> = Default::default();
    let mut unresolved = Vec::new();
    let (mut indeterminate, mut reconciliation, mut running) = (0usize, 0usize, 0usize);
    for r in &records {
        *by_status.entry(format!("{:?}", r.status)).or_default() += 1;
        let command = crate::telemetry::sanitize_command_name(&r.response.command);
        *by_command.entry(command.clone()).or_default() += 1;
        indeterminate += usize::from(r.response.indeterminate);
        reconciliation += usize::from(r.response.requires_reconciliation);
        if crate::manager::is_unresolved(r) {
            running +=
                usize::from(!r.response.indeterminate && !r.response.requires_reconciliation);
            if unresolved.len() < 100 {
                unresolved.push(json!({
                    "command": command,
                    "num_device": r.response.num_device,
                    "status": format!("{:?}", r.status),
                    "indeterminate": r.response.indeterminate,
                    "requires_reconciliation": r.response.requires_reconciliation,
                    "updated_at": r.updated_at,
                    // Только категория ошибки: текст может содержать суммы и реквизиты чека.
                    "error_kind": r.response.error_kind.as_deref().map(crate::telemetry::sanitize_identifier),
                }));
            }
        }
    }
    json!({
        "total_records": store.len(),
        "scanned_records": records.len(),
        "corrupted_lines": store.corrupted_lines,
        "corruption": store.corruption().map(sanitize_error_message),
        "newest_at": records.first().map(|r| r.updated_at),
        "oldest_scanned_at": records.last().map(|r| r.updated_at),
        "by_status": by_status,
        "by_command": by_command,
        "unresolved_total": records.iter().filter(|r| crate::manager::is_unresolved(r)).count(),
        "indeterminate": indeterminate,
        "requires_reconciliation": reconciliation,
        "not_finished": running,
        "unresolved": unresolved,
    })
}

/// Блокировки фискальных операций до сверки и незавершённые записи журнала.
pub fn reconciliation_state(journal: &Value) -> Value {
    let kkt: Vec<Value> = openkkm_driver_atol::pending_reconciliations()
        .into_iter()
        .map(|p| {
            json!({
                "kkt_serial": p.kkt_serial,
                "operation": p.operation,
                "fd_before_known": p.fd_before_known,
                "unlock": if p.fd_before_known {
                    "Сверка выполняется автоматически при следующей операции"
                } else {
                    "После ручной сверки — DoAdditionalAction с AdditionalActions=ConfirmFiscalReconciled"
                },
            })
        })
        .collect();
    json!({
        "atol_fiscal_blocks": kkt,
        "journal_requires_reconciliation": journal.get("requires_reconciliation").cloned().unwrap_or(Value::Null),
        "journal_indeterminate": journal.get("indeterminate").cloned().unwrap_or(Value::Null),
    })
}

fn system_info(started_at: Option<DateTime<Utc>>, source: &str) -> Value {
    let now = Utc::now();
    let uptime = started_at.map(|s| (now - s).num_seconds().max(0));
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    json!({
        "product": "OpenKKM",
        "version": env!("CARGO_PKG_VERSION"),
        "build": {
            "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "family": std::env::consts::FAMILY,
        },
        "source": source,
        "os": {
            "name": sysinfo::System::name(),
            "version": sysinfo::System::long_os_version(),
            "kernel": sysinfo::System::kernel_version(),
            "uptime_secs": sysinfo::System::uptime(),
            "cpu_cores": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
            "memory_total": sys.total_memory(),
            "memory_available": sys.available_memory(),
        },
        "server_started_at": started_at,
        "server_uptime_secs": uptime,
        "generated_at": now,
        "timezone_offset": Local::now().format("%:z").to_string(),
    })
}

fn to_value_or_error<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or_else(|e| json!({ "error": e.to_string() }))
}

/// Пути в отчёте драйверов: имя профиля пользователя скрывается.
fn sanitize_paths(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, sanitize_paths(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(sanitize_paths).collect()),
        Value::String(s) if has_profile_path(&s) => Value::String(redact_profile_names(&s)),
        other => other,
    }
}

/// Ключи служебных строк, которые формирует сам сервер без данных пользователя и устройств
/// (перечисления, шаблоны подсказок), и номера, нужные поддержке (заводской номер ККТ,
/// версии): значения переносятся как есть.
const SECTION_VERBATIM_KEYS: &[&str] = &[
    "id",
    "severity",
    "kind",
    "status",
    "overall",
    "health",
    "command",
    "error_kind",
    "recommendation",
    "unlock",
    "kkt_number",
    "kkt_serial",
    "firmware_version",
    "ffd_version",
    "ffd_version_fn",
    "ffd_version_kkt",
    "type_device",
    "id_type_device",
    "version",
    "openkkm_version",
    "os",
    "arch",
    "vid",
    "pid",
];

/// Предельная длина обезличенной строки секции.
const SECTION_TEXT_MAX_CHARS: usize = 1000;

/// Общий проход обезличивания секции архива перед записью: каждая строка (кроме служебных
/// ключей [`SECTION_VERBATIM_KEYS`] и меток времени) проходит то же обезличивание, что имя
/// устройства в `devices.json`. Пути — без имени профиля, URL — без пути и секретов.
/// Числа, флаги и ключи объектов не меняются.
pub fn sanitize_section(value: Value) -> Value {
    sanitize_section_value(None, value)
}

fn sanitize_section_value(key: Option<&str>, value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| {
                    let clean = sanitize_section_value(Some(&k), v);
                    (k, clean)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| sanitize_section_value(key, v))
                .collect(),
        ),
        Value::String(s) => Value::String(sanitize_section_text(key.unwrap_or_default(), &s)),
        other => other,
    }
}

fn sanitize_section_text(key: &str, s: &str) -> String {
    if s.is_empty() || SECTION_VERBATIM_KEYS.contains(&key) || is_timestamp(s) {
        s.to_string()
    } else if key == "id_device" {
        sanitize_identifier_text(s)
    } else if key == "path" || key.ends_with("_path") {
        redact_profile_names(s)
    } else if s.contains("://") && !s.trim().contains(char::is_whitespace) {
        strip_url_secrets(s.trim())
    } else {
        sanitize_free_text(s, SECTION_TEXT_MAX_CHARS)
    }
}

/// Метка времени (RFC 3339, `ГГГГ-ММ-ДД ЧЧ:ММ:СС` или дата) — без персональных данных.
fn is_timestamp(s: &str) -> bool {
    DateTime::parse_from_rfc3339(s).is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").is_ok()
        || chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

/// Строка содержит путь в профиле пользователя (имя профиля — персональные данные).
fn has_profile_path(s: &str) -> bool {
    let lower = s.to_lowercase();
    [r"\users\", "/users/", "/home/"]
        .iter()
        .any(|p| lower.contains(p))
}

async fn blocking_section<T, F>(f: F) -> Value
where
    F: FnOnce() -> T + Send + 'static,
    T: serde::Serialize + Send + 'static,
{
    match tokio::time::timeout(SECTION_TIMEOUT, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(v)) => to_value_or_error(&v),
        Ok(Err(e)) => json!({ "error": format!("Проверка прервана: {e}") }),
        Err(_) => json!({ "error": "Проверка не завершилась вовремя" }),
    }
}

/// Сбор сведений работающего сервера. Акторы устройств не задействуются.
pub async fn collect(manager: &DeviceManager) -> DiagSnapshot {
    let cfg = manager.config_snapshot().await;
    let snaps = manager.snapshots();
    let store = manager.command_store();
    let journal = match tokio::task::spawn_blocking(move || journal_summary(&store)).await {
        Ok(v) => v,
        Err(e) => json!({ "error": format!("Сводка журнала прервана: {e}") }),
    };
    let reconciliation = reconciliation_state(&journal);
    let drivers = sanitize_paths(blocking_section(crate::drivers::diagnose_drivers).await);
    let conflicts = match tokio::time::timeout(
        SECTION_TIMEOUT,
        crate::diagnostics::run_diagnostics(manager),
    )
    .await
    {
        Ok(report) => sanitize_paths(to_value_or_error(&report)),
        Err(_) => json!({ "error": "Проверка конфликтов не завершилась вовремя" }),
    };
    let alerts = to_value_or_error(&manager.ofd_fn_alerts());
    DiagSnapshot {
        generated_at: Local::now(),
        system: system_info(Some(manager.started_at()), "server"),
        config: redact_config(&cfg),
        devices: device_statuses(&snaps),
        drivers,
        conflicts,
        alerts: json!({ "device_alerts": alerts }),
        journal,
        reconciliation,
        data_dir: data_dir_path(&cfg.server.data_dir),
    }
}

/// Сбор без работающего сервера (команда `diag`): конфигурация, журналы и каталог данных.
/// Журнал команд не открывается — его держит работающий сервер.
pub fn collect_offline(cfg: &AppConfig, data_dir: Option<PathBuf>) -> DiagSnapshot {
    let wal = data_dir
        .as_ref()
        .map(|d| d.join(openkkm_core::idempotency::WAL_FILE_NAME));
    let wal_size = wal
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());
    let journal = json!({
        "note": "Сервер не запущен: журнал команд не открывался, приведён только размер файла",
        "wal_size_bytes": wal_size,
    });
    DiagSnapshot {
        generated_at: Local::now(),
        system: system_info(None, "cli-offline"),
        config: redact_config(cfg),
        devices: json!({ "note": "Сервер не запущен: состояние устройств недоступно" }),
        drivers: sanitize_paths(to_value_or_error(&crate::drivers::diagnose_drivers())),
        conflicts: json!({ "note": "Сервер не запущен: проверка конфликтов не выполнялась" }),
        alerts: json!({ "device_alerts": [] }),
        reconciliation: json!({ "note": "Сервер не запущен: блокировки сверки хранятся в памяти работающего сервера" }),
        journal,
        data_dir,
    }
}

fn data_dir_path(data_dir: &str) -> Option<PathBuf> {
    let d = data_dir.trim();
    (!d.is_empty()).then(|| PathBuf::from(d.strip_prefix(r"\\?\").unwrap_or(d)))
}

// ---------------------------------------------------------------------------
// Журналы и каталог данных
// ---------------------------------------------------------------------------

/// Обезличивание строки журнала: метка времени сохраняется, остальное проходит
/// обезличивание телеметрии. Текст ошибки/предупреждения (`err="…"`, `warn="…"`)
/// обезличивается отдельно, чтобы шаблон сообщения не заменялся целиком на `[TEXT]`.
pub fn sanitize_log_line(line: &str) -> String {
    let (stamp, rest) = split_timestamp(line);
    let (head, quoted) = ["err=\"", "warn=\""]
        .iter()
        .find_map(|p| {
            rest.find(&format!(" {p}"))
                .map(|i| (&rest[..i], Some((*p, &rest[i + 1 + p.len()..]))))
        })
        .unwrap_or((rest, None));
    let mut out = String::new();
    if !stamp.is_empty() {
        out.push_str(stamp);
        out.push(' ');
    }
    out.push_str(&sanitize_free_text(head, LOG_LINE_MAX_CHARS));
    if let Some((prefix, value)) = quoted {
        let value = value.strip_suffix('"').unwrap_or(value);
        out.push(' ');
        out.push_str(prefix);
        out.push_str(&sanitize_free_text(value, LOG_LINE_MAX_CHARS));
        out.push('"');
    }
    out
}

/// Метка времени `YYYY-MM-DD HH:MM:SS[.mmm]` в начале строки журнала.
fn split_timestamp(line: &str) -> (&str, &str) {
    let bytes = line.as_bytes();
    let pattern_ok = bytes.len() >= 19
        && bytes[..19].iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            10 => *b == b' ',
            13 | 16 => *b == b':',
            _ => b.is_ascii_digit(),
        });
    if !pattern_ok {
        return ("", line);
    }
    let mut end = 19;
    if bytes.get(19) == Some(&b'.') {
        end = 20
            + bytes[20..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
    }
    (&line[..end], line[end..].trim_start())
}

/// Последние строки файла (читается не больше [`LOG_READ_BYTES_PER_FILE`] с конца).
fn tail_lines(path: &Path, max_lines: usize) -> std::io::Result<(Vec<String>, bool)> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let start = len.saturating_sub(LOG_READ_BYTES_PER_FILE);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(LOG_READ_BYTES_PER_FILE).read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    let mut truncated = start > 0;
    if start > 0 && !lines.is_empty() {
        // Первая строка, скорее всего, прочитана не с начала.
        lines.remove(0);
    }
    if lines.len() > max_lines {
        truncated = true;
        lines.drain(..lines.len() - max_lines);
    }
    Ok((
        lines.into_iter().map(ToString::to_string).collect(),
        truncated,
    ))
}

/// Файлы журнала `openkkm-*.log`, новые первыми (по времени изменения, затем по имени).
fn newest_log_files(log_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<(std::time::SystemTime, String, PathBuf)> = std::fs::read_dir(log_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if !(name.starts_with("openkkm-") && name.ends_with(".log")) {
                return None;
            }
            let meta = e.metadata().ok().filter(|m| m.is_file())?;
            Some((meta.modified().ok()?, name, e.path()))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    files
        .into_iter()
        .map(|(_, _, p)| p)
        .take(LOG_FILES_MAX)
        .collect()
}

/// Обезличенный хвост журналов: (имя файла, строки), признак обрезки.
struct LogTail {
    files: Vec<(String, Vec<String>)>,
    truncated: bool,
}

fn read_log_tails(data_dir: Option<&Path>, max_lines: usize) -> LogTail {
    let mut out = LogTail {
        files: Vec::new(),
        truncated: false,
    };
    let Some(dir) = data_dir.map(|d| d.join("logs")) else {
        return out;
    };
    let mut left = max_lines;
    for path in newest_log_files(&dir) {
        if left == 0 {
            out.truncated = true;
            break;
        }
        let Ok((lines, truncated)) = tail_lines(&path, left) else {
            continue;
        };
        out.truncated |= truncated;
        left = left.saturating_sub(lines.len());
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        out.files
            .push((name, lines.iter().map(|l| sanitize_log_line(l)).collect()));
    }
    out
}

/// Список файлов каталога данных: относительный путь и размер.
fn list_data_dir(data_dir: Option<&Path>) -> Value {
    let Some(root) = data_dir else {
        return json!({ "note": "Каталог данных не задан: журнал команд хранится в памяти" });
    };
    let mut files = Vec::new();
    let mut total: u64 = 0;
    let mut truncated = false;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let path = entry.path();
            if meta.is_dir() {
                if depth < 4 {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            total = total.saturating_add(meta.len());
            if files.len() >= DATA_DIR_MAX_ENTRIES {
                truncated = true;
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let modified = meta.modified().ok().map(|t| {
                DateTime::<Local>::from(t)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            });
            files.push(json!({
                "path": sanitize_free_text(&rel, 300),
                "size_bytes": meta.len(),
                "modified": modified,
            }));
        }
    }
    files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    json!({
        "exists": root.is_dir(),
        "files": files,
        "total_bytes": total,
        "truncated": truncated,
    })
}

/// Последние ошибки из журналов (строки `[ERROR`), новые первыми.
fn recent_errors(tail: &LogTail) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    for (_, lines) in &tail.files {
        for line in lines.iter().rev() {
            if errors.len() >= RECENT_ERRORS {
                return errors;
            }
            if line.contains("[ERROR") || line.contains(" WARN ") {
                errors.push(line.clone());
            }
        }
    }
    errors
}

// ---------------------------------------------------------------------------
// Упаковка
// ---------------------------------------------------------------------------

/// Итог упаковки.
#[derive(Debug)]
pub struct DiagArchive {
    pub file_name: String,
    pub bytes: Vec<u8>,
    /// Сколько строк журналов вошло в архив.
    pub log_lines: usize,
    /// Журналы обрезаны (по числу строк или по размеру архива).
    pub logs_truncated: bool,
}

fn readme(snap: &DiagSnapshot, log_lines: usize, logs_truncated: bool) -> String {
    format!(
        "Диагностический архив OpenKKM\n\
         Сформирован: {}\n\
         Версия: {}\n\n\
         Архив предназначен для отправки в поддержку. Пароли, токены, ключи, логины,\n\
         ID терминала и другие поля конфигурации вне белого списка заменены на «{REDACTED}».\n\
         ИНН, телефоны, e-mail, ФИО, IP-адреса и коды маркировки в журналах обезличены.\n\
         Содержимое чеков и суммы покупателей в сводку журнала команд не входят.\n\n\
         Файлы:\n\
         system.json         — версия, сборка, ОС, аптайм\n\
         config.json         — конфигурация со скрытыми секретами\n\
         devices.json        — состояние устройств (без ИНН, адреса, организации, номера ФН)\n\
         drivers.json        — драйверы и USB-порты\n\
         conflicts.json      — проверка конфликтов (порты, службы, копии OpenKKM)\n\
         alerts.json         — предупреждения ОФД/ФН и последние ошибки\n\
         journal.json        — сводка журнала команд\n\
         reconciliation.json — блокировки фискальных операций до сверки\n\
         data_dir.json       — файлы каталога данных и их размеры\n\
         logs/               — последние строки журналов: {log_lines}{}\n",
        snap.generated_at.format("%Y-%m-%d %H:%M:%S %:z"),
        env!("CARGO_PKG_VERSION"),
        if logs_truncated {
            " (журналы обрезаны)"
        } else {
            ""
        },
    )
}

fn zip_entries(entries: &[(String, Vec<u8>)], now: &DateTime<Local>) -> Result<Vec<u8>, String> {
    use chrono::{Datelike, Timelike};
    let stamp = zip::DateTime::from_date_and_time(
        u16::try_from(now.year()).unwrap_or(1980),
        u8::try_from(now.month()).unwrap_or(1),
        u8::try_from(now.day()).unwrap_or(1),
        u8::try_from(now.hour()).unwrap_or(0),
        u8::try_from(now.minute()).unwrap_or(0),
        u8::try_from(now.second()).unwrap_or(0),
    )
    .unwrap_or_default();
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(stamp);
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, data) in entries {
        zip.start_file(name.as_str(), options)
            .map_err(|e| format!("Ошибка упаковки {name}: {e}"))?;
        zip.write_all(data)
            .map_err(|e| format!("Ошибка упаковки {name}: {e}"))?;
    }
    zip.finish()
        .map(std::io::Cursor::into_inner)
        .map_err(|e| format!("Ошибка упаковки архива: {e}"))
}

fn pretty(v: &Value) -> Vec<u8> {
    serde_json::to_vec_pretty(v).unwrap_or_default()
}

/// Упаковка с пределом размера `max_bytes`: при превышении число строк журналов
/// уменьшается вдвое, пока архив не уложится в предел.
pub fn build_archive_with_limit(
    snap: &DiagSnapshot,
    max_bytes: usize,
    max_log_lines: usize,
) -> Result<DiagArchive, String> {
    let data_dir = snap.data_dir.as_deref();
    let files = list_data_dir(data_dir);
    let full_tail = read_log_tails(data_dir, max_log_lines);
    // Строки журналов уже обезличены (`sanitize_log_line`) и добавляются после общего
    // прохода, чтобы не потерять метки времени.
    let mut alerts = sanitize_section(snap.alerts.clone());
    if let Value::Object(map) = &mut alerts {
        map.insert("recent_log_errors".into(), json!(recent_errors(&full_tail)));
    }
    // `system.json` — только сведения сборки и ОС; `config.json` обезличена по белому
    // списку ([`redact_config`]). Остальные секции проходят общее обезличивание.
    let section = |v: &Value| pretty(&sanitize_section(v.clone()));
    let fixed: Vec<(String, Vec<u8>)> = vec![
        ("system.json".into(), pretty(&snap.system)),
        ("config.json".into(), pretty(&snap.config)),
        ("devices.json".into(), section(&snap.devices)),
        ("drivers.json".into(), section(&snap.drivers)),
        ("conflicts.json".into(), section(&snap.conflicts)),
        ("alerts.json".into(), pretty(&alerts)),
        ("journal.json".into(), section(&snap.journal)),
        ("reconciliation.json".into(), section(&snap.reconciliation)),
        ("data_dir.json".into(), section(&files)),
    ];
    let total_lines: usize = full_tail.files.iter().map(|(_, l)| l.len()).sum();
    let mut keep = total_lines;
    loop {
        // Из каждого файла оставляем самые новые строки; бюджет `keep` расходуется с новых файлов.
        let mut left = keep;
        let mut log_entries = Vec::new();
        for (name, lines) in &full_tail.files {
            let take = lines.len().min(left);
            left -= take;
            if take == 0 {
                continue;
            }
            let mut text = lines[lines.len() - take..].join("\n");
            text.push('\n');
            log_entries.push((format!("logs/{name}"), text.into_bytes()));
        }
        let truncated = full_tail.truncated || keep < total_lines;
        let mut entries = vec![(
            "README.txt".to_string(),
            readme(snap, keep, truncated).into_bytes(),
        )];
        entries.extend(fixed.iter().cloned());
        entries.extend(log_entries);
        let bytes = zip_entries(&entries, &snap.generated_at)?;
        if bytes.len() <= max_bytes {
            return Ok(DiagArchive {
                file_name: archive_file_name(&snap.generated_at),
                bytes,
                log_lines: keep,
                logs_truncated: truncated,
            });
        }
        if keep == 0 {
            return Err(format!(
                "Диагностический архив превышает {} МБ даже без журналов",
                max_bytes / (1024 * 1024)
            ));
        }
        keep /= 2;
    }
}

/// Упаковка с пределами по умолчанию ([`MAX_ARCHIVE_BYTES`], [`LOG_TAIL_LINES`]).
pub fn build_archive(snap: &DiagSnapshot) -> Result<DiagArchive, String> {
    build_archive_with_limit(snap, MAX_ARCHIVE_BYTES, LOG_TAIL_LINES)
}

/// Сбор и упаковка для работающего сервера (HTTP). Файловые операции — в блокирующем потоке.
pub async fn build_for_manager(manager: &DeviceManager) -> Result<DiagArchive, String> {
    let snap = collect(manager).await;
    tokio::task::spawn_blocking(move || build_archive(&snap))
        .await
        .map_err(|e| format!("Формирование архива прервано: {e}"))?
}

// ---------------------------------------------------------------------------
// Команда `diag`
// ---------------------------------------------------------------------------

/// Куда записать архив: каталог → файл с именем по умолчанию внутри него.
pub fn resolve_output_path(output: Option<&Path>, file_name: &str) -> PathBuf {
    match output {
        None => PathBuf::from(file_name),
        Some(p) if p.is_dir() => p.join(file_name),
        Some(p) => p.to_path_buf(),
    }
}

/// Сообщение команды `diag`, когда в конфигурации включена авторизация.
pub const AUTH_OFFLINE_NOTE: &str =
    "Авторизация включена: архив собран из файлов; полный архив — кнопкой в Web UI";

/// Включена ли в конфигурации авторизация Basic Auth (задан логин или пароль).
fn auth_enabled(cfg: &AppConfig) -> bool {
    !(cfg.server.auth_user.is_empty() && cfg.server.auth_password.is_empty())
}

/// Архив с работающего сервера (`GET /api/diag/archive` без заголовка Origin и без
/// авторизации: пароль не отправляется никогда — порт мог занять чужой процесс).
/// `Ok(None)` — сервер не отвечает.
async fn fetch_from_server(cfg: &AppConfig) -> Result<Option<Vec<u8>>, String> {
    let bind = crate::service::normalize_bind_host(&cfg.server.bind_addr);
    let host = match bind {
        "" | "0.0.0.0" | "::" | "[::]" => "127.0.0.1".to_string(),
        h if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
        h => h.to_string(),
    };
    let url = format!("http://{host}:{}/api/diag/archive", cfg.server.port);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(3))
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())?;
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) if e.is_connect() || e.is_timeout() => return Ok(None),
        Err(e) => return Err(format!("Сервер {url} не ответил: {e}")),
    };
    if !resp.status().is_success() {
        return Err(format!(
            "Сервер {url} отказал в выдаче архива (HTTP {})",
            resp.status().as_u16()
        ));
    }
    resp.bytes()
        .await
        .map(|b| Some(b.to_vec()))
        .map_err(|e| format!("Архив с сервера {url} получен не полностью: {e}"))
}

fn already_exists(path: &Path) -> String {
    format!(
        "файл {} уже существует — укажите другое имя или каталог",
        path.display()
    )
}

/// Записывает архив в новый файл: существующий файл не перезаписывается никогда (путь
/// `-o` мог указать на журнал команд или конфигурацию). Недописанный файл удаляется.
pub fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Не удалось создать каталог {}: {e}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                already_exists(path)
            } else {
                format!("Не удалось создать {}: {e}", path.display())
            }
        })?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(format!("Не удалось записать {}: {e}", path.display()));
    }
    Ok(())
}

/// Команда `diag`: архив с работающего сервера, а если он не запущен — из конфигурации и
/// файлов каталога данных. Пароль сервера не отправляется: при включённой авторизации архив
/// сразу собирается из файлов ([`AUTH_OFFLINE_NOTE`]). Возвращает путь записанного архива
/// и источник.
pub async fn run_cli(
    cfg: &AppConfig,
    data_dir: Option<PathBuf>,
    output: Option<&Path>,
    offline: bool,
) -> Result<(PathBuf, &'static str), String> {
    // Явно указанный существующий файл — ошибка до сбора архива.
    if let Some(p) = output.filter(|p| p.exists() && !p.is_dir()) {
        return Err(already_exists(p));
    }
    let now = Local::now();
    let auth = auth_enabled(cfg);
    if auth && !offline {
        eprintln!("{AUTH_OFFLINE_NOTE}");
    }
    let (bytes, file_name, source) = match if offline || auth {
        Ok(None)
    } else {
        fetch_from_server(cfg).await
    } {
        Ok(Some(bytes)) => (bytes, archive_file_name(&now), "работающий сервер"),
        result => {
            if let Err(e) = result {
                eprintln!("{e}. Архив будет собран без сервера");
            }
            let cfg = cfg.clone();
            let archive = tokio::task::spawn_blocking(move || {
                build_archive(&collect_offline(&cfg, data_dir))
            })
            .await
            .map_err(|e| format!("Формирование архива прервано: {e}"))??;
            let source = if auth && !offline {
                "файлы на диске (авторизация включена)"
            } else {
                "файлы на диске (сервер не запущен)"
            };
            (archive.bytes, archive.file_name, source)
        }
    };
    let path = resolve_output_path(output, &file_name);
    write_new_file(&path, &bytes)?;
    Ok((path, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_line_keeps_timestamp_and_template() {
        let line =
            "2026-12-24 09:12:34.120 [ERROR  ] ERR    dev=#1 (Касса) cmd=RegisterCheck ms=45 \
                    err=\"Нет связи с ККТ, ИНН 500100732259, тел. +7 912 345-67-89, a.b@c.ru\"";
        let clean = sanitize_log_line(line);
        assert!(
            clean.starts_with("2026-12-24 09:12:34.120 [ERROR ]"),
            "{clean}"
        );
        assert!(clean.contains("err=\"Нет связи с ККТ"), "{clean}");
        for leak in ["500100732259", "912 345", "a.b@c.ru"] {
            assert!(!clean.contains(leak), "{leak} в {clean}");
        }
    }

    #[test]
    fn profile_names_are_hidden_but_path_kept() {
        assert_eq!(
            redact_profile_names(r"C:\Users\Petrov Ivan\AppData\Local\OpenKKM\data"),
            r"C:\Users\[USER]\AppData\Local\OpenKKM\data"
        );
        assert_eq!(
            redact_profile_names("/home/kassa/.local/share/openkkm"),
            "/home/[USER]/.local/share/openkkm"
        );
        assert_eq!(redact_profile_names("/var/lib/openkkm"), "/var/lib/openkkm");
    }

    #[test]
    fn url_credentials_are_stripped() {
        assert_eq!(
            strip_url_secrets("http://user:pa55@127.0.0.1:5995/api?token=x#f"),
            "http://127.0.0.1:5995/[скрыто]"
        );
        assert_eq!(strip_url_secrets("COM3"), "COM3");
    }

    #[test]
    fn url_path_with_token_is_hidden() {
        assert_eq!(
            strip_url_secrets("https://collector.example/hooks/SECRET_TOKEN"),
            "https://collector.example/[скрыто]"
        );
        assert_eq!(
            strip_url_secrets("https://collector.example:8443/SECRET_TOKEN?x=1"),
            "https://collector.example:8443/[скрыто]"
        );
        assert_eq!(
            strip_url_secrets("https://127.0.0.1:5995/"),
            "https://127.0.0.1:5995/"
        );
        assert_eq!(
            strip_url_secrets("http://127.0.0.1:5995"),
            "http://127.0.0.1:5995"
        );
        // Тот же адрес в любой секции архива.
        let v =
            sanitize_section(json!({ "details": "https://collector.example/hooks/SECRET_TOKEN" }));
        assert!(!v.to_string().contains("SECRET_TOKEN"), "{v}");
    }

    #[test]
    fn section_pass_hides_names_but_keeps_service_fields() {
        let v = sanitize_section(json!({
            "id": "offline-devices",
            "severity": "warn",
            "details": "№1 Иванов Иван +79991234567 (нет связи)",
            "device_name": "Иванов Иван +79991234567",
            "checked_at": "2026-12-26T10:00:00+03:00",
            "modified": "2026-12-26 10:00:00",
            "kkt_number": "00106107123456",
            "num_device": 1,
            "nested": [{ "message": "Кассир Петров Пётр, тел. +7 999 123-45-67" }],
        }));
        let text = v.to_string();
        for leak in ["Иванов", "79991234567", "Петров", "123-45-67"] {
            assert!(!text.contains(leak), "{leak} в {text}");
        }
        assert_eq!(v["id"], "offline-devices");
        assert_eq!(v["severity"], "warn");
        assert_eq!(v["checked_at"], "2026-12-26T10:00:00+03:00");
        assert_eq!(v["modified"], "2026-12-26 10:00:00");
        assert_eq!(v["kkt_number"], "00106107123456");
        assert_eq!(v["num_device"], 1);
    }

    fn temp_dir(tag: &str) -> Result<PathBuf, String> {
        let dir =
            std::env::temp_dir().join(format!("openkkm-diag-unit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(dir)
    }

    #[test]
    fn existing_file_is_never_overwritten() -> Result<(), String> {
        let dir = temp_dir("exists")?;
        let wal = dir.join("commands_wal.jsonl");
        std::fs::write(&wal, b"WAL").map_err(|e| e.to_string())?;
        let err = write_new_file(&wal, b"ZIP")
            .err()
            .ok_or("файл перезаписан")?;
        assert!(err.contains("уже существует"), "{err}");
        assert_eq!(std::fs::read(&wal).map_err(|e| e.to_string())?, b"WAL");
        let fresh = dir.join("new.zip");
        write_new_file(&fresh, b"ZIP")?;
        assert_eq!(std::fs::read(&fresh).map_err(|e| e.to_string())?, b"ZIP");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// Порт сервера занят чужим процессом: он записывает запросы и отвечает 500.
    async fn fake_server() -> Result<
        (
            u16,
            std::sync::Arc<std::sync::Mutex<Vec<String>>>,
            tokio::task::JoinHandle<()>,
        ),
        String,
    > {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if let Ok(mut l) = log.lock() {
                    l.push(String::from_utf8_lossy(&buf[..n]).to_string());
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        Ok((port, seen, task))
    }

    fn requests(seen: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
        seen.lock().map(|l| l.clone()).unwrap_or_default()
    }

    #[tokio::test]
    async fn cli_never_sends_password() -> Result<(), String> {
        let (port, seen, task) = fake_server().await?;
        let dir = temp_dir("auth")?;
        let mut cfg = AppConfig::default();
        cfg.server.bind_addr = "127.0.0.1".into();
        cfg.server.port = port;
        cfg.server.auth_user = "kassa".into();
        cfg.server.auth_password = "SECRET-CLI-PASS".into();
        let (path, source) = run_cli(&cfg, None, Some(&dir), false).await?;
        assert!(path.is_file());
        assert!(source.contains("авторизация включена"), "{source}");
        assert!(
            requests(&seen).is_empty(),
            "при включённой авторизации запросов быть не должно: {:?}",
            requests(&seen)
        );

        // Авторизация выключена — запрос к серверу, без заголовка Authorization.
        cfg.server.auth_user.clear();
        cfg.server.auth_password.clear();
        let _ = run_cli(&cfg, None, Some(&dir.join("second")), false).await?;
        let reqs = requests(&seen);
        assert_eq!(reqs.len(), 1, "{reqs:?}");
        assert!(reqs[0].starts_with("GET /api/diag/archive"), "{reqs:?}");
        assert!(
            !reqs[0].to_ascii_lowercase().contains("authorization"),
            "{reqs:?}"
        );
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
