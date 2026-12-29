use encoding_rs::WINDOWS_1251;
use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Верхняя граница тайм-аута команды, секунды (1 час): `Timeout` запроса больше не принимается.
pub const MAX_TIMEOUT_SECS: u64 = 3600;

/// Крайний срок ожидания без переполнения `Instant + Duration` (тайм-аут ограничен сверху).
pub fn deadline_after(timeout: Duration) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    now.checked_add(timeout.min(Duration::from_secs(MAX_TIMEOUT_SECS)))
        .unwrap_or(now)
}

/// INPAS SmartSale (DualConnector SA) control characters.
pub const STX: u8 = 0x02;
pub const ETX: u8 = 0x03;
pub const EOT: u8 = 0x04;
pub const ENQ: u8 = 0x05;
pub const ACK: u8 = 0x06;
pub const NAK: u8 = 0x15;

/// SmartSale SA TLV tag numbers (matching official INPAS DualConnector ISAPacket specification).
pub mod tags {
    pub const AMOUNT: u8 = 0;
    pub const ADDITIONAL_AMOUNT: u8 = 1;
    pub const CURRENCY_CODE: u8 = 4;
    pub const DATE_TIME_HOST: u8 = 6;
    pub const CARD_ENTRY_MODE: u8 = 8;
    pub const PAN: u8 = 10;
    pub const AUTHORIZATION_CODE: u8 = 13;
    pub const REFERENCE_NUMBER: u8 = 14;
    pub const RESPONSE_CODE_HOST: u8 = 15;
    pub const TEXT_RESPONSE: u8 = 19;
    pub const TERMINAL_DATE_TIME: u8 = 21;
    pub const TRX_ID: u8 = 23;
    pub const OPERATION_CODE: u8 = 25;
    pub const TERMINAL_TRX_ID: u8 = 26;
    pub const TERMINAL_ID: u8 = 27;
    pub const MERCHANT_ID: u8 = 28;
    pub const DEBIT_AMOUNT: u8 = 29;
    pub const DEBIT_COUNT: u8 = 30;
    pub const CREDIT_AMOUNT: u8 = 31;
    pub const CREDIT_COUNT: u8 = 32;
    pub const STATUS: u8 = 39;
    pub const VOID_CREDIT_AMOUNT: u8 = 51;
    pub const VOID_CREDIT_COUNT: u8 = 52;
    pub const DEVICE_SER_NUMBER: u8 = 63;
    pub const COMMAND_MODE: u8 = 64;
    pub const COMMAND_MODE_2: u8 = 65;
    pub const COMMAND_RESULT: u8 = 67;
    pub const FILE_DATA: u8 = 70;
    pub const CASHIER_REQUEST: u8 = 76;
    pub const CASHIER_RESPONSE: u8 = 77;
    pub const COMMODITY_CODE: u8 = 80;
    pub const ADDITIONAL_DATA: u8 = 86;
    pub const MODEL_NO: u8 = 89;
    pub const RECEIPT_DATA_90: u8 = 90;
    pub const SLIP_NUMBER_108: u8 = 108;
}

/// Maximum valid INPAS SA frame payload size (protects against random `0x02` noise bytes).
pub const MAX_PAYLOAD_LEN: usize = 16_384;

/// Result of `send_frame` on the serial/TCP link layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// Terminal acknowledged frame with `ACK (0x06)`.
    Acked,
    /// Terminal sent `ENQ (0x05)` (wants to transmit); host replied `ACK (0x06)` without re-sending!
    TerminalEnq,
    /// Terminal immediately started an incoming frame with `STX (0x02)` (caller must parse without waiting for STX).
    IncomingStx,
}

/// SmartSale SA Operation Codes (Tag 25).
pub mod ops {
    pub const SALE: &str = "1";
    pub const PRE_AUTH: &str = "2";
    pub const CANCEL: &str = "4";
    pub const TEST_LINK: &str = "26";
    pub const RETURN: &str = "29";
    pub const EMERGENCY_REVERSAL: &str = "53";
    pub const SETTLEMENT: &str = "59";
    pub const SERVICE: &str = "63";
}

/// Операции, меняющие деньги (продажа, возврат, отмена, преавторизация/подтверждение,
/// аварийная отмена): неизвестный исход по ним — всегда `Indeterminate`.
pub fn is_financial_op(op: &str) -> bool {
    matches!(
        op,
        ops::SALE | ops::RETURN | ops::CANCEL | ops::PRE_AUTH | ops::EMERGENCY_REVERSAL
    )
}

/// Операции, неизвестный исход которых после отправки запроса — `Indeterminate`: все
/// финансовые операции и сверка итогов (Settlement). Сверка закрывает банковскую смену на
/// терминале: при обрыве связи после отправки она могла пройти, и её повтор или
/// «закрытие смены без сверки» дают расхождение итогов.
pub fn is_outcome_sensitive_op(op: &str) -> bool {
    is_financial_op(op) || op == ops::SETTLEMENT
}

/// Противоречие полей результата ответа на сверку: среди статуса (39), кода хоста (15) и
/// результата команды (67) одни говорят «успешно», другие — «ошибка» (например, 39 = 1 и
/// 15 = 00, но 67 = 16) или нет ни статуса, ни кода хоста (только 67 = 0). Такой ответ не
/// подтверждает ни успех, ни отказ сверки.
pub fn settlement_reply_is_contradictory(reply: &SmartSaleMessage) -> bool {
    classify_settlement_reply(reply) == FinancialOutcome::Ambiguous
}

/// Классификация ответа на сверку итогов — правила в
/// [`openkkm_core::acquiring::classify_settlement_codes`].
pub fn classify_settlement_reply(reply: &SmartSaleMessage) -> FinancialOutcome {
    openkkm_core::acquiring::classify_settlement_codes(
        reply.get_str(tags::STATUS).as_deref(),
        reply.get_str(tags::RESPONSE_CODE_HOST).as_deref(),
        reply.get_str(tags::COMMAND_RESULT).as_deref(),
    )
}

/// Единственная точка классификации ответа операции `op` для всех вариантов подключения
/// (SA-протокол, DualConnector HTTP, DualConnector.dll): финансовые операции (оплата,
/// возврат, отмена, преавторизация, аварийная отмена) — по [`classify_financial_reply`],
/// сверка итогов — по [`classify_settlement_reply`]. `None` — операция, исход которой не
/// классифицируется (тест связи, сервисные команды).
pub fn classify_operation_reply(op: &str, reply: &SmartSaleMessage) -> Option<FinancialOutcome> {
    if is_financial_op(op) {
        Some(classify_financial_reply(reply))
    } else if op == ops::SETTLEMENT {
        Some(classify_settlement_reply(reply))
    } else {
        None
    }
}

pub use openkkm_core::acquiring::{host_code_is_ok, FinancialOutcome};

/// Единая классификация ответа на финансовую операцию для всех вариантов подключения
/// (SA-протокол, DualConnector HTTP, DualConnector.dll). Правила — в
/// [`openkkm_core::acquiring::classify_financial_codes_with_text`].
pub fn classify_financial_reply(reply: &SmartSaleMessage) -> FinancialOutcome {
    openkkm_core::acquiring::classify_financial_codes_with_text(
        reply.get_str(tags::STATUS).as_deref(),
        reply.get_str(tags::RESPONSE_CODE_HOST).as_deref(),
        reply.get_str(tags::COMMAND_RESULT).as_deref(),
        reply.get_str(tags::TEXT_RESPONSE).as_deref(),
    )
}

/// Exact INPAS SmartSale SA CRC-16 (poly 0x8005, init 0x0000, MSB-first, byte-swapped output).
pub fn crc16_inpas(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &byte in data {
        let mut cur = byte;
        for _ in 0..8 {
            let bit_in = (cur & 0x80) != 0;
            let bit_15 = (crc & 0x8000) != 0;
            let fb = bit_in ^ bit_15;
            let b14 = ((crc & 0x4000) != 0) ^ fb;
            let b1 = ((crc & 0x0002) != 0) ^ fb;

            crc <<= 1;
            cur <<= 1;

            if fb {
                crc |= 0x0001;
            }
            if b1 {
                crc |= 0x0004;
            } else {
                crc &= 0xFFFB;
            }
            if b14 {
                crc |= 0x8000;
            } else {
                crc &= 0x7FFF;
            }
        }
    }
    crc.swap_bytes()
}

/// SmartSale SA TLV message container.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmartSaleMessage {
    pub fields: BTreeMap<u8, Vec<u8>>,
    /// Поля, встретившиеся в ответе несколько раз с разными значениями (кроме фрагментов
    /// слипа, тег 90). В ответе финансовой операции любое такое поле (сумма, код операции,
    /// TerminalID, RRN, код авторизации, поля результата) делает исход неизвестным.
    pub conflicting: BTreeSet<u8>,
}

/// Поля результата операции: повтор с другим значением делает исход неизвестным и для
/// нефинансовых операций.
pub const RESULT_TAGS: [u8; 3] = [tags::STATUS, tags::RESPONSE_CODE_HOST, tags::COMMAND_RESULT];

impl SmartSaleMessage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Добавляет поле разобранного ответа. Повтор поля с другим значением отмечается как
    /// противоречие (первое значение не перезаписывается последним молча).
    pub fn push_reply_field(&mut self, tag: u8, val: Vec<u8>) {
        if tag != tags::RECEIPT_DATA_90 {
            if let Some(prev) = self.fields.get(&tag) {
                if prev.trim_ascii() != val.trim_ascii() {
                    self.conflicting.insert(tag);
                }
            }
        }
        self.fields.insert(tag, val);
    }

    /// Противоречивые поля, значимые для операции: для финансовой — любые, для
    /// нефинансовой — только поля результата.
    pub fn conflicts_for(&self, financial: bool) -> BTreeSet<u8> {
        self.conflicting
            .iter()
            .copied()
            .filter(|tag| financial || RESULT_TAGS.contains(tag))
            .collect()
    }

    pub fn set_str(&mut self, tag: u8, val: &str) {
        let (encoded, _, _) = WINDOWS_1251.encode(val);
        self.fields.insert(tag, encoded.into_owned());
    }

    pub fn set_bytes(&mut self, tag: u8, val: Vec<u8>) {
        self.fields.insert(tag, val);
    }

    pub fn get_str(&self, tag: u8) -> Option<String> {
        self.fields.get(&tag).map(|b| {
            let (decoded, _, _) = WINDOWS_1251.decode(b);
            decoded.into_owned()
        })
    }

    /// Encode TLV payload: `[tag: u8][len_lo: u8][len_hi: u8][value...]`.
    pub fn encode_tlv(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for (&tag, val) in &self.fields {
            let len = u16::try_from(val.len()).map_err(|_| OpenKkmError::Protocol {
                protocol: "INPAS-SA".to_string(),
                message: format!("Длина тега {tag} превышает 65535 байт"),
            })?;
            out.push(tag);
            out.push((len & 0xFF) as u8);
            out.push(((len >> 8) & 0xFF) as u8);
            out.extend_from_slice(val);
        }
        Ok(out)
    }

    /// Decode TLV payload into `SmartSaleMessage`.
    pub fn decode_tlv(mut data: &[u8]) -> Result<Self> {
        let mut msg = Self::new();
        while !data.is_empty() {
            if data.len() < 3 {
                return Err(OpenKkmError::Protocol {
                    protocol: "INPAS-SA".to_string(),
                    message: format!("Усечённый заголовок тега INPAS ({} байт)", data.len()),
                });
            }
            let tag = data[0];
            let len = usize::from(u16::from_le_bytes([data[1], data[2]]));
            data = &data[3..];
            if data.len() < len {
                return Err(OpenKkmError::Protocol {
                    protocol: "INPAS-SA".to_string(),
                    message: format!(
                        "Усечённое значение тега INPAS {tag}: ожидалось {len}, получено {}",
                        data.len()
                    ),
                });
            }
            if matches!(tag, tags::OPERATION_CODE | tags::TERMINAL_ID | tags::AMOUNT)
                && msg.fields.contains_key(&tag)
            {
                return Err(OpenKkmError::Protocol {
                    protocol: "INPAS-SA".into(),
                    message: format!("Повторный тег INPAS {tag}"),
                });
            }
            msg.push_reply_field(tag, data[..len].to_vec());
            data = &data[len..];
        }
        Ok(msg)
    }

    /// Wrap TLV payload in INPAS SA wire frame:
    /// `[STX(0x02)][len_lo][len_hi][payload...][crc_lo][crc_hi]` where `crc = crc16_inpas(STX..payload)`.
    pub fn encode_frame(&self) -> Result<Vec<u8>> {
        let tlv = self.encode_tlv()?;
        let len = u16::try_from(tlv.len()).map_err(|_| OpenKkmError::Protocol {
            protocol: "INPAS-SA".to_string(),
            message: "Размер кадра INPAS превышает 65535 байт".to_string(),
        })?;
        let mut frame = Vec::with_capacity(3 + tlv.len() + 2);
        frame.push(STX);
        frame.push((len & 0xFF) as u8);
        frame.push(((len >> 8) & 0xFF) as u8);
        frame.extend_from_slice(&tlv);

        let crc = crc16_inpas(&frame);
        frame.push((crc & 0xFF) as u8);
        frame.push(((crc >> 8) & 0xFF) as u8);
        Ok(frame)
    }
}

/// Send an INPAS SmartSale frame with strict ACK/NAK handling:
/// - `ACK (0x06)` -> accepted.
/// - `ENQ (0x05)` -> terminal initiates transmission; reply `ACK (0x06)` and NEVER resend financial frame!
/// - `STX (0x02)` -> terminal immediately started response frame; hand over to `receive_frame_ex(already_saw_stx = true)`.
/// - `EOT (0x04)` -> ignore trailing end-of-transmission from previous session and keep reading.
/// - `NAK (0x15)` -> retry frame up to 3 attempts.
pub async fn send_frame(
    transport: &mut dyn ByteTransport,
    msg: &SmartSaleMessage,
    io_timeout: Duration,
) -> Result<SendOutcome> {
    let frame = msg.encode_frame()?;
    let uncertain = |reason: String| {
        OpenKkmError::Indeterminate(format!("INPAS: {reason}. Не повторяйте операцию до сверки"))
    };
    // Если соединение уже закрыто, ни один байт кадра не уйдёт: это обычная ошибка транспорта,
    // а не «неизвестный исход».
    if !transport.is_connected() {
        return Err(OpenKkmError::Transport {
            endpoint: transport.endpoint(),
            message: "Соединение с терминалом INPAS закрыто до отправки кадра".to_string(),
        });
    }
    for attempt in 1..=3 {
        transport
            .write_all(&frame, io_timeout)
            .await
            .map_err(|e| uncertain(e.to_string()))?;
        let deadline = deadline_after(io_timeout);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return Err(uncertain("истекло время ожидания ACK".into()));
            }
            let ack = tokio::time::timeout_at(deadline, transport.read_byte(rem))
                .await
                .map_err(|_| uncertain("истекло время ожидания ACK".into()))?
                .map_err(|e| uncertain(e.to_string()))?;
            match ack {
                ACK => return Ok(SendOutcome::Acked),
                ENQ => {
                    tracing::info!(
                        attempt,
                        "INPAS terminal sent ENQ (0x05) instead of ACK; replying ACK without resending frame"
                    );
                    transport
                        .write_all(&[ACK], rem)
                        .await
                        .map_err(|e| uncertain(e.to_string()))?;
                    return Ok(SendOutcome::TerminalEnq);
                }
                STX => {
                    tracing::info!(
                        attempt,
                        "INPAS terminal immediately started STX (0x02) frame; handing off to receiver"
                    );
                    return Ok(SendOutcome::IncomingStx);
                }
                EOT => {
                    tracing::debug!(
                        attempt,
                        "Ignoring trailing EOT (0x04) while awaiting INPAS ACK"
                    );
                    continue;
                }
                NAK => {
                    tracing::warn!(attempt, "INPAS terminal replied NAK (0x15), retrying frame");
                    break;
                }
                other => return Err(uncertain(format!("вместо ACK получен байт 0x{other:02X}"))),
            }
        }
    }
    Err(OpenKkmError::Protocol {
        protocol: "INPAS-SA".to_string(),
        message: "Терминал INPAS отклонил кадр (3x NAK)".to_string(),
    })
}

/// Receive an INPAS SmartSale response frame, verify CRC-16, and send ACK (or NAK on bad CRC).
pub async fn receive_frame(
    transport: &mut dyn ByteTransport,
    timeout: Duration,
) -> Result<SmartSaleMessage> {
    receive_frame_ex(transport, Duration::from_secs(5), timeout, false).await
}

/// Receive an INPAS SmartSale response frame with bounded `io_timeout` for header/body reads
/// and optional `already_saw_stx` (when `send_frame` saw `STX` directly).
pub async fn receive_frame_ex(
    transport: &mut dyn ByteTransport,
    io_timeout: Duration,
    timeout: Duration,
    mut already_saw_stx: bool,
) -> Result<SmartSaleMessage> {
    let deadline = deadline_after(timeout);

    for attempt in 1..=3 {
        if !already_saw_stx {
            // Wait for STX (0x02) — terminal may send ENQ or stay silent while user enters PIN
            loop {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    return Err(OpenKkmError::Timeout {
                        timeout_ms: timeout.as_millis() as u64,
                        context: "Ожидание ответа (STX) от терминала INPAS".to_string(),
                    });
                }
                let b = transport.read_byte(rem).await?;
                if b == STX {
                    break;
                }
                if b == ENQ {
                    let _ = transport.write_all(&[ACK], Duration::from_secs(2)).await;
                }
            }
        }
        already_saw_stx = false;

        let rem = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(io_timeout);
        if rem.is_zero() {
            return Err(OpenKkmError::Timeout {
                timeout_ms: timeout.as_millis() as u64,
                context: "Тайм-аут чтения длины кадра INPAS".to_string(),
            });
        }
        let mut len_buf = [0u8; 2];
        if transport.read_exact(&mut len_buf, rem).await.is_err() {
            let _ = transport.write_all(&[NAK], Duration::from_secs(2)).await;
            continue;
        }
        let payload_len = usize::from(u16::from_le_bytes(len_buf));
        if payload_len > MAX_PAYLOAD_LEN {
            tracing::warn!(
                attempt,
                payload_len,
                "INPAS frame length exceeds limit ({MAX_PAYLOAD_LEN}); resynchronizing"
            );
            let _ = transport.write_all(&[NAK], Duration::from_secs(2)).await;
            continue;
        }

        let rem2 = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(io_timeout.max(Duration::from_secs(10)));
        let mut body_and_crc = vec![0u8; payload_len + 2];
        if transport.read_exact(&mut body_and_crc, rem2).await.is_err() {
            let _ = transport.write_all(&[NAK], Duration::from_secs(2)).await;
            continue;
        }

        let mut header_and_body = Vec::with_capacity(3 + payload_len);
        header_and_body.push(STX);
        header_and_body.extend_from_slice(&len_buf);
        header_and_body.extend_from_slice(&body_and_crc[..payload_len]);

        let expected_crc = crc16_inpas(&header_and_body);
        let got_crc =
            u16::from_le_bytes([body_and_crc[payload_len], body_and_crc[payload_len + 1]]);

        if got_crc != expected_crc {
            tracing::warn!(
                attempt,
                got = format!("0x{got_crc:04X}"),
                expected = format!("0x{expected_crc:04X}"),
                "INPAS CRC16 mismatch, sending NAK"
            );
            let _ = transport.write_all(&[NAK], Duration::from_secs(2)).await;
            continue;
        }

        let _ = transport.write_all(&[ACK], Duration::from_secs(2)).await;
        return SmartSaleMessage::decode_tlv(&body_and_crc[..payload_len]);
    }

    Err(OpenKkmError::Protocol {
        protocol: "INPAS-SA".to_string(),
        message: "Ошибка CRC16 при приёме ответа INPAS (3 попытки)".to_string(),
    })
}

/// Full SmartSale command exchange: purge RX, send request, receive response.
pub async fn run_command(
    transport: &mut dyn ByteTransport,
    request: &SmartSaleMessage,
    io_timeout: Duration,
    command_timeout: Duration,
) -> Result<SmartSaleMessage> {
    transport.purge_rx().await;
    // `purge_rx` мог обнаружить EOF и закрыть соединение — переподключаемся до записи.
    transport.ensure_connected(3).await?;
    let outcome = send_frame(transport, request, io_timeout).await?;
    let reply = receive_frame_ex(
        transport,
        io_timeout,
        command_timeout,
        outcome == SendOutcome::IncomingStx,
    )
    .await?;
    validate_reply(request, &reply)?;
    Ok(reply)
}

pub(crate) fn validate_reply(request: &SmartSaleMessage, reply: &SmartSaleMessage) -> Result<()> {
    let mismatch = |field: &str| {
        OpenKkmError::Indeterminate(format!("Ответ INPAS не соответствует запросу ({field})"))
    };
    let op = request.get_str(tags::OPERATION_CODE).unwrap_or_default();
    let actual = reply.get_str(tags::OPERATION_CODE);
    let financial = !matches!(op.as_str(), ops::SERVICE | ops::TEST_LINK);
    let conflicts = reply.conflicts_for(financial);
    if !conflicts.is_empty() {
        let list = conflicts
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let text =
            format!("в ответе INPAS поле ({list}) встречается несколько раз с разными значениями");
        return Err(if financial {
            OpenKkmError::Indeterminate(format!(
                "{text} — исход операции неизвестен, сверьте операцию на терминале"
            ))
        } else {
            OpenKkmError::Protocol {
                protocol: "INPAS".into(),
                message: text,
            }
        });
    }
    if (financial || actual.is_some()) && actual.as_deref() != Some(op.as_str()) {
        return Err(mismatch("код операции"));
    }
    if let Some(expected) = request.get_str(tags::TERMINAL_ID) {
        let tid = reply.get_str(tags::TERMINAL_ID);
        if (financial || tid.is_some()) && tid.as_deref() != Some(expected.as_str()) {
            return Err(mismatch("TerminalID"));
        }
    }
    if financial
        && request.fields.contains_key(&tags::AMOUNT)
        && !reply.fields.contains_key(&tags::AMOUNT)
    {
        return Err(mismatch("нет суммы"));
    }
    if let (Some(expected), Some(actual)) =
        (request.get_str(tags::AMOUNT), reply.get_str(tags::AMOUNT))
    {
        let amount = expected.parse::<u64>().map_err(|_| mismatch("сумма"))?;
        if actual.parse::<u64>().ok() != Some(amount) {
            return Err(mismatch("сумма"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_transport::mock::{MockAction, MockTransport};

    #[test]
    fn tlv_and_frame_crc16_roundtrip() {
        let mut msg = SmartSaleMessage::new();
        msg.set_str(tags::AMOUNT, "15050");
        msg.set_str(tags::CURRENCY_CODE, "643");
        msg.set_str(tags::OPERATION_CODE, ops::SALE);
        msg.set_str(tags::TERMINAL_ID, "00000001");
        msg.set_str(tags::MODEL_NO, "EFT:SW:OpenKKM;0.1;;SA:;2;");

        let frame = msg.encode_frame().unwrap_or_default();
        assert_eq!(frame[0], STX);
        let len = usize::from(u16::from_le_bytes([frame[1], frame[2]]));
        assert_eq!(frame.len(), 3 + len + 2);

        let calc = crc16_inpas(&frame[..3 + len]);
        let stored = u16::from_le_bytes([frame[3 + len], frame[3 + len + 1]]);
        assert_eq!(calc, stored);

        let decoded = SmartSaleMessage::decode_tlv(&frame[3..3 + len]).unwrap_or_default();
        assert_eq!(decoded.get_str(tags::AMOUNT).as_deref(), Some("15050"));
        assert_eq!(decoded.get_str(tags::OPERATION_CODE).as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn unexpected_byte_never_replays_sale() -> Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let mut mock = MockTransport::with_responder("noise", move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            vec![MockAction::Bytes(vec![EOT, 0x55])]
        });
        mock.connect().await?;
        let mut sale = SmartSaleMessage::new();
        sale.set_str(tags::OPERATION_CODE, ops::SALE);
        assert!(send_frame(&mut mock, &sale, Duration::from_secs(1))
            .await
            .is_err());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn rejects_unrelated_approvals() {
        let mut sale = SmartSaleMessage::new();
        sale.set_str(tags::OPERATION_CODE, ops::SALE);
        sale.set_str(tags::AMOUNT, "100");
        sale.set_str(tags::TERMINAL_ID, "123");
        // Эталон: верные код операции, TID и сумма — ответ принимается.
        let mut good = SmartSaleMessage::new();
        good.set_str(tags::STATUS, "1");
        good.set_str(tags::OPERATION_CODE, ops::SALE);
        good.set_str(tags::TERMINAL_ID, "123");
        good.set_str(tags::AMOUNT, "0100");
        assert!(validate_reply(&sale, &good).is_ok());

        // Каждый случай отличается от эталона ровно одним полем.
        let mut no_op = good.clone();
        no_op.fields.remove(&tags::OPERATION_CODE);
        assert!(validate_reply(&sale, &no_op).is_err());
        for op in ["", ops::SERVICE, ops::RETURN] {
            let mut reply = good.clone();
            reply.set_str(tags::OPERATION_CODE, op);
            assert!(validate_reply(&sale, &reply).is_err(), "op={op}");
        }
        let mut no_amount = good.clone();
        no_amount.fields.remove(&tags::AMOUNT);
        assert!(validate_reply(&sale, &no_amount).is_err());
        let mut wrong_amount = good.clone();
        wrong_amount.set_str(tags::AMOUNT, "101");
        assert!(validate_reply(&sale, &wrong_amount).is_err());
        let mut wrong_tid = good.clone();
        wrong_tid.set_str(tags::TERMINAL_ID, "321");
        assert!(validate_reply(&sale, &wrong_tid).is_err());
    }

    /// Ревью: повтор поля результата с другим значением (39=1, затем 39=16) не должен молча
    /// превращаться в отказ последним значением — исход финансовой операции неизвестен.
    #[test]
    fn sa_repeated_result_field_is_indeterminate() -> Result<()> {
        let mut sale = SmartSaleMessage::new();
        sale.set_str(tags::OPERATION_CODE, ops::SALE);
        sale.set_str(tags::AMOUNT, "100");
        let tlv = |tag: u8, v: &str| {
            let mut out = vec![tag, v.len() as u8, 0];
            out.extend_from_slice(v.as_bytes());
            out
        };
        for (tag, first, second) in [
            (tags::STATUS, "1", "16"),
            (tags::RESPONSE_CODE_HOST, "00", "51"),
            (tags::COMMAND_RESULT, "0", "1"),
        ] {
            let mut payload = Vec::new();
            payload.extend(tlv(tags::OPERATION_CODE, ops::SALE));
            payload.extend(tlv(tags::AMOUNT, "100"));
            payload.extend(tlv(tags::STATUS, "1"));
            payload.extend(tlv(tags::RESPONSE_CODE_HOST, "00"));
            payload.extend(tlv(tag, first));
            payload.extend(tlv(tag, second));
            let reply = SmartSaleMessage::decode_tlv(&payload)?;
            assert!(reply.conflicting.contains(&tag), "tag={tag}");
            assert!(
                matches!(
                    validate_reply(&sale, &reply),
                    Err(OpenKkmError::Indeterminate(_))
                ),
                "tag={tag}"
            );
        }
        // Повтор с тем же значением — не противоречие.
        let mut payload = Vec::new();
        payload.extend(tlv(tags::OPERATION_CODE, ops::SALE));
        payload.extend(tlv(tags::AMOUNT, "100"));
        payload.extend(tlv(tags::STATUS, "1"));
        payload.extend(tlv(tags::STATUS, "1"));
        let reply = SmartSaleMessage::decode_tlv(&payload)?;
        assert!(validate_reply(&sale, &reply).is_ok());
        Ok(())
    }

    /// Ревью: противоречивый повтор любого тега (не только 39/15/67) в ответе финансовой
    /// операции — исход неизвестен; для нефинансовой операции значимы только поля результата.
    #[test]
    fn sa_any_repeated_field_is_indeterminate_for_financial_op() -> Result<()> {
        let tlv = |tag: u8, v: &str| {
            let mut out = vec![tag, v.len() as u8, 0];
            out.extend_from_slice(v.as_bytes());
            out
        };
        let mut sale = SmartSaleMessage::new();
        sale.set_str(tags::OPERATION_CODE, ops::SALE);
        sale.set_str(tags::AMOUNT, "100");
        for (tag, first, second) in [
            (tags::CURRENCY_CODE, "840", "643"),
            (tags::REFERENCE_NUMBER, "000000000001", "123456789012"),
            (tags::AUTHORIZATION_CODE, "999999", "A1B2C3"),
        ] {
            let mut payload = Vec::new();
            payload.extend(tlv(tags::OPERATION_CODE, ops::SALE));
            payload.extend(tlv(tags::AMOUNT, "100"));
            payload.extend(tlv(tags::STATUS, "1"));
            payload.extend(tlv(tag, first));
            payload.extend(tlv(tag, second));
            let reply = SmartSaleMessage::decode_tlv(&payload)?;
            assert!(reply.conflicting.contains(&tag), "tag={tag}");
            assert!(
                matches!(validate_reply(&sale, &reply), Err(OpenKkmError::Indeterminate(m)) if m.contains(&format!("({tag})"))),
                "tag={tag}"
            );
        }
        // Нефинансовая операция: повтор поля, не являющегося полем результата, — не ошибка.
        let mut service = SmartSaleMessage::new();
        service.set_str(tags::OPERATION_CODE, ops::SERVICE);
        let mut payload = Vec::new();
        payload.extend(tlv(tags::OPERATION_CODE, ops::SERVICE));
        payload.extend(tlv(tags::TEXT_RESPONSE, "1"));
        payload.extend(tlv(tags::TEXT_RESPONSE, "2"));
        let reply = SmartSaleMessage::decode_tlv(&payload)?;
        assert!(validate_reply(&service, &reply).is_ok());
        // Фрагменты слипа (тег 90) противоречием не считаются.
        let mut payload = Vec::new();
        payload.extend(tlv(tags::OPERATION_CODE, ops::SALE));
        payload.extend(tlv(tags::AMOUNT, "100"));
        payload.extend(tlv(tags::RECEIPT_DATA_90, "a"));
        payload.extend(tlv(tags::RECEIPT_DATA_90, "b"));
        let reply = SmartSaleMessage::decode_tlv(&payload)?;
        assert!(validate_reply(&sale, &reply).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn retries_on_nak_and_handles_fragmented_response() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let att_c = std::sync::Arc::clone(&attempts);

        let mut mock = MockTransport::with_responder("inpas-test", move |written| {
            // Single-byte ACK from host back to terminal -> no reply needed
            if written.len() == 1 && written[0] == ACK {
                return vec![];
            }
            let n = att_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                // First attempt: simulate NAK
                return vec![MockAction::Bytes(vec![NAK])];
            }
            // Second attempt: ACK + valid approved response frame
            let mut resp = SmartSaleMessage::new();
            resp.set_str(tags::OPERATION_CODE, ops::SALE);
            resp.set_str(tags::AMOUNT, "102");
            resp.set_str(tags::STATUS, "1");
            resp.set_str(tags::RESPONSE_CODE_HOST, "00");
            resp.set_str(tags::AUTHORIZATION_CODE, "A12345");
            resp.set_str(tags::REFERENCE_NUMBER, "000123456789");
            resp.set_str(tags::PAN, "4276****1234");
            resp.set_str(tags::TEXT_RESPONSE, "ОДОБРЕНО");
            resp.set_str(tags::RECEIPT_DATA_90, "=== СЛИП INPAS ===\r\nОДОБРЕНО\r\n");

            let mut bytes = vec![ACK];
            bytes.extend_from_slice(&resp.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        mock.set_max_read_chunk(5);
        let _ = mock.connect().await;

        let mut req = SmartSaleMessage::new();
        req.set_str(tags::AMOUNT, "102");
        req.set_str(tags::OPERATION_CODE, ops::SALE);

        let res = run_command(
            &mut mock,
            &req,
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .await
        .unwrap_or_else(|e| unreachable!("unexpected err: {e}"));

        assert_eq!(res.get_str(tags::RESPONSE_CODE_HOST).as_deref(), Some("00"));
        assert_eq!(
            res.get_str(tags::TEXT_RESPONSE).as_deref(),
            Some("ОДОБРЕНО")
        );
        assert_eq!(
            res.get_str(tags::AUTHORIZATION_CODE).as_deref(),
            Some("A12345")
        );
    }

    /// Эталон из каталога CRC (CRC-16/UMTS, она же CRC-16/BUYPASS: poly 0x8005, init 0,
    /// без отражения, xorout 0): check("123456789") = 0xFEE8. `crc16_inpas` возвращает значение
    /// с переставленными байтами, поэтому в кадре CRC идёт старшим байтом вперёд.
    #[test]
    fn crc16_matches_catalogue_check_value() {
        assert_eq!(crc16_inpas(b"123456789").swap_bytes(), 0xFEE8);
        let mut msg = SmartSaleMessage::new();
        msg.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
        let frame = msg.encode_frame().unwrap_or_default();
        let n = frame.len();
        let std_crc = crc16_inpas(&frame[..n - 2]).swap_bytes();
        assert_eq!([frame[n - 2], frame[n - 1]], std_crc.to_be_bytes());
    }

    #[tokio::test]
    async fn closed_link_before_send_is_transport_error_not_indeterminate() {
        let mut mock = MockTransport::new("closed");
        let mut sale = SmartSaleMessage::new();
        sale.set_str(tags::OPERATION_CODE, ops::SALE);
        let res = send_frame(&mut mock, &sale, Duration::from_millis(200)).await;
        assert!(
            matches!(res, Err(OpenKkmError::Transport { .. })),
            "{res:?}"
        );
        assert!(mock.sent_frames().is_empty());
    }

    #[tokio::test]
    async fn run_command_reconnects_after_eof_detected_by_purge() -> Result<()> {
        let mut mock = MockTransport::with_responder("eof-purge", |written| {
            if written.len() == 1 {
                return vec![];
            }
            let mut resp = SmartSaleMessage::new();
            resp.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
            resp.set_str(tags::COMMAND_RESULT, "0");
            let mut bytes = vec![ACK];
            bytes.extend_from_slice(&resp.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        mock.connect().await?;
        mock.set_disconnect_on_purge(true);
        let mut req = SmartSaleMessage::new();
        req.set_str(tags::OPERATION_CODE, ops::TEST_LINK);
        let reply = run_command(
            &mut mock,
            &req,
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .await?;
        assert_eq!(reply.get_str(tags::COMMAND_RESULT).as_deref(), Some("0"));
        Ok(())
    }
}
