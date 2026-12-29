//! Расшифровка ошибок банковских терминалов и порядок действий кассира.
//!
//! Перезагрузить терминал или службу DualConnector командой с кассы нельзя: в документации
//! производителей такой команды нет. Поэтому ошибка связи с терминалом передаётся вместе с
//! расшифровкой кода (таблица ошибок DualConnector SDK) и коротким пошаговым порядком
//! действий. Тексты статические: в них нет данных операции, карты или покупателя.
//!
//! Порядок действий всегда стоит в конце текста ошибки после метки [`ACTIONS_MARKER`]:
//! [`crate::api::CommandResponse::from_error`] переносит его в поле `Message` ответа.

use crate::error::OpenKkmError;

/// Метка начала порядка действий в тексте ошибки.
pub const ACTIONS_MARKER: &str = "Что сделать:";

/// Способ подключения терминала: от него зависят шаги.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalFamily {
    /// INPAS через службу DualConnector (HTTP-шлюз или `DualConnector.dll`).
    DualConnector,
    /// INPAS напрямую по SA-протоколу (COM-порт или TCP).
    SmartSaleDirect,
    /// PIN-pad Сбербанка через библиотеку UPOS (`pilot_nt`).
    SberbankUpos,
}

/// Класс сбоя, для которого есть порядок действий.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// Нет связи с терминалом (ERROR_CONNECT, нет ответа на кадр).
    NoLink,
    /// Ошибка конфигурации DualConnector (файл настроек, параметры терминала, COM-порт).
    Config,
    /// Истёк тайм-аут операции.
    Timeout,
    /// Общая системная ошибка службы.
    System,
    /// Служба не смогла создать журнал.
    Log,
}

const DC_NO_LINK: &str = "1) проверьте питание и кабель терминала, дождитесь главного экрана; \
2) закройте другие кассовые программы, которые могут занимать порт терминала; \
3) сверьте номер COM-порта в DC Control → «Настройки службы»; \
4) перезапустите службу «Dual Connector Service» (кнопка «Перезапустить связь с терминалом» \
в OpenKKM или вручную в «Службы»); \
5) перезагрузите терминал (кнопкой или отключив питание на 10 секунд)";

const DC_CONFIG: &str = "1) откройте DC Control → «Настройки службы» и проверьте тип терминала \
и номер COM-порта; 2) убедитесь, что COM-порт терминала указан один раз и не занят другой \
программой; 3) сохраните настройки и перезапустите службу «Dual Connector Service»; \
4) если ошибка повторяется — переустановите DualConnector или обратитесь в обслуживающую \
организацию";

const DC_TIMEOUT: &str = "1) посмотрите на экран терминала: если он ждёт карту, PIN или \
подтверждение — завершите или отмените действие на терминале; 2) проверьте связь терминала с \
банком (сеть, SIM-карта); 3) если терминал не реагирует — перезапустите службу «Dual Connector \
Service» и перезагрузите терминал (кнопкой или отключив питание на 10 секунд)";

const DC_SYSTEM: &str = "1) перезапустите службу «Dual Connector Service» (кнопка «Перезапустить \
связь с терминалом» в OpenKKM или вручную в «Службы»); 2) перезагрузите терминал (кнопкой или \
отключив питание на 10 секунд); 3) если ошибка повторяется — перезагрузите компьютер";

const DC_LOG: &str = "1) проверьте, что на диске есть свободное место и папка журналов \
DualConnector доступна для записи; 2) перезапустите службу «Dual Connector Service»";

const SA_NO_LINK: &str = "1) проверьте питание и кабель терминала, дождитесь главного экрана; \
2) закройте другие кассовые программы, которые могут занимать порт терминала; \
3) сверьте адрес подключения (COM-порт или IP-адрес) в настройках устройства OpenKKM; \
4) перезагрузите терминал (кнопкой или отключив питание на 10 секунд)";

const SBER_NO_LINK: &str = "1) проверьте питание и кабель PIN-pad, дождитесь главного экрана; \
2) закройте другие кассовые программы, которые могут занимать PIN-pad; \
3) сверьте номер COM-порта PIN-pad в настройках UPOS; \
4) перезагрузите PIN-pad (отключив питание на 10 секунд)";

/// Порядок действий для способа подключения и класса сбоя (`1) … 2) …`, одной строкой).
pub fn actions(family: TerminalFamily, class: FailureClass) -> &'static str {
    use FailureClass as C;
    use TerminalFamily as F;
    match (family, class) {
        (F::DualConnector, C::NoLink) => DC_NO_LINK,
        (F::DualConnector, C::Config) => DC_CONFIG,
        (F::DualConnector, C::Timeout) => DC_TIMEOUT,
        (F::DualConnector, C::System) => DC_SYSTEM,
        (F::DualConnector, C::Log) => DC_LOG,
        (F::SmartSaleDirect, _) => SA_NO_LINK,
        (F::SberbankUpos, _) => SBER_NO_LINK,
    }
}

/// Название кода ошибки DualConnector по таблице ошибок DualConnector SDK; `None` — код
/// вне таблицы.
pub fn dualconnector_error_known(code: &str) -> Option<&'static str> {
    Some(match code.trim() {
        "1" => "истёк тайм-аут операции (TIMEOUT)",
        "2" => "ошибка создания LOG-файла (LOG_ERROR)",
        "3" => "общая системная ошибка DualConnector (SYSTEM_ERROR)",
        "4" => "ошибка данных запроса (REQUEST_ERROR)",
        "6" => "не найден файл конфигурации connector.xml (CONFIG_NOT_FOUND)",
        "7" => "ошибка формата файла конфигурации (CONFIG_ERROR_FORMAT)",
        "9" => "ошибка в параметрах терминала (CONFIG_ERROR_DEVICES)",
        "10" => "ошибка настройки COM-порта в DualConnector (CONFIG_ERROR_DUBLCOMPORTS)",
        "13" => "нет связи DualConnector с терминалом (ERROR_CONNECT)",
        "15" => "операция отменена (CANCEL_OPERATION)",
        _ => return None,
    })
}

/// Расшифровка кода ошибки DualConnector (для кода вне таблицы — общий текст).
pub fn dualconnector_error_desc(code: &str) -> &'static str {
    dualconnector_error_known(code).unwrap_or("ошибка службы DualConnector")
}

/// Класс сбоя по коду ошибки DualConnector; `None` — порядок действий не нужен
/// (ошибка данных запроса, отмена) или код неизвестен.
pub fn dualconnector_failure_class(code: &str) -> Option<FailureClass> {
    match code.trim() {
        "1" => Some(FailureClass::Timeout),
        "2" => Some(FailureClass::Log),
        "3" => Some(FailureClass::System),
        "6" | "7" | "9" | "10" => Some(FailureClass::Config),
        "13" => Some(FailureClass::NoLink),
        _ => None,
    }
}

/// Порядок действий по коду ошибки DualConnector.
pub fn dualconnector_actions(code: &str) -> Option<&'static str> {
    dualconnector_failure_class(code).map(|c| actions(TerminalFamily::DualConnector, c))
}

/// Дописывает порядок действий в конец текста: `«текст». Что сделать: 1) …`. Если порядок
/// действий уже есть, текст не меняется.
pub fn append_actions(text: &str, steps: &str) -> String {
    if text.contains(ACTIONS_MARKER) {
        return text.to_string();
    }
    let head = text.trim_end().trim_end_matches(['.', ';']);
    format!("{head}. {ACTIONS_MARKER} {steps}")
}

/// Разделяет текст на часть до порядка действий и сам порядок (с меткой).
pub fn split_actions(text: &str) -> (&str, Option<&str>) {
    match text.find(ACTIONS_MARKER) {
        Some(pos) => (
            text[..pos].trim_end().trim_end_matches(['.', ';']),
            Some(text[pos..].trim_end()),
        ),
        None => (text, None),
    }
}

/// Порядок действий из текста ошибки (с меткой `Что сделать:`).
pub fn actions_in_text(text: &str) -> Option<&str> {
    split_actions(text).1
}

/// Добавляет к тексту ошибки приписку `insert` перед порядком действий, чтобы
/// порядок действий остался в конце: `«текст»; приписка. Что сделать: …`.
pub fn insert_before_actions(text: &str, insert: &str) -> String {
    match split_actions(text) {
        (head, Some(steps)) => format!("{head}; {insert}. {steps}"),
        (head, None) => format!("{head}; {insert}"),
    }
}

/// Дописывает порядок действий в текст ошибки связи: тайм-аут, транспорт, протокол, ошибка
/// терминала, неизвестный исход. Прочие ошибки возвращаются как есть.
pub fn attach_actions(err: OpenKkmError, steps: &str) -> OpenKkmError {
    use OpenKkmError as E;
    match err {
        E::Timeout {
            timeout_ms,
            context,
        } => E::Timeout {
            timeout_ms,
            context: append_actions(&context, steps),
        },
        E::Transport { endpoint, message } => E::Transport {
            endpoint,
            message: append_actions(&message, steps),
        },
        E::Protocol { protocol, message } => E::Protocol {
            protocol,
            message: append_actions(&message, steps),
        },
        E::AcquiringDevice { code, message } => E::AcquiringDevice {
            code,
            message: append_actions(&message, steps),
        },
        E::Indeterminate(message) => E::Indeterminate(append_actions(&message, steps)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [&str; 7] = [
        DC_NO_LINK,
        DC_CONFIG,
        DC_TIMEOUT,
        DC_SYSTEM,
        DC_LOG,
        SA_NO_LINK,
        SBER_NO_LINK,
    ];

    #[test]
    fn each_dualconnector_code_maps_to_its_steps() {
        assert_eq!(dualconnector_actions("13"), Some(DC_NO_LINK));
        assert_eq!(dualconnector_actions(" 13 "), Some(DC_NO_LINK));
        for code in ["6", "7", "9", "10"] {
            assert_eq!(dualconnector_actions(code), Some(DC_CONFIG), "{code}");
        }
        assert_eq!(dualconnector_actions("1"), Some(DC_TIMEOUT));
        assert_eq!(dualconnector_actions("3"), Some(DC_SYSTEM));
        assert_eq!(dualconnector_actions("2"), Some(DC_LOG));
        for code in ["4", "15", "0", "99", "", "abc"] {
            assert_eq!(dualconnector_actions(code), None, "{code}");
        }
    }

    #[test]
    fn no_link_steps_follow_the_documented_order() {
        let steps = actions(TerminalFamily::DualConnector, FailureClass::NoLink);
        let order = [
            "1) проверьте питание и кабель",
            "2) закройте другие кассовые программы",
            "3) сверьте номер COM-порта в DC Control → «Настройки службы»",
            "4) перезапустите службу «Dual Connector Service»",
            "«Перезапустить связь с терминалом»",
            "5) перезагрузите терминал",
            "10 секунд",
        ];
        let mut pos = 0;
        for part in order {
            let found = steps[pos..].find(part);
            assert!(found.is_some(), "нет «{part}» после позиции {pos}: {steps}");
            pos += found.unwrap_or_default();
        }
        assert!(
            actions(TerminalFamily::SmartSaleDirect, FailureClass::NoLink).contains("COM-порт")
        );
        assert!(actions(TerminalFamily::SberbankUpos, FailureClass::NoLink).contains("PIN-pad"));
    }

    #[test]
    fn steps_are_compact_static_and_have_no_code_token() {
        for steps in ALL {
            assert!(!steps.contains('\n'), "{steps}");
            assert!(steps.starts_with("1) "), "{steps}");
            // Слово «код» в шагах сбило бы разбор `код N` в диагностике.
            assert!(!steps.to_lowercase().contains("код"), "{steps}");
            // Нет цифровых групп (номера карт, ИНН, суммы), кроме номеров шагов и «10 секунд».
            let longest_digits = steps
                .split(|c: char| !c.is_ascii_digit())
                .map(str::len)
                .max()
                .unwrap_or(0);
            assert!(longest_digits <= 2, "{steps}");
            assert!(steps.chars().count() < 520, "{}", steps.chars().count());
        }
    }

    #[test]
    fn desc_table_and_fallback() {
        assert_eq!(
            dualconnector_error_desc("13"),
            "нет связи DualConnector с терминалом (ERROR_CONNECT)"
        );
        assert_eq!(
            dualconnector_error_desc("77"),
            "ошибка службы DualConnector"
        );
        assert_eq!(dualconnector_error_known("77"), None);
    }

    #[test]
    fn append_split_and_insert_keep_steps_last() {
        let t = append_actions("INPAS: обмен, код 13.", "1) а; 2) б");
        assert_eq!(t, "INPAS: обмен, код 13. Что сделать: 1) а; 2) б");
        assert_eq!(append_actions(&t, "x"), t, "повторно не дописывается");
        assert_eq!(actions_in_text(&t), Some("Что сделать: 1) а; 2) б"));
        assert_eq!(split_actions(&t).0, "INPAS: обмен, код 13");
        assert_eq!(actions_in_text("без шагов"), None);
        let ins = insert_before_actions(&t, "исход неизвестен");
        assert_eq!(
            ins,
            "INPAS: обмен, код 13; исход неизвестен. Что сделать: 1) а; 2) б"
        );
        assert_eq!(insert_before_actions("x", "y"), "x; y");
    }

    #[test]
    fn attach_touches_only_link_errors() {
        let e = attach_actions(
            OpenKkmError::Timeout {
                timeout_ms: 5,
                context: "нет ответа".into(),
            },
            "1) а",
        );
        assert!(
            e.to_string().ends_with("нет ответа. Что сделать: 1) а"),
            "{e}"
        );
        let e = attach_actions(OpenKkmError::InvalidRequest("x".into()), "1) а");
        assert!(!e.to_string().contains(ACTIONS_MARKER), "{e}");
        let e = attach_actions(OpenKkmError::Indeterminate("сверка".into()), "1) а");
        assert!(e.to_string().ends_with("сверка. Что сделать: 1) а"), "{e}");
    }
}
