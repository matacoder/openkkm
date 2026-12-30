//! Синхронный обмен по протоколу Пирит.
use encoding_rs::IBM866;
use openkkm_core::{OpenKkmError as Error, Result};
use openkkm_transport::ByteTransport;
use std::time::Duration;

pub(crate) fn malformed(message: &str) -> Error {
    Error::Protocol {
        protocol: "Пирит".into(),
        message: message.into(),
    }
}

pub fn crc(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0, |x, b| x ^ b)
}

fn encode(text: &str) -> Result<Vec<u8>> {
    let (bytes, _, loss) = IBM866.encode(text);
    if loss
        || bytes
            .iter()
            .any(|b| !(0x20..=0xf0).contains(b) || *b == 0x7f)
    {
        return Err(Error::InvalidRequest(
            "Недопустимый символ строки Пирит (CP866)".into(),
        ));
    }
    Ok(bytes.into_owned())
}

pub fn frame(password: &str, id: u8, cmd: u8, args: &[String]) -> Result<Vec<u8>> {
    let password = encode(password)?;
    if password.len() != 4 || !(0x20..=0xf0).contains(&id) {
        return Err(Error::InvalidRequest(
            "Проверьте пароль связи (4 байта) и номер пакета".into(),
        ));
    }
    let mut out = vec![2];
    out.extend(password);
    out.push(id);
    out.extend(format!("{cmd:02X}").bytes());
    for arg in args {
        out.extend(encode(arg)?);
        out.push(0x1c);
    }
    out.push(3);
    out.extend(format!("{:02X}", crc(&out[1..])).bytes());
    Ok(out)
}

fn hex(bytes: &[u8]) -> Result<u8> {
    if bytes.iter().all(u8::is_ascii_hexdigit) {
        if let Ok(n) = u8::from_str_radix(&String::from_utf8_lossy(bytes), 16) {
            return Ok(n);
        }
    }
    Err(malformed("Ожидались две шестнадцатеричные цифры"))
}

pub fn parse(data: &[u8], id: u8, cmd: u8) -> Result<Vec<String>> {
    if data.len() < 9 || data[0] != 2 || data[data.len() - 3] != 3 {
        return Err(malformed("Нарушены границы ответа"));
    }
    let end = data.len() - 2;
    if crc(&data[1..end]) != hex(&data[end..])? {
        return Err(malformed("Неверная контрольная сумма ответа"));
    }
    if data[1] != id || hex(&data[2..4])? != cmd {
        return Err(malformed("Не совпадает номер пакета или команда"));
    }
    let code = hex(&data[4..6])?;
    if code != 0 {
        return Err(Error::FiscalDevice {
            code: code.into(),
            message: format!("Пирит 0x{code:02X}. {}", description(code)),
        });
    }
    let body = &data[6..end - 1];
    if body.is_empty() {
        return Ok(vec![]);
    }
    if body.iter().any(|&b| b < 32 && b != 0x1c) {
        return Err(malformed("Управляющий байт в ответе"));
    }
    Ok(body
        .strip_suffix(&[0x1c])
        .unwrap_or(body)
        .split(|&b| b == 0x1c)
        .map(|p| IBM866.decode(p).0.into_owned())
        .collect())
}

pub async fn probe(io: &mut dyn ByteTransport, timeout: Duration) -> Result<()> {
    io.purge_rx().await;
    io.write_all(&[5], timeout).await?;
    if io.read_byte(timeout).await? != 6 {
        return Err(malformed("ККТ не подтвердила связь (ACK)"));
    }
    Ok(())
}

pub async fn feed(io: &mut dyn ByteTransport, timeout: Duration) -> Result<()> {
    io.write_all(&[10], timeout).await
}

pub(crate) async fn exchange(
    io: &mut dyn ByteTransport,
    request: &[u8],
    cmd: u8,
    timeout: Duration,
) -> Result<Vec<String>> {
    io.write_all(request, timeout).await?;
    let mut data = vec![io.read_byte(timeout).await?];
    if data[0] != 2 {
        return Err(malformed("Нет начала кадра"));
    }
    let gap = Duration::from_millis(200);
    while data.len() < 65536 {
        let b = io.read_byte(gap).await?;
        data.push(b);
        if b == 3 {
            for _ in 0..2 {
                data.push(io.read_byte(gap).await?)
            }
            return parse(&data, request[5], cmd);
        }
    }
    Err(malformed("Ответ превышает предел буфера"))
}

// Коды из раздела «Список кодов ошибок» и дополнения для ФН.
pub fn description(code: u8) -> &'static str {
    match code {
        0x00 => "Команда выполнена без ошибок",
        0x01 => "Функция невыполнима при данном статусе ККТ (для получения доп. информации вызовите команду 0x06/1)",
        0x02 => "В команде указан неверный номер функции",
        0x03 => "Некорректный формат или параметр команды (для получения доп. информации вызовите команду 0x06/1)",
        0x04 => "Переполнение буфера коммуникационного порта",
        0x05 => "Таймаут при передаче байта информации",
        0x06 => "В протоколе указан неверный пароль",
        0x07 => "Ошибка контрольной суммы в команде",
        0x08 => "Конец бумаги. Замените рулон",
        0x09 => "Принтер не готов. Проверьте крышку и бумагу",
        0x0A => "Текущая смена больше 24 часов. Установка даты времени больше чем на 24 часа.",
        0x0B => "Время начала работы расходится с часами ККТ более чем на 8 минут. Сверьте часы",
        0x0C => "Вводимая дата более ранняя, чем дата последней фискальной операции",
        0x0E => "Отрицательное значение результирующего счетчика (недостаточная сумма денег в ККТ)",
        0x0F => "Для выполнения команды необходимо закрыть смену",
        0x10 => "Нет данных в журнале",
        0x11 => "Ошибка контрольной ленты",
        0x12 => "Ошибка посылки данных в ОФД",
        0x13 => "Критическая ошибка обновления",
        0x20 => "Фатальная ошибка ККТ. Проверьте флаги фатального состояния",
        0x41 => "Некорректный формат или параметр команды ФН",
        0x42 => "Некорректное состояние ФН",
        0x43 => "Ошибка ФН. Обратитесь в сервис для замены ФН",
        0x44 => "Ошибка КС (криптографического сопроцессора) в составе ФН. Обратитесь в сервис для замены ФН",
        0x45 => "Исчерпан временной ресурс использования ФН. Обратитесь в сервис для замены ФН",
        0x46 => "ФН переполнен. Обратитесь в сервис для замены ФН",
        0x47 => "Неверные дата или время в ФН. Сверьте дату и время ККТ с ФН",
        0x48 => "Нет запрошенных данных в ФН. Проверьте номер документа",
        0x49 => "Некорректное значение параметров команды ФН",
        0x4A => "Некорректная команда ФН",
        0x4B => "ККТ передает в ФН данные, которые должен формировать ФН",
        0x4C => "ККТ передает в ФН данные, которые уже были переданы в составе данного документа",
        0x4D => "Отсутствуют данные, необходимые для корректного учета в ФН",
        0x4E => "Количество позиций в документе ФН превысило допустимый предел",
        0x50 => "Превышен размер данных TLV",
        0x51 => "Нет транспортного соединения",
        0x52 => "Исчерпан ресурс КС. Обратитесь в сервис для замены ФН",
        0x54 => "Проверьте очередь ОФД и заполнение архива ФН. Восстановите передачу документов",
        0x55 => "Время нахождения в очереди самого старого сообщения на выдачу более 30 календарных дней. Восстановите передачу в ОФД",
        0x56 => "Продолжительность смены ФН более 24 часов. Закройте смену",
        0x57 => "Расхождение с таймером ФН превышает 5 минут. Сверьте часы",
        0x58 => "Некорректный реквизит, переданный ККТ в ФН",
        0x59 => "Переданный в ФН реквизит не соответствует установкам при регистрации",
        0x60 => "Неверное сообщение от ОФД",
        0x61 => "Нет связи с ФН. Проверьте шлейф ФН",
        0x62 => "Ошибка обмена с ФН. Проверьте шлейф ФН",
        0x63 => "Слишком длинная команда для посылки в ФН",
        0x64 => "Неизвестный ответ сервиса обновления ключей проверки",
        0x72 => "Запрещена работа с маркированными товарами. При активации ФН 1.2 не был установлен признак работы с маркированными товарами",
        0x73 => "Нарушена правильная последовательность подачи команд для обработки товаров, имеющих КМ",
        0x74 => "Работа с маркированными товарами временно заблокирована. Необходимо отослать или выгрузить сформированные уведомления.",
        0x75 => "Переполнена таблица хранения КМ",
        0x7C => "В переданном блоке данных, который должен содержать реквизиты в TLV формате отсутствуют необходимые реквизиты.",
        0x7E => "В реквизите 2007 содержится КМ, который ранее не проверялся в ФН",
        _ => "Неизвестный код ошибки. Обратитесь в сервис",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_frames() -> Result<()> {
        assert_eq!(frame("PIRI", 32, 0, &[])?, b"\x02PIRI 00\x0321");
        let data = b"\x02 00000\x1c4\x1c0\x1c\x030B";
        assert_eq!(parse(data, 32, 0)?, ["0", "4", "0"]);
        assert!(parse(data, 33, 0).is_err());
        assert!(parse(data, 32, 1).is_err());
        for len in 0..data.len() {
            assert!(parse(&data[..len], 32, 0).is_err())
        }
        let mut bad = *data;
        bad[6] ^= 1;
        assert!(parse(&bad, 32, 0).is_err());
        Ok(())
    }
    #[test]
    fn encoding_and_bounds() -> Result<()> {
        let cmd = frame("PIRI", 240, 0xab, &["Я".into(), "".into()])?;
        assert_eq!(&cmd[5..11], b"\xf0AB\x9f\x1c\x1c");
        for text in ["\x02", "\x03", "\x1c", "\n", "💰"] {
            assert!(frame("PIRI", 32, 0, &[text.into()]).is_err())
        }
        for id in [31, 241] {
            assert!(frame("PIRI", id, 0, &[]).is_err())
        }
        assert!(frame("PIR", 32, 0, &[]).is_err());
        Ok(())
    }
    #[test]
    fn hints() {
        assert!(description(8).contains("рулон"));
        assert!(description(0x61).contains("шлейф"));
        assert!(description(0x45).contains("замены"));
        assert!(description(0xff).contains("Неизвестный"));
    }
    #[tokio::test]
    async fn special() -> Result<()> {
        use openkkm_transport::mock::{MockAction, MockTransport};
        let mut io =
            MockTransport::with_responder("Пирит", |_| vec![MockAction::Bytes(vec![7])]);
        io.connect().await?;
        assert!(probe(&mut io, Duration::from_secs(1)).await.is_err());
        feed(&mut io, Duration::from_secs(1)).await?;
        assert_eq!(
            io.state
                .lock()
                .map_err(|_| malformed("Блокировка"))?
                .sent_frames,
            vec![vec![5], vec![10]]
        );
        Ok(())
    }
}
