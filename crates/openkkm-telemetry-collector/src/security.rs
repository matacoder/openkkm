//! Защитные механизмы коллектора: аутентификация дашборда, лимит частоты приёма событий,
//! дедупликация алертов Telegram и повторная очистка ПДн на стороне сервера.

use axum::http::{header, HeaderMap};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Минимальная длина токена дашборда. Более короткий токен отключает дашборд.
pub const MIN_DASHBOARD_TOKEN_LEN: usize = 16;
/// Имя cookie сессии дашборда.
pub const DASHBOARD_COOKIE: &str = "openkkm_dashboard";
/// Время жизни cookie сессии дашборда.
pub const DASHBOARD_COOKIE_MAX_AGE_SECS: u64 = 12 * 3600;
/// Лимит событий в минуту с одного IP по умолчанию.
pub const DEFAULT_RATE_LIMIT_PER_MIN: u32 = 60;
/// Окно дедупликации алертов по умолчанию (30 минут).
pub const DEFAULT_ALERT_DEDUP_WINDOW: Duration = Duration::from_secs(30 * 60);

/// Значения-заглушки из старых примеров конфигурации: с ними дашборд не включается.
const KNOWN_WEAK_TOKENS: &[&str] = &["change-me-secret"];

const MAX_RATE_BUCKETS: usize = 100_000;
const MAX_DEDUP_KEYS: usize = 10_000;

/// Проверяет токен из окружения: пустой или короче [`MIN_DASHBOARD_TOKEN_LEN`] символов
/// отключает дашборд.
pub fn dashboard_token_from(raw: Option<String>) -> Option<String> {
    let token = raw?.trim().to_string();
    (token.chars().count() >= MIN_DASHBOARD_TOKEN_LEN
        && !KNOWN_WEAK_TOKENS.contains(&token.as_str()))
    .then_some(token)
}

/// Сравнение за постоянное время (относительно содержимого; длина не скрывается).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

/// Значение cookie сессии: hex-представление токена (безопасно для заголовка Cookie).
pub fn cookie_value(token: &str) -> String {
    token.bytes().map(|b| format!("{b:02x}")).collect()
}

/// Заголовок Set-Cookie для сессии дашборда.
pub fn session_cookie(token: &str) -> String {
    format!(
        "{DASHBOARD_COOKIE}={}; Path=/; Max-Age={DASHBOARD_COOKIE_MAX_AGE_SECS}; HttpOnly; Secure; SameSite=Strict",
        cookie_value(token)
    )
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .trim()
        .split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, v)| v.trim())
}

fn cookies(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (name.trim() == DASHBOARD_COOKIE).then_some(value.trim())
        })
}

/// Аутентификация запроса к дашборду: только заголовок `Authorization: Bearer` или
/// cookie сессии, выданная после входа через `/dashboard?token=...`.
pub fn is_authorized(expected: &str, headers: &HeaderMap) -> bool {
    let by_header =
        bearer(headers).is_some_and(|t| constant_time_eq(t.as_bytes(), expected.as_bytes()));
    let session = cookie_value(expected);
    let by_cookie = cookies(headers).any(|v| constant_time_eq(v.as_bytes(), session.as_bytes()));
    by_header | by_cookie
}

/// Адрес клиента: адрес сокета, а при `trust_proxy` — последний (добавленный нашим
/// обратным прокси) корректный адрес из `X-Forwarded-For`.
pub fn client_ip(headers: &HeaderMap, socket: Option<SocketAddr>, trust_proxy: bool) -> IpAddr {
    let socket_ip = socket.map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |s| s.ip());
    if !trust_proxy {
        return socket_ip;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|part| part.trim().parse::<IpAddr>().ok())
        .next_back()
        .unwrap_or(socket_ip)
}

struct Bucket {
    tokens: f64,
    updated: Instant,
}

/// Token bucket на IP: ёмкость `per_minute`, пополнение `per_minute` токенов в минуту.
pub struct RateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    buckets: Mutex<HashMap<IpAddr, Bucket>>,
}

impl RateLimiter {
    /// `per_minute == 0` отключает ограничение.
    pub fn new(per_minute: u32) -> Self {
        Self {
            capacity: f64::from(per_minute),
            refill_per_sec: f64::from(per_minute) / 60.0,
            buckets: Mutex::default(),
        }
    }

    pub fn allow(&self, ip: IpAddr, now: Instant) -> bool {
        if self.capacity <= 0.0 {
            return true;
        }
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if buckets.len() >= MAX_RATE_BUCKETS {
            let full = Duration::from_secs(60);
            buckets.retain(|_, b| now.saturating_duration_since(b.updated) < full);
            if buckets.len() >= MAX_RATE_BUCKETS {
                buckets.clear();
            }
        }
        let bucket = buckets.entry(ip).or_insert(Bucket {
            tokens: self.capacity,
            updated: now,
        });
        let elapsed = now.saturating_duration_since(bucket.updated).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        bucket.updated = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Нормализация текста алерта для дедупликации: числа, hex и UUID (любой фрагмент
/// из букв/цифр/`-`/`_`, содержащий цифру) заменяются на `#`, регистр понижается,
/// пробелы схлопываются.
pub fn normalize_alert(text: &str) -> String {
    fn flush(run: &mut String, out: &mut String) {
        if run.chars().any(|c| c.is_ascii_digit()) {
            out.push('#');
        } else {
            out.push_str(&run.to_lowercase());
        }
        run.clear();
    }
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let mut run = String::new();
        for c in word.chars() {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                run.push(c);
            } else {
                flush(&mut run, &mut out);
                out.extend(c.to_lowercase());
            }
        }
        flush(&mut run, &mut out);
    }
    out
}

struct DedupEntry {
    sent_at: Instant,
    suppressed: u64,
}

/// Подавление повторов алертов с одинаковым нормализованным текстом в окне времени.
pub struct AlertDedup {
    window: Duration,
    seen: HashMap<String, DedupEntry>,
}

impl AlertDedup {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            seen: HashMap::new(),
        }
    }

    /// Возвращает текст для отправки или `None`, если это повтор в окне.
    /// После окна в отправляемый текст добавляется счётчик подавленных повторов.
    pub fn admit(&mut self, text: &str, now: Instant) -> Option<String> {
        if self.window.is_zero() {
            return Some(text.to_string());
        }
        let window = self.window;
        if self.seen.len() >= MAX_DEDUP_KEYS {
            self.seen
                .retain(|_, e| now.saturating_duration_since(e.sent_at) < window);
        }
        let key = normalize_alert(text);
        match self.seen.get_mut(&key) {
            Some(entry) if now.saturating_duration_since(entry.sent_at) < window => {
                entry.suppressed += 1;
                None
            }
            Some(entry) => {
                let suppressed = std::mem::take(&mut entry.suppressed);
                entry.sent_at = now;
                Some(if suppressed > 0 {
                    format!(
                        "{text}\n(похожих алертов подавлено за {} мин: {suppressed})",
                        window.as_secs() / 60
                    )
                } else {
                    text.to_string()
                })
            }
            None => {
                self.seen.insert(
                    key,
                    DedupEntry {
                        sent_at: now,
                        suppressed: 0,
                    },
                );
                Some(text.to_string())
            }
        }
    }
}

pub const PH_EMAIL: &str = "<email>";
pub const PH_MARK: &str = "<КМ>";
pub const PH_PHONE: &str = "<телефон>";
pub const PH_INN: &str = "<ИНН>";
pub const PH_NUMBER: &str = "<число>";
pub const PH_NAME: &str = "<ФИО>";

const GS: char = '\u{1d}';

fn split_punct(token: &str) -> (&str, &str, &str) {
    let lead = |c: char| matches!(c, '(' | '[' | '"' | '\'' | '«' | '<');
    let trail = |c: char| {
        matches!(
            c,
            ',' | ';' | ':' | '!' | '?' | ')' | ']' | '"' | '\'' | '»' | '.'
        )
    };
    let core_start = token.len() - token.trim_start_matches(lead).len();
    let rest = &token[core_start..];
    let core = rest.trim_end_matches(trail);
    (&token[..core_start], core, &rest[core.len()..])
}

fn is_email(core: &str) -> bool {
    core.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
    })
}

fn is_marking_code(core: &str) -> bool {
    if core.contains(GS) {
        return true;
    }
    let b = core.as_bytes();
    if b.len() >= 16 && b.starts_with(b"01") && b[2..16].iter().all(u8::is_ascii_digit) {
        return true;
    }
    core.chars().count() >= 20
        && core.chars().any(|c| c.is_ascii_digit())
        && core
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-'))
}

/// Проход по словам: e-mail и коды маркировки.
fn scrub_tokens(text: &str) -> String {
    text.split_whitespace()
        .map(|token| {
            let (lead, core, trail) = split_punct(token);
            if is_email(core) {
                format!("{lead}{PH_EMAIL}{trail}")
            } else if is_marking_code(core) {
                format!("{lead}{PH_MARK}{trail}")
            } else {
                token.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Посимвольный проход: телефоны, ИНН и цифровые последовательности от 6 цифр
/// (в том числе разбитые пробелами/дефисами, как номер карты). Hex-литералы `0x...`
/// (коды ошибок) сохраняются.
fn scrub_digits(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < n {
        let c = chars[i];
        let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
        if c == '0'
            && !prev_alnum
            && matches!(chars.get(i + 1), Some('x' | 'X'))
            && chars.get(i + 2).is_some_and(char::is_ascii_hexdigit)
        {
            let mut j = i + 2;
            while j < n && chars[j].is_ascii_hexdigit() {
                j += 1;
            }
            out.extend(&chars[i..j]);
            i = j;
            continue;
        }
        let plus = c == '+' && chars.get(i + 1).is_some_and(char::is_ascii_digit);
        if !(c.is_ascii_digit() || plus) {
            out.push(c);
            i += 1;
            continue;
        }
        let start = i;
        let mut j = if plus { i + 1 } else { i };
        let mut end = j;
        let mut digits = Vec::new();
        let mut separated = false;
        let mut pending_seps = 0;
        while j < n {
            let ch = chars[j];
            if ch.is_ascii_digit() {
                if pending_seps > 0 {
                    separated = true;
                }
                pending_seps = 0;
                digits.push(ch);
                j += 1;
                end = j;
            } else if matches!(ch, ' ' | '-' | '(' | ')') && pending_seps < 2 {
                pending_seps += 1;
                j += 1;
            } else {
                break;
            }
        }
        let d = digits.len();
        let contiguous = !separated && !plus;
        let phone_prefix = matches!(digits.first(), Some('7' | '8'));
        let replacement = if contiguous && (d == 10 || d == 12) {
            Some(PH_INN)
        } else if (d == 11 && phone_prefix) || (d == 10 && !contiguous) {
            Some(PH_PHONE)
        } else if d >= 6 {
            Some(PH_NUMBER)
        } else {
            None
        };
        match replacement {
            Some(ph) => out.push_str(ph),
            None => out.extend(&chars[start..end]),
        }
        i = end;
    }
    out
}

fn is_name_word(core: &str) -> bool {
    let mut chars = core.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let rest: Vec<char> = chars.collect();
    first.is_alphabetic()
        && first.is_uppercase()
        && !rest.is_empty()
        && rest.iter().any(|c| c.is_alphabetic())
        && rest
            .iter()
            .all(|c| (c.is_alphabetic() && c.is_lowercase()) || *c == '-')
}

fn is_initials(token: &str) -> bool {
    let core = token.trim_end_matches([',', ';', ':', '!', '?', ')']);
    let chars: Vec<char> = core.chars().collect();
    !chars.is_empty()
        && chars.len().is_multiple_of(2)
        && chars
            .chunks(2)
            .all(|p| p[0].is_alphabetic() && p[0].is_uppercase() && p[1] == '.')
}

/// Проход по словам: два и более подряд идущих слова с заглавной буквы (или инициалы) —
/// вероятное ФИО.
fn scrub_names(text: &str) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let mut j = i;
        let mut words = 0;
        while j < tokens.len() {
            let (_, core, _) = split_punct(tokens[j]);
            if is_name_word(core) {
                words += 1;
            } else if !is_initials(tokens[j]) {
                break;
            }
            j += 1;
            // Конец предложения/перечисления обрывает ФИО.
            if tokens[j - 1].ends_with([',', ';', ':', '!', '?']) {
                break;
            }
        }
        if j - i >= 2 && words >= 1 {
            let (lead, _, _) = split_punct(tokens[i]);
            let last = tokens[j - 1];
            let trail = if is_initials(last) {
                &last[last.trim_end_matches([',', ';', ':', '!', '?', ')']).len()..]
            } else {
                split_punct(last).2
            };
            out.push(format!("{lead}{PH_NAME}{trail}"));
            i = j;
        } else {
            out.push(tokens[i].to_string());
            i += 1;
        }
    }
    out.join(" ")
}

/// Заменитель адреса `схема://…`.
pub const PH_URL: &str = "<URL>";

/// Адреса вида `схема://…` целиком (до пробела) заменяются на [`PH_URL`]: в пути и
/// параметрах бывают токены, логины и адреса.
pub fn strip_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        let scheme_len = rest[..pos]
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            .count();
        let after = &rest[pos + 3..];
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        out.push_str(&rest[..pos - scheme_len]);
        out.push_str(PH_URL);
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Серверная очистка ПДн. `names` включает эвристику ФИО (для свободного текста
/// сообщений; для идентификаторов вида `RegisterCheck` не применяется).
/// Адреса `схема://…` удаляются целиком.
pub fn scrub_pii(text: &str, names: bool) -> String {
    let text = scrub_digits(&scrub_tokens(&strip_urls(text)));
    if names {
        scrub_names(&text)
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    const TOKEN: &str = "0123456789abcdef-secret";

    #[test]
    fn dashboard_token_requires_min_length() {
        assert_eq!(dashboard_token_from(None), None);
        assert_eq!(dashboard_token_from(Some(String::new())), None);
        assert_eq!(dashboard_token_from(Some("change-me-secret".into())), None);
        assert_eq!(dashboard_token_from(Some("short-token".into())), None);
        assert_eq!(dashboard_token_from(Some("   x   ".repeat(3))), None);
        assert_eq!(
            dashboard_token_from(Some(format!(" {TOKEN} "))).as_deref(),
            Some(TOKEN)
        );
    }

    #[test]
    fn constant_time_eq_is_functionally_correct() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(TOKEN.as_bytes(), TOKEN.as_bytes()));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"\x00", b"\x80"));
    }

    fn headers(
        name: header::HeaderName,
        value: &str,
    ) -> Result<HeaderMap, Box<dyn std::error::Error>> {
        let mut h = HeaderMap::new();
        h.insert(name, HeaderValue::from_str(value)?);
        Ok(h)
    }

    #[test]
    fn auth_accepts_only_bearer_and_session_cookie() -> Result<(), Box<dyn std::error::Error>> {
        assert!(!is_authorized(TOKEN, &HeaderMap::new()));
        assert!(is_authorized(
            TOKEN,
            &headers(header::AUTHORIZATION, &format!("Bearer {TOKEN}"))?
        ));
        assert!(is_authorized(
            TOKEN,
            &headers(header::AUTHORIZATION, &format!("bearer {TOKEN}"))?
        ));
        assert!(!is_authorized(
            TOKEN,
            &headers(header::AUTHORIZATION, "Bearer wrong-token-0000000")?
        ));
        assert!(!is_authorized(
            TOKEN,
            &headers(header::AUTHORIZATION, &format!("Basic {TOKEN}"))?
        ));
        // Старый заголовок больше не принимается.
        let mut legacy = HeaderMap::new();
        legacy.insert("x-dashboard-token", HeaderValue::from_str(TOKEN)?);
        assert!(!is_authorized(TOKEN, &legacy));
        let cookie = format!("a=b; {DASHBOARD_COOKIE}={}", cookie_value(TOKEN));
        assert!(is_authorized(TOKEN, &headers(header::COOKIE, &cookie)?));
        // Cookie с сырым токеном (не hex) не подходит.
        let raw = format!("{DASHBOARD_COOKIE}={TOKEN}");
        assert!(!is_authorized(TOKEN, &headers(header::COOKIE, &raw)?));
        Ok(())
    }

    #[test]
    fn session_cookie_is_hardened() {
        let c = session_cookie(TOKEN);
        for attr in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
            assert!(c.contains(attr), "{attr}");
        }
        assert!(!c.contains(TOKEN));
    }

    #[test]
    fn client_ip_trusts_forwarded_for_only_when_enabled() -> Result<(), Box<dyn std::error::Error>>
    {
        let socket: SocketAddr = "10.0.0.1:5555".parse()?;
        let h = headers(
            header::HeaderName::from_static("x-forwarded-for"),
            "1.1.1.1, 203.0.113.7",
        )?;
        assert_eq!(client_ip(&h, Some(socket), false), socket.ip());
        assert_eq!(
            client_ip(&h, Some(socket), true),
            "203.0.113.7".parse::<IpAddr>()?
        );
        assert_eq!(
            client_ip(&HeaderMap::new(), Some(socket), true),
            socket.ip()
        );
        let bad = headers(
            header::HeaderName::from_static("x-forwarded-for"),
            "garbage",
        )?;
        assert_eq!(client_ip(&bad, Some(socket), true), socket.ip());
        Ok(())
    }

    #[test]
    fn rate_limiter_blocks_after_burst_and_refills() -> Result<(), Box<dyn std::error::Error>> {
        let limiter = RateLimiter::new(60);
        let a: IpAddr = "192.0.2.1".parse()?;
        let b: IpAddr = "192.0.2.2".parse()?;
        let t0 = Instant::now();
        for _ in 0..60 {
            assert!(limiter.allow(a, t0));
        }
        assert!(!limiter.allow(a, t0));
        assert!(
            limiter.allow(b, t0),
            "лимит считается отдельно для каждого IP"
        );
        assert!(limiter.allow(a, t0 + Duration::from_secs(1)));
        assert!(!limiter.allow(a, t0 + Duration::from_secs(1)));
        let unlimited = RateLimiter::new(0);
        for _ in 0..1000 {
            assert!(unlimited.allow(a, t0));
        }
        Ok(())
    }

    #[test]
    fn normalize_alert_masks_variable_parts() {
        assert_eq!(
            normalize_alert(
                "Ошибка   0x1F на  ККТ 12345\nUUID 550e8400-e29b-41d4-a716-446655440000"
            ),
            "ошибка # на ккт # uuid #"
        );
        assert_eq!(normalize_alert("Код 7"), normalize_alert("код 42"));
        assert_ne!(normalize_alert("Нет связи"), normalize_alert("Нет бумаги"));
    }

    #[test]
    fn dedup_suppresses_repeats_within_window() {
        let mut d = AlertDedup::new(Duration::from_secs(1800));
        let t0 = Instant::now();
        assert!(d.admit("Ошибка 1", t0).is_some());
        assert_eq!(d.admit("ошибка   2", t0 + Duration::from_secs(60)), None);
        assert_eq!(d.admit("Ошибка 3", t0 + Duration::from_secs(1799)), None);
        assert!(d
            .admit("Другая ошибка", t0 + Duration::from_secs(10))
            .is_some());
        let after = d.admit("Ошибка 4", t0 + Duration::from_secs(1800));
        let after = after.unwrap_or_default();
        assert!(after.starts_with("Ошибка 4"));
        assert!(after.contains("подавлено за 30 мин: 2"), "{after}");
        assert_eq!(d.admit("Ошибка 5", t0 + Duration::from_secs(1801)), None);
        let mut off = AlertDedup::new(Duration::ZERO);
        assert!(off.admit("x", t0).is_some());
        assert!(off.admit("x", t0).is_some());
    }

    #[test]
    fn scrub_long_digit_sequences() {
        assert_eq!(
            scrub_pii("чек 123456 не найден", true),
            "чек <число> не найден"
        );
        assert_eq!(
            scrub_pii("карта 4276 1234 5678 9012", true),
            "карта <число>"
        );
        assert_eq!(
            scrub_pii("смена 12345 закрыта", true),
            "смена 12345 закрыта"
        );
        assert_eq!(scrub_pii("код 0x80070005", true), "код 0x80070005");
    }

    #[test]
    fn scrub_marking_codes() {
        let gs = format!("КМ 0104600439931256215Mt1Ac{GS}93Ab12 отклонён");
        assert_eq!(scrub_pii(&gs, true), "КМ <КМ> отклонён");
        assert_eq!(
            scrub_pii("код 0104600439931256215abcde отклонён", true),
            "код <КМ> отклонён"
        );
        assert_eq!(
            scrub_pii("токен dGVzdF9tYXJraW5nX2NvZGU5OTk= неверен", true),
            "токен <КМ> неверен"
        );
    }

    #[test]
    fn scrub_names() {
        assert_eq!(
            scrub_pii("кассир Иванов Иван Петрович открыл смену", true),
            "кассир <ФИО> открыл смену"
        );
        assert_eq!(
            scrub_pii("кассир Иванов И.И., смена", true),
            "кассир <ФИО>, смена"
        );
        assert_eq!(
            scrub_pii("cashier John Smith logged in", true),
            "cashier <ФИО> logged in"
        );
        assert_eq!(
            scrub_pii("Ошибка связи с ККТ АТОЛ", true),
            "Ошибка связи с ККТ АТОЛ"
        );
        assert_eq!(scrub_pii("Иванов Иван", false), "Иванов Иван");
    }

    #[test]
    fn scrub_emails() {
        assert_eq!(
            scrub_pii("чек на ivan.petrov@example.ru, отправлен", true),
            "чек на <email>, отправлен"
        );
        assert_eq!(scrub_pii("адрес @ не задан", true), "адрес @ не задан");
    }

    #[test]
    fn scrub_phones() {
        for phone in [
            "+7 (999) 123-45-67",
            "8 999 123 45 67",
            "89991234567",
            "+79991234567",
            "999-123-45-67",
        ] {
            assert_eq!(
                scrub_pii(&format!("тел {phone} занят"), true),
                "тел <телефон> занят",
                "{phone}"
            );
        }
    }

    #[test]
    fn scrub_inn() {
        assert_eq!(
            scrub_pii("ИНН 7707083893 неверен", true),
            "ИНН <ИНН> неверен"
        );
        assert_eq!(
            scrub_pii("ИНН 500100732259 неверен", true),
            "ИНН <ИНН> неверен"
        );
    }

    #[test]
    fn scrub_keeps_error_template() {
        let msg = "Ошибка ККТ: код 12 (нет бумаги), команда RegisterCheck, версия 0.6.12";
        assert_eq!(scrub_pii(msg, true), msg);
        let pii = format!(
            "Ошибка ККТ: код 12, кассир Петров Пётр, тел +7 912 000-11-22, ИНН 7707083893, КМ 0104600439931256215abc{GS}93xyz, e-mail a@b.ru"
        );
        assert_eq!(
            scrub_pii(&pii, true),
            "Ошибка ККТ: код 12, кассир <ФИО>, тел <телефон>, ИНН <ИНН>, КМ <КМ>, e-mail <email>"
        );
    }
}
