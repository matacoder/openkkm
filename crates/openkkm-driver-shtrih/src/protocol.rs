//! Pure-Rust Shtrih-M / Retail-01F / Elves-MF binary framing protocol:
//! `ENQ (0x05)` handshake -> `[STX 0x02][LEN][PAYLOAD...][LRC]` with `ACK (0x06)` / `NAK (0x15)`.

use encoding_rs::WINDOWS_1251;
use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use std::time::Duration;

pub const STX: u8 = 0x02;
pub const ENQ: u8 = 0x05;
pub const ACK: u8 = 0x06;
pub const NAK: u8 = 0x15;

/// Compute Shtrih-M LRC (XOR over `[LEN, payload...]`).
pub fn lrc_shtrih(len: u8, payload: &[u8]) -> u8 {
    let mut x = len;
    for &b in payload {
        x ^= b;
    }
    x
}

/// Encode a single Shtrih-M frame: `[STX][LEN][PAYLOAD...][LRC]`.
pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>> {
    if payload.is_empty() || payload.len() > 255 {
        return Err(OpenKkmError::Protocol {
            protocol: "ShtrihM".to_string(),
            message: format!("Некорректная длина команды Штрих-М: {} байт", payload.len()),
        });
    }
    let len = payload.len() as u8;
    let lrc = lrc_shtrih(len, payload);
    let mut frame = Vec::with_capacity(payload.len() + 3);
    frame.push(STX);
    frame.push(len);
    frame.extend_from_slice(payload);
    frame.push(lrc);
    Ok(frame)
}

/// Encode UTF-8 string into fixed-length CP1251 byte buffer (zero-padded).
pub fn encode_cp1251_fixed(s: &str, width: usize) -> Vec<u8> {
    let (cow, _, _) = WINDOWS_1251.encode(s);
    let mut out = vec![0u8; width];
    let take = cow.len().min(width);
    out[..take].copy_from_slice(&cow[..take]);
    out
}

/// Decode CP1251 bytes (trimming trailing NULs) into UTF-8.
pub fn decode_cp1251(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let (cow, _, _) = WINDOWS_1251.decode(&bytes[..end]);
    cow.trim().to_string()
}

/// Read one Shtrih-M response frame `[STX][LEN][PAYLOAD...][LRC]` and verify LRC.
pub async fn read_response_frame(
    transport: &mut dyn ByteTransport,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(OpenKkmError::Timeout {
                timeout_ms: timeout.as_millis() as u64,
                context: "Ожидание STX (0x02) от ККТ Штрих-М".into(),
            });
        }
        let b = transport.read_byte(deadline - now).await?;
        if b == STX {
            break;
        }
    }

    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
    let len = transport.read_byte(rem).await?;
    let mut payload = vec![0u8; usize::from(len)];
    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
    transport.read_exact(&mut payload, rem).await?;

    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
    let got_lrc = transport.read_byte(rem).await?;
    let calc_lrc = lrc_shtrih(len, &payload);
    if got_lrc != calc_lrc {
        let _ = transport.write_all(&[NAK], Duration::from_millis(200)).await;
        return Err(OpenKkmError::Protocol {
            protocol: "ShtrihM".to_string(),
            message: format!("Ошибка LRC кадра Штрих-М: получено 0x{got_lrc:02X}, ожидалось 0x{calc_lrc:02X}"),
        });
    }

    let _ = transport.write_all(&[ACK], Duration::from_millis(200)).await;
    Ok(payload)
}

/// Execute a full Shtrih-M transaction with ENQ resynchronization and retries.
/// Returns the raw response payload (starting with command byte(s) + error code + fields).
pub async fn exchange_command(
    transport: &mut dyn ByteTransport,
    payload: &[u8],
    io_timeout: Duration,
) -> Result<Vec<u8>> {
    let frame = encode_frame(payload)?;
    let mut last_err = None;

    for attempt in 1..=3 {
        transport.purge_rx().await;
        // 1. Send ENQ (0x05): KKT replies NAK (0x15) when ready, or ACK (0x06) if a stale response is pending
        if let Err(e) = transport.write_all(&[ENQ], io_timeout).await {
            last_err = Some(e);
            continue;
        }
        match transport.read_byte(io_timeout).await {
            Ok(NAK) => {}
            Ok(ACK) => {
                // Drain stale previous response frame so KKT returns to idle state
                let _ = read_response_frame(transport, io_timeout).await;
            }
            Ok(other) => {
                tracing::debug!(attempt, byte = other, "Unexpected Shtrih-M ENQ byte");
            }
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        }

        // 2. Send command frame and expect ACK (0x06)
        if let Err(e) = transport.write_all(&frame, io_timeout).await {
            last_err = Some(e);
            continue;
        }
        match transport.read_byte(io_timeout).await {
            Ok(ACK) => {}
            Ok(NAK) => {
                last_err = Some(OpenKkmError::Protocol {
                    protocol: "ShtrihM".to_string(),
                    message: "ККТ Штрих-М ответила NAK на команду".into(),
                });
                continue;
            }
            Ok(other) => {
                last_err = Some(OpenKkmError::Protocol {
                    protocol: "ShtrihM".to_string(),
                    message: format!("Неожиданный байт подтверждения Штрих-М: 0x{other:02X}"),
                });
                continue;
            }
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        }

        // 3. Read response frame
        match read_response_frame(transport, io_timeout).await {
            Ok(resp) => return Ok(resp),
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| OpenKkmError::Protocol {
        protocol: "ShtrihM".to_string(),
        message: "ККТ Штрих-М не ответила после 3 попыток".into(),
    }))
}

/// Human-readable Russian error description for common Shtrih-M error codes.
pub fn describe_shtrih_error(code: u8) -> &'static str {
    match code {
        0x00 => "Ошибок нет",
        0x33 => "Некорректные параметры в команде",
        0x37 => "Команда не поддерживается в данной реализации ФР",
        0x4A => "Открыт чек — операция невозможна",
        0x4B => "Буфер чека переполнен",
        0x4E => "Смена превысила 24 часа — необходимо закрыть смену",
        0x4F => "Неверный пароль оператора/администратора",
        0x50 => "Идёт печать предыдущей команды",
        0x58 => "Ожидание команды продолжения печати",
        0x6B => "Нет чековой ленты (закончилась бумага)",
        0x72 => "Команда не поддерживается в данном подрежиме",
        0x73 => "Команда не поддерживается в данном режиме (возможно смена закрыта)",
        0x74 => "Ошибка ОЗУ ФР",
        0xC0 => "Ошибка ФН: неверное состояние ФН",
        0xC4 => "Смена закрыта — откройте смену",
        _ => "Ошибка ККТ Штрих-М",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_transport::mock::{MockAction, MockTransport};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn encodes_frame_and_verifies_lrc() {
        let f = encode_frame(&[0x11, 30, 0, 0, 0]).unwrap_or_default();
        assert_eq!(f[0], STX);
        assert_eq!(f[1], 5);
        assert_eq!(*f.last().unwrap_or(&0), lrc_shtrih(5, &[0x11, 30, 0, 0, 0]));
    }

    #[tokio::test]
    async fn exchanges_command_with_enq_nak_and_response() {
        let step = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&step);
        let mut mock = MockTransport::with_responder("shtrih-test", move |written| {
            let n = sc.fetch_add(1, Ordering::SeqCst);
            if written == [ENQ] {
                vec![MockAction::Bytes(vec![NAK])]
            } else if written.first() == Some(&STX) {
                let resp_frame = encode_frame(&[0x11, 0x00, 30, 0x02, 0x00]).unwrap_or_default();
                let mut combined = vec![ACK];
                combined.extend_from_slice(&resp_frame);
                let _ = n;
                vec![MockAction::Bytes(combined)]
            } else {
                vec![]
            }
        });
        let _ = mock.connect().await;
        let resp = exchange_command(&mut mock, &[0x11, 30, 0, 0, 0], Duration::from_secs(2))
            .await
            .unwrap_or_default();
        assert_eq!(resp, vec![0x11, 0x00, 30, 0x02, 0x00]);
    }
}
