//! Подготовка всех параметров до открытия документа и до эквайринга.
use super::*;
use chrono::NaiveDate;
use openkkm_core::api::RegisterItem;

pub(super) type Command = (u8, Vec<String>);
pub(super) struct Document {
    pub commands: Vec<Command>,
    pub fiscal: Option<(u8, u64)>,
}

fn invalid(s: &str) -> Error {
    Error::InvalidRequest(s.into())
}

pub(super) fn operator(r: &CommandRequest, c: &DreamkasConfig) -> Result<String> {
    let name = r
        .cashier_name
        .as_ref()
        .or(c.cashier_name.as_ref())
        .map_or("", String::as_str);
    let inn = r
        .cashier_vatin
        .as_ref()
        .or(c.cashier_inn.as_ref())
        .map_or("", String::as_str);
    if name.contains('&')
        || (!inn.is_empty() && (inn.len() != 12 || !inn.bytes().all(|b| b.is_ascii_digit())))
    {
        return Err(invalid("Проверьте ФИО и ИНН кассира"));
    }
    let value = if inn.is_empty() {
        name.into()
    } else {
        format!("{inn}&{name}")
    };
    limited(value, 64)
}

fn limited(s: String, n: usize) -> Result<String> {
    if s.chars().count() > n {
        return Err(invalid(&format!("Реквизит длиннее {n} символов")));
    }
    Ok(s)
}
fn money(x: f64) -> Result<u64> {
    if !(0.0..=99999999.99).contains(&x) || (x * 100.0 - (x * 100.0).round()).abs() > 0.00001 {
        return Err(invalid("Проверьте сумму и точность до копейки"));
    }
    Ok((x * 100.0).round() as u64)
}
pub(super) fn rub(x: u64) -> String {
    format!("{}.{:02}", x / 100, x % 100)
}

// Таблицы 40 и 41. Индекс 3 соответствует пустому названию ставки.
fn vat(tax: i32) -> Result<u8> {
    Ok(match tax {
        20 => 0,
        10 => 1,
        0 => 2,
        -1 => 3,
        120 => 4,
        110 => 5,
        _ => {
            return Err(invalid(&format!(
                "НДС {tax} отсутствует в таблице 40 спецификации Пирит"
            )))
        }
    })
}

fn item(i: &RegisterItem, ffd12: bool) -> Result<(Command, u64)> {
    if i.good_code_data.is_some()
        || i.agent_data.is_some()
        || i.agent_sign.is_some()
        || i.purveyor_data.is_some()
        || i.additional_attribute.is_some()
        || i.package_quantity.is_some()
    {
        return Err(invalid(
            "Драйвер Пирит не поддерживает запрошенные дополнительные реквизиты позиции",
        ));
    }
    let price = money(i.price)?;
    let amount = money(i.amount)?;
    let qty = format!("{:.9}", i.quantity);
    // Умножаем в целых миллиардных долях, чтобы точно округлять полкопейки.
    let calculated = qty
        .replace('.', "")
        .parse::<u128>()
        .ok()
        .and_then(|q| q.checked_mul(u128::from(price)))
        .and_then(|x| x.checked_add(500_000_000))
        .map(|x| x / 1_000_000_000);
    if !i.quantity.is_finite()
        || i.quantity <= 0.0
        || qty.parse::<f64>().ok() != Some(i.quantity)
        || calculated != Some(u128::from(amount))
    {
        return Err(invalid(
            "Количество и цена с учётом скидок не соответствуют сумме позиции",
        ));
    }
    let section = i.department.unwrap_or(0);
    if !(0..=16).contains(&section) {
        return Err(invalid("Секция вне диапазона 0–16"));
    }
    let method = i.sign_method_calculation.unwrap_or(4);
    let object = i.sign_calculation_object.unwrap_or(1);
    if !(1..=7).contains(&method)
        || !(matches!(object, 1..=26) || ffd12 && matches!(object, 27 | 30 | 32))
    {
        return Err(invalid("Проверьте признаки способа и предмета расчёта"));
    }
    if i.country_of_origin
        .as_ref()
        .is_some_and(|s| !s.is_empty() && (s.len() != 3 || !s.bytes().all(|b| b.is_ascii_digit())))
    {
        return Err(invalid("Код страны должен содержать три цифры"));
    }
    if !matches!(
        i.measure_of_quantity.unwrap_or(0),
        0 | 10..=12 | 20..=22 | 30..=32 | 40..=42 | 50 | 51 | 70..=73 | 80..=83 | 255
    ) {
        return Err(invalid("Неизвестная мера количества для Пирит"));
    }
    let unit = if ffd12 {
        i.measure_of_quantity.unwrap_or(0).to_string()
    } else {
        String::new()
    };
    let args = vec![
        limited(i.name.clone(), 256)?,
        limited(i.ean13.clone().unwrap_or_default(), 18)?,
        qty.trim_end_matches('0').trim_end_matches('.').into(),
        rub(price),
        vat(i.tax.unwrap_or(-1))?.to_string(),
        String::new(),
        section.to_string(),
        "0".into(),
        unit,
        String::new(),
        method.to_string(),
        object.to_string(),
        i.country_of_origin.clone().unwrap_or_default(),
        limited(i.customs_declaration.clone().unwrap_or_default(), 32)?,
        i.excise_amount
            .map(money)
            .transpose()?
            .map(rub)
            .unwrap_or_default(),
    ];
    Ok(((0x42, args), amount))
}

fn open(kind: u8, op: String) -> Command {
    (0x30, vec![kind.to_string(), "1".into(), op, "0".into()])
}

fn correction(r: &CommandRequest, op: String, t: i32, tax: u8) -> Result<Command> {
    let source = r.correction_type.unwrap_or(0);
    let date = r.correction_base_date.as_deref().unwrap_or_default();
    let date = ["%Y-%m-%d", "%d.%m.%Y", "%d%m%y"]
        .iter()
        .find_map(|fmt| NaiveDate::parse_from_str(date, fmt).ok())
        .ok_or_else(|| invalid("Нужна дата основания коррекции"))?;
    let number = limited(r.correction_base_number.clone().unwrap_or_default(), 32)?;
    if number.trim().is_empty() || !(0..=1).contains(&source) || r.not_print == Some(true) {
        return Err(invalid(
            "Проверьте номер основания, тип и режим печати коррекции",
        ));
    }
    let mode = source
        | if t >= 12 { 2 } else { 0 }
        | (i32::from(tax) << 2)
        | if t % 2 == 1 { 64 } else { 0 };
    let mut args = vec![op];
    args.resize(6, String::new());
    args.extend([mode.to_string(), date.format("%d%m%y").to_string(), number]);
    Ok((0x58, args))
}

fn fiscal(r: &CommandRequest, op: String, ffd12: bool) -> Result<Document> {
    openkkm_core::requirements_2027::reject_unsupported(r, "Касса Дримкас")?;
    if r.internet_mode == Some(true)
        || r.non_cash_payments.as_ref().is_some_and(|p| !p.is_empty())
        || r.time_zone.is_some()
        || r.fiscal_doc_number_ref.is_some()
        || r.digital_ruble.unwrap_or_default() != 0.0
        || r.agent_data.is_some()
        || r.agent_sign.is_some()
        || r.purveyor_data.is_some()
        || r.good_code_datas.as_ref().is_some_and(|p| !p.is_empty())
        || r.additional_props.as_ref().is_some_and(|p| !p.is_empty())
    {
        return Err(invalid("Запрошенные реквизиты не поддерживаются драйвером Пирит (включая интернет и детализацию безналичных оплат)"));
    }
    let t = r.type_check.unwrap_or(0);
    let (kind, n) = match t {
        0 | 2 => (2, 1),
        1 | 3 => (3, 2),
        10 | 12 => (6, 3),
        11 | 13 => (7, 4),
        _ => return Err(invalid("Неверный тип чека")),
    };
    let tax = r.tax_variant.as_deref().unwrap_or_default();
    let system = if tax.is_empty() {
        0
    } else {
        tax.parse::<u8>()
            .ok()
            .filter(|v| *v <= 5)
            .ok_or_else(|| invalid("Неверная система налогообложения"))?
    };
    let start = if matches!(t, 2 | 3 | 12 | 13) {
        if !ffd12 {
            return Err(invalid(
                "Для коррекции требуется подтверждённая версия ФФД 1.2",
            ));
        }
        correction(r, op, t, system)?
    } else {
        let mut start = open(kind | if r.not_print == Some(true) { 128 } else { 0 }, op);
        start.1.push(tax.into());
        if let Some(address) = &r.address_settle {
            if !ffd12 {
                return Err(invalid("Адрес расчёта требует ФФД 1.2"));
            }
            start.1.push(address.clone())
        }
        start
    };
    let mut commands = vec![start];
    let mut total = 0;
    for line in r.check_strings.iter().flatten() {
        let reg = line
            .register
            .as_ref()
            .ok_or_else(|| invalid("В фискальном чеке Пирит ожидается товарная позиция"))?;
        let (cmd, sum) = item(reg, ffd12)?;
        total += sum;
        commands.push(cmd)
    }
    if commands.len() == 1 {
        return Err(invalid("В чеке нет позиций"));
    }
    if let Some(value) = &r.additional_attribute {
        commands.push((
            0x57,
            vec![
                "1192".into(),
                "0".into(),
                "Реквизит".into(),
                limited(value.clone(), 16)?,
            ],
        ))
    }
    for p in r.check_props.iter().flatten() {
        let max = match p.teg {
            1243..=1246 | 1254 if ffd12 => continue,
            1192 => 16,
            1262 | 1271 if ffd12 => 3,
            1263 if ffd12 => 8,
            1264 if ffd12 => 32,
            1265 if ffd12 => 255,
            1272 if ffd12 => 64,
            1273 if ffd12 => 10,
            _ => {
                return Err(invalid(&format!(
                    "Тег {} не поддерживается командой 0x57",
                    p.teg
                )))
            }
        };
        commands.push((
            0x57,
            vec![
                p.teg.to_string(),
                "0".into(),
                "Реквизит".into(),
                limited(p.prop.clone(), max)?,
            ],
        ))
    }
    let mut paid = 0;
    let mut electronic = 0;
    for part in [
        r.electronic_payment,
        r.cash_less_type1,
        r.cash_less_type2,
        r.cash_less_type3,
    ]
    .into_iter()
    .flatten()
    {
        electronic += money(part)?
    }
    for (code, sum) in [
        (1, electronic),
        (13, money(r.advance_payment.unwrap_or_default())?),
        (14, money(r.credit.unwrap_or_default())?),
        (15, money(r.cash_provision.unwrap_or_default())?),
        (0, money(r.cash.unwrap_or_default())?),
    ] {
        if code == 0 && paid > total {
            return Err(invalid("Безналичная оплата превышает итог"));
        }
        if sum > 0 || (code == 0 && total == 0) {
            commands.push((0x47, vec![code.to_string(), rub(sum)]));
            paid += sum
        }
    }
    if paid < total {
        return Err(invalid("Недостаточная сумма оплаты"));
    }
    let user = r.user_attribute.as_ref();
    let mut end = vec![
        "0".into(),
        limited(r.client_address.clone().unwrap_or_default(), 256)?,
        "0".into(),
        r.place_market.clone().unwrap_or_default(),
        r.sender_email.clone().unwrap_or_default(),
        String::new(),
        user.map(|u| u.name.clone()).unwrap_or_default(),
        user.map(|u| u.value.clone()).unwrap_or_default(),
        limited(r.client_info.clone().unwrap_or_default(), 128)?,
        limited(r.client_inn.clone().unwrap_or_default(), 12)?,
    ];
    for p in r
        .check_props
        .iter()
        .flatten()
        .filter(|p| matches!(p.teg, 1243..=1246 | 1254))
    {
        let idx = if p.teg == 1254 {
            14
        } else {
            usize::from(p.teg - 1243) + 10
        };
        if end.len() <= idx {
            end.resize(idx + 1, String::new())
        }
        let valid = match p.teg {
            1243 => p.prop.len() == 8 && NaiveDate::parse_from_str(&p.prop, "%d%m%Y").is_ok(),
            1244 | 1245 => {
                p.prop.len() <= if p.teg == 1244 { 3 } else { 2 }
                    && p.prop.bytes().all(|b| b.is_ascii_digit())
            }
            1246 => p.prop.chars().count() <= 64,
            _ => p.prop.chars().count() <= 256,
        };
        if !valid || !end[idx].is_empty() {
            return Err(invalid("Некорректный или повторный реквизит покупателя"));
        }
        end[idx] = p.prop.clone()
    }
    commands.push((0x31, end));
    Ok(Document {
        commands,
        fiscal: Some((n, total)),
    })
}

fn qr(value: &str) -> Result<Command> {
    if value.trim().is_empty() {
        return Err(invalid("Нет данных QR-кода"));
    }
    // Максимальная ширина модуля по команде 0x41. Высота для QR игнорируется.
    Ok((
        0x41,
        vec!["0".into(), "8".into(), "0".into(), "8".into(), value.into()],
    ))
}
pub(super) fn build(r: &CommandRequest, c: &DreamkasConfig, ffd12: bool) -> Result<Document> {
    let op = operator(r, c)?;
    let doc = match r.command.as_str() {
        "RegisterCheck" if r.is_fiscal_check != Some(false) => fiscal(r, op, ffd12)?,
        "DepositingCash" | "PaymentCash" => {
            let amount = money(r.amount.unwrap_or_default())?;
            if amount == 0 {
                return Err(invalid("Требуется положительная сумма"));
            }
            Document {
                commands: vec![
                    open(if r.command == "DepositingCash" { 4 } else { 5 }, op),
                    (0x48, vec![String::new(), rub(amount)]),
                    (0x31, vec!["0".into()]),
                ],
                fiscal: None,
            }
        }
        _ => {
            let mut commands = vec![open(1, op)];
            let top = r.top_string.as_deref().filter(|_| r.command == "PrintSlip");
            if let Some(text) = top {
                append_text(&mut commands, text);
            }
            for line in r.check_strings.iter().flatten() {
                if let Some(text) = &line.print_text {
                    append_text(&mut commands, &text.text);
                }
                if let Some(b) = &line.bar_code {
                    if !b.barcode_type.eq_ignore_ascii_case("QR") {
                        return Err(invalid("Поддерживается только QR-код"));
                    }
                    commands.push(qr(&b.barcode)?)
                }
                if line.register.is_some() || line.print_image.is_some() {
                    return Err(invalid("Недопустимая строка сервисного документа"));
                }
            }
            if r.command == "PrintSbpQr" {
                commands.push(qr(r
                    .code_qr
                    .as_deref()
                    .or(r.bar_code.as_deref())
                    .unwrap_or_default())?)
            }
            if commands.len() == 1 {
                return Err(invalid("Нет строк для печати"));
            }
            commands.push((0x31, vec!["0".into()]));
            Document {
                commands,
                fiscal: None,
            }
        }
    };
    for (cmd, args) in &doc.commands {
        protocol::frame(&c.comm_password, 0x20, *cmd, args)?;
    }
    Ok(doc)
}

fn append_text(commands: &mut Vec<Command>, text: &str) {
    for row in text.split('\n') {
        let chars: Vec<_> = row.trim_end_matches('\r').chars().collect();
        if chars.is_empty() {
            commands.push((0x40, vec![" ".into()]))
        }
        for chunk in chars.chunks(72) {
            commands.push((0x40, vec![chunk.iter().collect()]))
        }
    }
}
