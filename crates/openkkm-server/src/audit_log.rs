//! Persistent rotating text audit & diagnostic logs for receipts, shifts, card payments,
//! errors, and Plug & Play system events.
//!
//! Files live under `<data_dir>/logs/openkkm-YYYY-MM-DD.log`:
//! - Daily rotation + 10 MB size cap per file (`.1.log`, `.2.log`, ...).
//! - Automatic retention pruning (keeps the newest 30 log files so disk never fills up).
//! - Clean plain-text UTF-8 format readable in Notepad or downloadable from the Settings UI.

use chrono::{DateTime, Local};
use openkkm_core::api::{CommandRequest, CommandResponse, ExecuteStatus};
use openkkm_core::{OpenKkmError, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024; // 10 MB per file
const MAX_LOG_FILES: usize = 30; // ~1 month of daily logs

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogFileInfo {
    pub name: String,
    pub size_bytes: u64,
    pub modified: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogsSnapshot {
    pub log_dir: String,
    pub files: Vec<LogFileInfo>,
    pub active_file: Option<String>,
    pub lines: Vec<String>,
}

/// Thread-safe rotating text logger for operational audit and troubleshooting.
/// Журнал может содержать ПДн (ФИО кассира, ИНН покупателя): на Unix файлы создаются
/// с правами `0600`, каталог — `0700`.
fn open_private_append(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

pub struct AuditLogger {
    log_dir: Option<PathBuf>,
    lock: Mutex<()>,
    write_error: AtomicBool,
}

impl AuditLogger {
    /// Open or create `<data_dir>/logs/`. When `data_dir` is empty (e.g. unit tests),
    /// operates in memoryless no-op mode.
    pub fn open(data_dir: &str) -> Self {
        let log_dir = if data_dir.trim().is_empty() {
            None
        } else {
            let clean = data_dir
                .trim()
                .strip_prefix(r"\\?\")
                .unwrap_or(data_dir.trim());
            let dir = PathBuf::from(clean).join("logs");
            Some(dir)
        };
        let logger = Self {
            log_dir,
            write_error: AtomicBool::new(false),
            lock: Mutex::new(()),
        };
        if let Some(dir) = logger.log_dir() {
            if create_private_dir(dir)
                .and_then(|_| sorted_logs(dir))
                .and_then(prune_logs)
                .is_err()
            {
                logger.write_error.store(true, Ordering::Relaxed);
            }
        }
        logger
    }

    /// Журнал в заданном каталоге (`None` — без записи), например для помощника
    /// обновления, которому сервер передал каталог своего журнала.
    pub fn open_dir(log_dir: Option<PathBuf>) -> Self {
        Self {
            log_dir,
            write_error: AtomicBool::new(false),
            lock: Mutex::new(()),
        }
    }

    pub fn last_write_error(&self) -> bool {
        self.write_error.load(Ordering::Relaxed)
    }

    pub fn log_dir(&self) -> Option<&Path> {
        self.log_dir.as_deref()
    }

    /// Append a system-level event (startup, shutdown, Plug & Play discovery, updates).
    pub fn log_system(&self, level: &str, message: &str) {
        let clean = sanitize_line(message);
        self.write_entry("SYSTEM", level, &clean);
    }

    /// Append a structured plain-text record for any executed command (receipts, shifts, cards, errors).
    pub fn log_command(
        &self,
        device_name: &str,
        req: &CommandRequest,
        resp: &CommandResponse,
        elapsed_ms: u64,
    ) {
        let is_err = !matches!(
            resp.status,
            ExecuteStatus::Ok | ExecuteStatus::AlreadyDone | ExecuteStatus::Run
        );
        // Пропускаем частые успешные опросы состояния команды.
        let poll = req.command.eq_ignore_ascii_case("GetRezult");
        if poll && !is_err {
            return;
        }
        let category = if poll && resp.status == ExecuteStatus::NotFound {
            "SYSTEM"
        } else if is_err {
            "ERROR"
        } else {
            classify_command(&req.command)
        };
        let status_label = match resp.status {
            _ if resp.indeterminate => "INDETERMINATE",
            ExecuteStatus::Ok => "OK",
            ExecuteStatus::AlreadyDone => "CACHED",
            ExecuteStatus::Run => "RUN",
            ExecuteStatus::Error => "ERR",
            ExecuteStatus::NotFound => "NOT_FOUND",
            ExecuteStatus::NotRun => "NOT_RUN",
            ExecuteStatus::EgaisError => "EGAIS_ERR",
        };

        let mut parts = Vec::with_capacity(10);
        parts.push(format!(
            "dev=#{} ({})",
            resp.num_device,
            sanitize_line(device_name)
        ));
        parts.push(format!("cmd={}", sanitize_line(&req.command)));
        if let Some(ref id) = req.id_command {
            if !id.is_empty() {
                parts.push(format!("id={}", sanitize_line(id)));
            }
        }
        parts.push(format!("ms={elapsed_ms}"));

        // Receipt details (RegisterCheck)
        if req.command == "RegisterCheck" {
            let check_type = match req.type_check.unwrap_or(0) {
                0 => "Продажа",
                1 => "Возврат продажи",
                10 => "Покупка",
                11 => "Возврат покупки",
                2 => "Коррекция продажи",
                3 => "Коррекция возврата продажи",
                13 => "Коррекция возврата покупки",
                12 => "Коррекция покупки",
                other => {
                    parts.push(format!("type={other}"));
                    ""
                }
            };
            if !check_type.is_empty() {
                parts.push(format!("type={check_type}"));
            }
            if let Some(c) = req.cash.filter(|v| *v > 0.0) {
                parts.push(format!("cash={c:.2}"));
            }
            if let Some(e) = req.electronic_payment.filter(|v| *v > 0.0) {
                parts.push(format!("card={e:.2}"));
            }
            for (name, value) in [
                ("Безналичная оплата 1 (CashLessType1)", req.cash_less_type1),
                ("Безналичная оплата 2 (CashLessType2)", req.cash_less_type2),
                ("Безналичная оплата 3 (CashLessType3)", req.cash_less_type3),
                ("Аванс", req.advance_payment),
                ("Кредит", req.credit),
                ("Встречное предоставление", req.cash_provision),
            ] {
                if let Some(sum) = value.filter(|v| *v > 0.0) {
                    parts.push(format!("{name}={sum:.2}"));
                }
            }
            if let Some(ref lines) = req.check_strings {
                let items = lines.iter().filter(|l| l.register.is_some()).count();
                if items > 0 {
                    parts.push(format!("items={items}"));
                }
            }
        }

        // Card / cash amount
        if let Some(amt) = req.amount.filter(|v| *v > 0.0) {
            parts.push(format!("amount={amt:.2}"));
        }

        // Fiscal & acquiring identifiers from response
        if let Some(n) = resp.check_number {
            parts.push(format!("check#={n}"));
        }
        if let Some(s) = resp.session_number {
            parts.push(format!("shift#={s}"));
        }
        if let Some(ref tid) = resp.terminal_id {
            if !tid.is_empty() {
                parts.push(format!("tid={}", sanitize_line(tid)));
            }
        }
        if let Some(ref rrn) = resp.rrn_code {
            if !rrn.is_empty() {
                parts.push(format!("rrn={}", sanitize_line(rrn)));
            }
        }
        if let Some(ref info) = resp.info {
            if info.ofd_num_error_doc > 0 {
                parts.push(format!("ofd_pending={}", info.ofd_num_error_doc));
            }
            if info.paper_over {
                parts.push("paper=OVER".to_string());
            }
        }
        if !resp.error.is_empty() {
            parts.push(format!("err=\"{}\"", sanitize_line(&resp.error)));
        } else if !resp.warning.is_empty() {
            parts.push(format!("warn=\"{}\"", sanitize_line(&resp.warning)));
        }

        self.write_entry(category, status_label, &parts.join(" "));
    }

    fn write_entry(&self, category: &str, level: &str, details: &str) {
        let Some(ref dir) = self.log_dir else {
            return;
        };
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let result = (|| -> std::io::Result<()> {
            create_private_dir(dir)?;
            let now = Local::now();
            let date = now.date_naive();
            let line = format!(
                "{} [{category:<7}] {level:<6} {details}\n",
                now.format("%Y-%m-%d %H:%M:%S%.3f")
            );
            let files = sorted_logs(dir)?;
            let mut path = dir.join(format!("openkkm-{date}.log"));
            if let Some(((_, idx), last)) = files.iter().find(|((day, _), _)| *day == date) {
                let size = fs::metadata(last)?.len();
                path = if size > 0 && size.saturating_add(line.len() as u64) > MAX_LOG_FILE_BYTES {
                    let next = idx
                        .checked_add(1)
                        .ok_or_else(|| std::io::Error::other("Исчерпаны номера частей журнала"))?;
                    dir.join(format!("openkkm-{date}.{next}.log"))
                } else {
                    last.clone()
                };
            }
            let created = !path.try_exists()?;
            open_private_append(&path)?.write_all(line.as_bytes())?;
            if created || files.len() > MAX_LOG_FILES {
                prune_logs(sorted_logs(dir)?)?;
            }
            Ok(())
        })();
        self.write_error.store(result.is_err(), Ordering::Relaxed);
        if let Err(e) = result {
            tracing::error!(error=%e,"Ошибка записи журнала аудита");
        }
    }

    /// List available log files (newest first) and return the last `limit` lines matching `filter`.
    pub fn read_snapshot(
        &self,
        requested_file: Option<&str>,
        filter: &str,
        limit: usize,
    ) -> LogsSnapshot {
        let Some(ref dir) = self.log_dir else {
            return LogsSnapshot {
                log_dir: String::new(),
                files: Vec::new(),
                active_file: None,
                lines: Vec::new(),
            };
        };

        let mut files: Vec<LogFileInfo> = fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                if log_key(&name).is_none() || !entry.file_type().ok()?.is_file() {
                    return None;
                }
                let meta = entry.metadata().ok()?;
                let modified = meta
                    .modified()
                    .ok()
                    .map(|t| {
                        let dt: DateTime<Local> = t.into();
                        dt.format("%d.%m.%Y %H:%M").to_string()
                    })
                    .unwrap_or_default();
                Some(LogFileInfo {
                    name,
                    size_bytes: meta.len(),
                    modified,
                })
            })
            .collect();
        files.sort_by_cached_key(|f| std::cmp::Reverse(log_key(&f.name)));

        let active_file = requested_file
            .filter(|f| is_safe_log_filename(f))
            .map(ToString::to_string)
            .filter(|f| files.iter().any(|x| x.name == *f))
            .or_else(|| files.first().map(|f| f.name.clone()));

        let mut lines = Vec::new();
        if let Some(ref fname) = active_file {
            if let Ok(content) = fs::read_to_string(dir.join(fname)) {
                let want_tag = match filter.to_ascii_lowercase().as_str() {
                    "check" => Some("[CHECK"),
                    "shift" => Some("[SHIFT"),
                    "card" => Some("[CARD"),
                    "marking" => Some("[MARKING"),
                    "error" => Some("[ERROR"),
                    "system" => Some("[SYSTEM"),
                    _ => None,
                };
                let matched: Vec<String> = content
                    .lines()
                    .filter(|l| want_tag.is_none_or(|t| l.contains(t)))
                    .map(ToString::to_string)
                    .collect();
                let cap = limit.clamp(10, 2000);
                let skip = matched.len().saturating_sub(cap);
                lines = matched.into_iter().skip(skip).rev().collect();
            }
        }

        LogsSnapshot {
            log_dir: dir.display().to_string(),
            files,
            active_file,
            lines,
        }
    }

    /// Read full UTF-8 content of a single validated log file for download.
    pub fn read_file_bytes(&self, filename: &str) -> Result<Vec<u8>> {
        if !is_safe_log_filename(filename) {
            return Err(OpenKkmError::InvalidRequest(
                "Некорректное имя файла лога".into(),
            ));
        }
        let Some(ref dir) = self.log_dir else {
            return Err(OpenKkmError::Storage("Каталог логов не настроен".into()));
        };
        let path = dir.join(filename);
        fs::read(&path).map_err(|e| {
            OpenKkmError::Storage(format!("Не удалось прочитать файл лога {filename}: {e}"))
        })
    }

    /// Open `<data_dir>/logs` in the OS file manager.
    pub fn open_folder(&self) -> Result<()> {
        let Some(ref dir) = self.log_dir else {
            return Err(OpenKkmError::Storage("Каталог логов не настроен".into()));
        };
        let _ = fs::create_dir_all(dir);
        #[cfg(windows)]
        {
            std::process::Command::new("explorer.exe")
                .arg(dir)
                .spawn()
                .map_err(|e| OpenKkmError::Storage(format!("Не удалось открыть Проводник: {e}")))?;
        }
        #[cfg(not(windows))]
        {
            let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
        }
        Ok(())
    }
}

type LogKey = (chrono::NaiveDate, u64);

fn log_key(name: &str) -> Option<LogKey> {
    let stem = name.strip_prefix("openkkm-")?.strip_suffix(".log")?;
    let (day, part) = stem.split_once('.').unwrap_or((stem, "0"));
    Some((
        chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?,
        part.parse().ok()?,
    ))
}

fn sorted_logs(dir: &Path) -> std::io::Result<Vec<(LogKey, PathBuf)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(key) = entry.file_name().to_str().and_then(log_key) {
            if entry.file_type()?.is_file() {
                files.push((key, entry.path()));
            }
        }
    }
    files.sort_by_key(|(key, _)| std::cmp::Reverse(*key));
    Ok(files)
}

fn prune_logs(files: Vec<(LogKey, PathBuf)>) -> std::io::Result<()> {
    for (_, path) in files.into_iter().skip(MAX_LOG_FILES) {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn is_safe_log_filename(name: &str) -> bool {
    !name.is_empty()
        && name.ends_with(".log")
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(':')
}

fn classify_command(cmd: &str) -> &'static str {
    match cmd {
        "RegisterCheck" | "GetDataCheck" | "DepositingCash" | "PaymentCash" | "OpenCashDrawer" => {
            "CHECK"
        }
        "OpenShift" | "CloseShift" | "XReport" | "ReportX" | "OfdReport" | "GetCounters"
        | "GetDataKKT" | "KkmRegOfd" | "RestartKKT" => "SHIFT",
        "PayByPaymentCard"
        | "ReturnPaymentByPaymentCard"
        | "CancelPaymentByPaymentCard"
        | "AuthorisationByPaymentCard"
        | "AuthConfirmationByPaymentCard"
        | "CancelAuthorisationByPaymentCard"
        | "EmergencyReversal"
        | "Settlement"
        | "TerminalReport"
        | "TransactionDetails"
        | "DeviceTest" => "CARD",
        "GetGoodCodeData" | "ValidationMarkingCode" => "MARKING",
        _ => "SYSTEM",
    }
}

fn sanitize_line(s: &str) -> String {
    s.replace(['\r', '\n', '\t'], " ").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indeterminate_outcome_is_labelled_in_audit_log() {
        let tmp = std::env::temp_dir().join(format!("openkkm_ind_{}", uuid::Uuid::new_v4()));
        let logger = AuditLogger::open(&tmp.to_string_lossy());
        let req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            id_command: Some("chk-ind".to_string()),
            ..CommandRequest::default()
        };
        let mut resp = CommandResponse::ok("RegisterCheck", "chk-ind", 1);
        resp.mark_indeterminate("связь с ККТ потеряна");
        logger.log_command("АТОЛ 55Ф", &req, &resp, 10);
        let all = logger.read_snapshot(None, "all", 10);
        let _ = fs::remove_dir_all(&tmp);
        assert!(
            all.lines.iter().any(|l| l.contains("INDETERMINATE")),
            "{:?}",
            all.lines
        );
    }

    #[cfg(unix)]
    #[test]
    fn audit_files_are_private() -> std::result::Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("openkkm-audit-perm-{}", uuid::Uuid::new_v4()));
        let logger = AuditLogger::open(&root.display().to_string());
        logger.log_system("INFO", "Кассир Иванов Иван");
        let dir = root.join("logs");
        let dir_mode = fs::metadata(&dir)?.permissions().mode() & 0o777;
        let mut modes = Vec::new();
        for entry in fs::read_dir(&dir)? {
            modes.push(entry?.metadata()?.permissions().mode() & 0o777);
        }
        fs::remove_dir_all(&root)?;
        assert_eq!(dir_mode, 0o700);
        assert!(
            !modes.is_empty() && modes.iter().all(|m| *m == 0o600),
            "{modes:?}"
        );
        Ok(())
    }

    #[test]
    fn numeric_rotation_and_write_recovery() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&root)?;
        let dir = root.join("logs");
        fs::write(&dir, "занято")?;
        let logger = AuditLogger::open(&root.to_string_lossy());
        logger.log_system("INFO", "проверка");
        assert!(logger.last_write_error());
        fs::remove_file(&dir)?;
        fs::create_dir(&dir)?;
        let day = Local::now().date_naive();
        for i in 1..=MAX_LOG_FILES {
            fs::File::create(dir.join(format!("openkkm-{day}.{i}.log")))?;
        }
        fs::File::create(dir.join(format!("openkkm-{day}.30.log")))?.set_len(MAX_LOG_FILE_BYTES)?;
        logger.log_system("INFO", "проверка");
        assert!(!logger.last_write_error());
        let snapshot = logger.read_snapshot(None, "", 10);
        assert_eq!(snapshot.files.len(), MAX_LOG_FILES);
        assert!(snapshot.files[0].name.ends_with(".31.log"));
        assert!(snapshot.files[21].name.ends_with(".10.log"));
        fs::remove_dir_all(root)
    }

    #[test]
    fn missing_poll_is_neutral_but_errors_are_preserved() {
        let tmp = std::env::temp_dir().join(format!("openkkm_poll_{}", uuid::Uuid::new_v4()));
        let logger = AuditLogger::open(&tmp.to_string_lossy());
        for (command, status) in [
            ("getrezult", ExecuteStatus::NotFound),
            ("GetRezult", ExecuteStatus::Error),
            ("XReport", ExecuteStatus::NotFound),
        ] {
            let req = CommandRequest {
                command: command.into(),
                ..Default::default()
            };
            let resp = CommandResponse::error(command, "id", 1, status, "Нет результата");
            logger.log_command("Сервер", &req, &resp, 0);
        }
        let system = logger.read_snapshot(None, "system", 50);
        assert_eq!(system.lines.len(), 1);
        assert!(system.lines[0].contains("[SYSTEM ] NOT_FOUND"));
        assert!(system.lines[0].contains("cmd=getrezult"));
        assert_eq!(logger.read_snapshot(None, "error", 50).lines.len(), 2);
        let _ = fs::remove_dir_all(tmp);
    }

    #[test]
    fn writes_filters_and_prunes_rotating_audit_logs() {
        let tmp = std::env::temp_dir().join(format!("openkkm_log_test_{}", uuid::Uuid::new_v4()));
        let logger = AuditLogger::open(&tmp.to_string_lossy());

        logger.log_system("INFO", "OpenKKM started");

        let req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            id_command: Some("chk-42".to_string()),
            type_check: Some(0),
            electronic_payment: Some(550.0),
            ..CommandRequest::default()
        };
        let mut ok_resp = CommandResponse::ok("RegisterCheck", "chk-42", 1);
        ok_resp.check_number = Some(17);
        logger.log_command("АТОЛ 55Ф", &req, &ok_resp, 245);

        let err_resp =
            CommandResponse::error("XReport", "x-1", 1, ExecuteStatus::Error, "Нет бумаги");
        let err_req = CommandRequest {
            command: "XReport".to_string(),
            num_device: 1,
            id_command: Some("x-1".to_string()),
            ..CommandRequest::default()
        };
        logger.log_command("АТОЛ 55Ф", &err_req, &err_resp, 120);

        let all = logger.read_snapshot(None, "all", 50);
        assert_eq!(all.files.len(), 1);
        assert_eq!(all.lines.len(), 3);

        let checks = logger.read_snapshot(None, "check", 50);
        assert_eq!(checks.lines.len(), 1);
        assert!(checks.lines[0].contains("card=550.00"));
        assert!(checks.lines[0].contains("check#=17"));

        let errors = logger.read_snapshot(None, "error", 50);
        assert_eq!(errors.lines.len(), 1);
        assert!(errors.lines[0].contains("Нет бумаги"));

        // Reject path traversal
        assert!(logger.read_file_bytes("../secret.log").is_err());
        let fname = all.files[0].name.clone();
        assert!(logger.read_file_bytes(&fname).is_ok());

        let _ = fs::remove_dir_all(&tmp);
    }
}
