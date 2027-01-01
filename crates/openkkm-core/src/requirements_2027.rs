//! Реквизиты чека, заявленные на 2027 год (`STD-06`): АУСН, признак дистанционной продажи
//! маркированного товара и предмет расчёта «цифровая валюта».
//!
//! Номера тегов и коды значений по приказу ФНС № ЕД-1-20/658@ с текстом приказа ещё не
//! сверены, поэтому здесь их нет: в API реквизиты заданы смысловыми значениями. Эмулятор
//! принимает и сохраняет их, драйверы реальных касс отклоняют чек до оплаты
//! ([`reject_unsupported`]) — ни один реквизит не подменяется и не пропадает молча.

use crate::acquiring_actions::append_actions;
use crate::api::{CommandRequest, GoodCodeData, RegisterItem};
use crate::{OpenKkmError, Result};

/// `TaxVariant`: АУСН «доходы».
pub const AUSN_INCOME: &str = "ausn_income";
/// `TaxVariant`: АУСН «доходы минус расходы».
pub const AUSN_INCOME_OUTCOME: &str = "ausn_income_outcome";

/// Значение АУСН из `TaxVariant` в каноническом виде; `None` — другая система.
pub fn ausn(tax_variant: Option<&str>) -> Option<&'static str> {
    let value = tax_variant?.trim();
    [AUSN_INCOME, AUSN_INCOME_OUTCOME]
        .into_iter()
        .find(|known| value.eq_ignore_ascii_case(known))
}

fn items(req: &CommandRequest) -> impl Iterator<Item = &RegisterItem> {
    req.check_strings
        .iter()
        .flatten()
        .filter_map(|line| line.register.as_ref())
}

fn has_marking_code(gc: &GoodCodeData) -> bool {
    [
        &gc.bar_code,
        &gc.try_bar_code,
        &gc.marking_code_base64,
        &gc.cis,
    ]
    .into_iter()
    .any(|v| v.as_deref().is_some_and(|s| !s.trim().is_empty()))
}

/// Проверка согласованности новых реквизитов. Запросы без них не затрагиваются.
pub fn validate(req: &CommandRequest) -> Result<()> {
    for item in items(req) {
        let name = item.name.trim();
        if item.distance_sale == Some(true)
            && !item.good_code_data.as_ref().is_some_and(has_marking_code)
        {
            return Err(OpenKkmError::InvalidRequest(format!(
                "Позиция «{name}»: DistanceSale — признак дистанционной продажи маркированного \
                 товара. Передайте код маркировки в GoodCodeData или уберите DistanceSale"
            )));
        }
        if item.digital_currency == Some(true) && item.sign_calculation_object.is_some() {
            return Err(OpenKkmError::InvalidRequest(format!(
                "Позиция «{name}»: предмет расчёта указан дважды — DigitalCurrency и \
                 SignCalculationObject. Оставьте что-то одно. Оплату цифровыми рублями \
                 передают в поле DigitalRuble"
            )));
        }
    }
    Ok(())
}

/// Отклоняет чек с реквизитами 2027 года, которые касса пока не поддерживает. Драйвер
/// вызывает функцию при сборке документа, то есть до оплаты на терминале и до обмена с ККТ.
/// `kkt` — название кассы для сообщения, например «Касса АТОЛ».
pub fn reject_unsupported(req: &CommandRequest, kkt: &str) -> Result<()> {
    let (what, fix) = if ausn(req.tax_variant.as_deref()).is_some() {
        (
            "систему налогообложения АУСН",
            "если магазин не на АУСН, исправьте систему налогообложения в учётной системе и \
             повторите чек",
        )
    } else if items(req).any(|i| i.distance_sale == Some(true)) {
        (
            "признак дистанционной продажи маркированного товара",
            "если товар продан в магазине, уберите этот признак в учётной системе и повторите чек",
        )
    } else if items(req).any(|i| i.digital_currency == Some(true)) {
        (
            "предмет расчёта «цифровая валюта»",
            "если это оплата цифровыми рублями, выберите в учётной системе оплату цифровыми \
             рублями, а не продажу цифровой валюты",
        )
    } else {
        return Ok(());
    };
    // О деньгах — только когда оплату проводит сам OpenKKM: об оплате, проведённой учётной
    // системой отдельно, он не знает.
    let head = if req.pay_by_processing == Some(true) {
        "Чек не пробит, деньги с карты не списаны"
    } else {
        "Чек не пробит"
    };
    Err(OpenKkmError::InvalidRequest(append_actions(
        &format!("{head}. {kkt} пока не поддерживает {what}"),
        &format!("1) пробейте чек на кассе, которая поддерживает {what}; 2) {fix}"),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{CheckString, CommandResponse, ERROR_KIND_INVALID};

    fn req(item: RegisterItem) -> CommandRequest {
        CommandRequest {
            command: "RegisterCheck".into(),
            check_strings: Some(vec![CheckString {
                register: Some(item),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    fn error_text(result: Result<()>) -> String {
        result.err().map(|e| e.to_string()).unwrap_or_default()
    }

    #[test]
    fn ausn_is_recognized_only_by_name() {
        assert_eq!(ausn(Some(" AUSN_Income ")), Some(AUSN_INCOME));
        assert_eq!(ausn(Some("ausn_income_outcome")), Some(AUSN_INCOME_OUTCOME));
        for other in [None, Some(""), Some("0"), Some("5"), Some("6")] {
            assert_eq!(ausn(other), None, "{other:?}");
        }
    }

    #[test]
    fn requests_without_new_fields_are_not_affected() {
        for tax in [None, Some("0"), Some("5"), Some("9")] {
            let mut r = req(RegisterItem {
                sign_calculation_object: Some(33),
                distance_sale: Some(false),
                digital_currency: Some(false),
                ..Default::default()
            });
            r.tax_variant = tax.map(str::to_string);
            r.digital_ruble = Some(10.0);
            assert!(validate(&r).is_ok());
            assert!(reject_unsupported(&r, "Касса").is_ok());
        }
    }

    /// Запрос без новых полей сериализуется как раньше: от этого зависит отпечаток, по
    /// которому повтор чека после обновления сервера узнаётся, а не считается конфликтом.
    #[test]
    fn absent_fields_do_not_change_serialized_request() {
        let body = serde_json::to_string(&req(RegisterItem::default())).unwrap_or_default();
        assert!(body.contains("SignCalculationObject"), "{body}");
        assert!(!body.contains("DistanceSale"), "{body}");
        assert!(!body.contains("DigitalCurrency"), "{body}");
    }

    #[test]
    fn distance_sale_requires_marking_code() {
        let mut item = RegisterItem {
            distance_sale: Some(true),
            ..Default::default()
        };
        assert!(error_text(validate(&req(item.clone()))).contains("DistanceSale"));
        item.good_code_data = Some(GoodCodeData {
            bar_code: Some("0104630106789996".into()),
            ..Default::default()
        });
        assert!(validate(&req(item)).is_ok());
    }

    #[test]
    fn digital_currency_conflicts_with_explicit_object() {
        let mut item = RegisterItem {
            digital_currency: Some(true),
            sign_calculation_object: Some(1),
            ..Default::default()
        };
        assert!(error_text(validate(&req(item.clone()))).contains("DigitalRuble"));
        item.sign_calculation_object = None;
        assert!(validate(&req(item)).is_ok());
    }

    #[test]
    fn refusal_names_reason_and_steps_and_mentions_money_only_for_own_acquiring() {
        let mut r = req(RegisterItem::default());
        r.tax_variant = Some(AUSN_INCOME.into());
        let text = error_text(reject_unsupported(&r, "Касса АТОЛ"));
        assert!(text.contains("Чек не пробит. Касса АТОЛ"), "{text}");
        assert!(!text.contains("деньги"), "{text}");

        r.pay_by_processing = Some(true);
        let Err(err) = reject_unsupported(&r, "Касса АТОЛ") else {
            unreachable!("АУСН принята");
        };
        let resp = CommandResponse::from_error("RegisterCheck", "id", 1, &err);
        assert!(resp.error.contains("деньги с карты не списаны"));
        assert!(resp.error.contains("АУСН"));
        assert!(resp.message.starts_with("Что сделать: 1) "), "{resp:?}");
        assert_eq!(resp.error_kind.as_deref(), Some(ERROR_KIND_INVALID));
    }

    #[test]
    fn each_new_item_field_is_refused() {
        let distance = req(RegisterItem {
            distance_sale: Some(true),
            ..Default::default()
        });
        assert!(error_text(reject_unsupported(&distance, "Касса")).contains("дистанционной"));
        let currency = req(RegisterItem {
            digital_currency: Some(true),
            ..Default::default()
        });
        assert!(error_text(reject_unsupported(&currency, "Касса")).contains("цифровая валюта"));
    }
}
