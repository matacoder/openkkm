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

/// Sanitize arbitrary error text so no PII or commercial data ever leaves the cash desk:
/// - Redacts 9+ digit sequences (INN, FN numbers, PAN card numbers, RRN, phone numbers)
/// - Redacts email addresses
/// - Redacts IPv4 addresses
/// - Redacts OS user home paths (`C:\Users\...`, `/home/...`)
/// - Truncates to 300 characters
pub fn sanitize_error_message(raw: &str) -> String {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|tok| {
            let trimmed = tok.trim_matches(|c: char| matches!(c, ',' | ';' | ')' | '(' | '"' | '\''));
            if trimmed.contains('@') && trimmed.contains('.') {
                return "[EMAIL]".to_string();
            }
            if is_ipv4_like(trimmed) {
                return "[IP]".to_string();
            }
            if trimmed.contains(r"\Users\") || trimmed.contains("/Users/") || trimmed.contains("/home/") {
                return "[PATH]".to_string();
            }
            redact_long_digit_runs(tok)
        })
        .collect();

    let joined = tokens.join(" ");
    let truncated: String = joined.chars().take(300).collect();
    truncated
}

fn is_ipv4_like(s: &str) -> bool {
    let host = s.split(':').next().unwrap_or(s);
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.len() <= 3 && p.chars().all(|c| c.is_ascii_digit()))
}

fn redact_long_digit_runs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut digit_buf = String::new();

    for c in s.chars() {
        if c.is_ascii_digit() {
            digit_buf.push(c);
        } else {
            if digit_buf.len() >= 9 {
                out.push_str("[NUM]");
            } else {
                out.push_str(&digit_buf);
            }
            digit_buf.clear();
            out.push(c);
        }
    }
    if digit_buf.len() >= 9 {
        out.push_str("[NUM]");
    } else {
        out.push_str(&digit_buf);
    }
    out
}

/// Non-blocking, opt-out anonymous telemetry reporter.
/// Never blocks POS operations and silently drops events if the collector is unreachable.
#[derive(Clone)]
pub struct TelemetryReporter {
    enabled: Arc<AtomicBool>,
    send_heartbeat: bool,
    instance_id: String,
    endpoint: String,
    tx: mpsc::Sender<TelemetryEvent>,
}

impl TelemetryReporter {
    pub fn start(cfg: &TelemetryConfig) -> Self {
        let env_disabled = std::env::var("OPENKKM_TELEMETRY")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"));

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
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, flag: bool) {
        self.enabled.store(flag, Ordering::Relaxed);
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
            Some(command.to_string()),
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
