//! Оплата цифровыми рублями (`PAY-02`) и сведения о безналичных оплатах (теги 1234–1238).
//!
//! Источник требований — приказ ФНС России от 14.09.2020 № ЕД-7-20/662@ в редакции
//! приказа от 26.03.2025 № ЕД-7-20/236@ (таблицы 4, 5, 11.3, 11.4):
//!
//! * оплата цифровыми рублями — безналичная оплата, её сумма входит в «сумму по чеку (БСО)
//!   безналичными» (тег 1081);
//! * чек может включать «сведения обо всех оплатах по чеку безналичными» (тег 1234,
//!   необязательный), состоящие из «сведений об оплате безналичными» (тег 1235): сумма
//!   (тег 1082, VLN, до 6 байт), признак способа оплаты (тег 1236, byte), идентификаторы
//!   оплаты (тег 1237, строка до 256 символов, **обязателен** в составе 1235) и
//!   дополнительные сведения (тег 1238, строка до 256 символов);
//! * значения признака способа оплаты (тег 1236) устанавливает ФНС России отдельным
//!   порядком (примечание 1 к таблице 11.3). Для цифрового рубля используется код
//!   [`NON_CASH_METHOD_DIGITAL_RUBLE`] — подробности и оговорки в `docs/STANDARDS.md`.
//!
//! «Признак предмета расчёта» (тег 1212) описывает товар, а не способ оплаты; значения 34
//! в таблице 101 приказа (в т. ч. в редакции приказа от 08.12.2025 № ЕД-7-20/1050@) нет,
//! поэтому оно отклоняется до обращения к ККТ.

use crate::api::{CommandRequest, NonCashPaymentDetail};
use crate::money;
use crate::{OpenKkmError, Result};

/// Признак способа оплаты безналичными (тег 1236): банковская карта.
pub const NON_CASH_METHOD_CARD: u8 = 1;
/// Признак способа оплаты безналичными (тег 1236): СБП.
pub const NON_CASH_METHOD_SBP: u8 = 2;
/// Признак способа оплаты безналичными (тег 1236): цифровой рубль.
pub const NON_CASH_METHOD_DIGITAL_RUBLE: u8 = 3;

/// Максимальная длина «идентификаторов безналичной оплаты» (тег 1237), символов.
pub const NON_CASH_ID_MAX_CHARS: usize = 256;
/// Максимальная длина «дополнительных сведений о безналичной оплате» (тег 1238), символов.
pub const NON_CASH_ADDITIONAL_MAX_CHARS: usize = 256;
/// Максимум VLN в 6 байтах (тег 1082), копеек.
pub const NON_CASH_SUM_MAX_KOPECKS: i64 = (1 << 48) - 1;

/// Значение «признака предмета расчёта» (тег 1212), которого нет в таблице 101 приказа ФНС.
const UNAPPROVED_SUBJECT_SIGN_34: u8 = 34;

fn invalid(msg: impl Into<String>) -> OpenKkmError {
    OpenKkmError::InvalidRequest(msg.into())
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Сумма `DigitalRuble` в копейках (0, если поле не передано). Отрицательная, NaN и
/// бесконечность — ошибка.
pub fn digital_ruble_kopecks(req: &CommandRequest) -> Result<i64> {
    match req.digital_ruble {
        None => Ok(0),
        Some(v) => money::to_kopecks(v).ok_or_else(|| {
            invalid("DigitalRuble: недопустимая сумма (отрицательная, NaN или бесконечность)")
        }),
    }
}

/// Проверка реквизитов оплаты цифровыми рублями и сведений о безналичных оплатах
/// (теги 1234–1238) до эквайринга и до обращения к ККТ.
///
/// `non_cash_total` — итог безналичной оплаты чека (тег 1081) в копейках, уже включающий
/// `DigitalRuble`. Нормализует `DigitalRuble` до копеек и обрезает пробелы у
/// `DigitalRubleId`.
pub fn validate(req: &mut CommandRequest, non_cash_total: i64) -> Result<()> {
    req.digital_ruble_id = non_empty(req.digital_ruble_id.as_deref()).map(str::to_string);
    // `/Execute` — слой совместимости: запросы без новых полей проверяются как прежде.
    if req.digital_ruble.is_none() && req.digital_ruble_id.is_none() {
        return Ok(());
    }
    if let Some(item) = req
        .check_strings
        .iter()
        .flatten()
        .filter_map(|line| line.register.as_ref())
        .find(|reg| reg.sign_calculation_object == Some(UNAPPROVED_SUBJECT_SIGN_34))
    {
        return Err(invalid(format!(
            "Позиция «{}»: значение 34 признака предмета расчёта (тег 1212) не утверждено ФНС. \
             Оплату цифровыми рублями передайте в поле DigitalRuble, а признак предмета \
             расчёта укажите по товару",
            item.name.trim()
        )));
    }

    let digital = digital_ruble_kopecks(req)?;
    if req.digital_ruble.is_some() {
        req.digital_ruble = Some(money::kopecks_to_rub(digital));
    }
    if let Some(id) = req.digital_ruble_id.as_deref() {
        if digital == 0 {
            return Err(invalid(
                "DigitalRubleId передан без суммы оплаты цифровыми рублями DigitalRuble",
            ));
        }
        if id.chars().count() > NON_CASH_ID_MAX_CHARS {
            return Err(invalid(format!(
                "DigitalRubleId: идентификатор оплаты длиннее {NON_CASH_ID_MAX_CHARS} символов (тег 1237)"
            )));
        }
    }
    if digital > NON_CASH_SUM_MAX_KOPECKS {
        return Err(invalid(
            "DigitalRuble: сумма превышает допустимую для тега 1082",
        ));
    }

    let details = req.non_cash_payments.as_deref().unwrap_or_default();
    let mut details_total = 0i64;
    let mut digital_details = 0i64;
    let mut has_digital_detail = false;
    for (i, d) in details.iter().enumerate() {
        let n = i + 1;
        let sum = money::to_kopecks(d.sum).ok_or_else(|| {
            invalid(format!(
                "NonCashPayments[{n}].Sum: недопустимая сумма (тег 1082)"
            ))
        })?;
        if sum > NON_CASH_SUM_MAX_KOPECKS {
            return Err(invalid(format!(
                "NonCashPayments[{n}].Sum: сумма превышает допустимую для тега 1082"
            )));
        }
        if d.id
            .as_deref()
            .is_some_and(|s| s.trim().chars().count() > NON_CASH_ID_MAX_CHARS)
        {
            return Err(invalid(format!(
                "NonCashPayments[{n}].Id: длиннее {NON_CASH_ID_MAX_CHARS} символов (тег 1237)"
            )));
        }
        if d.additional_info
            .as_deref()
            .is_some_and(|s| s.trim().chars().count() > NON_CASH_ADDITIONAL_MAX_CHARS)
        {
            return Err(invalid(format!(
                "NonCashPayments[{n}].AdditionalInfo: длиннее {NON_CASH_ADDITIONAL_MAX_CHARS} символов (тег 1238)"
            )));
        }
        if d.method == NON_CASH_METHOD_DIGITAL_RUBLE {
            has_digital_detail = true;
            if non_empty(d.id.as_deref()).is_none() {
                return Err(invalid(format!(
                    "NonCashPayments[{n}]: для оплаты цифровыми рублями обязателен идентификатор \
                     оплаты Id (тег 1237)"
                )));
            }
            digital_details = digital_details
                .checked_add(sum)
                .ok_or_else(|| invalid("Переполнение суммы безналичных оплат"))?;
        }
        details_total = details_total
            .checked_add(sum)
            .ok_or_else(|| invalid("Переполнение суммы безналичных оплат"))?;
    }
    if req.digital_ruble_id.is_some() {
        if has_digital_detail {
            return Err(invalid(
                "Оплата цифровыми рублями указана дважды: DigitalRubleId и запись NonCashPayments \
                 со способом оплаты 3. Оставьте что-то одно",
            ));
        }
        details_total = details_total
            .checked_add(digital)
            .ok_or_else(|| invalid("Переполнение суммы безналичных оплат"))?;
    } else if has_digital_detail && digital > 0 && digital_details != digital {
        return Err(invalid(
            "Сумма записей NonCashPayments со способом оплаты 3 (цифровой рубль) не совпадает с \
             DigitalRuble",
        ));
    }
    if details_total > non_cash_total {
        return Err(invalid(
            "Сумма сведений о безналичных оплатах (тег 1082) превышает сумму безналичной оплаты \
             чека (тег 1081)",
        ));
    }
    Ok(())
}

/// «Сведения об оплате безналичными» (тег 1235) для оплаты цифровыми рублями, которые
/// формирует OpenKKM: только если передан идентификатор оплаты `DigitalRubleId` — без него
/// (тег 1237 обязателен) сумма передаётся лишь в теге 1081.
pub fn detail(req: &CommandRequest) -> Option<NonCashPaymentDetail> {
    let id = non_empty(req.digital_ruble_id.as_deref())?;
    let sum = req.digital_ruble.filter(|v| *v > 0.0)?;
    Some(NonCashPaymentDetail {
        sum,
        method: NON_CASH_METHOD_DIGITAL_RUBLE,
        id: Some(id.to_string()),
        additional_info: None,
    })
}

/// Добавляет сведения об оплате цифровыми рублями (см. [`detail`]) в `NonCashPayments`.
pub fn append_detail(req: &mut CommandRequest) {
    if let Some(d) = detail(req) {
        req.non_cash_payments.get_or_insert_with(Vec::new).push(d);
    }
}

/// Чек с оплатой цифровыми рублями (`DigitalRuble` > 0), в сведениях о безналичных оплатах
/// которого есть запись со способом оплаты 3 — драйвер должен передать тег 1234.
pub fn has_digital_ruble_detail(req: &CommandRequest) -> bool {
    req.digital_ruble.is_some_and(|v| v > 0.0)
        && req
            .non_cash_payments
            .iter()
            .flatten()
            .any(|d| d.method == NON_CASH_METHOD_DIGITAL_RUBLE && d.sum > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{CheckString, RegisterItem};

    fn req(digital: Option<f64>, id: Option<&str>) -> CommandRequest {
        CommandRequest {
            command: "RegisterCheck".into(),
            digital_ruble: digital,
            digital_ruble_id: id.map(str::to_string),
            ..Default::default()
        }
    }

    fn nc(sum: f64, method: u8, id: Option<&str>) -> NonCashPaymentDetail {
        NonCashPaymentDetail {
            sum,
            method,
            id: id.map(str::to_string),
            additional_info: None,
        }
    }

    #[test]
    fn digital_ruble_with_id_forms_tag_1235_with_method_3() -> Result<()> {
        let mut r = req(Some(150.004), Some("  DR-0001  "));
        validate(&mut r, 15000)?;
        assert_eq!(r.digital_ruble, Some(150.0));
        assert_eq!(r.digital_ruble_id.as_deref(), Some("DR-0001"));
        let d = detail(&r).ok_or_else(|| invalid("нет записи"))?;
        assert_eq!(d.method, NON_CASH_METHOD_DIGITAL_RUBLE);
        assert_eq!(d.method, 3);
        assert_eq!(d.sum, 150.0);
        assert_eq!(d.id.as_deref(), Some("DR-0001"));
        append_detail(&mut r);
        assert!(has_digital_ruble_detail(&r));
        Ok(())
    }

    #[test]
    fn digital_ruble_without_id_goes_only_to_tag_1081() -> Result<()> {
        let mut r = req(Some(100.0), None);
        validate(&mut r, 10000)?;
        assert!(detail(&r).is_none());
        append_detail(&mut r);
        assert!(r.non_cash_payments.is_none());
        Ok(())
    }

    #[test]
    fn invalid_amounts_and_ids_are_rejected() {
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(validate(&mut req(Some(bad), None), 0).is_err(), "{bad}");
        }
        assert!(validate(&mut req(Some(0.0), Some("X")), 0).is_err());
        assert!(validate(&mut req(None, Some("X")), 0).is_err());
        let long = "Я".repeat(NON_CASH_ID_MAX_CHARS + 1);
        assert!(validate(&mut req(Some(1.0), Some(&long)), 100).is_err());
        let max = "Я".repeat(NON_CASH_ID_MAX_CHARS);
        assert!(validate(&mut req(Some(1.0), Some(&max)), 100).is_ok());
        // Пустой идентификатор — как отсутствующий.
        let mut r = req(Some(1.0), Some("   "));
        assert!(validate(&mut r, 100).is_ok());
        assert!(r.digital_ruble_id.is_none());
    }

    // Слой совместимости: запрос без DigitalRuble/DigitalRubleId проверяется как до PAY-02.
    #[test]
    fn requests_without_new_fields_are_not_tightened() {
        let mut r = req(None, Some("   "));
        r.non_cash_payments = Some(vec![nc(10.0, 3, None), nc(-1.0, 1, None)]);
        r.check_strings = Some(vec![CheckString {
            register: Some(RegisterItem {
                name: "Хлеб".into(),
                sign_calculation_object: Some(34),
                ..Default::default()
            }),
            ..Default::default()
        }]);
        assert!(validate(&mut r, 0).is_ok());
        assert!(r.digital_ruble_id.is_none());
    }

    #[test]
    fn digital_ruble_detail_requires_tag_1237() {
        let mut r = req(Some(10.0), None);
        r.non_cash_payments = Some(vec![nc(10.0, 3, None)]);
        assert!(validate(&mut r, 1000).is_err());
        r.non_cash_payments = Some(vec![nc(10.0, 3, Some(" "))]);
        assert!(validate(&mut r, 1000).is_err());
        r.non_cash_payments = Some(vec![nc(10.0, 3, Some("DR-1"))]);
        assert!(validate(&mut r, 1000).is_ok());
        // Запись по карте без RRN — прежнее поведение, не ошибка.
        r.non_cash_payments = Some(vec![nc(10.0, 1, None), nc(10.0, 3, Some("DR-1"))]);
        assert!(validate(&mut r, 2000).is_ok());
    }

    #[test]
    fn duplicate_or_inconsistent_digital_ruble_is_rejected() {
        let mut r = req(Some(10.0), Some("DR-1"));
        r.non_cash_payments = Some(vec![nc(10.0, 3, Some("DR-1"))]);
        assert!(validate(&mut r, 1000).is_err());

        let mut r = req(Some(10.0), None);
        r.non_cash_payments = Some(vec![nc(5.0, 3, Some("DR-1"))]);
        assert!(validate(&mut r, 1000).is_err());
        r.non_cash_payments = Some(vec![nc(10.0, 3, Some("DR-1"))]);
        assert!(validate(&mut r, 1000).is_ok());
    }

    #[test]
    fn details_cannot_exceed_tag_1081() {
        let mut r = req(Some(10.0), Some("DR-1"));
        r.non_cash_payments = Some(vec![nc(5.0, 1, Some("RRN"))]);
        assert!(validate(&mut r, 1500).is_ok());
        assert!(validate(&mut r, 1499).is_err());
        let mut r = req(Some(0.0), None);
        r.non_cash_payments = Some(vec![nc(-1.0, 1, None)]);
        assert!(validate(&mut r, 1000).is_err());
    }

    #[test]
    fn subject_sign_34_is_rejected_with_explanation() {
        let mut r = req(Some(10.0), None);
        r.check_strings = Some(vec![CheckString {
            register: Some(RegisterItem {
                name: "Хлеб".into(),
                sign_calculation_object: Some(34),
                ..Default::default()
            }),
            ..Default::default()
        }]);
        let err = validate(&mut r, 1000)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            err.contains("тег 1212") && err.contains("DigitalRuble"),
            "{err}"
        );
        if let Some(reg) = r
            .check_strings
            .as_mut()
            .and_then(|l| l.first_mut())
            .and_then(|l| l.register.as_mut())
        {
            reg.sign_calculation_object = Some(33);
        }
        assert!(validate(&mut r, 1000).is_ok());
    }
}
