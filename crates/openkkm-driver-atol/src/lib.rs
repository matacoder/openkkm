pub mod dto10;
pub mod protocol;

use async_trait::async_trait;
use chrono::Utc;
use dto10::AtolDto10Session;
use openkkm_core::api::{
    CommandRequest, CommandResponse, CounterEntry, ExecuteStatus, KktInfo,
    MarkingCodeValidationItem, RegisterItem, UnitListItem, ValidationKktResult,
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

    fn build_atol_position(reg: &RegisterItem) -> Value {
        let mut pos = json!({
            "type": "position",
            "name": reg.name,
            "price": reg.price,
            "quantity": reg.quantity,
            "amount": reg.amount,
            "department": reg.department.unwrap_or(1).max(1),
            "tax": { "type": Self::build_tax_type(reg.tax) },
            "paymentMethod": Self::build_payment_method(reg.sign_method_calculation),
            "paymentObject": Self::build_payment_object(reg.sign_calculation_object),
            "measurementUnit": reg.measure_of_quantity.unwrap_or(0),
        });

        if let Some(ref gc) = reg.good_code_data {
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
                pos["imcParams"] = json!({
                    "imcType": "auto",
                    "imc": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, imc.as_bytes()),
                    "itemEstimatedStatus": "itemPieceSold",
                    "imcModeProcessing": 0,
                });
            }
            // FFD 1.2 Permit Mode sectoral attributes (tag 1260: 1262/1263/1264/1265)
            if let Some(ref ind_attr) = gc.industry_props.as_deref().filter(|s| !s.trim().is_empty()) {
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
        pos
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
                        items.push(json!({
                            "type": "barcode",
                            "barcodeType": bc.barcode_type.to_lowercase(),
                            "barcode": bc.barcode,
                        }));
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
                    items.push(Self::build_atol_position(reg));
                }
                if let Some(ref bc) = line.bar_code {
                    items.push(json!({
                        "type": "barcode",
                        "barcodeType": bc.barcode_type.to_lowercase(),
                        "barcode": bc.barcode,
                    }));
                }
                if let Some(ref img) = line.print_image {
                    items.push(json!({
                        "type": "pixels",
                        "pixels": img.image,
                    }));
                }
            }
        }

        let mut payments = Vec::new();
        if let Some(v) = req.cash.filter(|v| *v > 0.0) {
            payments.push(json!({ "type": "cash", "sum": v }));
        }
        if let Some(v) = req.electronic_payment.filter(|v| *v > 0.0) {
            payments.push(json!({ "type": "electronically", "sum": v }));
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
            "operator": {
                "name": req.cashier_name.as_deref().unwrap_or("Кассир"),
                "vatin": req.cashier_vatin.as_deref().unwrap_or(""),
            },
            "items": items,
            "payments": payments,
        });

        if let Some(taxation) = Self::build_taxation_type(req.tax_variant.as_deref()) {
            task["taxationType"] = json!(taxation);
        }
        if let Some(ref addr) = req.client_address {
            if !addr.is_empty() {
                task["clientInfo"] = json!({
                    "emailOrPhone": addr,
                    "name": req.client_info.as_deref().unwrap_or(""),
                    "vatin": req.client_inn.as_deref().unwrap_or(""),
                });
            }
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
        }
        task
    }

    fn apply_fiscal_params(resp: &mut CommandResponse, atol_json: &Value) {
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
        if let Some(qr) = fp.get("qr").and_then(Value::as_str) {
            resp.qr_code = Some(qr.to_string());
        } else if let (Some(dt), Some(fn_num), Some(fd), Some(fpd)) = (
            fp.get("fiscalDocumentDateTime").and_then(Value::as_str),
            fp.get("fnNumber").and_then(Value::as_str),
            fp.get("fiscalDocumentNumber").and_then(Value::as_u64),
            fp.get("fiscalDocumentSign").and_then(Value::as_str),
        ) {
            let sum = fp.get("total").and_then(Value::as_f64).unwrap_or(0.0);
            resp.qr_code = Some(format!(
                "t={dt}&s={sum:.2}&fn={fn_num}&i={fd}&fp={fpd}&n=1"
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
        if let Some(sn) = root.get("serialNumber").and_then(Value::as_str) {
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
        if let Some(paper) = status
            .get("paperPresent")
            .or_else(|| status.get("status").and_then(|s| s.get("paperPresent")))
            .and_then(Value::as_bool)
        {
            self.cached_info.paper_over = !paper;
        }
        if let Some(shift) = status
            .get("shiftState")
            .or_else(|| status.get("status").and_then(|s| s.get("shiftState")))
            .and_then(Value::as_str)
        {
            self.cached_info.session_state = match shift {
                "opened" => 2,
                "expired" => 3,
                _ => 1,
            };
        }

        // In DTO10 mode, also fetch getDeviceInfo + getFnInfo + getShiftStatus if serial/FN was absent
        if matches!(self.backend, AtolBackend::Dto10(_)) && self.cached_info.kkt_number.is_empty() {
            if let Ok(info) = self
                .run_json_task(&json!({ "type": "getDeviceInfo" }), Duration::from_secs(5))
                .await
            {
                let d = info.get("deviceInfo").unwrap_or(&info);
                if let Some(sn) = d.get("serialNumber").and_then(Value::as_str) {
                    self.cached_info.kkt_number = sn.to_string();
                }
                if let Some(fw) = d.get("configurationVersion").and_then(Value::as_str) {
                    self.cached_info.firmware_version = fw.to_string();
                }
            }
            if let Ok(fn_info) = self
                .run_json_task(&json!({ "type": "getFnInfo" }), Duration::from_secs(5))
                .await
            {
                let f = fn_info.get("fnInfo").unwrap_or(&fn_info);
                if let Some(fn_num) = f.get("serial").and_then(Value::as_str) {
                    self.cached_info.fn_number = fn_num.to_string();
                    self.cached_info.fn_is_fiscal = !fn_num.is_empty();
                }
                if let Some(end) = f.get("validityDate").and_then(Value::as_str) {
                    self.cached_info.fn_date_end = end.to_string();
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
                    "operator": {
                        "name": request.cashier_name.as_deref().unwrap_or("Кассир"),
                        "vatin": request.cashier_vatin.as_deref().unwrap_or(""),
                    }
                });
                let out = self.run_json_task(&task, timeout).await?;
                self.cached_info.session_state = 2;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out);
                Ok(resp)
            }
            "CloseShift" => {
                let task = json!({
                    "type": "closeShift",
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": {
                        "name": request.cashier_name.as_deref().unwrap_or("Кассир"),
                        "vatin": request.cashier_vatin.as_deref().unwrap_or(""),
                    }
                });
                let out = self.run_json_task(&task, timeout).await?;
                self.cached_info.session_state = 1;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out);
                Ok(resp)
            }
            "XReport" | "ReportX" => {
                let out = self
                    .run_json_task(&json!({ "type": "reportX" }), timeout)
                    .await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out);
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
                Self::apply_fiscal_params(&mut resp, &out);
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
                    "operator": {
                        "name": request.cashier_name.as_deref().unwrap_or("Кассир"),
                        "vatin": request.cashier_vatin.as_deref().unwrap_or(""),
                    }
                });
                let out = self.run_json_task(&task, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out);
                Ok(resp)
            }
            "PaymentCash" => {
                let task = json!({
                    "type": "cashOut",
                    "cashSum": request.amount.unwrap_or(0.0),
                    "electronically": request.not_print.unwrap_or(false),
                    "operator": {
                        "name": request.cashier_name.as_deref().unwrap_or("Кассир"),
                        "vatin": request.cashier_vatin.as_deref().unwrap_or(""),
                    }
                });
                let out = self.run_json_task(&task, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out);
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
                let out = self.run_json_task(&task, timeout).await?;
                // Print extra non-fiscal copies if NumberCopies > 1
                let copies = request.number_copies.unwrap_or(1);
                if copies > 1 && !request.is_fiscal_check.unwrap_or(true) {
                    for _ in 1..copies.min(5) {
                        let _ = self.run_json_task(&task, timeout).await;
                    }
                }
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                Self::apply_fiscal_params(&mut resp, &out);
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
                        let res_val = item
                            .get("itemInfoCheckResult")
                            .and_then(|v| v.get("raw"))
                            .and_then(Value::as_u64)
                            .unwrap_or(15) as u8;
                        list.push(MarkingCodeValidationItem {
                            name: String::new(),
                            bar_code: code.to_string(),
                            try_bar_code: code.to_string(),
                            cis: parse_marking_code(code).cis,
                            industry_props: None,
                            validation_pr: None,
                            validation_kkt: Some(ValidationKktResult {
                                validation_result: res_val,
                                decryption_result: if res_val == 15 {
                                    "Проверка КМ в ФН пройдена [M+]".to_string()
                                } else {
                                    format!("Код результата проверки ФН: {res_val}")
                                },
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
                Self::apply_fiscal_params(&mut resp, &out);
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
                Self::apply_fiscal_params(&mut resp, &out);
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
