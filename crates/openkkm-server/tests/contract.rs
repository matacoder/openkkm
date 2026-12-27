//! Контрактные тесты HTTP API v1 (`docs/openapi/openkkm-v1.yaml`).
//!
//! * спецификация разбирается и все `$ref` в ней разрешаются;
//! * маршруты роутера и пути спецификации совпадают в обе стороны: новый маршрут без
//!   описания (или описание удалённого маршрута) ломает тест;
//! * эталонные запросы `/Execute` к эмулятору ККТ и терминала проходят валидацию по схеме
//!   запроса, ответы — по схеме `ExecuteResponse` в строгом режиме (незадокументированное
//!   поле ответа — ошибка);
//! * встроенный `/openapi.json` (`src/openapi_v1.json`) совпадает с контрактом v1;
//! * список известных серверу команд совпадает с дискриминатором `ExecuteRequest`
//!   и включает все команды драйверов;
//! * «золотой» снапшот имён и типов полей ответов (`tests/contract/execute_golden.json`)
//!   фиксирует обратную совместимость: удаление, переименование или смена типа поля
//!   ломает тест. Новое поле требует осознанного обновления снапшота:
//!   `OPENKKM_UPDATE_GOLDEN=1 cargo test -p openkkm-server --test contract`.
//!
//! Правила версионирования — `docs/API.md`.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use openkkm_core::config::AppConfig;
use openkkm_server::http::{build_router, AppState};
use openkkm_server::manager::DeviceManager;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tower::ServiceExt;
use yaml_rust2::{Yaml, YamlLoader};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SPEC_YAML: &str = include_str!("../../../docs/openapi/openkkm-v1.yaml");
const HTTP_RS: &str = include_str!("../src/http.rs");
const GOLDEN_JSON: &str = include_str!("contract/execute_golden.json");
const EMBEDDED_SPEC_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/openapi_v1.json");
const GOLDEN_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/contract/execute_golden.json"
);
const UPDATE_GOLDEN_ENV: &str = "OPENKKM_UPDATE_GOLDEN";

const MARKING_CODE: &str = "010463010678999621VI3)2oZSN_nXf\u{001d}91EE06\u{001d}92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk=";

const HTTP_METHODS: [&str; 7] = ["get", "post", "put", "delete", "patch", "head", "options"];

// ---------------------------------------------------------------------------
// Спецификация
// ---------------------------------------------------------------------------

fn yaml_to_json(y: &Yaml) -> Result<Value, String> {
    Ok(match y {
        Yaml::Null => Value::Null,
        Yaml::Boolean(b) => Value::Bool(*b),
        Yaml::Integer(i) => json!(i),
        Yaml::Real(s) => {
            let f = y
                .as_f64()
                .ok_or_else(|| format!("некорректное число в YAML: {s}"))?;
            json!(f)
        }
        Yaml::String(s) => Value::String(s.clone()),
        Yaml::Array(items) => Value::Array(
            items
                .iter()
                .map(yaml_to_json)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Yaml::Hash(hash) => {
            let mut map = Map::new();
            for (k, v) in hash {
                let key = match k {
                    Yaml::String(s) => s.clone(),
                    Yaml::Integer(i) => i.to_string(),
                    Yaml::Boolean(b) => b.to_string(),
                    other => return Err(format!("неподдерживаемый ключ YAML: {other:?}")),
                };
                if map.insert(key.clone(), yaml_to_json(v)?).is_some() {
                    return Err(format!("повторяющийся ключ YAML: {key}"));
                }
            }
            Value::Object(map)
        }
        Yaml::Alias(_) | Yaml::BadValue => {
            return Err("псевдонимы YAML и некорректные значения не поддерживаются".into())
        }
    })
}

fn load_spec() -> Result<Value, String> {
    let docs = YamlLoader::load_from_str(SPEC_YAML).map_err(|e| e.to_string())?;
    let [doc] = docs.as_slice() else {
        return Err(format!(
            "ожидался один YAML-документ, получено {}",
            docs.len()
        ));
    };
    yaml_to_json(doc)
}

/// Операции спецификации: (метод, путь) → описание операции.
fn spec_operations(spec: &Value) -> BTreeMap<(String, String), Value> {
    let mut ops = BTreeMap::new();
    for (path, item) in spec["paths"].as_object().into_iter().flatten() {
        for method in HTTP_METHODS {
            if let Some(op) = item.get(method) {
                ops.insert((method.to_string(), path.clone()), op.clone());
            }
        }
    }
    ops
}

fn is_internal(op: &Value) -> bool {
    op["x-internal"] == json!(true)
}

/// Маршруты из `build_router` (src/http.rs): (метод, путь).
fn router_routes() -> Result<BTreeSet<(String, String)>, String> {
    let start = HTTP_RS
        .find("pub fn build_router")
        .ok_or("в src/http.rs не найдена функция build_router")?;
    let body = &HTTP_RS[start..];
    // Конец функции — первая строка из одной `}` (файл может быть с CRLF).
    let end = body
        .match_indices("\n}")
        .map(|(i, _)| i)
        .find(|&i| matches!(body.as_bytes().get(i + 2), Some(b'\n' | b'\r') | None))
        .ok_or("не найден конец функции build_router")?;
    let body = &body[..end];
    let mut routes = BTreeSet::new();
    let mut rest = body;
    while let Some(pos) = rest.find(".route(") {
        rest = &rest[pos + ".route(".len()..];
        let args = rest.trim_start();
        let Some(args) = args.strip_prefix('"') else {
            return Err("путь маршрута в .route( должен быть строковым литералом".into());
        };
        let (path, tail) = args
            .split_once('"')
            .ok_or("незакрытый строковый литерал пути маршрута")?;
        // Аргументы маршрута — до парной закрывающей скобки.
        let mut depth = 1usize;
        let mut close = None;
        for (i, ch) in tail.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let handlers = &tail[..close.ok_or("незакрытая скобка в .route(")?];
        let mut found = false;
        for method in HTTP_METHODS {
            let needle = format!("{method}(");
            let mut search = handlers;
            while let Some(i) = search.find(&needle) {
                let before = search[..i].chars().next_back();
                if before.is_none_or(|c| !(c.is_alphanumeric() || c == '_')) {
                    routes.insert((method.to_string(), path.to_string()));
                    found = true;
                }
                search = &search[i + needle.len()..];
            }
        }
        if !found {
            return Err(format!("у маршрута {path} не распознан ни один HTTP-метод"));
        }
    }
    Ok(routes)
}

// ---------------------------------------------------------------------------
// Валидатор подмножества JSON Schema 2020-12, которое использует спецификация
// ---------------------------------------------------------------------------

struct Validator<'a> {
    spec: &'a Value,
    /// Строгий режим (ответы сервера): поле объекта, не описанное в схеме, — ошибка.
    strict: bool,
}

impl<'a> Validator<'a> {
    fn resolve(&self, schema: &'a Value) -> Result<&'a Value, String> {
        let mut current = schema;
        for _ in 0..32 {
            let Some(reference) = current.get("$ref").and_then(Value::as_str) else {
                return Ok(current);
            };
            let pointer = reference
                .strip_prefix('#')
                .ok_or_else(|| format!("поддерживаются только локальные $ref: {reference}"))?;
            current = self
                .spec
                .pointer(pointer)
                .ok_or_else(|| format!("$ref не разрешается: {reference}"))?;
        }
        Err("слишком длинная цепочка $ref".into())
    }

    /// Все свойства, описанные схемой (с учётом `$ref` и `allOf`); `None` — разрешены любые.
    fn known_properties(&self, schema: &'a Value) -> Result<Option<BTreeSet<String>>, String> {
        let schema = self.resolve(schema)?;
        let mut names = BTreeSet::new();
        if let Some(extra) = schema.get("additionalProperties") {
            if extra != &json!(false) {
                return Ok(None);
            }
        }
        for name in schema["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, _)| k)
        {
            names.insert(name.clone());
        }
        for part in schema["allOf"].as_array().into_iter().flatten() {
            match self.known_properties(part)? {
                Some(part_names) => names.extend(part_names),
                None => return Ok(None),
            }
        }
        Ok(Some(names))
    }

    fn validate(&self, schema: &'a Value, value: &Value, path: &str) -> Vec<String> {
        let mut errors = Vec::new();
        self.check(schema, value, path, false, &mut errors);
        errors
    }

    fn check(
        &self,
        schema: &'a Value,
        value: &Value,
        path: &str,
        part_of_all_of: bool,
        errors: &mut Vec<String>,
    ) {
        let schema = match self.resolve(schema) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("{path}: {e}"));
                return;
            }
        };
        if let Some(parts) = schema["allOf"].as_array() {
            for part in parts {
                self.check(part, value, path, true, errors);
            }
        }
        if let Some(variants) = schema["oneOf"].as_array() {
            self.check_one_of(schema, variants, value, path, errors);
        }
        if let Some(types) = schema.get("type") {
            let allowed: Vec<&str> = match types {
                Value::String(t) => vec![t.as_str()],
                Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            if !allowed.iter().any(|t| type_matches(t, value)) {
                errors.push(format!(
                    "{path}: тип {} не соответствует схеме {allowed:?}",
                    json_type(value)
                ));
                return;
            }
        }
        if let Some(options) = schema["enum"].as_array() {
            if !options.contains(value) {
                errors.push(format!(
                    "{path}: значение {value} не входит в enum {options:?}"
                ));
            }
        }
        if let Some(expected) = schema.get("const") {
            if expected != value {
                errors.push(format!("{path}: ожидалось {expected}, получено {value}"));
            }
        }
        if let Some(n) = value.as_f64() {
            if schema["minimum"].as_f64().is_some_and(|m| n < m) {
                errors.push(format!("{path}: {n} меньше minimum"));
            }
            if schema["maximum"].as_f64().is_some_and(|m| n > m) {
                errors.push(format!("{path}: {n} больше maximum"));
            }
            if schema["exclusiveMinimum"].as_f64().is_some_and(|m| n <= m) {
                errors.push(format!("{path}: {n} не больше exclusiveMinimum"));
            }
        }
        if let Some(obj) = value.as_object() {
            for name in schema["required"].as_array().into_iter().flatten() {
                if let Some(name) = name.as_str() {
                    if !obj.contains_key(name) {
                        errors.push(format!("{path}: нет обязательного поля {name}"));
                    }
                }
            }
            let props = schema["properties"].as_object();
            for (key, item) in obj {
                if let Some(prop_schema) = props.and_then(|p| p.get(key)) {
                    self.check(prop_schema, item, &format!("{path}.{key}"), false, errors);
                } else if let Some(extra) = schema.get("additionalProperties") {
                    if extra.is_object() {
                        self.check(extra, item, &format!("{path}.{key}"), false, errors);
                    }
                }
            }
            // Для oneOf незнакомые поля проверяет выбранная ветка.
            if !part_of_all_of && schema.get("oneOf").is_none() {
                let closed = schema.get("additionalProperties") == Some(&json!(false));
                if self.strict || closed {
                    match self.known_properties(schema) {
                        Ok(Some(known)) => {
                            for key in obj.keys().filter(|k| !known.contains(*k)) {
                                errors
                                    .push(format!("{path}.{key}: поле не описано в спецификации"));
                            }
                        }
                        Ok(None) => {}
                        Err(e) => errors.push(format!("{path}: {e}")),
                    }
                }
            }
        }
        if let (Some(items), Some(arr)) = (schema.get("items"), value.as_array()) {
            for (i, item) in arr.iter().enumerate() {
                self.check(items, item, &format!("{path}[{i}]"), false, errors);
            }
        }
    }

    fn check_one_of(
        &self,
        schema: &'a Value,
        variants: &'a [Value],
        value: &Value,
        path: &str,
        errors: &mut Vec<String>,
    ) {
        if let Some(disc) = schema.get("discriminator") {
            let Some(prop) = disc["propertyName"].as_str() else {
                errors.push(format!("{path}: discriminator без propertyName"));
                return;
            };
            let Some(tag) = value.get(prop).and_then(Value::as_str) else {
                errors.push(format!("{path}: нет строкового поля-дискриминатора {prop}"));
                return;
            };
            let Some(target) = disc["mapping"].get(tag).and_then(Value::as_str) else {
                errors.push(format!(
                    "{path}: значение {prop}={tag} не описано в спецификации"
                ));
                return;
            };
            match target.strip_prefix('#').and_then(|p| self.spec.pointer(p)) {
                Some(branch) => self.check(branch, value, path, false, errors),
                None => errors.push(format!(
                    "{path}: цель дискриминатора {target} не разрешается"
                )),
            }
            return;
        }
        let matching = variants
            .iter()
            .filter(|v| self.validate(v, value, path).is_empty())
            .count();
        if matching != 1 {
            errors.push(format!(
                "{path}: значение подходит к {matching} вариантам oneOf вместо одного"
            ));
        }
    }
}

impl<'a> Validator<'a> {
    fn schema(&self, name: &str) -> Result<&'a Value, String> {
        self.spec
            .pointer(&format!("/components/schemas/{name}"))
            .ok_or_else(|| format!("в спецификации нет схемы {name}"))
    }
}

fn type_matches(t: &str, v: &Value) -> bool {
    match t {
        "null" => v.is_null(),
        "boolean" => v.is_boolean(),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        "string" => v.is_string(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        _ => false,
    }
}

fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn validate_named(spec: &Value, name: &str, value: &Value, strict: bool) -> Vec<String> {
    let validator = Validator { spec, strict };
    match validator.schema(name) {
        Ok(schema) => validator.validate(schema, value, name),
        Err(e) => vec![e],
    }
}

// ---------------------------------------------------------------------------
// Тестовый сервер с эмуляторами
// ---------------------------------------------------------------------------

fn emulator_app(user: &str, password: &str) -> Result<axum::Router, Box<dyn std::error::Error>> {
    let mut cfg = AppConfig::default();
    cfg.server.allow_emulator = true;
    cfg.server.data_dir = String::new(); // журнал команд в памяти
    let manager = DeviceManager::new(cfg, None)?;
    Ok(build_router(AppState {
        manager,
        updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
        auth_user: user.into(),
        auth_password: password.into(),
        shutdown_tx: None,
    }))
}

struct HttpReply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Value,
}

async fn send(
    app: &axum::Router,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<String>,
) -> Result<HttpReply, Box<dyn std::error::Error>> {
    let mut builder = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let request = match body {
        Some(b) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b))?,
        None => builder.body(Body::empty())?,
    };
    let resp = app.clone().oneshot(request).await?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20).await?;
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok(HttpReply {
        status,
        headers,
        body,
    })
}

// ---------------------------------------------------------------------------
// Эталонные сценарии /Execute
// ---------------------------------------------------------------------------

enum Payload {
    Json(Value),
    Raw(&'static str),
}

struct Scenario {
    name: &'static str,
    path: &'static str,
    payload: Payload,
    /// Запрос соответствует схеме `ExecuteRequest` (намеренно ошибочные — нет).
    valid_request: bool,
    /// Сохранить `UniversalID` ответа для следующих сценариев (`{{UniversalID}}`).
    remember_universal_id: bool,
    /// Опрашивать `GetRezult`, пока исходная команда выполняется.
    poll_until_done: bool,
}

fn sc(name: &'static str, payload: Value) -> Scenario {
    Scenario {
        name,
        path: "/Execute",
        payload: Payload::Json(payload),
        valid_request: true,
        remember_universal_id: false,
        poll_until_done: false,
    }
}

impl Scenario {
    fn invalid(mut self) -> Self {
        self.valid_request = false;
        self
    }
    fn remember(mut self) -> Self {
        self.remember_universal_id = true;
        self
    }
    fn at(mut self, path: &'static str) -> Self {
        self.path = path;
        self
    }
    fn poll(mut self) -> Self {
        self.poll_until_done = true;
        self
    }
}

fn item(name: &str, amount: f64) -> Value {
    json!({"Register": {
        "Name": name, "Quantity": 1, "Price": amount, "Amount": amount, "Tax": 10,
        "SignMethodCalculation": 4, "SignCalculationObject": 1
    }})
}

fn scenarios() -> Vec<Scenario> {
    let sale = json!({
        "Command": "RegisterCheck", "NumDevice": 1, "IdCommand": "contract-sale",
        "IsFiscalCheck": true, "TypeCheck": 0, "CashierName": "Иванова А.С.",
        "Cash": 100.0, "CheckStrings": [item("Хлеб", 100.0)]
    });
    vec![
        sc("01 GetServerData", json!({"Command": "GetServerData"})),
        sc("02 GetDataKKT", json!({"Command": "GetDataKKT", "NumDevice": 1})),
        sc("03 DeviceTest терминал", json!({"Command": "DeviceTest", "NumDevice": 2})),
        sc("04 GetLineLength", json!({"Command": "GetLineLength", "NumDevice": 1})),
        sc("05 List", json!({"Command": "List"})),
        sc("06 OpenShift", json!({
            "Command": "OpenShift", "NumDevice": 1, "IdCommand": "contract-open",
            "CashierName": "Иванова А.С.", "CashierVATIN": "770708389300"
        })),
        sc("07 XReport", json!({"Command": "XReport", "NumDevice": 1, "IdCommand": "contract-x"})),
        sc("08 OfdReport", json!({"Command": "OfdReport", "NumDevice": 1})),
        sc("09 OpenCashDrawer", json!({"Command": "OpenCashDrawer", "NumDevice": 1})),
        sc("10 DepositingCash", json!({"Command": "DepositingCash", "NumDevice": 1, "IdCommand": "contract-in", "Amount": 1000.0})),
        sc("11 PaymentCash", json!({"Command": "PaymentCash", "NumDevice": 1, "IdCommand": "contract-out", "Amount": 100.0})),
        sc("12 GetGoodCodeData", json!({"Command": "GetGoodCodeData", "BarCode": MARKING_CODE})),
        sc("13 ValidationMarkingCode", json!({
            "Command": "ValidationMarkingCode",
            "GoodCodeDatas": [{"Name": "Сыр", "BarCode": MARKING_CODE}]
        })),
        sc("14 RegisterCheck приход наличными", sale.clone()),
        sc("15 RegisterCheck повтор IdCommand", sale),
        sc("16 RegisterCheck конфликт IdCommand", json!({
            "Command": "RegisterCheck", "NumDevice": 1, "IdCommand": "contract-sale", "Cash": 50.0
        })),
        sc("17 RegisterCheck возврат прихода", json!({
            "Command": "RegisterCheck", "NumDevice": 1, "IdCommand": "contract-return",
            "TypeCheck": 1, "Cash": 100.0, "CheckStrings": [item("Хлеб", 100.0)]
        })),
        sc("18 RegisterCheck коррекция прихода", json!({
            "Command": "RegisterCheck", "NumDevice": 1, "IdCommand": "contract-correction",
            "TypeCheck": 2, "CorrectionType": 0, "CorrectionBaseDate": "2026-12-01T00:00:00",
            "CorrectionBaseNumber": "1", "Cash": 100.0, "CheckStrings": [item("Хлеб", 100.0)]
        })),
        sc("19 RegisterCheck оплата картой и маркировка", json!({
            "Command": "RegisterCheck", "NumDevice": 1, "IdCommand": "contract-card-check",
            "TypeCheck": 0, "ElectronicPayment": 250.5, "PayByProcessing": true,
            "NumDeviceByProcessing": 2,
            "CheckStrings": [{"Register": {
                "Name": "Сыр", "Quantity": 1, "Price": 250.5, "Amount": 250.5, "Tax": 10,
                "SignMethodCalculation": 4, "SignCalculationObject": 33, "MeasureOfQuantity": 0,
                "GoodCodeData": {"BarCode": MARKING_CODE}
            }}]
        })),
        sc("20 GetRezult чека с оплатой картой", json!({"Command": "GetRezult", "IdCommand": "contract-card-check"})),
        sc("21 PrintDocument нефискальный", json!({
            "Command": "PrintDocument", "NumDevice": 1,
            "CheckStrings": [{"PrintText": {"Text": "Спасибо за покупку"}}]
        })),
        sc("22 GetDataCheck", json!({"Command": "GetDataCheck", "NumDevice": 1, "FiscalNumber": 0})),
        sc("23 GetCounters", json!({"Command": "GetCounters", "NumDevice": 1})),
        sc("24 PayByPaymentCard", json!({"Command": "PayByPaymentCard", "NumDevice": 2, "IdCommand": "contract-pay", "Amount": 300.0})).remember(),
        sc("25 TransactionDetails", json!({"Command": "TransactionDetails", "NumDevice": 2, "UniversalID": "{{UniversalID}}"})),
        sc("26 ReturnPaymentByPaymentCard", json!({
            "Command": "ReturnPaymentByPaymentCard", "NumDevice": 2, "IdCommand": "contract-refund",
            "Amount": 100.0, "UniversalID": "{{UniversalID}}"
        })),
        sc("27 PayByPaymentCard для отмены", json!({"Command": "PayByPaymentCard", "NumDevice": 2, "IdCommand": "contract-pay-2", "Amount": 50.0})).remember(),
        sc("28 CancelPaymentByPaymentCard", json!({
            "Command": "CancelPaymentByPaymentCard", "NumDevice": 2, "IdCommand": "contract-cancel",
            "UniversalID": "{{UniversalID}}"
        })),
        sc("29 AuthorisationByPaymentCard", json!({"Command": "AuthorisationByPaymentCard", "NumDevice": 2, "IdCommand": "contract-auth", "Amount": 70.0})).remember(),
        sc("30 AuthConfirmationByPaymentCard", json!({
            "Command": "AuthConfirmationByPaymentCard", "NumDevice": 2, "IdCommand": "contract-auth-ok",
            "UniversalID": "{{UniversalID}}"
        })),
        sc("31 EmergencyReversal", json!({"Command": "EmergencyReversal", "NumDevice": 2, "IdCommand": "contract-reversal"})),
        sc("32 TerminalReport", json!({"Command": "TerminalReport", "NumDevice": 2})),
        sc("33 PrintSlipOnTerminal", json!({"Command": "PrintSlipOnTerminal", "NumDevice": 2})),
        sc("34 Settlement", json!({"Command": "Settlement", "NumDevice": 2, "IdCommand": "contract-settle"})),
        sc("35 PrintSlip", json!({"Command": "PrintSlip", "NumDevice": 1, "TopString": "=== СЛИП ===", "NumberCopies": 1})),
        sc("36 PrintSbpQr", json!({"Command": "PrintSbpQr", "NumDevice": 1, "Amount": 10.0, "CodeQR": "https://qr.nspk.ru/AD100004BAL7227F9BNP6K1G3J4K5L6M"})),
        sc("37 KkmRegOfd", json!({
            "Command": "KkmRegOfd", "NumDevice": 1, "IdCommand": "contract-reg",
            "RegKkmOfd": {"Command": "ChangeOFD", "NameOFD": "Эмулятор ОФД"}
        })),
        sc("38 DoAdditionalAction", json!({"Command": "DoAdditionalAction", "NumDevice": 1, "AdditionalActions": "CancelOpenedCheck"})),
        sc("39 CloseShift", json!({"Command": "CloseShift", "NumDevice": 1, "IdCommand": "contract-close", "CashierName": "Иванова А.С."})),
        sc("40 OpenShift вторая смена", json!({"Command": "OpenShift", "NumDevice": 1, "IdCommand": "contract-open-2"})),
        sc("41 CloseShiftWithSettlement", json!({"Command": "CloseShiftWithSettlement", "NumDevice": 1, "IdCommand": "contract-eod"})),
        sc("42 OnOffUnut", json!({"Command": "OnOffUnut", "NumDevice": 2, "OnOff": true})),
        sc("43 Execute/async оплата", json!({"Command": "PayByPaymentCard", "NumDevice": 2, "IdCommand": "contract-async", "Amount": 5.0})).at("/Execute/async"),
        sc("44 GetRezult асинхронной оплаты", json!({"Command": "GetRezult", "IdCommand": "contract-async"})).poll(),
        sc("45 GetRezult неизвестный IdCommand", json!({"Command": "GetRezult", "IdCommand": "contract-missing"})),
        sc("46 GetRezult без IdCommand", json!({"Command": "GetRezult"})).invalid(),
        sc("47 неизвестная команда", json!({"Command": "NoSuchCommand", "NumDevice": 1})).invalid(),
        sc("48 устройство не найдено", json!({"Command": "XReport", "NumDevice": 99})),
        sc("49 GetWeight без весов", json!({"Command": "GetWeight"})),
        sc("50 PayByPaymentCard нулевая сумма", json!({"Command": "PayByPaymentCard", "NumDevice": 2, "Amount": 0})).invalid(),
        Scenario {
            name: "51 некорректный JSON",
            path: "/Execute",
            payload: Payload::Raw("{\"Command\": \"List\","),
            valid_request: false,
            remember_universal_id: false,
            poll_until_done: false,
        },
        sc("52 GetDataKKT терминал", json!({"Command": "GetDataKKT", "NumDevice": 2})),
        sc("53 RegisterCheck карта и цифровой рубль", json!({
            "Command": "RegisterCheck", "NumDevice": 1, "IdCommand": "contract-digital-ruble",
            "TypeCheck": 0, "Cash": 50.0, "ElectronicPayment": 50.0, "PayByProcessing": true,
            "NumDeviceByProcessing": 2, "DigitalRuble": 200.0, "DigitalRubleId": "DR-CONTRACT-1",
            "CheckStrings": [item("Хлеб", 300.0)]
        })),
        sc("54 GetDataCheck чека с цифровым рублём", json!({"Command": "GetDataCheck", "NumDevice": 1, "FiscalNumber": 0})),
        sc("55 RegisterCheck тег 1212 = 34", json!({
            "Command": "RegisterCheck", "NumDevice": 1, "IdCommand": "contract-1212-34",
            "TypeCheck": 0, "DigitalRuble": 100.0,
            "CheckStrings": [{"Register": {
                "Name": "Хлеб", "Quantity": 1, "Price": 100.0, "Amount": 100.0, "Tax": 10,
                "SignMethodCalculation": 4, "SignCalculationObject": 34
            }}]
        })),
    ]
}

/// Поля, значения которых фиксируются в снапшоте вместе с типом.
const PINNED_FIELDS: [&str; 5] = [
    "Command",
    "Status",
    "ErrorKind",
    "Indeterminate",
    "RequiresReconciliation",
];

/// Плоская «форма» JSON: путь поля → типы (и значения для `PINNED_FIELDS`).
fn shape(value: &Value, path: &str, out: &mut BTreeMap<String, BTreeSet<String>>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let child = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                if PINNED_FIELDS.contains(&k.as_str()) && !v.is_object() && !v.is_array() {
                    out.entry(child.clone())
                        .or_default()
                        .insert(format!("{}={v}", json_type(v)));
                } else {
                    out.entry(child.clone())
                        .or_default()
                        .insert(json_type(v).to_string());
                }
                shape(v, &child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                shape(item, &format!("{path}[]"), out);
            }
        }
        _ => {}
    }
}

fn flatten_shape(value: &Value) -> BTreeMap<String, String> {
    let mut raw = BTreeMap::new();
    shape(value, "", &mut raw);
    raw.into_iter()
        .map(|(k, v)| (k, v.into_iter().collect::<Vec<_>>().join("|")))
        .collect()
}

async fn run_scenarios(
    app: &axum::Router,
) -> Result<Vec<(&'static str, Option<Value>, Value)>, Box<dyn std::error::Error>> {
    let mut ctx: HashMap<&str, String> = HashMap::new();
    let mut results = Vec::new();
    for s in scenarios() {
        let (request, body) = match &s.payload {
            Payload::Json(v) => {
                let mut text = v.to_string();
                if let Some(uid) = ctx.get("UniversalID") {
                    text = text.replace("{{UniversalID}}", uid);
                }
                let parsed: Value = serde_json::from_str(&text)?;
                (Some(parsed), text)
            }
            Payload::Raw(raw) => (None, (*raw).to_string()),
        };
        let mut reply = send(app, "POST", s.path, &[], Some(body.clone())).await?;
        if s.poll_until_done {
            for _ in 0..100 {
                if reply.body["Rezult"]["Status"] != json!(1) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                reply = send(app, "POST", s.path, &[], Some(body.clone())).await?;
            }
        }
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "{}: ответ /Execute всегда HTTP 200",
            s.name
        );
        if s.remember_universal_id {
            let uid = reply.body["UniversalID"]
                .as_str()
                .ok_or_else(|| format!("{}: в ответе нет UniversalID", s.name))?;
            ctx.insert("UniversalID", uid.to_string());
        }
        let request = if s.valid_request { request } else { None };
        results.push((s.name, request, reply.body));
    }
    Ok(results)
}

// ---------------------------------------------------------------------------
// Тесты
// ---------------------------------------------------------------------------

#[test]
fn spec_parses_and_all_refs_resolve() -> TestResult {
    let spec = load_spec()?;
    assert!(
        spec["openapi"]
            .as_str()
            .is_some_and(|v| v.starts_with("3.1")),
        "спецификация должна быть OpenAPI 3.1"
    );
    assert!(
        spec["info"]["version"]
            .as_str()
            .is_some_and(|v| v.starts_with("1.")),
        "версия контракта v1 — 1.x.y"
    );
    fn walk(spec: &Value, v: &Value, path: &str, errors: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    if k == "$ref" {
                        let target = child.as_str().and_then(|r| r.strip_prefix('#'));
                        if target.and_then(|p| spec.pointer(p)).is_none() {
                            errors.push(format!("{path}: $ref {child} не разрешается"));
                        }
                    }
                    walk(spec, child, &format!("{path}/{k}"), errors);
                }
            }
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    walk(spec, child, &format!("{path}/{i}"), errors);
                }
            }
            _ => {}
        }
    }
    let mut errors = Vec::new();
    walk(&spec, &spec, "", &mut errors);
    // Каждая цель дискриминатора — одна из веток oneOf.
    for (name, schema) in spec["components"]["schemas"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let Some(mapping) = schema["discriminator"]["mapping"].as_object() else {
            continue;
        };
        let branches: BTreeSet<&str> = schema["oneOf"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["$ref"].as_str())
            .collect();
        for (tag, target) in mapping {
            if !target.as_str().is_some_and(|t| branches.contains(t)) {
                errors.push(format!(
                    "{name}: цель дискриминатора {tag} не входит в oneOf"
                ));
            }
        }
        for branch in &branches {
            if !mapping.values().any(|t| t.as_str() == Some(branch)) {
                errors.push(format!(
                    "{name}: ветка {branch} недостижима через дискриминатор"
                ));
            }
        }
    }
    // У каждой операции есть ответы, а у публичной — описание формата ответа 200.
    for ((method, path), op) in spec_operations(&spec) {
        if !op["responses"].is_object() {
            errors.push(format!("{method} {path}: нет responses"));
        }
        if !is_internal(&op) && op["responses"]["200"].is_null() {
            errors.push(format!(
                "{method} {path}: публичная операция без ответа 200"
            ));
        }
    }
    assert!(
        errors.is_empty(),
        "ошибки спецификации:\n{}",
        errors.join("\n")
    );
    Ok(())
}

#[test]
fn router_routes_match_spec_paths() -> TestResult {
    let spec = load_spec()?;
    let documented: BTreeSet<(String, String)> = spec_operations(&spec).into_keys().collect();
    let routed = router_routes()?;
    assert!(
        routed.len() >= 40,
        "разбор build_router нашёл подозрительно мало маршрутов: {}",
        routed.len()
    );
    let undocumented: Vec<_> = routed.difference(&documented).collect();
    let stale: Vec<_> = documented.difference(&routed).collect();
    assert!(
        undocumented.is_empty(),
        "маршруты без описания в docs/openapi/openkkm-v1.yaml (добавьте их; служебные — с x-internal: true): {undocumented:?}"
    );
    assert!(
        stale.is_empty(),
        "в docs/openapi/openkkm-v1.yaml описаны маршруты, которых нет в роутере: {stale:?}"
    );
    Ok(())
}

#[tokio::test]
async fn documented_operations_exist_in_running_router() -> TestResult {
    let spec = load_spec()?;
    let app = emulator_app("", "")?;
    for (method, path) in spec_operations(&spec).into_keys() {
        let concrete = path
            .replace("{num}", "1")
            .replace("{file}", "x.log")
            .replace("{id}", "x");
        // Недопустимый Host отклоняется проверкой до обработчика: маршрут существует,
        // но ничего не выполняется (никаких побочных эффектов на машине разработчика).
        let reply = send(
            &app,
            &method.to_ascii_uppercase(),
            &concrete,
            &[("Host", "contract.invalid")],
            None,
        )
        .await?;
        let expected = if path == "/health" {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(reply.status, expected, "{method} {path}");
    }
    Ok(())
}

#[tokio::test]
async fn execute_reference_responses_match_schema_and_golden_snapshot() -> TestResult {
    let spec = load_spec()?;
    let app = emulator_app("", "")?;
    let results = run_scenarios(&app).await?;
    let mut errors = Vec::new();
    let mut current: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (name, request, response) in &results {
        if let Some(request) = request {
            for e in validate_named(&spec, "ExecuteRequest", request, false) {
                errors.push(format!("{name}: запрос: {e}"));
            }
        }
        for e in validate_named(&spec, "ExecuteResponse", response, true) {
            errors.push(format!("{name}: ответ: {e}"));
        }
        current.insert((*name).to_string(), flatten_shape(response));
    }
    assert!(
        errors.is_empty(),
        "ответы /Execute не соответствуют docs/openapi/openkkm-v1.yaml:\n{}",
        errors.join("\n")
    );

    // Контрольные значения сценариев, на которые опирается контракт.
    let by_name: HashMap<&str, &Value> = results.iter().map(|(n, _, r)| (*n, r)).collect();
    let status = |name: &str| by_name.get(name).map(|r| r["Status"].clone());
    assert_eq!(status("14 RegisterCheck приход наличными"), Some(json!(0)));
    assert_eq!(
        status("15 RegisterCheck повтор IdCommand"),
        status("14 RegisterCheck приход наличными"),
        "повтор IdCommand возвращает сохранённый ответ"
    );
    assert_eq!(
        by_name
            .get("16 RegisterCheck конфликт IdCommand")
            .map(|r| r["ErrorKind"].clone()),
        Some(json!("IdCommandConflict"))
    );
    assert_eq!(status("43 Execute/async оплата"), Some(json!(1)));
    assert_eq!(status("45 GetRezult неизвестный IdCommand"), Some(json!(3)));
    assert_eq!(status("48 устройство не найдено"), Some(json!(3)));
    assert_eq!(status("51 некорректный JSON"), Some(json!(2)));
    // Запрос отклонён до выполнения: прежний Status и ErrorKind = InvalidRequest.
    let kind = |name: &str| by_name.get(name).map(|r| r["ErrorKind"].clone());
    assert_eq!(status("46 GetRezult без IdCommand"), Some(json!(3)));
    assert_eq!(status("47 неизвестная команда"), Some(json!(2)));
    for name in [
        "46 GetRezult без IdCommand",
        "47 неизвестная команда",
        "51 некорректный JSON",
    ] {
        assert_eq!(kind(name), Some(json!("InvalidRequest")), "{name}");
    }
    // GetDataKKT с номером терминала выполняется на терминале, а не «устройство не найдено».
    assert_eq!(status("52 GetDataKKT терминал"), Some(json!(0)));
    assert_eq!(
        by_name
            .get("52 GetDataKKT терминал")
            .map(|r| r["NumDevice"].clone()),
        Some(json!(2))
    );

    let update = std::env::var(UPDATE_GOLDEN_ENV).is_ok_and(|v| v == "1");
    if update {
        let text = serde_json::to_string_pretty(&current)? + "\n";
        std::fs::write(GOLDEN_PATH, text)?;
        return Ok(());
    }
    let golden: BTreeMap<String, BTreeMap<String, String>> = serde_json::from_str(GOLDEN_JSON)?;
    let mut breaking = Vec::new();
    let mut added = Vec::new();
    for (scenario, fields) in &golden {
        let Some(now) = current.get(scenario) else {
            breaking.push(format!("{scenario}: сценарий удалён"));
            continue;
        };
        for (field, ty) in fields {
            match now.get(field) {
                None => breaking.push(format!(
                    "{scenario}: поле {field} ({ty}) пропало из ответа — удаление или переименование"
                )),
                Some(t) if t != ty => breaking.push(format!(
                    "{scenario}: поле {field}: было {ty}, стало {t}"
                )),
                Some(_) => {}
            }
        }
        for (field, ty) in now {
            if !fields.contains_key(field) {
                added.push(format!("{scenario}: новое поле {field} ({ty})"));
            }
        }
    }
    for scenario in current.keys().filter(|k| !golden.contains_key(*k)) {
        added.push(format!("{scenario}: новый сценарий"));
    }
    assert!(
        breaking.is_empty(),
        "ЛОМАЮЩЕЕ изменение ответов /Execute относительно tests/contract/execute_golden.json \
         (нарушен контракт v1, см. docs/API.md):\n{}",
        breaking.join("\n")
    );
    assert!(
        added.is_empty(),
        "ответы /Execute изменились без обновления снапшота. Если изменение намеренное и не \
         ломающее — опишите поле в docs/openapi/openkkm-v1.yaml и обновите снапшот: \
         {UPDATE_GOLDEN_ENV}=1 cargo test -p openkkm-server --test contract\n{}",
        added.join("\n")
    );
    Ok(())
}

#[test]
fn spec_examples_match_request_schema() -> TestResult {
    let spec = load_spec()?;
    let examples = spec
        .pointer("/components/requestBodies/Execute/content/application~1json/examples")
        .and_then(Value::as_object)
        .ok_or("нет примеров запросов /Execute")?;
    assert!(examples.len() >= 10);
    let mut errors = Vec::new();
    for (name, example) in examples {
        for e in validate_named(&spec, "ExecuteRequest", &example["value"], false) {
            errors.push(format!("пример {name}: {e}"));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    Ok(())
}

/// Каждая команда из дискриминатора `ExecuteRequest` обрабатывается сервером или драйвером.
#[test]
fn documented_commands_are_handled_by_server_or_drivers() -> TestResult {
    let spec = load_spec()?;
    let sources = [
        include_str!("../src/manager.rs"),
        include_str!("../src/peripherals.rs"),
        include_str!("../../openkkm-driver-atol/src/lib.rs"),
        include_str!("../../openkkm-driver-shtrih/src/lib.rs"),
        include_str!("../../openkkm-driver-inpas/src/lib.rs"),
        include_str!("../../openkkm-driver-sberbank/src/lib.rs"),
        include_str!("../../openkkm-driver-emulator/src/kkt.rs"),
        include_str!("../../openkkm-driver-emulator/src/gate.rs"),
    ]
    .concat();
    let mapping = spec
        .pointer("/components/schemas/ExecuteRequest/discriminator/mapping")
        .and_then(Value::as_object)
        .ok_or("нет дискриминатора ExecuteRequest")?;
    assert!(mapping.len() >= 40);
    let missing: Vec<&String> = mapping
        .keys()
        .filter(|cmd| !sources.contains(&format!("\"{cmd}\"")))
        .collect();
    assert!(
        missing.is_empty(),
        "команды описаны в спецификации, но не найдены в коде сервера и драйверов: {missing:?}"
    );
    Ok(())
}

/// Встроенный `/openapi.json` — контракт v1 из `docs/openapi/openkkm-v1.yaml`, переведённый
/// в JSON (`src/openapi_v1.json`). Обновление: `OPENKKM_UPDATE_GOLDEN=1`.
#[test]
fn embedded_openapi_json_matches_yaml() -> TestResult {
    let spec = load_spec()?;
    if std::env::var(UPDATE_GOLDEN_ENV).is_ok_and(|v| v == "1") {
        std::fs::write(
            EMBEDDED_SPEC_PATH,
            serde_json::to_string_pretty(&spec)? + "\n",
        )?;
        return Ok(());
    }
    let embedded: Value = serde_json::from_str(openkkm_server::swagger::OPENAPI_V1_JSON)?;
    assert!(
        embedded == spec,
        "src/openapi_v1.json отстал от docs/openapi/openkkm-v1.yaml: \
         {UPDATE_GOLDEN_ENV}=1 cargo test -p openkkm-server --test contract"
    );
    // Отдаётся тот же документ, меняется только адрес сервера.
    let mut served = openkkm_server::swagger::openapi_spec(5893)?;
    served["servers"] = spec["servers"].clone();
    assert!(
        served == spec,
        "/openapi.json отличается от контракта не только адресом"
    );
    Ok(())
}

/// Команды, которые сервер пропускает к устройству, — ровно команды контракта; каждая
/// команда, которую обрабатывает хоть один драйвер, в этом списке (иначе её отклонил бы
/// сервер с `ErrorKind = InvalidRequest`).
#[test]
fn known_commands_match_spec_and_drivers() -> TestResult {
    let spec = load_spec()?;
    let mapping: BTreeSet<String> = spec
        .pointer("/components/schemas/ExecuteRequest/discriminator/mapping")
        .and_then(Value::as_object)
        .ok_or("нет дискриминатора ExecuteRequest")?
        .keys()
        .cloned()
        .collect();
    let known: BTreeSet<String> = openkkm_server::manager::KNOWN_COMMANDS
        .iter()
        .map(|c| (*c).to_string())
        .collect();
    assert_eq!(
        known, mapping,
        "KNOWN_COMMANDS и дискриминатор ExecuteRequest расходятся"
    );
    let drivers = [
        ("peripherals.rs", include_str!("../src/peripherals.rs")),
        ("atol", include_str!("../../openkkm-driver-atol/src/lib.rs")),
        (
            "shtrih",
            include_str!("../../openkkm-driver-shtrih/src/lib.rs"),
        ),
        (
            "inpas",
            include_str!("../../openkkm-driver-inpas/src/lib.rs"),
        ),
        (
            "sberbank",
            include_str!("../../openkkm-driver-sberbank/src/lib.rs"),
        ),
        (
            "kkt-emulator",
            include_str!("../../openkkm-driver-emulator/src/kkt.rs"),
        ),
        (
            "gate-emulator",
            include_str!("../../openkkm-driver-emulator/src/gate.rs"),
        ),
    ];
    let mut unknown = Vec::new();
    for (name, source) in drivers {
        let commands = driver_match_commands(source);
        assert!(
            !commands.is_empty(),
            "{name}: не найден разбор команд драйвера"
        );
        unknown.extend(
            commands
                .into_iter()
                .filter(|c| !known.contains(c))
                .map(|c| format!("{name}: {c}")),
        );
    }
    assert!(
        unknown.is_empty(),
        "драйверы обрабатывают команды, которых нет в KNOWN_COMMANDS и контракте: {unknown:?}"
    );
    Ok(())
}

/// Имена команд из веток `match`, завершающихся `other => Err(UnsupportedCommand)`.
fn driver_match_commands(source: &str) -> BTreeSet<String> {
    let lines: Vec<&str> = source.lines().collect();
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut out = BTreeSet::new();
    for (end, line) in lines.iter().enumerate() {
        if !line.contains("other => Err(OpenKkmError::UnsupportedCommand") {
            continue;
        }
        let arm = indent(line);
        let Some(start) = (0..end)
            .rev()
            .find(|&i| lines[i].contains("match ") && indent(lines[i]) + 4 == arm)
        else {
            continue;
        };
        let mut in_pattern = false;
        for l in &lines[start + 1..end] {
            let t = l.trim();
            if indent(l) == arm && (t.starts_with('"') || t.starts_with('|')) {
                in_pattern = true;
            }
            if in_pattern && (t.starts_with('"') || t.starts_with('|')) {
                let pattern = t.split("=>").next().unwrap_or_default();
                for part in pattern.split('"').skip(1).step_by(2) {
                    if part.chars().all(|c| c.is_ascii_alphabetic()) && !part.is_empty() {
                        out.insert(part.to_string());
                    }
                }
            }
            if t.contains("=>") {
                in_pattern = false;
            }
        }
    }
    out
}

#[tokio::test]
async fn http_level_contract() -> TestResult {
    let spec = load_spec()?;
    let app = emulator_app("", "")?;

    // /health: без авторизации, фиксированная форма.
    let health = send(&app, "GET", "/health", &[], None).await?;
    assert_eq!(health.status, StatusCode::OK);
    assert_eq!(
        validate_named(&spec, "Health", &health.body, true),
        Vec::<String>::new()
    );

    // /api/alerts: форма списка предупреждений.
    let alerts = send(&app, "GET", "/api/alerts", &[], None).await?;
    assert_eq!(alerts.status, StatusCode::OK);
    assert_eq!(
        validate_named(&spec, "AlertList", &alerts.body, true),
        Vec::<String>::new()
    );

    // Совместимость разбора: BOM, числа строкой, числовой IdCommand.
    let bom = send(
        &app,
        "POST",
        "/Execute",
        &[],
        Some("\u{feff}{\"Command\":\"List\"}".into()),
    )
    .await?;
    assert_eq!(
        bom.body["Status"],
        json!(0),
        "BOM в начале тела допускается"
    );
    let lenient = send(
        &app,
        "POST",
        "/Execute",
        &[],
        Some(r#"{"Command":"GetDataKKT","NumDevice":"1","IdCommand":12345}"#.into()),
    )
    .await?;
    assert_eq!(lenient.body["Status"], json!(0));
    assert_eq!(lenient.body["NumDevice"], json!(1));
    assert_eq!(lenient.body["IdCommand"], json!("12345"));

    // Неизвестная команда отклоняется сервером до устройства (Status=2, InvalidRequest);
    // при неверном адресе устройства — как и прежде, Status=3.
    let unknown = send(
        &app,
        "POST",
        "/Execute",
        &[],
        Some(r#"{"Command":"NoSuchCommand","NumDevice":1,"IdCommand":"contract-unknown"}"#.into()),
    )
    .await?;
    assert_eq!(unknown.body["Status"], json!(2));
    assert_eq!(unknown.body["ErrorKind"], json!("InvalidRequest"));
    assert_eq!(unknown.body["IdCommand"], json!("contract-unknown"));
    let text = unknown.body["Error"].as_str().unwrap_or_default();
    assert!(
        text.contains("не поддерживается") && text.contains("неизвестная команда NoSuchCommand"),
        "{text}"
    );
    let unknown_missing = send(
        &app,
        "POST",
        "/Execute",
        &[],
        Some(r#"{"Command":"NoSuchCommand","NumDevice":99}"#.into()),
    )
    .await?;
    assert_eq!(unknown_missing.body["Status"], json!(3));
    // Неверный тип поля и отсутствие Command — Status=2, InvalidRequest.
    for raw in [
        r#"{"Command":"XReport","NumDevice":[1]}"#,
        r#"{"NumDevice":1}"#,
    ] {
        let bad = send(&app, "POST", "/Execute", &[], Some(raw.into())).await?;
        assert_eq!(bad.body["Status"], json!(2), "{raw}");
        assert_eq!(bad.body["ErrorKind"], json!("InvalidRequest"), "{raw}");
    }
    // GetDataKKT без номера — по-прежнему ККТ.
    let default_kkt = send(
        &app,
        "POST",
        "/Execute",
        &[],
        Some(r#"{"Command":"GetDataKKT"}"#.into()),
    )
    .await?;
    assert_eq!(default_kkt.body["Status"], json!(0));
    assert_eq!(default_kkt.body["NumDevice"], json!(1));

    // Чужой Origin — 401 с телом ExecuteResponse; без пароля — без WWW-Authenticate (иначе
    // браузер показал бы окно ввода пароля). Origin этого компьютера — разрешён (CORS).
    let foreign = send(
        &app,
        "POST",
        "/Execute",
        &[("Origin", "https://contract.invalid")],
        Some(r#"{"Command":"List"}"#.into()),
    )
    .await?;
    assert_eq!(foreign.status, StatusCode::UNAUTHORIZED);
    assert_eq!(foreign.body["Status"], json!(2));
    assert!(
        foreign.headers.get(header::WWW_AUTHENTICATE).is_none(),
        "без пароля отказ по Origin не запрашивает Basic Auth"
    );
    assert_eq!(
        validate_named(&spec, "ExecuteResponse", &foreign.body, true),
        Vec::<String>::new()
    );
    let local = send(
        &app,
        "POST",
        "/Execute",
        &[("Origin", "http://localhost:3000")],
        Some(r#"{"Command":"List"}"#.into()),
    )
    .await?;
    assert_eq!(local.status, StatusCode::OK);
    assert_eq!(
        local
            .headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("http://localhost:3000")
    );

    // Недопустимый Host — 403 с телом ExecuteResponse.
    let bad_host = send(
        &app,
        "POST",
        "/Execute",
        &[("Host", "contract.invalid")],
        Some(r#"{"Command":"List"}"#.into()),
    )
    .await?;
    assert_eq!(bad_host.status, StatusCode::FORBIDDEN);
    assert_eq!(
        validate_named(&spec, "ExecuteResponse", &bad_host.body, true),
        Vec::<String>::new()
    );

    // Изменяющий запрос /api/* из браузера без CSRF-токена — 403.
    let csrf = send(
        &app,
        "POST",
        "/api/autostart",
        &[
            ("Origin", "http://localhost:5893"),
            ("Host", "localhost:5893"),
        ],
        Some(r#"{"enabled":false}"#.into()),
    )
    .await?;
    assert_eq!(csrf.status, StatusCode::FORBIDDEN);

    // С паролем: /Execute без Basic Auth — 401 и WWW-Authenticate; /health — без авторизации.
    let secured = emulator_app("admin", "contract-secret")?;
    let denied = send(
        &secured,
        "POST",
        "/Execute",
        &[],
        Some(r#"{"Command":"List"}"#.into()),
    )
    .await?;
    assert_eq!(denied.status, StatusCode::UNAUTHORIZED);
    assert!(denied
        .headers
        .get(header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("Basic")));
    assert_eq!(
        validate_named(&spec, "ExecuteResponse", &denied.body, true),
        Vec::<String>::new()
    );
    let token = base64_basic("admin", "contract-secret");
    let allowed = send(
        &secured,
        "POST",
        "/Execute",
        &[("Authorization", token.as_str())],
        Some(r#"{"Command":"List"}"#.into()),
    )
    .await?;
    assert_eq!(allowed.status, StatusCode::OK);
    assert_eq!(allowed.body["Status"], json!(0));
    // С паролем отказ по Origin сохраняет WWW-Authenticate.
    let foreign_secured = send(
        &secured,
        "POST",
        "/Execute",
        &[
            ("Origin", "https://contract.invalid"),
            ("Authorization", token.as_str()),
        ],
        Some(r#"{"Command":"List"}"#.into()),
    )
    .await?;
    assert_eq!(foreign_secured.status, StatusCode::UNAUTHORIZED);
    assert!(foreign_secured
        .headers
        .get(header::WWW_AUTHENTICATE)
        .is_some());
    let open_health = send(&secured, "GET", "/health", &[], None).await?;
    assert_eq!(open_health.status, StatusCode::OK);
    Ok(())
}

fn base64_basic(user: &str, password: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

/// Сам валидатор отличает корректные и некорректные значения (защита от «всегда зелёного» теста).
#[test]
fn validator_rejects_contract_violations() -> TestResult {
    let spec = load_spec()?;
    let ok = json!({
        "Command": "List", "Error": "", "Warning": "", "Message": "",
        "Status": 0, "IdCommand": "", "NumDevice": 0
    });
    assert_eq!(
        validate_named(&spec, "ExecuteResponse", &ok, true),
        Vec::<String>::new()
    );
    let mut missing = ok.clone();
    if let Some(obj) = missing.as_object_mut() {
        obj.remove("Status");
    }
    assert!(!validate_named(&spec, "ExecuteResponse", &missing, true).is_empty());
    let mut wrong_type = ok.clone();
    wrong_type["NumDevice"] = json!("1");
    assert!(!validate_named(&spec, "ExecuteResponse", &wrong_type, true).is_empty());
    let mut unknown = ok.clone();
    unknown["Surprise"] = json!(1);
    assert!(!validate_named(&spec, "ExecuteResponse", &unknown, true).is_empty());
    assert!(validate_named(&spec, "ExecuteResponse", &unknown, false).is_empty());
    let mut bad_status = ok;
    bad_status["Status"] = json!(9);
    assert!(!validate_named(&spec, "ExecuteResponse", &bad_status, true).is_empty());
    assert!(!validate_named(
        &spec,
        "ExecuteRequest",
        &json!({"Command": "NoSuchCommand"}),
        false
    )
    .is_empty());
    assert!(!validate_named(
        &spec,
        "ExecuteRequest",
        &json!({"Command": "GetRezult"}),
        false
    )
    .is_empty());
    assert!(validate_named(
        &spec,
        "ExecuteRequest",
        &json!({"Command": "GetRezult", "IdCommand": 7}),
        false
    )
    .is_empty());
    Ok(())
}
