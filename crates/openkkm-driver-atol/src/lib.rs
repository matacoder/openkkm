pub mod dto10;
pub mod protocol;

use async_trait::async_trait;
use chrono::{Local, Utc};
use dto10::AtolDto10Session;
use openkkm_core::api::{
    AgentData, CommandRequest, CommandResponse, CounterEntry, ExecuteStatus, KktInfo,
    MarkingCodeValidationItem, PurveyorData, RegisterItem, UnitListItem, ValidationKktResult,
};
use openkkm_core::config::{AtolDeviceSettings, DeviceConfig};
use openkkm_core::driver::DeviceDriver;
use openkkm_core::marking::parse_marking_code;
use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

enum AtolBackend {
    /// Isolated ATOL Driver v10 (`fptr10.dll` / `libfptr10.so`) running on a timeout-guarded blocking thread.
    Dto10(Arc<Mutex<AtolDto10Session>>),
    /// Direct pure-Rust Atol Protocol v5 framing over `ByteTransport` (COM/TCP/Mock).
    Native(Box<dyn ByteTransport>),
}

/// ATOL Platform 5.0 driver supporting both isolated dynamic `fptr10` (for full USB-HID/CDC/COM/TCP
/// real-hardware compatibility on ATOL 55Ф / 22Ф / 30Ф / 77Ф / Sigma) and pure-Rust Protocol v5
/// framing for direct transports and fault-injection tests.
pub struct Atol5Driver {
    config: DeviceConfig,
    settings: AtolDeviceSettings,
    backend: AtolBackend,
    next_tid: u8,
    cached_info: KktInfo,
}

impl Atol5Driver {
    /// Create a driver backed by an explicit `ByteTransport` (used for pure-Rust protocol & mock tests).
    pub fn new(config: DeviceConfig, transport: Box<dyn ByteTransport>) -> Self {
        let settings = config.atol.clone().unwrap_or_default();
        let cached_info = Self::initial_info(&settings);
        Self {
            config,
            settings,
            backend: AtolBackend::Native(transport),
            next_tid: 1,
            cached_info,
        }
    }

    /// Create a driver automatically preferring dynamic `fptr10.dll` / `libfptr10.so` when installed
    /// on the host OS, with automatic fallback to pure-Rust transport.
    pub fn auto(config: DeviceConfig) -> Result<Self> {
        let settings = config.atol.clone().unwrap_or_default();
        if let Some(session) = AtolDto10Session::try_create(
            config.transport.clone(),
            settings.dto10_library_path.as_deref(),
        ) {
            let cached_info = Self::initial_info(&settings);
            return Ok(Self {
                config,
                settings,
                backend: AtolBackend::Dto10(Arc::new(Mutex::new(session))),
                next_tid: 1,
                cached_info,
            });
        }
        let transport = openkkm_transport::build_transport(&config.transport)?;
        Ok(Self::new(config, transport))
    }

    fn initial_info(settings: &AtolDeviceSettings) -> KktInfo {
        KktInfo {
            ffd_version: settings.ffd_version.clone(),
            ffd_version_fn: settings.ffd_version.clone(),
            ffd_version_kkt: settings.ffd_version.clone(),
            tax_variant: settings.default_tax_variant.clone(),
            session_state: 1,
            firmware_version: "5.x".to_string(),
            ..Default::default()
        }
    }

    async fn run_json_task(&mut self, task: &Value, total_timeout: Duration) -> Result<Value> {
        let close_after = self.settings.close_port_after_command;
        match &mut self.backend {
            AtolBackend::Dto10(session_arc) => {
                let sess = Arc::clone(session_arc);
                let task_owned = task.clone();
                let join = tokio::task::spawn_blocking(move || {
                    let guard = sess.lock().map_err(|_| {
                        OpenKkmError::Internal("ATOL DTO10 mutex poisoned".to_string())
                    })?;
                    let res = guard.process_json(&task_owned);
                    if close_after || res.is_err() {
                        guard.close();
                    }
                    res
                });
                match tokio::time::timeout(total_timeout, join).await {
                    Ok(Ok(res)) => res,
                    Ok(Err(e)) => Err(OpenKkmError::Internal(format!(
                        "ATOL DTO10 worker join error: {e}"
                    ))),
                    Err(_) => Err(OpenKkmError::Timeout {
                        timeout_ms: total_timeout.as_millis() as u64,
                        context: "Тайм-аут выполнения JSON-задания ATOL DTO10".to_string(),
                    }),
                }
            }
            AtolBackend::Native(transport) => {
                transport.ensure_connected(3).await?;
                let tid = self.next_tid;
                self.next_tid = if self.next_tid >= 0xDF { 1 } else { self.next_tid + 1 };
                let payload = serde_json::to_vec(task).map_err(|e| {
                    OpenKkmError::Internal(format!("Ошибка сериализации JSON-задания АТОЛ: {e}"))
                })?;
                let io_timeout = Duration::from_secs(5);

                let result_bytes = match protocol::execute_task_buffer(
                    transport.as_mut(),
                    tid,
                    &payload,
                    io_timeout,
                    total_timeout,
                )
                .await
                {
                    Ok(b) => b,
                    Err(e) => {
                        if e.is_retryable_transport() {
                            transport.disconnect().await;
                        }
                        return Err(e);
                    }
                };

                if close_after {
                    transport.disconnect().await;
                }

                let parsed: Value = serde_json::from_slice(&result_bytes).map_err(|e| {
                    OpenKkmError::Protocol {
                        protocol: "Atol5".to_string(),
                        message: format!("Невалидный JSON-ответ от ККТ АТОЛ: {e}"),
                    }
                })?;

                if let Some(err_code) = parsed.get("errorCode").and_then(Value::as_i64) {
                    if err_code != 0 {
                        let desc = parsed
                            .get("errorDescription")
                            .and_then(Value::as_str)
                            .unwrap_or("Неизвестная ошибка ККТ АТОЛ");
                        return Err(OpenKkmError::FiscalDevice {
                            code: err_code as i32,
                            message: desc.to_string(),
                        });
                    }
                }
                Ok(parsed)
            }
        }
    }

    fn build_tax_type(tax: Option<i32>) -> &'static str {
        match tax.unwrap_or(-1) {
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
            _ => "none",
        }
    }

    fn build_taxation_type(tax_variant: Option<&str>) -> Option<&'static str> {
        match tax_variant.unwrap_or("").trim() {
            "0" => Some("osn"),
            "1" => Some("usnIncome"),
            "2" => Some("usnIncomeOutcome"),
            "3" => Some("envd"),
            "4" => Some("esn"),
            "5" => Some("patent"),
            _ => None,
        }
    }

    fn build_receipt_type(type_check: i32) -> &'static str {
        match type_check {
            0 => "sell",
            1 => "sellReturn",
            2 => "sellCorrection",
            3 => "sellReturnCorrection",
            10 => "buy",
            11 => "buyReturn",
            12 => "buyCorrection",
            13 => "buyReturnCorrection",
            _ => "sell",
        }
    }

    fn build_payment_method(code: Option<u8>) -> &'static str {
        match code.unwrap_or(4) {
            1 => "fullPrepayment",
            2 => "prepayment",
            3 => "advance",
            4 => "fullPayment",
            5 => "partialPayment",
            6 => "credit",
            7 => "creditPayment",
            _ => "fullPayment",
        }
    }

    fn build_payment_object(code: Option<u8>) -> &'static str {
        match code.unwrap_or(1) {
            1 => "commodity",
            2 => "excise",
            3 => "job",
            4 => "service",
            10 => "payment",
            11 => "agentCommission",
            12 => "composite",
            13 => "another",
            33 => "commodityWithMarking",
            _ => "commodity",
        }
    }

    fn build_agent_type(sign: i32) -> &'static str {
        match sign {
            0 => "bankPayingAgent",
            1 => "bankPayingSubagent",
            2 => "payingAgent",
            3 => "payingSubagent",
            4 => "attorney",
            5 => "commissionAgent",
            _ => "another",
        }
    }

    fn build_agent_info(
        agent_sign: Option<i32>,
        agent_data: Option<&AgentData>,
    ) -> Option<Value> {
        if agent_sign.is_none() && agent_data.is_none() {
            return None;
        }
        let mut obj = serde_json::Map::new();
        if let Some(sign) = agent_sign {
            obj.insert("agents".to_string(), json!([Self::build_agent_type(sign)]));
        }
        if let Some(ad) = agent_data {
            let mut paying = serde_json::Map::new();
            if let Some(ref op) = ad.paying_agent_operation.as_deref().filter(|s| !s.is_empty()) {
                paying.insert("operation".to_string(), json!(op));
            }
            if let Some(ref ph) = ad.paying_agent_phone.as_deref().filter(|s| !s.is_empty()) {
                paying.insert("phones".to_string(), json!([ph]));
            }
            if !paying.is_empty() {
                obj.insert("payingAgent".to_string(), Value::Object(paying));
            }
            if let Some(ref ph) = ad
                .receive_payments_operator_phone
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                obj.insert(
                    "receivePaymentsOperator".to_string(),
                    json!({ "phones": [ph] }),
                );
            }
            let mut mto = serde_json::Map::new();
            if let Some(ref ph) = ad
                .money_transfer_operator_phone
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                mto.insert("phones".to_string(), json!([ph]));
            }
            if let Some(ref n) = ad
                .money_transfer_operator_name
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                mto.insert("name".to_string(), json!(n));
            }
            if let Some(ref a) = ad
                .money_transfer_operator_address
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                mto.insert("address".to_string(), json!(a));
            }
            if let Some(ref v) = ad
                .money_transfer_operator_vatin
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                mto.insert("vatin".to_string(), json!(v));
            }
            if !mto.is_empty() {
                obj.insert("moneyTransferOperator".to_string(), Value::Object(mto));
            }
        }
        if obj.is_empty() {
            None
        } else {
            Some(Value::Object(obj))
        }
    }

    fn build_supplier_info(purveyor: Option<&PurveyorData>) -> Option<Value> {
        let p = purveyor?;
        let mut obj = serde_json::Map::new();
        if let Some(ref ph) = p.purveyor_phone.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("phones".to_string(), json!([ph]));
        }
        if let Some(ref name) = p.purveyor_name.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("name".to_string(), json!(name));
        }
        if let Some(ref vatin) = p.purveyor_vatin.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("vatin".to_string(), json!(vatin));
        }
        if obj.is_empty() {
            None
        } else {
            Some(Value::Object(obj))
        }
    }

    fn build_measurement_unit(code: Option<u8>, text: Option<&str>) -> &'static str {
        if let Some(c) = code {
            return match c {
                0 => "piece",
                10 => "gram",
                11 => "kilogram",
                12 => "ton",
                20 => "centimeter",
                21 => "decimeter",
                22 => "meter",
                30 => "squareCentimeter",
                31 => "squareDecimeter",
                32 => "squareMeter",
                40 => "milliliter",
                41 => "liter",
                42 => "cubicMeter",
                50 => "kilowattHour",
                51 => "gkal",
                70 => "day",
                71 => "hour",
                72 => "minute",
                73 => "second",
                80 => "kilobyte",
                81 => "megabyte",
                82 => "gigabyte",
                83 => "terabyte",
                255 => "other",
                _ => "piece",
            };
        }
        if let Some(raw) = text {
            let s = raw.trim().to_ascii_lowercase();
            return match s.as_str() {
                "г" | "гр" | "gram" => "gram",
                "кг" | "kg" | "kilogram" => "kilogram",
                "т" | "ton" => "ton",
                "см" | "cm" | "centimeter" => "centimeter",
                "дм" | "dm" | "decimeter" => "decimeter",
                "м" | "m" | "meter" => "meter",
                "мл" | "ml" | "milliliter" => "milliliter",
                "л" | "l" | "liter" => "liter",
                "час" | "ч" | "hour" => "hour",
                "мин" | "minute" => "minute",
                "дн" | "сут" | "day" => "day",
                _ => "piece",
            };
        }
        "piece"
    }

    fn build_operator(name: Option<&str>, vatin: Option<&str>) -> Value {
        let mut op = serde_json::Map::new();
        let clean_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Кассир");
        op.insert("name".to_string(), json!(clean_name));
        if let Some(v) = vatin.map(str::trim).filter(|s| !s.is_empty()) {
            op.insert("vatin".to_string(), json!(v));
        }
        Value::Object(op)
    }

    fn build_atol_position(reg: &RegisterItem, type_check: i32) -> (Value, bool) {
        let mut has_marking = false;
        let quantity = if reg.quantity > 0.0 { reg.quantity } else { 1.0 };
        let amount = if reg.amount > 0.0 {
            reg.amount
        } else {
            ((reg.price * quantity) * 100.0).round() / 100.0
        };
        let mut pos = json!({
            "type": "position",
            "name": reg.name,
            "price": reg.price,
            "quantity": quantity,
            "amount": amount,
            "department": reg.department.unwrap_or(1).max(1),
            "tax": { "type": Self::build_tax_type(reg.tax) },
            "paymentMethod": Self::build_payment_method(reg.sign_method_calculation),
            "paymentObject": Self::build_payment_object(reg.sign_calculation_object),
            "measurementUnit": Self::build_measurement_unit(reg.measure_of_quantity, reg.measurement_unit.as_deref()),
        });

        if let Some(ref gc) = reg.good_code_data {
            let b64_imc = if let Some(b64) = gc
                .marking_code_base64
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                Some(b64.trim().to_string())
            } else {
                let raw_bc = gc
                    .try_bar_code
                    .as_deref()
                    .or(gc.bar_code.as_deref())
                    .unwrap_or("");
                if !raw_bc.is_empty() {
                    let parsed = parse_marking_code(raw_bc);
                    let imc = if !parsed.try_bar_code.is_empty() {
                        parsed.try_bar_code
                    } else {
                        raw_bc.to_string()
                    };
                    Some(base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        imc.as_bytes(),
                    ))
                } else {
                    None
                }
            };

            if let Some(imc_b64) = b64_imc {
                has_marking = true;
                let is_return = matches!(type_check, 1 | 3 | 11 | 13);
                let mu = reg.measure_of_quantity.unwrap_or(0);
                let is_measured = reg.package_quantity.unwrap_or(0) > 0
                    || matches!(mu, 10..=12 | 20..=22 | 40..=42 | 70..=73);
                let estimated_status = match (is_return, is_measured) {
                    (false, false) => "itemPieceSold",
                    (false, true) => "itemDryForSale",
                    (true, false) => "itemPieceReturn",
                    (true, true) => "itemDryReturn",
                };
                pos["imcParams"] = json!({
                    "imcType": "auto",
                    "imc": imc_b64,
                    "itemEstimatedStatus": estimated_status,
                    "imcModeProcessing": 0,
                });
            }
            // FFD 1.2 Permit Mode sectoral attributes (tag 1260: 1262/1263/1264/1265)
            if let Some(ref ind_attr) = gc
                .industry_props
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                pos["industryInfo"] = json!([{
                    "foivId": gc.props1262.as_deref().filter(|s| !s.is_empty()).unwrap_or("030"),
                    "date": gc.props1263.as_deref().filter(|s| !s.is_empty()).unwrap_or("21.11.2023"),
                    "number": gc.props1264.as_deref().filter(|s| !s.is_empty()).unwrap_or("1944"),
                    "industryAttribute": ind_attr,
                }]);
            }
        }

        if let Some(pkg) = reg.package_quantity {
            if pkg > 0 {
                pos["itemUnits"] = json!(reg.measure_of_quantity.unwrap_or(0));
                pos["fractionalQuantity"] = json!({
                    "numerator": reg.quantity.round() as u32,
                    "denominator": pkg,
                });
            }
        }

        if let Some(agent_info) = Self::build_agent_info(reg.agent_sign, reg.agent_data.as_ref()) {
            pos["agentInfo"] = agent_info;
        }
        if let Some(supplier_info) = Self::build_supplier_info(reg.purveyor_data.as_ref()) {
            pos["supplierInfo"] = supplier_info;
        }

        if let Some(ref country) = reg.country_of_origin {
            pos["countryCode"] = json!(country);
        }
        if let Some(ref gtd) = reg.customs_declaration {
            pos["customsDeclaration"] = json!(gtd);
        }
        if let Some(excise) = reg.excise_amount {
            pos["excise"] = json!(excise);
        }
        if let Some(ref extra) = reg.additional_attribute {
            pos["additionalAttribute"] = json!(extra);
        }
        (pos, has_marking)
    }

    /// Compute official RF timezone tag 1011 (`1..=11`, where `2` = Moscow UTC+3)
    /// per FNS Order ЕД-7-20/236@.
    fn resolve_rf_timezone_tag(&self, explicit: Option<u8>) -> u8 {
        if let Some(z) = explicit.or(self.settings.timezone_zone) {
            return z.clamp(1, 11);
        }
        let offset_hours = Local::now().offset().local_minus_utc() / 3600;
        // UTC+2 -> 1, UTC+3 (MSK) -> 2, ..., UTC+12 -> 11
        (offset_hours - 1).clamp(1, 11) as u8
    }

    /// Synthesize FFD 1.2 correction check positions from `SumTax*` fields when a client
    /// submits a correction receipt without explicit `CheckStrings`.
    fn build_correction_fallback_items(req: &CommandRequest) -> Vec<Value> {
        let tax_buckets: &[(Option<f64>, &str, &str)] = &[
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
        for &(maybe_sum, tax_type, label) in tax_buckets {
            if let Some(sum) = maybe_sum.filter(|v| *v > 0.0) {
                out.push(json!({
                    "type": "position",
                    "name": req.correction_description.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(label),
                    "price": sum,
                    "quantity": 1.0,
                    "amount": sum,
                    "department": 1,
                    "tax": { "type": tax_type },
                    "paymentMethod": "fullPayment",
                    "paymentObject": "commodity",
                    "measurementUnit": "piece",
                }));
            }
        }
        out
    }

    fn build_barcode_item(bc: &openkkm_core::api::PrintBarcode) -> Value {
        let bt = bc.barcode_type.to_lowercase();
        let mut item = json!({
            "type": "barcode",
            "barcodeType": bt,
            "barcode": bc.barcode,
        });
        // FNS Order ЕД-7-20/236@ mandates printed QR size >= 20x20 mm (scale >= 5 on 203 dpi tape)
        if bt == "qr" || bt == "qrcode" {
            item["barcodeType"] = json!("qr");
            item["scale"] = json!(5);
            item["alignment"] = json!("center");
        }
        item
    }

    fn build_register_check_task(&self, req: &CommandRequest) -> Value {
        let is_fiscal = req.is_fiscal_check.unwrap_or(true);
        if !is_fiscal {
            let mut items = Vec::new();
            if let Some(ref lines) = req.check_strings {
                for line in lines {
                    if let Some(ref pt) = line.print_text {
                        let mut t = json!({
                            "type": "text",
                            "text": pt.text,
                            "font": pt.font.unwrap_or(0),
                        });
                        if let Some(inten) = pt.intensity {
                            t["doubleWidth"] = json!(inten > 10);
                        }
                        items.push(t);
                    }
                    if let Some(ref bc) = line.bar_code {
                        items.push(Self::build_barcode_item(bc));
                    }
                    if let Some(ref img) = line.print_image {
                        items.push(json!({
                            "type": "pixels",
                            "pixels": img.image,
                        }));
                    }
                    if line.end_page.unwrap_or(false) {
                        items.push(json!({ "type": "cut" }));
                    }
                }
            }
            return json!({
                "type": "nonFiscal",
                "items": items,
            });
        }

        let type_check = req.type_check.unwrap_or(0);
        let mut items = Vec::new();
        let mut any_marking = false;
        if let Some(ref lines) = req.check_strings {
            for line in lines {
                if let Some(ref pt) = line.print_text {
                    items.push(json!({
                        "type": "text",
                        "text": pt.text,
                        "font": pt.font.unwrap_or(0),
                    }));
                }
                if let Some(ref reg) = line.register {
                    let (pos, has_mark) = Self::build_atol_position(reg, type_check);
                    if has_mark {
                        any_marking = true;
                    }
                    items.push(pos);
                }
                if let Some(ref bc) = line.bar_code {
                    items.push(Self::build_barcode_item(bc));
                }
                if let Some(ref img) = line.print_image {
                    items.push(json!({
                        "type": "pixels",
                        "pixels": img.image,
                    }));
                }
            }
        }

        if matches!(type_check, 2 | 3 | 12 | 13) && items.is_empty() {
            items = Self::build_correction_fallback_items(req);
        }

        let mut payments = Vec::new();
        if let Some(v) = req.cash.filter(|v| *v > 0.0) {
            payments.push(json!({ "type": "cash", "sum": v }));
        }
        let elec_sum = req.electronic_payment.filter(|v| *v > 0.0).unwrap_or(0.0)
            + req.cash_less_type1.filter(|v| *v > 0.0).unwrap_or(0.0)
            + req.cash_less_type2.filter(|v| *v > 0.0).unwrap_or(0.0)
            + req.cash_less_type3.filter(|v| *v > 0.0).unwrap_or(0.0);
        if elec_sum > 0.0 {
            let rounded = (elec_sum * 100.0).round() / 100.0;
            payments.push(json!({ "type": "electronically", "sum": rounded }));
        }
        if let Some(v) = req.advance_payment.filter(|v| *v > 0.0) {
            payments.push(json!({ "type": "prepaid", "sum": v }));
        }
        if let Some(v) = req.credit.filter(|v| *v > 0.0) {
            payments.push(json!({ "type": "credit", "sum": v }));
        }
        if let Some(v) = req.cash_provision.filter(|v| *v > 0.0) {
            payments.push(json!({ "type": "other", "sum": v }));
        }

        let mut task = json!({
            "type": Self::build_receipt_type(type_check),
            "electronically": req.not_print.unwrap_or(false),
            "operator": Self::build_operator(req.cashier_name.as_deref(), req.cashier_vatin.as_deref()),
            "items": items,
            "payments": payments,
        });

        if let Some(taxation) = Self::build_taxation_type(req.tax_variant.as_deref()) {
            task["taxationType"] = json!(taxation);
        }
        if any_marking {
            task["validateMarks"] = json!(true);
        }
        // FNS Order ЕД-7-20/236@: Tag 1011 (RF timezone 1..=11) — required for marking notifications
        // and emitted whenever marking is present or TimeZone is explicitly configured.
        if any_marking || req.time_zone.is_some() || self.settings.timezone_zone.is_some() {
            task["timeZone"] = json!(self.resolve_rf_timezone_tag(req.time_zone));
        }
        // FNS Order ЕД-7-20/236@: Tag 2040 (reference fiscal doc number)
        if let Some(fd_ref) = req.fiscal_doc_number_ref.filter(|&n| n > 0) {
            task["fiscalDocumentNumber"] = json!(fd_ref);
        }
        // FNS Order ЕД-7-20/236@: Tag 1234/1235/1082/1236/1237/1238 (detailed non-cash payments)
        if let Some(ref nc_list) = req.non_cash_payments {
            if !nc_list.is_empty() {
                let nc_arr: Vec<Value> = nc_list
                    .iter()
                    .filter(|p| p.sum > 0.0)
                    .map(|p| {
                        let mut entry = json!({
                            "sum": (p.sum * 100.0).round() / 100.0,
                            "method": p.method,
                        });
                        if let Some(id) = p.id.as_deref().filter(|s| !s.trim().is_empty()) {
                            entry["id"] = json!(id.trim());
                        }
                        if let Some(info) =
                            p.additional_info.as_deref().filter(|s| !s.trim().is_empty())
                        {
                            entry["additionalInfo"] = json!(info.trim());
                        }
                        entry
                    })
                    .collect();
                if !nc_arr.is_empty() {
                    task["nonCashPayments"] = Value::Array(nc_arr);
                }
            }
        }
        // Client info (supports both retail email/phone AND B2B client INN + name without email!)
        let has_addr = req
            .client_address
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_info = req
            .client_info
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_inn = req
            .client_inn
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        if has_addr || has_info || has_inn {
            let mut ci = serde_json::Map::new();
            if let Some(addr) = req.client_address.as_deref().filter(|s| !s.trim().is_empty()) {
                ci.insert("emailOrPhone".to_string(), json!(addr.trim()));
            }
            if let Some(name) = req.client_info.as_deref().filter(|s| !s.trim().is_empty()) {
                ci.insert("name".to_string(), json!(name.trim()));
            }
            if let Some(inn) = req.client_inn.as_deref().filter(|s| !s.trim().is_empty()) {
                ci.insert("vatin".to_string(), json!(inn.trim()));
            }
            task["clientInfo"] = Value::Object(ci);
        }
        // Receipt-level settlement place (tag 1187), address (tag 1009), internet flag (tag 1125), sender email (tag 1117)
        if let Some(place) = req.place_market.as_deref().filter(|s| !s.trim().is_empty()) {
            task["paymentsPlace"] = json!(place.trim());
        }
        if let Some(addr) = req.address_settle.as_deref().filter(|s| !s.trim().is_empty()) {
            task["paymentsAddress"] = json!(addr.trim());
        }
        if req.internet_mode == Some(true) {
            task["internet"] = json!(true);
        }
        if let Some(email) = req.sender_email.as_deref().filter(|s| !s.trim().is_empty()) {
            task["senderEmail"] = json!(email.trim());
        }
        // Receipt-level agent & supplier attributes (tags 1057, 1222, 1224, 1226)
        if let Some(agent_info) = Self::build_agent_info(req.agent_sign, req.agent_data.as_ref()) {
            task["agentInfo"] = agent_info;
        }
        if let Some(supplier_info) = Self::build_supplier_info(req.purveyor_data.as_ref()) {
            task["supplierInfo"] = supplier_info;
        }
        if let Some(ref extra) = req.additional_attribute {
            task["additionalAttribute"] = json!(extra);
        }
        if let Some(ref ua) = req.user_attribute {
            task["userAttribute"] = json!({ "name": ua.name, "value": ua.value });
        }
        if matches!(type_check, 2 | 3 | 12 | 13) {
            task["correctionType"] = json!(if req.correction_type.unwrap_or(0) == 1 {
                "instruction"
            } else {
                "self"
            });
            task["correctionBaseDate"] = json!(req.correction_base_date.as_deref().unwrap_or(""));
            task["correctionBaseNumber"] = json!(req.correction_base_number.as_deref().unwrap_or(""));
            if let Some(desc) = req
                .correction_description
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                task["correctionBaseName"] = json!(desc.trim());
            }
        }
        task
    }

    fn format_qr_datetime(raw: &str) -> String {
        // Convert ISO "2026-12-23T22:58:00+03:00" or "2026.12.23 22:58:00" -> FNS QR "20261223T2258"
        let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
        if digits.len() >= 12 {
            format!("{}T{}", &digits[..8], &digits[8..12])
        } else {
            raw.to_string()
        }
    }

    fn apply_fiscal_params(resp: &mut CommandResponse, atol_json: &Value, type_check: Option<i32>) {
        let fp = atol_json.get("fiscalParams").unwrap_or(atol_json);
        if let Some(n) = fp.get("fiscalDocumentNumber").and_then(Value::as_u64) {
            resp.check_number = Some(n);
        }
        if let Some(n) = fp.get("shiftNumber").and_then(Value::as_u64) {
            resp.session_number = Some(n);
        }
        if let Some(n) = fp.get("fiscalReceiptNumber").and_then(Value::as_u64) {
            resp.session_check_number = Some(n);
        }
        if let Some(qr) = fp.get("qr").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            resp.qr_code = Some(qr.to_string());
        } else if let (Some(dt), Some(fn_num), Some(fd), Some(fpd)) = (
            fp.get("fiscalDocumentDateTime").and_then(Value::as_str),
            fp.get("fnNumber").and_then(Value::as_str),
            fp.get("fiscalDocumentNumber").and_then(Value::as_u64),
            fp.get("fiscalDocumentSign").and_then(Value::as_str),
        ) {
            let sum = fp.get("total").and_then(Value::as_f64).unwrap_or(0.0);
            let qr_dt = Self::format_qr_datetime(dt);
            let n_op = match type_check.unwrap_or(0) {
                0 | 2 => 1,
                1 | 3 => 2,
                10 | 12 => 3,
                11 | 13 => 4,
                _ => 1,
            };
            resp.qr_code = Some(format!(
                "t={qr_dt}&s={sum:.2}&fn={fn_num}&i={fd}&fp={fpd}&n={n_op}"
            ));
        }
    }
}

#[async_trait]
impl DeviceDriver for Atol5Driver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        let status = self
            .run_json_task(&json!({ "type": "getDeviceStatus" }), Duration::from_secs(10))
            .await?;
        let root = status.get("deviceInfo").unwrap_or(&status);
        if let Some(sn) = root
            .get("serial")
            .or_else(|| root.get("serialNumber"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.cached_info.kkt_number = sn.to_string();
        }
        if let Some(fn_num) = root
            .get("fnNumber")
            .or_else(|| status.get("fnNumber"))
            .and_then(Value::as_str)
        {
            self.cached_info.fn_number = fn_num.to_string();
            self.cached_info.fn_is_fiscal = !fn_num.is_empty();
        }
        if let Some(inn) = root.get("inn").and_then(Value::as_str) {
            self.cached_info.inn_organization = inn.to_string();
        }
        if let Some(reg) = root.get("registrationNumber").and_then(Value::as_str) {
            self.cached_info.reg_number = reg.to_string();
        }
        if let Some(fw) = root
            .get("firmwareVersion")
            .or_else(|| root.get("configurationVersion"))
            .and_then(Value::as_str)
        {
            self.cached_info.firmware_version = fw.to_string();
        }
        let status_obj = status
            .get("deviceStatus")
            .or_else(|| status.get("status"))
            .unwrap_or(&status);
        if let Some(paper) = status_obj
            .get("paperPresent")
            .or_else(|| status.get("paperPresent"))
            .and_then(Value::as_bool)
        {
            self.cached_info.paper_over = !paper;
        }
        if let Some(shift) = status_obj
            .get("shiftState")
            .or_else(|| status.get("shiftState"))
            .and_then(Value::as_str)
        {
            self.cached_info.session_state = match shift {
                "opened" => 2,
                "expired" => 3,
                _ => 1,
            };
        }

        // In DTO10 mode:
        // 1) Populate static registration/device/FN requisites once until filled (serial, INN, RegNumber, FN).
        // 2) Always refresh dynamic shift & OFD state so GetDataKKT/List reflect live changes.
        if matches!(self.backend, AtolBackend::Dto10(_)) {
            if self.cached_info.kkt_number.is_empty()
                || self.cached_info.inn_organization.is_empty()
                || self.cached_info.reg_number.is_empty()
                || self.cached_info.fn_number.is_empty()
            {
                if let Ok(info) = self
                    .run_json_task(&json!({ "type": "getDeviceInfo" }), Duration::from_secs(5))
                    .await
                {
                    let d = info.get("deviceInfo").unwrap_or(&info);
                    if let Some(sn) = d
                        .get("serial")
                        .or_else(|| d.get("serialNumber"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.cached_info.kkt_number = sn.trim().to_string();
                    }
                    if let Some(fw) = d
                        .get("configurationVersion")
                        .or_else(|| d.get("firmwareVersion"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.cached_info.firmware_version = fw.trim().to_string();
                    }
                }
                if let Ok(reg) = self
                    .run_json_task(&json!({ "type": "getRegistrationInfo" }), Duration::from_secs(5))
                    .await
                {
                    let root = reg
                        .get("registrationInfo")
                        .or_else(|| reg.get("payload"))
                        .unwrap_or(&reg);
                    if let Some(org) = root.get("organization") {
                        if let Some(v) = org
                            .get("vatin")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.inn_organization = v.trim().to_string();
                        }
                        if let Some(n) = org
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.name_organization = n.trim().to_string();
                        }
                        if let Some(a) = org
                            .get("address")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.address_settle = a.trim().to_string();
                        }
                    } else if let Some(v) = root
                        .get("vatin")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.cached_info.inn_organization = v.trim().to_string();
                    }
                    if let Some(dev) = root.get("device") {
                        if let Some(rn) = dev
                            .get("registrationNumber")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.reg_number = rn.trim().to_string();
                        }
                        if let Some(ffd) = dev
                            .get("ffdVersion")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.ffd_version = ffd.trim().to_string();
                            self.cached_info.ffd_version_kkt = ffd.trim().to_string();
                        }
                    } else if let Some(rn) = root
                        .get("registrationNumber")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.cached_info.reg_number = rn.trim().to_string();
                    }
                    if let Some(ofd) = root.get("ofd") {
                        if let Some(v) = ofd
                            .get("vatin")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            self.cached_info.inn_ofd = v.trim().to_string();
                        }
                    }
                }
                if let Ok(fn_info) = self
                    .run_json_task(&json!({ "type": "getFnInfo" }), Duration::from_secs(5))
                    .await
                {
                    let f = fn_info.get("fnInfo").unwrap_or(&fn_info);
                    if let Some(fn_num) = f
                        .get("serial")
                        .or_else(|| f.get("fnNumber"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.cached_info.fn_number = fn_num.trim().to_string();
                        self.cached_info.fn_is_fiscal = true;
                    }
                    if let Some(end) = f.get("validityDate").and_then(Value::as_str) {
                        self.cached_info.fn_date_end = end.to_string();
                    }
                }
            }
            if let Ok(sh) = self
                .run_json_task(&json!({ "type": "getShiftStatus" }), Duration::from_secs(5))
                .await
            {
                let s = sh.get("shiftStatus").unwrap_or(&sh);
                if let Some(state) = s.get("state").and_then(Value::as_str) {
                    self.cached_info.session_state = match state {
                        "opened" => 2,
                        "expired" => 3,
                        _ => 1,
                    };
                }
            }
            if let Ok(ofd) = self
                .run_json_task(&json!({ "type": "ofdExchangeStatus" }), Duration::from_secs(5))
                .await
            {
                let st = ofd.get("status").unwrap_or(&ofd);
                if let Some(cnt) = st.get("notSentCount").and_then(Value::as_u64) {
                    self.cached_info.ofd_num_error_doc = cnt;
                }
                if let Some(dt) = st.get("notSentFirstDocDateTime").and_then(Value::as_str) {
                    self.cached_info.ofd_date_error_doc = dt.to_string();
                }
                if let Some(err) = ofd
                    .get("errors")
                    .and_then(|e| e.get("ofd"))
                    .and_then(|o| o.get("description"))
                    .and_then(Value::as_str)
                {
                    if !err.is_empty() && err != "Ошибок нет" {
                        self.cached_info.ofd_error = err.to_string();
                    }
                }
            }
        }
        Ok(())
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;
        let timeout = Duration::from_secs(request.timeout.unwrap_or(60).max(5));

        match request.command.as_str() {
            "DeviceTest" | "GetDataKKT" => {
                self.init().await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.line_length = Some(self.settings.line_length);
                resp.info = Some(self.cached_info.clone());
                Ok(resp)
            }
            "GetLineLength" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.line_length = Some(self.settings.line_length);
                Ok(resp)
            }
            "OpenShift" => {
                let task = json!({
                    "type": "openShift",
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                });
                let out = self.run_json_task(&task, timeout).await?;
                self.cached_info.session_state = 2;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "CloseShift" => {
                let task = json!({
                    "type": "closeShift",
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                });
                let out = self.run_json_task(&task, timeout).await?;
                self.cached_info.session_state = 1;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "XReport" | "ReportX" => {
                let out = self
                    .run_json_task(&json!({ "type": "reportX" }), timeout)
                    .await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "OfdReport" => {
                let out = self
                    .run_json_task(&json!({ "type": "reportOfdExchangeStatus" }), timeout)
                    .await?;
                if let Ok(ofd) = self
                    .run_json_task(&json!({ "type": "ofdExchangeStatus" }), Duration::from_secs(5))
                    .await
                {
                    let st = ofd.get("status").unwrap_or(&ofd);
                    if let Some(cnt) = st.get("notSentCount").and_then(Value::as_u64) {
                        self.cached_info.ofd_num_error_doc = cnt;
                    }
                    if let Some(dt) = st.get("notSentFirstDocDateTime").and_then(Value::as_str) {
                        self.cached_info.ofd_date_error_doc = dt.to_string();
                    }
                }
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                resp.info = Some(self.cached_info.clone());
                Ok(resp)
            }
            "OpenCashDrawer" | "PrintOpenCashDrawer" => {
                let _ = self
                    .run_json_task(&json!({ "type": "openCashDrawer" }), timeout)
                    .await?;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "DepositingCash" => {
                let task = json!({
                    "type": "cashIn",
                    "cashSum": request.amount.unwrap_or(0.0),
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                });
                let out = self.run_json_task(&task, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "PaymentCash" => {
                let task = json!({
                    "type": "cashOut",
                    "cashSum": request.amount.unwrap_or(0.0),
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                });
                let out = self.run_json_task(&task, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "RegisterCheck" | "PrintDocument" => {
                if request
                    .cancel_opened_check
                    .unwrap_or(self.settings.auto_cancel_opened_check)
                {
                    // Best-effort abort any stale opened document before opening a new one
                    let _ = self
                        .run_json_task(&json!({ "type": "cancelDocument" }), Duration::from_secs(5))
                        .await;
                }
                let task = self.build_register_check_task(request);
                let out = match self.run_json_task(&task, timeout).await {
                    Ok(v) => v,
                    Err(OpenKkmError::FiscalDevice { code, ref message })
                        if request.is_fiscal_check.unwrap_or(true)
                            && self.settings.auto_open_shift
                            && (code == 68
                                || message.to_lowercase().contains("смена закрыта")
                                || message.to_lowercase().contains("смена не открыта")) =>
                    {
                        tracing::info!(
                            "ATOL shift is closed — auto-opening shift before RegisterCheck"
                        );
                        let open_task = json!({
                            "type": "openShift",
                            "operator": Self::build_operator(request.cashier_name.as_deref(), request.cashier_vatin.as_deref()),
                        });
                        let _ = self.run_json_task(&open_task, timeout).await?;
                        self.cached_info.session_state = 2;
                        self.run_json_task(&task, timeout).await?
                    }
                    Err(e) => return Err(e),
                };
                // Print extra non-fiscal copies if NumberCopies > 1
                let copies = request.number_copies.unwrap_or(1);
                if copies > 1 && !request.is_fiscal_check.unwrap_or(true) {
                    for _ in 1..copies.min(5) {
                        let _ = self.run_json_task(&task, timeout).await;
                    }
                }
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                resp.cash = request.cash;
                resp.electronic_payment = request.electronic_payment;
                resp.advance_payment = request.advance_payment;
                resp.credit = request.credit;
                resp.cash_provision = request.cash_provision;

                // Collect FFD 1.2 marking validation results if returned by KKT
                if let Some(arr) = out.get("validateMarks").and_then(Value::as_array) {
                    let mut list = Vec::with_capacity(arr.len());
                    for item in arr {
                        let code = item.get("code").and_then(Value::as_str).unwrap_or("");
                        let raw_opt = item
                            .get("itemInfoCheckResult")
                            .and_then(|v| v.get("raw"))
                            .and_then(Value::as_u64)
                            .and_then(|v| u8::try_from(v).ok());
                        let (res_val, desc) = match raw_opt {
                            Some(15) => (15, "Проверка КМ в ФН пройдена [M+]".to_string()),
                            Some(v) => (v, format!("Код результата проверки ФН: {v}")),
                            None => (0, "Результат проверки КМ в ФН не получен".to_string()),
                        };
                        list.push(MarkingCodeValidationItem {
                            name: String::new(),
                            bar_code: code.to_string(),
                            try_bar_code: code.to_string(),
                            cis: parse_marking_code(code).cis,
                            industry_props: None,
                            validation_pr: None,
                            validation_kkt: Some(ValidationKktResult {
                                validation_result: res_val,
                                decryption_result: desc,
                            }),
                        });
                    }
                    resp.marking_code_validation = Some(list);
                }
                Ok(resp)
            }
            "GetCounters" => {
                let out = self
                    .run_json_task(&json!({ "type": "getShiftTotals" }), timeout)
                    .await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                let mut counters = Vec::new();
                if let Some(sell) = out.get("sell") {
                    counters.push(CounterEntry {
                        counters_type: "Shift".to_string(),
                        receipt_type: "Sell".to_string(),
                        count: sell.get("count").and_then(Value::as_u64).unwrap_or(0),
                        sum: sell.get("sum").and_then(Value::as_f64).unwrap_or(0.0),
                        ..Default::default()
                    });
                }
                resp.counters = Some(counters);
                Ok(resp)
            }
            "GetDataCheck" => {
                let fd = request.fiscal_number.unwrap_or(0);
                let out = self
                    .run_json_task(
                        &json!({
                            "type": "getFiscalDocument",
                            "fiscalDocumentNumber": fd,
                            "print": request.number_copies.unwrap_or(0) > 0,
                        }),
                        timeout,
                    )
                    .await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                resp.slip = out.get("text").and_then(Value::as_str).map(String::from);
                Ok(resp)
            }
            "RestartKKT" => {
                let _ = self
                    .run_json_task(&json!({ "type": "reboot" }), timeout)
                    .await?;
                self.reset_connection().await;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "KkmRegOfd" => {
                let Some(ref reg) = request.reg_kkm_ofd else {
                    return Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        "Не передан объект RegKkmOfd",
                    ));
                };
                let task = json!({
                    "type": if reg.command.eq_ignore_ascii_case("ChangeFn") { "fnChange" } else { "registration" },
                    "organization": {
                        "name": reg.name_organization.as_deref().unwrap_or(""),
                        "vatin": reg.inn_organization.as_deref().unwrap_or(""),
                        "address": reg.address_settle.as_deref().unwrap_or(""),
                        "email": reg.sender_email.as_deref().unwrap_or(""),
                    },
                    "ofd": {
                        "name": reg.name_ofd.as_deref().unwrap_or(""),
                        "vatin": reg.inn_ofd.as_deref().unwrap_or(""),
                        "host": reg.url_server_ofd.as_deref().unwrap_or(""),
                        "port": reg.port_server_ofd.as_deref().and_then(|p| p.parse::<u16>().ok()).unwrap_or(7777),
                    },
                    "device": {
                        "registrationNumber": reg.reg_number.as_deref().unwrap_or(""),
                        "ofdChannel": "auto",
                        "offlineMode": reg.offline_mode.unwrap_or(false),
                        "internet": reg.internet_mode.unwrap_or(false),
                        "bso": reg.bso_mode.unwrap_or(false),
                        "service": reg.service_mode.unwrap_or(false),
                        "excise": reg.sale_excisable_goods.unwrap_or(false),
                    }
                });
                let out = self.run_json_task(&task, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out, request.type_check);
                Ok(resp)
            }
            "DoAdditionalAction" => {
                let action = request.additional_actions.as_deref().unwrap_or("");
                match action {
                    "CancelOpenedCheck" | "ClearCheck" => {
                        let _ = self
                            .run_json_task(&json!({ "type": "cancelDocument" }), timeout)
                            .await?;
                        Ok(CommandResponse::ok(&request.command, id_cmd, num))
                    }
                    "RestartKKT" => {
                        let _ = self
                            .run_json_task(&json!({ "type": "reboot" }), timeout)
                            .await?;
                        self.reset_connection().await;
                        Ok(CommandResponse::ok(&request.command, id_cmd, num))
                    }
                    _ => Ok(CommandResponse::error(
                        &request.command,
                        id_cmd,
                        num,
                        ExecuteStatus::Error,
                        format!("Неизвестное дополнительное действие АТОЛ: {action}"),
                    )),
                }
            }
            other => Err(OpenKkmError::UnsupportedCommand(format!(
                "АТОЛ 5.x не поддерживает команду {other}"
            ))),
        }
    }

    fn list_item(&self, active: bool) -> UnitListItem {
        let (ip, port) = match &self.config.transport {
            openkkm_core::TransportConfig::Tcp { host, port, .. } => {
                (host.clone(), port.to_string())
            }
            openkkm_core::TransportConfig::Serial { port, baud_rate, .. } => {
                (String::new(), format!("{port}@{baud_rate}"))
            }
            openkkm_core::TransportConfig::UsbAuto => (String::new(), "USB (auto)".to_string()),
            openkkm_core::TransportConfig::Http { url, .. } => (url.clone(), "HTTP".to_string()),
            openkkm_core::TransportConfig::Virtual => (String::new(), "virtual".to_string()),
        };
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: self.cached_info.firmware_version.clone(),
            ip,
            port,
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            kkt_number: self.cached_info.kkt_number.clone(),
            inn: self.cached_info.inn_organization.clone(),
            inn_kkm: self.cached_info.inn_organization.clone(),
            reg_number: self.cached_info.reg_number.clone(),
            fn_number: self.cached_info.fn_number.clone(),
            inn_ofd: self.cached_info.inn_ofd.clone(),
            name_organization: self.cached_info.name_organization.clone(),
            address_settle: self.cached_info.address_settle.clone(),
            tax_variant: self.cached_info.tax_variant.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            bso_mode: self.cached_info.bso_mode,
            service_mode: self.cached_info.service_mode,
            ofd_error: self.cached_info.ofd_error.clone(),
            ofd_num_error_doc: self.cached_info.ofd_num_error_doc,
            ofd_date_error_doc: self.cached_info.ofd_date_error_doc.clone(),
            fn_date_end: self.cached_info.fn_date_end.clone(),
            fn_mem_overflowl: self.cached_info.fn_mem_overflowl,
            fn_is_fiscal: self.cached_info.fn_is_fiscal,
            paper_over: self.cached_info.paper_over,
            ffd_version: self.cached_info.ffd_version.clone(),
            ffd_version_fn: self.cached_info.ffd_version_fn.clone(),
            ffd_version_kkt: self.cached_info.ffd_version_kkt.clone(),
            is_register_check: true,
        }
    }

    async fn reset_connection(&mut self) {
        match &mut self.backend {
            AtolBackend::Dto10(sess) => {
                if let Ok(guard) = sess.lock() {
                    guard.close();
                }
            }
            AtolBackend::Native(transport) => {
                transport.disconnect().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::api::{CheckString, GoodCodeData};
    use openkkm_core::config::{DeviceKind, TransportConfig};
    use openkkm_transport::mock::MockTransport;

    fn test_driver() -> Atol5Driver {
        let cfg = DeviceConfig {
            num_device: 1,
            id_device: "atol-test".to_string(),
            name: "АТОЛ 55Ф".to_string(),
            kind: DeviceKind::Atol5,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: Some(AtolDeviceSettings::default()),
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
        };
        Atol5Driver::new(cfg, Box::new(MockTransport::new("mock-atol")))
    }

    #[test]
    fn builds_ffd12_return_marking_agent_b2b_and_place_tags() {
        let drv = test_driver();
        let req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(1), // sellReturn
            client_info: Some("ООО Ромашка".to_string()),
            client_inn: Some("7701234567".to_string()),
            place_market: Some("Клуб Буэнос Падел".to_string()),
            address_settle: Some("Москва, ул. Примерная, 1".to_string()),
            internet_mode: Some(true),
            electronic_payment: Some(500.0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Вода 0.5л".to_string(),
                    quantity: 1.0,
                    price: 500.0,
                    amount: 500.0,
                    tax: Some(22),
                    agent_sign: Some(5), // commissionAgent
                    purveyor_data: Some(PurveyorData {
                        purveyor_name: Some("ООО Поставщик".to_string()),
                        purveyor_vatin: Some("7709876543".to_string()),
                        purveyor_phone: Some("+79990001122".to_string()),
                    }),
                    good_code_data: Some(GoodCodeData {
                        bar_code: Some("010463010678999621VI3)2oZSN_nXf\u{001d}91EE06\u{001d}92abc".to_string()),
                        industry_props: Some("UUID=123&Time=1700000000".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };

        let task = drv.build_register_check_task(&req);
        assert_eq!(task["type"], "sellReturn");
        assert_eq!(task["validateMarks"], true);
        assert_eq!(task["paymentsPlace"], "Клуб Буэнос Падел");
        assert_eq!(task["paymentsAddress"], "Москва, ул. Примерная, 1");
        assert_eq!(task["internet"], true);
        // B2B clientInfo present even without ClientAddress email/phone!
        assert_eq!(task["clientInfo"]["name"], "ООО Ромашка");
        assert_eq!(task["clientInfo"]["vatin"], "7701234567");

        let pos = &task["items"][0];
        assert_eq!(pos["tax"]["type"], "vat22");
        assert_eq!(pos["measurementUnit"], "piece");
        assert_eq!(pos["imcParams"]["itemEstimatedStatus"], "itemPieceReturn");
        assert_eq!(pos["agentInfo"]["agents"][0], "commissionAgent");
        assert_eq!(pos["supplierInfo"]["vatin"], "7709876543");
        assert_eq!(pos["industryInfo"][0]["industryAttribute"], "UUID=123&Time=1700000000");
        assert!(task["operator"].get("vatin").is_none());
    }

    #[test]
    fn maps_cashless_types_and_auto_computes_line_amount() {
        let drv = test_driver();
        let req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            cash_less_type1: Some(300.0),
            cash_less_type2: Some(150.0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Аренда корта".to_string(),
                    quantity: 1.5,
                    price: 300.0,
                    amount: 0.0, // omitted by client
                    measure_of_quantity: Some(71), // hour
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let task = drv.build_register_check_task(&req);
        assert_eq!(task["items"][0]["amount"], 450.0);
        assert_eq!(task["items"][0]["measurementUnit"], "hour");
        assert_eq!(task["payments"][0]["type"], "electronically");
        assert_eq!(task["payments"][0]["sum"], 450.0);
    }

    #[test]
    fn builds_fns_236_tags_correction_check_and_qr_scale() {
        let drv = test_driver();
        let corr = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(2), // sellCorrection
            time_zone: Some(2),  // MSK
            fiscal_doc_number_ref: Some(4210),
            correction_type: Some(0),
            correction_base_date: Some("2026-12-20".to_string()),
            correction_base_number: Some("АКТ-15".to_string()),
            correction_description: Some("Коррекция ошибки кассира".to_string()),
            sum_tax22: Some(1220.0),
            electronic_payment: Some(1220.0),
            non_cash_payments: Some(vec![openkkm_core::api::NonCashPaymentDetail {
                sum: 1220.0,
                method: 1,
                id: Some("RRN998877665544".to_string()),
                additional_info: Some("AUTH=A12345".to_string()),
            }]),
            ..Default::default()
        };
        let task = drv.build_register_check_task(&corr);
        assert_eq!(task["type"], "sellCorrection");
        assert_eq!(task["timeZone"], 2);
        assert_eq!(task["fiscalDocumentNumber"], 4210);
        assert_eq!(task["correctionBaseName"], "Коррекция ошибки кассира");
        assert_eq!(task["items"][0]["tax"]["type"], "vat22");
        assert_eq!(task["items"][0]["amount"], 1220.0);
        assert_eq!(task["nonCashPayments"][0]["id"], "RRN998877665544");
        assert_eq!(task["nonCashPayments"][0]["method"], 1);

        let qr_doc = CommandRequest {
            command: "PrintDocument".to_string(),
            is_fiscal_check: Some(false),
            check_strings: Some(vec![CheckString {
                bar_code: Some(openkkm_core::api::PrintBarcode {
                    barcode_type: "QR".to_string(),
                    barcode: "https://qr.nspk.ru/test".to_string(),
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let qr_task = drv.build_register_check_task(&qr_doc);
        assert_eq!(qr_task["items"][0]["barcodeType"], "qr");
        assert_eq!(qr_task["items"][0]["scale"], 5);
    }

    #[test]
    fn maps_all_vat_rates_and_measurement_units() {
        let vat_cases = [
            (None, "none"),
            (Some(-1), "none"),
            (Some(0), "vat0"),
            (Some(5), "vat5"),
            (Some(7), "vat7"),
            (Some(10), "vat10"),
            (Some(18), "vat20"),
            (Some(20), "vat20"),
            (Some(22), "vat22"),
            (Some(105), "vat105"),
            (Some(107), "vat107"),
            (Some(110), "vat110"),
            (Some(120), "vat120"),
            (Some(122), "vat122"),
        ];
        for (code, expected) in vat_cases {
            assert_eq!(Atol5Driver::build_tax_type(code), expected);
        }

        let unit_cases = [
            (Some(0), None, "piece"),
            (Some(10), None, "gram"),
            (Some(11), None, "kilogram"),
            (Some(41), None, "liter"),
            (Some(71), None, "hour"),
            (Some(255), None, "other"),
            (None, Some("кг"), "kilogram"),
            (None, Some("л"), "liter"),
            (None, Some("час"), "hour"),
            (None, None, "piece"),
        ];
        for (code, text, expected) in unit_cases {
            assert_eq!(Atol5Driver::build_measurement_unit(code, text), expected);
        }
    }

    #[tokio::test]
    async fn auto_opens_closed_shift_and_executes_atol_cash_and_ofd_commands() {
        use crate::protocol::{encode_frame, unescape_bytes, CMD_ACK, CMD_ADD, CMD_REQ, STATE_RESULT};
        use openkkm_transport::mock::MockAction;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex as StdMutex};

        let shift_open = Arc::new(AtomicBool::new(false));
        let shift_open_c = Arc::clone(&shift_open);
        let seen_types: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let seen_c = Arc::clone(&seen_types);

        let mock = MockTransport::with_responder("atol-auto-shift", move |written| {
            let unesc = unescape_bytes(&written[3..]).unwrap_or_default();
            let tid = unesc[0];
            let cmd = unesc[1];
            if cmd == CMD_ACK {
                return vec![];
            }
            if cmd == CMD_ADD || cmd == CMD_REQ {
                let payload_json = if cmd == CMD_ADD && unesc.len() > 4 {
                    serde_json::from_slice::<Value>(&unesc[3..unesc.len() - 1]).ok()
                } else {
                    None
                };
                let task_type = payload_json
                    .as_ref()
                    .and_then(|v| v.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !task_type.is_empty() {
                    if let Ok(mut guard) = seen_c.lock() {
                        guard.push(task_type.clone());
                    }
                }
                let reply_json = match task_type.as_str() {
                    "cancelDocument" => json!({ "errorCode": 0 }),
                    "openShift" => {
                        shift_open_c.store(true, Ordering::SeqCst);
                        json!({ "errorCode": 0, "fiscalParams": { "shiftNumber": 12, "fiscalDocumentNumber": 100 } })
                    }
                    "sell" => {
                        if !shift_open_c.load(Ordering::SeqCst) {
                            json!({ "errorCode": 68, "errorDescription": "Смена закрыта" })
                        } else {
                            json!({
                                "errorCode": 0,
                                "fiscalParams": {
                                    "fiscalDocumentNumber": 101,
                                    "shiftNumber": 12,
                                    "fiscalReceiptNumber": 1,
                                    "qr": "t=20261223T2200&s=500.00&fn=999&i=101&fp=12345&n=1"
                                }
                            })
                        }
                    }
                    "reportOfdExchangeStatus" => json!({ "errorCode": 0 }),
                    "ofdExchangeStatus" => {
                        json!({ "errorCode": 0, "status": { "notSentCount": 2, "notSentFirstDocDateTime": "2026-12-23T21:55:00" } })
                    }
                    "openCashDrawer" | "cashIn" | "cashOut" => {
                        json!({ "errorCode": 0, "fiscalParams": { "fiscalDocumentNumber": 102 } })
                    }
                    _ => json!({ "errorCode": 0 }),
                };
                let mut body = vec![STATE_RESULT];
                body.extend_from_slice(reply_json.to_string().as_bytes());
                return vec![MockAction::Bytes(encode_frame(tid, &body).unwrap_or_default())];
            }
            vec![]
        });

        let cfg = DeviceConfig {
            num_device: 1,
            id_device: "atol-auto-1".to_string(),
            name: "АТОЛ 55Ф".to_string(),
            kind: DeviceKind::Atol5,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: Some(AtolDeviceSettings::default()),
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
        };
        let mut drv = Atol5Driver::new(cfg, Box::new(mock));

        // 1. RegisterCheck while shift is closed -> auto-opens shift and succeeds!
        let check_req = CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(0),
            cash: Some(500.0),
            check_strings: Some(vec![CheckString {
                register: Some(RegisterItem {
                    name: "Мячи падел".to_string(),
                    quantity: 1.0,
                    price: 500.0,
                    amount: 500.0,
                    tax: Some(22),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let resp = drv.execute(&check_req).await.unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(resp.check_number, Some(101));
        assert!(shift_open.load(Ordering::SeqCst));

        // 2. OfdReport reads notSentCount = 2
        let ofd_resp = drv
            .execute(&CommandRequest {
                command: "OfdReport".to_string(),
                num_device: 1,
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(ofd_resp.status, ExecuteStatus::Ok);
        assert_eq!(ofd_resp.info.as_ref().map(|i| i.ofd_num_error_doc), Some(2));

        // 3. Cash drawer + cashIn + cashOut
        for cmd in ["OpenCashDrawer", "DepositingCash", "PaymentCash"] {
            let r = drv
                .execute(&CommandRequest {
                    command: cmd.to_string(),
                    num_device: 1,
                    amount: Some(100.0),
                    ..Default::default()
                })
                .await
                .unwrap_or_else(|e| unreachable!("{e}"));
            assert_eq!(r.status, ExecuteStatus::Ok);
        }

        let types = seen_types.lock().map(|g| g.clone()).unwrap_or_default();
        assert!(types.contains(&"openShift".to_string()));
        assert!(types.contains(&"sell".to_string()));
        assert!(types.contains(&"cashIn".to_string()));
        assert!(types.contains(&"cashOut".to_string()));
    }
}
