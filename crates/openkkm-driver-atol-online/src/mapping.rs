//! Преобразование чека `/Execute` (`RegisterCheck`) в запрос «Регистрация документа»
//! АТОЛ Онлайн v5 и результата обработки документа — в ответ `/Execute`.
//!
//! Источник: «АТОЛ Онлайн. Описание протокола. Версия сервиса v5 (ФФД 1.2)», версия
//! документа 3.17 от 27.11.2026, разделы 5.2–5.3 и схемы пакетов 6.2–6.3
//! (`docs/STANDARDS.md`, VND-ATOL-ONLINE).

use base64::Engine as _;
use openkkm_core::api::{
    AgentData, CommandRequest, CommandResponse, GoodCodeData, PurveyorData, RegisterItem,
};
use openkkm_core::config::AtolOnlineSettings;
use openkkm_core::marking::{extract_unified_marking_code, parse_marking_code};
use openkkm_core::{money, OpenKkmError, Result};
use serde_json::{json, Map, Value};

/// Предельная длина `external_id` по протоколу v5.
pub const EXTERNAL_ID_MAX: usize = 128;

/// Подготовленный запрос регистрации документа.
#[derive(Debug, Clone)]
pub struct Registration {
    /// Тип операции в адресе запроса (`sell`, `sell_refund`, …).
    pub operation: &'static str,
    /// Идентификатор документа внешней системы.
    pub external_id: String,
    /// Тело запроса (JSON по схеме 6.2).
    pub body: Value,
    /// Итог чека, копейки.
    pub total_kopecks: i64,
    /// Предупреждения о данных запроса, которые облачная касса не использует.
    pub warnings: Vec<String>,
}

fn invalid(msg: impl Into<String>) -> OpenKkmError {
    OpenKkmError::InvalidRequest(msg.into())
}

/// `external_id` документа: один и тот же для повтора той же команды, поэтому повтор
/// запроса не создаёт второй чек — сервис отвечает ошибкой 33 «чек с таким external_id
/// уже существует» и возвращает уже созданный документ.
///
/// В хеш входят:
/// * идентификатор установки OpenKKM ([`crate::installation`]) — две установки с одной
///   группой ККТ и одинаковыми `IdCommand` получают разные документы, а не чужой чек;
/// * код группы — один `IdCommand` в разных группах — разные документы;
/// * тип операции — приход и возврат с одним `IdCommand` не принимаются за один документ;
/// * `IdCommand`.
pub fn external_id(
    installation: &str,
    group_code: &str,
    operation: &str,
    id_command: &str,
) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"openkkm-atol-online-v2\0");
    for part in [installation, group_code, operation] {
        ctx.update(part.as_bytes());
        ctx.update(b"\0");
    }
    ctx.update(id_command.as_bytes());
    let digest = ctx.finish();
    let hex: String = digest
        .as_ref()
        .iter()
        .take(20)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("okkm-{hex}")
}

/// Тип операции по `TypeCheck`.
pub fn operation(type_check: i32) -> Result<&'static str> {
    Ok(match type_check {
        0 => "sell",
        1 => "sell_refund",
        2 => "sell_correction",
        3 => "sell_refund_correction",
        10 => "buy",
        11 => "buy_refund",
        12 => "buy_correction",
        13 => "buy_refund_correction",
        other => return Err(invalid(format!("Неизвестный TypeCheck: {other}"))),
    })
}

/// Чек коррекции (`TypeCheck` 2, 3, 12, 13).
pub fn is_correction(type_check: i32) -> bool {
    matches!(type_check, 2 | 3 | 12 | 13)
}

/// Признак расчёта для QR-кода чека (`n=`).
fn qr_operation(type_check: i32) -> u8 {
    match type_check {
        1 | 3 => 2,
        10 | 12 => 3,
        11 | 13 => 4,
        _ => 1,
    }
}

/// Ставка НДС (`vat.type`). Ставки 22% и 22/122 — приказ ФНС ЕД-7-20/1050@.
pub fn vat_type(tax: Option<i32>) -> Result<&'static str> {
    Ok(match tax.unwrap_or(-1) {
        -1 => "none",
        0 => "vat0",
        5 => "vat5",
        7 => "vat7",
        10 => "vat10",
        18 | 20 => "vat20",
        22 => "vat22",
        105 => "vat105",
        107 => "vat107",
        110 => "vat110",
        118 | 120 => "vat120",
        122 => "vat122",
        code => return Err(invalid(format!("Неизвестная ставка НДС: {code}"))),
    })
}

/// Процент ставки для расчёта суммы НДС (`None` — без НДС).
fn vat_percent(vat: &str) -> Option<i64> {
    match vat {
        "vat0" => Some(0),
        "vat5" | "vat105" => Some(5),
        "vat7" | "vat107" => Some(7),
        "vat10" | "vat110" => Some(10),
        "vat20" | "vat120" => Some(20),
        "vat22" | "vat122" => Some(22),
        _ => None,
    }
}

/// Сумма НДС в копейках, включённого в сумму `sum` (цены с НДС): `sum × r / (100 + r)`,
/// половина вверх. Для ставки 22% и расчётной 22/122 результат один и тот же.
pub fn vat_kopecks(sum: i64, vat: &str) -> Option<i64> {
    let rate = vat_percent(vat)?;
    let n = i128::from(sum) * i128::from(rate) * 2 + i128::from(100 + rate);
    let d = 2 * i128::from(100 + rate);
    i64::try_from(n / d).ok()
}

/// Система налогообложения (`company.sno`): `TaxVariant` запроса или настройка устройства.
pub fn sno(tax_variant: Option<&str>, default: &str) -> Result<&'static str> {
    let pick = |v: &str| -> Option<&'static str> {
        Some(match v.trim() {
            "0" | "osn" => "osn",
            "1" | "usn_income" => "usn_income",
            "2" | "usn_income_outcome" => "usn_income_outcome",
            "3" | "envd" => "envd",
            "4" | "esn" => "esn",
            "5" | "patent" => "patent",
            _ => return None,
        })
    };
    match tax_variant.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => pick(v).ok_or_else(|| invalid(format!("Неизвестный TaxVariant: {v}"))),
        None => match default.trim() {
            "" => Err(invalid(
                "Не указана система налогообложения: передайте TaxVariant или задайте sno \
                 в настройках облачной кассы",
            )),
            d => pick(d).ok_or_else(|| {
                invalid(format!(
                    "Неизвестная система налогообложения sno = «{d}» в настройках"
                ))
            }),
        },
    }
}

/// Признак способа расчёта (`payment_method`, тег 1214).
pub fn payment_method(code: Option<u8>) -> Result<&'static str> {
    Ok(match code.unwrap_or(4) {
        1 => "full_prepayment",
        2 => "prepayment",
        3 => "advance",
        4 => "full_payment",
        5 => "partial_payment",
        6 => "credit",
        7 => "credit_payment",
        other => {
            return Err(invalid(format!(
                "Неизвестный признак способа расчёта SignMethodCalculation: {other}"
            )))
        }
    })
}

/// Признак предмета расчёта (`payment_object`, тег 1212): число по протоколу v5.
pub fn payment_object(code: Option<u8>, marked: bool) -> Result<u8> {
    match code {
        None => Ok(if marked { 33 } else { 1 }),
        Some(c @ (1..=27 | 30..=33)) => Ok(c),
        Some(other) => Err(invalid(format!(
            "Признак предмета расчёта SignCalculationObject = {other} не поддерживается \
             АТОЛ Онлайн v5"
        ))),
    }
}

/// Мера количества (`measure`, тег 2108).
pub fn measure(code: Option<u8>, text: Option<&str>) -> Result<u8> {
    let code = match code {
        Some(c) => c,
        None => match text.unwrap_or_default().trim().to_lowercase().as_str() {
            "г" | "гр" => 10,
            "кг" => 11,
            "т" => 12,
            "см" => 20,
            "дм" => 21,
            "м" => 22,
            "мл" => 40,
            "л" => 41,
            "сут" | "дн" => 70,
            "ч" | "час" => 71,
            "мин" => 72,
            _ => 0,
        },
    };
    match code {
        0 | 10 | 11 | 12 | 20 | 21 | 22 | 30 | 31 | 32 | 40 | 41 | 42 | 50 | 51 | 70 | 71 | 72
        | 73 | 80 | 81 | 82 | 83 | 255 => Ok(code),
        other => Err(invalid(format!(
            "Неизвестная мера количества MeasureOfQuantity: {other}"
        ))),
    }
}

fn kopecks(value: f64, what: &str) -> Result<i64> {
    money::to_kopecks(value).ok_or_else(|| invalid(format!("Недопустимая сумма: {what}")))
}

fn rub(kopecks: i64) -> f64 {
    money::kopecks_to_rub(kopecks)
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

fn check_len(value: &str, max: usize, field: &str) -> Result<()> {
    if value.chars().count() > max {
        return Err(invalid(format!(
            "{field}: длиннее {max} символов (ограничение АТОЛ Онлайн v5)"
        )));
    }
    Ok(())
}

/// Телефон в формате протокола: `+` и цифры без пробелов.
fn normalize_phone(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty()
        || raw
            .chars()
            .any(|c| !(c.is_ascii_digit() || " +-()".contains(c)))
    {
        return None;
    }
    let phone = match (raw.trim_start().starts_with('+'), digits.len()) {
        (true, _) => format!("+{digits}"),
        (false, 11) if digits.starts_with('8') => format!("+7{}", &digits[1..]),
        (false, 11) if digits.starts_with('7') => format!("+{digits}"),
        (false, 10) => format!("+7{digits}"),
        _ => return None,
    };
    (phone.len() <= 19).then_some(phone)
}

fn phones(raw: Option<&str>) -> Result<Option<Value>> {
    let Some(raw) = non_empty(raw) else {
        return Ok(None);
    };
    let phone = normalize_phone(raw)
        .ok_or_else(|| invalid(format!("Некорректный номер телефона «{raw}»")))?;
    Ok(Some(json!([phone])))
}

/// Покупатель (`client`). Email или телефон обязателен для чека (сервис отправляет его
/// покупателю в электронном виде); для чека коррекции — если указан `InternetMode`.
fn build_client(req: &CommandRequest, required: bool) -> Result<Option<Value>> {
    let mut client = Map::new();
    if let Some(addr) = non_empty(req.client_address.as_deref()) {
        if addr.contains('@') {
            check_len(addr, 64, "ClientAddress")?;
            client.insert("email".into(), json!(addr));
        } else {
            let phone = normalize_phone(addr).ok_or_else(|| {
                invalid(format!(
                    "ClientAddress «{addr}» — не адрес электронной почты и не номер телефона"
                ))
            })?;
            client.insert("phone".into(), json!(phone));
        }
    } else if required {
        return Err(invalid(
            "Для облачной кассы укажите ClientAddress — email или телефон покупателя: \
             АТОЛ Онлайн отправляет чек покупателю в электронном виде",
        ));
    }
    if let Some(name) = non_empty(req.client_info.as_deref()) {
        check_len(name, 256, "ClientInfo")?;
        client.insert("name".into(), json!(name));
    }
    if let Some(inn) = non_empty(req.client_inn.as_deref()) {
        if !matches!(inn.len(), 10 | 12) || !inn.chars().all(|c| c.is_ascii_digit()) {
            return Err(invalid("ClientINN должен содержать 10 или 12 цифр"));
        }
        client.insert("inn".into(), json!(inn));
    }
    Ok((!client.is_empty()).then_some(Value::Object(client)))
}

/// Организация (`company`).
fn build_company(
    req: &CommandRequest,
    settings: &AtolOnlineSettings,
    sno_value: &str,
) -> Result<Value> {
    let email = non_empty(req.sender_email.as_deref())
        .or(non_empty(Some(&settings.company_email)))
        .ok_or_else(|| {
            invalid(
                "Не указана почта отправителя чека: задайте company_email в настройках облачной \
                 кассы или SenderEmail в запросе",
            )
        })?;
    check_len(email, 64, "Почта отправителя чека")?;
    let inn = non_empty(Some(&settings.inn))
        .ok_or_else(|| invalid("Не задан ИНН организации (inn) в настройках облачной кассы"))?;
    let payment_address = non_empty(req.place_market.as_deref())
        .or(non_empty(Some(&settings.payment_address)))
        .ok_or_else(|| {
            invalid(
                "Не задано место расчётов: payment_address в настройках облачной кассы \
                 или PlaceMarket в запросе",
            )
        })?;
    check_len(payment_address, 256, "Место расчётов")?;
    let mut company = json!({
        "email": email,
        "sno": sno_value,
        "inn": inn,
        "payment_address": payment_address,
    });
    if let Some(location) = non_empty(req.address_settle.as_deref()) {
        check_len(location, 256, "AddressSettle")?;
        company["location"] = json!(location);
    }
    Ok(company)
}

/// Признак агента (`agent_info.type`) по `AgentSign`.
fn agent_type(sign: i32) -> Result<&'static str> {
    Ok(match sign {
        0 => "bank_paying_agent",
        1 => "bank_paying_subagent",
        2 => "paying_agent",
        3 => "paying_subagent",
        4 => "attorney",
        5 => "commission_agent",
        6 => "another",
        other => {
            return Err(invalid(format!(
                "Неизвестный признак агента AgentSign: {other}"
            )))
        }
    })
}

fn build_agent(sign: Option<i32>, data: Option<&AgentData>) -> Result<Option<Value>> {
    let Some(sign) = sign else {
        if data.is_some() {
            return Err(invalid("AgentData передан без AgentSign"));
        }
        return Ok(None);
    };
    let mut agent = Map::new();
    agent.insert("type".into(), json!(agent_type(sign)?));
    if let Some(d) = data {
        let mut paying = Map::new();
        if let Some(op) = non_empty(d.paying_agent_operation.as_deref()) {
            check_len(op, 24, "PayingAgentOperation")?;
            paying.insert("operation".into(), json!(op));
        }
        if let Some(p) = phones(d.paying_agent_phone.as_deref())? {
            paying.insert("phones".into(), p);
        }
        if !paying.is_empty() {
            agent.insert("paying_agent".into(), Value::Object(paying));
        }
        if let Some(p) = phones(d.receive_payments_operator_phone.as_deref())? {
            agent.insert("receive_payments_operator".into(), json!({ "phones": p }));
        }
        let mut mto = Map::new();
        if let Some(p) = phones(d.money_transfer_operator_phone.as_deref())? {
            mto.insert("phones".into(), p);
        }
        if let Some(n) = non_empty(d.money_transfer_operator_name.as_deref()) {
            check_len(n, 64, "MoneyTransferOperatorName")?;
            mto.insert("name".into(), json!(n));
        }
        if let Some(a) = non_empty(d.money_transfer_operator_address.as_deref()) {
            check_len(a, 256, "MoneyTransferOperatorAddress")?;
            mto.insert("address".into(), json!(a));
        }
        if let Some(i) = non_empty(d.money_transfer_operator_vatin.as_deref()) {
            mto.insert("inn".into(), json!(i));
        }
        if !mto.is_empty() {
            agent.insert("money_transfer_operator".into(), Value::Object(mto));
        }
    }
    Ok(Some(Value::Object(agent)))
}

fn build_supplier(p: Option<&PurveyorData>) -> Result<Option<Value>> {
    let Some(p) = p else {
        return Ok(None);
    };
    let mut s = Map::new();
    if let Some(ph) = phones(p.purveyor_phone.as_deref())? {
        s.insert("phones".into(), ph);
    }
    if let Some(n) = non_empty(p.purveyor_name.as_deref()) {
        check_len(n, 256, "PurveyorName")?;
        s.insert("name".into(), json!(n));
    }
    if let Some(i) = non_empty(p.purveyor_vatin.as_deref()) {
        s.insert("inn".into(), json!(i));
    }
    Ok((!s.is_empty()).then_some(Value::Object(s)))
}

/// Дробное количество маркированного товара (`mark_quantity`, теги 1293/1294).
fn fraction(quantity: f64, package: u32) -> Result<(u64, u64)> {
    let bad = || invalid("Некорректное дробное количество маркированного товара");
    let micros = money::to_kopecks(quantity * 10_000.0).ok_or_else(bad)?; // 1e-6 штуки
    let mut num = u64::try_from(micros).map_err(|_| bad())?;
    let mut den = 1_000_000u64;
    let gcd = |mut a: u64, mut b: u64| {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    let g = gcd(num, den).max(1);
    num /= g;
    den /= g;
    if num == 0 {
        return Err(bad());
    }
    if den == 1 {
        // Целое число упаковок не бывает дробным количеством: доля упаковки — num/package.
        if num >= u64::from(package) {
            return Err(bad());
        }
        return Ok((num, u64::from(package)));
    }
    if num >= den {
        return Err(bad());
    }
    Ok((num, den))
}

/// Код товара (`mark_code`) по коду из `GoodCodeData`.
fn build_mark_code(good: &GoodCodeData) -> Result<Option<(Value, bool)>> {
    let code = extract_unified_marking_code(good)?;
    let Some(code) = code else {
        return Ok(None);
    };
    let parsed = parse_marking_code(&code);
    let (field, value, marked) = match parsed.product_code_type.as_str() {
        "GS1" => (
            "gs1m",
            base64::engine::general_purpose::STANDARD.encode(parsed.try_bar_code.as_bytes()),
            true,
        ),
        "EAN8" => ("ean8", parsed.try_bar_code.clone(), false),
        "EAN13" => ("ean13", parsed.try_bar_code.clone(), false),
        "ITF14" => ("itf14", parsed.try_bar_code.clone(), false),
        "Fur" => ("fur", parsed.try_bar_code.clone(), true),
        "EGAIS2" => ("egais20", parsed.try_bar_code.clone(), false),
        "EGAIS3" => ("egais30", parsed.try_bar_code.clone(), false),
        other => {
            return Err(invalid(format!(
                "Код товара типа {other} не поддерживается облачной кассой АТОЛ Онлайн"
            )))
        }
    };
    let mut obj = Map::new();
    obj.insert(field.into(), json!(value));
    Ok(Some((Value::Object(obj), marked && field == "gs1m")))
}

/// Позиция чека (`items[]`) и её сумма в копейках.
fn build_item(
    reg: &RegisterItem,
    type_check: i32,
    receipt_agent: (Option<i32>, Option<&AgentData>, Option<&PurveyorData>),
) -> Result<(Value, i64)> {
    let name = reg.name.trim();
    if name.is_empty() {
        return Err(invalid("Не указано наименование позиции"));
    }
    check_len(name, 128, "Наименование позиции")?;
    let quantity = reg.quantity;
    if !quantity.is_finite() || quantity <= 0.0 || quantity > 99_999_999.0 {
        return Err(invalid(format!(
            "Количество позиции «{name}» должно быть от 0.000001 до 99999999"
        )));
    }
    if !reg.price.is_finite() || reg.price < 0.0 {
        return Err(invalid(format!("Некорректная цена позиции «{name}»")));
    }
    let sum = if reg.amount != 0.0 {
        kopecks(reg.amount, "сумма позиции")?
    } else {
        money::line_kopecks(quantity, reg.price)
            .ok_or_else(|| invalid("Недопустимая цена или количество"))?
            .checked_sub(kopecks(reg.skidka.unwrap_or_default(), "скидка")?)
            .filter(|v| *v >= 0)
            .ok_or_else(|| invalid(format!("Отрицательная сумма позиции «{name}»")))?
    };
    // Цена позиции — с учётом скидок: сумма (тег 1043) равна цене × количество.
    let listed = money::line_kopecks(quantity, reg.price);
    let price = if listed == Some(sum) {
        kopecks(reg.price, "цена позиции")?
    } else {
        let p = (sum as f64 / 100.0) / quantity;
        kopecks(p, "цена позиции")?
    };
    let vat = vat_type(reg.tax)?;
    let mark = match reg.good_code_data.as_ref() {
        Some(g) => build_mark_code(g)?,
        None => None,
    };
    let marked = mark.as_ref().is_some_and(|(_, m)| *m);
    let measure_code = measure(reg.measure_of_quantity, reg.measurement_unit.as_deref())?;
    let mut item = json!({
        "name": name,
        "price": rub(price),
        "quantity": quantity,
        "measure": measure_code,
        "sum": rub(sum),
        "payment_method": payment_method(reg.sign_method_calculation)?,
        "payment_object": payment_object(reg.sign_calculation_object, marked)?,
        "vat": { "type": vat },
    });
    if let Some(v) = vat_kopecks(sum, vat) {
        item["vat"]["sum"] = json!(rub(v));
    }
    if let Some((code, is_marked)) = mark {
        item["mark_code"] = code;
        if is_marked {
            let is_return = matches!(type_check, 1 | 3 | 11 | 13);
            let package = reg.package_quantity.filter(|p| *p > 0);
            let measured = package.is_some() || measure_code != 0;
            item["mark_processing_mode"] = json!("0");
            item["planned_status"] = json!(match (is_return, measured) {
                (false, false) => 1,
                (false, true) => 2,
                (true, false) => 3,
                (true, true) => 4,
            });
            if let Some(pkg) = package {
                let (numerator, denominator) = fraction(quantity, pkg)?;
                item["mark_quantity"] = json!({
                    "numerator": numerator,
                    "denominator": denominator,
                });
            }
        }
    }
    if let Some(g) = reg.good_code_data.as_ref() {
        if let Some(value) = non_empty(g.industry_props.as_deref()) {
            check_len(value, 256, "IndustryProps")?;
            item["sectoral_item_props"] = json!([{
                "federal_id": non_empty(g.props1262.as_deref()).unwrap_or("030"),
                "date": non_empty(g.props1263.as_deref()).unwrap_or("21.11.2023"),
                "number": non_empty(g.props1264.as_deref()).unwrap_or("1944"),
                "value": value,
            }]);
        }
    }
    let (sign, data) = match reg.agent_sign {
        Some(s) => (Some(s), reg.agent_data.as_ref()),
        None => (receipt_agent.0, receipt_agent.1),
    };
    let supplier = reg.purveyor_data.as_ref().or(receipt_agent.2);
    if let Some(agent) = build_agent(sign, data)? {
        let supplier = build_supplier(supplier)?.ok_or_else(|| {
            invalid(format!(
                "Позиция «{name}» с признаком агента: укажите PurveyorData (поставщика)"
            ))
        })?;
        item["agent_info"] = agent;
        item["supplier_info"] = supplier;
    } else if let Some(supplier) = build_supplier(supplier)? {
        item["supplier_info"] = supplier;
    }
    if let Some(extra) = non_empty(reg.additional_attribute.as_deref()) {
        check_len(extra, 64, "AdditionalAttribute позиции")?;
        item["user_data"] = json!(extra);
    }
    if let Some(excise) = reg.excise_amount {
        item["excise"] = json!(rub(kopecks(excise, "акциз")?));
    }
    if let Some(country) = non_empty(reg.country_of_origin.as_deref()) {
        item["country_code"] = json!(country);
    }
    if let Some(decl) = non_empty(reg.customs_declaration.as_deref()) {
        check_len(decl, 32, "CustomsDeclaration")?;
        item["declaration_number"] = json!(decl);
    }
    Ok((item, sum))
}

/// Позиции чека коррекции по суммам `SumTax*`, если позиций в запросе нет.
fn correction_fallback_items(req: &CommandRequest) -> Result<Vec<(Value, i64)>> {
    let buckets: [(Option<f64>, &str, &str); 14] = [
        (req.sum_tax22, "vat22", "Коррекция (НДС 22%)"),
        (req.sum_tax20, "vat20", "Коррекция (НДС 20%)"),
        (req.sum_tax18, "vat20", "Коррекция (НДС 20%)"),
        (req.sum_tax10, "vat10", "Коррекция (НДС 10%)"),
        (req.sum_tax7, "vat7", "Коррекция (НДС 7%)"),
        (req.sum_tax5, "vat5", "Коррекция (НДС 5%)"),
        (req.sum_tax0, "vat0", "Коррекция (НДС 0%)"),
        (req.sum_tax_none, "none", "Коррекция (без НДС)"),
        (req.sum_tax122, "vat122", "Коррекция (НДС 22/122)"),
        (req.sum_tax120, "vat120", "Коррекция (НДС 20/120)"),
        (req.sum_tax118, "vat120", "Коррекция (НДС 20/120)"),
        (req.sum_tax110, "vat110", "Коррекция (НДС 10/110)"),
        (req.sum_tax107, "vat107", "Коррекция (НДС 7/107)"),
        (req.sum_tax105, "vat105", "Коррекция (НДС 5/105)"),
    ];
    let mut out = Vec::new();
    for (value, vat, label) in buckets {
        let Some(value) = value.filter(|v| *v > 0.0) else {
            continue;
        };
        let sum = kopecks(value, "сумма коррекции")?;
        let name = non_empty(req.correction_description.as_deref()).unwrap_or(label);
        let mut item = json!({
            "name": name.chars().take(128).collect::<String>(),
            "price": rub(sum),
            "quantity": 1.0,
            "measure": 0,
            "sum": rub(sum),
            "payment_method": "full_payment",
            "payment_object": 1,
            "vat": { "type": vat },
        });
        if let Some(v) = vat_kopecks(sum, vat) {
            item["vat"]["sum"] = json!(rub(v));
        }
        out.push((item, sum));
    }
    Ok(out)
}

/// Оплаты (`payments[]`). Наличные сверх суммы чека — сдача: в чек идёт сумма без сдачи.
fn build_payments(req: &CommandRequest, total: i64) -> Result<Vec<Value>> {
    let groups: [(u8, Vec<Option<f64>>); 5] = [
        (0, vec![req.cash]),
        (
            1,
            vec![
                req.electronic_payment,
                req.cash_less_type1,
                req.cash_less_type2,
                req.cash_less_type3,
            ],
        ),
        (2, vec![req.advance_payment]),
        (3, vec![req.credit]),
        (4, vec![req.cash_provision]),
    ];
    let mut sums = [0i64; 5];
    for (i, (_, values)) in groups.iter().enumerate() {
        for v in values.iter().flatten() {
            let k = kopecks(*v, "сумма оплаты")?;
            sums[i] = sums[i]
                .checked_add(k)
                .ok_or_else(|| invalid("Переполнение суммы оплаты"))?;
        }
    }
    let paid: i64 = sums.iter().sum();
    if paid < total {
        return Err(invalid(format!(
            "Сумма оплаты ({:.2}) меньше суммы чека ({:.2})",
            rub(paid),
            rub(total)
        )));
    }
    let excess = paid - total;
    if excess > 0 {
        if sums[0] >= excess {
            sums[0] -= excess;
        } else {
            return Err(invalid(format!(
                "Безналичная оплата ({:.2}) больше суммы чека ({:.2}): сдача возможна только \
                 с наличных",
                rub(paid - sums[0]),
                rub(total)
            )));
        }
    }
    let payments: Vec<Value> = groups
        .iter()
        .zip(sums)
        .filter(|(_, s)| *s > 0)
        .map(|((kind, _), s)| json!({ "type": kind, "sum": rub(s) }))
        .collect();
    if payments.is_empty() {
        return Err(invalid("В чеке нет оплаты"));
    }
    Ok(payments)
}

fn build_cashless(req: &CommandRequest) -> Result<Option<Value>> {
    let Some(list) = req.non_cash_payments.as_ref().filter(|l| !l.is_empty()) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for p in list {
        let id = non_empty(p.id.as_deref()).ok_or_else(|| {
            invalid(
                "NonCashPayments: для АТОЛ Онлайн обязателен идентификатор оплаты (Id, тег 1237)",
            )
        })?;
        check_len(id, 256, "NonCashPayments.Id")?;
        let mut entry = json!({
            "sum": rub(kopecks(p.sum, "сумма безналичной оплаты")?),
            "method": p.method,
            "id": id,
        });
        if let Some(info) = non_empty(p.additional_info.as_deref()) {
            check_len(info, 256, "NonCashPayments.AdditionalInfo")?;
            entry["additional_info"] = json!(info);
        }
        out.push(entry);
    }
    Ok(Some(Value::Array(out)))
}

fn correction_info(req: &CommandRequest) -> Result<Value> {
    let raw = req
        .correction_base_date
        .as_deref()
        .unwrap_or_default()
        .trim();
    let date = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .or_else(|_| chrono::NaiveDate::parse_from_str(raw, "%d.%m.%Y"))
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S").map(|d| d.date())
        })
        .map_err(|_| invalid("Укажите корректную дату основания коррекции (CorrectionBaseDate)"))?;
    let number = non_empty(req.correction_base_number.as_deref());
    let kind = match req.correction_type.unwrap_or(0) {
        0 => "self",
        1 if number.is_some() => "instruction",
        1 => return Err(invalid("Не указан номер предписания для коррекции")),
        _ => return Err(invalid("Неизвестный тип коррекции")),
    };
    let mut info = json!({
        "type": kind,
        "base_date": date.format("%d.%m.%Y").to_string(),
    });
    if let Some(n) = number {
        check_len(n, 32, "CorrectionBaseNumber")?;
        info["base_number"] = json!(n);
    }
    Ok(info)
}

/// Строит запрос регистрации документа. Ошибки — до обращения к сервису (чек не создан).
pub fn build_registration(
    req: &CommandRequest,
    settings: &AtolOnlineSettings,
    installation_id: &str,
    id_command: &str,
    timestamp: &str,
) -> Result<Registration> {
    if !req.is_fiscal_check.unwrap_or(true) || req.command == "PrintDocument" {
        return Err(OpenKkmError::UnsupportedCommand(
            "облачная касса АТОЛ Онлайн не печатает нефискальные документы".into(),
        ));
    }
    openkkm_core::requirements_2027::reject_unsupported(req, "Касса АТОЛ Онлайн")?;
    let type_check = req.type_check.unwrap_or(0);
    let operation = operation(type_check)?;
    let correction = is_correction(type_check);
    if req.fiscal_doc_number_ref.is_some_and(|n| n > 0) {
        return Err(invalid(
            "FiscalDocNumberRef (тег 2040) не передаётся в АТОЛ Онлайн v5: уберите поле из запроса",
        ));
    }
    let group = settings.group_code.trim();
    if group.is_empty() {
        return Err(invalid(
            "Не задан код группы ККТ (group_code) в настройках облачной кассы",
        ));
    }
    if id_command.trim().is_empty() {
        return Err(invalid("Не указан IdCommand"));
    }
    let external_id = external_id(installation_id, group, operation, id_command);
    let mut warnings = Vec::new();

    let receipt_agent = (
        req.agent_sign,
        req.agent_data.as_ref(),
        req.purveyor_data.as_ref(),
    );
    let mut items = Vec::new();
    let mut print_lines = false;
    for line in req.check_strings.iter().flatten() {
        if line.print_text.is_some() || line.bar_code.is_some() || line.print_image.is_some() {
            print_lines = true;
        }
        if let Some(reg) = line.register.as_ref() {
            items.push(build_item(reg, type_check, receipt_agent)?);
        }
    }
    if print_lines {
        warnings.push(
            "Строки печати (PrintText, BarCode, PrintImage) облачная касса не печатает".to_string(),
        );
    }
    if req.check_props.as_ref().is_some_and(|p| !p.is_empty())
        || req.additional_props.as_ref().is_some_and(|p| !p.is_empty())
    {
        warnings.push("CheckProps и AdditionalProps в АТОЛ Онлайн не передаются".to_string());
    }
    if items.is_empty() && correction {
        items = correction_fallback_items(req)?;
    }
    if items.is_empty() {
        return Err(invalid("В чеке нет позиций"));
    }
    if items.len() > 100 {
        return Err(invalid("АТОЛ Онлайн принимает не более 100 позиций в чеке"));
    }
    let total: i64 = items.iter().map(|(_, s)| *s).sum();
    let payments = build_payments(req, total)?;
    let sno_value = sno(req.tax_variant.as_deref(), &settings.sno)?;

    let mut doc = Map::new();
    let client = build_client(req, !correction || req.internet_mode == Some(true))?;
    if let Some(c) = client {
        doc.insert("client".into(), c);
    }
    doc.insert("company".into(), build_company(req, settings, sno_value)?);
    if correction {
        doc.insert("correction_info".into(), correction_info(req)?);
    }
    doc.insert(
        "items".into(),
        Value::Array(items.into_iter().map(|(v, _)| v).collect()),
    );
    doc.insert("payments".into(), Value::Array(payments));
    doc.insert("total".into(), json!(rub(total)));
    if let Some(cashier) = non_empty(req.cashier_name.as_deref()) {
        check_len(cashier, 64, "CashierName")?;
        doc.insert("cashier".into(), json!(cashier));
    }
    if let Some(inn) = non_empty(req.cashier_vatin.as_deref()) {
        if inn.len() != 12 || !inn.chars().all(|c| c.is_ascii_digit()) {
            return Err(invalid("CashierVATIN должен содержать 12 цифр"));
        }
        doc.insert("cashier_inn".into(), json!(inn));
    }
    if let Some(extra) = non_empty(req.additional_attribute.as_deref()) {
        check_len(extra, 16, "AdditionalAttribute чека")?;
        doc.insert("additional_check_props".into(), json!(extra));
    }
    if let Some(ua) = req.user_attribute.as_ref() {
        if !ua.name.trim().is_empty() || !ua.value.trim().is_empty() {
            doc.insert(
                "additional_user_props".into(),
                json!({ "name": ua.name.trim(), "value": ua.value.trim() }),
            );
        }
    }
    if req.internet_mode == Some(true) {
        doc.insert("internet".into(), json!(true));
    }
    if let Some(tz) = req.time_zone {
        if !(1..=11).contains(&tz) {
            return Err(invalid("TimeZone должен быть от 1 до 11"));
        }
        doc.insert("timezone".into(), json!(tz));
    }
    if let Some(cashless) = build_cashless(req)? {
        doc.insert("cashless_payments".into(), cashless);
    }

    let section = if correction { "correction" } else { "receipt" };
    let body = json!({
        "timestamp": timestamp,
        "external_id": external_id,
        section: Value::Object(doc),
    });
    Ok(Registration {
        operation,
        external_id,
        body,
        total_kopecks: total,
        warnings,
    })
}

/// `dd.mm.yyyy HH:MM:SS` → `yyyymmddTHHMM` для QR-кода чека.
fn qr_datetime(raw: &str) -> Option<String> {
    let dt = chrono::NaiveDateTime::parse_from_str(raw.trim(), "%d.%m.%Y %H:%M:%S").ok()?;
    Some(dt.format("%Y%m%dT%H%M").to_string())
}

fn as_u64(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn as_text(v: Option<&Value>) -> Option<String> {
    let v = v?;
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Сверяет результат обработки документа с отправленным чеком: `external_id` из ответа
/// (если сервис его вернул) и итог чека (`payload.total`).
///
/// Тип операции входит в `external_id` ([`external_id`]), поэтому совпадение `external_id`
/// означает и совпадение операции. Состава позиций в результате обработки (раздел 5.3
/// протокола) нет.
///
/// `adopted` — документ не создан этим запросом, а найден по `external_id` (ошибка 33):
/// тогда итог обязателен, без него документ не признаётся своим.
///
/// Ошибка — описание расхождения на русском.
pub fn verify_document(
    reg: &Registration,
    reply_external_id: Option<&str>,
    payload: &Value,
    adopted: bool,
) -> std::result::Result<(), String> {
    if let Some(ext) = reply_external_id
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .filter(|e| *e != reg.external_id)
    {
        return Err(format!(
            "сервис вернул документ с другим external_id ({ext})"
        ));
    }
    match payload.get("total").and_then(Value::as_f64) {
        Some(total) => match money::to_kopecks(total) {
            Some(k) if k == reg.total_kopecks => Ok(()),
            _ => Err(format!(
                "сумма документа в сервисе {total:.2}, сумма этого чека {:.2}",
                rub(reg.total_kopecks)
            )),
        },
        None if adopted => Err("в результате обработки документа нет суммы чека".into()),
        None => Ok(()),
    }
}

/// Реквизиты зарегистрированного чека для ответа `/Execute`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FiscalInfo {
    pub fn_number: Option<String>,
    pub reg_number: Option<String>,
}

/// Ответ `/Execute` по реквизитам фискализации (`payload` результата обработки).
pub fn success_response(
    req: &CommandRequest,
    id_command: &str,
    num_device: u32,
    payload: &Value,
    uuid: &str,
    warnings: &[String],
) -> (CommandResponse, FiscalInfo) {
    let mut resp = CommandResponse::ok(&req.command, id_command, num_device);
    let fd = as_u64(payload.get("fiscal_document_number"));
    resp.check_number = fd;
    resp.session_number = as_u64(payload.get("shift_number"));
    resp.session_check_number = as_u64(payload.get("fiscal_receipt_number"));
    let fn_number = as_text(payload.get("fn_number"));
    let fpd = as_text(payload.get("fiscal_document_attribute"));
    let total = payload.get("total").and_then(Value::as_f64);
    let dt = payload
        .get("receipt_datetime")
        .and_then(Value::as_str)
        .and_then(qr_datetime);
    if let (Some(dt), Some(total), Some(fn_n), Some(fd), Some(fpd)) =
        (dt, total, fn_number.as_ref(), fd, fpd)
    {
        let n = qr_operation(req.type_check.unwrap_or(0));
        resp.qr_code = Some(format!(
            "t={dt}&s={total:.2}&fn={fn_n}&i={fd}&fp={fpd}&n={n}"
        ));
    }
    resp.url = as_text(payload.get("ofd_receipt_url"));
    resp.cash = req.cash;
    resp.electronic_payment = req.electronic_payment;
    resp.advance_payment = req.advance_payment;
    resp.credit = req.credit;
    resp.cash_provision = req.cash_provision;
    resp.message = format!(
        "Чек зарегистрирован в АТОЛ Онлайн (uuid {uuid}{})",
        fd.map(|n| format!(", ФД №{n}")).unwrap_or_default()
    );
    if !warnings.is_empty() {
        resp.warning = warnings.join(". ");
    }
    let info = FiscalInfo {
        fn_number,
        reg_number: as_text(payload.get("ecr_registration_number")),
    };
    (resp, info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::api::CheckString;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;
    const INST: &str = "0123456789abcdef0123456789abcdef";

    fn settings() -> AtolOnlineSettings {
        AtolOnlineSettings {
            login: "login".into(),
            password: "pass".into(),
            group_code: "group1".into(),
            inn: "5010051677".into(),
            payment_address: "shop.example.ru".into(),
            company_email: "shop@example.ru".into(),
            ..Default::default()
        }
    }

    fn line(name: &str, qty: f64, price: f64, tax: i32) -> CheckString {
        CheckString {
            register: Some(RegisterItem {
                name: name.into(),
                quantity: qty,
                price,
                tax: Some(tax),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn sale(lines: Vec<CheckString>, cash: f64, card: f64) -> CommandRequest {
        CommandRequest {
            command: "RegisterCheck".into(),
            type_check: Some(0),
            tax_variant: Some("0".into()),
            client_address: Some("buyer@example.ru".into()),
            cash: Some(cash),
            electronic_payment: Some(card),
            check_strings: Some(lines),
            ..Default::default()
        }
    }

    #[test]
    fn external_id_is_deterministic_and_bounded() {
        let a = external_id(INST, "group1", "sell", "cmd-1");
        assert_eq!(a, external_id(INST, "group1", "sell", "cmd-1"));
        assert_ne!(a, external_id(INST, "group1", "sell", "cmd-2"));
        assert_ne!(a, external_id(INST, "group2", "sell", "cmd-1"));
        assert_ne!(a, external_id(INST, "group1", "sell_refund", "cmd-1"));
        // Другая установка OpenKKM с той же группой и тем же IdCommand — другой документ.
        assert_ne!(
            a,
            external_id("other-installation", "group1", "sell", "cmd-1")
        );
        assert!(a.len() <= EXTERNAL_ID_MAX && a.starts_with("okkm-"));
    }

    #[test]
    fn operations_by_type_check() -> TestResult {
        for (t, op) in [
            (0, "sell"),
            (1, "sell_refund"),
            (2, "sell_correction"),
            (3, "sell_refund_correction"),
            (10, "buy"),
            (11, "buy_refund"),
            (12, "buy_correction"),
            (13, "buy_refund_correction"),
        ] {
            assert_eq!(operation(t)?, op);
        }
        assert!(operation(4).is_err());
        Ok(())
    }

    #[test]
    fn vat_rates_including_22_and_22_122() -> TestResult {
        assert_eq!(vat_type(Some(22))?, "vat22");
        assert_eq!(vat_type(Some(122))?, "vat122");
        assert_eq!(vat_type(None)?, "none");
        assert_eq!(vat_type(Some(-1))?, "none");
        assert_eq!(vat_type(Some(20))?, "vat20");
        assert_eq!(vat_type(Some(110))?, "vat110");
        assert!(vat_type(Some(13)).is_err());
        // 122.00 ₽ с НДС 22% → НДС 22.00 ₽; расчётная ставка 22/122 даёт ту же сумму.
        assert_eq!(vat_kopecks(12_200, "vat22"), Some(2_200));
        assert_eq!(vat_kopecks(12_200, "vat122"), Some(2_200));
        // 100.00 ₽ с НДС 22% → 18.03 ₽ (18.032…, половина вверх).
        assert_eq!(vat_kopecks(10_000, "vat22"), Some(1_803));
        assert_eq!(vat_kopecks(12_000, "vat20"), Some(2_000));
        assert_eq!(vat_kopecks(10_000, "vat0"), Some(0));
        assert_eq!(vat_kopecks(10_000, "none"), None);
        Ok(())
    }

    #[test]
    fn sale_maps_to_v5_receipt() -> TestResult {
        let req = sale(
            vec![line("Кофе", 2.0, 61.0, 22), line("Вода", 1.0, 50.0, -1)],
            100.0,
            72.0,
        );
        let r = build_registration(&req, &settings(), INST, "id-1", "27.12.2026 10:00:00")?;
        assert_eq!(r.operation, "sell");
        assert_eq!(r.total_kopecks, 17_200);
        let b = &r.body;
        assert_eq!(
            b["external_id"],
            json!(external_id(INST, "group1", "sell", "id-1"))
        );
        assert_eq!(b["timestamp"], json!("27.12.2026 10:00:00"));
        let rc = &b["receipt"];
        assert_eq!(rc["client"]["email"], json!("buyer@example.ru"));
        assert_eq!(rc["company"]["sno"], json!("osn"));
        assert_eq!(rc["company"]["inn"], json!("5010051677"));
        assert_eq!(rc["company"]["payment_address"], json!("shop.example.ru"));
        assert_eq!(rc["company"]["email"], json!("shop@example.ru"));
        assert_eq!(rc["items"][0]["vat"], json!({"type":"vat22","sum":22.0}));
        assert_eq!(rc["items"][0]["sum"], json!(122.0));
        assert_eq!(rc["items"][0]["payment_method"], json!("full_payment"));
        assert_eq!(rc["items"][0]["payment_object"], json!(1));
        assert_eq!(rc["items"][0]["measure"], json!(0));
        assert_eq!(rc["items"][1]["vat"], json!({"type":"none"}));
        assert_eq!(rc["total"], json!(172.0));
        assert_eq!(
            rc["payments"],
            json!([{"type":0,"sum":100.0},{"type":1,"sum":72.0}])
        );
        assert!(b.get("correction").is_none());
        Ok(())
    }

    #[test]
    fn cash_change_is_not_registered_and_card_overpay_rejected() -> TestResult {
        let req = sale(vec![line("Хлеб", 1.0, 45.5, 10)], 100.0, 0.0);
        let r = build_registration(&req, &settings(), INST, "id-2", "t")?;
        assert_eq!(
            r.body["receipt"]["payments"],
            json!([{"type":0,"sum":45.5}])
        );
        let card = sale(vec![line("Хлеб", 1.0, 45.5, 10)], 0.0, 50.0);
        assert!(build_registration(&card, &settings(), INST, "id-3", "t").is_err());
        let short = sale(vec![line("Хлеб", 1.0, 45.5, 10)], 10.0, 0.0);
        assert!(build_registration(&short, &settings(), INST, "id-4", "t").is_err());
        Ok(())
    }

    #[test]
    fn payment_types_and_phone_client() -> TestResult {
        let mut req = sale(vec![line("Услуга", 1.0, 100.0, 20)], 0.0, 0.0);
        req.advance_payment = Some(30.0);
        req.credit = Some(20.0);
        req.cash_provision = Some(10.0);
        req.cash_less_type1 = Some(40.0);
        req.client_address = Some("8 (912) 345-67-89".into());
        let r = build_registration(&req, &settings(), INST, "id-5", "t")?;
        let rc = &r.body["receipt"];
        assert_eq!(rc["client"]["phone"], json!("+79123456789"));
        assert_eq!(
            rc["payments"],
            json!([
                {"type":1,"sum":40.0},
                {"type":2,"sum":30.0},
                {"type":3,"sum":20.0},
                {"type":4,"sum":10.0}
            ])
        );
        Ok(())
    }

    #[test]
    fn missing_client_contact_is_rejected_for_sale() {
        let mut req = sale(vec![line("Кофе", 1.0, 10.0, 22)], 10.0, 0.0);
        req.client_address = None;
        let err = build_registration(&req, &settings(), INST, "id-6", "t")
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("ClientAddress"), "{err}");
    }

    #[test]
    fn refund_and_correction() -> TestResult {
        let mut refund = sale(vec![line("Кофе", 1.0, 10.0, 22)], 10.0, 0.0);
        refund.type_check = Some(1);
        assert_eq!(
            build_registration(&refund, &settings(), INST, "id-7", "t")?.operation,
            "sell_refund"
        );

        let corr = CommandRequest {
            command: "RegisterCheck".into(),
            type_check: Some(2),
            tax_variant: Some("1".into()),
            cash: Some(122.0),
            sum_tax22: Some(122.0),
            correction_type: Some(1),
            correction_base_date: Some("2026-12-01".into()),
            correction_base_number: Some("ПР-15".into()),
            ..Default::default()
        };
        let r = build_registration(&corr, &settings(), INST, "id-8", "t")?;
        assert_eq!(r.operation, "sell_correction");
        let c = &r.body["correction"];
        assert!(r.body.get("receipt").is_none());
        assert!(c.get("client").is_none());
        assert_eq!(c["company"]["sno"], json!("usn_income"));
        assert_eq!(
            c["correction_info"],
            json!({"type":"instruction","base_date":"01.12.2026","base_number":"ПР-15"})
        );
        assert_eq!(c["items"][0]["vat"], json!({"type":"vat22","sum":22.0}));
        assert_eq!(c["total"], json!(122.0));
        Ok(())
    }

    #[test]
    fn marking_code_goes_to_gs1m_in_base64() -> TestResult {
        let code = "010463010678999621VI3)2oZSN_nXf\x1d91EE06\x1d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk=";
        let mut l = line("Сигареты", 1.0, 200.0, 20);
        if let Some(r) = l.register.as_mut() {
            r.good_code_data = Some(GoodCodeData {
                bar_code: Some(code.into()),
                ..Default::default()
            });
        }
        let req = sale(vec![l], 200.0, 0.0);
        let r = build_registration(&req, &settings(), INST, "id-9", "t")?;
        let item = &r.body["receipt"]["items"][0];
        let gs1m = item["mark_code"]["gs1m"].as_str().ok_or("нет gs1m")?;
        let decoded = base64::engine::general_purpose::STANDARD.decode(gs1m)?;
        assert!(String::from_utf8(decoded)?.starts_with("010463010678999621"));
        assert_eq!(item["mark_processing_mode"], json!("0"));
        assert_eq!(item["planned_status"], json!(1));
        assert_eq!(item["payment_object"], json!(33));
        Ok(())
    }

    // STD-06: реквизиты 2027 года облачная касса пока не принимает.
    #[test]
    fn requirements_2027_are_rejected() {
        let mut ausn = sale(vec![line("Кофе", 1.0, 10.0, 22)], 10.0, 0.0);
        ausn.tax_variant = Some("ausn_income".into());
        let mut distance = line("Кофе", 1.0, 10.0, 22);
        if let Some(r) = distance.register.as_mut() {
            r.distance_sale = Some(true);
        }
        let mut currency = line("Кофе", 1.0, 10.0, 22);
        if let Some(r) = currency.register.as_mut() {
            r.digital_currency = Some(true);
        }
        for (req, text) in [
            (ausn, "АУСН"),
            (sale(vec![distance], 10.0, 0.0), "дистанционной"),
            (sale(vec![currency], 10.0, 0.0), "цифровая валюта"),
        ] {
            let error = build_registration(&req, &settings(), INST, "id", "t")
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(
                error.contains("АТОЛ Онлайн") && error.contains(text),
                "{error}"
            );
        }
    }

    #[test]
    fn non_fiscal_and_unknown_codes_are_rejected() {
        let mut req = sale(vec![line("Кофе", 1.0, 10.0, 22)], 10.0, 0.0);
        req.is_fiscal_check = Some(false);
        assert!(matches!(
            build_registration(&req, &settings(), INST, "id", "t"),
            Err(OpenKkmError::UnsupportedCommand(_))
        ));
        let mut bad_obj = sale(vec![line("Кофе", 1.0, 10.0, 22)], 10.0, 0.0);
        if let Some(r) = bad_obj
            .check_strings
            .as_mut()
            .and_then(|l| l.first_mut())
            .and_then(|l| l.register.as_mut())
        {
            r.sign_calculation_object = Some(28);
        }
        assert!(build_registration(&bad_obj, &settings(), INST, "id", "t").is_err());
        let mut no_group = settings();
        no_group.group_code.clear();
        let ok = sale(vec![line("Кофе", 1.0, 10.0, 22)], 10.0, 0.0);
        assert!(build_registration(&ok, &no_group, INST, "id", "t").is_err());
    }

    #[test]
    fn discount_changes_price_to_match_sum() -> TestResult {
        let mut l = line("Торт", 2.0, 500.0, 22);
        if let Some(r) = l.register.as_mut() {
            r.amount = 900.0;
        }
        let r = build_registration(&sale(vec![l], 900.0, 0.0), &settings(), INST, "id-10", "t")?;
        let item = &r.body["receipt"]["items"][0];
        assert_eq!(item["price"], json!(450.0));
        assert_eq!(item["sum"], json!(900.0));
        Ok(())
    }

    #[test]
    fn success_response_builds_qr_and_fiscal_fields() {
        let req = sale(vec![line("Кофе", 1.0, 10.0, 22)], 10.0, 0.0);
        let payload = json!({
            "total": 10.0,
            "fns_site": "www.nalog.ru",
            "fn_number": "1110000100238211",
            "shift_number": 23,
            "receipt_datetime": "12.04.2026 20:16:00",
            "fiscal_receipt_number": 6,
            "fiscal_document_number": 133,
            "ecr_registration_number": "0000111118041361",
            "fiscal_document_attribute": 3449555941u64,
            "ofd_receipt_url": "https://ofd.example/check"
        });
        let (resp, info) = success_response(&req, "id-1", 3, &payload, "u-1", &[]);
        assert_eq!(resp.check_number, Some(133));
        assert_eq!(resp.session_number, Some(23));
        assert_eq!(resp.session_check_number, Some(6));
        assert_eq!(
            resp.qr_code.as_deref(),
            Some("t=20260412T2016&s=10.00&fn=1110000100238211&i=133&fp=3449555941&n=1")
        );
        assert_eq!(resp.url.as_deref(), Some("https://ofd.example/check"));
        assert_eq!(info.reg_number.as_deref(), Some("0000111118041361"));
    }

    #[test]
    fn found_document_is_checked_against_receipt() -> TestResult {
        let req = sale(vec![line("Кофе", 1.0, 122.0, 22)], 0.0, 122.0);
        let r = build_registration(&req, &settings(), INST, "id-v", "t")?;
        let ext = r.external_id.clone();
        let total = |t: f64| json!({ "total": t });
        assert!(verify_document(&r, Some(&ext), &total(122.0), true).is_ok());
        assert!(verify_document(&r, None, &total(122.0), true).is_ok());
        // Другая сумма — другой чек.
        let why = verify_document(&r, Some(&ext), &total(50.0), true)
            .err()
            .ok_or("расхождение не найдено")?;
        assert!(why.contains("50.00") && why.contains("122.00"), "{why}");
        // Другой external_id в ответе.
        assert!(verify_document(&r, Some("okkm-other"), &total(122.0), false).is_err());
        // Без суммы найденный по external_id документ своим не признаётся.
        assert!(verify_document(&r, Some(&ext), &json!({}), true).is_err());
        assert!(verify_document(&r, Some(&ext), &json!({}), false).is_ok());
        Ok(())
    }
}
