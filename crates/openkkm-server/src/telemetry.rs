use chrono::{DateTime, Utc};
use openkkm_core::config::TelemetryConfig;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// How often a running cash desk reports that it is alive (version + OS only, no PII).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Anonymous technical event payload sent to the OpenKKM telemetry collector.
/// Contains strictly non-PII diagnostic fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryEvent {
    pub instance_id: String,
    pub app_version: String,
    pub os: String,
    pub arch: String,
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sanitized_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    pub timestamp: DateTime<Utc>,
}

pub fn sanitize_command_name(cmd: &str) -> String {
    match cmd {
        "List"
        | "GetServerData"
        | "GetRezult"
        | "GetGoodCodeData"
        | "ValidationMarkingCode"
        | "OnOffUnut"
        | "CloseShiftWithSettlement"
        | "PrintSlip"
        | "PrintSbpQr"
        | "RegisterCheck"
        | "PrintDocument"
        | "OpenShift"
        | "CloseShift"
        | "XReport"
        | "ReportX"
        | "OfdReport"
        | "GetDataKKT"
        | "GetCounters"
        | "GetDataCheck"
        | "OpenCashDrawer"
        | "PrintOpenCashDrawer"
        | "DepositingCash"
        | "PaymentCash"
        | "CancelOpenedCheck"
        | "ClearCheck"
        | "GetLineLength"
        | "PrintLineLength"
        | "KkmRegOfd"
        | "RestartKKT"
        | "DeviceTest"
        | "GetWeight"
        | "GetDataWeight"
        | "ReadBarcode"
        | "GetBarcode"
        | "PrintSlipOnTerminal"
        | "PayByPaymentCard"
        | "ReturnPaymentByPaymentCard"
        | "CancelPaymentByPaymentCard"
        | "Settlement"
        | "TerminalReport"
        | "AuthorisationByPaymentCard"
        | "AuthConfirmationByPaymentCard"
        | "CancelAuthorisationByPaymentCard"
        | "DoAdditionalAction"
        | "EmergencyReversal"
        | "TransactionDetails"
        | "init"
        | "PlugAndPlay" => cmd.to_owned(),
        _ => "UnknownCommand".to_owned(),
    }
}

pub fn sanitize_error_message(raw: &str) -> String {
    redact_sensitive(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect()
}

fn ipv4_len(s: &str) -> Option<usize> {
    let mut len = 0;
    for i in 0..4 {
        if i > 0 {
            if s.as_bytes().get(len) != Some(&b'.') {
                return None;
            }
            len += 1;
        }
        let count = s[len..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .take(4)
            .count();
        if !(1..=3).contains(&count) {
            return None;
        }
        len += count;
    }
    Some(len)
}

fn name_len(s: &str) -> Option<usize> {
    let mut rest = s;
    let mut count = 0;
    loop {
        let next = rest.trim_start();
        if !matches!(next.chars().next(), Some('А'..='Я' | 'Ё')) {
            break;
        }
        let after = next.trim_start_matches(|c| matches!(c, 'А'..='я' | 'Ё' | 'ё' | '-'));
        if matches!(
            next[..next.len() - after.len()].to_lowercase().as_str(),
            "кассир" | "фио"
        ) {
            break;
        }
        rest = after;
        count += 1;
        if !rest.starts_with(char::is_whitespace) {
            break;
        }
    }
    if count < 3 {
        return None;
    }
    Some(s.len() - rest.len())
}

fn redact_sensitive(raw: &str) -> String {
    // Сначала убираем адрес целиком, даже если его части похожи на номера или имена.
    let mut input = String::new();
    let mut tail = raw;
    while let Some(at) = tail.find('@') {
        let start = tail[..at]
            .trim_end_matches(|c: char| !c.is_whitespace())
            .len();
        input.push_str(&tail[..start]);
        input.push_str("[EMAIL]");
        tail = tail[at..].trim_start_matches(|c: char| !c.is_whitespace());
    }
    input.push_str(tail);
    let mut rest = input.as_str();
    let mut out = String::new();
    while let Some(c) = rest.chars().next() {
        if let Some(prefix) = [r"\Users\", "/Users/", "/home/"].into_iter().find(|p| {
            rest.get(..p.len())
                .is_some_and(|v| v.eq_ignore_ascii_case(p))
        }) {
            let tail = &rest[prefix.len()..];
            // Имя профиля может содержать пробелы. Без разделителя скрываем остаток.
            rest = tail.find(['/', '\\']).map_or("", |i| {
                tail[i..].trim_start_matches(|ch: char| !ch.is_whitespace())
            });
            out.push_str("[PATH]");
            continue;
        }
        if c.is_alphabetic() {
            let word = rest.trim_start_matches(char::is_alphabetic);
            let len = rest.len() - word.len();
            if matches!(
                rest[..len].to_lowercase().as_str(),
                "cashiername" | "кассир" | "фио" | "client"
            ) {
                out.push_str("[NAME]");
                // Свободное поле может содержать кавычки, инициалы и составную фамилию.
                rest = word.find([';', '\n', '\r']).map_or("", |i| &word[i..]);
                continue;
            }
            if let Some(n) = name_len(rest) {
                out.push_str("[NAME]");
                rest = &rest[n..];
                continue;
            }
            out.push_str(&rest[..len]);
            rest = word;
            continue;
        }
        if c.is_ascii_digit() || c == '+' {
            if let Some(len) = ipv4_len(rest) {
                out.push_str("[IP]");
                rest = &rest[len..];
                continue;
            }
            let mut digits = 0;
            let mut end = 0;
            for (i, ch) in rest.char_indices() {
                if ch.is_ascii_digit() {
                    if i > end && digits > 0 && ipv4_len(&rest[i..]).is_some() {
                        break;
                    }
                    digits += 1;
                    end = i + 1;
                } else if !(ch.is_whitespace()
                    || matches!(ch, '-' | '(' | ')' | '‑' | '–')
                    || (i == 0 && ch == '+'))
                {
                    break;
                }
            }
            if digits >= 9 {
                out.push_str("[NUM]");
                rest = &rest[end..];
                continue;
            }
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Non-blocking, opt-out anonymous telemetry reporter.
/// Never blocks POS operations and silently drops events if the collector is unreachable.
#[derive(Clone)]
pub struct TelemetryReporter {
    enabled: Arc<AtomicBool>,
    env_disabled: bool,
    send_heartbeat: bool,
    instance_id: String,
    endpoint: String,
    tx: mpsc::Sender<TelemetryEvent>,
}

fn is_env_disabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

impl TelemetryReporter {
    pub fn start(cfg: &TelemetryConfig) -> Self {
        let env_disabled = std::env::var("OPENKKM_TELEMETRY")
            .as_deref()
            .is_ok_and(is_env_disabled);

        let initial_enabled = cfg.enabled && !env_disabled;
        let enabled = Arc::new(AtomicBool::new(initial_enabled));
        let instance_id = cfg
            .instance_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let endpoint = cfg.endpoint.clone();

        let (tx, mut rx) = mpsc::channel::<TelemetryEvent>(256);

        let enabled_worker = Arc::clone(&enabled);
        let endpoint_worker = endpoint.clone();
        tokio::spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .connect_timeout(Duration::from_secs(2))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());

            while let Some(ev) = rx.recv().await {
                if !enabled_worker.load(Ordering::Relaxed) || endpoint_worker.is_empty() {
                    continue;
                }
                if let Err(e) = client.post(&endpoint_worker).json(&ev).send().await {
                    tracing::debug!(error = %e, "Anonymous telemetry send skipped (collector unreachable)");
                }
            }
        });

        let reporter = Self {
            enabled,
            env_disabled,
            send_heartbeat: cfg.send_heartbeat,
            instance_id,
            endpoint,
            tx,
        };

        reporter.report_event("startup", None, None, None, None, None, None);
        reporter
    }

    /// Spawn a periodic anonymous heartbeat so the collector can tell which cash desks are alive right now.
    pub fn spawn_heartbeat(&self, mut shutdown_rx: watch::Receiver<bool>) {
        if !self.send_heartbeat {
            return;
        }
        let reporter = self.clone();
        tokio::spawn(async move {
            let interval = HEARTBEAT_INTERVAL;
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(interval) => {
                        reporter.report_event("heartbeat", None, None, None, None, None, None);
                    }
                }
            }
        });
    }

    pub fn is_enabled(&self) -> bool {
        !self.env_disabled && self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, flag: bool) {
        self.enabled
            .store(flag && !self.env_disabled, Ordering::Relaxed);
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    #[allow(clippy::too_many_arguments)]
    pub fn report_event(
        &self,
        event_type: &str,
        device_kind: Option<String>,
        command: Option<String>,
        error_category: Option<String>,
        error_code: Option<String>,
        raw_message: Option<&str>,
        latency_ms: Option<u64>,
    ) {
        if !self.is_enabled() {
            return;
        }
        let ev = TelemetryEvent {
            instance_id: self.instance_id.clone(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            event_type: event_type.to_string(),
            device_kind,
            command,
            error_category,
            error_code,
            sanitized_message: raw_message.map(sanitize_error_message),
            latency_ms,
            timestamp: Utc::now(),
        };
        let _ = self.tx.try_send(ev);
    }

    pub fn report_error(
        &self,
        device_kind: Option<String>,
        command: &str,
        error_category: &str,
        raw_error: &str,
        latency_ms: u64,
    ) {
        self.report_event(
            "error",
            device_kind,
            Some(sanitize_command_name(command)),
            Some(error_category.to_string()),
            None,
            Some(raw_error),
            Some(latency_ms),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_personal_data_before_truncation() {
        for value in [
            "4276 3800 1234 5678",
            "4276-3800-1234-5678",
            "1234567890123",
            "1234567890123456789",
            "7707083893",
            "123456789012",
            "123-456-789 01",
            "12345678901",
            "+7 (999) 123-45-67",
            "8 (999) 123-45-67",
            "+79991234567",
        ] {
            assert_eq!(sanitize_error_message(value), "[NUM]");
        }
        for value in [
            "host=10.1.2.3",
            "http://192.168.1.45:5555/api",
            "127.0.0.1:80",
        ] {
            assert!(sanitize_error_message(value).contains("[IP]"));
        }
        assert_eq!(
            sanitize_error_message("mail=ivan+test@example.ru"),
            "[EMAIL]"
        );
        for value in [r"C:\Users\Иван Петров\file.txt", "/home/Иван/data"] {
            let result = sanitize_error_message(value);
            assert!(
                result.contains("[PATH]") && !result.contains("Иван") && !result.contains("Петров")
            );
        }
        for value in [
            "CashierName=\"Иван Петров\"",
            "Кассир: Иван",
            "ФИО=Иван Петров",
            "Client: Ivan",
            "Иванов Иван Иванович",
            "Ошибка Иванов Иван Иванович",
        ] {
            assert_eq!(sanitize_error_message(value), "[NAME]");
        }
    }

    #[test]
    fn adjacent_number_and_address() {
        assert_eq!(
            sanitize_error_message("7707083893 192.168.10.1"),
            "[NUM] [IP]"
        );
    }

    #[test]
    fn command_allowlist() {
        assert_eq!(sanitize_command_name("RegisterCheck"), "RegisterCheck");
        assert_eq!(
            sanitize_command_name("RegisterCheck Иван"),
            "UnknownCommand"
        );
        assert_eq!(sanitize_command_name(""), "UnknownCommand");
    }

    #[test]
    fn environment_opt_out_cannot_be_overridden() {
        for value in ["0", "False", " off "] {
            assert!(is_env_disabled(value));
        }
        assert!(!is_env_disabled("1"));
        let (tx, mut rx) = mpsc::channel(1);
        let reporter = TelemetryReporter {
            enabled: Arc::new(AtomicBool::new(false)),
            env_disabled: true,
            send_heartbeat: false,
            instance_id: String::new(),
            endpoint: String::new(),
            tx,
        };
        reporter.set_enabled(true);
        assert!(!reporter.is_enabled());
        reporter.report_error(None, "List", "test", "test", 0);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn redacts_inn_pan_email_ip_and_user_paths() {
        let raw = "Ошибка подключения к 192.168.1.45:5555 для ИНН 7707083893, ФН 7380441003993185, клиент ivan@example.ru, файл C:\\Users\\admin\\check.json";
        let clean = sanitize_error_message(raw);
        assert!(!clean.contains("192.168.1.45"));
        assert!(!clean.contains("7707083893"));
        assert!(!clean.contains("7380441003993185"));
        assert!(!clean.contains("ivan@example.ru"));
        assert!(!clean.contains("admin"));
        assert!(clean.contains("[IP]"));
        assert!(clean.contains("[NUM]"));
        assert!(clean.contains("[EMAIL]"));
        assert!(clean.contains("[PATH]"));
    }
}
