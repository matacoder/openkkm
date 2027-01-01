use async_trait::async_trait;
use chrono::Utc;
use openkkm_core::api::{
    CommandRequest, CommandResponse, CounterEntry, ExecuteStatus, KktInfo,
    MarkingCodeValidationItem, StoredCheck, StoredCheckItem, UnitListItem, ValidationKktResult,
};
use openkkm_core::config::DeviceConfig;
use openkkm_core::driver::DeviceDriver;
use openkkm_core::marking::parse_marking_code;
use openkkm_core::{OpenKkmError, Result};
use std::collections::BTreeMap;

/// Full-featured stateful FFD 1.2 Fiscal Register Emulator.
pub struct KktEmulatorDriver {
    config: DeviceConfig,
    info: KktInfo,
    session_number: u64,
    fiscal_doc_number: u64,
    session_check_number: u64,
    line_length: i32,
    checks: BTreeMap<u64, StoredCheck>,
    sell_count: u64,
    sell_sum: f64,
    sell_cash: f64,
    sell_elec: f64,
    return_count: u64,
    return_sum: f64,
}

impl KktEmulatorDriver {
    pub fn new(config: DeviceConfig) -> Self {
        let info = KktInfo {
            url_server_ofd: "ofd.openkkm.local".to_string(),
            port_server_ofd: "7790".to_string(),
            name_ofd: "Эмулятор ОФД".to_string(),
            url_ofd: "https://check.ofd.ru/rec/".to_string(),
            inn_ofd: "7709364346".to_string(),
            name_organization: "ООО OpenKKM Тест".to_string(),
            tax_variant: "0,1".to_string(),
            address_settle: "г. Москва, тестовый адрес".to_string(),
            place_settle: "Касса №1".to_string(),
            sender_email: "receipt@openkkm.local".to_string(),
            inn_organization: "7707083893".to_string(),
            kkt_number: format!("0010610000{:06}", config.num_device),
            fn_number: format!("9999078900{:06}", config.num_device),
            reg_number: format!("0000521455{:06}", config.num_device),
            fn_is_fiscal: true,
            ofd_error: String::new(),
            ofd_num_error_doc: 0,
            ofd_date_error_doc: "0001-01-01T00:00:00".to_string(),
            fn_date_end: "2028-12-31T23:59:59".to_string(),
            fn_mem_overflowl: false,
            session_state: 1, // Closed initially
            ffd_version: "1.2".to_string(),
            ffd_version_fn: "1.2".to_string(),
            ffd_version_kkt: "1.2".to_string(),
            balance_cash: 0.0,
            paper_over: false,
            firmware_version: "OpenKKM-Emulator-1.2".to_string(),
            ..Default::default()
        };
        Self {
            config,
            info,
            session_number: 1,
            fiscal_doc_number: 0,
            session_check_number: 0,
            line_length: 48,
            checks: BTreeMap::new(),
            sell_count: 0,
            sell_sum: 0.0,
            sell_cash: 0.0,
            sell_elec: 0.0,
            return_count: 0,
            return_sum: 0.0,
        }
    }

    fn next_fd(&mut self) -> (u64, String) {
        self.fiscal_doc_number += 1;
        let fpd = format!(
            "{:010}",
            (self.fiscal_doc_number * 2_654_435_761) % 4_294_967_295
        );
        (self.fiscal_doc_number, fpd)
    }

    fn build_qr(&self, fd: u64, fpd: &str, sum: f64, op_type: i32) -> String {
        let dt = Utc::now().format("%Y%m%dT%H%M%S");
        let n = match op_type {
            0 | 2 => 1,
            1 | 3 => 2,
            10 | 12 => 3,
            11 | 13 => 4,
            _ => 1,
        };
        format!(
            "t={dt}&s={sum:.2}&fn={}&i={fd}&fp={fpd}&n={n}",
            self.info.fn_number
        )
    }
}

/// Тег 1234 — сведения обо всех безналичных оплатах: эмулятор, как и ФН, не принимает
/// запись 1235 без обязательного тега 1237 и состав, сумма которого не равна тегу 1081.
fn non_cash_details_problem(request: &CommandRequest) -> Option<String> {
    let list = request.non_cash_payments.as_deref()?;
    let elec = openkkm_core::money::to_kopecks(request.electronic_payment.unwrap_or(0.0))?;
    openkkm_core::digital_ruble::composition_problem(list, elec)
        .map(|p| format!("ККТ отклонила сведения об оплатах безналичными (тег 1234): {p}"))
}

#[async_trait]
impl DeviceDriver for KktEmulatorDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        Ok(())
    }

    fn validate_check(&self, request: &CommandRequest) -> Result<()> {
        match non_cash_details_problem(request) {
            Some(problem) if request.command == "RegisterCheck" => {
                Err(OpenKkmError::InvalidRequest(problem))
            }
            _ => Ok(()),
        }
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        match request.command.as_str() {
            "DeviceTest" | "GetDataKKT" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.check_number = Some(self.fiscal_doc_number);
                resp.session_number = Some(self.session_number);
                resp.line_length = Some(self.line_length);
                resp.info = Some(self.info.clone());
                Ok(resp)
            }
            "GetLineLength" | "PrintLineLength" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.line_length = Some(self.line_length);
                Ok(resp)
            }
            "OpenShift" => {
                if self.info.session_state == 2 {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        "Смена уже открыта",
                    ));
                }
                self.info.session_state = 2;
                self.session_number += 1;
                self.session_check_number = 0;
                self.sell_count = 0;
                self.sell_sum = 0.0;
                self.sell_cash = 0.0;
                self.sell_elec = 0.0;
                self.return_count = 0;
                self.return_sum = 0.0;
                let (fd, fpd) = self.next_fd();
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.check_number = Some(fd);
                resp.session_number = Some(self.session_number);
                resp.qr_code = Some(self.build_qr(fd, &fpd, 0.0, 0));
                Ok(resp)
            }
            "CloseShift" => {
                if self.info.session_state == 1 {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        "Смена уже закрыта",
                    ));
                }
                self.info.session_state = 1;
                let (fd, fpd) = self.next_fd();
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.check_number = Some(fd);
                resp.session_number = Some(self.session_number);
                resp.qr_code = Some(self.build_qr(fd, &fpd, 0.0, 0));
                Ok(resp)
            }
            "XReport" | "ReportX" | "OfdReport" | "OpenCashDrawer" | "PrintOpenCashDrawer" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.session_number = Some(self.session_number);
                resp.check_number = Some(self.fiscal_doc_number);
                Ok(resp)
            }
            "DepositingCash" => {
                let amount = request.amount.unwrap_or(0.0);
                if amount < 0.0 {
                    return Err(OpenKkmError::InvalidRequest(
                        "Сумма внесения не может быть отрицательной".into(),
                    ));
                }
                self.info.balance_cash += amount;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.cash = Some(self.info.balance_cash);
                Ok(resp)
            }
            "PaymentCash" => {
                let amount = request.amount.unwrap_or(0.0);
                if amount > self.info.balance_cash + 0.001 {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        format!(
                            "Недостаточно наличных в денежном ящике (доступно {:.2}, запрошено {:.2})",
                            self.info.balance_cash, amount
                        ),
                    ));
                }
                self.info.balance_cash -= amount;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.cash = Some(self.info.balance_cash);
                Ok(resp)
            }
            "RegisterCheck" | "PrintDocument" => {
                let is_fiscal =
                    request.is_fiscal_check.unwrap_or(true) && request.command == "RegisterCheck";
                if !is_fiscal {
                    let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                    resp.session_number = Some(self.session_number);
                    return Ok(resp);
                }

                // Auto-open shift if closed for smooth POS checkout flow
                if self.info.session_state == 1 {
                    self.info.session_state = 2;
                    self.session_number += 1;
                    self.session_check_number = 0;
                }

                let type_check = request.type_check.unwrap_or(0);
                let mut items_total = 0.0f64;
                let mut stored_items = Vec::new();
                let mut marking_results = Vec::new();

                if let Some(ref lines) = request.check_strings {
                    for line in lines {
                        if let Some(ref reg) = line.register {
                            items_total += reg.amount;
                            let mut gc_str = None;
                            if let Some(ref gc) = reg.good_code_data {
                                let raw = gc
                                    .try_bar_code
                                    .as_deref()
                                    .or(gc.bar_code.as_deref())
                                    .unwrap_or("");
                                if !raw.is_empty() {
                                    let parsed = parse_marking_code(raw);
                                    gc_str = Some(parsed.cis.clone());
                                    let kkt_ok = if parsed.is_parsed { 15u8 } else { 0u8 };
                                    marking_results.push(MarkingCodeValidationItem {
                                        name: reg.name.clone(),
                                        bar_code: raw.to_string(),
                                        try_bar_code: parsed.try_bar_code.clone(),
                                        cis: parsed.cis.clone(),
                                        industry_props: gc.industry_props.clone(),
                                        validation_pr: None,
                                        validation_kkt: Some(ValidationKktResult {
                                            validation_result: kkt_ok,
                                            decryption_result: if parsed.is_parsed {
                                                "Проверка КМ в ФН пройдена [M+]".to_string()
                                            } else {
                                                format!("Ошибка формата КМ: {}", parsed.errors)
                                            },
                                        }),
                                    });
                                }
                            }
                            stored_items.push(StoredCheckItem {
                                name: reg.name.clone(),
                                quantity: reg.quantity,
                                amount: reg.amount,
                                tax: reg.tax.unwrap_or(-1),
                                good_code_data: gc_str,
                                distance_sale: reg.distance_sale.unwrap_or(false),
                                digital_currency: reg.digital_currency.unwrap_or(false),
                            });
                        }
                    }
                }

                let cash = request.cash.unwrap_or(0.0);
                let elec = request.electronic_payment.unwrap_or(0.0);
                let adv = request.advance_payment.unwrap_or(0.0);
                let cred = request.credit.unwrap_or(0.0);
                let prov = request.cash_provision.unwrap_or(0.0);
                let paid_total = cash + elec + adv + cred + prov;
                // PAY-02: цифровой рубль — часть безналичной оплаты (тег 1081), как в ФН.
                let digital = request.digital_ruble.unwrap_or(0.0);
                if digital > elec + 0.009 {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        format!(
                            "Оплата цифровыми рублями ({digital:.2}) превышает сумму безналичной оплаты ({elec:.2}, тег 1081)"
                        ),
                    ));
                }

                if let Some(problem) = non_cash_details_problem(request) {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        problem,
                    ));
                }

                if items_total > 0.0 && paid_total + 0.009 < items_total {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        format!(
                            "Сумма оплаты ({paid_total:.2}) меньше суммы чека ({items_total:.2})"
                        ),
                    ));
                }

                let effective_sum = if items_total > 0.0 {
                    items_total
                } else {
                    paid_total
                };
                self.session_check_number += 1;
                let (fd, fpd) = self.next_fd();

                if type_check == 0 || type_check == 2 {
                    self.sell_count += 1;
                    self.sell_sum += effective_sum;
                    self.sell_cash += cash;
                    self.sell_elec += elec;
                    self.info.balance_cash += cash;
                } else if type_check == 1 || type_check == 3 {
                    self.return_count += 1;
                    self.return_sum += effective_sum;
                    self.info.balance_cash = (self.info.balance_cash - cash).max(0.0);
                }

                let qr = self.build_qr(fd, &fpd, effective_sum, type_check);
                let stored = StoredCheck {
                    fiscal_number: fd,
                    fiscal_sign: fpd,
                    date_time: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
                    type_check,
                    amount: effective_sum,
                    cash,
                    electronic_payment: elec,
                    advance_payment: adv,
                    credit: cred,
                    cash_provision: prov,
                    cashier_name: request.cashier_name.clone().unwrap_or_default(),
                    items: stored_items,
                    digital_ruble: request.digital_ruble.unwrap_or(0.0),
                    non_cash_payments: request.non_cash_payments.clone().unwrap_or_default(),
                    tax_variant: openkkm_core::requirements_2027::ausn(
                        request.tax_variant.as_deref(),
                    )
                    .map(str::to_string),
                };
                self.checks.insert(fd, stored);

                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.check_number = Some(fd);
                resp.session_number = Some(self.session_number);
                resp.session_check_number = Some(self.session_check_number);
                resp.qr_code = Some(qr.clone());
                resp.url = Some(format!("{}?{qr}", self.info.url_ofd));
                resp.cash = Some(cash);
                resp.electronic_payment = Some(elec);
                resp.advance_payment = Some(adv);
                resp.credit = Some(cred);
                resp.cash_provision = Some(prov);
                resp.digital_ruble = request.digital_ruble.filter(|v| *v > 0.0);
                if !marking_results.is_empty() {
                    resp.marking_code_validation = Some(marking_results);
                }
                Ok(resp)
            }
            "GetDataCheck" => {
                let target_fd = match request.fiscal_number.unwrap_or(0) {
                    0 => self.fiscal_doc_number,
                    n => n,
                };
                if let Some(chk) = self.checks.get(&target_fd) {
                    let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                    resp.check_number = Some(chk.fiscal_number);
                    resp.check = Some(chk.clone());
                    let qr = self.build_qr(
                        chk.fiscal_number,
                        &chk.fiscal_sign,
                        chk.amount,
                        chk.type_check,
                    );
                    resp.qr_code = Some(qr.clone());
                    resp.url = Some(format!("{}?{qr}", self.info.url_ofd));
                    Ok(resp)
                } else {
                    Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::NotFound,
                        format!("Чек с ФД №{target_fd} не найден в архиве эмулятора"),
                    ))
                }
            }
            "GetCounters" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.counters = Some(vec![
                    CounterEntry {
                        counters_type: "Shift".to_string(),
                        receipt_type: "Sell".to_string(),
                        count: self.sell_count,
                        sum: self.sell_sum,
                        cash: self.sell_cash,
                        electronic_payment: self.sell_elec,
                        ..Default::default()
                    },
                    CounterEntry {
                        counters_type: "Shift".to_string(),
                        receipt_type: "ReturnSell".to_string(),
                        count: self.return_count,
                        sum: self.return_sum,
                        ..Default::default()
                    },
                ]);
                Ok(resp)
            }
            "KkmRegOfd" => {
                if let Some(ref reg) = request.reg_kkm_ofd {
                    if let Some(ref org) = reg.name_organization {
                        self.info.name_organization = org.clone();
                    }
                    if let Some(ref inn) = reg.inn_organization {
                        self.info.inn_organization = inn.clone();
                    }
                    if let Some(ref addr) = reg.address_settle {
                        self.info.address_settle = addr.clone();
                    }
                    if let Some(ref ofd) = reg.name_ofd {
                        self.info.name_ofd = ofd.clone();
                    }
                }
                let (fd, _) = self.next_fd();
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.check_number = Some(fd);
                Ok(resp)
            }
            "DoAdditionalAction" => Ok(CommandResponse::ok(&request.command, id_cmd, num)),
            other => Err(OpenKkmError::UnsupportedCommand(format!(
                "Эмулятор ККТ не поддерживает команду {other}"
            ))),
        }
    }

    fn list_item(&self, active: bool) -> UnitListItem {
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: self.info.firmware_version.clone(),
            ip: String::new(),
            port: "virtual".to_string(),
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            kkt_number: self.info.kkt_number.clone(),
            inn: self.info.inn_organization.clone(),
            inn_kkm: self.info.inn_organization.clone(),
            reg_number: self.info.reg_number.clone(),
            fn_number: self.info.fn_number.clone(),
            inn_ofd: self.info.inn_ofd.clone(),
            name_organization: self.info.name_organization.clone(),
            address_settle: self.info.address_settle.clone(),
            tax_variant: self.info.tax_variant.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            bso_mode: self.info.bso_mode,
            service_mode: self.info.service_mode,
            ofd_error: self.info.ofd_error.clone(),
            ofd_num_error_doc: self.info.ofd_num_error_doc,
            ofd_date_error_doc: self.info.ofd_date_error_doc.clone(),
            fn_date_end: self.info.fn_date_end.clone(),
            fn_mem_overflowl: self.info.fn_mem_overflowl,
            fn_is_fiscal: self.info.fn_is_fiscal,
            paper_over: self.info.paper_over,
            ffd_version: self.info.ffd_version.clone(),
            ffd_version_fn: self.info.ffd_version_fn.clone(),
            ffd_version_kkt: self.info.ffd_version_kkt.clone(),
            is_register_check: true,
        }
    }

    async fn reset_connection(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::api::{CheckString, NonCashPaymentDetail, RegisterItem};
    use openkkm_core::config::{DeviceKind, TransportConfig};

    fn driver() -> KktEmulatorDriver {
        KktEmulatorDriver::new(DeviceConfig {
            num_device: 1,
            id_device: "emu-kkt".into(),
            name: "Эмулятор ККТ".into(),
            kind: DeviceKind::KktEmulator,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: None,
            dreamkas: None,
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
            atol_online: None,
        })
    }

    fn check(electronic: f64, digital: f64) -> CommandRequest {
        CommandRequest {
            command: "RegisterCheck".into(),
            num_device: 1,
            type_check: Some(0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Хлеб".into(),
                    quantity: 1.0,
                    price: 300.0,
                    amount: 300.0,
                    tax: Some(-1),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            cash: Some(300.0 - electronic),
            electronic_payment: Some(electronic),
            digital_ruble: Some(digital),
            non_cash_payments: Some(vec![NonCashPaymentDetail {
                sum: digital,
                method: openkkm_core::digital_ruble::NON_CASH_METHOD_DIGITAL_RUBLE,
                id: Some("DR-77".into()),
                additional_info: None,
            }]),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn digital_ruble_is_recorded_in_check_archive() -> Result<()> {
        let mut drv = driver();
        let resp = drv.execute(&check(200.0, 200.0)).await?;
        assert_eq!(resp.status, ExecuteStatus::Ok, "{:?}", resp.error);
        assert_eq!(resp.electronic_payment, Some(200.0));
        assert_eq!(resp.digital_ruble, Some(200.0));
        let fd = resp.check_number.unwrap_or_default();

        let stored = drv
            .execute(&CommandRequest {
                command: "GetDataCheck".into(),
                fiscal_number: Some(fd),
                ..Default::default()
            })
            .await?;
        let chk = stored
            .check
            .ok_or_else(|| OpenKkmError::Internal("нет чека".into()))?;
        assert_eq!(chk.digital_ruble, 200.0);
        assert_eq!(chk.cash, 100.0);
        assert_eq!(chk.non_cash_payments.len(), 1);
        assert_eq!(chk.non_cash_payments[0].method, 3);
        assert_eq!(chk.non_cash_payments[0].id.as_deref(), Some("DR-77"));
        Ok(())
    }

    // STD-06: эмулятор принимает реквизиты 2027 года и возвращает их в GetDataCheck.
    #[tokio::test]
    async fn requirements_2027_are_recorded_in_check_archive() -> Result<()> {
        let mut drv = driver();
        let mut req = check(200.0, 200.0);
        req.tax_variant = Some("AUSN_INCOME".into());
        for item in req
            .check_strings
            .iter_mut()
            .flatten()
            .filter_map(|l| l.register.as_mut())
        {
            item.distance_sale = Some(true);
            item.digital_currency = Some(true);
        }
        let resp = drv.execute(&req).await?;
        assert_eq!(resp.status, ExecuteStatus::Ok, "{:?}", resp.error);
        let stored = drv
            .execute(&CommandRequest {
                command: "GetDataCheck".into(),
                fiscal_number: resp.check_number,
                ..Default::default()
            })
            .await?;
        let chk = stored
            .check
            .ok_or_else(|| OpenKkmError::Internal("нет чека".into()))?;
        assert_eq!(chk.tax_variant.as_deref(), Some("ausn_income"));
        assert!(chk.items[0].distance_sale && chk.items[0].digital_currency);
        Ok(())
    }

    // Ревью п.4/п.5: эмулятор, как ФН, не принимает 1235 без 1237 и неполный тег 1234 —
    // и при проверке до оплаты (validate_check), и при пробитии.
    #[tokio::test]
    async fn incomplete_tag_1234_or_missing_1237_is_rejected() -> Result<()> {
        let mut drv = driver();
        // Карта 100 + цифровой рубль 200, сведения только о цифровом рубле.
        let incomplete = check(300.0, 200.0);
        assert!(drv.validate_check(&incomplete).is_err());
        let resp = drv.execute(&incomplete).await?;
        assert_eq!(resp.status, ExecuteStatus::Error);
        assert!(resp.error.contains("тег 1081"), "{}", resp.error);

        let mut no_id = check(300.0, 200.0);
        if let Some(list) = no_id.non_cash_payments.as_mut() {
            list.push(NonCashPaymentDetail {
                sum: 100.0,
                method: 1,
                id: None,
                additional_info: None,
            });
        }
        assert!(drv.validate_check(&no_id).is_err());
        let resp = drv.execute(&no_id).await?;
        assert!(resp.error.contains("1237"), "{}", resp.error);

        if let Some(card) = no_id.non_cash_payments.as_mut().and_then(|l| l.get_mut(1)) {
            card.id = Some("RRN-1".into());
        }
        assert!(drv.validate_check(&no_id).is_ok());
        let resp = drv.execute(&no_id).await?;
        assert_eq!(resp.status, ExecuteStatus::Ok, "{}", resp.error);
        Ok(())
    }

    #[tokio::test]
    async fn digital_ruble_above_tag_1081_is_rejected() -> Result<()> {
        let mut drv = driver();
        let resp = drv.execute(&check(100.0, 150.0)).await?;
        assert_eq!(resp.status, ExecuteStatus::Error);
        assert!(resp.error.contains("тег 1081"), "{}", resp.error);
        Ok(())
    }
}
