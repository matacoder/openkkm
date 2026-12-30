#[path = "../../pan.rs"]
mod pan;
use crate::manager::DeviceManager;
pub use pan::mask_pan_only;
use std::sync::{OnceLock, RwLock, Weak};

use chrono::{DateTime, Utc};
use openkkm_core::config::TelemetryConfig;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

#[cfg(any(windows, test))]
fn decode_log(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    const HIGH: [char; 128] = [
        'Ђ', 'Ѓ', '‚', 'ѓ', '„', '…', '†', '‡', '€', '‰', 'Љ', '‹', 'Њ', 'Ќ', 'Ћ', 'Џ', 'ђ', '‘',
        '’', '“', '”', '•', '–', '—', '�', '™', 'љ', '›', 'њ', 'ќ', 'ћ', 'џ', '\u{a0}', 'Ў', 'ў',
        'Ј', '¤', 'Ґ', '¦', '§', 'Ё', '©', 'Є', '«', '¬', '\u{ad}', '®', 'Ї', '°', '±', 'І', 'і',
        'ґ', 'µ', '¶', '·', 'ё', '№', 'є', '»', 'ј', 'Ѕ', 'ѕ', 'ї', 'А', 'Б', 'В', 'Г', 'Д', 'Е',
        'Ж', 'З', 'И', 'Й', 'К', 'Л', 'М', 'Н', 'О', 'П', 'Р', 'С', 'Т', 'У', 'Ф', 'Х', 'Ц', 'Ч',
        'Ш', 'Щ', 'Ъ', 'Ы', 'Ь', 'Э', 'Ю', 'Я', 'а', 'б', 'в', 'г', 'д', 'е', 'ж', 'з', 'и', 'й',
        'к', 'л', 'м', 'н', 'о', 'п', 'р', 'с', 'т', 'у', 'ф', 'х', 'ц', 'ч', 'ш', 'щ', 'ъ', 'ы',
        'ь', 'э', 'ю', 'я',
    ];
    bytes
        .iter()
        .map(|&b| {
            if b < 128 {
                char::from(b)
            } else {
                HIGH[usize::from(b - 128)]
            }
        })
        .collect()
}

#[cfg(windows)]
pub fn read_recent_dualconnector_log(max_bytes: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let (_, path) = [
        r"C:\Program Files (x86)\INPAS\DualConnector",
        r"C:\Program Files\INPAS\DualConnector",
    ]
    .into_iter()
    .map(std::path::PathBuf::from)
    .flat_map(|dir| [dir.join("Log"), dir])
    .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
    .filter_map(|entry| {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.starts_with("dualconnector")
            || !name.ends_with(".log")
            || !entry.file_type().ok()?.is_file()
        {
            return None;
        }
        Some((entry.metadata().ok()?.modified().ok()?, entry.path()))
    })
    .max_by_key(|(time, _)| *time)?;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let offset = len.saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.take(len - offset).read_to_end(&mut bytes).ok()?;
    Some(mask_pan_only(&decode_log(&bytes)))
}

#[cfg(not(windows))]
pub fn read_recent_dualconnector_log(_: usize) -> Option<String> {
    None
}

fn limited(raw: &str, limit: usize) -> String {
    mask_pan_only(raw).chars().take(limit).collect()
}

/// Интервал отправки состояния кассы.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Обычное событие обезличено. Подробности передаются только при явном согласии.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryEvent {
    pub instance_id: String,
    pub app_version: String,
    pub os: String,
    pub arch: String,
    pub event_type: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub verbose: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_detail: Option<String>,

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
    /// Обезличенный диагностический снимок (только у `diag_snapshot`), см. [`crate::diag_snapshot`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diag: Option<Box<crate::diag_snapshot::DiagSnapshot>>,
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
        | "CreateSbpQr"
        | "GetSbpStatus"
        | "CancelSbpQr"
        | "PayBySbp"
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
        | "CancelCheck"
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
        | "HttpsServer"
        | "PlugAndPlay" => cmd.to_owned(),
        _ => "UnknownCommand".to_owned(),
    }
}

/// Тип события — только из белого списка.
pub fn sanitize_event_type(event_type: &str) -> String {
    match event_type {
        "startup" | "heartbeat" | "error" | "init_error" | "discovery" | "diag_snapshot"
        | "command_trace" | "full_diag" => event_type.to_owned(),
        _ => "other".to_owned(),
    }
}

/// Тип устройства — только известные значения `DeviceKind` и обобщённый `Acquiring`.
pub fn sanitize_device_kind(kind: &str) -> String {
    match kind {
        "Atol5" | "DreamkasPirit" | "ShtrihM" | "InpasSmartSale" | "SberbankPilot" | "Scale"
        | "BarcodeScanner" | "KktEmulator" | "GateEmulator" | "AtolOnline" | "Acquiring" => {
            kind.to_owned()
        }
        _ => "Other".to_owned(),
    }
}

/// Категория/код ошибки — короткий латинский идентификатор (`[A-Za-z0-9_.-]`, до 48
/// символов, не более 4 цифр подряд); всё остальное заменяется на `other`.
pub fn sanitize_identifier(value: &str) -> String {
    let ok = !value.is_empty()
        && value.len() <= 48
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && max_digit_run(value) <= 4;
    if ok {
        value.to_owned()
    } else {
        "other".to_owned()
    }
}

fn max_digit_run(s: &str) -> usize {
    let (mut best, mut cur) = (0, 0);
    for c in s.chars() {
        if c.is_ascii_digit() {
            cur += 1;
            best = best.max(cur);
        } else {
            cur = 0;
        }
    }
    best
}

/// Похоже ли слово на код маркировки / криптохвост: содержит GS (0x1D), начинается с
/// `01` + 14 цифр (GTIN) или это длинная (≥20) почти сплошь алфанумерическая строка с цифрами.
fn looks_like_marking_code(token: &str) -> bool {
    if token.contains('\u{1d}') {
        return true;
    }
    let t = token.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ';' | '.' | ':'));
    if t.starts_with("01") && t.len() >= 16 && t.as_bytes()[2..16].iter().all(u8::is_ascii_digit) {
        return true;
    }
    let len = t.chars().count();
    if len < 20 {
        return false;
    }
    let alnum = t.chars().filter(char::is_ascii_alphanumeric).count();
    let digits = t.chars().filter(char::is_ascii_digit).count();
    digits >= 3 && alnum * 10 >= len * 9
}

/// Сколько символов сообщения обезличивается: результат всё равно ограничен 300 символами,
/// а длинный вход (мегабайтный ответ устройства) не должен замедлять отправку телеметрии.
const SANITIZE_INPUT_LIMIT: usize = 2000;

/// Первые [`SANITIZE_INPUT_LIMIT`] символов и признак обрезки. При обрезке последнее
/// (возможно, неполное) слово отбрасывается: часть кода маркировки не распознаётся как код.
fn truncate_for_sanitize(raw: &str) -> (&str, bool) {
    match raw.char_indices().nth(SANITIZE_INPUT_LIMIT) {
        None => (raw, false),
        Some((end, _)) => {
            let head = &raw[..end];
            (
                head.rfind(char::is_whitespace).map_or("", |i| &head[..i]),
                true,
            )
        }
    }
}

/// Удалить коды маркировки и содержимое кавычек (значения полей, наименования товаров).
/// Один проход: для каждой открывающей кавычки ближайшая закрывающая берётся из заранее
/// посчитанной таблицы. `truncated` — вход обрезан: незакрытая кавычка могла закрываться
/// за границей обрезки, поэтому остаток после неё тоже скрывается.
fn redact_codes_and_quotes(raw: &str, truncated: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    for (i, token) in raw.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if looks_like_marking_code(token) {
            out.push_str("[CODE]");
        } else {
            out.push_str(token);
        }
    }
    // Закрывающие кавычки; открывающая → индекс своей закрывающей.
    const CLOSERS: [char; 4] = ['"', '»', '”', '“'];
    let closer_of = |c: char| match c {
        '"' => Some(0),
        '«' => Some(1),
        '“' => Some(2),
        '„' => Some(3),
        _ => None,
    };
    let chars: Vec<char> = out.chars().collect();
    // next[i][k] — позиция ближайшей закрывающей CLOSERS[k] не раньше i.
    let mut next = vec![[None::<usize>; 4]; chars.len() + 1];
    for (i, &c) in chars.iter().enumerate().rev() {
        let mut row = next[i + 1];
        for (k, &close) in CLOSERS.iter().enumerate() {
            if c == close {
                row[k] = Some(i);
            }
        }
        next[i] = row;
    }
    let mut result = String::with_capacity(out.len());
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        if let Some(k) = closer_of(c) {
            if let Some(end) = next[i + 1][k] {
                result.push_str("[TEXT]");
                i = end + 1;
                continue;
            }
            if truncated {
                result.push_str("[TEXT]");
                break;
            }
        }
        result.push(c);
        i += 1;
    }
    result
}

/// Агрессивная очистка свободного текста ошибки: остаётся только шаблон сообщения.
/// Вход сначала ограничивается [`SANITIZE_INPUT_LIMIT`] символами, затем обрабатывается
/// за линейное время.
pub fn sanitize_error_message(raw: &str) -> String {
    sanitize_free_text(raw, 300)
}

/// То же обезличивание, что у [`sanitize_error_message`], с другим пределом длины
/// результата (`max_chars`). Используется диагностическим архивом для строк журнала.
pub fn sanitize_free_text(raw: &str, max_chars: usize) -> String {
    let (head, truncated) = truncate_for_sanitize(raw);
    let head = redact_urls(head);
    redact_sensitive(&redact_codes_and_quotes(&head, truncated))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

/// Адреса вида `схема://…` целиком (до пробела) заменяются на `[URL]`: в пути и
/// параметрах бывают токены, логины и адреса.
pub fn redact_urls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find("://") {
        let before = &rest[..pos];
        let scheme_len = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            .count();
        let scheme_start = pos - scheme_len;
        let after = &rest[pos + 3..];
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        out.push_str(&rest[..scheme_start]);
        out.push_str("[URL]");
        rest = &after[end..];
    }
    out.push_str(rest);
    out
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

/// Длина слова вида «Заглавная + строчные» (кириллица или латиница), иначе `None`.
fn capitalized_word_len(s: &str) -> Option<usize> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !(first.is_uppercase() && (is_cyrillic(first) || first.is_ascii_alphabetic())) {
        return None;
    }
    let mut end = first.len_utf8();
    let mut lower = 0;
    let mut after_dash = false;
    for (i, c) in chars {
        let letter = is_cyrillic(c) || c.is_ascii_alphabetic();
        if letter && (c.is_lowercase() || after_dash) {
            lower += usize::from(c.is_lowercase());
            after_dash = false;
            end = i + c.len_utf8();
        } else if c == '-' && !after_dash {
            after_dash = true;
        } else {
            break;
        }
    }
    (lower >= 1).then_some(end)
}

fn is_cyrillic(c: char) -> bool {
    matches!(c, 'А'..='я' | 'Ё' | 'ё')
}

/// Два и более подряд идущих слова с заглавной буквы (ФИО, наименования) — `[NAME]`.
/// Аббревиатуры в верхнем регистре (ККТ, АТОЛ, TCP) не считаются.
fn name_len(s: &str) -> Option<usize> {
    let mut rest = s;
    let mut count = 0;
    let mut consumed = 0;
    loop {
        let trimmed = rest.trim_start_matches(' ');
        let skipped = rest.len() - trimmed.len();
        if count > 0 && skipped == 0 {
            break;
        }
        let Some(len) = capitalized_word_len(trimmed) else {
            break;
        };
        if matches!(trimmed[..len].to_lowercase().as_str(), "кассир" | "фио") {
            break;
        }
        consumed += skipped + len;
        rest = &trimmed[len..];
        count += 1;
    }
    (count >= 2).then_some(consumed)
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
            let run = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits >= 9 {
                out.push_str("[NUM]");
                rest = &rest[end..];
                continue;
            }
            if run >= 6 {
                out.push_str("[NUM]");
                rest = &rest[run..];
                continue;
            }
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Отправляет события в фоне. Расширенная диагностика включается отдельно.
#[derive(Clone)]
pub struct TelemetryReporter {
    enabled: Arc<AtomicBool>,
    verbose: Arc<AtomicBool>,
    diagnostic_label: Arc<RwLock<String>>,
    manager: Arc<OnceLock<Weak<DeviceManager>>>,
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

#[cfg(test)]
fn local_test_endpoint(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
    })
}

impl TelemetryReporter {
    pub fn start(cfg: &TelemetryConfig) -> Self {
        let reporter = Self::new(cfg);
        reporter.report_event("startup", None, None, None, None, None, None);
        reporter
    }

    pub(crate) fn new(cfg: &TelemetryConfig) -> Self {
        let env_disabled = std::env::var("OPENKKM_TELEMETRY")
            .as_deref()
            .is_ok_and(is_env_disabled);

        // В тестах разрешаем только локальный приёмник, даже после включения через API.
        #[cfg(test)]
        let env_disabled = env_disabled || !local_test_endpoint(&cfg.endpoint);

        let initial_enabled = cfg.enabled && !env_disabled;
        let enabled = Arc::new(AtomicBool::new(initial_enabled));
        let instance_id = cfg
            .instance_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let endpoint = cfg.endpoint.clone();

        let (tx, mut rx) = mpsc::channel::<TelemetryEvent>(256);

        let verbose = Arc::new(AtomicBool::new(cfg.verbose_diagnostics));
        let verbose_worker = Arc::clone(&verbose);
        let enabled_worker = Arc::clone(&enabled);
        let endpoint_worker = endpoint.clone();
        tokio::spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .connect_timeout(Duration::from_secs(2))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());

            while let Some(mut ev) = rx.recv().await {
                if ev.verbose
                    && ev.event_type != "full_diag"
                    && !verbose_worker.load(Ordering::Acquire)
                {
                    continue;
                }
                if ev.verbose
                    && matches!(ev.event_type.as_str(), "error" | "init_error")
                    && matches!(
                        ev.device_kind.as_deref(),
                        Some("InpasSmartSale" | "Acquiring")
                    )
                {
                    if let Ok(Some(log)) =
                        tokio::task::spawn_blocking(|| read_recent_dualconnector_log(4096)).await
                    {
                        let detail = ev.raw_detail.get_or_insert_default();
                        detail.push_str("\nDualConnector.log\n");
                        detail.push_str(&log);
                        *detail = detail.chars().take(12_000).collect();
                    }
                }
                if !enabled_worker.load(Ordering::Relaxed)
                    || endpoint_worker.is_empty()
                    || (ev.verbose
                        && ev.event_type != "full_diag"
                        && !verbose_worker.load(Ordering::Acquire))
                {
                    continue;
                }
                if let Err(e) = client.post(&endpoint_worker).json(&ev).send().await {
                    tracing::debug!(error = %e, "Сервер телеметрии недоступен");
                }
            }
        });

        Self {
            enabled,
            verbose,
            diagnostic_label: Arc::new(RwLock::new(cfg.diagnostic_label.clone())),
            manager: Arc::default(),
            env_disabled,
            send_heartbeat: cfg.send_heartbeat,
            instance_id,
            endpoint,
            tx,
        }
    }

    /// Периодическое сообщение о доступности кассы.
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

    pub(crate) fn attach_manager(&self, manager: Weak<DeviceManager>) {
        let _ = self.manager.set(manager);
        self.report_event("startup", None, None, None, None, None, None);
    }

    pub fn is_verbose(&self) -> bool {
        self.verbose.load(Ordering::Acquire)
    }
    pub fn set_verbose(&self, value: bool) {
        self.verbose.store(value, Ordering::Release);
    }
    pub fn diagnostic_label(&self) -> String {
        self.diagnostic_label
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn set_diagnostic_label(&self, label: String) {
        *self
            .diagnostic_label
            .write()
            .unwrap_or_else(|e| e.into_inner()) = label;
    }
    pub(crate) fn effective_label(&self) -> Option<String> {
        std::iter::once(self.diagnostic_label())
            .chain(
                ["COMPUTERNAME", "HOSTNAME"]
                    .into_iter()
                    .filter_map(|key| std::env::var(key).ok()),
            )
            .find(|label| !label.trim().is_empty())
            .map(|s| limited(s.trim(), 120))
    }

    pub fn record_verbose_command(
        &self,
        device_kind: &str,
        command: &str,
        latency_ms: u64,
        summary: &str,
        raw_detail: String,
    ) {
        if !self.is_enabled() || !self.is_verbose() {
            return;
        }
        if let Some(mut ev) = self.build_event(
            "command_trace",
            Some(device_kind.into()),
            Some(command.into()),
            None,
            None,
            Some(summary),
            Some(latency_ms),
        ) {
            ev.verbose = true;
            ev.diagnostic_label = self.effective_label();
            ev.raw_detail = Some(limited(&raw_detail, 12_000));
            let _ = self.tx.try_send(ev);
        }
    }

    pub fn record_full_diag(&self, detail: String) -> bool {
        let Some(mut ev) = self.build_event("full_diag", None, None, None, None, None, None) else {
            return false;
        };
        ev.verbose = true;
        ev.diagnostic_label = self.effective_label();
        ev.raw_detail = Some(limited(&detail, 14_000));
        self.tx.try_send(ev).is_ok()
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
        if let Some(ev) = self.build_event(
            event_type,
            device_kind,
            command,
            error_category,
            error_code,
            raw_message,
            latency_ms,
        ) {
            let _ = self.tx.try_send(ev);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_event(
        &self,
        event_type: &str,
        device_kind: Option<String>,
        command: Option<String>,
        error_category: Option<String>,
        error_code: Option<String>,
        raw_message: Option<&str>,
        latency_ms: Option<u64>,
    ) -> Option<TelemetryEvent> {
        if !self.is_enabled() {
            return None;
        }
        let verbose = self.is_verbose()
            && matches!(event_type, "error" | "init_error" | "startup" | "heartbeat");
        let raw_detail = if !verbose {
            None
        } else if matches!(event_type, "startup" | "heartbeat") {
            self.manager
                .get()
                .and_then(Weak::upgrade)
                .map(|mgr| limited(&mgr.device_diagnostics(false), 12_000))
        } else {
            raw_message.map(|raw| limited(raw, 12_000))
        };
        Some(TelemetryEvent {
            verbose,
            diagnostic_label: verbose.then(|| self.effective_label()).flatten(),
            raw_detail,
            instance_id: self.instance_id.clone(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            event_type: sanitize_event_type(event_type),
            device_kind: device_kind.as_deref().map(sanitize_device_kind),
            command: command.as_deref().map(sanitize_command_name),
            error_category: error_category.as_deref().map(sanitize_identifier),
            error_code: error_code.as_deref().map(sanitize_identifier),
            sanitized_message: raw_message.map(sanitize_error_message),
            latency_ms,
            diag: None,
            timestamp: Utc::now(),
        })
    }

    /// Событие `diag_snapshot` с обезличенным снимком (только при включённой телеметрии).
    /// Свободного текста ошибки в событии нет: он мог содержать адрес с токеном и другие
    /// данные, которые не распознаёт очистка; этап и код ошибки передаются в снимке.
    pub fn report_diag(
        &self,
        device_kind: &str,
        command: Option<&str>,
        snapshot: crate::diag_snapshot::DiagSnapshot,
    ) {
        let error_code = snapshot.exchange_code.map(|c| c.to_string());
        let Some(mut ev) = self.build_event(
            "diag_snapshot",
            Some(device_kind.to_string()),
            command.map(str::to_string),
            Some(snapshot.failure.as_str().to_string()),
            error_code,
            None,
            None,
        ) else {
            return;
        };
        ev.diag = Some(Box::new(snapshot));
        let _ = self.tx.try_send(ev);
    }

    #[cfg(test)]
    fn for_tests(tx: mpsc::Sender<TelemetryEvent>) -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(true)),
            verbose: Arc::default(),
            diagnostic_label: Arc::default(),
            manager: Arc::default(),
            env_disabled: false,
            send_heartbeat: false,
            instance_id: "test".into(),
            endpoint: String::new(),
            tx,
        }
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
    fn test_endpoints_are_local() {
        assert!(local_test_endpoint("http://127.0.0.1:1234/events"));
        assert!(local_test_endpoint("http://localhost:1234"));
        assert!(!local_test_endpoint("https://openkkm.ru/api/v1/events"));
        assert!(!local_test_endpoint("http://localhost.example.org"));
        assert!(!local_test_endpoint("http://localhost@openkkm.ru"));
    }

    #[test]
    fn verbose_is_opt_in() -> Result<(), Box<dyn std::error::Error>> {
        let (tx, mut rx) = mpsc::channel(4);
        let reporter = TelemetryReporter::for_tests(tx);
        reporter.set_diagnostic_label("Тверь".into());
        reporter.record_verbose_command("Other", "List", 1, "Тест", "Слип".into());
        reporter.report_error(None, "List", "test", "ER3", 1);
        let json = serde_json::to_value(rx.try_recv()?)?;
        assert_eq!(json["event_type"], "error");
        for key in ["verbose", "diagnostic_label", "raw_detail"] {
            assert!(json.get(key).is_none());
        }
        reporter.set_verbose(true);
        reporter.report_error(None, "List", "test", "ER3 4276111122223333", 1);
        let event = rx.try_recv()?;
        assert!(event.verbose);
        assert_eq!(event.diagnostic_label.as_deref(), Some("Тверь"));
        assert_eq!(event.raw_detail.as_deref(), Some("ER3 ****3333"));
        reporter.set_verbose(false);
        assert!(reporter.record_full_diag("я".repeat(15000)));
        assert_eq!(
            rx.try_recv()?
                .raw_detail
                .unwrap_or_default()
                .chars()
                .count(),
            14000
        );
        reporter.set_enabled(false);
        assert!(!reporter.record_full_diag("Снимок".into()));
        Ok(())
    }

    #[test]
    fn diagnostics_mask_only_pan() {
        assert_eq!(
            mask_pan_only("RRN ССЫЛКА: 636384025553\nКарта 4276 1111 2222 3333"),
            "RRN ССЫЛКА: 636384025553\nКарта ****3333"
        );
        for len in 13..=19 {
            let pan = &"4276111122223333444"[..len];
            for sep in ["", " ", "-"] {
                let formatted = format!("4276{sep}1111{sep}2222{sep}{}", &pan[12..]);
                assert_eq!(
                    mask_pan_only(&formatted),
                    format!("****{}", &pan[len - 4..])
                );
            }
        }
        let text = "RRN 123456789012 TID 12345678 ER3 СВЕРКА ИТОГОВ ИНН 1234567890 сумма 123.45";
        assert_eq!(
            mask_pan_only(&format!("{text} карта 4276 1111 2222 3333")),
            format!("{text} карта ****3333")
        );
        assert_eq!(
            mask_pan_only("4276111122223333, 4276-1111-2222-3333-444"),
            "****3333, ****3444"
        );
        assert_eq!(decode_log(&[0xd2, 0xe2, 0xe5, 0xf0, 0xfc]), "Тверь");
        assert_eq!(decode_log("Касса".as_bytes()), "Касса");
        assert_eq!(mask_pan_only("ER3 4276 1111 2222 3333"), "ER3 ****3333");
        assert_eq!(
            mask_pan_only("123456789012 4276 1111 2222 3333 100.00"),
            "123456789012 ****3333 100.00"
        );
        assert_eq!(
            mask_pan_only("12345678901234567890"),
            "12345678901234567890"
        );
    }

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
        for value in ["host=10.1.2.3", "127.0.0.1:80"] {
            assert!(sanitize_error_message(value).contains("[IP]"));
        }
        // Адрес со схемой удаляется целиком.
        assert_eq!(
            sanitize_error_message("http://192.168.1.45:5555/api"),
            "[URL]"
        );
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
    fn strips_digit_runs_of_six_or_more() {
        assert_eq!(
            sanitize_error_message("чек 123456 не найден"),
            "чек [NUM] не найден"
        );
        assert_eq!(
            sanitize_error_message("код 1234 таймаут 3000 мс"),
            "код 1234 таймаут 3000 мс"
        );
    }

    #[test]
    fn strips_marking_codes() {
        for raw in [
            "КМ 0104603934000793215?ab!c\u{1d}91EE06\u{1d}92abc отклонён",
            "КМ 010460393400079321abcdefg отклонён",
            "КМ 4650075420153BFVa5iiDw9BkV7p3zXW отклонён",
        ] {
            let clean = sanitize_error_message(raw);
            assert_eq!(clean, "КМ [CODE] отклонён", "{raw}");
        }
    }

    #[test]
    fn strips_capitalized_name_sequences() {
        for raw in [
            "оператор Петров Иван не авторизован",
            "оператор John Smith не авторизован",
            "оператор Петров-Водкин Кузьма не авторизован",
        ] {
            assert_eq!(
                sanitize_error_message(raw),
                "оператор [NAME] не авторизован",
                "{raw}"
            );
        }
        // Одно слово с заглавной и аббревиатуры остаются.
        assert_eq!(
            sanitize_error_message("Нет связи с ККТ АТОЛ по TCP"),
            "Нет связи с ККТ АТОЛ по TCP"
        );
    }

    #[test]
    fn strips_quoted_free_text() {
        assert_eq!(
            sanitize_error_message("товар \"Молоко Простоквашино\" не найден"),
            "товар [TEXT] не найден"
        );
        assert_eq!(
            sanitize_error_message("поле «Адрес покупателя» пусто"),
            "поле [TEXT] пусто"
        );
    }

    #[test]
    fn strips_email_phone_inn() {
        assert_eq!(
            sanitize_error_message("e-mail a.b@c.ru неверен"),
            "e-mail [EMAIL] неверен"
        );
        assert_eq!(
            sanitize_error_message("тел. +7 912 345-67-89"),
            "тел. [NUM]"
        );
        assert_eq!(
            sanitize_error_message("ИНН 500100732259 неверен"),
            "ИНН [NUM] неверен"
        );
        assert_eq!(sanitize_error_message("ИНН 7707083893"), "ИНН [NUM]");
    }

    #[test]
    fn keeps_error_template() {
        let raw = "Ошибка 0x0E: таймаут ответа ККТ (3000 мс), повтор 2/3";
        assert_eq!(sanitize_error_message(raw), raw);
    }

    #[test]
    fn structured_fields_are_allowlisted() {
        assert_eq!(sanitize_event_type("heartbeat"), "heartbeat");
        assert_eq!(sanitize_event_type("Иван"), "other");
        assert_eq!(sanitize_device_kind("Atol5"), "Atol5");
        assert_eq!(sanitize_device_kind("АТОЛ 30Ф №00106107"), "Other");
        assert_eq!(sanitize_identifier("device_command"), "device_command");
        assert_eq!(sanitize_identifier("ошибка"), "other");
        assert_eq!(sanitize_identifier("inn_7707083893"), "other");
        assert_eq!(sanitize_identifier(""), "other");
    }

    #[test]
    fn report_event_applies_allowlist_to_every_field() -> Result<(), Box<dyn std::error::Error>> {
        let (tx, mut rx) = mpsc::channel(4);
        let reporter = TelemetryReporter::for_tests(tx);
        reporter.report_event(
            "custom Иван",
            Some("ФР Иванова".into()),
            Some("RegisterCheck ИНН 7707083893".into()),
            Some("cat ivan@example.ru".into()),
            Some("123456789".into()),
            Some("Кассир Петров Пётр: ошибка"),
            Some(5),
        );
        let ev = rx.try_recv()?;
        assert_eq!(ev.event_type, "other");
        assert_eq!(ev.device_kind.as_deref(), Some("Other"));
        assert_eq!(ev.command.as_deref(), Some("UnknownCommand"));
        assert_eq!(ev.error_category.as_deref(), Some("other"));
        assert_eq!(ev.error_code.as_deref(), Some("other"));
        let json = serde_json::to_string(&ev)?;
        for leak in ["Иван", "7707083893", "ivan@", "Петров", "123456789"] {
            assert!(!json.contains(leak), "утечка {leak}: {json}");
        }
        Ok(())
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
            verbose: Arc::default(),
            diagnostic_label: Arc::default(),
            manager: Arc::default(),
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

    /// Ревью: обезличивание было квадратичным (копирование остатка строки на каждую
    /// открывающую кавычку), ограничение 300 символов применялось в конце. Мегабайт
    /// незакрытых кавычек теперь обрабатывается мгновенно: вход обрезается до 2000 символов,
    /// кавычки разбираются за один проход. Запас по времени большой (старый код на таком
    /// входе работает часами), поэтому проверка не зависит от загрузки машины.
    #[test]
    fn sanitize_is_fast_on_megabyte_of_quotes() {
        let inputs = [
            "«".repeat(1 << 20),
            "\" ".repeat(1 << 19),
            format!("ошибка {}", "„x “ ".repeat(1 << 18)),
        ];
        for input in inputs {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let out = sanitize_error_message(&input);
                let _ = tx.send((started.elapsed(), out));
            });
            let res = rx.recv_timeout(std::time::Duration::from_secs(5));
            assert!(res.is_ok(), "обезличивание 1 МБ не завершилось за 5 с");
            if let Ok((elapsed, out)) = res {
                assert!(
                    elapsed < std::time::Duration::from_secs(1),
                    "обезличивание 1 МБ заняло {elapsed:?}"
                );
                assert!(out.chars().count() <= 300);
            }
        }
    }

    /// Обрезка входа не раскрывает содержимое кавычек, закрывающихся за её границей, и
    /// неполный последний токен (часть кода маркировки).
    #[test]
    fn truncated_input_hides_unclosed_quote_and_partial_token() {
        let tail = "Иванов Иван секрет";
        let raw = format!("товар «{tail}{}» не найден", " x".repeat(3000));
        let out = sanitize_error_message(&raw);
        assert_eq!(out, "товар [TEXT]");
        let raw = format!("{}010460406000590021N4N57RTCBUZTQ", "a ".repeat(999));
        let out = sanitize_error_message(&raw);
        assert!(!out.contains("0104604"), "{out}");
        // Короткие сообщения обрабатываются как раньше.
        assert_eq!(
            sanitize_error_message("поле \"а\" и «б» и „в“ и “г” пусто, \"незакрыто"),
            "поле [TEXT] и [TEXT] и [TEXT] и [TEXT] пусто, \"незакрыто"
        );
    }

    #[test]
    fn diag_snapshot_event_carries_typed_snapshot() -> Result<(), Box<dyn std::error::Error>> {
        use crate::diag_snapshot::{DiagSnapshot, DiagTrigger, FailureCategory, TransportKind};
        assert_eq!(sanitize_event_type("diag_snapshot"), "diag_snapshot");
        let (tx, mut rx) = mpsc::channel(4);
        let reporter = TelemetryReporter::for_tests(tx);
        let snap = DiagSnapshot {
            schema: 1,
            trigger: DiagTrigger::RepeatedFailures,
            device_kind: "InpasSmartSale".into(),
            transport: TransportKind::DcDll,
            failure: FailureCategory::Protocol,
            consecutive_failures: 2,
            driver_stage: Some("exchange".into()),
            exchange_code: Some(13),
            dc_dll: None,
            dc_service: None,
            com_port: None,
            conflicts: Vec::new(),
            failing_checks: Vec::new(),
            app_version: "0.0.0".into(),
            os: "windows".into(),
            os_version: None,
            arch: "x86_64".into(),
        };
        reporter.report_diag("InpasSmartSale", Some("Settlement"), snap.clone());
        let ev = rx.try_recv()?;
        assert_eq!(ev.event_type, "diag_snapshot");
        assert_eq!(ev.error_category.as_deref(), Some("protocol"));
        assert_eq!(ev.error_code.as_deref(), Some("13"));
        assert_eq!(ev.diag.as_deref(), Some(&snap));
        let json = serde_json::to_string(&ev)?;
        // Свободного текста ошибки в снимке нет.
        assert_eq!(ev.sanitized_message, None);
        assert!(!json.contains("sanitized_message"));
        assert!(json.contains("\"diag\":{"));
        // Обычные события поле diag не содержат.
        reporter.report_error(None, "List", "test", "x", 0);
        let plain = serde_json::to_string(&rx.try_recv()?)?;
        assert!(!plain.contains("diag"));
        // Выключенная телеметрия — снимок не отправляется.
        reporter.set_enabled(false);
        reporter.report_diag("InpasSmartSale", None, snap);
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    /// Ревью: адрес DualConnector HTTP с токеном попадал в текст ошибки телеметрии целиком.
    #[test]
    fn urls_are_removed_entirely() {
        for raw in [
            "Ошибка транспорта (https://gateway.example/dc?token=SecretKey): нет связи",
            "нет связи с https://gateway.example/dc?token=SecretKey",
            "url=http://user:pass@10.0.0.5:9015/path?k=SecretKey отказ",
            "ftp://files.example/SecretKey",
            "(wss://ws.example/SecretKey)",
        ] {
            let clean = sanitize_error_message(raw);
            assert!(clean.contains("[URL]"), "{raw} → {clean}");
            for leak in [
                "SecretKey",
                "gateway",
                "token",
                "user:pass",
                "10.0.0.5",
                "example",
            ] {
                assert!(!clean.contains(leak), "{leak} в {clean}");
            }
        }
        assert_eq!(
            sanitize_error_message(
                "Ошибка транспорта (https://gateway.example/dc?token=SecretKey): нет связи"
            ),
            "Ошибка транспорта ([URL] нет связи"
        );
        assert_eq!(redact_urls("без адреса"), "без адреса");
        assert_eq!(redact_urls("a://b c://d e"), "[URL] [URL] e");
    }
}
