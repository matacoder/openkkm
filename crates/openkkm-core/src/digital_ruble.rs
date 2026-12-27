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

/// Причина, по которой список не может быть передан как тег 1234: запись без
/// идентификатора оплаты (тег 1237 обязателен в составе 1235), недопустимая сумма или
/// сумма записей (тег 1082), не равная сумме безналичной оплаты чека (тег 1081). Записи с
/// нулевой суммой не учитываются. `None` — список пуст или полон и корректен.
pub fn composition_problem(list: &[NonCashPaymentDetail], non_cash_total: i64) -> Option<String> {
    let mut total = 0i64;
    let mut any = false;
    for (i, d) in list.iter().enumerate() {
        let n = i + 1;
        let Some(sum) = money::to_kopecks(d.sum).filter(|s| *s <= NON_CASH_SUM_MAX_KOPECKS) else {
            return Some(format!(
                "NonCashPayments[{n}].Sum: недопустимая сумма (тег 1082)"
            ));
        };
        if sum == 0 {
            continue;
        }
        any = true;
        if non_empty(d.id.as_deref()).is_none() {
            return Some(format!(
                "NonCashPayments[{n}] (способ оплаты {}): нет идентификатора оплаты Id — тег 1237 \
                 обязателен в сведениях об оплате безналичными (тег 1235)",
                d.method
            ));
        }
        let Some(next) = total.checked_add(sum) else {
            return Some("Переполнение суммы безналичных оплат (тег 1082)".into());
        };
        total = next;
    }
    if any && total != non_cash_total {
        return Some(format!(
            "Сумма сведений о безналичных оплатах ({:.2}, тег 1082) не равна сумме безналичной \
             оплаты чека ({:.2}, тег 1081): тег 1234 — сведения обо всех безналичных оплатах. \
             Передайте в NonCashPayments записи о каждой безналичной оплате",
            money::kopecks_to_rub(total),
            money::kopecks_to_rub(non_cash_total)
        ));
    }
    None
}

/// Окончательный состав сведений обо всех оплатах безналичными (тег 1234), который
/// получит драйвер ККТ. Одна и та же функция вызывается при проверке чека до оплаты
/// (с заглушкой записи терминала) и после одобрения (с фактической записью), поэтому
/// проверка до оплаты видит ровно тот состав, что будет передан.
///
/// * `terminal` — запись об оплате через платёжный терминал (тег 1236 = 1 или 2). Она
///   добавляется, если среди переданных клиентом записей нет записи того же способа
///   оплаты (пустота списка не важна: клиент мог передать только запись цифрового рубля);
/// * запись цифрового рубля из `DigitalRubleId` (см. [`detail`]) добавляется в конец;
/// * `non_cash_total` — тег 1081 в копейках.
///
/// Тег 1234 необязателен, поэтому неполный или некорректный состав (см.
/// [`composition_problem`]) не передаётся вовсе — суммы остаются в теге 1081, а
/// `NonCashPayments` становится `None`. Исключение — `strict` (проверка до оплаты) для
/// чека, в котором есть запись цифрового рубля: такой чек отклоняется до списания денег,
/// чтобы идентификатор оплаты цифровыми рублями не пропал молча.
pub fn finalize_details(
    req: &mut CommandRequest,
    terminal: Option<NonCashPaymentDetail>,
    non_cash_total: i64,
    strict: bool,
) -> Result<()> {
    let mut list = req.non_cash_payments.take().unwrap_or_default();
    if let Some(t) = terminal.filter(|t| t.sum > 0.0) {
        if !list.iter().any(|d| d.method == t.method && d.sum > 0.0) {
            list.push(t);
        }
    }
    if let Some(d) = detail(req) {
        list.push(d);
    }
    match composition_problem(&list, non_cash_total) {
        None => {
            list.retain(|d| d.sum > 0.0);
            req.non_cash_payments = (!list.is_empty()).then_some(list);
            Ok(())
        }
        Some(problem) => {
            let has_digital = list
                .iter()
                .any(|d| d.method == NON_CASH_METHOD_DIGITAL_RUBLE && d.sum > 0.0);
            if strict && has_digital {
                return Err(invalid(format!(
                    "Сведения об оплатах безналичными (тег 1234) с оплатой цифровыми рублями \
                     сформировать нельзя: {problem}"
                )));
            }
            tracing::warn!(
                problem = %problem,
                "Сведения об оплатах безналичными (тег 1234) не передаются: сумма — только в теге 1081"
            );
            Ok(())
        }
    }
}

/// Сведения обо всех оплатах безналичными (тег 1234) для передачи в ККТ: записи с
/// ненулевой суммой, только если у каждой есть идентификатор (тег 1237) и их сумма равна
/// тегу 1081 (`ElectronicPayment` + `CashLessType1..3`). Иначе `None` — драйвер не
/// передаёт тег 1234 (запись 1235 без 1237 не отправляется никогда).
pub fn device_details(req: &CommandRequest) -> Option<Vec<&NonCashPaymentDetail>> {
    let list = req.non_cash_payments.as_deref()?;
    let total = [
        req.electronic_payment,
        req.cash_less_type1,
        req.cash_less_type2,
        req.cash_less_type3,
    ]
    .iter()
    .flatten()
    .try_fold(0i64, |acc, v| acc.checked_add(money::to_kopecks(*v)?))?;
    if let Some(problem) = composition_problem(list, total) {
        tracing::warn!(
            problem = %problem,
            "Сведения об оплатах безналичными (тег 1234) не переданы в ККТ"
        );
        return None;
    }
    let out: Vec<_> = list.iter().filter(|d| d.sum > 0.0).collect();
    (!out.is_empty()).then_some(out)
}

/// Чек с оплатой цифровыми рублями (`DigitalRuble` > 0), в сведениях о безналичных оплатах
/// которого есть запись со способом оплаты 3 — драйвер должен передать тег 1234 (если
/// состав полон, см. [`device_details`]).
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
        // Запись по карте без RRN проходит проверку полей, но тег 1234 с ней не формируется:
        // чек с цифровым рублём отклоняется до оплаты (см. finalize_details).
        r.non_cash_payments = Some(vec![nc(10.0, 1, None), nc(10.0, 3, Some("DR-1"))]);
        assert!(validate(&mut r, 2000).is_ok());
        assert!(finalize_details(&mut r, None, 2000, true).is_err());
    }

    fn card(sum: f64, rrn: Option<&str>) -> NonCashPaymentDetail {
        nc(sum, NON_CASH_METHOD_CARD, rrn)
    }

    fn composition(r: &CommandRequest) -> Vec<(u8, f64)> {
        r.non_cash_payments
            .iter()
            .flatten()
            .map(|d| (d.method, d.sum))
            .collect()
    }

    // Ревью п.4: карта через терминал 100 + цифровой рубль 200, клиент передал только
    // запись цифрового рубля — запись терминала всё равно добавляется, тег 1234 = 1081 = 300.
    #[test]
    fn terminal_record_is_added_when_client_passed_only_digital_ruble() -> Result<()> {
        let mut r = req(Some(200.0), None);
        r.non_cash_payments = Some(vec![nc(200.0, 3, Some("DR-1"))]);
        validate(&mut r, 30000)?;
        finalize_details(&mut r, Some(card(100.0, Some("RRN-1"))), 30000, true)?;
        assert_eq!(composition(&r), vec![(3, 200.0), (1, 100.0)]);
        // Запись того же способа оплаты от клиента не дублируется.
        let mut r = req(Some(200.0), None);
        r.non_cash_payments = Some(vec![card(100.0, Some("RRN-K")), nc(200.0, 3, Some("DR"))]);
        finalize_details(&mut r, Some(card(100.0, Some("RRN-T"))), 30000, true)?;
        assert_eq!(composition(&r), vec![(1, 100.0), (3, 200.0)]);
        assert_eq!(
            r.non_cash_payments
                .as_ref()
                .and_then(|l| l[0].id.as_deref()),
            Some("RRN-K")
        );
        // DigitalRubleId: запись терминала, затем цифровой рубль.
        let mut r = req(Some(200.0), Some("DR-2"));
        validate(&mut r, 30000)?;
        finalize_details(&mut r, Some(card(100.0, Some("RRN-1"))), 30000, true)?;
        assert_eq!(composition(&r), vec![(1, 100.0), (3, 200.0)]);
        Ok(())
    }

    // Ревью п.4: неполный тег 1234 с цифровым рублём отклоняется до оплаты (строгий режим),
    // после оплаты — не передаётся (сумма остаётся в теге 1081).
    #[test]
    fn incomplete_composition_is_rejected_before_payment_and_omitted_after() {
        let mk = || {
            let mut r = req(Some(200.0), Some("DR-1"));
            r.cash_less_type1 = Some(50.0);
            r
        };
        // 1081 = 100 (карта) + 50 (CashLessType1) + 200 = 350, сведений — на 300.
        let err = finalize_details(&mut mk(), Some(card(100.0, Some("R"))), 35000, true)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("тег 1081") && err.contains("1234"), "{err}");
        let mut r = mk();
        assert!(finalize_details(&mut r, Some(card(100.0, Some("R"))), 35000, false).is_ok());
        assert!(r.non_cash_payments.is_none());
        // Без цифрового рубля (прежние запросы) — тег 1234 не передаётся, ошибки нет.
        let mut r = req(None, None);
        r.non_cash_payments = Some(vec![card(10.0, None)]);
        assert!(finalize_details(&mut r, None, 1000, true).is_ok());
        assert!(r.non_cash_payments.is_none());
    }

    // Ревью п.5: терминал одобрил оплату без RRN — запись 1235 без 1237 не формируется,
    // весь тег 1234 не передаётся (он необязателен), в том числе запись цифрового рубля.
    #[test]
    fn terminal_without_rrn_omits_whole_tag_1234() -> Result<()> {
        let mut r = req(Some(200.0), Some("DR-1"));
        validate(&mut r, 30000)?;
        finalize_details(&mut r, Some(card(100.0, None)), 30000, false)?;
        assert!(r.non_cash_payments.is_none());
        assert!(device_details(&r).is_none());
        Ok(())
    }

    #[test]
    fn composition_problem_covers_ids_and_totals() {
        assert!(composition_problem(&[], 100).is_none());
        assert!(composition_problem(&[card(1.0, Some("R"))], 100).is_none());
        assert!(composition_problem(&[card(0.0, None), card(1.0, Some("R"))], 100).is_none());
        let p = composition_problem(&[card(1.0, Some(" "))], 100).unwrap_or_default();
        assert!(p.contains("1237"), "{p}");
        assert!(composition_problem(&[card(1.0, Some("R"))], 101).is_some());
        assert!(composition_problem(&[card(-1.0, Some("R"))], 0).is_some());
    }

    // Драйверы передают тег 1234, только если он полон и у каждой записи есть 1237.
    #[test]
    fn device_details_require_complete_list_with_ids() {
        let mut r = req(Some(200.0), None);
        r.electronic_payment = Some(300.0);
        r.non_cash_payments = Some(vec![nc(200.0, 3, Some("DR")), card(100.0, Some("R"))]);
        assert_eq!(device_details(&r).map(|l| l.len()), Some(2));
        r.non_cash_payments = Some(vec![nc(200.0, 3, Some("DR"))]);
        assert!(device_details(&r).is_none(), "неполный состав");
        r.non_cash_payments = Some(vec![nc(200.0, 3, Some("DR")), card(100.0, None)]);
        assert!(device_details(&r).is_none(), "1235 без 1237");
        r.electronic_payment = Some(250.0);
        r.cash_less_type1 = Some(50.0);
        r.non_cash_payments = Some(vec![nc(200.0, 3, Some("DR")), card(100.0, Some("R"))]);
        assert!(
            device_details(&r).is_some(),
            "1081 включает CashLessType1..3"
        );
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
