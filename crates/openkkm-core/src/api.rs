use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn optional_tax_variant<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    match Option::<serde_json::Value>::deserialize(d)? {
        None => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s)),
        Some(serde_json::Value::Number(n)) if n.is_i64() || n.is_u64() => Ok(Some(n.to_string())),
        _ => Err(serde::de::Error::custom(
            "TaxVariant должен быть строкой или целым числом",
        )),
    }
}

/// `IdCommand` — строка или целое число (учётная система может передать число):
/// число принимается как его десятичная запись.
fn optional_id_command<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    match Option::<serde_json::Value>::deserialize(d)? {
        None => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s)),
        Some(serde_json::Value::Number(n)) if n.is_i64() || n.is_u64() => Ok(Some(n.to_string())),
        _ => Err(serde::de::Error::custom(
            "IdCommand должен быть строкой или целым числом",
        )),
    }
}

fn required_tax_variant<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    optional_tax_variant(d)?.ok_or_else(|| serde::de::Error::custom("Не указан TaxVariant"))
}

/// Заголовок запроса `POST /Execute`: значение `1` — IdCommand сгенерирован посредником
/// (Native Messaging хостом OpenKKM), а не учётной системой. Сервер применяет к такому
/// запросу защиту от повтора по отпечатку тела, как к запросу без IdCommand.
pub const AUTO_ID_HEADER: &str = "X-OpenKKM-Auto-Id";

/// UTF-8 BOM (`U+FEFF`) в кодировке UTF-8.
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// Тело запроса `POST /Execute` без всех начальных UTF-8 BOM. Одна и та же функция
/// используется сервером и Native Messaging хостом: оба разбирают тело одинаково.
pub fn strip_leading_boms(body: &[u8]) -> &[u8] {
    let mut rest = body;
    while let Some(tail) = rest.strip_prefix(UTF8_BOM) {
        rest = tail;
    }
    rest
}

/// [`strip_leading_boms`] для строки.
pub fn strip_leading_boms_str(body: &str) -> &str {
    let rest = strip_leading_boms(body.as_bytes());
    // Снимаются только целые трёхбайтовые BOM — остаток начинается на границе символа.
    body.get(body.len() - rest.len()..).unwrap_or(body)
}

/// Execution status codes returned by `POST /Execute`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecuteStatus {
    #[default]
    Ok = 0,
    Run = 1,
    Error = 2,
    NotFound = 3,
    NotRun = 4,
    AlreadyDone = 5,
    EgaisError = 6,
}

impl Serialize for ExecuteStatus {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_u8(*self as u8)
    }
}

impl<'de> Deserialize<'de> for ExecuteStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = u8::deserialize(deserializer)?;
        match v {
            0 => Ok(Self::Ok),
            1 => Ok(Self::Run),
            2 => Ok(Self::Error),
            3 => Ok(Self::NotFound),
            4 => Ok(Self::NotRun),
            5 => Ok(Self::AlreadyDone),
            6 => Ok(Self::EgaisError),
            other => Err(serde::de::Error::custom(format!(
                "unknown ExecuteStatus: {other}"
            ))),
        }
    }
}

/// Command request JSON payload (`DataCommand`) for `POST /Execute`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct CommandRequest {
    pub command: String,
    pub num_device: u32,
    pub id_device: Option<String>,
    pub inn_kkm: Option<String>,
    pub kkt_number: Option<String>,
    #[serde(deserialize_with = "optional_id_command")]
    pub id_command: Option<String>,
    pub timeout: Option<u64>,
    pub wait_timeout: Option<u64>,
    pub run_as_add_in: Option<bool>,
    pub additional_actions: Option<String>,
    pub unit_password: Option<String>,

    // Fiscal check parameters
    pub is_fiscal_check: Option<bool>,
    pub type_check: Option<i32>,
    pub not_print: Option<bool>,
    pub number_copies: Option<u32>,
    pub cancel_opened_check: Option<bool>,
    pub check_strings: Option<Vec<CheckString>>,
    pub good_code_datas: Option<Vec<GoodCodeDataInput>>,
    pub cashier_name: Option<String>,
    #[serde(rename = "CashierVATIN")]
    pub cashier_vatin: Option<String>,
    pub client_address: Option<String>,
    pub client_info: Option<String>,
    #[serde(rename = "ClientINN")]
    pub client_inn: Option<String>,
    pub sender_email: Option<String>,
    pub address_settle: Option<String>,
    pub place_market: Option<String>,
    pub internet_mode: Option<bool>,
    /// FFD 1.2 Tag 1011 (Приказ ФНС ЕД-7-20/236@): RF timezone zone 1..=11 (2 = MSK UTC+3).
    pub time_zone: Option<u8>,
    /// FFD 1.2 Tag 2040 (Приказ ФНС ЕД-7-20/236@): Reference fiscal document number of receipt / correction.
    pub fiscal_doc_number_ref: Option<u64>,
    /// FFD 1.2 Tag 1234 (Приказ ФНС ЕД-7-20/236@): Detailed non-cash payment records (tags 1235/1082/1236/1237/1238).
    pub non_cash_payments: Option<Vec<NonCashPaymentDetail>>,
    pub agent_sign: Option<i32>,
    pub agent_data: Option<AgentData>,
    pub purveyor_data: Option<PurveyorData>,
    pub user_attribute: Option<UserAttribute>,
    pub additional_attribute: Option<String>,

    // Payment amounts
    pub cash: Option<f64>,
    pub electronic_payment: Option<f64>,
    pub advance_payment: Option<f64>,
    pub credit: Option<f64>,
    pub cash_provision: Option<f64>,
    pub cash_less_type1: Option<f64>,
    pub cash_less_type2: Option<f64>,
    pub cash_less_type3: Option<f64>,
    /// PAY-02: часть безналичной оплаты (тег 1081), оплаченная цифровыми рублями, в рублях.
    /// На терминале эквайринга не проводится. Драйверы ККТ получают `ElectronicPayment` уже
    /// с учётом этой суммы (итог тега 1081).
    pub digital_ruble: Option<f64>,
    /// PAY-02: идентификатор оплаты цифровыми рублями (тег 1237). С ним OpenKKM формирует
    /// сведения об оплате безналичными (теги 1234/1235: 1082, 1236 = 3, 1237).
    pub digital_ruble_id: Option<String>,

    // Correction check fields (FFD 1.2 tags 1173, 1174, 1177, 1178, 1179)
    pub correction_type: Option<i32>,
    pub correction_base_date: Option<String>,
    pub correction_base_number: Option<String>,
    pub correction_description: Option<String>,
    pub sum_tax_none: Option<f64>,
    pub sum_tax22: Option<f64>,
    pub sum_tax20: Option<f64>,
    pub sum_tax18: Option<f64>,
    pub sum_tax10: Option<f64>,
    pub sum_tax5: Option<f64>,
    pub sum_tax7: Option<f64>,
    pub sum_tax0: Option<f64>,
    pub sum_tax122: Option<f64>,
    pub sum_tax120: Option<f64>,
    pub sum_tax118: Option<f64>,
    pub sum_tax110: Option<f64>,
    pub sum_tax105: Option<f64>,
    pub sum_tax107: Option<f64>,

    pub amount: Option<f64>,
    #[serde(default, deserialize_with = "optional_tax_variant")]
    pub tax_variant: Option<String>,
    pub check_props: Option<Vec<CheckProp>>,
    pub additional_props: Option<Vec<AdditionalProp>>,
    pub reg_kkm_ofd: Option<RegKkmOfd>,

    // Acquiring terminal parameters
    #[serde(rename = "UniversalID")]
    pub universal_id: Option<String>,
    pub card_number: Option<String>,
    pub receipt_number: Option<String>,
    #[serde(rename = "RRNCode")]
    pub rrn_code: Option<String>,
    pub authorization_code: Option<String>,
    pub id_processing: Option<String>,
    pub detailed: Option<bool>,
    pub department: Option<i32>,
    pub pay_by_processing: Option<bool>,
    pub print_slip_after_check: Option<bool>,
    pub print_slip_for_cashier: Option<bool>,
    pub num_device_by_processing: Option<u32>,
    #[serde(rename = "OnSBP")]
    pub on_sbp: Option<bool>,

    // List filters / OnOffUnut
    pub active: Option<bool>,
    pub on_off: Option<bool>,
    #[serde(rename = "OFD_Error")]
    pub ofd_error: Option<bool>,
    #[serde(rename = "OFD_DateErrorDoc")]
    pub ofd_date_error_doc: Option<String>,
    #[serde(rename = "FN_DateEnd")]
    pub fn_date_end: Option<String>,
    #[serde(rename = "FN_MemOverflowl")]
    pub fn_mem_overflowl: Option<bool>,
    #[serde(rename = "FN_IsFiscal")]
    pub fn_is_fiscal: Option<bool>,
    pub type_device: Option<String>,
    pub id_type_device: Option<String>,

    // GetDataCheck / Marking / Display / Scales
    pub fiscal_number: Option<u64>,
    pub bar_code: Option<String>,
    pub top_string: Option<String>,
    pub bottom_string: Option<String>,
    #[serde(rename = "CodeQR")]
    pub code_qr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_qr: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbp_qr_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbp_order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbp_description: Option<String>,
    pub tare_weight: Option<f64>,
    pub sound: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct NonCashPaymentDetail {
    /// Tag 1082: Non-cash payment sum (rubles).
    pub sum: f64,
    /// Tag 1236: признак способа оплаты безналичными (1 — банковская карта, 2 — СБП,
    /// 3 — цифровой рубль; см. [`crate::digital_ruble`]).
    pub method: u8,
    /// Tag 1237: Payment transaction identifier (RRN / SBP transaction ID).
    pub id: Option<String>,
    /// Tag 1238: Additional non-cash payment details (e.g. AuthCode / TerminalID).
    pub additional_info: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct CheckString {
    pub print_image: Option<PrintImage>,
    pub bar_code: Option<PrintBarcode>,
    pub print_text: Option<PrintString>,
    pub register: Option<RegisterItem>,
    pub end_page: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PrintImage {
    pub image: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PrintBarcode {
    pub barcode_type: String,
    pub barcode: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PrintString {
    pub text: String,
    pub font: Option<i32>,
    pub intensity: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct RegisterItem {
    pub name: String,
    pub quantity: f64,
    pub price: f64,
    pub amount: f64,
    pub department: Option<i32>,
    pub tax: Option<i32>,
    #[serde(rename = "EAN13")]
    pub ean13: Option<String>,
    pub sign_method_calculation: Option<u8>,
    pub sign_calculation_object: Option<u8>,
    /// Предмет расчёта — продажа цифровой валюты (не оплата цифровыми рублями, см.
    /// [`crate::requirements_2027`]). Вместо `SignCalculationObject`.
    ///
    /// Пустое поле не сериализуется: вложенные `null` входят в отпечаток запроса, и повтор
    /// чека, пробитого до обновления сервера, стал бы конфликтом `IdCommand`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digital_currency: Option<bool>,
    /// Дистанционная продажа маркированного товара (см. [`crate::requirements_2027`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_sale: Option<bool>,
    pub measurement_unit: Option<String>,
    pub measure_of_quantity: Option<u8>,
    pub package_quantity: Option<u32>,
    pub good_code_data: Option<GoodCodeData>,
    pub agent_sign: Option<i32>,
    pub agent_data: Option<AgentData>,
    pub purveyor_data: Option<PurveyorData>,
    pub additional_attribute: Option<String>,
    pub country_of_origin: Option<String>,
    pub customs_declaration: Option<String>,
    pub excise_amount: Option<f64>,
    pub st_skidka: Option<String>,
    pub skidka: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct GoodCodeData {
    pub bar_code: Option<String>,
    pub accept_on_bad: Option<bool>,
    pub contains_serial_number: Option<bool>,
    pub marking_code_base64: Option<String>,
    pub try_bar_code: Option<String>,
    pub cis: Option<String>,
    pub stamp_type: Option<String>,
    #[serde(rename = "GTIN")]
    pub gtin: Option<String>,
    pub serial_number: Option<String>,
    pub industry_props: Option<String>,
    pub add_industry_props: Option<String>,
    pub props1262: Option<String>,
    pub props1263: Option<String>,
    pub props1264: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct GoodCodeDataInput {
    pub name: Option<String>,
    pub bar_code: Option<String>,
    pub marking_code_base64: Option<String>,
    pub try_bar_code: Option<String>,
    pub cis: Option<String>,
    pub accept_on_bad: Option<bool>,
    pub wait_for_result: Option<bool>,
    pub measure_of_quantity: Option<u8>,
    pub quantity: Option<f64>,
    pub package_quantity: Option<u32>,
    pub price: Option<f64>,
    pub industry_props: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AgentData {
    pub paying_agent_operation: Option<String>,
    pub paying_agent_phone: Option<String>,
    pub receive_payments_operator_phone: Option<String>,
    pub money_transfer_operator_phone: Option<String>,
    pub money_transfer_operator_name: Option<String>,
    pub money_transfer_operator_address: Option<String>,
    #[serde(rename = "MoneyTransferOperatorVATIN")]
    pub money_transfer_operator_vatin: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PurveyorData {
    pub purveyor_phone: Option<String>,
    pub purveyor_name: Option<String>,
    #[serde(rename = "PurveyorVATIN")]
    pub purveyor_vatin: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct UserAttribute {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct CheckProp {
    pub print: Option<bool>,
    pub print_in_header: Option<bool>,
    pub teg: u16,
    pub prop: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AdditionalProp {
    pub print: Option<bool>,
    pub print_in_header: Option<bool>,
    pub name_prop: String,
    pub prop: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct RegKkmOfd {
    pub command: String,
    pub set_ffd_version: Option<u8>,
    pub url_server_ofd: Option<String>,
    pub port_server_ofd: Option<String>,
    #[serde(rename = "NameOFD")]
    pub name_ofd: Option<String>,
    pub url_ofd: Option<String>,
    pub inn_ofd: Option<String>,
    pub name_organization: Option<String>,
    pub inn_organization: Option<String>,
    pub reg_number: Option<String>,
    pub address_settle: Option<String>,
    pub place_settle: Option<String>,
    pub sender_email: Option<String>,
    #[serde(default, deserialize_with = "optional_tax_variant")]
    pub tax_variant: Option<String>,
    pub encryption_mode: Option<bool>,
    pub offline_mode: Option<bool>,
    pub automatic_mode: Option<bool>,
    pub internet_mode: Option<bool>,
    #[serde(rename = "BSOMode")]
    pub bso_mode: Option<bool>,
    pub service_mode: Option<bool>,
    pub printer_automatic: Option<bool>,
    pub automatic_number: Option<String>,
    pub sale_excisable_goods: Option<bool>,
    pub sign_of_gambling: Option<bool>,
    pub sign_of_lottery: Option<bool>,
    pub sign_of_agent: Option<String>,
}

/// Command response JSON payload (`RezultCommand` + specialized fields).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CommandResponse {
    pub command: String,
    pub error: String,
    pub warning: String,
    pub message: String,
    pub status: ExecuteStatus,
    pub id_command: String,
    pub num_device: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit_name: Option<String>,

    // KKT fields
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_check_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_length: Option<i32>,
    #[serde(rename = "URL", skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(rename = "QRCode", skip_serializing_if = "Option::is_none")]
    pub qr_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbp_qr_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbp_status: Option<crate::sbp::SbpPaymentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbp_trx_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info: Option<KktInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub electronic_payment: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advance_payment: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_provision: Option<f64>,
    /// PAY-02: часть `ElectronicPayment` (тег 1081), оплаченная цифровыми рублями.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digital_ruble: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marking_code_validation: Option<Vec<MarkingCodeValidationItem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rezult_processing: Option<Box<ProcessingResult>>,

    // Counters / GetDataCheck
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counters: Option<Vec<CounterEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<StoredCheck>,

    // Acquiring fields (also mirrored at top-level when calling acquiring commands directly)
    #[serde(rename = "UniversalID", skip_serializing_if = "Option::is_none")]
    pub universal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_number: Option<String>,
    #[serde(rename = "RRNCode", skip_serializing_if = "Option::is_none")]
    pub rrn_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id_processing: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub print_slip_on_terminal: Option<bool>,
    #[serde(rename = "TerminalID", skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trans_date: Option<String>,

    // Server / List / Marking
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_prog: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_unit: Option<Vec<UnitListItem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_data: Option<ServerData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_product_code: Option<DataProductCode>,
    #[serde(rename = "ValidationPR", skip_serializing_if = "Option::is_none")]
    pub validation_pr: Option<ValidationPrResult>,
    #[serde(rename = "ValidationKKT", skip_serializing_if = "Option::is_none")]
    pub validation_kkt: Option<ValidationKktResult>,

    // Peripherals
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_columns: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_rows: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<BarcodeEvent>,

    // GetRezult wrapper
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rezult: Option<Box<CommandResponse>>,

    // Признаки безопасности повторов (добавочные поля, старые клиенты их игнорируют).
    /// Исход операции неизвестен: чек/оплата могли пройти. Повторять с новым IdCommand нельзя.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub indeterminate: bool,
    /// Требуется сверка с ККТ/терминалом (возможно — аварийная отмена оплаты).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_reconciliation: bool,
    /// Машиночитаемый вид ошибки: `Indeterminate`, `IdCommandConflict`, `DeviceBusy`,
    /// `InvalidRequest`, `ReconciliationRequired`, `NotConfirmed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

/// Значение `ErrorKind` для неизвестного исхода.
pub const ERROR_KIND_INDETERMINATE: &str = "Indeterminate";
/// Значение `ErrorKind` для повторного IdCommand с другим телом/устройством.
pub const ERROR_KIND_CONFLICT: &str = "IdCommandConflict";
/// Значение `ErrorKind` для занятого устройства.
pub const ERROR_KIND_BUSY: &str = "DeviceBusy";
/// Значение `ErrorKind` для отклонённого до выполнения запроса.
pub const ERROR_KIND_INVALID: &str = "InvalidRequest";
/// Значение `ErrorKind`: новая операция на терминале не начата, пока не сверен исход
/// предыдущей (код терминала `RECONCILE`).
pub const ERROR_KIND_RECONCILIATION_REQUIRED: &str = "ReconciliationRequired";
/// Значение `ErrorKind`: команда отправлена, устройство на связи, но действие команды не
/// подтверждено (`RestartKKT` без перерыва связи). Не ошибка ККТ и не неизвестный исход.
pub const ERROR_KIND_NOT_CONFIRMED: &str = "NotConfirmed";

/// Пояснение для кассира: терминал занят или требует сверки, новая операция не начиналась.
pub const ACQUIRING_RECONCILE_HINT: &str =
    "Новая операция на терминале не начата. Выполните сверку итогов (Settlement) и проверьте \
предыдущую операцию; повторите оплату только если предыдущая не прошла";

/// Пояснение к неизвестному исходу, одинаковое для всех путей.
pub const INDETERMINATE_HINT: &str =
    "Исход операции неизвестен. Не повторяйте операцию с новым IdCommand: \
запросите GetRezult с тем же IdCommand и выполните сверку с ККТ/терминалом";

impl CommandResponse {
    pub fn ok(command: impl Into<String>, id_command: impl Into<String>, num_device: u32) -> Self {
        Self {
            command: command.into(),
            error: String::new(),
            warning: String::new(),
            message: String::new(),
            status: ExecuteStatus::Ok,
            id_command: id_command.into(),
            num_device,
            ..Default::default()
        }
    }

    pub fn error(
        command: impl Into<String>,
        id_command: impl Into<String>,
        num_device: u32,
        status: ExecuteStatus,
        error: impl Into<String>,
    ) -> Self {
        Self {
            command: command.into(),
            error: error.into(),
            warning: String::new(),
            message: String::new(),
            status,
            id_command: id_command.into(),
            num_device,
            ..Default::default()
        }
    }

    /// Ответ по ошибке с машиночитаемыми признаками (`Indeterminate`, `ErrorKind`).
    pub fn from_error(
        command: impl Into<String>,
        id_command: impl Into<String>,
        num_device: u32,
        err: &crate::error::OpenKkmError,
    ) -> Self {
        use crate::error::OpenKkmError as E;
        let mut resp = Self::error(
            command,
            id_command,
            num_device,
            err.to_execute_status(),
            err.to_string(),
        );
        match err {
            E::Indeterminate(_) => resp.mark_indeterminate(err.to_string()),
            E::Conflict(_) => resp.error_kind = Some(ERROR_KIND_CONFLICT.into()),
            E::InvalidRequest(_) => resp.error_kind = Some(ERROR_KIND_INVALID.into()),
            E::NotConfirmed(_) => resp.error_kind = Some(ERROR_KIND_NOT_CONFIRMED.into()),
            E::AcquiringDevice { code, .. } if code == "BUSY" => {
                resp.error_kind = Some(ERROR_KIND_BUSY.into());
                resp.message = ACQUIRING_RECONCILE_HINT.into();
            }
            E::AcquiringDevice { code, .. } if code == "RECONCILE" => {
                resp.error_kind = Some(ERROR_KIND_RECONCILIATION_REQUIRED.into());
                resp.message = ACQUIRING_RECONCILE_HINT.into();
            }
            _ => {}
        }
        // Порядок действий кассира из текста ошибки (сбой связи с терминалом) — в `Message`.
        // Для неизвестного исхода его уже дописал `mark_indeterminate` после пояснения о сверке.
        if resp.message.is_empty() {
            if let Some(steps) = crate::acquiring_actions::actions_in_text(&resp.error) {
                resp.message = steps.to_string();
            }
        }
        resp
    }

    /// Переводит ответ в состояние «исход неизвестен».
    ///
    /// Почему `Status = 1` (Run), а не `2` (Error): по контракту `/Execute` статус 2 означает
    /// «команда не выполнена», и типовая учётная система повторяет операцию с НОВЫМ IdCommand —
    /// это второй чек или второе списание с карты. Статус 1 означает «результат ещё не готов,
    /// опрашивайте GetRezult с тем же IdCommand»: клиент не начинает новую операцию, а при
    /// исчерпании своего ожидания показывает кассиру необходимость сверки. Точная причина
    /// передаётся в `Error`, а признаки — в добавочных полях `Indeterminate`,
    /// `RequiresReconciliation` и `ErrorKind`.
    pub fn mark_indeterminate(&mut self, reason: impl Into<String>) {
        self.status = ExecuteStatus::Run;
        self.indeterminate = true;
        self.requires_reconciliation = true;
        self.error_kind = Some(ERROR_KIND_INDETERMINATE.into());
        self.error = reason.into();
        // Пояснение о сверке всегда первое; порядок действий при сбое связи — после него.
        self.message = match crate::acquiring_actions::actions_in_text(&self.error) {
            Some(steps) => {
                format!("{INDETERMINATE_HINT}. {steps}; затем выполните сверку итогов")
            }
            None => INDETERMINATE_HINT.into(),
        };
    }

    /// Ответ, требующий сверки, без повтора операции.
    pub fn is_indeterminate(&self) -> bool {
        self.indeterminate
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct KktInfo {
    pub url_server_ofd: String,
    pub port_server_ofd: String,
    #[serde(rename = "NameOFD")]
    pub name_ofd: String,
    pub url_ofd: String,
    pub inn_ofd: String,
    pub name_organization: String,
    #[serde(deserialize_with = "required_tax_variant")]
    pub tax_variant: String,
    pub address_settle: String,
    pub place_settle: String,
    pub sender_email: String,
    pub encryption_mode: bool,
    pub offline_mode: bool,
    pub automatic_mode: bool,
    pub internet_mode: bool,
    #[serde(rename = "BSOMode")]
    pub bso_mode: bool,
    pub service_mode: bool,
    pub inn_organization: String,
    pub kkt_number: String,
    pub fn_number: String,
    pub reg_number: String,
    pub command: String,
    #[serde(rename = "FN_IsFiscal")]
    pub fn_is_fiscal: bool,
    #[serde(rename = "OFD_Error")]
    pub ofd_error: String,
    #[serde(rename = "OFD_NumErrorDoc")]
    pub ofd_num_error_doc: u64,
    #[serde(rename = "OFD_DateErrorDoc")]
    pub ofd_date_error_doc: String,
    #[serde(rename = "FN_DateEnd")]
    pub fn_date_end: String,
    #[serde(rename = "FN_MemOverflowl")]
    pub fn_mem_overflowl: bool,
    /// 1 = Closed, 2 = Open, 3 = Open & Expired (>24h)
    pub session_state: u8,
    #[serde(rename = "FFDVersion")]
    pub ffd_version: String,
    #[serde(rename = "FFDVersionFN")]
    pub ffd_version_fn: String,
    #[serde(rename = "FFDVersionKKT")]
    pub ffd_version_kkt: String,
    pub balance_cash: f64,
    pub paper_over: bool,
    pub firmware_version: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ProcessingResult {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default)]
    pub status: ExecuteStatus,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(rename = "UniversalID")]
    pub universal_id: String,
    pub amount: f64,
    pub card_number: String,
    pub receipt_number: String,
    #[serde(rename = "RRNCode")]
    pub rrn_code: String,
    pub authorization_code: String,
    pub id_processing: String,
    pub slip: String,
    pub print_slip_on_terminal: bool,
    #[serde(rename = "TerminalID")]
    pub terminal_id: String,
    pub trans_date: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CounterEntry {
    pub counters_type: String,
    pub receipt_type: String,
    pub count: u64,
    pub sum: f64,
    pub cash: f64,
    pub electronic_payment: f64,
    pub advance_payment: f64,
    pub credit: f64,
    pub cash_provision: f64,
    pub tax22: f64,
    pub tax20: f64,
    pub tax10: f64,
    pub tax0: f64,
    pub tax_no: f64,
    pub tax122: f64,
    pub tax120: f64,
    pub tax110: f64,
    pub corrections_count: u64,
    pub corrections_sum: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StoredCheck {
    pub fiscal_number: u64,
    pub fiscal_sign: String,
    pub date_time: String,
    pub type_check: i32,
    pub amount: f64,
    pub cash: f64,
    pub electronic_payment: f64,
    pub advance_payment: f64,
    pub credit: f64,
    pub cash_provision: f64,
    pub cashier_name: String,
    pub items: Vec<StoredCheckItem>,
    /// PAY-02: часть `ElectronicPayment`, оплаченная цифровыми рублями.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub digital_ruble: f64,
    /// Сведения о безналичных оплатах чека (теги 1234/1235).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_cash_payments: Vec<NonCashPaymentDetail>,
    /// АУСН чека (`ausn_income` / `ausn_income_outcome`); для прочих систем не заполняется.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_variant: Option<String>,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StoredCheckItem {
    pub name: String,
    pub quantity: f64,
    pub amount: f64,
    pub tax: i32,
    pub good_code_data: Option<String>,
    /// Признак дистанционной продажи маркированного товара.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub distance_sale: bool,
    /// Предмет расчёта «цифровая валюта».
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub digital_currency: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UnitListItem {
    pub num_device: u32,
    pub id_device: String,
    pub on_off: bool,
    pub active: bool,
    pub type_device: String,
    pub id_type_device: String,
    pub firmware_version: String,
    #[serde(rename = "IP")]
    pub ip: String,
    pub port: String,
    pub name_device: String,
    pub unit_name: String,
    pub kkt_number: String,
    #[serde(rename = "INN")]
    pub inn: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub inn_kkm: String,
    pub reg_number: String,
    pub fn_number: String,
    pub inn_ofd: String,
    pub name_organization: String,
    pub address_settle: String,
    #[serde(deserialize_with = "required_tax_variant")]
    pub tax_variant: String,
    pub add_date: String,
    #[serde(rename = "BSOMode")]
    pub bso_mode: bool,
    pub service_mode: bool,
    #[serde(rename = "OFD_Error")]
    pub ofd_error: String,
    #[serde(rename = "OFD_NumErrorDoc")]
    pub ofd_num_error_doc: u64,
    #[serde(rename = "OFD_DateErrorDoc")]
    pub ofd_date_error_doc: String,
    #[serde(rename = "FN_DateEnd")]
    pub fn_date_end: String,
    #[serde(rename = "FN_MemOverflowl")]
    pub fn_mem_overflowl: bool,
    #[serde(rename = "FN_IsFiscal")]
    pub fn_is_fiscal: bool,
    pub paper_over: bool,
    #[serde(rename = "FFDVersion")]
    pub ffd_version: String,
    #[serde(rename = "FFDVersionFN")]
    pub ffd_version_fn: String,
    #[serde(rename = "FFDVersionKKT")]
    pub ffd_version_kkt: String,
    pub is_register_check: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ServerData {
    pub server_name: String,
    pub server_version: String,
    pub server_date_start: String,
    pub server_up_time: String,
    #[serde(rename = "OSVersion")]
    pub os_version: String,
    #[serde(rename = "OSPlatform")]
    pub os_platform: String,
    #[serde(rename = "OSName")]
    pub os_name: String,
    #[serde(rename = "OSCurDateTime")]
    pub os_cur_date_time: String,
    #[serde(rename = "PCServerName")]
    pub pc_server_name: String,
    #[serde(rename = "PCPhysicalMemory")]
    pub pc_physical_memory: u64,
    #[serde(rename = "PCFreePhysicalMemory")]
    pub pc_free_physical_memory: u64,
    #[serde(rename = "PCNumberOfCores")]
    pub pc_number_of_cores: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DataProductCode {
    pub bar_code: String,
    #[serde(rename = "isParsed")]
    pub is_parsed: bool,
    pub representation_bar_code: String,
    #[serde(rename = "EAN")]
    pub ean: String,
    #[serde(rename = "GTIN")]
    pub gtin: String,
    pub serial_number: String,
    pub contains_serial_number: bool,
    pub marking_code_base64: String,
    #[serde(
        rename = "Tag1162Base64",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub tag_1162_base64: Option<String>,
    pub cis: String,
    pub try_bar_code: String,
    pub data_bar_code: BTreeMap<String, String>,
    pub product_code_type: String,
    pub errors: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MarkingCodeValidationItem {
    pub name: String,
    pub bar_code: String,
    pub try_bar_code: String,
    pub cis: String,
    pub industry_props: Option<String>,
    #[serde(rename = "ValidationPR")]
    pub validation_pr: Option<ValidationPrResult>,
    #[serde(rename = "ValidationKKT")]
    pub validation_kkt: Option<ValidationKktResult>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ValidationPrResult {
    pub validation_result: bool,
    pub validation_disabled: bool,
    pub decryption_result: String,
    pub cis: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_timestamp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub industry_props: Option<String>,
    pub log: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ValidationKktResult {
    pub validation_result: u8,
    pub decryption_result: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BarcodeEvent {
    pub data: String,
    pub source: String,
    pub message: String,
}

#[test]
fn tax_variant_accepts_integer_and_string() -> serde_json::Result<()> {
    for input in [r#"{"TaxVariant":0}"#, r#"{"TaxVariant":"0"}"#] {
        assert_eq!(
            serde_json::from_str::<CommandRequest>(input)?
                .tax_variant
                .as_deref(),
            Some("0")
        );
    }
    assert!(serde_json::from_str::<CommandRequest>(r#"{"TaxVariant":true}"#).is_err());
    Ok(())
}

// Ревью: числовой IdCommand (1С может передать число) отклонялся при разборе запроса.
#[test]
fn id_command_accepts_integer_and_string() -> serde_json::Result<()> {
    for (input, expected) in [
        (
            r#"{"Command":"RegisterCheck","IdCommand":12345}"#,
            Some("12345"),
        ),
        (
            r#"{"Command":"RegisterCheck","IdCommand":"12345"}"#,
            Some("12345"),
        ),
        (r#"{"Command":"RegisterCheck","IdCommand":null}"#, None),
        (r#"{"Command":"RegisterCheck"}"#, None),
    ] {
        assert_eq!(
            serde_json::from_str::<CommandRequest>(input)?
                .id_command
                .as_deref(),
            expected,
            "{input}"
        );
    }
    assert!(serde_json::from_str::<CommandRequest>(r#"{"IdCommand":1.5}"#).is_err());
    assert!(serde_json::from_str::<CommandRequest>(r#"{"IdCommand":true}"#).is_err());
    Ok(())
}

#[test]
fn acquiring_busy_and_reconcile_codes_have_error_kind_and_hint() {
    use crate::error::OpenKkmError;
    let busy = CommandResponse::from_error(
        "PayByPaymentCard",
        "id",
        2,
        &OpenKkmError::AcquiringDevice {
            code: "BUSY".into(),
            message: "занят".into(),
        },
    );
    assert_eq!(busy.status, ExecuteStatus::Error);
    assert_eq!(busy.error_kind.as_deref(), Some(ERROR_KIND_BUSY));
    assert!(busy.message.contains("сверку итогов"));
    assert!(!busy.indeterminate);

    let rec = CommandResponse::from_error(
        "PayByPaymentCard",
        "id",
        2,
        &OpenKkmError::AcquiringDevice {
            code: "RECONCILE".into(),
            message: "сверка".into(),
        },
    );
    assert_eq!(rec.status, ExecuteStatus::Error);
    assert_eq!(
        rec.error_kind.as_deref(),
        Some(ERROR_KIND_RECONCILIATION_REQUIRED)
    );
    assert!(rec.message.contains("сверку итогов"));

    // Прочие коды терминала не получают ErrorKind.
    let other = CommandResponse::from_error(
        "PayByPaymentCard",
        "id",
        2,
        &OpenKkmError::AcquiringDevice {
            code: "51".into(),
            message: "отказ".into(),
        },
    );
    assert!(other.error_kind.is_none());
}
