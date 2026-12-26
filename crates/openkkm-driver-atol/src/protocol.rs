use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use std::time::Duration;

/// Atol Transport Protocol v5 control bytes.
pub const STX: u8 = 0xFE;
pub const ESC: u8 = 0xFD;
pub const ESC_STX: u8 = 0xEE;
pub const ESC_ESC: u8 = 0xED;

/// Atol Task Buffer commands.
pub const CMD_ADD: u8 = 0xC1;
pub const CMD_ACK: u8 = 0xC2;
pub const CMD_REQ: u8 = 0xC3;
pub const CMD_ABORT: u8 = 0xC4;

/// Atol Task Buffer status responses.
pub const STATE_PENDING: u8 = 0xA1;
pub const STATE_IN_PROGRESS: u8 = 0xA2;
pub const STATE_RESULT: u8 = 0xA3;
pub const STATE_ERROR: u8 = 0xA4;
pub const STATE_STOPPED: u8 = 0xA5;

/// Atol low-level transport error codes.
pub const ERR_OVERFLOW: u8 = 0xFE;
pub const ERR_ALREADY_EXISTS: u8 = 0xFD;
pub const ERR_NOT_FOUND: u8 = 0xEE;
pub const ERR_ILLEGAL_VALUE: u8 = 0xED;

pub const MAX_PAYLOAD_LEN: usize = 16_383; // 14-bit length limit

/// Наибольший размер JSON-задания в кадре ADD: тело кадра — `[CMD_ADD, флаги, задание...]`.
pub const MAX_TASK_LEN: usize = MAX_PAYLOAD_LEN - 2;

/// Проверяет, что JSON-задание размером `len` байт помещается в кадр ADD. Не помещается —
/// задание не может быть отправлено (исход определён: документ не формировался).
pub fn check_task_len(len: usize) -> Result<()> {
    if len > MAX_TASK_LEN {
        return Err(OpenKkmError::InvalidRequest(format!(
            "АТОЛ: задание ({len} байт) превышает лимит кадра протокола ККТ ({MAX_TASK_LEN} \
             байт) — сократите число позиций или реквизитов чека"
        )));
    }
    Ok(())
}

/// Внутренний код ошибки «TID занят чужим заданием» (не пересекается с кодами ККТ).
pub const TID_BUSY_CODE: i32 = -0xFD;

/// Внутренний код ошибки «не удалось убедиться, что TID свободен» (ADD не отправлялся).
pub const TID_CHECK_FAILED_CODE: i32 = -0xEE;

/// Верхняя граница тайм-аута команды, секунды (1 час): `Timeout` запроса больше не принимается.
pub const MAX_TIMEOUT_SECS: u64 = 3600;

/// Крайний срок ожидания без переполнения `Instant + Duration` (тайм-аут ограничен сверху).
pub fn deadline_after(timeout: Duration) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    now.checked_add(timeout.min(Duration::from_secs(MAX_TIMEOUT_SECS)))
        .unwrap_or(now)
}

/// Отправляет ACK; ошибка записи не прерывает операцию, но логируется:
/// неосвобождённый слот буфера приведёт к переполнению (0xFE) на следующих заданиях.
async fn send_ack(transport: &mut dyn ByteTransport, task_id: u8, io_timeout: Duration) {
    let result = match encode_frame(task_id, &[CMD_ACK]) {
        Ok(ack) => transport.write_all(&ack, io_timeout).await,
        Err(e) => Err(e),
    };
    if let Err(err) = result {
        tracing::warn!(task_id, %err, "АТОЛ: не удалось отправить ACK, слот буфера задач может остаться занят");
    }
}

/// Прерывает задание в буфере ККТ (ABORT). Ответ не требуется, ошибки логируются.
async fn send_abort(transport: &mut dyn ByteTransport, task_id: u8, io_timeout: Duration) {
    let result = match encode_frame(task_id, &[CMD_ABORT]) {
        Ok(frame) => transport.write_all(&frame, io_timeout).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => {
            // Ответ на ABORT считываем, чтобы он не попал в следующий обмен.
            let _ = read_frame(transport, io_timeout.min(Duration::from_millis(500))).await;
        }
        Err(err) => tracing::warn!(task_id, %err, "АТОЛ: не удалось отправить ABORT"),
    }
}

/// CRC-8 Dallas/Maxim (polynomial 0x31, initial value 0xFF) used by Atol Protocol v5.
pub fn crc8_atol(data: &[u8]) -> u8 {
    let mut crc: u8 = 0xFF;
    for &byte in data {
        crc ^= byte;
        for _ in 0..8 {
            if (crc & 0x80) != 0 {
                crc = (crc << 1) ^ 0x31;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Apply Atol v5 byte-stuffing: `0xFE -> 0xFD 0xEE`, `0xFD -> 0xFD 0xED`.
pub fn escape_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + 8);
    for &b in input {
        match b {
            STX => {
                out.push(ESC);
                out.push(ESC_STX);
            }
            ESC => {
                out.push(ESC);
                out.push(ESC_ESC);
            }
            other => out.push(other),
        }
    }
    out
}

/// Reverse Atol v5 byte-stuffing.
pub fn unescape_bytes(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == ESC {
            if i + 1 >= input.len() {
                return Err(OpenKkmError::Protocol {
                    protocol: "Atol5".to_string(),
                    message: "Незавершённая ESC-последовательность в кадре".to_string(),
                });
            }
            match input[i + 1] {
                ESC_STX => out.push(STX),
                ESC_ESC => out.push(ESC),
                other => {
                    return Err(OpenKkmError::Protocol {
                        protocol: "Atol5".to_string(),
                        message: format!("Неизвестный ESC-байт: 0x{other:02X}"),
                    });
                }
            }
            i += 2;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// Encode a single Atol v5 transport frame:
/// `[STX(0xFE)][LEN_LO(7b)][LEN_HI(7b)][escaped(TID + BODY + CRC8)]`.
pub fn encode_frame(tid: u8, body: &[u8]) -> Result<Vec<u8>> {
    if body.len() > MAX_PAYLOAD_LEN {
        return Err(OpenKkmError::Protocol {
            protocol: "Atol5".to_string(),
            message: format!(
                "Размер тела кадра ({} байт) превышает лимит {MAX_PAYLOAD_LEN}",
                body.len()
            ),
        });
    }
    let len = body.len();
    let len_lo = (len & 0x7F) as u8;
    let len_hi = ((len >> 7) & 0x7F) as u8;

    let mut raw_inner = Vec::with_capacity(1 + body.len() + 1);
    raw_inner.push(tid);
    raw_inner.extend_from_slice(body);
    let crc = crc8_atol(&raw_inner);
    raw_inner.push(crc);

    let escaped = escape_bytes(&raw_inner);
    let mut frame = Vec::with_capacity(3 + escaped.len());
    frame.push(STX);
    frame.push(len_lo);
    frame.push(len_hi);
    frame.extend_from_slice(&escaped);
    Ok(frame)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrame {
    pub tid: u8,
    pub body: Vec<u8>,
}

/// Read and verify a single Atol v5 frame from `transport`, resynchronizing past any
/// leading garbage bytes until `STX (0xFE)`.
pub async fn read_frame(
    transport: &mut dyn ByteTransport,
    timeout: Duration,
) -> Result<DecodedFrame> {
    let deadline = deadline_after(timeout);

    // 1. Resynchronize on STX (0xFE), ignoring leading noise
    let mut skipped = 0usize;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(OpenKkmError::Timeout {
                timeout_ms: timeout.as_millis() as u64,
                context: "Ожидание STX (0xFE) от ККТ АТОЛ".to_string(),
            });
        }
        let b = transport.read_byte(deadline - now).await?;
        if b == STX {
            break;
        }
        skipped += 1;
        if skipped > 4096 {
            return Err(OpenKkmError::Protocol {
                protocol: "Atol5".to_string(),
                message: "Превышен лимит мусорных байт до STX (0xFE)".to_string(),
            });
        }
    }

    // 2. Read 2-byte 14-bit length header
    let mut len_hdr = [0u8; 2];
    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
    transport.read_exact(&mut len_hdr, rem).await?;
    let body_len = usize::from(len_hdr[0] & 0x7F) | (usize::from(len_hdr[1] & 0x7F) << 7);
    if body_len > MAX_PAYLOAD_LEN {
        return Err(OpenKkmError::Protocol {
            protocol: "Atol5".to_string(),
            message: format!("Некорректная длина кадра АТОЛ: {body_len}"),
        });
    }

    // 3. Read unescaped inner bytes: TID (1) + BODY (body_len) + CRC8 (1)
    let expected_unescaped = 1 + body_len + 1;
    let mut inner = Vec::with_capacity(expected_unescaped);
    while inner.len() < expected_unescaped {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err(OpenKkmError::Timeout {
                timeout_ms: timeout.as_millis() as u64,
                context: format!(
                    "Тайм-аут чтения тела кадра АТОЛ ({}/{expected_unescaped} байт)",
                    inner.len()
                ),
            });
        }
        let b = transport.read_byte(rem).await?;
        if b == ESC {
            let rem2 = deadline.saturating_duration_since(tokio::time::Instant::now());
            let next = transport.read_byte(rem2).await?;
            match next {
                ESC_STX => inner.push(STX),
                ESC_ESC => inner.push(ESC),
                other => {
                    return Err(OpenKkmError::Protocol {
                        protocol: "Atol5".to_string(),
                        message: format!("Некорректный ESC-байт 0x{other:02X} в потоке АТОЛ"),
                    });
                }
            }
        } else {
            inner.push(b);
        }
    }

    let got_crc = *inner.last().ok_or_else(|| OpenKkmError::Protocol {
        protocol: "Atol5".to_string(),
        message: "Пустой внутренний буфер кадра".to_string(),
    })?;
    let payload_without_crc = &inner[..inner.len() - 1];
    let calc_crc = crc8_atol(payload_without_crc);
    if got_crc != calc_crc {
        return Err(OpenKkmError::Protocol {
            protocol: "Atol5".to_string(),
            message: format!(
                "Ошибка CRC8 кадра АТОЛ: получено 0x{got_crc:02X}, ожидалось 0x{calc_crc:02X}"
            ),
        });
    }

    Ok(DecodedFrame {
        tid: payload_without_crc[0],
        body: payload_without_crc[1..].to_vec(),
    })
}

/// High-level Atol v5 Task Buffer transaction:
/// 1. Sends `ADD (0xC1)` with `task_id` and `payload`.
/// 2. Polls `REQ (0xC3)` until `STATE_RESULT (0xA3)` or `STATE_ERROR (0xA4)`.
/// 3. Sends `ACK (0xC2)` to release the KKT task buffer slot (preventing buffer overflow!).
pub async fn execute_task_buffer(
    transport: &mut dyn ByteTransport,
    task_id: u8,
    payload: &[u8],
    io_timeout: Duration,
    total_timeout: Duration,
) -> Result<Vec<u8>> {
    tokio::time::timeout(total_timeout, async {
        transport.purge_rx().await;
        // Тело ADD: [CMD_ADD, flags, payload...]. Флаги 0x00 сохранены как есть: спецификация
        // транспортного протокола АТОЛ v5 (значение бита NeedResult) не зафиксирована в
        // docs/STANDARDS.md, а текущее значение подтверждено работой на реальных ККТ.
        let mut add_body = Vec::with_capacity(2 + payload.len());
        add_body.push(CMD_ADD);
        add_body.push(0x00);
        add_body.extend_from_slice(payload);
        let add_frame = encode_frame(task_id, &add_body)?;

        // Потеря ответа не означает, что касса не приняла задание.
        let req_frame = encode_frame(task_id, &[CMD_REQ])?;
        let add_timeout = io_timeout.min(total_timeout / 3);
        // До ADD убеждаемся, что TID свободен (REQ → «задание не найдено»). Иначе при потере
        // ответа на ADD результат REQ мог бы принадлежать заданию прошлого сеанса с тем же
        // TID, и наш чек получил бы реквизиты чужого документа.
        ensure_tid_free(transport, task_id, &req_frame, add_timeout, io_timeout).await?;
        let first = tokio::time::timeout(add_timeout, async {
            transport.write_all(&add_frame, add_timeout).await?;
            read_frame(transport, add_timeout).await
        })
        .await;
        if let Ok(Ok(frame)) = first {
            if frame.tid == task_id
                && matches!(
                    frame.body.as_slice(),
                    [ERR_ALREADY_EXISTS, ..] | [STATE_ERROR, ERR_ALREADY_EXISTS, ..]
                )
            {
                // ADD в рамках одного вызова отправляется ровно один раз, значит задание
                // с этим TID — чужое (предыдущий сеанс или переполнение счётчика TID).
                // Его результат нельзя выдавать за наш: прерываем и сообщаем, что наше
                // задание НЕ принято (исход определён — документ не формировался).
                send_abort(transport, task_id, io_timeout).await;
                return Err(OpenKkmError::FiscalDevice {
                    code: TID_BUSY_CODE,
                    message: format!(
                        "АТОЛ: TID={task_id} занят заданием предыдущего сеанса, задание не принято"
                    ),
                });
            }
            if frame.tid == task_id {
                match interpret_task_response(transport, task_id, &frame.body, io_timeout).await {
                    Ok(Some(result)) => return Ok(result),
                    Ok(None) | Err(OpenKkmError::Protocol { .. }) => (),
                    Err(e) => return Err(e),
                }
            }
        }
        loop {
            tokio::time::sleep(Duration::from_millis(40)).await;
            transport.ensure_connected(1).await?;
            transport.write_all(&req_frame, io_timeout).await?;
            let resp = match read_frame(transport, io_timeout).await {
                Ok(frame) if frame.tid == task_id => frame,
                Ok(_) | Err(OpenKkmError::Timeout { .. } | OpenKkmError::Protocol { .. }) => {
                    continue
                }
                Err(e) => return Err(e),
            };
            if matches!(
                resp.body.as_slice(),
                [ERR_NOT_FOUND, ..] | [STATE_ERROR, ERR_NOT_FOUND, ..]
            ) {
                return Err(OpenKkmError::Indeterminate(format!(
                    "АТОЛ: задание TID={task_id} отсутствует в буфере, требуется сверка"
                )));
            }
            if let Some(result) =
                interpret_task_response(transport, task_id, &resp.body, io_timeout).await?
            {
                return Ok(result);
            }
        }
    })
    .await
    .map_err(|_| OpenKkmError::Timeout {
        timeout_ms: total_timeout.as_millis() as u64,
        context: format!("Исход задания АТОЛ TID={task_id} не определён, требуется сверка"),
    })?
}

/// Убеждается, что в буфере ККТ нет задания с `task_id`: REQ должен вернуть «не найдено».
/// Ответ со статусом задания — TID занят чужим заданием (ABORT, [`TID_BUSY_CODE`]);
/// нет внятного ответа — [`TID_CHECK_FAILED_CODE`]. В обоих случаях ADD не отправлялся,
/// поэтому исход операции определён: документ не формировался.
async fn ensure_tid_free(
    transport: &mut dyn ByteTransport,
    task_id: u8,
    req_frame: &[u8],
    timeout: Duration,
    io_timeout: Duration,
) -> Result<()> {
    let probe = tokio::time::timeout(timeout, async {
        transport.write_all(req_frame, timeout).await?;
        loop {
            let frame = read_frame(transport, timeout).await?;
            // Запоздавший кадр другого задания пропускаем.
            if frame.tid == task_id {
                return Ok::<_, OpenKkmError>(frame.body);
            }
        }
    })
    .await;
    let body = match probe {
        Ok(Ok(body)) => body,
        Ok(Err(e)) => {
            return Err(OpenKkmError::FiscalDevice {
                code: TID_CHECK_FAILED_CODE,
                message: format!(
                    "АТОЛ: не удалось проверить, что TID={task_id} свободен ({e}), задание не отправлено"
                ),
            })
        }
        Err(_) => {
            return Err(OpenKkmError::FiscalDevice {
                code: TID_CHECK_FAILED_CODE,
                message: format!(
                    "АТОЛ: ККТ не ответила на проверку TID={task_id}, задание не отправлено"
                ),
            })
        }
    };
    if matches!(
        body.as_slice(),
        [ERR_NOT_FOUND, ..] | [STATE_ERROR, ERR_NOT_FOUND, ..]
    ) {
        return Ok(());
    }
    // Любой статус задания означает, что TID занят чужим заданием: его результат не наш.
    send_abort(transport, task_id, io_timeout).await;
    Err(OpenKkmError::FiscalDevice {
        code: TID_BUSY_CODE,
        message: format!(
            "АТОЛ: TID={task_id} занят заданием предыдущего сеанса, задание не принято"
        ),
    })
}

async fn interpret_task_response(
    transport: &mut dyn ByteTransport,
    task_id: u8,
    body: &[u8],
    io_timeout: Duration,
) -> Result<Option<Vec<u8>>> {
    let Some(&state) = body.first() else {
        return Err(OpenKkmError::Protocol {
            protocol: "Atol5".to_string(),
            message: "Пустой ответ буфера задач АТОЛ".to_string(),
        });
    };

    match state {
        STATE_PENDING | STATE_IN_PROGRESS => Ok(None),
        STATE_RESULT => {
            // Send ACK (0xC2) to release task slot in KKT
            send_ack(transport, task_id, io_timeout).await;
            Ok(Some(body[1..].to_vec()))
        }
        ERR_ALREADY_EXISTS => Ok(None),
        STATE_ERROR if body.get(1) == Some(&ERR_ALREADY_EXISTS) => Ok(None),
        STATE_ERROR if body.len() < 2 => Err(OpenKkmError::Protocol {
            protocol: "Atol5".into(),
            message: "Отсутствует код ошибки задания АТОЛ".into(),
        }),
        STATE_ERROR => {
            send_ack(transport, task_id, io_timeout).await;
            let code = body.get(1).copied().unwrap_or(0);
            let msg = match code {
                ERR_OVERFLOW => "Переполнение буфера задач ККТ (0xFE)".to_string(),
                ERR_NOT_FOUND => "Задача не найдена в буфере ККТ (0xEE)".to_string(),
                ERR_ILLEGAL_VALUE => "Недопустимое значение параметра (0xED)".to_string(),
                other => {
                    let text = String::from_utf8_lossy(body.get(2..).unwrap_or_default());
                    if text.trim().is_empty() {
                        format!("Ошибка выполнения задачи АТОЛ: 0x{other:02X}")
                    } else {
                        format!("Ошибка АТОЛ (0x{other:02X}): {}", text.trim())
                    }
                }
            };
            Err(OpenKkmError::FiscalDevice {
                code: i32::from(code),
                message: msg,
            })
        }
        STATE_STOPPED => {
            send_ack(transport, task_id, io_timeout).await;
            Err(OpenKkmError::FiscalDevice {
                code: i32::from(STATE_STOPPED),
                message: "Выполнение задачи прервано на ККТ АТОЛ".to_string(),
            })
        }
        ERR_OVERFLOW => Err(OpenKkmError::FiscalDevice {
            code: i32::from(ERR_OVERFLOW),
            message: "Переполнение буфера задач ККТ АТОЛ (0xFE)".to_string(),
        }),
        other => Err(OpenKkmError::Protocol {
            protocol: "Atol5".to_string(),
            message: format!("Неизвестный статус ответа АТОЛ: 0x{other:02X}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_transport::mock::{MockAction, MockTransport};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn crc8_and_frame_escaping_roundtrip() {
        // Payload containing STX (0xFE) and ESC (0xFD) to verify byte-stuffing
        let payload = vec![0xC1, 0x00, 0xFE, 0xFD, 0x41, 0x42, 0xFE];
        let frame = encode_frame(0x15, &payload).unwrap_or_default();
        assert_eq!(frame[0], STX);
        // No raw STX (0xFE) may appear anywhere after byte 0!
        assert!(!frame[1..].contains(&STX));

        let unescaped = unescape_bytes(&frame[3..]).unwrap_or_default();
        assert_eq!(unescaped[0], 0x15);
        assert_eq!(&unescaped[1..1 + payload.len()], payload.as_slice());
        let expected_crc = crc8_atol(&unescaped[..unescaped.len() - 1]);
        assert_eq!(*unescaped.last().unwrap_or(&0), expected_crc);
    }

    /// Сценарии буфера задач: `stale` — в ККТ лежит задание прошлого сеанса с тем же TID,
    /// `dup_on_add` — ADD отвечает «уже существует», иначе ответ на ADD теряется.
    async fn run_tid_scenario(stale: bool, dup_on_add: bool) -> (Result<Vec<u8>>, Vec<u8>) {
        let added = Arc::new(AtomicBool::new(false));
        let added_c = Arc::clone(&added);
        let mut mock = MockTransport::with_responder("tid", move |bytes| {
            let frame = unescape_bytes(&bytes[3..]).unwrap_or_default();
            assert_eq!(frame[0], 7);
            let body = match frame[1] {
                CMD_ADD if dup_on_add => vec![STATE_ERROR, ERR_ALREADY_EXISTS],
                CMD_ADD => {
                    added_c.store(true, Ordering::SeqCst);
                    return vec![MockAction::Timeout];
                }
                // Результат «старого» задания прошлого сеанса с тем же TID.
                CMD_REQ if stale => vec![STATE_RESULT, 13],
                CMD_REQ if added_c.load(Ordering::SeqCst) => vec![STATE_RESULT, 42],
                CMD_REQ => vec![STATE_ERROR, ERR_NOT_FOUND],
                _ => return vec![],
            };
            vec![MockAction::Bytes(
                encode_frame(7, &body).unwrap_or_default(),
            )]
        });
        let _ = mock.connect().await;
        let result = execute_task_buffer(
            &mut mock,
            7,
            b"{}",
            Duration::from_secs(1),
            Duration::from_secs(3),
        )
        .await;
        let state = mock.state.lock().unwrap_or_else(|e| e.into_inner());
        let commands = state.sent_frames.iter().map(|bytes| bytes[4]).collect();
        (result, commands)
    }

    /// Потерян ответ на ADD, TID был свободен → результат REQ — наш.
    #[tokio::test]
    async fn lost_add_on_free_tid_polls_and_returns_own_result() -> Result<()> {
        let (result, commands) = run_tid_scenario(false, false).await;
        assert_eq!(result?, [42]);
        assert_eq!(commands, [CMD_REQ, CMD_ADD, CMD_REQ, CMD_ACK]);
        Ok(())
    }

    /// Регрессия: потерян ответ на ADD, а в ККТ лежит результат задания прошлого сеанса
    /// с тем же TID — чужой результат не выдаётся за наш, ADD не отправляется.
    #[tokio::test]
    async fn lost_add_with_stale_result_on_same_tid_is_not_success() {
        let (result, commands) = run_tid_scenario(true, false).await;
        assert!(
            matches!(
                result,
                Err(OpenKkmError::FiscalDevice {
                    code: TID_BUSY_CODE,
                    ..
                })
            ),
            "{result:?}"
        );
        assert_eq!(commands, [CMD_REQ, CMD_ABORT]);
    }

    /// ADD отвечает «уже существует» → чужое задание прерывается.
    #[tokio::test]
    async fn duplicate_tid_on_add_is_aborted() {
        let (result, commands) = run_tid_scenario(false, true).await;
        assert!(matches!(
            result,
            Err(OpenKkmError::FiscalDevice {
                code: TID_BUSY_CODE,
                ..
            })
        ));
        assert_eq!(commands, [CMD_REQ, CMD_ADD, CMD_ABORT]);
    }

    /// ККТ не ответила на проверку TID → ADD не отправляется, исход определён.
    #[tokio::test]
    async fn unanswered_tid_check_does_not_send_add() {
        let mut mock = MockTransport::with_responder("silent", |_| vec![MockAction::Timeout]);
        let _ = mock.connect().await;
        let result = execute_task_buffer(
            &mut mock,
            7,
            b"{}",
            Duration::from_millis(200),
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(
            result,
            Err(OpenKkmError::FiscalDevice {
                code: TID_CHECK_FAILED_CODE,
                ..
            })
        ));
        let state = mock.state.lock().unwrap_or_else(|e| e.into_inner());
        let commands: Vec<u8> = state.sent_frames.iter().map(|bytes| bytes[4]).collect();
        assert_eq!(commands, [CMD_REQ]);
    }

    #[tokio::test]
    async fn task_buffer_handles_garbage_prefix_pending_poll_and_ack() {
        let step = Arc::new(AtomicUsize::new(0));
        let step_clone = Arc::clone(&step);

        let mut mock = MockTransport::with_responder("atol5-test", move |written| {
            // Decode request tid
            let unesc = unescape_bytes(&written[3..]).unwrap_or_default();
            let tid = unesc[0];
            let cmd = unesc[1];
            let n = step_clone.fetch_add(1, Ordering::SeqCst);
            match cmd {
                CMD_ADD => {
                    // Return leading noise + Pending state
                    let mut resp = vec![0x00, 0xAA, 0x55];
                    let f = encode_frame(tid, &[STATE_PENDING]).unwrap_or_default();
                    resp.extend_from_slice(&f);
                    vec![MockAction::Bytes(resp)]
                }
                CMD_REQ => {
                    if n == 0 {
                        // Проверка TID перед ADD: задание не найдено.
                        let f =
                            encode_frame(tid, &[STATE_ERROR, ERR_NOT_FOUND]).unwrap_or_default();
                        vec![MockAction::Bytes(f)]
                    } else if n == 2 {
                        let f = encode_frame(tid, &[STATE_IN_PROGRESS]).unwrap_or_default();
                        vec![MockAction::Bytes(f)]
                    } else {
                        let mut body = vec![STATE_RESULT];
                        body.extend_from_slice(br#"{"status":"ok","fiscalDocumentNumber":77}"#);
                        let f = encode_frame(tid, &body).unwrap_or_default();
                        vec![MockAction::Bytes(f)]
                    }
                }
                CMD_ACK => vec![],
                _ => vec![],
            }
        });

        // Deliver 3 bytes per read to stress fragmented serial framing!
        mock.set_max_read_chunk(3);
        let _ = mock.connect().await;

        let res = execute_task_buffer(
            &mut mock,
            0x07,
            br#"{"type":"getDeviceStatus"}"#,
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .await;

        assert!(res.is_ok(), "expected ok, got {res:?}");
        let bytes = res.unwrap_or_default();
        assert_eq!(bytes, br#"{"status":"ok","fiscalDocumentNumber":77}"#);

        // Verify ACK (0xC2) was sent as the final frame
        let sent = mock.sent_frames();
        assert!(sent.len() >= 4);
        let last_unesc = unescape_bytes(&sent[sent.len() - 1][3..]).unwrap_or_default();
        assert_eq!(last_unesc[1], CMD_ACK);
    }
}
