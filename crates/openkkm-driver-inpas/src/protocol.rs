use encoding_rs::WINDOWS_1251;
use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use std::collections::BTreeMap;
use std::time::Duration;

/// INPAS SmartSale (DualConnector SA) control characters.
pub const STX: u8 = 0x02;
pub const ETX: u8 = 0x03;
pub const EOT: u8 = 0x04;
pub const ENQ: u8 = 0x05;
pub const ACK: u8 = 0x06;
pub const NAK: u8 = 0x15;

/// SmartSale SA TLV tag numbers (matching INPAS DualConnector / SmartSale SA v2.2).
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
    pub const CARD_ENTRY_MODE_2: u8 = 23;
    pub const OPERATION_CODE: u8 = 25;
    pub const TERMINAL_TRX_ID: u8 = 26;
    pub const TERMINAL_ID: u8 = 27;
    pub const MERCHANT_ID: u8 = 28;
    pub const STATUS: u8 = 39;
    pub const KKT_RESULT: u8 = 51;
    pub const SLIP_NUMBER: u8 = 52;
    pub const COMMAND_MODE: u8 = 64;
    pub const COMMAND_MODE_2: u8 = 65;
    pub const COMMAND_RESULT: u8 = 67;
    pub const FILE_DATA: u8 = 70;
    pub const RECEIPT_DATA_76: u8 = 76;
    pub const COMMODITY_CODE: u8 = 80;
    pub const ADDITIONAL_DATA: u8 = 86;
    pub const MODEL_NO: u8 = 89;
    pub const RECEIPT_DATA_90: u8 = 90;
    pub const SLIP_NUMBER_108: u8 = 108;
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
}

impl SmartSaleMessage {
    pub fn new() -> Self {
        Self::default()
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
        let mut fields = BTreeMap::new();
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
            fields.insert(tag, data[..len].to_vec());
            data = &data[len..];
        }
        Ok(Self { fields })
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

/// Send an INPAS SmartSale frame with ACK/NAK retry loop (up to 3 attempts).
pub async fn send_frame(
    transport: &mut dyn ByteTransport,
    msg: &SmartSaleMessage,
    io_timeout: Duration,
) -> Result<()> {
    let frame = msg.encode_frame()?;
    for attempt in 1..=3 {
        transport.write_all(&frame, io_timeout).await?;
        let ack = transport.read_byte(io_timeout).await?;
        match ack {
            ACK => return Ok(()),
            NAK => {
                tracing::warn!(attempt, "INPAS terminal replied NAK (0x15), retrying frame");
                continue;
            }
            other => {
                tracing::warn!(
                    attempt,
                    byte = format!("0x{other:02X}"),
                    "Unexpected byte waiting for INPAS ACK"
                );
                if attempt == 3 {
                    return Err(OpenKkmError::Protocol {
                        protocol: "INPAS-SA".to_string(),
                        message: format!(
                            "Ожидался ACK (0x06) от терминала INPAS, получен 0x{other:02X}"
                        ),
                    });
                }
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
    let deadline = tokio::time::Instant::now() + timeout;

    for attempt in 1..=3 {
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

        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut len_buf = [0u8; 2];
        transport.read_exact(&mut len_buf, rem).await?;
        let payload_len = usize::from(u16::from_le_bytes(len_buf));

        let rem2 = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut body_and_crc = vec![0u8; payload_len + 2];
        transport.read_exact(&mut body_and_crc, rem2).await?;

        let mut header_and_body = Vec::with_capacity(3 + payload_len);
        header_and_body.push(STX);
        header_and_body.extend_from_slice(&len_buf);
        header_and_body.extend_from_slice(&body_and_crc[..payload_len]);

        let expected_crc = crc16_inpas(&header_and_body);
        let got_crc = u16::from_le_bytes([
            body_and_crc[payload_len],
            body_and_crc[payload_len + 1],
        ]);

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
    send_frame(transport, request, io_timeout).await?;
    receive_frame(transport, command_timeout).await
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

        let res = run_command(&mut mock, &req, Duration::from_secs(2), Duration::from_secs(5))
            .await
            .unwrap_or_else(|e| unreachable!("unexpected err: {e}"));

        assert_eq!(res.get_str(tags::RESPONSE_CODE_HOST).as_deref(), Some("00"));
        assert_eq!(res.get_str(tags::TEXT_RESPONSE).as_deref(), Some("ОДОБРЕНО"));
        assert_eq!(res.get_str(tags::AUTHORIZATION_CODE).as_deref(), Some("A12345"));
    }
}
