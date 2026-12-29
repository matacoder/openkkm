//! Расшифровка реквизита «результат проверки сведений о товаре» (тег 2106).
//!
//! Источник — приказ ФНС России от 14.09.2020 № ЕД-7-20/662@ (ред. от 08.12.2025), раздел IV
//! «Форматы фискальных документов версии 1.2»:
//! - таблица 110 «Состояния битов в значении реквизита "результат проверки сведений о товаре"
//!   (тег 2106)»: бит 0 — код маркировки проверен; бит 1 — результат проверки КП КМ
//!   положительный; бит 2 — проверка статуса ОИСМ выполнена; бит 3 — от ОИСМ получены сведения,
//!   что планируемый статус товара корректен; бит 4 — результат сформирован ККТ в автономном
//!   режиме; биты 5–7 заполняются нулями;
//! - таблица 111 «Значения реквизита "результат проверки сведений о товаре" (тег 2106)
//!   в печатной форме» — полный перечень допустимых значений и их формат в печатной форме.
//!
//! Итог берётся только из таблицы 111, а не вычисляется по битам: например, положительная
//! проверка КП КМ в ФН без ответа ОИСМ (значения 3 и 19) печатается как «[М]», а не «[М+]».
//! Значение вне таблицы 111 никакого вывода о результате проверки не даёт.

/// Итог проверки кода маркировки по таблице 111.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    /// «[М+]» — КП КМ проверен с положительным результатом и статус товара у ОИСМ корректен.
    Positive,
    /// «[М-]» — проверка КП КМ в ФН отрицательна или статус товара у ОИСМ некорректен.
    Negative,
    /// «[М]» — проверка не выполнена или не завершена (нет сведений ОИСМ).
    NotChecked,
    /// Значение не предусмотрено таблицей 111.
    Unknown,
}

impl CheckOutcome {
    /// Формат в печатной форме по таблице 111; для значения вне таблицы — `None`.
    pub fn print_form(self) -> Option<&'static str> {
        match self {
            Self::Positive => Some("[М+]"),
            Self::Negative => Some("[М-]"),
            Self::NotChecked => Some("[М]"),
            Self::Unknown => None,
        }
    }
}

/// Строка таблицы 111: значение тега 2106, итог, «Результат проверки КМ».
const TABLE_111: [(u8, CheckOutcome, &str); 9] = [
    (
        0b0000_0000,
        CheckOutcome::NotChecked,
        "Проверка КП КМ не выполнена, статус товара ОИСМ не проверен",
    ),
    (
        0b0000_0001,
        CheckOutcome::Negative,
        "Проверка КП КМ выполнена в ФН с отрицательным результатом, статус товара ОИСМ не проверен",
    ),
    (
        0b0000_0011,
        CheckOutcome::NotChecked,
        "Проверка КП КМ выполнена с положительным результатом, статус товара ОИСМ не проверен",
    ),
    (
        0b0001_0000,
        CheckOutcome::NotChecked,
        "Проверка КП КМ не выполнена, статус товара ОИСМ не проверен \
         (ККТ функционирует в автономном режиме)",
    ),
    (
        0b0001_0001,
        CheckOutcome::Negative,
        "Проверка КП КМ выполнена в ФН с отрицательным результатом, статус товара ОИСМ \
         не проверен (ККТ функционирует в автономном режиме)",
    ),
    (
        0b0001_0011,
        CheckOutcome::NotChecked,
        "Проверка КП КМ выполнена в ФН с положительным результатом, статус товара ОИСМ \
         не проверен (ККТ функционирует в автономном режиме)",
    ),
    (
        0b0000_0101,
        CheckOutcome::Negative,
        "Проверка КП КМ выполнена с отрицательным результатом, статус товара у ОИСМ некорректен",
    ),
    (
        0b0000_0111,
        CheckOutcome::Negative,
        "Проверка КП КМ выполнена с положительным результатом, статус товара у ОИСМ некорректен",
    ),
    (
        0b0000_1111,
        CheckOutcome::Positive,
        "Проверка КП КМ выполнена с положительным результатом, статус товара у ОИСМ корректен",
    ),
];

fn row(raw: u8) -> Option<(CheckOutcome, &'static str)> {
    TABLE_111
        .iter()
        .find(|(value, _, _)| *value == raw)
        .map(|(_, outcome, text)| (*outcome, *text))
}

/// Итог по значению тега 2106 (таблица 111).
pub fn check_outcome(raw: u8) -> CheckOutcome {
    row(raw).map_or(CheckOutcome::Unknown, |(outcome, _)| outcome)
}

/// Расшифровка тега 2106 на русском: формат в печатной форме и текст таблицы 111.
/// Для значения вне таблицы — только сообщение, что результат не определён.
pub fn describe_2106(raw: u8) -> String {
    match row(raw) {
        Some((outcome, text)) => {
            let form = outcome.print_form().unwrap_or_default();
            format!("{form} {text} (тег 2106 = {raw})")
        }
        None => format!(
            "Результат проверки КМ не определён: значение тега 2106 = {raw} (0b{raw:08b}) \
             не предусмотрено таблицей 111 приказа ФНС России № ЕД-7-20/662@"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_111_values_have_expected_print_form() {
        let expected = [
            (0u8, "[М]"),
            (1, "[М-]"),
            (3, "[М]"),
            (16, "[М]"),
            (17, "[М-]"),
            (19, "[М]"),
            (5, "[М-]"),
            (7, "[М-]"),
            (15, "[М+]"),
        ];
        assert_eq!(expected.len(), TABLE_111.len());
        for (raw, form) in expected {
            assert_eq!(
                check_outcome(raw).print_form(),
                Some(form),
                "тег 2106 = {raw}"
            );
            let text = describe_2106(raw);
            assert!(text.starts_with(&format!("{form} ")), "{text}");
            assert!(text.ends_with(&format!("(тег 2106 = {raw})")), "{text}");
        }
    }

    /// Положительная проверка в ФН без ответа ОИСМ — «[М]», а не «[М+]».
    #[test]
    fn fn_positive_without_oism_is_not_positive() {
        assert_eq!(check_outcome(0x03), CheckOutcome::NotChecked);
        assert_eq!(check_outcome(0x13), CheckOutcome::NotChecked);
        assert!(describe_2106(0x13).contains("автономном режиме"));
        assert_eq!(check_outcome(0x0F), CheckOutcome::Positive);
    }

    #[test]
    fn values_outside_table_give_no_conclusion() {
        let listed: Vec<u8> = TABLE_111.iter().map(|(v, _, _)| *v).collect();
        for raw in 0..=u8::MAX {
            if listed.contains(&raw) {
                continue;
            }
            assert_eq!(
                check_outcome(raw),
                CheckOutcome::Unknown,
                "тег 2106 = {raw}"
            );
            assert_eq!(check_outcome(raw).print_form(), None);
            let text = describe_2106(raw);
            assert!(
                text.starts_with("Результат проверки КМ не определён"),
                "{text}"
            );
            assert!(!text.contains("[М"), "{text}");
        }
    }
}
