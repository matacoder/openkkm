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

/// `0x10` Короткий запрос состояния ККТ.
pub const CMD_SHORT_STATUS: u8 = 0x10;

/// Верхняя граница тайм-аута команды, секунды (1 час): `Timeout` запроса больше не принимается.
pub const MAX_TIMEOUT_SECS: u64 = 3600;

/// Крайний срок ожидания без переполнения `Instant + Duration` (тайм-аут ограничен сверху).
pub fn deadline_after(timeout: Duration) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    now.checked_add(timeout.min(Duration::from_secs(MAX_TIMEOUT_SECS)))
        .unwrap_or(now)
}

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
    let deadline = deadline_after(timeout);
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
        let _ = transport
            .write_all(&[NAK], Duration::from_millis(200))
            .await;
        return Err(OpenKkmError::Protocol {
            protocol: "ShtrihM".to_string(),
            message: format!(
                "Ошибка LRC кадра Штрих-М: получено 0x{got_lrc:02X}, ожидалось 0x{calc_lrc:02X}"
            ),
        });
    }

    let _ = transport
        .write_all(&[ACK], Duration::from_millis(200))
        .await;
    Ok(payload)
}

/// Command code prefix of a Shtrih-M request: one byte, or two bytes for `0xFF <subcmd>`.
pub fn command_code(payload: &[u8]) -> &[u8] {
    match payload {
        [0xFF, _, ..] => &payload[..2],
        [_, ..] => &payload[..1],
        [] => &[],
    }
}

/// `true` when a response to a `0xFF xx` command came in the short error form `[0xFF, error]`
/// (protocol: on a non-zero error code only the command code and the error code are sent).
fn is_short_ff_error(request: &[u8], response: &[u8]) -> bool {
    matches!((command_code(request), response), ([0xFF, sub], [0xFF, err]) if err != sub && *err != 0)
}

/// Байт кода ошибки ответа, уже прошедшего [`check_response_code`].
/// `None` — кадр обрывается сразу после кода команды: байта ошибки нет, и исход команды
/// по такому ответу не определить (подставлять «ошибку» нельзя — команда могла выполниться).
pub fn response_error_code(request: &[u8], response: &[u8]) -> Option<u8> {
    if is_short_ff_error(request, response) {
        return response.get(1).copied();
    }
    response.get(command_code(request).len()).copied()
}

/// Минимальная длина успешного ответа (код ошибки 0) на команду.
///
/// - `0x10` (короткий запрос состояния ККТ): ответ 16 или 17 байт — код команды (1), код
///   ошибки (1), номер оператора (1), флаги ККТ (2), режим ККТ (1), подрежим ККТ (1),
///   количество операций в чеке (1), напряжения (2), резерв (1), код ошибки обновления
///   ключей (1), количество операций в чеке, старший байт (1), температура ТПГ (1),
///   предыдущий режим ККТ (1), статус обновления ключей (1).
/// - `0xFF 0x45` (закрытие чека расширенное V2): код команды (2), код ошибки (1), сдача (5),
///   номер ФД (4).
/// - `0xFF 0x61` (проверка КМ в ФН): код команды (2), код ошибки (1), результат проверки
///   КМ — тег 2004 (1), причина непроверки (1), тег 2100 (1), длина дополнительных данных (1),
///   код ответа ФН (1), результат проверки сведений о товаре — тег 2106 (1).
/// - `0xFF 0x67` (привязка КМ к позиции), `0xFF 0x69` (принять КМ): код команды (2),
///   код ошибки (1), тег 2106 (1).
///
/// Ответ короче — неполный кадр: отсутствующий байт результата не подменяется нулём.
/// Для остальных команд — код команды и байт ошибки.
pub fn min_success_len(request: &[u8]) -> usize {
    match command_code(request) {
        [CMD_SHORT_STATUS] => 16,
        [0xFF, 0x45] => 12,
        [0xFF, 0x61] => 9,
        [0xFF, 0x67] | [0xFF, 0x69] => 4,
        code => code.len() + 1,
    }
}

/// Verify that a response payload answers the given request (same command code).
pub fn check_response_code(request: &[u8], response: &[u8]) -> Result<()> {
    let expected = command_code(request);
    if expected.is_empty()
        || !(response.starts_with(expected) || is_short_ff_error(request, response))
    {
        return Err(OpenKkmError::Protocol {
            protocol: "ShtrihM".to_string(),
            message: format!(
                "Ответ ККТ Штрих-М относится к другой команде: ожидался код {}, получен {}",
                hex(expected),
                hex(&response[..response.len().min(expected.len().max(1))])
            ),
        });
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Number of ENQ probes used to recover the response once the command frame has left the host.
const RECOVERY_ENQ_ATTEMPTS: usize = 5;
/// Number of times a command frame provably not accepted by the KKT may be re-sent.
const SEND_ATTEMPTS: usize = 3;

/// Outcome of the ENQ probe sent after the command frame.
enum Probe {
    /// The KKT has a response ready (ENQ -> ACK) and it was read successfully.
    Response(Vec<u8>),
    /// The KKT answered NAK: it has no pending response and waits for a new command.
    /// `busy_seen` — до этого NAK ККТ хотя бы раз ответила на ENQ не NAK (ACK «готовлю ответ»
    /// или искажённый байт): команда, возможно, была принята.
    Idle { busy_seen: bool },
}

/// Send ENQ until the KKT either returns the pending response or reports it is idle.
async fn probe_after_send(
    transport: &mut dyn ByteTransport,
    io_timeout: Duration,
) -> Result<Probe> {
    let mut last_err = None;
    let mut busy_seen = false;
    for attempt in 1..=RECOVERY_ENQ_ATTEMPTS {
        transport.purge_rx().await;
        if let Err(e) = transport.write_all(&[ENQ], io_timeout).await {
            last_err = Some(e);
            continue;
        }
        match transport.read_byte(io_timeout).await {
            Ok(ACK) => {
                // ККТ подтвердила, что готовит/имеет ответ: команда принята.
                busy_seen = true;
                match read_response_frame(transport, io_timeout).await {
                    Ok(resp) => return Ok(Probe::Response(resp)),
                    Err(e) => {
                        tracing::warn!(attempt, error = %e, "Повторное чтение ответа Штрих-М после ENQ не удалось");
                        last_err = Some(e);
                    }
                }
            }
            Ok(NAK) => return Ok(Probe::Idle { busy_seen }),
            Ok(other) => {
                // Искажённый байт может быть повреждённым ACK: считаем возможным признаком приёма.
                busy_seen = true;
                last_err = Some(OpenKkmError::Protocol {
                    protocol: "ShtrihM".to_string(),
                    message: format!("Неожиданный ответ Штрих-М на ENQ: 0x{other:02X}"),
                });
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| OpenKkmError::Protocol {
        protocol: "ShtrihM".to_string(),
        message: "ККТ Штрих-М не ответила на ENQ".into(),
    }))
}

fn indeterminate(payload: &[u8], reason: impl std::fmt::Display) -> OpenKkmError {
    OpenKkmError::Indeterminate(format!(
        "ККТ Штрих-М: команда {} могла быть выполнена, но ответ не получен ({reason}). \
         Не повторяйте операцию до проверки состояния ККТ",
        hex(command_code(payload))
    ))
}

/// Реакция ККТ на отправленный кадр команды.
enum FrameReply {
    /// `ACK`: кадр принят.
    Ack,
    /// `NAK`: ошибка интерфейса, кадр не принят (протокол: «данные приняты с ошибкой»).
    Nak,
    /// Байт, отличный от `ACK`/`NAK` (возможно, искажённый `ACK`): приём не исключён.
    Garbled,
    /// Ничего не получено за тайм-аут или ошибка записи
    /// (протокол: «отсутствие подтверждения в течение тайм-аута означает, что сообщение не принято»).
    Silent,
}

/// Execute a full Shtrih-M transaction with ENQ resynchronization.
///
/// Правило повторной отправки: как только ККТ хоть раз дала признак приёма команды
/// (`ACK` или искажённый байт на кадр, `ACK`/искажённый байт на `ENQ` после отправки,
/// ответ в рукопожатии перед повторной отправкой), кадр больше не отправляется, а при
/// невозможности получить ответ исход — [`OpenKkmError::Indeterminate`]. Повтор допустим
/// только при доказанном неприёме: `NAK` на сам кадр, либо отсутствие подтверждения кадра
/// и `NAK` («ожидание команды») на первый же ответ ККТ на `ENQ`.
/// Returns the raw response payload (command byte(s) + error code + fields).
pub async fn exchange_command(
    transport: &mut dyn ByteTransport,
    payload: &[u8],
    io_timeout: Duration,
) -> Result<Vec<u8>> {
    let frame = encode_frame(payload)?;
    let mut last_err = None;

    for attempt in 1..=SEND_ATTEMPTS {
        // 1. Handshake before sending: NAK = ready; ACK = a pending response.
        transport.purge_rx().await;
        if let Err(e) = transport.write_all(&[ENQ], io_timeout).await {
            last_err = Some(e);
            continue;
        }
        match transport.read_byte(io_timeout).await {
            Ok(NAK) => {}
            Ok(ACK) if attempt > 1 => {
                // Кадр этой команды уже уходил в ККТ: ответ мог быть нашим — повтор запрещён.
                return Err(indeterminate(
                    payload,
                    "перед повторной отправкой ККТ сообщила о готовом ответе",
                ));
            }
            Ok(ACK) => {
                // The command has not been sent yet, so the pending response belongs to an
                // earlier command: read it to return the KKT to the idle state and drop it.
                match read_response_frame(transport, io_timeout).await {
                    Ok(stale) => tracing::warn!(
                        attempt,
                        code = %hex(command_code(&stale)),
                        "Отброшен неполученный ранее ответ ККТ Штрих-М"
                    ),
                    Err(e) => {
                        tracing::warn!(attempt, error = %e, "Не удалось прочитать устаревший ответ Штрих-М");
                        last_err = Some(e);
                        continue;
                    }
                }
            }
            Ok(other) => {
                last_err = Some(OpenKkmError::Protocol {
                    protocol: "ShtrihM".to_string(),
                    message: format!("Неожиданный ответ Штрих-М на ENQ: 0x{other:02X}"),
                });
                continue;
            }
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        }

        // 2. From here on the frame may reach the KKT: never re-send it blindly.
        let reply = match transport.write_all(&frame, io_timeout).await {
            Ok(()) => match transport.read_byte(io_timeout).await {
                Ok(ACK) => FrameReply::Ack,
                Ok(NAK) => FrameReply::Nak,
                Ok(other) => {
                    tracing::warn!(
                        attempt,
                        byte = other,
                        "Неожиданный байт подтверждения Штрих-М"
                    );
                    FrameReply::Garbled
                }
                Err(e) => {
                    tracing::warn!(attempt, error = %e, "Нет подтверждения приёма команды Штрих-М");
                    FrameReply::Silent
                }
            },
            Err(e) => {
                tracing::warn!(attempt, error = %e, "Ошибка отправки команды Штрих-М");
                FrameReply::Silent
            }
        };

        match reply {
            FrameReply::Nak => {
                // Explicit rejection of the frame: the command was not accepted.
                last_err = Some(OpenKkmError::Protocol {
                    protocol: "ShtrihM".to_string(),
                    message: "ККТ Штрих-М ответила NAK на команду".into(),
                });
                continue;
            }
            FrameReply::Ack => {
                // 3. Read the response directly if the frame was confirmed.
                match read_response_frame(transport, io_timeout).await {
                    Ok(resp) => {
                        return check_response_code(payload, &resp)
                            .map(|()| resp)
                            .map_err(|e| indeterminate(payload, e));
                    }
                    Err(e) => {
                        tracing::warn!(attempt, error = %e, "Ответ Штрих-М не получен, запрашиваем через ENQ");
                    }
                }
            }
            FrameReply::Garbled | FrameReply::Silent => {}
        }
        let accept_seen = !matches!(reply, FrameReply::Silent);

        // 4. Recover the response via ENQ.
        match probe_after_send(transport, io_timeout).await {
            Ok(Probe::Response(resp)) => {
                return check_response_code(payload, &resp)
                    .map(|()| resp)
                    .map_err(|e| indeterminate(payload, e));
            }
            Ok(Probe::Idle { busy_seen }) if !accept_seen && !busy_seen => {
                // No confirmation of the frame and the KKT is idle: the command was not received.
                last_err = Some(OpenKkmError::Protocol {
                    protocol: "ShtrihM".to_string(),
                    message: "ККТ Штрих-М не подтвердила приём команды".into(),
                });
                continue;
            }
            Ok(Probe::Idle { .. }) => {
                return Err(indeterminate(
                    payload,
                    "ККТ подтвердила приём команды, но ответа не имеет",
                ));
            }
            Err(e) => return Err(indeterminate(payload, e)),
        }
    }

    Err(last_err.unwrap_or_else(|| OpenKkmError::Protocol {
        protocol: "ShtrihM".to_string(),
        message: format!("ККТ Штрих-М не приняла команду после {SEND_ATTEMPTS} попыток"),
    }))
}

/// Отправка команды, на которую ККТ не отвечает (перезагрузка `FE F3`), так же, как в
/// официальном драйвере производителя (`github.com/shtrih-m/javapos_shtrih`,
/// `PrinterProtocol_1.send` при `hasAnswer = false`): `ENQ` → `NAK` («ожидание команды»)
/// → кадр команды. Ни подтверждение кадра, ни ответ не ожидаются: ККТ уходит в перезагрузку.
///
/// Ошибка до отправки кадра — команда не отправлялась (повтор допустим). Ошибка записи
/// самого кадра — исход неизвестен ([`OpenKkmError::Indeterminate`]).
pub async fn send_without_reply(
    transport: &mut dyn ByteTransport,
    payload: &[u8],
    io_timeout: Duration,
) -> Result<()> {
    let frame = encode_frame(payload)?;
    let mut last_err = None;
    for attempt in 1..=SEND_ATTEMPTS {
        transport.purge_rx().await;
        if let Err(e) = transport.write_all(&[ENQ], io_timeout).await {
            last_err = Some(e);
            continue;
        }
        match transport.read_byte(io_timeout).await {
            Ok(NAK) => {
                return transport
                    .write_all(&frame, io_timeout)
                    .await
                    .map_err(|e| indeterminate(payload, e));
            }
            Ok(ACK) => {
                // Готов ответ на прежнюю команду: читается и отбрасывается, ККТ — в ожидании.
                match read_response_frame(transport, io_timeout).await {
                    Ok(stale) => tracing::warn!(
                        attempt,
                        code = %hex(command_code(&stale)),
                        "Отброшен неполученный ранее ответ ККТ Штрих-М"
                    ),
                    Err(e) => last_err = Some(e),
                }
            }
            Ok(other) => {
                last_err = Some(OpenKkmError::Protocol {
                    protocol: "ShtrihM".to_string(),
                    message: format!("Неожиданный ответ Штрих-М на ENQ: 0x{other:02X}"),
                });
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| OpenKkmError::Protocol {
        protocol: "ShtrihM".to_string(),
        message: "ККТ Штрих-М не готова принять команду".into(),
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

    fn framed(payload: &[u8]) -> Vec<u8> {
        encode_frame(payload).unwrap_or_default()
    }

    fn ack_then(payload: &[u8]) -> Vec<u8> {
        let mut v = vec![ACK];
        v.extend_from_slice(&framed(payload));
        v
    }

    fn command_sends(mock: &MockTransport) -> usize {
        mock.sent_frames()
            .iter()
            .filter(|f| f.first() == Some(&STX))
            .count()
    }

    const CMD: [u8; 5] = [0x8D, 30, 0, 0, 0];
    const RESP: [u8; 3] = [0x8D, 0x00, 30];

    #[tokio::test]
    async fn timeout_after_ack_reads_response_via_enq_without_resending() {
        let sent = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&sent);
        let mut mock = MockTransport::with_responder("shtrih-ack-timeout", move |w| {
            if w == [ENQ] {
                if sc.load(Ordering::SeqCst) == 0 {
                    vec![MockAction::Bytes(vec![NAK])]
                } else {
                    vec![MockAction::Bytes(ack_then(&RESP))]
                }
            } else if w.first() == Some(&STX) {
                sc.fetch_add(1, Ordering::SeqCst);
                vec![MockAction::Bytes(vec![ACK]), MockAction::Timeout]
            } else {
                vec![]
            }
        });
        let _ = mock.connect().await;
        let res = exchange_command(&mut mock, &CMD, Duration::from_millis(200)).await;
        assert_eq!(res.ok(), Some(RESP.to_vec()));
        assert_eq!(
            command_sends(&mock),
            1,
            "команда не должна отправляться повторно"
        );
    }

    #[tokio::test]
    async fn nak_after_accepted_command_is_indeterminate() {
        let mut mock = MockTransport::with_responder("shtrih-ack-nak", |w| {
            if w == [ENQ] {
                vec![MockAction::Bytes(vec![NAK])]
            } else if w.first() == Some(&STX) {
                vec![MockAction::Bytes(vec![ACK]), MockAction::Timeout]
            } else {
                vec![]
            }
        });
        let _ = mock.connect().await;
        let res = exchange_command(&mut mock, &CMD, Duration::from_millis(200)).await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
        assert_eq!(command_sends(&mock), 1);
    }

    #[tokio::test]
    async fn bad_lrc_after_ack_is_recovered_via_enq_without_resending() {
        let sent = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&sent);
        let mut mock = MockTransport::with_responder("shtrih-bad-lrc", move |w| {
            if w == [ENQ] {
                if sc.load(Ordering::SeqCst) == 0 {
                    vec![MockAction::Bytes(vec![NAK])]
                } else {
                    vec![MockAction::Bytes(ack_then(&RESP))]
                }
            } else if w.first() == Some(&STX) {
                sc.fetch_add(1, Ordering::SeqCst);
                let mut bad = ack_then(&RESP);
                if let Some(l) = bad.last_mut() {
                    *l ^= 0xFF;
                }
                vec![MockAction::Bytes(bad)]
            } else {
                vec![]
            }
        });
        let _ = mock.connect().await;
        let res = exchange_command(&mut mock, &CMD, Duration::from_millis(200)).await;
        assert_eq!(res.ok(), Some(RESP.to_vec()));
        assert_eq!(command_sends(&mock), 1);
    }

    #[tokio::test]
    async fn unconfirmed_command_is_resent_only_when_kkt_is_idle() {
        let sent = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&sent);
        let mut mock = MockTransport::with_responder("shtrih-no-ack", move |w| {
            if w == [ENQ] {
                vec![MockAction::Bytes(vec![NAK])]
            } else if w.first() == Some(&STX) {
                if sc.fetch_add(1, Ordering::SeqCst) == 0 {
                    vec![MockAction::Timeout]
                } else {
                    vec![MockAction::Bytes(ack_then(&RESP))]
                }
            } else {
                vec![]
            }
        });
        let _ = mock.connect().await;
        let res = exchange_command(&mut mock, &CMD, Duration::from_millis(200)).await;
        assert_eq!(res.ok(), Some(RESP.to_vec()));
        assert_eq!(command_sends(&mock), 2);
    }

    #[tokio::test]
    async fn stale_response_before_sending_is_discarded() {
        let enq = Arc::new(AtomicUsize::new(0));
        let ec = Arc::clone(&enq);
        let mut mock = MockTransport::with_responder("shtrih-stale", move |w| {
            if w == [ENQ] {
                if ec.fetch_add(1, Ordering::SeqCst) == 0 {
                    vec![MockAction::Bytes(ack_then(&[0x11, 0x00, 30]))]
                } else {
                    vec![MockAction::Bytes(vec![NAK])]
                }
            } else if w.first() == Some(&STX) {
                vec![MockAction::Bytes(ack_then(&RESP))]
            } else {
                vec![]
            }
        });
        let _ = mock.connect().await;
        let res = exchange_command(&mut mock, &CMD, Duration::from_millis(200)).await;
        assert_eq!(res.ok(), Some(RESP.to_vec()));
        assert_eq!(command_sends(&mock), 1);
    }

    #[tokio::test]
    async fn response_with_other_command_code_is_rejected() {
        let mut mock = MockTransport::with_responder("shtrih-mismatch", |w| {
            if w == [ENQ] {
                vec![MockAction::Bytes(vec![NAK])]
            } else if w.first() == Some(&STX) {
                vec![MockAction::Bytes(ack_then(&[0x10, 0x00, 30]))]
            } else {
                vec![]
            }
        });
        let _ = mock.connect().await;
        let res = exchange_command(&mut mock, &CMD, Duration::from_millis(200)).await;
        assert!(res.is_err(), "{res:?}");
        assert_eq!(command_sends(&mock), 1);
    }

    #[test]
    fn two_byte_command_codes_are_compared_fully() {
        assert!(check_response_code(&[0xFF, 0x46, 1], &[0xFF, 0x46, 0]).is_ok());
        assert!(check_response_code(&[0xFF, 0x46, 1], &[0xFF, 0x45, 0]).is_err());
        assert!(check_response_code(&[0x8D, 1], &[0x8D, 0]).is_ok());
        assert!(check_response_code(&[0x8D, 1], &[0x88, 0]).is_err());
        assert!(check_response_code(&[0x8D, 1], &[]).is_err());
        // Short error form of a 0xFF command: [0xFF, error].
        assert!(check_response_code(&[0xFF, 0x46, 1], &[0xFF, 0x33]).is_ok());
        assert_eq!(
            response_error_code(&[0xFF, 0x46, 1], &[0xFF, 0x33]),
            Some(0x33)
        );
        assert_eq!(
            response_error_code(&[0xFF, 0x46, 1], &[0xFF, 0x46, 0x00]),
            Some(0x00)
        );
        assert_eq!(response_error_code(&[0x8D, 1], &[0x8D, 0x4A]), Some(0x4A));
        // Кадр только с кодом команды — байта ошибки нет, ошибку не выдумываем.
        assert_eq!(response_error_code(&[0xFF, 0x45, 1], &[0xFF, 0x45]), None);
        assert_eq!(response_error_code(&[0x8D, 1], &[0x8D]), None);
        assert_eq!(min_success_len(&[0xFF, 0x45, 1]), 12);
        assert_eq!(min_success_len(&[0x8D, 1]), 2);
        // Короткий запрос состояния: ответ не короче 16 байт (режим ККТ — байт 5).
        assert_eq!(min_success_len(&[CMD_SHORT_STATUS, 1, 0, 0, 0]), 16);
        // Ответы на команды маркировки обязаны содержать байт результата (тег 2106).
        assert_eq!(min_success_len(&[0xFF, 0x69, 1]), 4);
        assert_eq!(min_success_len(&[0xFF, 0x67, 1]), 4);
        assert_eq!(min_success_len(&[0xFF, 0x61, 1]), 9);
    }

    /// Ожидаемый исход сценария обмена.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Outcome {
        Ok,
        Indeterminate,
        /// Команда доказанно не принята (не `Indeterminate`).
        NotAccepted,
        /// Любой другой результат (ошибка теста).
        Other,
    }

    /// Мок с заранее заданными ответами: `enq[i]` — реакция на i-й ENQ, `frames[i]` — на i-й
    /// кадр команды. За пределами сценария ENQ получает NAK, кадр — тишину.
    fn scripted(enq: Vec<Vec<MockAction>>, frames: Vec<Vec<MockAction>>) -> MockTransport {
        let enq_n = Arc::new(AtomicUsize::new(0));
        let frame_n = Arc::new(AtomicUsize::new(0));
        MockTransport::with_responder("shtrih-script", move |w| {
            if w == [ENQ] {
                let i = enq_n.fetch_add(1, Ordering::SeqCst);
                enq.get(i)
                    .cloned()
                    .unwrap_or_else(|| vec![MockAction::Bytes(vec![NAK])])
            } else if w.first() == Some(&STX) {
                let i = frame_n.fetch_add(1, Ordering::SeqCst);
                frames
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| vec![MockAction::Timeout])
            } else {
                vec![]
            }
        })
    }

    fn nak() -> Vec<MockAction> {
        vec![MockAction::Bytes(vec![NAK])]
    }

    fn silence() -> Vec<MockAction> {
        vec![MockAction::Timeout]
    }

    fn byte(b: u8) -> Vec<MockAction> {
        vec![MockAction::Bytes(vec![b])]
    }

    /// `ACK`, после которого кадр ответа не приходит.
    fn ack_lost_frame() -> Vec<MockAction> {
        vec![MockAction::Bytes(vec![ACK]), MockAction::Timeout]
    }

    fn ack_resp() -> Vec<MockAction> {
        vec![MockAction::Bytes(ack_then(&RESP))]
    }

    fn ack_bad_lrc() -> Vec<MockAction> {
        let mut bad = ack_then(&RESP);
        if let Some(l) = bad.last_mut() {
            *l ^= 0xFF;
        }
        vec![MockAction::Bytes(bad)]
    }

    /// Сценарий: название, реакции на ENQ, реакции на кадры, исход, число отправок кадра.
    type Scenario = (
        &'static str,
        Vec<Vec<MockAction>>,
        Vec<Vec<MockAction>>,
        Outcome,
        usize,
    );

    #[tokio::test]
    async fn exchange_state_machine_never_resends_after_sign_of_acceptance() {
        let table: Vec<Scenario> = vec![
            (
                "штатный обмен",
                vec![nak()],
                vec![ack_resp()],
                Outcome::Ok,
                1,
            ),
            (
                "ACK кадра потерян, ACK на ENQ, кадр не прочитан, затем NAK",
                vec![nak(), ack_lost_frame(), nak()],
                vec![silence()],
                Outcome::Indeterminate,
                1,
            ),
            (
                "ACK кадра, ответ потерян, ACK на ENQ, кадр не прочитан, затем NAK",
                vec![nak(), ack_lost_frame(), nak()],
                vec![ack_lost_frame()],
                Outcome::Indeterminate,
                1,
            ),
            (
                "ACK кадра, ответ потерян, NAK на ENQ",
                vec![nak(), nak()],
                vec![ack_lost_frame()],
                Outcome::Indeterminate,
                1,
            ),
            (
                "ACK кадра, битый LRC, ответ получен через ENQ",
                vec![nak(), ack_resp()],
                vec![ack_bad_lrc()],
                Outcome::Ok,
                1,
            ),
            (
                "ACK кадра, ответ потерян, ответ получен через ENQ",
                vec![nak(), ack_resp()],
                vec![ack_lost_frame()],
                Outcome::Ok,
                1,
            ),
            (
                "нет ACK кадра, ответ получен через ENQ",
                vec![nak(), ack_resp()],
                vec![silence()],
                Outcome::Ok,
                1,
            ),
            (
                "искажённый байт вместо ACK кадра, NAK на ENQ",
                vec![nak(), nak()],
                vec![byte(0x86)],
                Outcome::Indeterminate,
                1,
            ),
            (
                "нет ACK кадра, искажённый байт на ENQ, затем NAK",
                vec![nak(), byte(0x86), nak()],
                vec![silence()],
                Outcome::Indeterminate,
                1,
            ),
            (
                "ACK кадра, искажённый байт на ENQ, затем NAK",
                vec![nak(), byte(0x00), nak()],
                vec![ack_lost_frame()],
                Outcome::Indeterminate,
                1,
            ),
            (
                "нет ACK кадра, ККТ не отвечает на ENQ",
                vec![nak(), silence(), silence(), silence(), silence(), silence()],
                vec![silence()],
                Outcome::Indeterminate,
                1,
            ),
            (
                "нет ACK кадра, NAK на ENQ — повтор допустим",
                vec![nak(), nak(), nak()],
                vec![silence(), ack_resp()],
                Outcome::Ok,
                2,
            ),
            (
                "нет ACK кадра, тишина, затем NAK на ENQ — повтор допустим",
                vec![nak(), silence(), nak(), nak()],
                vec![silence(), ack_resp()],
                Outcome::Ok,
                2,
            ),
            (
                "NAK на кадр — повтор допустим",
                vec![nak(), nak()],
                vec![nak(), ack_resp()],
                Outcome::Ok,
                2,
            ),
            (
                "NAK на кадр трижды — команда не принята",
                vec![nak(), nak(), nak()],
                vec![nak(), nak(), nak()],
                Outcome::NotAccepted,
                3,
            ),
            (
                "после неприёма ККТ перед повтором сообщает о готовом ответе",
                vec![nak(), nak(), ack_resp()],
                vec![silence()],
                Outcome::Indeterminate,
                1,
            ),
            (
                "после NAK на кадр ККТ перед повтором сообщает о готовом ответе",
                vec![nak(), ack_resp()],
                vec![nak()],
                Outcome::Indeterminate,
                1,
            ),
            (
                "устаревший ответ до первой отправки отбрасывается",
                vec![vec![MockAction::Bytes(ack_then(&[0x11, 0x00, 30]))], nak()],
                vec![ack_resp()],
                Outcome::Ok,
                1,
            ),
        ];

        for (name, enq, frames, want, want_sends) in table {
            let mut mock = scripted(enq, frames);
            let _ = mock.connect().await;
            let res = exchange_command(&mut mock, &CMD, Duration::from_millis(100)).await;
            let got = match &res {
                Ok(r) if r.as_slice() == RESP => Outcome::Ok,
                Err(OpenKkmError::Indeterminate(_)) => Outcome::Indeterminate,
                Err(OpenKkmError::Protocol { .. }) => Outcome::NotAccepted,
                _ => Outcome::Other,
            };
            assert_eq!(got, want, "{name}: {res:?}");
            assert_eq!(
                command_sends(&mock),
                want_sends,
                "{name}: число отправок кадра"
            );
        }
    }
}
