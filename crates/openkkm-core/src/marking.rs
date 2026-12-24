use crate::api::{DataProductCode, GoodCodeData, ValidationPrResult};
use crate::config::PermitRegimConfig;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

const GS: char = '\x1d';

/// Один и тот же полный код для разрешительного режима и ККТ.
pub fn extract_unified_marking_code(good: &GoodCodeData) -> crate::Result<Option<String>> {
    let invalid = || crate::OpenKkmError::Marking("Некорректный полный код маркировки".into());
    let decoded = good
        .marking_code_base64
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            base64::engine::general_purpose::STANDARD
                .decode(s)
                .map_err(|_| invalid())
                .and_then(|bytes| String::from_utf8(bytes).map_err(|_| invalid()))
        })
        .transpose()?;
    let mut result = None;
    for raw in [
        good.try_bar_code.as_deref(),
        good.bar_code.as_deref(),
        decoded.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    {
        let parsed = parse_marking_code(raw);
        if !parsed.is_parsed {
            return Err(invalid());
        }
        if result
            .as_ref()
            .is_some_and(|prev| prev != &parsed.try_bar_code)
        {
            return Err(crate::OpenKkmError::Marking(
                "TryBarCode, BarCode и MarkingCodeBase64 содержат разные коды".into(),
            ));
        }
        result = Some(parsed.try_bar_code);
    }
    Ok(result)
}

/// Parse a scanned marking barcode (GS1 DataMatrix, EAN-8, EAN-13, ITF-14, Tobacco, Fur, EGAIS).
/// Used by `GetGoodCodeData` and `RegisterCheck` marking validation.
pub fn parse_marking_code(raw: &str) -> DataProductCode {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return DataProductCode {
            bar_code: raw.to_string(),
            is_parsed: false,
            product_code_type: "NotParse".to_string(),
            errors: if trimmed.is_empty() {
                "Пустой код маркировки"
            } else {
                "Недопустимые символы в коде маркировки"
            }
            .to_string(),
            ..Default::default()
        };
    }

    // Normalize common scanner representations of FNC1/GS (0x1D)
    let normalized = trimmed
        .replace("<FNC1>", "\x1d")
        .replace("<GS>", "\x1d")
        .replace("\\u001d", "\x1d");

    // 1. Check for Fur (КИЗ шуб: XX-XXXXXX-XXXXXXXXXX)
    if is_fur_code(&normalized) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(normalized.as_bytes());
        return DataProductCode {
            bar_code: raw.to_string(),
            is_parsed: true,
            representation_bar_code: normalized.clone(),
            cis: normalized.clone(),
            try_bar_code: normalized,
            contains_serial_number: true,
            marking_code_base64: b64,
            product_code_type: "Fur".to_string(),
            ..Default::default()
        };
    }

    // 2. Check for EGAIS-2 (68 chars) / EGAIS-3 (150 chars)
    if normalized.len() == 68 && normalized.chars().all(|c| c.is_ascii_alphanumeric()) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(normalized.as_bytes());
        return DataProductCode {
            bar_code: raw.to_string(),
            is_parsed: true,
            representation_bar_code: normalized.clone(),
            cis: normalized.clone(),
            try_bar_code: normalized,
            contains_serial_number: true,
            marking_code_base64: b64,
            product_code_type: "EGAIS2".to_string(),
            ..Default::default()
        };
    }
    if normalized.len() == 150 && normalized.chars().all(|c| c.is_ascii_alphanumeric()) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(normalized.as_bytes());
        return DataProductCode {
            bar_code: raw.to_string(),
            is_parsed: true,
            representation_bar_code: normalized.clone(),
            cis: normalized.clone(),
            try_bar_code: normalized,
            contains_serial_number: true,
            marking_code_base64: b64,
            product_code_type: "EGAIS3".to_string(),
            ..Default::default()
        };
    }

    // 3. Check for plain EAN-8 / EAN-13 / ITF-14 (all digits)
    if normalized.chars().all(|c| c.is_ascii_digit()) {
        match normalized.len() {
            8 if validate_gtin_check_digit(&normalized) => {
                let gtin = format!("000000{normalized}");
                let tag1162 = build_tag_1162_gtin_only(0x4508, &normalized);
                return DataProductCode {
                    bar_code: raw.to_string(),
                    is_parsed: true,
                    representation_bar_code: normalized.clone(),
                    ean: normalized.clone(),
                    gtin,
                    contains_serial_number: false,
                    tag_1162_base64: Some(
                        base64::engine::general_purpose::STANDARD.encode(tag1162),
                    ),
                    marking_code_base64: base64::engine::general_purpose::STANDARD
                        .encode(&normalized),
                    try_bar_code: normalized,
                    product_code_type: "EAN8".to_string(),
                    ..Default::default()
                };
            }
            13 if validate_gtin_check_digit(&normalized) => {
                let gtin = format!("0{normalized}");
                let tag1162 = build_tag_1162_gtin_only(0x450D, &normalized);
                return DataProductCode {
                    bar_code: raw.to_string(),
                    is_parsed: true,
                    representation_bar_code: normalized.clone(),
                    ean: normalized.clone(),
                    gtin,
                    contains_serial_number: false,
                    tag_1162_base64: Some(
                        base64::engine::general_purpose::STANDARD.encode(tag1162),
                    ),
                    marking_code_base64: base64::engine::general_purpose::STANDARD
                        .encode(&normalized),
                    try_bar_code: normalized,
                    product_code_type: "EAN13".to_string(),
                    ..Default::default()
                };
            }
            14 if validate_gtin_check_digit(&normalized) => {
                let tag1162 = build_tag_1162_gtin_only(0x490E, &normalized);
                return DataProductCode {
                    bar_code: raw.to_string(),
                    is_parsed: true,
                    representation_bar_code: normalized.clone(),
                    ean: normalized[1..].to_string(),
                    gtin: normalized.clone(),
                    contains_serial_number: false,
                    tag_1162_base64: Some(
                        base64::engine::general_purpose::STANDARD.encode(tag1162),
                    ),
                    marking_code_base64: base64::engine::general_purpose::STANDARD
                        .encode(&normalized),
                    try_bar_code: normalized,
                    product_code_type: "ITF14".to_string(),
                    ..Default::default()
                };
            }
            _ => {}
        }
    }

    // 4. Short Tobacco DataMatrix (29 chars: 14-digit GTIN + 7-char serial + 4-char MRC + 4-char crypto)
    if normalized.is_ascii()
        && normalized.len() == 29
        && normalized[..14].chars().all(|c| c.is_ascii_digit())
    {
        let gtin = normalized[..14].to_string();
        let serial = normalized[14..21].to_string();
        let cis = format!("{gtin}{serial}");
        let mut fields = BTreeMap::new();
        fields.insert("01".to_string(), gtin.clone());
        fields.insert("21".to_string(), serial.clone());
        let tag1162 = build_tag_1162_gs1(0x0005, &gtin, &serial);
        return DataProductCode {
            bar_code: raw.to_string(),
            is_parsed: true,
            representation_bar_code: format!("(01){gtin}(21){serial}"),
            ean: gtin.strip_prefix('0').unwrap_or(&gtin).to_string(),
            gtin,
            serial_number: serial,
            contains_serial_number: true,
            tag_1162_base64: Some(base64::engine::general_purpose::STANDARD.encode(tag1162)),
            marking_code_base64: base64::engine::general_purpose::STANDARD.encode(&normalized),
            cis,
            try_bar_code: normalized,
            data_bar_code: fields,
            product_code_type: "GS1".to_string(),
            ..Default::default()
        };
    }

    // 5. GS1 DataMatrix (with brackets `(01)...(21)...` or raw `01<14>21<sn>\x1d91...\x1d92...`)
    if let Some(parsed) = parse_gs1_datamatrix(raw, &normalized) {
        return parsed;
    }

    DataProductCode {
        bar_code: raw.to_string(),
        is_parsed: false,
        product_code_type: "NotParse".to_string(),
        errors: "Не удалось распознать формат кода маркировки".to_string(),
        ..Default::default()
    }
}

fn is_fur_code(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 3
        && parts[0].len() == 2
        && parts[1].len() == 6
        && parts[2].len() == 10
        && parts
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_alphanumeric()))
}

pub fn validate_gtin_check_digit(digits: &str) -> bool {
    if digits.len() < 2 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let bytes = digits.as_bytes();
    let check = bytes[bytes.len() - 1] - b'0';
    let mut sum = 0u32;
    for (idx, &b) in bytes[..bytes.len() - 1].iter().rev().enumerate() {
        let d = u32::from(b - b'0');
        sum += if idx % 2 == 0 { d * 3 } else { d };
    }
    let expected = ((10 - (sum % 10)) % 10) as u8;
    check == expected
}

fn parse_gs1_datamatrix(raw: &str, normalized: &str) -> Option<DataProductCode> {
    // Strip leading GS if scanner emitted FNC1 at position 0
    let s = normalized.trim_start_matches(GS);

    let (fields, try_bc) = if s.starts_with("(01)") {
        parse_gs1_bracketed(s)?
    } else {
        (parse_gs1_raw(s)?, s.to_owned())
    };

    let gtin = fields.get("01")?.clone();
    if gtin.len() != 14 || !gtin.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let serial = fields.get("21").cloned().unwrap_or_default();
    let contains_serial = !serial.is_empty();

    let mut repr = String::new();

    let ordered_ais = [
        "01", "21", "17", "10", "240", "7003", "8005", "91", "92", "93",
    ];
    for ai in ordered_ais {
        if let Some(val) = fields.get(ai) {
            repr.push_str(&format!("({ai}){val}"));
        }
    }
    for (k, v) in &fields {
        if !ordered_ais.contains(&k.as_str()) {
            repr.push_str(&format!("({k}){v}"));
        }
    }

    let cis = if contains_serial {
        format!("01{gtin}21{serial}")
    } else {
        format!("01{gtin}")
    };

    let tag1162 = build_tag_1162_gs1(0x444D, &gtin, &serial);
    let ean = gtin.strip_prefix('0').unwrap_or(&gtin).to_string();

    Some(DataProductCode {
        bar_code: raw.to_string(),
        is_parsed: true,
        representation_bar_code: repr,
        ean,
        gtin,
        serial_number: serial,
        contains_serial_number: contains_serial,
        tag_1162_base64: Some(base64::engine::general_purpose::STANDARD.encode(tag1162)),
        marking_code_base64: base64::engine::general_purpose::STANDARD.encode(&try_bc),
        cis,
        try_bar_code: try_bc,
        data_bar_code: fields,
        product_code_type: "GS1".to_string(),
        errors: String::new(),
    })
}

fn parse_gs1_bracketed(s: &str) -> Option<(BTreeMap<String, String>, String)> {
    let mut full = String::new();
    let mut map = BTreeMap::new();
    let mut rest = s;
    while !rest.is_empty() {
        rest = rest.strip_prefix('(')?;
        let close = rest.find(')')?;
        let ai = &rest[..close];
        rest = &rest[close + 1..];
        let next_open = rest.find('(').unwrap_or(rest.len());
        let val = rest[..next_open].trim_end_matches(GS);
        if !ai.bytes().all(|b| b.is_ascii_digit()) || !(2..=4).contains(&ai.len()) {
            return None;
        }
        full.push_str(ai);
        full.push_str(val);
        if next_open < rest.len()
            && (rest[..next_open].ends_with(GS) || !matches!(ai, "01" | "17" | "7003" | "8005"))
        {
            full.push(GS);
        }
        map.insert(ai.to_string(), val.to_string());
        rest = &rest[next_open..];
    }
    Some((map, full))
}

fn parse_gs1_raw(s: &str) -> Option<BTreeMap<String, String>> {
    if !s.is_ascii() || !s.starts_with("01") || s.len() < 16 {
        return None;
    }
    let mut map = BTreeMap::new();
    let gtin = &s[2..16];
    if !gtin.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    map.insert("01".to_string(), gtin.to_string());

    let mut rest = &s[16..];
    // Split on GS (0x1D) or space separator used by misconfigured scanners
    while !rest.is_empty() {
        rest = rest.trim_start_matches([GS, ' ']);
        if rest.is_empty() {
            break;
        }
        if let Some(after) = rest.strip_prefix("21") {
            let end = find_gs1_field_end(after, &["\x1d", " 91", " 92", " 93", " 240", " 8005"]);
            map.insert("21".to_string(), after[..end].to_string());
            rest = &after[end..];
        } else if let Some(after) = rest.strip_prefix("91") {
            let end = find_gs1_field_end(after, &["\x1d", " 92", " 93"]);
            // Standard AI 91 is 4 chars when no separator exists before 92
            let cut = if end == after.len() && after.len() > 6 && after[4..].starts_with("92") {
                4
            } else {
                end
            };
            map.insert("91".to_string(), after[..cut].to_string());
            rest = &after[cut..];
        } else if let Some(after) = rest.strip_prefix("92") {
            let end = find_gs1_field_end(after, &["\x1d"]);
            map.insert("92".to_string(), after[..end].to_string());
            rest = &after[end..];
        } else if let Some(after) = rest.strip_prefix("93") {
            let end = find_gs1_field_end(after, &["\x1d", " "]);
            map.insert("93".to_string(), after[..end].to_string());
            rest = &after[end..];
        } else if let Some(after) = rest.strip_prefix("17") {
            if after.len() >= 6 && after[..6].chars().all(|c| c.is_ascii_digit()) {
                map.insert("17".to_string(), after[..6].to_string());
                rest = &after[6..];
            } else {
                break;
            }
        } else if let Some(after) = rest.strip_prefix("10") {
            let end = find_gs1_field_end(after, &["\x1d", " "]);
            map.insert("10".to_string(), after[..end].to_string());
            rest = &after[end..];
        } else if let Some(after) = rest.strip_prefix("240") {
            let end = find_gs1_field_end(after, &["\x1d", " "]);
            map.insert("240".to_string(), after[..end].to_string());
            rest = &after[end..];
        } else if let Some(after) = rest.strip_prefix("8005") {
            if after.len() >= 6 {
                map.insert("8005".to_string(), after[..6].to_string());
                rest = &after[6..];
            } else {
                break;
            }
        } else {
            // Skip unknown segment until next GS
            let end = rest.find(GS).unwrap_or(rest.len());
            rest = &rest[end..];
        }
    }

    Some(map)
}

fn find_gs1_field_end(s: &str, markers: &[&str]) -> usize {
    let mut best = s.len();
    for m in markers {
        if let Some(pos) = s.find(m) {
            if pos < best {
                best = pos;
            }
        }
    }
    best
}

fn build_tag_1162_gtin_only(prefix: u16, digits: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.extend_from_slice(&prefix.to_be_bytes());
    let gtin_val: u64 = digits.parse().unwrap_or(0);
    let be = gtin_val.to_be_bytes();
    out.extend_from_slice(&be[2..8]); // 6-byte big-endian GTIN
    out
}

fn build_tag_1162_gs1(prefix: u16, gtin: &str, serial: &str) -> Vec<u8> {
    let mut out = build_tag_1162_gtin_only(prefix, gtin);
    out.extend_from_slice(serial.as_bytes());
    out
}

/// Client for Честный ЗНАК Permit Mode (Разрешительный режим — CDN + Local Module / ТС ПИоТ).
/// Supports live runtime reconfiguration, parallel CDN latency sorting (6h cache), automatic
/// failover to the Local Module, and FFD 1.2 tag 1265 (`UUID=...&Time=...`) generation.
pub struct PermitRegimClient {
    config: RwLock<PermitRegimConfig>,
    http: reqwest::Client,
    cached_cdn_hosts: RwLock<Option<(Instant, Vec<String>)>>,
}

#[derive(Debug, Deserialize)]
struct CdnInfoResponse {
    #[serde(default)]
    hosts: Vec<CdnHostItem>,
}

#[derive(Debug, Deserialize)]
struct CdnHostItem {
    host: String,
}

#[derive(Debug, Serialize)]
struct CodesCheckRequest<'a> {
    codes: &'a [String],
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodesCheckResponse {
    #[serde(default)]
    code: i32,
    #[serde(default)]
    description: String,
    #[serde(default)]
    req_id: Option<String>,
    #[serde(default)]
    req_timestamp: Option<u64>,
    #[serde(default)]
    codes: Vec<CheckedCodeItem>,
}

/// Format FFD 1.2 tag 1265 (`industryAttribute`) from Честный ЗНАК Permit Mode response fields.
/// Supports both online CDN (`UUID=...&Time=...`) and offline Local Module ЧЗ (`UUID=...&Time=...&Inst=...&Ver=...`).
pub fn format_tag_1265(req_id: Option<&str>, req_timestamp: Option<u64>) -> Option<String> {
    format_tag_1265_full(req_id, req_timestamp, None, None)
}

pub fn format_tag_1265_full(
    req_id: Option<&str>,
    req_timestamp: Option<u64>,
    inst: Option<&str>,
    ver: Option<&str>,
) -> Option<String> {
    let id = req_id.map(str::trim).filter(|s| !s.is_empty())?;
    let mut out = format!("UUID={id}");
    if let Some(ts) = req_timestamp.filter(|&t| t > 0) {
        out.push_str(&format!("&Time={ts}"));
    }
    if let Some(i) = inst.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("&Inst={i}"));
    }
    if let Some(v) = ver.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("&Ver={v}"));
    }
    Some(out)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmChzResponse {
    #[serde(default)]
    req_id: Option<String>,
    #[serde(default)]
    req_timestamp: Option<u64>,
    #[serde(default)]
    inst: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    results: Vec<LmChzResultItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LmChzResultItem {
    cis: String,
    is_blocked: bool,
    #[serde(default, rename = "isGreyGTIN", alias = "isGreyGtin")]
    grey: bool,
    sold: bool,
    valid: bool,
}

impl LmChzResultItem {
    fn allowed(&self, is_return: bool) -> bool {
        self.valid && !self.is_blocked && !self.grey && (is_return || !self.sold)
    }
}

fn matching_item<'a, T>(
    items: &'a [T],
    cis: &str,
    full: &str,
    key: impl Fn(&T) -> &str,
) -> Option<&'a T> {
    let mut matches = items.iter().filter(|item| {
        let value = key(item);
        !value.is_empty() && (value == cis || value == full)
    });
    let item = matches.next()?;
    matches.next().is_none().then_some(item)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckedCodeItem {
    #[serde(default)]
    cis: String,
    #[serde(default)]
    found: bool,
    #[serde(default)]
    valid: bool,
    #[serde(default)]
    verified: bool,
    #[serde(default)]
    realizable: bool,
    #[serde(default)]
    utilised: bool,
    is_blocked: bool,
    sold: bool,
}

impl PermitRegimClient {
    pub fn new(config: PermitRegimConfig) -> Self {
        let http = reqwest::Client::new();
        Self {
            config: RwLock::new(config),
            http,
            cached_cdn_hosts: RwLock::new(None),
        }
    }

    pub async fn config_snapshot(&self) -> PermitRegimConfig {
        self.config.read().await.clone()
    }

    pub async fn update_config(&self, next: PermitRegimConfig) {
        *self.config.write().await = next;
        // Clear cached CDN list when settings change (e.g. sandbox <-> prod or API key updated)
        *self.cached_cdn_hosts.write().await = None;
    }

    /// Validate a marking code via Permit Mode (CDN or Local Module ТС ПИоТ).
    /// Never blocks indefinitely: enforces strict timeout and returns clear diagnostics + tag 1265.
    pub async fn validate_code(&self, code: &DataProductCode) -> ValidationPrResult {
        self.check_code_for_operation(code, false).await
    }

    /// Для возврата ранее проданный товар допустим при успешных остальных проверках.
    pub async fn check_code_for_operation(
        &self,
        code: &DataProductCode,
        is_return: bool,
    ) -> ValidationPrResult {
        let cfg = self.config.read().await.clone();
        if !cfg.enabled {
            return ValidationPrResult {
                validation_result: true,
                validation_disabled: true,
                decryption_result: "Разрешительный режим отключен в настройках".to_string(),
                cis: code.cis.clone(),
                req_id: None,
                req_timestamp: None,
                industry_props: None,
                log: None,
            };
        }

        let check_str = if !code.try_bar_code.is_empty() {
            code.try_bar_code.clone()
        } else {
            code.cis.clone()
        };

        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(cfg.timeout_ms.min(1500));
        let online = async {
            let hosts = self.get_cdn_hosts(&cfg).await;
            for host in hosts
                .iter()
                .chain(cfg.local_module_url.iter().filter(|s| !s.trim().is_empty()))
            {
                if let Some(result) = self
                    .try_check_host(&cfg, host, &check_str, &code.cis, is_return)
                    .await
                {
                    return Some(result);
                }
            }
            None
        };
        if let Ok(Some(result)) = tokio::time::timeout_at(deadline, online).await {
            return result;
        }

        // 3. Automatic offline failover to CRPT Local Module ЧЗ (Локальный модуль ЧЗ, localhost:5995)
        if cfg.lm_chz_enabled && !cfg.lm_chz_url.trim().is_empty() {
            if let Some(res) = self
                .try_check_lm_chz(&cfg, &check_str, &code.cis, is_return)
                .await
            {
                return res;
            }
        }

        ValidationPrResult {
            validation_result: false,
            validation_disabled: false,
            decryption_result:
                "Исход проверки неизвестен: нет достоверного ответа ЧЗ, ТС ПИоТ или ЛМ ЧЗ"
                    .to_string(),
            cis: code.cis.clone(),
            req_id: None,
            req_timestamp: None,
            industry_props: None,
            log: Some(format!(
                "ТС ПИоТ={:?}, ЛМ ЧЗ={}",
                cfg.local_module_url, cfg.lm_chz_url
            )),
        }
    }

    /// Initialize CRPT Local Module ЧЗ (`POST /api/v1/init` with Basic Auth and organization X-API-KEY).
    pub async fn init_lm_chz(&self) -> std::result::Result<String, String> {
        let cfg = self.config.read().await.clone();
        let base = cfg.lm_chz_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("Не указан URL Локального модуля ЧЗ".to_string());
        }
        let token = cfg
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Сначала укажите и сохраните X-API-KEY Честного ЗНАКа".to_string())?;
        let url = format!("{base}/api/v1/init");
        let resp = self
            .http
            .post(&url)
            .timeout(Duration::from_millis(cfg.timeout_ms))
            .basic_auth(&cfg.lm_chz_user, Some(&cfg.lm_chz_password))
            .json(&serde_json::json!({ "token": token }))
            .send()
            .await
            .map_err(|e| format!("Локальный модуль ЧЗ ({base}) недоступен: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            Ok(format!(
                "Локальный модуль ЧЗ ({base}) инициализирован (HTTP {})",
                status.as_u16()
            ))
        } else {
            Err(format!(
                "ЛМ ЧЗ ответил HTTP {}: {}",
                status.as_u16(),
                text.trim()
            ))
        }
    }

    async fn try_check_lm_chz(
        &self,
        cfg: &PermitRegimConfig,
        code_to_check: &str,
        cis: &str,
        is_return: bool,
    ) -> Option<ValidationPrResult> {
        let base = cfg.lm_chz_url.trim().trim_end_matches('/');
        let url = format!("{base}/api/v1/cis/outCheck");
        let resp = self
            .http
            .post(&url)
            .timeout(Duration::from_millis(cfg.timeout_ms))
            .basic_auth(&cfg.lm_chz_user, Some(&cfg.lm_chz_password))
            .json(&serde_json::json!({ "cis_list": [code_to_check] }))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let parsed: LmChzResponse = resp.json().await.ok()?;
        let industry_props = format_tag_1265_full(
            parsed.req_id.as_deref(),
            parsed.req_timestamp,
            parsed.inst.as_deref(),
            parsed.version.as_deref(),
        );
        if let Some(item) = matching_item(&parsed.results, cis, code_to_check, |item| &item.cis) {
            let ok = item.allowed(is_return);
            let desc = if ok {
                "Офлайн-проверка пройдена в Локальном модуле ЧЗ [ЛМ ЧЗ]".to_string()
            } else {
                format!(
                    "Отклонено Локальным модулем ЧЗ (blocked={}, sold={}, grey={})",
                    item.is_blocked, item.sold, item.grey
                )
            };
            return Some(ValidationPrResult {
                validation_result: ok,
                validation_disabled: false,
                decryption_result: desc,
                cis: if item.cis.is_empty() {
                    cis.to_string()
                } else {
                    item.cis.clone()
                },
                req_id: parsed.req_id,
                req_timestamp: parsed.req_timestamp,
                industry_props,
                log: Some(format!("LM_CHZ={base}")),
            });
        }
        None
    }

    async fn get_cdn_hosts(&self, cfg: &PermitRegimConfig) -> Vec<String> {
        {
            let guard = self.cached_cdn_hosts.read().await;
            if let Some((ts, hosts)) = guard.as_ref() {
                if ts.elapsed() < Duration::from_secs(6 * 3600) && !hosts.is_empty() {
                    return hosts.clone();
                }
            }
        }

        let base = if cfg.sandbox {
            "https://markirovka.sandbox.crptech.ru"
        } else {
            "https://cdn.crpt.ru"
        };
        let url = format!("{base}/api/v4/true-api/cdn/info");
        let mut req = self.http.get(&url);
        if let Some(token) = &cfg.api_key {
            req = req.header("X-API-KEY", token);
        }

        if let Ok(resp) = req.send().await {
            if let Ok(info) = resp.json::<CdnInfoResponse>().await {
                let raw_hosts: Vec<String> = info.hosts.into_iter().map(|h| h.host).collect();
                if !raw_hosts.is_empty() {
                    let sorted = self.ping_and_sort_cdn_hosts(cfg, raw_hosts).await;
                    let mut guard = self.cached_cdn_hosts.write().await;
                    *guard = Some((Instant::now(), sorted.clone()));
                    return sorted;
                }
            }
        }

        vec![base.to_string()]
    }

    /// Concurrently ping CDN nodes (`/api/v4/true-api/cdn/health/check`) and sort fastest-first.
    async fn ping_and_sort_cdn_hosts(
        &self,
        cfg: &PermitRegimConfig,
        hosts: Vec<String>,
    ) -> Vec<String> {
        let mut set = tokio::task::JoinSet::new();
        for host in hosts {
            let http = self.http.clone();
            let key = cfg.api_key.clone();
            set.spawn(async move {
                let t0 = Instant::now();
                let url = format!(
                    "{}/api/v4/true-api/cdn/health/check",
                    host.trim_end_matches('/')
                );
                let mut req = http.get(&url);
                if let Some(k) = key {
                    req = req.header("X-API-KEY", k);
                }
                let ok = req
                    .send()
                    .await
                    .map(|r| r.status().is_success())
                    .unwrap_or(false);
                let ms = if ok {
                    t0.elapsed().as_millis() as u64
                } else {
                    u64::MAX
                };
                (ms, host)
            });
        }
        let mut ranked = Vec::new();
        while let Some(res) = set.join_next().await {
            if let Ok(pair) = res {
                ranked.push(pair);
            }
        }
        ranked.sort_by_key(|(ms, _)| *ms);
        ranked.into_iter().map(|(_, h)| h).collect()
    }

    async fn try_check_host(
        &self,
        cfg: &PermitRegimConfig,
        host: &str,
        code_to_check: &str,
        cis: &str,
        is_return: bool,
    ) -> Option<ValidationPrResult> {
        let url = format!("{}/api/v4/true-api/codes/check", host.trim_end_matches('/'));
        let body = CodesCheckRequest {
            codes: &[code_to_check.to_string()],
        };
        let mut req = self.http.post(&url).json(&body);
        if let Some(token) = &cfg.api_key {
            req = req.header("X-API-KEY", token);
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let parsed: CodesCheckResponse = resp.json().await.ok()?;
        let industry_props = format_tag_1265(parsed.req_id.as_deref(), parsed.req_timestamp);
        if let Some(item) = matching_item(&parsed.codes, cis, code_to_check, |item| &item.cis) {
            let ok = parsed.code == 0
                && item.found
                && item.valid
                && item.verified
                && item.realizable
                && !item.is_blocked
                && (is_return || !item.sold);
            let desc = if ok {
                "Код маркировки прошёл проверку в ЧЗ".to_string()
            } else {
                format!(
                    "Отклонено ЧЗ (found={}, valid={}, verified={}, realizable={}, utilised={}, blocked={}, sold={})",
                    item.found,
                    item.valid,
                    item.verified,
                    item.realizable,
                    item.utilised,
                    item.is_blocked,
                    item.sold
                )
            };
            return Some(ValidationPrResult {
                validation_result: ok,
                validation_disabled: false,
                decryption_result: desc,
                cis: if item.cis.is_empty() {
                    cis.to_string()
                } else {
                    item.cis.clone()
                },
                req_id: parsed.req_id,
                req_timestamp: parsed.req_timestamp,
                industry_props,
                log: Some(format!(
                    "CDN {host}: code={} {}",
                    parsed.code, parsed.description
                )),
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gs1_datamatrix_with_gs() {
        let bc = "010463010678999621VI3)2oZSN_nXf\x1d91EE06\x1d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk=";
        let parsed = parse_marking_code(bc);
        assert!(parsed.is_parsed);
        assert_eq!(parsed.product_code_type, "GS1");
        assert_eq!(parsed.gtin, "04630106789996");
        assert_eq!(parsed.ean, "4630106789996");
        assert_eq!(parsed.serial_number, "VI3)2oZSN_nXf");
        assert!(parsed.contains_serial_number);
        assert_eq!(parsed.cis, "010463010678999621VI3)2oZSN_nXf");
        assert!(!parsed.marking_code_base64.is_empty());
    }

    #[test]
    fn parses_gs1_with_fnc1_and_space_separators() {
        let bc = "<FNC1>0108691234567890211323424679<FNC1>1707011910AX785910BC";
        let parsed = parse_marking_code(bc);
        assert!(parsed.is_parsed);
        assert_eq!(parsed.gtin, "08691234567890");
        assert_eq!(parsed.serial_number, "1323424679");
        assert_eq!(
            parsed.data_bar_code.get("17").map(String::as_str),
            Some("070119")
        );
        assert_eq!(
            parsed.data_bar_code.get("10").map(String::as_str),
            Some("AX785910BC")
        );
    }

    #[test]
    fn validates_ean13_and_rejects_bad_check_digit() {
        assert!(validate_gtin_check_digit("4607009520100"));
        let ok = parse_marking_code("4607009520100");
        assert!(ok.is_parsed);
        assert_eq!(ok.product_code_type, "EAN13");
        assert!(!ok.contains_serial_number);

        assert!(!validate_gtin_check_digit("4607009520103"));
    }

    #[test]
    fn formats_ffd12_tag_1265_industry_props() {
        assert_eq!(
            format_tag_1265(Some("abc-123"), Some(1700000000000)).as_deref(),
            Some("UUID=abc-123&Time=1700000000000")
        );
        assert_eq!(
            format_tag_1265_full(
                Some("abc-123"),
                Some(1700000000000),
                Some("inst-01"),
                Some("1.4.0")
            )
            .as_deref(),
            Some("UUID=abc-123&Time=1700000000000&Inst=inst-01&Ver=1.4.0")
        );
        assert_eq!(format_tag_1265(None, Some(123)), None);
    }

    #[test]
    fn parses_fur_egais_tobacco_ean8_itf14_and_invalid_codes() {
        let fur = parse_marking_code("RU-430302-AAA1234567");
        assert!(fur.is_parsed);
        assert_eq!(fur.product_code_type, "Fur");

        let eg2 = parse_marking_code(&"A".repeat(68));
        assert!(eg2.is_parsed);
        assert_eq!(eg2.product_code_type, "EGAIS2");

        let eg3 = parse_marking_code(&"B".repeat(150));
        assert!(eg3.is_parsed);
        assert_eq!(eg3.product_code_type, "EGAIS3");

        let tob = parse_marking_code("00000046200314abc1234ABCD9999");
        assert!(tob.is_parsed);
        assert_eq!(tob.product_code_type, "GS1");
        assert_eq!(tob.gtin, "00000046200314");
        assert_eq!(tob.serial_number, "abc1234");

        let ean8 = parse_marking_code("96385074");
        assert!(ean8.is_parsed);
        assert_eq!(ean8.product_code_type, "EAN8");

        let empty = parse_marking_code("   ");
        assert!(!empty.is_parsed);
        assert_eq!(empty.product_code_type, "NotParse");
    }

    async fn spawn_mock_http_server(
        responder: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|_| unreachable!());
        let addr = listener.local_addr().unwrap_or_else(|_| unreachable!());
        let responder = std::sync::Arc::new(responder);
        let handle = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let resp_fn = std::sync::Arc::clone(&responder);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req_text = String::from_utf8_lossy(&buf[..n]);
                    let (code, body) = resp_fn(&req_text);
                    let reason = if code == 200 { "OK" } else { "ERR" };
                    let http = format!(
                        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(http.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn permit_regim_cascades_to_lm_chz_and_inits_with_basic_auth() {
        let (lm_url, handle) = spawn_mock_http_server(|req_text| {
            // Verify Basic Auth header `admin:secret` -> base64 `YWRtaW46c2VjcmV0`
            let has_basic = req_text
                .to_ascii_lowercase()
                .contains("authorization: basic ywrtaw46c2vjcmv0");
            if !has_basic {
                return (401, r#"{"error":"unauthorized"}"#.to_string());
            }
            if req_text.starts_with("POST /api/v1/init ") {
                if req_text.contains("test-x-api-key") {
                    return (200, r#"{"status":"initialized"}"#.to_string());
                }
                return (400, r#"{"error":"missing token"}"#.to_string());
            }
            if req_text.starts_with("POST /api/v1/cis/outCheck ") {
                if req_text.contains("BLOCKED") {
                    return (
                        200,
                        r#"{"reqId":"lm-req-blk","reqTimestamp":1712345000,"inst":"inst-99","version":"1.5.0","results":[{"cis":"010463010678999621BLOCKED","isBlocked":true,"sold":false,"valid":true}]}"#
                            .to_string(),
                    );
                }
                return (
                    200,
                    r#"{"reqId":"lm-req-ok","reqTimestamp":1712345678,"inst":"inst-99","version":"1.5.0","results":[{"cis":"010463010678999621OKCODE1","isBlocked":false,"sold":false,"valid":true}]}"#
                        .to_string(),
                );
            }
            (404, "{}".to_string())
        })
        .await;

        let cfg = PermitRegimConfig {
            enabled: true,
            sandbox: false,
            api_key: Some("test-x-api-key".to_string()),
            // Point TS PIoT to closed port so cascade falls through to LM CHZ
            local_module_url: Some("http://127.0.0.1:1".to_string()),
            lm_chz_enabled: true,
            lm_chz_url: lm_url.clone(),
            lm_chz_user: "admin".to_string(),
            lm_chz_password: "secret".to_string(),
            timeout_ms: 800,
        };
        let client = PermitRegimClient::new(cfg.clone());

        // 1. Test /api/v1/init with Basic Auth
        let init_res = client.init_lm_chz().await;
        assert!(init_res.is_ok(), "init_lm_chz failed: {init_res:?}");

        // 2. Test direct LM CHZ check (approved) -> tag 1265 includes Inst & Ver
        let ok_res = client
            .try_check_lm_chz(
                &cfg,
                "010463010678999621OKCODE1",
                "010463010678999621OKCODE1",
                false,
            )
            .await;
        assert!(ok_res.is_some());
        if let Some(r) = ok_res {
            assert!(r.validation_result);
            assert!(r.decryption_result.contains("ЛМ ЧЗ"));
            assert_eq!(
                r.industry_props.as_deref(),
                Some("UUID=lm-req-ok&Time=1712345678&Inst=inst-99&Ver=1.5.0")
            );
        }

        // 3. Test direct LM CHZ check (blocked) -> validation_result = false
        let blk_res = client
            .try_check_lm_chz(
                &cfg,
                "010463010678999621BLOCKED",
                "010463010678999621BLOCKED",
                false,
            )
            .await;
        assert!(blk_res.is_some());
        if let Some(r) = blk_res {
            assert!(!r.validation_result);
            assert!(r.decryption_result.contains("blocked=true"));
        }

        handle.abort();
    }

    #[test]
    fn backward_compatible_app_config_loads_legacy_toml() {
        let legacy_toml = r#"
[server]
port = 5893
bind_addr = "127.0.0.1"

[permit_regim]
enabled = true
sandbox = false
"#;
        let parsed: crate::config::AppConfig =
            toml::from_str(legacy_toml).unwrap_or_else(|e| unreachable!("legacy toml failed: {e}"));
        assert_eq!(parsed.server.port, 5893);
        assert!(parsed.permit_regim.enabled);
        assert!(parsed.permit_regim.lm_chz_enabled);
        assert_eq!(parsed.permit_regim.lm_chz_url, "http://127.0.0.1:5995");
        assert!(parsed.updater.auto_apply_only_when_shift_closed);
    }

    #[test]
    fn rejects_non_ascii_without_slicing_utf8() {
        for input in [
            "1234567890123Я12345678901234",
            "010123456789012Я21xx",
            "010463010678999621Я",
            "010463010678999691abc💡92",
            "💳",
        ] {
            assert!(!parse_marking_code(input).is_parsed);
        }
    }

    #[test]
    fn full_code_survives_unknown_fields_and_expiry() -> crate::Result<()> {
        let raw = "010463010678999621ABC<GS>17271231<GS>99XYZ<GS>91abcd<GS>92xyz";
        let full = raw.replace("<GS>", "\x1d");
        let parsed = parse_marking_code(raw);
        assert_eq!(parsed.try_bar_code, full);
        assert_eq!(
            parsed.marking_code_base64,
            base64::engine::general_purpose::STANDARD.encode(&full)
        );
        assert_ne!(
            parsed.tag_1162_base64.as_ref(),
            Some(&parsed.marking_code_base64)
        );
        let mut good = GoodCodeData {
            bar_code: Some(raw.into()),
            try_bar_code: Some(full.clone()),
            marking_code_base64: Some(parsed.marking_code_base64),
            ..Default::default()
        };
        assert_eq!(extract_unified_marking_code(&good)?, Some(full));
        good.bar_code = Some(raw.replace("XYZ", "XXX"));
        assert!(extract_unified_marking_code(&good).is_err());
        good.bar_code = None;
        good.marking_code_base64 = Some("???".into());
        assert!(extract_unified_marking_code(&good).is_err());
        assert_eq!(
            parse_marking_code("(01)04630106789996(21)ABC(17)271231").try_bar_code,
            "010463010678999621ABC\x1d17271231"
        );
        Ok(())
    }

    #[test]
    fn lm_requires_matching_complete_result() {
        let check = |json: &str, is_return| {
            let response = serde_json::from_str::<LmChzResponse>(json).ok()?;
            matching_item(&response.results, "abc", "abc", |i| &i.cis).map(|i| i.allowed(is_return))
        };
        for json in [
            r#"{"results":[]}"#,
            r#"{"results":[{}]}"#,
            r#"{"results":[{"cis":"abc","valid":true,"sold":false}]}"#,
            r#"{"results":[{"cis":"abc","isBlocked":false,"sold":false}]}"#,
            r#"{"results":[{"cis":"xyz","isBlocked":false,"valid":true,"sold":false}]}"#,
        ] {
            assert_eq!(check(json, false), None);
        }
        let sold = r#"{"results":[{"cis":"abc","isBlocked":false,"valid":true,"sold":true}]}"#;
        assert_eq!(check(sold, false), Some(false));
        assert_eq!(check(sold, true), Some(true));
        assert_eq!(check(&sold.replace("false", "true"), true), Some(false));
    }

    #[tokio::test]
    async fn online_deadline_is_shared_after_reconfiguration() -> std::io::Result<()> {
        let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", slow.local_addr()?);
        let client = PermitRegimClient::new(PermitRegimConfig::default());
        let (lm, handle) = spawn_mock_http_server(|_| (200,
            r#"{"results":[{"cis":"010463010678999621ABC","isBlocked":false,"valid":true,"sold":true}]}"#.into())).await;
        client
            .update_config(PermitRegimConfig {
                enabled: true,
                timeout_ms: 100,
                lm_chz_enabled: true,
                lm_chz_url: lm,
                local_module_url: Some(url.clone()),
                ..Default::default()
            })
            .await;
        *client.cached_cdn_hosts.write().await = Some((Instant::now(), vec![url; 5]));
        let start = Instant::now();
        let result = client
            .check_code_for_operation(&parse_marking_code("010463010678999621ABC"), true)
            .await;
        assert!(result.validation_result);
        assert!(start.elapsed() < Duration::from_millis(450));
        handle.abort();
        Ok(())
    }
}
