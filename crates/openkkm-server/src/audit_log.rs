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
use std::sync::Mutex;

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
pub struct AuditLogger {
    log_dir: Option<PathBuf>,
    lock: Mutex<()>,
}

impl AuditLogger {
    /// Open or create `<data_dir>/logs/`. When `data_dir` is empty (e.g. unit tests),
    /// operates in memoryless no-op mode.
    pub fn open(data_dir: &str) -> Self {
        let log_dir = if data_dir.trim().is_empty() {
            None
        } else {
            let dir = PathBuf::from(data_dir).join("logs");
            let _ = fs::create_dir_all(&dir);
            Some(dir)
        };
        let logger = Self {
            log_dir,
            lock: Mutex::new(()),
        };
        logger.prune_old_files();
        logger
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
        let is_err = !matches!(resp.status, ExecuteStatus::Ok | ExecuteStatus::AlreadyDone | ExecuteStatus::Run);
        let category = if is_err {
            "ERROR"
        } else {
            classify_command(&req.command)
        };
        let status_label = match resp.status {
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
        let Ok(_guard) = self.lock.lock() else {
            return;
        };
        let _ = fs::create_dir_all(dir);
        let now = Local::now();
        let date_str = now.format("%Y-%m-%d").to_string();
        let ts = now.format("%Y-%m-%d %H:%M:%S%.3f");
        let path = self.pick_writable_file(dir, &date_str);

        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(file, "{ts} [{category:<7}] {level:<6} {details}");
        }
    }

    fn pick_writable_file(&self, dir: &Path, date_str: &str) -> PathBuf {
        let base = dir.join(format!("openkkm-{date_str}.log"));
        if !base.exists() {
            // New day file — prune old files beyond retention cap
            self.prune_old_files_locked(dir);
            return base;
        }
        if let Ok(meta) = fs::metadata(&base) {
            if meta.len() < MAX_LOG_FILE_BYTES {
                return base;
            }
        }
        for idx in 1..=99u32 {
            let candidate = dir.join(format!("openkkm-{date_str}.{idx}.log"));
            if !candidate.exists() {
                self.prune_old_files_locked(dir);
                return candidate;
            }
            if let Ok(meta) = fs::metadata(&candidate) {
                if meta.len() < MAX_LOG_FILE_BYTES {
                    return candidate;
                }
            }
        }
        base
    }

    fn prune_old_files(&self) {
        let Some(ref dir) = self.log_dir else {
            return;
        };
        let Ok(_guard) = self.lock.lock() else {
            return;
        };
        self.prune_old_files_locked(dir);
    }

    fn prune_old_files_locked(&self, dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("openkkm-") && n.ends_with(".log"))
            })
            .collect();
        // Lexicographical descending puts newest YYYY-MM-DD(.N) first
        files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
        for old in files.into_iter().skip(MAX_LOG_FILES) {
            let _ = fs::remove_file(old);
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
                if !name.ends_with(".log") {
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
        files.sort_by(|a, b| b.name.cmp(&a.name));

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
            return Err(OpenKkmError::InvalidRequest("Некорректное имя файла лога".into()));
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

        let err_resp = CommandResponse::error("XReport", "x-1", 1, ExecuteStatus::Error, "Нет бумаги");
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
