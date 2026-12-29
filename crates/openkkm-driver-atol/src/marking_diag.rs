//! Расшифровка ошибок маркировки ДТО 10.
//!
//! Коды ошибок — перечисление `enum libfptr_error` заголовка `libfptr10.h` из комплекта
//! ДТО 10 (блок `LIBFPTR_ERROR_BASE_MARKING = 400` … `LIBFPTR_ERROR_MARKING_END = 499`, а также
//! `LIBFPTR_ERROR_MARKING_CODE_CONFLICT` и `LIBFPTR_ERROR_INVALID_MARKING_CODE_TYPE` в общем
//! списке). Числовые значения следуют из порядка перечисления. Тексты причин — только перевод
//! имён констант на русский: заголовок не описывает условия, при которых ошибка возникает,
//! поэтому причина не утверждает больше, чем сказано в имени константы. Порядок действий —
//! общие шаги кассира для проверки возможных причин, без данных чека и покупателя; шаги
//! не предлагают менять реквизиты позиции так, чтобы чек перестал соответствовать фактической
//! продаже.
//!
//! Порядок действий дописывается в конец текста ошибки после метки
//! [`openkkm_core::acquiring_actions::ACTIONS_MARKER`]: ответ `/Execute` переносит его в поле
//! `Message`, а веб-интерфейс показывает каждый шаг с новой строки.
//!
//! Расшифровка тега 2106 (результат проверки КМ) — общая для драйверов, в
//! [`openkkm_core::marking_check`].

use openkkm_core::acquiring_actions::{append_actions, ACTIONS_MARKER};
use openkkm_core::error::OpenKkmError;

/// Расшифровка кода ошибки маркировки ДТО 10.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkingError {
    /// Имя константы в `libfptr10.h`.
    pub constant: &'static str,
    /// Причина на русском — перевод имени константы.
    pub reason: &'static str,
    /// Порядок действий (`1) …; 2) …`).
    pub steps: &'static str,
}

/// Как передать количество маркированного товара — общая часть шагов для ошибок единицы
/// измерения и статуса товара. В этом драйвере положительный PackageQuantity означает продажу
/// части упаковки: позиция получает дробное количество (`fractionalQuantity`), а планируемый
/// статус товара меняется на `itemDryForSale` / `itemDryReturn`.
macro_rules! quantity_kinds {
    () => {
        "целая единица штучного товара — мера количества «штука» (MeasureOfQuantity = 0), \
Quantity — число проданных единиц, PackageQuantity не передавайте; часть упаковки — \
MeasureOfQuantity = 0, PackageQuantity — число единиц в упаковке, Quantity — сколько единиц \
из неё продано; весовой или разливной товар — мера количества, в которой товар учитывается \
(кг, л и т. п.), без PackageQuantity"
    };
}

/// Предупреждение: PackageQuantity у целой штуки меняет фискальные реквизиты позиции.
macro_rules! no_package_for_whole_item {
    () => {
        "не добавляйте PackageQuantity к целой штуке, чтобы обойти ошибку: позиция будет \
зарегистрирована как продажа части упаковки — с дробным количеством и другим планируемым \
статусом товара"
    };
}

const STEPS_RESCAN: &str = "1) отсканируйте код маркировки ещё раз с упаковки товара; \
2) убедитесь, что учётная система передаёт полный код маркировки (с символами-разделителями GS), \
а не только GTIN или тег 1162; 3) проверьте настройки сканера: раскладка клавиатуры, \
передача символа GS, отсутствие лишних префиксов и суффиксов";

const STEPS_WAIT_CHECK: &str = "1) дождитесь завершения проверки предыдущего кода маркировки \
(несколько секунд); 2) повторите операцию; 3) если ошибка повторяется — отмените чек \
и пробейте его заново";

const STEPS_SERVER_LINK: &str = "1) проверьте подключение ККТ или компьютера к интернету; \
2) проверьте адрес сервера ОИСМ и параметры ОФД в настройках ККТ; \
3) проверьте в OpenKKM настройки разрешительного режима (ТС ПИоТ, ЛМ ЧЗ) и доступность \
Локального модуля ЧЗ; 4) повторите операцию — если статус товара ОИСМ не проверен, результат \
проверки в чеке будет «[М]» при положительной проверке КП КМ в ФН или «[М-]» \
при отрицательной (таблица 111 приказа ФНС России № ЕД-7-20/662@)";

const STEPS_NOTICES: &str = "1) проверьте связь ККТ с ОФД (команда «Отчёт о состоянии расчётов» \
/ OfdReport в OpenKKM); 2) дождитесь отправки накопленных уведомлений о реализации \
маркированных товаров; 3) если уведомления не уходят — проверьте параметры ОФД в ККТ \
и срок действия договора с ОФД";

const STEPS_KEYS: &str = "1) подключите ККТ к интернету; 2) выполните обновление ключей \
проверки кодов маркировки ФН (утилита настройки ДТО 10 или сервисный инженер); \
3) проверьте адрес сервера обновления ключей в настройках ККТ; 4) повторите операцию";

const STEPS_REGISTRATION: &str = "1) проверьте, что ККТ зарегистрирована для работы \
с маркированными товарами (признак в параметрах регистрации) и установлен ФН с поддержкой \
ФФД 1.2 (ФН-М); 2) если признака нет — перерегистрацию ККТ выполняйте через ОФД или личный \
кабинет на nalog.gov.ru либо обратитесь в обслуживающую организацию";

const STEPS_OPERATION: &str = "1) сверьте тип чека (продажа или возврат) с фактической \
операцией над товаром; 2) проверьте, что ККТ зарегистрирована для работы с маркированными \
товарами и установлен ФН-М с ФФД 1.2; 3) если ошибка повторяется — обратитесь \
в обслуживающую организацию";

const STEPS_STATE: &str = "1) проверьте, открыта ли смена (при закрытой смене — откройте её); \
2) если на ККТ остался незавершённый чек — отмените его (CancelOpenedCheck) и пробейте \
заново; 3) если ошибка повторяется — перезагрузите ККТ";

const STEPS_UNIT: &str = concat!(
    "1) сверьте, как продаётся товар, и передайте количество соответственно: ",
    quantity_kinds!(),
    "; 2) ",
    no_package_for_whole_item!(),
    "; 3) сверьте единицу измерения с карточкой товара в учётной системе"
);

const STEPS_STATUS: &str = concat!(
    "1) сверьте тип чека (продажа или возврат) с фактической операцией над товаром; \
2) сверьте, как передано количество: ",
    quantity_kinds!(),
    "; ",
    no_package_for_whole_item!(),
    "; 3) для возврата убедитесь, что товар с этим кодом был продан"
);

const STEPS_FFD: &str = "1) проверьте версию ФФД в параметрах регистрации ККТ — для \
маркированных товаров нужна ФФД 1.2; 2) проверьте, что установлен ФН-М; \
3) перерегистрацию ККТ на ФФД 1.2 выполняйте через ОФД или обратитесь в обслуживающую \
организацию";

const STEPS_OVERFLOW: &str = "1) закройте или отмените текущий чек; 2) разбейте продажу \
на несколько чеков с меньшим числом маркированных позиций; 3) проверьте отправку \
уведомлений в ОФД";

const STEPS_PROPERTY: &str = "1) если товар маркированный — передайте у позиции код \
маркировки; 2) если товар без маркировки — проверьте в карточке товара учётной системы, \
не передаются ли у позиции поля для маркированных товаров (PackageQuantity, IndustryProps); \
3) убрав PackageQuantity, проверьте Quantity: без PackageQuantity оно означает число целых \
единиц товара, а не единиц из упаковки — количество и сумма в чеке должны остаться \
фактическими";

const STEPS_DUPLICATE: &str = "1) проверьте, не добавлен ли один и тот же код маркировки \
в чек дважды; 2) удалите повторную позицию и пробейте чек заново";

/// Расшифровка кода ошибки маркировки ДТО 10; `None` — код не относится к маркировке.
pub fn marking_error(code: i32) -> Option<MarkingError> {
    let (constant, reason, steps) = match code {
        228 => (
            "LIBFPTR_ERROR_MARKING_CODE_CONFLICT",
            "конфликт кода маркировки",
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
            "нет связи с сервером",
            STEPS_SERVER_LINK,
        ),
        403 => (
            "LIBFPTR_ERROR_MARKING_CODE_VALIDATION_CANCELED",
            "проверка кода маркировки отменена",
            STEPS_RESCAN,
        ),
        404 => (
            "LIBFPTR_ERROR_INVALID_MARKING_CODE_STATUS",
            "неверный статус кода маркировки",
            STEPS_STATUS,
        ),
        405 => (
            "LIBFPTR_ERROR_INVALID_GS1",
            "неверный код GS1",
            STEPS_RESCAN,
        ),
        406 => (
            "LIBFPTR_ERROR_MARKING_WORK_DENIED",
            "работа с маркировкой запрещена",
            STEPS_REGISTRATION,
        ),
        407 => (
            "LIBFPTR_ERROR_MARKING_WORK_TEMPORARY_BLOCKED",
            "работа с маркировкой временно заблокирована",
            STEPS_NOTICES,
        ),
        408 => (
            "LIBFPTR_ERROR_MARKS_OVERFLOW",
            "переполнение кодов маркировки",
            STEPS_OVERFLOW,
        ),
        409 => (
            "LIBFPTR_ERROR_INVALID_MARKING_CODE",
            "неверный код маркировки",
            STEPS_RESCAN,
        ),
        410 => (
            "LIBFPTR_ERROR_INVALID_STATE",
            "неверное состояние",
            STEPS_STATE,
        ),
        411 => (
            "LIBFPTR_ERROR_OFD_EXCHANGE",
            "ошибка обмена с ОФД",
            STEPS_NOTICES,
        ),
        412 => (
            "LIBFPTR_ERROR_INVALID_MEASUREMENT_UNIT",
            "неверная единица измерения",
            STEPS_UNIT,
        ),
        413 => (
            "LIBFPTR_ERROR_OPERATION_DENIED_IN_CURRENT_FFD",
            "операция запрещена в текущей версии ФФД",
            STEPS_FFD,
        ),
        414 => (
            "LIBFPTR_ERROR_MARKING_OPERATION_DENIED",
            "операция с маркировкой запрещена",
            STEPS_OPERATION,
        ),
        415 => (
            "LIBFPTR_ERROR_NO_DATA_TO_SEND",
            "нет данных для отправки",
            STEPS_NOTICES,
        ),
        416 => (
            "LIBFPTR_ERROR_NO_MARKED_POSITION",
            "нет позиции с маркировкой",
            STEPS_RESCAN,
        ),
        417 => (
            "LIBFPTR_ERROR_HAS_NOT_SEND_NOTICES",
            "есть неотправленные уведомления",
            STEPS_NOTICES,
        ),
        418 => (
            "LIBFPTR_ERROR_UPDATE_KEYS_REQUIRED",
            "требуется обновление ключей",
            STEPS_KEYS,
        ),
        419 => (
            "LIBFPTR_ERROR_UPDATE_KEYS_SERVICE",
            "ошибка сервиса обновления ключей",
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
            STEPS_SERVER_LINK,
        ),
        422 => (
            "LIBFPTR_ERROR_NO_MARKING_CODE_IN_TABLE",
            "кода маркировки нет в таблице",
            STEPS_WAIT_CHECK,
        ),
        423 => (
            "LIBFPTR_ERROR_CHEKING_MARK_IN_PROGRESS",
            "проверка кода маркировки ещё выполняется",
            STEPS_WAIT_CHECK,
        ),
        424 => (
            "LIBFPTR_ERROR_INVALID_SERVER_ADDRESS",
            "неверный адрес сервера",
            STEPS_SERVER_LINK,
        ),
        425 => (
            "LIBFPTR_ERROR_UPDATE_KEYS_TIMEOUT",
            "истекло время обновления ключей",
            STEPS_KEYS,
        ),
        426 => (
            "LIBFPTR_ERROR_PROPERTY_FOR_MARKING_POSITION_ONLY",
            "реквизит только для позиции с маркировкой",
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
        assert!(message.starts_with("Нет связи с сервером — нет связи с сервером ("));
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

    /// Ревью: подсказка к 412 не должна советовать PackageQuantity для целой штуки —
    /// положительный PackageQuantity делает позицию продажей части упаковки
    /// (`fractionalQuantity`, статус `itemDryForSale` / `itemDryReturn`).
    #[test]
    fn unit_and_status_steps_separate_whole_item_part_and_weight() {
        for code in [412, 404] {
            let steps = marking_error(code).map(|e| e.steps).unwrap_or_default();
            assert!(
                steps.contains("целая единица штучного товара — мера количества «штука» (MeasureOfQuantity = 0), Quantity — число проданных единиц, PackageQuantity не передавайте"),
                "{code}: {steps}"
            );
            assert!(
                steps.contains("часть упаковки — MeasureOfQuantity = 0, PackageQuantity — число единиц в упаковке"),
                "{code}: {steps}"
            );
            assert!(
                steps.contains("весовой или разливной товар — мера количества"),
                "{code}: {steps}"
            );
            assert!(steps.contains("без PackageQuantity"), "{code}: {steps}");
            assert!(
                steps.contains("не добавляйте PackageQuantity к целой штуке"),
                "{code}: {steps}"
            );
            assert!(!steps.contains("для штучного товара и продажи части упаковки"));
        }
    }

    /// Причина — перевод имени константы, без уточнений, которых в имени нет.
    #[test]
    fn reasons_do_not_claim_more_than_constant_name() {
        for code in (401..=426).chain([228, 244]) {
            let Some(info) = marking_error(code) else {
                continue;
            };
            for extra in ["тег ", "ОИСМ", "ИС МП", "ФН", "ККТ", "чека"] {
                assert!(
                    !info.reason.contains(extra),
                    "{}: «{}» содержит «{extra}»",
                    info.constant,
                    info.reason
                );
            }
        }
    }

    /// Подсказка к 426 не предлагает убрать PackageQuantity, не пересчитав количество.
    #[test]
    fn property_steps_keep_actual_quantity() {
        let steps = marking_error(426).map(|e| e.steps).unwrap_or_default();
        assert!(steps.contains("число целых единиц товара"), "{steps}");
        assert!(steps.contains("должны остаться фактическими"), "{steps}");
    }
}
