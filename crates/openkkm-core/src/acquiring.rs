//! Классификация исхода финансовой операции банковского терминала по кодам ответа.
//!
//! Единые правила для драйвера INPAS (SA-протокол, DualConnector HTTP, DualConnector.dll)
//! и для восстановления записей журнала команд прежних версий по тексту ошибки.

/// Исход финансовой операции по ответу терминала.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinancialOutcome {
    /// Статус (39) = 1/17, код хоста (15) отсутствует или «одобрено», результат команды (67)
    /// отсутствует или 0 — все признаки согласованно говорят «одобрено».
    Approved,
    /// Статус (39) = 16/34/53 (отказ, нет связи с хостом, прервано), код хоста отсутствует
    /// или является кодом отказа — согласованный отказ, деньги не списаны.
    /// Также сюда относится явная отмена пользователем при статусе 0 и коде ER3.
    Declined,
    /// Нет статуса, неизвестный статус или противоречие статуса и кода хоста
    /// (например, 39 = 1 и 15 = 51, или 39 = 16 и 15 = 00): исход неизвестен.
    Ambiguous,
}

/// Код ответа хоста банка «одобрено».
pub fn host_code_is_ok(h: &str) -> bool {
    matches!(h, "00" | "000" | "R00" | "r00")
}

/// Код ответа хоста банка «отказ»: 2–3 буквы/цифры, не код одобрения.
pub fn host_code_is_decline(h: &str) -> bool {
    matches!(h.len(), 2 | 3) && h.bytes().all(|b| b.is_ascii_alphanumeric()) && !host_code_is_ok(h)
}

/// Исход по статусу (тег 39), коду хоста (тег 15) и результату команды (тег 67). Пустые
/// значения считаются отсутствующими.
pub fn classify_financial_codes(
    status: Option<&str>,
    host: Option<&str>,
    cmd_res: Option<&str>,
) -> FinancialOutcome {
    fn norm(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|v| !v.is_empty())
    }
    let (status, host, cmd_res) = (norm(status), norm(host), norm(cmd_res));
    match status {
        Some("1" | "17")
            if host.is_none_or(host_code_is_ok) && cmd_res.is_none_or(|c| c == "0") =>
        {
            FinancialOutcome::Approved
        }
        Some("16" | "34" | "53") if host.is_none_or(host_code_is_decline) => {
            FinancialOutcome::Declined
        }
        _ => FinancialOutcome::Ambiguous,
    }
}

/// Уточняет неоднозначный ответ PAX по тексту терминала (тег 19) при отмене оплаты СБП.
pub fn classify_financial_codes_with_text(
    status: Option<&str>,
    host: Option<&str>,
    cmd_res: Option<&str>,
    text_response: Option<&str>,
) -> FinancialOutcome {
    let outcome = classify_financial_codes(status, host, cmd_res);
    if outcome != FinancialOutcome::Ambiguous
        || status.map(str::trim) != Some("0")
        || !host.is_some_and(|h| h.trim().eq_ignore_ascii_case("ER3"))
    {
        return outcome;
    }
    let text = text_response.unwrap_or_default().trim().to_lowercase();
    if ["одобр", "успеш", "approved"]
        .iter()
        .any(|s| text.contains(s))
    {
        return outcome;
    }
    if [
        "прервана пользователем",
        "операция прервана",
        "отменена пользователем",
        "cancelled by user",
        "canceled by user",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        return FinancialOutcome::Declined;
    }
    outcome
}

/// Исход сверки итогов (Settlement) по статусу (тег 39), коду хоста (тег 15) и результату
/// команды (тег 67). Ответ на сверку может не содержать статуса (только итоги или результат
/// команды), поэтому каждое присутствующее поле — отдельный признак «успешно»/«ошибка»:
/// - одни признаки говорят «успешно», другие — «ошибка» (39 = 16, 15 = 51, но 67 = 0;
///   39 = 1, 15 = 00, но 67 = 16) — `Ambiguous`: сверка могла пройти, а могла и нет;
/// - есть хотя бы один признак ошибки и нет признаков успеха — `Declined`;
/// - признаков ошибки нет и есть подтверждение успеха статусом (39 = 1/17) или кодом хоста
///   (15 = 00) — `Approved`;
/// - признаков ошибки нет, но нет и статуса/кода хоста (только 67 = 0, только итоги или
///   пустой ответ) — `Ambiguous`: спецификация не определяет результат команды (67) как
///   признак успешной сверки, поэтому такой ответ успех не подтверждает.
///
/// При пустой смене или офлайн-сверке код хоста `ER3` (без учёта регистра) допустим
/// только при статусе 1 или 17. Ненулевой результат команды при таком статусе означает
/// противоречие. Пустые значения считаются отсутствующими.
pub fn classify_settlement_codes(
    status: Option<&str>,
    host: Option<&str>,
    cmd_res: Option<&str>,
) -> FinancialOutcome {
    fn norm(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|v| !v.is_empty())
    }
    let status = norm(status).map(|s| matches!(s, "1" | "17"));
    let host = norm(host)
        .map(|h| host_code_is_ok(h) || (status == Some(true) && h.eq_ignore_ascii_case("ER3")));
    let signals = [status, host, norm(cmd_res).map(|c| c == "0")];
    let confirmed = status == Some(true) || host == Some(true);
    match (
        signals.contains(&Some(true)),
        signals.contains(&Some(false)),
    ) {
        (true, true) => FinancialOutcome::Ambiguous,
        (_, true) => FinancialOutcome::Declined,
        _ if confirmed => FinancialOutcome::Approved,
        _ => FinancialOutcome::Ambiguous,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consistent_codes_give_definite_outcome_and_conflicts_are_ambiguous() {
        use FinancialOutcome::*;
        for (st, host, cr, expected) in [
            (Some("1"), Some("00"), None, Approved),
            (Some("17"), None, Some("0"), Approved),
            (Some("16"), Some("51"), None, Declined),
            (Some("53"), Some(""), None, Declined),
            (Some("34"), None, None, Declined),
            (Some("1"), Some("ER3"), None, Ambiguous),
            (Some("1"), Some("51"), None, Ambiguous),
            (Some("16"), Some("00"), None, Ambiguous),
            (Some("1"), Some("00"), Some("16"), Ambiguous),
            (Some("0"), Some("51"), None, Ambiguous),
            (None, Some("51"), None, Ambiguous),
            (Some(" "), None, None, Ambiguous),
        ] {
            assert_eq!(
                classify_financial_codes(st, host, cr),
                expected,
                "{st:?}/{host:?}/{cr:?}"
            );
        }
    }

    #[test]
    fn pax_sbp_cancellation_requires_consistent_evidence() {
        use FinancialOutcome::*;
        let cancel = Some("ПРЕРВАНА ПОЛЬЗОВАТЕЛЕМ");
        for (host, text, expected) in [
            (Some("ER3"), cancel, Declined),
            (Some("er3"), Some("ОПЕРАЦИЯ ПРЕРВАНА"), Declined),
            (Some(" ER3 "), Some("Отменена пользователем"), Declined),
            (Some("ER3"), Some("Cancelled by user"), Declined),
            (Some("ER3"), Some("Canceled by user"), Declined),
            (Some("ER3"), None, Ambiguous),
            (Some("ER3"), Some(" "), Ambiguous),
            (Some("ER3"), Some("ОШИБКА СВЯЗИ"), Ambiguous),
            (Some("ER3"), Some("ТАЙМАУТ"), Ambiguous),
            (None, cancel, Ambiguous),
            (Some("00"), cancel, Ambiguous),
            (Some("51"), cancel, Ambiguous),
            (
                Some("ER3"),
                Some("ОДОБРЕНО / ПРЕРВАНА ПОЛЬЗОВАТЕЛЕМ"),
                Ambiguous,
            ),
            (Some("ER3"), Some("Успешно / операция прервана"), Ambiguous),
            (Some("ER3"), Some("Approved / canceled by user"), Ambiguous),
        ] {
            assert_eq!(
                classify_financial_codes_with_text(Some("0"), host, None, text),
                expected,
                "{host:?}/{text:?}"
            );
        }
        assert_eq!(
            classify_financial_codes(Some("0"), Some("ER3"), None),
            Ambiguous
        );
        assert_eq!(
            classify_financial_codes_with_text(Some("1"), Some("ER3"), None, cancel),
            Ambiguous
        );
    }

    #[test]
    fn settlement_codes_contradiction_decline_and_success() {
        use FinancialOutcome::*;
        for (st, host, cr, expected) in [
            (Some("1"), Some("ER3"), None, Approved),
            (Some("1"), Some("er3"), Some("0"), Approved),
            (Some("17"), Some("ER3"), None, Approved),
            (Some("1"), Some("ER3"), Some("16"), Ambiguous),
            (Some("16"), Some("ER3"), None, Declined),
            (None, Some("ER3"), None, Declined),
            (Some("16"), Some("51"), Some("0"), Ambiguous),
            (Some("1"), Some("00"), Some("16"), Ambiguous),
            (Some("1"), Some("51"), None, Ambiguous),
            (None, Some("00"), Some("3"), Ambiguous),
            (Some("16"), Some("51"), Some("16"), Declined),
            (Some("16"), None, None, Declined),
            (Some("1"), Some("00"), Some("0"), Approved),
            (Some("17"), None, None, Approved),
            (None, Some("00"), Some("0"), Approved),
            (None, None, Some("16"), Declined),
            // Нет статуса и кода хоста — успех сверки не подтверждён.
            (None, None, Some("0"), Ambiguous),
            (None, Some(" "), None, Ambiguous),
            (None, None, None, Ambiguous),
        ] {
            assert_eq!(
                classify_settlement_codes(st, host, cr),
                expected,
                "{st:?}/{host:?}/{cr:?}"
            );
        }
    }
}
