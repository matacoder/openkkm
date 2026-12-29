//! INPAS DualConnector 2.0 (`DC Service` / `DCProxy`) HTTP XML client.
//!
//! Official INPAS DualConnector 2.0 exposes a local HTTP XML gateway (default `http://127.0.0.1:9015`,
//! configured via `SERVERPORT` in `connector.xml`). When a PAX / Verifone terminal is connected only
//! via USB/COM and proxies banking host traffic through the PC (`DC Service` / `DCProxy`), OpenKKM
//! speaks the official DualConnector 2.0 SA XML protocol directly to that service so:
//! - `DC Service` retains exclusive ownership of the COM port and handles bank-host / TMS / SBP routing;
//! - OpenKKM reuses the exact same SA TLV tags, status validation, slip sanitization and `UniversalID`.

use crate::protocol::SmartSaleMessage;
use encoding_rs::WINDOWS_1251;
// Расшифровка кодов DualConnector (таблица ошибок DualConnector SDK) и порядок действий
// кассира — общие для HTTP-шлюза и `DualConnector.dll`.
use openkkm_core::acquiring_actions::{self as actions, dualconnector_error_desc};
use openkkm_core::{OpenKkmError, Result};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Default local HTTP port of INPAS DualConnector 2.0 (`DC Service`, `SERVERPORT` in `connector.xml`).
pub const DEFAULT_DUALCONNECTOR_PORT: u16 = 9015;

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Probe well-known INPAS DualConnector `connector.xml` locations (and env overrides)
/// to determine the configured `SERVERPORT` (defaults to `9015`).
pub fn detect_local_dualconnector_port() -> u16 {
    if let Ok(port_str) = std::env::var("OPENKKM_DUALCONNECTOR_PORT") {
        if let Ok(port) = port_str.trim().parse::<u16>() {
            if port > 0 {
                return port;
            }
        }
    }

    let candidates = [
        r"C:\Program Files (x86)\INPAS\DualConnector\Service\config\connector.xml",
        r"C:\Program Files\INPAS\DualConnector\Service\config\connector.xml",
        r"C:\INPAS\DualConnector\Service\config\connector.xml",
        r"C:\Program Files (x86)\INPAS\DualConnector\connector.xml",
        r"C:\Program Files\INPAS\DualConnector\connector.xml",
        "/opt/inpas/dualconnector/config/connector.xml",
        "/etc/inpas/connector.xml",
    ];

    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(Path::new(path)) {
            if let Some(port) = parse_connector_xml_port(&raw) {
                return port;
            }
        }
    }

    DEFAULT_DUALCONNECTOR_PORT
}

/// Extract `<SERVERPORT>9015</SERVERPORT>` (case-insensitive) from `connector.xml`.
pub fn parse_connector_xml_port(xml: &str) -> Option<u16> {
    let lower = xml.to_ascii_lowercase();
    let start_tag = "<serverport>";
    let end_tag = "</serverport>";
    let s = lower.find(start_tag)? + start_tag.len();
    let e = lower[s..].find(end_tag)? + s;
    let port = xml[s..e].trim().parse::<u16>().ok()?;
    (port > 0).then_some(port)
}

/// Fast local TCP probe to verify whether INPAS DualConnector 2.0 (`DC Service`) is listening.
pub fn is_local_dualconnector_listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok()
}

/// Parse `host:port` out of an HTTP/HTTPS URL for fast TCP reachability probing.
fn extract_host_port(url: &str) -> Option<(String, u16)> {
    let stripped = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))?;
    let is_https = url.trim().starts_with("https://");
    let authority = stripped.split('/').next()?;
    let host_port = authority.rsplit('@').next()?;
    if let Some((h, p)) = host_port.rsplit_once(':') {
        let port = p.parse::<u16>().ok()?;
        Some((h.trim_matches(['[', ']']).to_string(), port))
    } else {
        Some((
            host_port.trim_matches(['[', ']']).to_string(),
            if is_https { 443 } else { 80 },
        ))
    }
}

/// Escape special XML characters in a text value.
fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Unescape XML character entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, `&#10;`, `&#x0A;`).
fn xml_unescape(input: &str) -> String {
    let trimmed = input
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(input);

    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        let mut entity = String::new();
        let mut closed = false;
        while let Some(&nc) = chars.peek() {
            let _ = chars.next();
            if nc == ';' {
                closed = true;
                break;
            }
            if entity.len() > 12 {
                break;
            }
            entity.push(nc);
        }
        if !closed {
            out.push('&');
            out.push_str(&entity);
            continue;
        }
        match entity.as_str() {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            s if s.starts_with("#x") || s.starts_with("#X") => {
                if let Some(ch) = u32::from_str_radix(&s[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                {
                    out.push(ch);
                }
            }
            s if s.starts_with('#') => {
                if let Some(ch) = s[1..].parse::<u32>().ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            other => {
                out.push('&');
                out.push_str(other);
                out.push(';');
            }
        }
    }
    out
}

/// Serialize a `SmartSaleMessage` into the official DualConnector 2.0 XML `<request>` body.
pub fn build_xml_request(msg: &SmartSaleMessage, timeout_secs: u64, session_id: &str) -> String {
    let mut xml = String::with_capacity(512);
    xml.push_str("<?xml version=\"1.0\" encoding=\"windows-1251\"?>\n<request>\n");
    for &tag in msg.fields.keys() {
        if let Some(val) = msg.get_str(tag) {
            // DualConnector 2.0 XML uses zero-padded 2-digit IDs for tags 0..9 (e.g. id="00", id="04")
            let id_str = if tag < 10 {
                format!("{tag:02}")
            } else {
                tag.to_string()
            };
            xml.push_str("  <field id=\"");
            xml.push_str(&id_str);
            xml.push_str("\">");
            xml.push_str(&xml_escape(&val));
            xml.push_str("</field>\n");
        }
    }
    let eff_timeout = timeout_secs.clamp(5, 300);
    xml.push_str(&format!("  <timeout>{eff_timeout}</timeout>\n"));
    xml.push_str(&format!(
        "  <sessionID>{}</sessionID>\n",
        xml_escape(session_id)
    ));
    xml.push_str("</request>\n");
    xml
}

/// Decode DualConnector HTTP XML response bytes (supporting both `windows-1251` and `utf-8`).
fn decode_xml_bytes(raw: &[u8]) -> String {
    let head = String::from_utf8_lossy(&raw[..raw.len().min(200)]).to_ascii_lowercase();
    if head.contains("windows-1251") || head.contains("cp1251") {
        let (decoded, _, _) = WINDOWS_1251.decode(raw);
        return decoded.into_owned();
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_string();
    }
    let (decoded, _, _) = WINDOWS_1251.decode(raw);
    decoded.into_owned()
}

/// Коды `errorcode` DualConnector, при которых операция гарантированно не начиналась
/// (ошибка конфигурации/данных запроса или отмена до авторизации).
fn is_definite_dualconnector_error(code: &str) -> bool {
    matches!(code.trim(), "2" | "4" | "6" | "7" | "9" | "10" | "15")
}

/// Для операций, меняющих деньги, ошибки с неизвестным исходом (TIMEOUT=1, SYSTEM_ERROR=3,
/// ERROR_CONNECT=13, неизвестные коды, неразобранный XML, тайм-аут HTTP) превращаются в
/// `Indeterminate`: операция могла пройти в банке, повтор без сверки — двойное списание.
/// То же для сверки итогов: она могла пройти на терминале. Для информационных операций
/// ошибка возвращается как есть.
pub(crate) fn escalate_for_financial(op_code: &str, err: OpenKkmError) -> OpenKkmError {
    if !crate::protocol::is_outcome_sensitive_op(op_code) {
        return err;
    }
    let tail = "исход операции неизвестен, не повторяйте её до сверки с терминалом";
    match err {
        OpenKkmError::AcquiringDevice { code, message }
            if !is_definite_dualconnector_error(&code) =>
        {
            // Порядок действий остаётся в конце текста: его переносит в `Message` ответа.
            OpenKkmError::Indeterminate(actions::insert_before_actions(&message, tail))
        }
        OpenKkmError::Protocol { message, .. } => {
            OpenKkmError::Indeterminate(format!("{message}; {tail}"))
        }
        OpenKkmError::Timeout { context, .. } => {
            OpenKkmError::Indeterminate(format!("{context}; {tail}"))
        }
        OpenKkmError::Transport { message, .. } => {
            OpenKkmError::Indeterminate(format!("{message}; {tail}"))
        }
        other => other,
    }
}

/// Код ошибки DualConnector из всех элементов `<errorcode>` ответа: `None` — ошибки нет
/// (элементов нет, либо все пустые или `0`). Несколько элементов с разными значениями или
/// элемент, который не разбирается однозначно (атрибуты, нет закрывающего тега), — ошибка
/// протокола: для финансовой операции исход неизвестен.
fn response_errorcode(xml: &str) -> Result<Option<String>> {
    let ambiguous = |reason: &str| OpenKkmError::Protocol {
        protocol: "INPAS-DC-HTTP".into(),
        message: format!("Неоднозначный код ошибки в XML-ответе DualConnector: {reason}"),
    };
    let lower = xml.to_ascii_lowercase();
    const OPEN: &str = "<errorcode";
    const CLOSE: &str = "</errorcode>";
    let mut codes: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(OPEN) {
        let after_name = cursor + rel + OPEN.len();
        match lower[after_name..].chars().next() {
            Some('>') => {}
            Some(c) if c.is_whitespace() || c == '/' => {
                return Err(ambiguous("элемент errorcode с атрибутами или пустой"));
            }
            // Другой элемент с тем же началом имени.
            _ => {
                cursor = after_name;
                continue;
            }
        }
        let start = after_name + 1;
        let end = lower[start..]
            .find(CLOSE)
            .map(|e| e + start)
            .ok_or_else(|| ambiguous("нет закрывающего тега errorcode"))?;
        let raw = xml_unescape(xml[start..end].trim());
        let value = match raw.trim() {
            "" => "0".to_string(),
            v => v.to_string(),
        };
        if !codes.contains(&value) {
            codes.push(value);
        }
        cursor = end + CLOSE.len();
    }
    match codes.as_slice() {
        [] => Ok(None),
        [code] if code == "0" => Ok(None),
        [code] => {
            let safe = code.len() <= 5 && code.bytes().all(|b| b.is_ascii_digit() || b == b'-');
            Ok(Some(if safe { code.clone() } else { "?".into() }))
        }
        _ => Err(ambiguous(
            "несколько элементов errorcode с разными значениями",
        )),
    }
}

/// Признак того, что операция могла быть одобрена банком: статус 1/17, код хоста
/// «одобрено», код авторизации, RRN или противоречивый повтор поля ответа.
fn approval_sign(msg: &SmartSaleMessage) -> Option<&'static str> {
    use crate::protocol::tags;
    let field = |tag| {
        msg.get_str(tag)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    if !msg.conflicting.is_empty() {
        return Some("повтор поля с другим значением");
    }
    if matches!(field(tags::STATUS).as_deref(), Some("1" | "17")) {
        return Some("статус 39");
    }
    if field(tags::RESPONSE_CODE_HOST)
        .as_deref()
        .is_some_and(crate::protocol::host_code_is_ok)
    {
        return Some("код хоста 15");
    }
    if field(tags::AUTHORIZATION_CODE).is_some() {
        return Some("код авторизации 13");
    }
    if field(tags::REFERENCE_NUMBER).is_some() {
        return Some("RRN 14");
    }
    None
}

/// Текст ответа после начального объявления XML. Допускается только одно объявление вида
/// `<?xml version=...?>` без `<` внутри; любая иная инструкция обработки в начале — ошибка
/// (`Err` — название неподдерживаемой разметки). Поля читаются только из возвращённого текста.
fn strip_xml_declaration(xml: &str) -> std::result::Result<&str, &'static str> {
    let body = xml.trim_start_matches('\u{feff}').trim_start();
    let Some(rest) = body.strip_prefix("<?") else {
        return Ok(body);
    };
    let Some((decl, tail)) = rest.split_once("?>") else {
        return Err("инструкция обработки");
    };
    let is_declaration = decl
        .strip_prefix("xml")
        .filter(|d| d.starts_with(char::is_whitespace))
        .is_some_and(|d| d.trim_start().starts_with("version"))
        && !decl.contains('<');
    if is_declaration {
        Ok(tail)
    } else {
        Err("инструкция обработки")
    }
}

/// Разметка, которую разбор ответа DualConnector не поддерживает: комментарии, CDATA,
/// DOCTYPE/ENTITY и инструкции обработки (`xml` — текст после начального объявления).
/// Служба такую разметку в ответах не использует; встретив её, ответ не принимается.
fn unsupported_xml_markup(xml: &str) -> Option<&'static str> {
    let upper = xml.to_ascii_uppercase();
    [
        ("<!--", "комментарий"),
        ("<![CDATA[", "CDATA"),
        ("<!DOCTYPE", "DOCTYPE"),
        ("<!ENTITY", "ENTITY"),
        ("<!", "объявление"),
        ("<?", "инструкция обработки"),
    ]
    .into_iter()
    .find(|(token, _)| upper.contains(token))
    .map(|(_, name)| name)
}

/// Содержимое единственного корневого элемента `response` ответа DualConnector (ответ на
/// `<request>` — один элемент `<response>`). До и после корня допускаются только пробельные
/// символы; теги должны быть сбалансированы; элементы `field` и `errorcode` допускаются
/// только непосредственно внутри корня. Иначе — `Err` с причиной. Комментарии, CDATA и
/// инструкции обработки к этому моменту уже отклонены ([`unsupported_xml_markup`]).
fn response_root_content(xml: &str) -> std::result::Result<&str, String> {
    let bytes = xml.as_bytes();
    let mut stack: Vec<&str> = Vec::new();
    let mut roots = 0usize;
    let mut content_start = 0usize;
    let mut content: Option<&str> = None;
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] != b'<' {
            if stack.is_empty() && !bytes[pos].is_ascii_whitespace() {
                return Err("текст вне корневого элемента".into());
            }
            pos += 1;
            continue;
        }
        // Конец тега: «>» вне значения атрибута; «<» внутри тега недопустим.
        let mut end = pos + 1;
        let mut quote: Option<u8> = None;
        loop {
            match (quote, bytes.get(end)) {
                (_, None) => return Err("тег не закрыт".into()),
                (_, Some(b'<')) => return Err("символ «<» внутри тега".into()),
                (None, Some(b'>')) => break,
                (None, Some(&q @ (b'"' | b'\''))) => quote = Some(q),
                (Some(q), Some(&c)) if c == q => quote = None,
                _ => {}
            }
            end += 1;
        }
        let tag = &xml[pos + 1..end];
        let (closing, body) = match tag.strip_prefix('/') {
            Some(rest) => (true, rest),
            None => (false, tag),
        };
        let self_closing = !closing && body.ends_with('/');
        let name_end = body
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(body.len());
        let name = &body[..name_end];
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
        {
            return Err("некорректное имя элемента".into());
        }
        if closing {
            if !body[name_end..].trim().is_empty() {
                return Err(format!("некорректный закрывающий тег {name}"));
            }
            if stack.pop() != Some(name) {
                return Err(format!("закрывающий тег {name} без открывающего"));
            }
            if stack.is_empty() {
                content = Some(&xml[content_start..pos]);
            }
        } else {
            if stack.is_empty() {
                roots += 1;
                if roots > 1 {
                    return Err("несколько корневых элементов".into());
                }
                if name != "response" || self_closing {
                    return Err(format!("корневой элемент {name}, а не response"));
                }
                content_start = end + 1;
            } else if stack.len() > 1
                && (name.eq_ignore_ascii_case("field") || name.eq_ignore_ascii_case("errorcode"))
            {
                return Err(format!(
                    "элемент {name} вложен не непосредственно в response"
                ));
            }
            if !self_closing {
                stack.push(name);
            }
        }
        pos = end + 1;
    }
    match content {
        Some(c) if stack.is_empty() => Ok(c),
        _ => Err("элемент response не закрыт".into()),
    }
}

/// Parse an INPAS DualConnector 2.0 XML `<response>` into `SmartSaleMessage`.
pub fn parse_xml_response(raw_bytes: &[u8]) -> Result<SmartSaleMessage> {
    if raw_bytes.is_empty() {
        return Err(OpenKkmError::Protocol {
            protocol: "INPAS-DC-HTTP".to_string(),
            message:
                "Пустой ответ от службы INPAS DualConnector 2.0 (тайм-аут или разрыв соединения)"
                    .to_string(),
        });
    }

    let decoded = decode_xml_bytes(raw_bytes);
    if !decoded.contains("<response>") || !decoded.trim_end().ends_with("</response>") {
        return Err(OpenKkmError::Protocol {
            protocol: "INPAS-DC-HTTP".into(),
            message: "Ожидался XML-ответ DualConnector".into(),
        });
    }
    let checked = strip_xml_declaration(&decoded)
        .and_then(|body| unsupported_xml_markup(body).map_or(Ok(body), Err));
    let xml = match checked {
        Ok(body) => body,
        Err(markup) => {
            // Поля внутри комментария, CDATA или инструкции обработки, сущности из DOCTYPE
            // разбор по тексту прочитал бы неверно: ответ не принимается (для оплаты —
            // исход неизвестен).
            return Err(OpenKkmError::Protocol {
                protocol: "INPAS-DC-HTTP".into(),
                message: format!(
                    "XML-ответ DualConnector содержит неподдерживаемую разметку ({markup}) — \
                     ответ не может быть разобран однозначно"
                ),
            });
        }
    };
    // Поля и код ошибки читаются только непосредственно из единственного корневого
    // элемента <response>: два склеенных ответа или поле во вложенном элементе — ошибка.
    let xml = response_root_content(xml).map_err(|reason| OpenKkmError::Protocol {
        protocol: "INPAS-DC-HTTP".into(),
        message: format!(
            "XML-ответ DualConnector не является единственным элементом response ({reason}) — \
             ответ не может быть разобран однозначно"
        ),
    })?;

    let err_code = response_errorcode(xml)?;

    let mut msg = SmartSaleMessage::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = xml[cursor..].find("<field") {
        let tag_start = cursor + rel_start;
        let after_name = tag_start + "<field".len();
        // Другой элемент с тем же началом имени (<fields>, <fieldset>) — не поле.
        if !xml[after_name..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '>' || c == '/')
        {
            cursor = after_name;
            continue;
        }
        let field = parse_field(xml, after_name).map_err(|reason| OpenKkmError::Protocol {
            protocol: "INPAS-DC-HTTP".into(),
            message: format!(
                "Не удалось однозначно разобрать поле XML-ответа DualConnector: {reason}"
            ),
        })?;
        cursor = field.end;
        let Some(value) = field.value else {
            // Пустой элемент <field id="19"/> — значения нет.
            continue;
        };
        use crate::protocol::tags;
        if matches!(
            field.id,
            tags::OPERATION_CODE | tags::TERMINAL_ID | tags::AMOUNT
        ) && msg.fields.contains_key(&field.id)
        {
            return Err(OpenKkmError::Protocol {
                protocol: "INPAS-DC-HTTP".into(),
                message: format!("Повторное поле DualConnector {}", field.id),
            });
        }
        let (encoded, _, _) = WINDOWS_1251.encode(&value);
        msg.push_reply_field(field.id, encoded.into_owned());
    }

    if let Some(code) = err_code {
        // Ошибка DualConnector — определённая, только если поля ответа её не опровергают:
        // признак одобрения (статус 1/17, код хоста «одобрено», код авторизации, RRN) или
        // противоречивый повтор поля результата означают, что банк мог провести операцию.
        if let Some(sign) = approval_sign(&msg) {
            return Err(OpenKkmError::Protocol {
                protocol: "INPAS-DC-HTTP".into(),
                message: format!(
                    "INPAS DualConnector вернул ошибку (errorcode={code}), но ответ содержит \
                     признак одобрения ({sign})"
                ),
            });
        }
        let desc = dualconnector_error_desc(&code);
        let text = format!("INPAS DualConnector вернул ошибку (errorcode={code}): {desc}");
        let message = match actions::dualconnector_actions(&code) {
            Some(steps) => actions::append_actions(&text, steps),
            None => text,
        };
        return Err(OpenKkmError::AcquiringDevice { message, code });
    }

    if msg.fields.is_empty() {
        let snippet: String = xml
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(160)
            .collect();
        return Err(OpenKkmError::Protocol {
            protocol: "INPAS-DC-HTTP".to_string(),
            message: format!(
                "Не удалось разобрать XML-ответ INPAS DualConnector: {}",
                snippet.trim()
            ),
        });
    }

    Ok(msg)
}

/// Разобранный элемент `<field>` XML-ответа DualConnector.
struct XmlField {
    id: u8,
    /// Значение (сущности раскрыты); `None` — пустой элемент `<field .../>`.
    value: Option<String>,
    /// Позиция сразу за элементом.
    end: usize,
}

/// Разбирает элемент `field`, имя которого заканчивается в `xml[..pos]`. Атрибуты — по
/// правилам XML: `имя = "значение"` или `имя='значение'` с пробелами вокруг `=` и сущностями
/// в значении. Элемент принимается, только если разбирается однозначно: ровно один атрибут
/// `id` с номером поля 0–255, без повторов атрибутов, без вложенной разметки в значении и с
/// закрывающим `</field>`. Иначе — `Err` с причиной.
fn parse_field(xml: &str, mut pos: usize) -> std::result::Result<XmlField, String> {
    let bytes = xml.as_bytes();
    let skip_ws = |mut i: usize| {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let mut names: Vec<String> = Vec::new();
    let mut id: Option<String> = None;
    let self_closing = loop {
        pos = skip_ws(pos);
        match bytes.get(pos) {
            None => return Err("элемент field не закрыт".into()),
            Some(b'>') => {
                pos += 1;
                break false;
            }
            Some(b'/') if bytes.get(pos + 1) == Some(&b'>') => {
                pos += 2;
                break true;
            }
            Some(_) => {}
        }
        let name_start = pos;
        while pos < bytes.len()
            && (bytes[pos].is_ascii_alphanumeric()
                || matches!(bytes[pos], b'_' | b'-' | b'.' | b':'))
        {
            pos += 1;
        }
        if pos == name_start {
            return Err("некорректный атрибут элемента field".into());
        }
        let name = xml[name_start..pos].to_ascii_lowercase();
        if names.contains(&name) {
            return Err(format!("атрибут {name} указан повторно"));
        }
        pos = skip_ws(pos);
        if bytes.get(pos) != Some(&b'=') {
            return Err(format!("у атрибута {name} нет значения"));
        }
        pos = skip_ws(pos + 1);
        let quote = match bytes.get(pos) {
            Some(q @ (b'"' | b'\'')) => *q,
            _ => return Err(format!("значение атрибута {name} не в кавычках")),
        };
        let value_start = pos + 1;
        let Some(rel_end) = xml[value_start..].find(char::from(quote)) else {
            return Err(format!("значение атрибута {name} не закрыто"));
        };
        let raw = &xml[value_start..value_start + rel_end];
        if raw.contains('<') {
            return Err(format!("недопустимый символ в атрибуте {name}"));
        }
        pos = value_start + rel_end + 1;
        if name == "id" {
            id = Some(xml_unescape(raw));
        }
        names.push(name);
    };
    let id = id.ok_or_else(|| "у элемента field нет атрибута id".to_string())?;
    let id = id.trim();
    let id = id
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| id.parse::<u8>().ok())
        .flatten()
        .ok_or_else(|| "некорректный номер поля в атрибуте id".to_string())?;
    if self_closing {
        return Ok(XmlField {
            id,
            value: None,
            end: pos,
        });
    }
    let Some(rel_close) = xml[pos..].find("</field") else {
        return Err(format!("поле {id} не закрыто"));
    };
    let content = &xml[pos..pos + rel_close];
    let close_end = skip_ws(pos + rel_close + "</field".len());
    if bytes.get(close_end) != Some(&b'>') {
        return Err(format!("некорректный закрывающий тег поля {id}"));
    }
    let markup_free = !content.contains('<')
        || (content.starts_with("<![CDATA[")
            && content.ends_with("]]>")
            && !content["<![CDATA[".len()..content.len() - "]]>".len()].contains("]]>"));
    if !markup_free {
        return Err(format!("значение поля {id} содержит разметку"));
    }
    Ok(XmlField {
        id,
        value: Some(xml_unescape(content)),
        end: close_end + 1,
    })
}

/// HTTP XML client for INPAS DualConnector 2.0 (`DC Service` / `DCProxy`).
pub struct DualConnectorHttpClient {
    url: String,
    client: reqwest::Client,
}

impl DualConnectorHttpClient {
    pub fn new(url: String) -> Result<Self> {
        let normalized = url.trim().to_string();
        if !normalized.starts_with("http://") && !normalized.starts_with("https://") {
            return Err(OpenKkmError::InvalidRequest(format!(
                "Некорректный URL DualConnector HTTP: '{normalized}' (ожидается http://127.0.0.1:9015)"
            )));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("OpenKKM/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| OpenKkmError::Transport {
                endpoint: normalized.clone(),
                message: format!("Не удалось инициализировать HTTP-клиент DualConnector: {e}"),
            })?;
        Ok(Self {
            url: normalized,
            client,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Lightweight reachability check against `DC Service` (TCP connect without hitting the bank host).
    pub async fn check_reachable(&self) -> Result<()> {
        let Some((host, port)) = extract_host_port(&self.url) else {
            return Err(OpenKkmError::InvalidRequest(format!(
                "Не удалось извлечь host:port из URL DualConnector: {}",
                self.url
            )));
        };
        let ep = self.url.clone();
        let addr_str = format!("{host}:{port}");
        tokio::task::spawn_blocking(move || {
            let mut addrs = addr_str.to_socket_addrs().map_err(|e| OpenKkmError::Transport {
                endpoint: ep.clone(),
                message: format!("Не удалось разрешить адрес DualConnector ({addr_str}): {e}"),
            })?;
            let Some(sock) = addrs.next() else {
                return Err(OpenKkmError::Transport {
                    endpoint: ep.clone(),
                    message: format!("Адрес DualConnector ({addr_str}) не разрешён"),
                });
            };
            TcpStream::connect_timeout(&sock, Duration::from_secs(2)).map_err(|e| {
                OpenKkmError::Transport {
                    endpoint: ep,
                    message: format!(
                        "Служба INPAS DualConnector 2.0 ({addr_str}) недоступна: {e}. Убедитесь, что служба DC Service запущена."
                    ),
                }
            })?;
            Ok(())
        })
        .await
        .map_err(|e| OpenKkmError::Internal(format!("Сбой задачи проверки DualConnector: {e}")))?
    }

    /// Send an SA command to `DC Service` via HTTP POST XML and parse the XML response.
    ///
    /// Для финансовых операций любая ошибка после возможной отправки запроса (тайм-аут,
    /// обрыв чтения ответа, HTTP-ошибка, неразобранный XML, `errorcode` 1/3/13) — `Indeterminate`.
    /// Ошибка установления TCP-соединения (запрос точно не ушёл) остаётся ошибкой транспорта.
    pub async fn exchange(
        &self,
        msg: &SmartSaleMessage,
        cmd_timeout: Duration,
    ) -> Result<SmartSaleMessage> {
        let op = msg
            .get_str(crate::protocol::tags::OPERATION_CODE)
            .unwrap_or_default();
        match self.exchange_raw(msg, cmd_timeout).await {
            Ok(reply) => Ok(reply),
            Err((sent, e)) if sent => Err(escalate_for_financial(&op, e)),
            Err((_, e)) => Err(e),
        }
    }

    /// Возвращает ошибку вместе с признаком «запрос мог дойти до службы».
    async fn exchange_raw(
        &self,
        msg: &SmartSaleMessage,
        cmd_timeout: Duration,
    ) -> std::result::Result<SmartSaleMessage, (bool, OpenKkmError)> {
        let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let session_id = format!("OPENKKM_{}_{seq}", chrono::Utc::now().timestamp_millis());
        let timeout_secs = cmd_timeout.as_secs().max(5);
        let xml_body = build_xml_request(msg, timeout_secs, &session_id);
        let (encoded_body, _, _) = WINDOWS_1251.encode(&xml_body);

        let http_timeout = cmd_timeout + Duration::from_secs(5);
        let resp = self
            .client
            .post(&self.url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "text/xml;charset=windows-1251",
            )
            .header(reqwest::header::ACCEPT, "text/xml")
            .timeout(http_timeout)
            .body(encoded_body.into_owned())
            .send()
            .await
            .map_err(|e| {
                // Ошибка соединения/построения запроса — запрос точно не ушёл.
                let maybe_sent = !(e.is_connect() || e.is_builder());
                let err = if e.is_timeout() {
                    OpenKkmError::Timeout {
                        timeout_ms: http_timeout.as_millis() as u64,
                        context: format!(
                            "Тайм-аут ответа службы INPAS DualConnector ({})",
                            self.url
                        ),
                    }
                } else {
                    OpenKkmError::Transport {
                        endpoint: self.url.clone(),
                        message: format!(
                            "Ошибка HTTP-связи с INPAS DualConnector ({}): {e}",
                            self.url
                        ),
                    }
                };
                (maybe_sent, err)
            })?;

        let status = resp.status();
        let raw_bytes = resp.bytes().await.map_err(|e| {
            (
                true,
                OpenKkmError::Transport {
                    endpoint: self.url.clone(),
                    message: format!("Ошибка чтения HTTP-ответа INPAS DualConnector: {e}"),
                },
            )
        })?;

        if !status.is_success() {
            return Err((
                true,
                OpenKkmError::Transport {
                    endpoint: self.url.clone(),
                    message: format!("INPAS DualConnector вернул HTTP {status}"),
                },
            ));
        }

        let reply = parse_xml_response(&raw_bytes).map_err(|e| (true, e))?;
        crate::protocol::validate_reply(msg, &reply).map_err(|e| (true, e))?;
        require_explicit_outcome(msg, &reply).map_err(|e| (true, e))?;
        Ok(reply)
    }
}

/// Для финансовой операции одобрением считается только ответ, в котором статус (поле 39),
/// код ответа хоста (поле 15) и результат команды (поле 67) согласованно говорят
/// «одобрено», отказом — согласованный отказ. Ответ без статуса или с противоречием
/// (39 = 1 и 15 = 51, 39 = 16 и 15 = 00 и т. п.) — `Indeterminate`: банк мог провести
/// операцию.
///
/// Для сверки итогов (Settlement) `Indeterminate` — при противоречии полей результата
/// (39 = 1 и 15 = 00, но 67 = 16; 39 = 16 и 15 = 51, но 67 = 0 и т. п.) и при ответе без
/// статуса и кода хоста (только 67 = 0, только итоги): сверка могла пройти, а могла и нет.
///
/// Классификация — единая для SA-протокола, DualConnector HTTP и DualConnector.dll:
/// [`crate::protocol::classify_operation_reply`].
pub(crate) fn require_explicit_outcome(
    req: &SmartSaleMessage,
    reply: &SmartSaleMessage,
) -> Result<()> {
    use crate::protocol::tags;
    let op = req.get_str(tags::OPERATION_CODE).unwrap_or_default();
    if crate::protocol::classify_operation_reply(&op, reply)
        != Some(crate::protocol::FinancialOutcome::Ambiguous)
    {
        return Ok(());
    }
    let safe = |tag| {
        reply
            .get_str(tag)
            .map(|v| v.trim().to_owned())
            .filter(|v| (1..=4).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric()))
            .unwrap_or_else(|| "-".into())
    };
    Err(OpenKkmError::Indeterminate(format!(
        "INPAS: ответ на операцию {op} не подтверждает ни одобрение, ни отказ (статус 39={}, код хоста 15={}, результат 67={}); исход операции неизвестен, не повторяйте её до сверки с терминалом",
        safe(tags::STATUS),
        safe(tags::RESPONSE_CODE_HOST),
        safe(tags::COMMAND_RESULT)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ops, tags};

    #[test]
    fn builds_valid_dualconnector_xml_request() {
        let mut msg = SmartSaleMessage::new();
        msg.set_str(tags::AMOUNT, "15050");
        msg.set_str(tags::CURRENCY_CODE, "643");
        msg.set_str(tags::OPERATION_CODE, ops::SALE);
        msg.set_str(tags::TERMINAL_ID, "95039854");

        let xml = build_xml_request(&msg, 60, "OPENKKM_TEST_1");
        assert!(xml.contains("<field id=\"00\">15050</field>"));
        assert!(xml.contains("<field id=\"04\">643</field>"));
        assert!(xml.contains("<field id=\"25\">1</field>"));
        assert!(xml.contains("<field id=\"27\">95039854</field>"));
        assert!(xml.contains("<timeout>60</timeout>"));
        assert!(xml.contains("<sessionID>OPENKKM_TEST_1</sessionID>"));
    }

    #[test]
    fn parses_cp1251_xml_response_with_entities_and_slip() {
        let utf8_xml = r#"<?xml version="1.0" encoding="windows-1251"?>
<response>
  <field id="00">15050</field>
  <field id="10">4276****1234</field>
  <field id="13">A12345</field>
  <field id="14">000123456789</field>
  <field id="15">00</field>
  <field id="19">ОДОБРЕНО &amp; ПРОВЕРЕНО</field>
  <field id="25">1</field>
  <field id="27">95039854</field>
  <field id="39">1</field>
  <field id="90">~0xDF^^ОДОБРЕНО~0xDD^^/~&#10;RRN: 000123456789</field>
</response>"#;
        let (cp1251_bytes, _, _) = WINDOWS_1251.encode(utf8_xml);
        let parsed = parse_xml_response(&cp1251_bytes).unwrap_or_default();
        assert_eq!(parsed.get_str(tags::AMOUNT).as_deref(), Some("15050"));
        assert_eq!(parsed.get_str(tags::STATUS).as_deref(), Some("1"));
        assert_eq!(
            parsed.get_str(tags::RESPONSE_CODE_HOST).as_deref(),
            Some("00")
        );
        assert_eq!(
            parsed.get_str(tags::TEXT_RESPONSE).as_deref(),
            Some("ОДОБРЕНО & ПРОВЕРЕНО")
        );
        assert_eq!(
            parsed.get_str(tags::TERMINAL_ID).as_deref(),
            Some("95039854")
        );
        assert!(parsed
            .get_str(tags::RECEIPT_DATA_90)
            .unwrap_or_default()
            .contains("RRN: 000123456789"));
    }

    /// Ревью: повтор поля результата с другим значением в XML-ответе DualConnector (HTTP)
    /// — исход финансовой операции неизвестен, а не отказ по последнему значению.
    #[test]
    fn http_repeated_result_field_is_indeterminate() -> Result<()> {
        let mut sale = SmartSaleMessage::new();
        sale.set_str(tags::OPERATION_CODE, "1");
        sale.set_str(tags::AMOUNT, "15050");
        // Последние значения полей согласованно говорят «отказ», но первое значение поля
        // результата было «одобрено» — молча выбирать последнее нельзя.
        for (id, first, second, rest) in [
            ("39", "1", "16", r#"<field id="15">51</field>"#),
            ("15", "00", "51", r#"<field id="39">16</field>"#),
            (
                "67",
                "0",
                "1",
                r#"<field id="39">16</field><field id="15">51</field>"#,
            ),
        ] {
            let xml = format!(
                r#"<response><field id="00">15050</field><field id="25">1</field>{rest}<field id="{id}">{first}</field><field id="{id}">{second}</field></response>"#
            );
            let reply = parse_xml_response(xml.as_bytes())?;
            let res = crate::protocol::validate_reply(&sale, &reply)
                .and_then(|()| require_explicit_outcome(&sale, &reply));
            assert!(
                matches!(res, Err(OpenKkmError::Indeterminate(_))),
                "id={id}: {res:?}"
            );
        }
        Ok(())
    }

    /// Ревью: разбор искал буквально `id=` — поле `<field id = "39">` пропускалось, а
    /// `<field xid="1" id="39">` читалось как поле 1. Теперь атрибуты разбираются по правилам
    /// XML, а неоднозначный элемент field в ответе финансовой операции — исход неизвестен.
    #[test]
    fn xml_field_attributes_are_parsed_strictly() -> Result<()> {
        let parse =
            |fields: &str| parse_xml_response(format!("<response>{fields}</response>").as_bytes());
        // Пробелы вокруг «=», одинарные кавычки, сущности, пробел в закрывающем теге.
        let reply = parse(
            r#"<field id = "39">1</field><field  id='15' >00</field><field name="x" id="&#50;5">1</field><field id="19">OK</field >"#,
        )?;
        assert_eq!(reply.get_str(tags::STATUS).as_deref(), Some("1"));
        assert_eq!(
            reply.get_str(tags::RESPONSE_CODE_HOST).as_deref(),
            Some("00")
        );
        assert_eq!(reply.get_str(tags::OPERATION_CODE).as_deref(), Some("1"));
        assert_eq!(reply.get_str(tags::TEXT_RESPONSE).as_deref(), Some("OK"));
        // Атрибут, оканчивающийся на «id», — не номер поля.
        let reply = parse(r#"<field xid="1" id="39">16</field>"#)?;
        assert_eq!(reply.get_str(tags::STATUS).as_deref(), Some("16"));
        assert!(!reply.fields.contains_key(&1));
        // Другой элемент с тем же началом имени не принимается за поле.
        let reply = parse(r#"<fields id="39">1</fields><field id="39">16</field>"#)?;
        assert_eq!(reply.get_str(tags::STATUS).as_deref(), Some("16"));

        let mut sale = SmartSaleMessage::new();
        sale.set_str(tags::OPERATION_CODE, ops::SALE);
        sale.set_str(tags::AMOUNT, "15050");
        // Повтор поля результата в записи с пробелами — противоречие, а не «одобрено».
        let reply = parse(
            r#"<field id="00">15050</field><field id="25">1</field><field id="15">00</field><field id="39">1</field><field id = "39">16</field>"#,
        )?;
        let res = crate::protocol::validate_reply(&sale, &reply)
            .and_then(|()| require_explicit_outcome(&sale, &reply));
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
        assert!(reply.conflicting.contains(&tags::STATUS));
        // Неоднозначный элемент field: ошибка разбора, для финансовой операции — исход неизвестен.
        for bad in [
            r#"<field id=39>1</field>"#,
            r#"<field>1</field>"#,
            r#"<field id="39" ID="15">1</field>"#,
            r#"<field id="3 9">1</field>"#,
            r#"<field id="300">1</field>"#,
            r#"<field id="39">1<field id="15">00</field>"#,
            r#"<field id="39">1"#,
            r#"<field id="39>1</field>"#,
        ] {
            let err = parse(&format!(r#"<field id="00">15050</field>{bad}"#))
                .err()
                .ok_or_else(|| OpenKkmError::Internal(format!("разобран: {bad}")))?;
            assert!(
                matches!(err, OpenKkmError::Protocol { .. }),
                "{bad}: {err:?}"
            );
            assert!(
                matches!(
                    escalate_for_financial(ops::SALE, err),
                    OpenKkmError::Indeterminate(_)
                ),
                "{bad}"
            );
        }
        Ok(())
    }

    /// Ревью: разбор искал `<field` по всему тексту ответа, включая комментарии, CDATA и
    /// инструкции обработки, — поле из комментария принималось за настоящее. Ответ с такой
    /// разметкой не принимается: ошибка протокола, для оплаты — исход неизвестен.
    #[test]
    fn xml_comments_cdata_and_doctype_are_rejected() -> Result<()> {
        let approved = r#"<field id="00">15050</field><field id="25">1</field><field id="15">00</field><field id="39">1</field>"#;
        for wrap in [
            r#"<!-- <field id="39">16</field> -->"#,
            r#"<![CDATA[<field id="39">16</field>]]>"#,
            r#"<?pi <field id="39">16</field> ?>"#,
            r#"<!--<errorcode>0</errorcode>-->"#,
        ] {
            let xml = format!("<response>{approved}{wrap}</response>");
            let err = parse_xml_response(xml.as_bytes())
                .err()
                .ok_or_else(|| OpenKkmError::Internal(format!("разобран: {wrap}")))?;
            assert!(
                matches!(err, OpenKkmError::Protocol { .. }),
                "{wrap}: {err:?}"
            );
            assert!(
                matches!(
                    escalate_for_financial(ops::SALE, err),
                    OpenKkmError::Indeterminate(_)
                ),
                "{wrap}"
            );
        }
        let doctype = format!(
            r#"<?xml version="1.0"?><!DOCTYPE r [<!ENTITY ok "1">]><response>{approved}</response>"#
        );
        assert!(matches!(
            parse_xml_response(doctype.as_bytes()),
            Err(OpenKkmError::Protocol { .. })
        ));
        // Начальное объявление XML допустимо.
        let declared = format!(
            "<?xml version=\"1.0\" encoding=\"windows-1251\"?>\n<response>{approved}</response>"
        );
        let reply = parse_xml_response(declared.as_bytes())?;
        assert_eq!(reply.get_str(tags::STATUS).as_deref(), Some("1"));
        Ok(())
    }

    /// Ревью: начальная инструкция `<?xml...?>` пропускалась проверкой разметки целиком, но
    /// поля из неё читались: `<?xml-stylesheet <errorcode>4</errorcode>?>` давал ответу код
    /// ошибки из инструкции. Допускается только одно начальное объявление `<?xml version=...?>`.
    #[test]
    fn leading_processing_instruction_other_than_declaration_is_rejected() -> Result<()> {
        let approved = r#"<field id="00">15050</field><field id="25">1</field><field id="15">00</field><field id="39">1</field>"#;
        for head in [
            r#"<?xml-stylesheet <errorcode>4</errorcode>?>"#,
            r#"<?xml-stylesheet href="a"?>"#,
            r#"<?xml version="1.0" <field id="39">16</field>?>"#,
            r#"<?xml version="1.0"?><?xml version="1.0"?>"#,
            r#"<?xml encoding="utf-8"?>"#,
            r#"<?pi?>"#,
        ] {
            let xml = format!("{head}<response>{approved}</response>");
            let err = parse_xml_response(xml.as_bytes())
                .err()
                .ok_or_else(|| OpenKkmError::Internal(format!("разобран: {head}")))?;
            assert!(
                matches!(err, OpenKkmError::Protocol { .. }),
                "{head}: {err:?}"
            );
            assert!(
                matches!(
                    escalate_for_financial(ops::SALE, err),
                    OpenKkmError::Indeterminate(_)
                ),
                "{head}"
            );
        }
        Ok(())
    }

    /// Ревью: обрабатывался только первый `errorcode` и до разбора полей — ответ
    /// `errorcode=4` с одновременными признаками одобрения (39=1, 15=00, код авторизации,
    /// RRN) становился определённым отказом. Противоречие и несколько разных `errorcode` —
    /// для финансовой операции исход неизвестен.
    #[test]
    fn errorcode_contradicting_fields_or_repeated_is_indeterminate() -> Result<()> {
        let base = r#"<field id="00">15050</field><field id="25">1</field>"#;
        for body in [
            r#"<errorcode>4</errorcode><field id="39">1</field><field id="15">00</field>"#,
            r#"<field id="39">1</field><errorcode>4</errorcode>"#,
            r#"<errorcode>15</errorcode><field id="15">00</field>"#,
            r#"<errorcode>4</errorcode><field id="39">16</field><field id="13">A12345</field>"#,
            r#"<errorcode>4</errorcode><field id="14">000123456789</field>"#,
            r#"<errorcode>4</errorcode><errorcode>1</errorcode>"#,
            r#"<errorcode>0</errorcode><errorcode>4</errorcode>"#,
            r#"<errorcode>4</errorcode><errorcode>0</errorcode><field id="39">16</field>"#,
            r#"<errorcode>4</errorcode><errorcode code="1">1</errorcode>"#,
        ] {
            let xml = format!("<response>{base}{body}</response>");
            let err = parse_xml_response(xml.as_bytes())
                .err()
                .ok_or_else(|| OpenKkmError::Internal(format!("разобран: {body}")))?;
            assert!(
                matches!(
                    escalate_for_financial(ops::SALE, err),
                    OpenKkmError::Indeterminate(_)
                ),
                "{body}"
            );
        }
        // Согласованный отказ: errorcode и поля говорят «не выполнено» — определённая ошибка.
        for body in [
            r#"<errorcode>4</errorcode>"#,
            r#"<errorcode>4</errorcode><errorcode> 4 </errorcode>"#,
            r#"<errorcode>4</errorcode><field id="39">16</field><field id="15">51</field>"#,
        ] {
            let xml = format!("<response>{base}{body}</response>");
            let err = parse_xml_response(xml.as_bytes())
                .err()
                .ok_or_else(|| OpenKkmError::Internal(format!("разобран: {body}")))?;
            assert!(
                matches!(
                    escalate_for_financial(ops::SALE, err),
                    OpenKkmError::AcquiringDevice { ref code, .. } if code == "4"
                ),
                "{body}"
            );
        }
        // Ответ без полей с одним errorcode — как прежде, ошибка устройства.
        assert!(matches!(
            parse_xml_response(b"<response><errorcode>4</errorcode></response>"),
            Err(OpenKkmError::AcquiringDevice { ref code, .. }) if code == "4"
        ));
        Ok(())
    }

    /// Ревью: поля собирались из всего документа — два склеенных ответа (одобрение и отказ)
    /// или поле во вложенном элементе проходили как один ответ. Документ — ровно один
    /// корневой `<response>`, вокруг только пробелы, поля — непосредственно внутри корня;
    /// иначе ошибка протокола, для оплаты и сверки — исход неизвестен.
    #[test]
    fn xml_response_must_be_single_root_with_direct_fields() -> Result<()> {
        let approved = r#"<field id="00">15050</field><field id="25">1</field><field id="15">00</field><field id="39">1</field>"#;
        let declined = r#"<field id="00">15050</field><field id="25">1</field><field id="15">51</field><field id="39">16</field>"#;
        for xml in [
            format!("<response>{approved}</response><response>{declined}</response>"),
            format!("<response>{declined}</response>\n<response>{approved}</response>"),
            format!("ok<response>{approved}</response>"),
            format!("<other/><response>{approved}</response>"),
            format!("<response>{approved}</response>x</response>"),
            format!("<response><response>{approved}</response></response>"),
            format!("<response>{approved}<x><field id=\"39\">16</field></x></response>"),
            format!("<response>{approved}<x><errorcode>4</errorcode></x></response>"),
            format!("<response>{approved}<x></response>"),
            format!("<response>{approved}</x></response>"),
            format!("<response>{approved}<x a=\"<field id='39'>16</field>\"/></response>"),
            format!(
                r#"<?xml version="1.0"?><response>{approved}</response><response>{declined}</response>"#
            ),
        ] {
            let parse = || {
                parse_xml_response(xml.as_bytes())
                    .err()
                    .ok_or_else(|| OpenKkmError::Internal(format!("разобран: {xml}")))
            };
            let err = parse()?;
            assert!(
                matches!(err, OpenKkmError::Protocol { .. }),
                "{xml}: {err:?}"
            );
            for op in [ops::SALE, ops::SETTLEMENT] {
                assert!(
                    matches!(
                        escalate_for_financial(op, parse()?),
                        OpenKkmError::Indeterminate(_)
                    ),
                    "{op} {xml}"
                );
            }
        }
        // Единственный корень с пробелами вокруг и вложенными элементами без полей — ответ.
        for xml in [
            format!("\r\n  <response>\n{approved}\n</response>\r\n"),
            format!("<?xml version=\"1.0\"?>\n<response>{approved}<extra a=\"1\"><b/>t</extra></response>"),
        ] {
            let reply = parse_xml_response(xml.as_bytes())?;
            assert_eq!(reply.get_str(tags::STATUS).as_deref(), Some("1"), "{xml}");
        }
        Ok(())
    }

    #[test]
    fn parses_dualconnector_errorcode_as_device_error() {
        let xml = b"<response><errorcode>13</errorcode></response>";
        let err = parse_xml_response(xml)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("errorcode=13"), "got: {err}");
        assert!(err.contains("ERROR_CONNECT"), "got: {err}");
        assert!(
            err.contains("(ERROR_CONNECT). Что сделать: 1) проверьте питание"),
            "got: {err}"
        );
    }

    #[test]
    fn error_connect_in_payment_puts_reconcile_before_steps() {
        let err = parse_xml_response(b"<response><errorcode>13</errorcode></response>").err();
        assert!(err.is_some());
        let Some(err) = err else {
            return;
        };
        let escalated = escalate_for_financial(crate::protocol::ops::SALE, err);
        let text = match &escalated {
            OpenKkmError::Indeterminate(t) => t.clone(),
            other => format!("не Indeterminate: {other}"),
        };
        assert!(
            text.starts_with(
                "INPAS DualConnector вернул ошибку (errorcode=13): нет связи DualConnector с \
                 терминалом (ERROR_CONNECT); исход операции неизвестен, не повторяйте её до \
                 сверки с терминалом. Что сделать: 1) "
            ),
            "{text}"
        );
        let resp =
            openkkm_core::CommandResponse::from_error("PayByPaymentCard", "id", 1, &escalated);
        assert!(resp.indeterminate);
        assert!(resp
            .message
            .starts_with(openkkm_core::api::INDETERMINATE_HINT));
        assert!(
            resp.message.contains("Что сделать: 1) "),
            "{}",
            resp.message
        );

        // Код данных запроса: шагов нет, ошибка определённая.
        let err = parse_xml_response(b"<response><errorcode>4</errorcode></response>")
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(!err.contains("Что сделать"), "{err}");
    }

    #[test]
    fn parses_connector_xml_serverport() {
        let sample = "<CONFIG><SERVERPORT>9017</SERVERPORT><PORT>COM6</PORT></CONFIG>";
        assert_eq!(parse_connector_xml_port(sample), Some(9017));
        assert_eq!(parse_connector_xml_port("<CONFIG></CONFIG>"), None);
    }
}
