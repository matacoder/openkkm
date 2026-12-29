//! Расшифровка ошибок маркировки ДТО 10 и результата проверки КМ (тег 2106).
//!
//! Коды ошибок — перечисление `enum libfptr_error` заголовка `libfptr10.h` из комплекта
//! ДТО 10 (блок `LIBFPTR_ERROR_BASE_MARKING = 400` … `LIBFPTR_ERROR_MARKING_END = 499`, а также
//! `LIBFPTR_ERROR_MARKING_CODE_CONFLICT` и `LIBFPTR_ERROR_INVALID_MARKING_CODE_TYPE` в общем
//! списке). Числовые значения следуют из порядка перечисления. Тексты причин — перевод имён
//! констант на русский, порядок действий — общие шаги кассира без данных чека и покупателя.
//!
//! Порядок действий дописывается в конец текста ошибки после метки
//! [`openkkm_core::acquiring_actions::ACTIONS_MARKER`]: ответ `/Execute` переносит его в поле
//! `Message`, а веб-интерфейс показывает каждый шаг с новой строки.
//!
//! Биты тега 2106 «Результат проверки сведений о товаре» — по ФФД 1.2 (приказ ФНС России
//! от 14.09.2020 № ЕД-7-20/662@): бит 0 — КП КМ проверен ФН, бит 1 — результат проверки ФН
//! положительный, бит 2 — получен ответ ОИСМ, бит 3 — статус товара по ответу ОИСМ корректен.

use openkkm_core::acquiring_actions::{append_actions, ACTIONS_MARKER};
use openkkm_core::error::OpenKkmError;

/// Расшифровка кода ошибки маркировки ДТО 10.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkingError {
    /// Имя константы в `libfptr10.h`.
    pub constant: &'static str,
    /// Причина на русском.
    pub reason: &'static str,
    /// Порядок действий (`1) …; 2) …`).
    pub steps: &'static str,
}

const STEPS_RESCAN: &str = "1) отсканируйте код маркировки ещё раз с упаковки товара; \
2) убедитесь, что учётная система передаёт полный код маркировки (с символами-разделителями GS), \
а не только GTIN или тег 1162; 3) проверьте настройки сканера: раскладка клавиатуры, \
передача символа GS, отсутствие лишних префиксов и суффиксов";

const STEPS_WAIT_CHECK: &str = "1) дождитесь завершения проверки предыдущего кода маркировки \
(несколько секунд); 2) повторите операцию; 3) если ошибка повторяется — отмените чек \
и пробейте его заново";

const STEPS_OISM_LINK: &str = "1) проверьте подключение ККТ или компьютера к интернету; \
2) проверьте адрес сервера ОИСМ и параметры ОФД в настройках ККТ; \
3) проверьте в OpenKKM настройки разрешительного режима (ТС ПИоТ, ЛМ ЧЗ) и доступность \
Локального модуля ЧЗ; 4) повторите операцию — без ответа ОИСМ продажа будет зарегистрирована \
с результатом проверки «[М]» (не проверен)";

const STEPS_NOTICES: &str = "1) проверьте связь ККТ с ОФД (команда «Отчёт о состоянии расчётов» \
/ OfdReport в OpenKKM); 2) дождитесь отправки накопленных уведомлений о реализации \
маркированных товаров; 3) если уведомления не уходят — проверьте параметры ОФД в ККТ \
и срок действия договора с ОФД";

const STEPS_KEYS: &str = "1) подключите ККТ к интернету; 2) выполните обновление ключей \
проверки кодов маркировки ФН (утилита настройки ДТО 10 или сервисный инженер); \
3) проверьте адрес сервера обновления ключей в настройках ККТ; 4) повторите операцию";

const STEPS_REGISTRATION: &str = "1) проверьте, что ККТ зарегистрирована для работы \
с маркированными товарами (признак в параметрах регистрации) и установлен ФН с поддержкой \
ФФД 1.2 (ФН-М); 2) при необходимости перерегистрируйте ККТ через ОФД или личный кабинет \
на nalog.gov.ru; 3) до перерегистрации продажа маркированных товаров на этой ККТ \
невозможна — обратитесь в обслуживающую организацию";

const STEPS_STATE: &str = "1) проверьте, открыта ли смена (при закрытой смене — откройте её); \
2) отмените незавершённый чек (CancelOpenedCheck) и пробейте его заново; \
3) если ошибка повторяется — перезагрузите ККТ";

const STEPS_UNIT: &str = "1) для штучного товара и продажи части упаковки укажите меру \
количества «штука» (MeasureOfQuantity = 0) и PackageQuantity — число единиц в упаковке; \
2) для весового и разливного товара укажите меру количества (кг, л и т. п.) без PackageQuantity; \
3) сверьте единицу измерения с карточкой товара в учётной системе";

const STEPS_STATUS: &str = "1) сверьте тип чека (продажа или возврат) с операцией над товаром; \
2) для весового и разливного товара укажите меру количества (кг, л) или PackageQuantity \
для части упаковки; 3) для возврата убедитесь, что товар с этим кодом был продан";

const STEPS_FFD: &str = "1) проверьте версию ФФД в параметрах регистрации ККТ — для \
маркированных товаров нужна ФФД 1.2; 2) проверьте, что установлен ФН-М; \
3) перерегистрируйте ККТ на ФФД 1.2 через ОФД или обратитесь в обслуживающую организацию";

const STEPS_OVERFLOW: &str = "1) закройте или отмените текущий чек; 2) разбейте продажу \
на несколько чеков с меньшим числом маркированных позиций; 3) проверьте отправку \
уведомлений в ОФД";

const STEPS_PROPERTY: &str = "1) передайте код маркировки у этой позиции или 2) уберите \
у позиции без кода маркировки отраслевой реквизит (IndustryProps) и дробное количество \
(PackageQuantity)";

const STEPS_DUPLICATE: &str = "1) проверьте, не добавлен ли один и тот же код маркировки \
в чек дважды; 2) удалите повторную позицию и пробейте чек заново";

/// Расшифровка кода ошибки маркировки ДТО 10; `None` — код не относится к маркировке.
pub fn marking_error(code: i32) -> Option<MarkingError> {
    let (constant, reason, steps) = match code {
        228 => (
            "LIBFPTR_ERROR_MARKING_CODE_CONFLICT",
            "конфликт кода маркировки с данными чека",
            STEPS_DUPLICATE,
        ),
        244 => (
            "LIBFPTR_ERROR_INVALID_MARKING_CODE_TYPE",
            "неверный тип кода маркировки",
            STEPS_RESCAN,
        ),
        401 => (
            "LIBFPTR_ERROR_MARKING_CODE_VALIDATION_IN_PROGRESS",
            "проверка кода маркировки ещё выполняется",
            STEPS_WAIT_CHECK,
        ),
        402 => (
            "LIBFPTR_ERROR_NO_CONNECTION_WITH_SERVER",
            "нет связи с сервером ИС МП (ОИСМ)",
            STEPS_OISM_LINK,
        ),
        403 => (
            "LIBFPTR_ERROR_MARKING_CODE_VALIDATION_CANCELED",
            "проверка кода маркировки отменена",
            STEPS_RESCAN,
        ),
        404 => (
            "LIBFPTR_ERROR_INVALID_MARKING_CODE_STATUS",
            "недопустимый планируемый статус товара (тег 2003) для этого кода маркировки",
            STEPS_STATUS,
        ),
        405 => (
            "LIBFPTR_ERROR_INVALID_GS1",
            "код маркировки не соответствует формату GS1",
            STEPS_RESCAN,
        ),
        406 => (
            "LIBFPTR_ERROR_MARKING_WORK_DENIED",
            "работа с маркированными товарами в ККТ запрещена",
            STEPS_REGISTRATION,
        ),
        407 => (
            "LIBFPTR_ERROR_MARKING_WORK_TEMPORARY_BLOCKED",
            "работа с маркированными товарами временно заблокирована",
            STEPS_NOTICES,
        ),
        408 => (
            "LIBFPTR_ERROR_MARKS_OVERFLOW",
            "переполнение таблицы кодов маркировки в ККТ",
            STEPS_OVERFLOW,
        ),
        409 => (
            "LIBFPTR_ERROR_INVALID_MARKING_CODE",
            "некорректный код маркировки",
            STEPS_RESCAN,
        ),
        410 => (
            "LIBFPTR_ERROR_INVALID_STATE",
            "неверное состояние ККТ для операции с маркировкой",
            STEPS_STATE,
        ),
        411 => (
            "LIBFPTR_ERROR_OFD_EXCHANGE",
            "ошибка обмена с ОФД",
            STEPS_NOTICES,
        ),
        412 => (
            "LIBFPTR_ERROR_INVALID_MEASUREMENT_UNIT",
            "недопустимая мера количества для маркированного товара (тег 2108)",
            STEPS_UNIT,
        ),
        413 => (
            "LIBFPTR_ERROR_OPERATION_DENIED_IN_CURRENT_FFD",
            "операция запрещена в текущей версии ФФД",
            STEPS_FFD,
        ),
        414 => (
            "LIBFPTR_ERROR_MARKING_OPERATION_DENIED",
            "операция с маркированным товаром запрещена",
            STEPS_REGISTRATION,
        ),
        415 => (
            "LIBFPTR_ERROR_NO_DATA_TO_SEND",
            "нет данных для отправки",
            STEPS_NOTICES,
        ),
        416 => (
            "LIBFPTR_ERROR_NO_MARKED_POSITION",
            "в чеке нет позиции с кодом маркировки",
            STEPS_RESCAN,
        ),
        417 => (
            "LIBFPTR_ERROR_HAS_NOT_SEND_NOTICES",
            "есть неотправленные уведомления о реализации маркированных товаров",
            STEPS_NOTICES,
        ),
        418 => (
            "LIBFPTR_ERROR_UPDATE_KEYS_REQUIRED",
            "требуется обновление ключей проверки кодов маркировки в ФН",
            STEPS_KEYS,
        ),
        419 => (
            "LIBFPTR_ERROR_UPDATE_KEYS_SERVICE",
            "ошибка сервиса обновления ключей проверки кодов маркировки",
            STEPS_KEYS,
        ),
        420 => (
            "LIBFPTR_ERROR_MARK_NOT_CHECKED",
            "код маркировки не проверен",
            STEPS_WAIT_CHECK,
        ),
        421 => (
            "LIBFPTR_ERROR_MARK_CHECK_TIMEOUT_EXPIRED",
            "истекло время проверки кода маркировки",
            STEPS_OISM_LINK,
        ),
        422 => (
            "LIBFPTR_ERROR_NO_MARKING_CODE_IN_TABLE",
            "код маркировки не найден среди проверенных в ККТ",
            STEPS_WAIT_CHECK,
        ),
        423 => (
            "LIBFPTR_ERROR_CHEKING_MARK_IN_PROGRESS",
            "проверка кода маркировки ещё выполняется",
            STEPS_WAIT_CHECK,
        ),
        424 => (
            "LIBFPTR_ERROR_INVALID_SERVER_ADDRESS",
            "неверный адрес сервера ИС МП (ОИСМ)",
            STEPS_OISM_LINK,
        ),
        425 => (
            "LIBFPTR_ERROR_UPDATE_KEYS_TIMEOUT",
            "истекло время обновления ключей проверки кодов маркировки",
            STEPS_KEYS,
        ),
        426 => (
            "LIBFPTR_ERROR_PROPERTY_FOR_MARKING_POSITION_ONLY",
            "реквизит допустим только для позиции с кодом маркировки",
            STEPS_PROPERTY,
        ),
        _ => return None,
    };
    Some(MarkingError {
        constant,
        reason,
        steps,
    })
}

/// Дописывает к ошибке ДТО 10 с кодом маркировки причину и порядок действий:
/// `«текст ДТО 10» — причина (константа). Что сделать: 1) …`. Код ошибки не меняется,
/// прочие ошибки возвращаются как есть.
pub fn explain(err: OpenKkmError) -> OpenKkmError {
    match err {
        OpenKkmError::FiscalDevice { code, message } => {
            let message = match marking_error(code) {
                Some(info) if !message.contains(ACTIONS_MARKER) => {
                    let head = message.trim();
                    let head = if head.is_empty() {
                        format!("Ошибка маркировки ДТО 10: {}", info.reason)
                    } else {
                        format!("{head} — {}", info.reason)
                    };
                    append_actions(&format!("{head} ({})", info.constant), info.steps)
                }
                _ => message,
            };
            OpenKkmError::FiscalDevice { code, message }
        }
        other => other,
    }
}

/// Итог проверки кода маркировки по тегу 2106.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Все выполненные проверки положительны и хотя бы одна выполнена — «[М+]».
    Positive,
    /// Хотя бы одна выполненная проверка отрицательна — «[М-]».
    Negative,
    /// Ни ФН, ни ОИСМ код не проверили — «[М]».
    NotChecked,
}

/// Итог по битам тега 2106.
pub fn check_outcome(raw: u8) -> CheckOutcome {
    let fn_checked = raw & 0x01 != 0;
    let fn_ok = raw & 0x02 != 0;
    let oism_checked = raw & 0x04 != 0;
    let oism_ok = raw & 0x08 != 0;
    if (fn_checked && !fn_ok) || (oism_checked && !oism_ok) {
        CheckOutcome::Negative
    } else if fn_checked || oism_checked {
        CheckOutcome::Positive
    } else {
        CheckOutcome::NotChecked
    }
}

/// Расшифровка тега 2106 на русском: итог и состояние проверок ФН и ОИСМ.
pub fn describe_2106(raw: u8) -> String {
    let fn_part = match (raw & 0x01 != 0, raw & 0x02 != 0) {
        (false, _) => "ФН: код проверки не проверен",
        (true, true) => "ФН: код проверки корректен",
        (true, false) => "ФН: код проверки некорректен",
    };
    let oism_part = match (raw & 0x04 != 0, raw & 0x08 != 0) {
        (false, _) => "ОИСМ: ответ не получен",
        (true, true) => "ОИСМ: статус товара корректен",
        (true, false) => "ОИСМ: статус товара некорректен",
    };
    let head = match check_outcome(raw) {
        CheckOutcome::Positive => "[М+] Проверка кода маркировки пройдена",
        CheckOutcome::Negative => "[М-] Код маркировки не прошёл проверку",
        CheckOutcome::NotChecked => "[М] Код маркировки не проверен",
    };
    format!("{head} ({fn_part}; {oism_part}; тег 2106 = {raw})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marking_codes_follow_libfptr10_enum_order() {
        let first = marking_error(401).map(|e| e.constant);
        assert_eq!(
            first,
            Some("LIBFPTR_ERROR_MARKING_CODE_VALIDATION_IN_PROGRESS")
        );
        assert_eq!(
            marking_error(426).map(|e| e.constant),
            Some("LIBFPTR_ERROR_PROPERTY_FOR_MARKING_POSITION_ONLY")
        );
        for code in 401..=426 {
            let info = marking_error(code);
            assert!(info.is_some(), "нет расшифровки кода {code}");
            if let Some(info) = info {
                assert!(info.steps.starts_with("1) "), "код {code}");
            }
        }
        assert!(marking_error(400).is_none());
        assert!(marking_error(427).is_none());
        assert!(marking_error(2).is_none());
    }

    #[test]
    fn explain_appends_reason_and_steps_keeping_code() {
        let err = explain(OpenKkmError::FiscalDevice {
            code: 402,
            message: "Нет связи с сервером".into(),
        });
        let (code, message) = match err {
            OpenKkmError::FiscalDevice { code, message } => (code, message),
            other => (0, other.to_string()),
        };
        assert_eq!(code, 402, "{message}");
        assert!(message.starts_with("Нет связи с сервером — нет связи с сервером ИС МП"));
        assert!(message.contains("LIBFPTR_ERROR_NO_CONNECTION_WITH_SERVER"));
        assert!(message.contains("Что сделать: 1) "), "{message}");
        // Повторное применение не дублирует порядок действий.
        let again = explain(OpenKkmError::FiscalDevice {
            code,
            message: message.clone(),
        });
        assert!(matches!(again, OpenKkmError::FiscalDevice { message: m, .. } if m == message));
    }

    #[test]
    fn explain_leaves_other_errors_untouched() {
        let err = explain(OpenKkmError::FiscalDevice {
            code: 68,
            message: "Смена закрыта".into(),
        });
        assert!(
            matches!(err, OpenKkmError::FiscalDevice { message, .. } if message == "Смена закрыта")
        );
        let empty = explain(OpenKkmError::FiscalDevice {
            code: 418,
            message: String::new(),
        });
        assert!(matches!(empty, OpenKkmError::FiscalDevice { message, .. }
            if message.starts_with("Ошибка маркировки ДТО 10: требуется обновление ключей")));
    }

    #[test]
    fn tag_2106_bits_are_decoded() {
        assert_eq!(check_outcome(0x0F), CheckOutcome::Positive);
        assert_eq!(check_outcome(0x03), CheckOutcome::Positive);
        assert_eq!(check_outcome(0x00), CheckOutcome::NotChecked);
        assert_eq!(check_outcome(0x01), CheckOutcome::Negative);
        assert_eq!(check_outcome(0x07), CheckOutcome::Negative);
        let text = describe_2106(15);
        assert!(text.starts_with("[М+]"), "{text}");
        assert!(text.contains("ОИСМ: статус товара корректен"));
        let text = describe_2106(7);
        assert!(text.starts_with("[М-]"), "{text}");
        assert!(text.contains("ОИСМ: статус товара некорректен"));
        assert!(describe_2106(0).starts_with("[М] "));
    }
}
