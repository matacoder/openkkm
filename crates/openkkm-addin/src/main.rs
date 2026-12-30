use clap::Parser;
use openkkm_core::api::{CommandResponse, ExecuteStatus, AUTO_ID_HEADER};
use serde_json::json;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

/// ID расширения OpenKKM (вычисляется из ключа в manifest.json, см. openkkm-server/browsers.rs).
pub const OPENKKM_EXTENSION_ID: &str = "gfgegkbibglpojnficdeadglobcinlkf";

const MAX_NATIVE_MSG_LEN: usize = 400_000;

/// Максимальный размер ответа хоста браузеру (ограничение Native Messaging — 1 МБ).
pub const MAX_RESPONSE_LEN: usize = 1024 * 1024;

/// Предельный размер ответа сервера, который хост читает целиком (крупный слип); больший
/// ответ не читается — исход неизвестен (`Status=1`), а не ошибка.
pub const MAX_SERVER_RESPONSE_LEN: usize = 16 * 1024 * 1024;

/// HTTP-тайм-аут сервера для `/Execute`, с (`openkkm-server`: `EXECUTE_HTTP_TIMEOUT_SECS` =
/// `MAX_COMMAND_TIMEOUT_SECS` 3600 + 60 + 30). Команда может выполняться до этого времени.
pub const SERVER_EXECUTE_TIMEOUT_SECS: u64 = 3600 + 60 + 30;

/// Тайм-аут ожидания ответа сервера: не меньше серверного, чтобы ответ «выполняется»
/// или результат сервера дошёл до расширения раньше, чем хост прервёт ожидание.
pub const ADDIN_REQUEST_TIMEOUT: Duration = Duration::from_secs(SERVER_EXECUTE_TIMEOUT_SECS + 30);
const _: () = assert!(SERVER_EXECUTE_TIMEOUT_SECS > 3600);

#[derive(Parser)]
#[command(
    name = "openkkm-addin",
    version,
    about = "Native Messaging host for Chrome/Firefox extensions forwarding to OpenKKM HTTP bridge"
)]
struct Cli {
    /// Target OpenKKM HTTP Execute endpoint
    #[arg(
        long,
        default_value = "http://127.0.0.1:5893/Execute",
        env = "OPENKKM_URL"
    )]
    url: String,

    /// Логин Basic Auth сервера OpenKKM (иначе берётся из конфигурации)
    #[arg(long, env = "OPENKKM_AUTH_USER")]
    auth_user: Option<String>,

    /// Пароль Basic Auth сервера OpenKKM (иначе берётся из конфигурации)
    #[arg(long, env = "OPENKKM_AUTH_PASSWORD", hide_env_values = true)]
    auth_password: Option<String>,

    /// Путь к openkkm.toml (по умолчанию — рядом с программой)
    #[arg(long, env = "OPENKKM_CONFIG")]
    config: Option<PathBuf>,

    /// Generate Chrome and Firefox Native Messaging manifests in the specified directory
    #[arg(long)]
    write_manifests: Option<PathBuf>,

    /// Native Messaging host name used inside generated manifests
    #[arg(long, default_value = "org.openkkm.bridge")]
    host_name: String,

    /// Allowed Chrome extension origins (repeatable)
    #[arg(long)]
    allowed_origin: Vec<String>,

    /// Allowed Firefox extension IDs (repeatable)
    #[arg(long)]
    allowed_extension: Vec<String>,

    /// Дескриптор окна, который Chrome передаёт хосту на Windows (не используется)
    #[arg(long = "parent-window", hide = true)]
    parent_window: Option<String>,

    /// Источник вызывающего расширения (`chrome-extension://…/`) или путь к манифесту
    /// Firefox — браузер передаёт их позиционными аргументами (не используются)
    #[arg(hide = true, num_args = 0..)]
    caller: Vec<String>,
}

/// Учётные данные Basic Auth: аргументы/переменные окружения, иначе `[server]` из openkkm.toml.
fn resolve_credentials(cli: &Cli) -> Option<(String, String)> {
    if cli.auth_user.is_some() || cli.auth_password.is_some() {
        let user = cli.auth_user.clone().unwrap_or_default();
        let pass = cli.auth_password.clone().unwrap_or_default();
        return (!user.is_empty() || !pass.is_empty()).then_some((user, pass));
    }
    let path = cli.config.clone().or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|d| d.join("openkkm.toml")))
    })?;
    let cfg = openkkm_core::AppConfig::load_or_default(&path).ok()?;
    let (user, pass) = (cfg.server.auth_user, cfg.server.auth_password);
    (!user.is_empty() || !pass.is_empty()).then_some((user, pass))
}

/// Значение заголовка `Authorization` для Basic Auth.
pub fn basic_auth_header(user: &str, pass: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

fn error_json(message: String) -> Vec<u8> {
    let err_resp = CommandResponse::error("", "", 0, ExecuteStatus::Error, message);
    serde_json::to_vec(&err_resp).unwrap_or_default()
}

/// Строковое поле запроса; `IdCommand` может быть и числом (учётная система передаёт число).
fn request_field(parsed: &serde_json::Value, name: &str) -> String {
    match parsed.get(name) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Тело запроса без всех начальных UTF-8 BOM: сервер OpenKKM снимает их той же функцией,
/// поэтому и хост разбирает запрос так же — иначе денежная команда с BOM ушла бы без
/// присвоенного IdCommand.
fn strip_bom(body: &[u8]) -> &[u8] {
    openkkm_core::api::strip_leading_boms(body)
}

/// Команда, IdCommand и NumDevice запроса — для ответа хоста без ответа сервера.
fn request_identity(request: &[u8]) -> (String, String, u32) {
    let parsed: serde_json::Value = serde_json::from_slice(strip_bom(request)).unwrap_or_default();
    let num = parsed
        .get("NumDevice")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    (
        request_field(&parsed, "Command"),
        request_field(&parsed, "IdCommand"),
        num,
    )
}

/// Ответ при тайм-ауте ожидания сервера: запрос отправлен и, возможно, выполняется —
/// Status=1 с IdCommand из запроса (если был), чтобы учётная система опросила GetRezult,
/// а не повторила операцию.
pub fn still_running_json(request: &[u8]) -> Vec<u8> {
    let (command, id, num) = request_identity(request);
    let mut resp = CommandResponse::ok(command, id.clone(), num);
    resp.status = ExecuteStatus::Run;
    resp.indeterminate = true;
    resp.message = if id.is_empty() {
        "Запрос выполняется, ответ сервера OpenKKM не получен: опросите GetRezult. \
         Передавайте IdCommand, чтобы результат можно было запросить"
            .into()
    } else {
        format!(
            "Запрос выполняется, ответ сервера OpenKKM не получен: опросите GetRezult с IdCommand={id}"
        )
    };
    serde_json::to_vec(&resp).unwrap_or_default()
}

/// Команды, повтор которых с новым IdCommand может дать второй чек или второе списание
/// (тот же перечень, что и в сервере OpenKKM).
pub fn is_money_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "RegisterCheck"
            | "PayBySbp"
            | "CreateSbpQr"
            | "PayByPaymentCard"
            | "ReturnPaymentByPaymentCard"
            | "CancelPaymentByPaymentCard"
            | "AuthorisationByPaymentCard"
            | "AuthConfirmationByPaymentCard"
            | "CancelAuthorisationByPaymentCard"
            | "EmergencyReversal"
            | "DepositingCash"
            | "PaymentCash"
    )
}

/// Запрос, подготовленный к отправке серверу.
pub struct PreparedRequest {
    pub body: Vec<u8>,
    /// IdCommand сгенерирован хостом (передаётся заголовок [`AUTO_ID_HEADER`]): сервер
    /// распознаёт повтор такого запроса по отпечатку тела, как запрос без IdCommand.
    pub auto_id: bool,
}

/// Есть ли в запросе IdCommand учётной системы: непустая строка или число.
fn has_client_id(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    match obj.get("IdCommand") {
        Some(serde_json::Value::String(id)) => !id.trim().is_empty(),
        Some(serde_json::Value::Number(_)) => true,
        _ => false,
    }
}

/// IdCommand задан, но не строкой и не целым числом (boolean, объект, массив, дробное
/// число): сервер такой запрос отклоняет, хост — тоже, а не подменяет идентификатор.
fn has_invalid_id(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    match obj.get("IdCommand") {
        None | Some(serde_json::Value::Null | serde_json::Value::String(_)) => false,
        Some(serde_json::Value::Number(n)) => !(n.is_i64() || n.is_u64()),
        Some(_) => true,
    }
}

/// Ответ на запрос с некорректным IdCommand: `Status=2`, запрос серверу не отправлялся.
fn invalid_id_json(obj: &serde_json::Map<String, serde_json::Value>) -> Vec<u8> {
    let command = obj
        .get("Command")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let num = obj
        .get("NumDevice")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let mut resp = CommandResponse::error(
        command,
        "",
        num,
        ExecuteStatus::Error,
        "Некорректный IdCommand: должен быть строкой или целым числом. Команда не выполнялась",
    );
    resp.error_kind = Some(openkkm_core::api::ERROR_KIND_INVALID.into());
    serde_json::to_vec(&resp).unwrap_or_default()
}

/// Подготавливает запрос к отправке: денежной команде без `IdCommand` присваивается
/// идентификатор ДО отправки, чтобы при обрыве связи вернуть его учётной системе для опроса
/// `GetRezult` (а не допустить повтор операции с новым идентификатором). Существующий
/// IdCommand (строка или число) не заменяется никогда; некорректный (boolean, объект,
/// массив) — `Err` с готовым ответом `Status=2`, запрос не отправляется.
pub fn prepare_request(msg: Vec<u8>) -> Result<PreparedRequest, Vec<u8>> {
    let keep = |body| {
        Ok(PreparedRequest {
            body,
            auto_id: false,
        })
    };
    let Ok(serde_json::Value::Object(mut obj)) =
        serde_json::from_slice::<serde_json::Value>(strip_bom(&msg))
    else {
        return keep(msg);
    };
    if has_invalid_id(&obj) {
        return Err(invalid_id_json(&obj));
    }
    let is_money = obj
        .get("Command")
        .and_then(serde_json::Value::as_str)
        .is_some_and(is_money_command);
    if !is_money || has_client_id(&obj) {
        return keep(msg);
    }
    obj.insert(
        "IdCommand".into(),
        serde_json::Value::String(format!("addin-{}", uuid::Uuid::new_v4())),
    );
    match serde_json::to_vec(&serde_json::Value::Object(obj)) {
        Ok(body) => Ok(PreparedRequest {
            body,
            auto_id: true,
        }),
        Err(_) => keep(msg),
    }
}

/// Ответ при обрыве связи ПОСЛЕ начала отправки запроса (запись тела, чтение или разбор
/// ответа): сервер мог принять и выполнить команду, поэтому `Status=1` + `Indeterminate`
/// и IdCommand из запроса — учётная система опрашивает `GetRezult`, а не повторяет операцию.
pub fn connection_lost_json(request: &[u8], reason: &str) -> Vec<u8> {
    let (command, id, num) = request_identity(request);
    let mut resp = CommandResponse::ok(command, id.clone(), num);
    resp.status = ExecuteStatus::Run;
    resp.indeterminate = true;
    resp.error_kind = Some(openkkm_core::api::ERROR_KIND_INDETERMINATE.into());
    resp.error = format!(
        "Связь с сервером OpenKKM прервана после отправки запроса, исход неизвестен: {reason}"
    );
    resp.message = if id.is_empty() {
        "Связь с сервером прервана: не повторяйте операцию, опросите GetRezult \
         и выполните сверку с ККТ/терминалом"
            .into()
    } else {
        format!(
            "Связь с сервером прервана, опросите GetRezult с тем же IdCommand={id}. \
             Не повторяйте операцию с новым IdCommand"
        )
    };
    serde_json::to_vec(&resp).unwrap_or_default()
}

/// Отправляет запрос расширения серверу и возвращает ответ для браузера.
///
/// Ошибка до отправки (соединение не установлено) — `Status=2`: команда точно не дошла.
/// Любая ошибка после начала отправки — `Status=1` + `Indeterminate` с IdCommand запроса
/// (денежной команде он присваивается заранее, см. [`prepare_request`]).
pub async fn forward(
    client: &reqwest::Client,
    url: &str,
    auth: Option<&str>,
    msg: Vec<u8>,
) -> Vec<u8> {
    let PreparedRequest { body: msg, auto_id } = match prepare_request(msg) {
        Ok(prepared) => prepared,
        Err(rejected) => return rejected,
    };
    let mut request = client
        .post(url)
        .header("Content-Type", "application/json; charset=UTF-8")
        .body(msg.clone());
    if auto_id {
        request = request.header(AUTO_ID_HEADER, "1");
    }
    if let Some(value) = auth {
        request = request.header("Authorization", value);
    }
    match request.send().await {
        Ok(resp) => read_limited(resp, &msg).await,
        // Соединение не установлено (или запрос не сформирован) — до сервера не дошёл.
        Err(e) if e.is_connect() || e.is_builder() => {
            error_json(format!("Сервер OpenKKM недоступен ({url}): {e}"))
        }
        Err(e) if e.is_timeout() => still_running_json(&msg),
        // Запрос (частично) отправлен, ответ не получен — исход неизвестен.
        Err(e) => connection_lost_json(&msg, &e.to_string()),
    }
}

/// Пометка вместо поля, не поместившегося в сообщение браузеру.
const OMITTED_SLIP: &str = "слип не передан, слишком большой — получите через GetRezult/печать";
const OMITTED_FIELD: &str =
    "значение не передано, слишком большое для браузерного расширения — получите через GetRezult";
/// Строки короче этого не урезаются: реквизиты ответа (Status, IdCommand, суммы, RRN) малы.
const SHRINK_MIN_FIELD_LEN: usize = 256;

/// Служебные поля и реквизиты операции, которые при урезании ответа не трогаются ни на
/// каком уровне вложенности (в том числе в `RezultProcessing` и `Rezult`): по ним учётная
/// система сопоставляет ответ с командой и узнаёт исход операции.
const PROTECTED_FIELDS: &[&str] = &[
    "IdCommand",
    "Status",
    "Error",
    "Command",
    "NumDevice",
    "ErrorKind",
    "Indeterminate",
    "RequiresReconciliation",
    "Warning",
    "CheckNumber",
    "SessionNumber",
    "SessionCheckNumber",
    "QRCode",
    "FiscalNumber",
    "FiscalDocumentNumber",
    "FiscalSign",
    "RRN",
    "RRNCode",
    "UniversalID",
    "AuthorizationCode",
    "Amount",
];

fn is_protected(path: &[serde_json::Value]) -> bool {
    path.iter()
        .filter_map(serde_json::Value::as_str)
        .any(|k| PROTECTED_FIELDS.contains(&k))
}

/// Массивы ответа (строки слипа, данные чека): длина в JSON и путь к ним.
fn arrays(
    value: &serde_json::Value,
    path: &mut Vec<serde_json::Value>,
    out: &mut Vec<(usize, Vec<serde_json::Value>)>,
) {
    if let serde_json::Value::Object(map) = value {
        for (k, v) in map {
            path.push(serde_json::Value::String(k.clone()));
            if v.is_array() {
                if !is_protected(path) {
                    out.push((encoded_len(v), path.clone()));
                }
            } else {
                arrays(v, path, out);
            }
            path.pop();
        }
    }
}

/// Крупные строки ответа (не короче [`SHRINK_MIN_FIELD_LEN`]): длина в JSON и путь к ним.
/// Служебные поля ([`PROTECTED_FIELDS`]) не учитываются.
fn large_strings(
    value: &serde_json::Value,
    path: &mut Vec<serde_json::Value>,
    out: &mut Vec<(usize, Vec<serde_json::Value>)>,
) {
    match value {
        serde_json::Value::String(s) if s.len() >= SHRINK_MIN_FIELD_LEN => {
            if !is_protected(path) {
                out.push((encoded_len(value), path.clone()));
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                path.push(serde_json::Value::String(k.clone()));
                large_strings(v, path, out);
                path.pop();
            }
        }
        serde_json::Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                path.push(serde_json::Value::from(i));
                large_strings(v, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

fn value_at<'a>(
    value: &'a mut serde_json::Value,
    path: &[serde_json::Value],
) -> Option<&'a mut serde_json::Value> {
    path.iter().try_fold(value, |cur, key| match key {
        serde_json::Value::String(k) => cur.get_mut(k.as_str()),
        serde_json::Value::Number(i) => cur.get_mut(usize::try_from(i.as_u64()?).ok()?),
        _ => None,
    })
}

fn encoded_len(value: &serde_json::Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |v| v.len())
}

fn append_warning(value: &mut serde_json::Value, note: &str) {
    if let Some(obj) = value.as_object_mut() {
        let prev = obj
            .get("Warning")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let text = if prev.is_empty() {
            note.to_owned()
        } else {
            format!("{note}. {prev}")
        };
        obj.insert("Warning".into(), serde_json::Value::String(text));
    }
}

/// Урезает разобранный ответ сервера до лимита сообщения Native Messaging (1 МиБ):
/// сначала целиком отбрасываются массивы (строки слипа, данные чека), затем крупные строки
/// заменяются пометкой — от самых длинных. Служебные поля и реквизиты операции
/// ([`PROTECTED_FIELDS`]) не урезаются никогда: учётная система не принимает выполненную
/// операцию за ошибку и сопоставляет ответ с командой.
pub fn shrink_response(mut value: serde_json::Value, limit: usize) -> Vec<u8> {
    let note = "Ответ сервера OpenKKM превышает лимит браузерного расширения (1 МиБ): крупные \
                поля (слип) не переданы — получите их через GetRezult или печать";
    append_warning(&mut value, note);
    let mut size = encoded_len(&value);
    let mut lists = Vec::new();
    arrays(&value, &mut Vec::new(), &mut lists);
    lists.sort_by_key(|c| std::cmp::Reverse(c.0));
    for (len, path) in lists {
        if size <= limit {
            break;
        }
        let Some((serde_json::Value::String(key), parent)) = path.split_last() else {
            continue;
        };
        if let Some(obj) = value_at(&mut value, parent).and_then(|p| p.as_object_mut()) {
            if obj.remove(key.as_str()).is_some() {
                // Удаляется и ключ с двоеточием, кавычками и запятой.
                size = size.saturating_sub(len + key.len() + 4);
            }
        }
    }
    size = encoded_len(&value);
    let mut candidates = Vec::new();
    large_strings(&value, &mut Vec::new(), &mut candidates);
    candidates.sort_by_key(|c| std::cmp::Reverse(c.0));
    for (len, path) in candidates {
        if size <= limit {
            break;
        }
        let is_slip = path
            .last()
            .and_then(serde_json::Value::as_str)
            .is_some_and(|k| k.to_ascii_lowercase().contains("slip"));
        let marker = if is_slip { OMITTED_SLIP } else { OMITTED_FIELD };
        if let Some(slot) = value_at(&mut value, &path) {
            *slot = serde_json::Value::String(marker.into());
            size = size.saturating_sub(len.saturating_sub(marker.len() + 2));
        }
    }
    // Остались объекты из множества мелких значений: отбрасываются вложенные объекты,
    // кроме результата операции, — служебные поля и реквизиты остаются.
    if encoded_len(&value) > limit {
        if let Some(obj) = value.as_object_mut() {
            obj.retain(|k, v| {
                !v.is_object() || matches!(k.as_str(), "RezultProcessing" | "Rezult")
            });
        }
    }
    let out = serde_json::to_vec(&value).unwrap_or_default();
    if out.len() <= limit {
        return out;
    }
    minimal_response(&value, limit)
}

/// Длина значения защищённого поля в минимальном ответе.
const MINIMAL_FIELD_LEN: usize = 1024;
/// IdCommand длиннее этого в минимальный ответ не включается.
const MINIMAL_ID_LEN: usize = 1000;
const TOO_BIG_NOTE: &str = "Ответ сервера OpenKKM слишком большой для браузерного расширения \
                            (1 МиБ) — получите результат через GetRezult";
const TRUNCATED_MARK: &str = " … [урезано: ответ слишком большой]";

/// Урезает строку до `max` байт (по границе символа) с пометкой.
fn truncate_marked(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{TRUNCATED_MARK}", &text[..end])
}

/// Минимальный набор полей ответа (или вложенного результата `Rezult`): Status, IdCommand,
/// признаки неизвестного исхода и короткие реквизиты; длинные строки урезаются с пометкой.
/// IdCommand длиннее [`MINIMAL_ID_LEN`] не включается — тогда `Status=1` и `Indeterminate`.
fn minimal_fields(
    src: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::Value;
    let mut out = serde_json::Map::new();
    let status = src.get("Status").filter(|v| v.is_number()).cloned();
    let id = src
        .get("IdCommand")
        .filter(|v| v.is_string() || v.is_number())
        .filter(|v| encoded_len(v) <= MINIMAL_ID_LEN);
    let id_dropped = src.get("IdCommand").is_some() && id.is_none();
    let indeterminate = id_dropped
        || status.is_none()
        || src.get("Indeterminate").and_then(Value::as_bool) == Some(true);
    out.insert(
        "Status".into(),
        match status {
            Some(status) if !id_dropped => status,
            _ => Value::from(1),
        },
    );
    if let Some(id) = id {
        out.insert("IdCommand".into(), id.clone());
    }
    for (key, v) in src {
        if matches!(key.as_str(), "Status" | "IdCommand" | "Warning")
            || !PROTECTED_FIELDS.contains(&key.as_str())
        {
            continue;
        }
        let kept = match v {
            Value::String(text) => Value::String(truncate_marked(text, MINIMAL_FIELD_LEN)),
            Value::Number(_) | Value::Bool(_) | Value::Null => v.clone(),
            _ => continue,
        };
        out.insert(key.clone(), kept);
    }
    if indeterminate {
        mark_indeterminate(&mut out);
    }
    if id_dropped {
        out.insert(
            "Error".into(),
            Value::String(
                "Ответ сервера OpenKKM слишком большой, IdCommand слишком длинный для передачи \
                 браузеру: исход операции неизвестен — не повторяйте операцию, выполните сверку \
                 с ККТ/терминалом и запросите GetRezult"
                    .into(),
            ),
        );
    }
    out
}

fn mark_indeterminate(out: &mut serde_json::Map<String, serde_json::Value>) {
    use serde_json::Value;
    out.insert("Indeterminate".into(), Value::Bool(true));
    out.insert("RequiresReconciliation".into(), Value::Bool(true));
    out.insert(
        "ErrorKind".into(),
        Value::String(openkkm_core::api::ERROR_KIND_INDETERMINATE.into()),
    );
}

/// Последний шаг урезания: служебные поля сами превышают лимит. Возвращается минимальный
/// ответ ([`minimal_fields`]). Вложенный результат операции (`Rezult` ответа GetRezult)
/// сохраняется в минимальном виде — без него внешний `Status=0` выглядел бы успехом без
/// статуса операции; не помещается и он — внешний `Status=1` + `Indeterminate`.
fn minimal_response(value: &serde_json::Value, limit: usize) -> Vec<u8> {
    use serde_json::Value;
    let empty = serde_json::Map::new();
    let src = value.as_object().unwrap_or(&empty);
    let mut out = minimal_fields(src);
    out.insert("Warning".into(), Value::String(TOO_BIG_NOTE.into()));
    let rezult = src.get("Rezult").filter(|v| !v.is_null());
    if let Some(rezult) = rezult {
        let inner = rezult.as_object().map(minimal_fields).unwrap_or_else(|| {
            let mut m = serde_json::Map::new();
            m.insert("Status".into(), Value::from(1));
            mark_indeterminate(&mut m);
            m
        });
        out.insert("Rezult".into(), Value::Object(inner));
    }
    let bytes = serde_json::to_vec(&Value::Object(out.clone())).unwrap_or_default();
    if bytes.len() <= limit {
        return bytes;
    }
    if rezult.is_some() {
        // Результат операции не помещается даже в минимальном виде: исход для учётной
        // системы неизвестен — внешний статус не должен выглядеть успехом.
        out.remove("Rezult");
        out.insert("Status".into(), Value::from(1));
        mark_indeterminate(&mut out);
        out.insert(
            "Error".into(),
            Value::String(
                "Результат операции слишком большой для браузерного расширения и не передан: \
                 исход неизвестен — не повторяйте операцию, выполните сверку с ККТ/терминалом"
                    .into(),
            ),
        );
        let bytes = serde_json::to_vec(&Value::Object(out)).unwrap_or_default();
        if bytes.len() <= limit {
            return bytes;
        }
    }
    // Лимит меньше даже минимального ответа: только статус «исход неизвестен».
    serde_json::to_vec(&serde_json::json!({
        "Status": 1,
        "Indeterminate": true,
        "Error": "ответ слишком большой — получите результат через GetRezult",
    }))
    .unwrap_or_default()
}

/// Ответ сервера, пригодный для передачи браузеру. Больше 1 МиБ — урезается с сохранением
/// Status/IdCommand ([`shrink_response`]); не разбирается — `Status=1` + `Indeterminate`
/// с IdCommand запроса: операция могла пройти.
pub fn limit_response(body: Vec<u8>, request: &[u8]) -> Vec<u8> {
    if body.len() <= MAX_RESPONSE_LEN {
        return body;
    }
    match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(value) if value.is_object() => shrink_response(value, MAX_RESPONSE_LEN),
        _ => connection_lost_json(
            request,
            &format!(
                "ответ сервера слишком большой и не разобран ({} байт)",
                body.len()
            ),
        ),
    }
}

/// Читает тело ответа (не больше [`MAX_SERVER_RESPONSE_LEN`]) и готовит его для браузера.
async fn read_limited(mut resp: reqwest::Response, request: &[u8]) -> Vec<u8> {
    let too_big = |len: usize| {
        connection_lost_json(
            request,
            &format!(
                "ответ сервера больше {MAX_SERVER_RESPONSE_LEN} байт ({len} байт) не прочитан"
            ),
        )
    };
    if let Some(len) = resp
        .content_length()
        .filter(|len| *len > MAX_SERVER_RESPONSE_LEN as u64)
    {
        return too_big(usize::try_from(len).unwrap_or(usize::MAX));
    }
    let http_status = resp.status();
    let mut buf = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                buf.extend_from_slice(&chunk);
                if buf.len() > MAX_SERVER_RESPONSE_LEN {
                    return too_big(buf.len());
                }
            }
            Ok(None) => break,
            Err(e) if e.is_timeout() => return still_running_json(request),
            Err(e) => return connection_lost_json(request, &format!("ошибка чтения ответа: {e}")),
        }
    }
    // Отказ в доступе: сервер отклонил запрос до выполнения команды.
    if matches!(
        http_status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        return error_json(format!(
            "Сервер OpenKKM отклонил запрос (HTTP {http_status}): проверьте логин и пароль"
        ));
    }
    // Ответ не разобран (обрезан или повреждён) — исход команды неизвестен.
    if serde_json::from_slice::<serde_json::Value>(&buf).is_err() {
        return connection_lost_json(
            request,
            &format!(
                "ответ сервера не разобран (HTTP {http_status}, {} байт)",
                buf.len()
            ),
        );
    }
    limit_response(buf, request)
}
// Read one length-prefixed Native Messaging JSON frame (4-byte LE uint32 + UTF-8 JSON).
pub fn read_native_message<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Ok(None);
    }
    if len > MAX_NATIVE_MSG_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Native message length {len} exceeds {MAX_NATIVE_MSG_LEN}"),
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

/// Write one length-prefixed Native Messaging JSON frame and flush stdout.
pub fn write_native_message<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Payload exceeds u32::MAX"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

fn write_manifests(
    dir: &PathBuf,
    host_name: &str,
    allowed_origins: &[String],
    allowed_extensions: &[String],
) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let exe_path = std::env::current_exe()?.to_string_lossy().into_owned();

    let origins: Vec<String> = if allowed_origins.is_empty() {
        vec![format!("chrome-extension://{OPENKKM_EXTENSION_ID}/")]
    } else {
        allowed_origins.to_vec()
    };

    let extensions: Vec<String> = if allowed_extensions.is_empty() {
        vec!["openkkm-bridge@openkkm.org".to_string()]
    } else {
        allowed_extensions.to_vec()
    };

    let chrome = json!({
        "name": host_name,
        "description": "OpenKKM Native Messaging Host",
        "path": exe_path,
        "type": "stdio",
        "allowed_origins": origins
    });

    let firefox = json!({
        "name": host_name,
        "description": "OpenKKM Native Messaging Host",
        "path": exe_path,
        "type": "stdio",
        "allowed_extensions": extensions
    });

    std::fs::write(
        dir.join("openkkm_chrome_host.json"),
        serde_json::to_string_pretty(&chrome).unwrap_or_default(),
    )?;
    std::fs::write(
        dir.join("openkkm_firefox_host.json"),
        serde_json::to_string_pretty(&firefox).unwrap_or_default(),
    )?;
    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    if let Some(ref dir) = cli.write_manifests {
        if let Err(e) = write_manifests(
            dir,
            &cli.host_name,
            &cli.allowed_origin,
            &cli.allowed_extension,
        ) {
            eprintln!("Failed to write Native Messaging manifests: {e}");
            std::process::exit(1);
        }
        println!(
            "Wrote openkkm_chrome_host.json and openkkm_firefox_host.json to {}",
            dir.display()
        );
        return;
    }

    let client = reqwest::Client::builder()
        .timeout(ADDIN_REQUEST_TIMEOUT)
        .connect_timeout(Duration::from_secs(3))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let auth = resolve_credentials(&cli).map(|(u, p)| basic_auth_header(&u, &p));

    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();

    loop {
        let msg = match read_native_message(&mut stdin) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(e) => {
                let _ = write_native_message(
                    &mut stdout,
                    &error_json(format!("Native host read error: {e}")),
                );
                break;
            }
        };

        let response_bytes = forward(&client, &cli.url, auth.as_deref(), msg).await;

        if write_native_message(&mut stdout, &response_bytes).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn native_messaging_frame_roundtrip() {
        let payload = br#"{"Command":"List","NumDevice":0}"#;
        let mut buf = Vec::new();
        assert!(write_native_message(&mut buf, payload).is_ok());
        assert_eq!(&buf[..4], &(payload.len() as u32).to_le_bytes());

        let mut cursor = Cursor::new(buf);
        let decoded = read_native_message(&mut cursor).ok().flatten();
        assert_eq!(decoded.as_deref(), Some(payload.as_slice()));
    }

    #[test]
    fn accepts_arguments_passed_by_chrome_and_firefox() {
        // Chrome на Windows: origin расширения и --parent-window.
        let cli = Cli::try_parse_from([
            "openkkm-addin",
            "chrome-extension://gfgegkbibglpojnficdeadglobcinlkf/",
            "--parent-window=1234",
        ]);
        assert!(cli.is_ok());
        if let Ok(cli) = cli {
            assert_eq!(cli.parent_window.as_deref(), Some("1234"));
            assert_eq!(
                cli.caller,
                vec!["chrome-extension://gfgegkbibglpojnficdeadglobcinlkf/".to_string()]
            );
        }
        // Chrome на Linux/macOS: только origin.
        assert!(Cli::try_parse_from(["openkkm-addin", "chrome-extension://abc/"]).is_ok());
        // Firefox: путь к манифесту и ID расширения.
        assert!(Cli::try_parse_from([
            "openkkm-addin",
            "/home/u/.mozilla/native-messaging-hosts/org.openkkm.bridge.json",
            "openkkm-bridge@openkkm.org",
        ])
        .is_ok());
    }

    #[test]
    fn credentials_from_arguments_build_basic_header() {
        let cli = Cli::try_parse_from([
            "openkkm-addin",
            "--auth-user",
            "cashier",
            "--auth-password",
            "secret",
        ]);
        assert!(cli.is_ok());
        if let Ok(cli) = cli {
            let creds = resolve_credentials(&cli);
            assert_eq!(
                creds.map(|(u, p)| basic_auth_header(&u, &p)).as_deref(),
                Some("Basic Y2FzaGllcjpzZWNyZXQ=")
            );
        }
    }

    #[test]
    fn credentials_from_config_file() {
        let dir = std::env::temp_dir().join(format!("openkkm_addin_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("openkkm.toml");
        let mut cfg = openkkm_core::AppConfig::default();
        cfg.server.auth_user = "admin".into();
        cfg.server.auth_password = "pw".into();
        assert!(cfg.save(&path).is_ok());
        let cli = Cli::try_parse_from(["openkkm-addin", "--config", &path.to_string_lossy()]);
        assert!(cli.is_ok());
        if let Ok(cli) = cli {
            if cli.auth_user.is_none() && cli.auth_password.is_none() {
                assert_eq!(
                    resolve_credentials(&cli),
                    Some(("admin".to_string(), "pw".to_string()))
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Ревью 4 п.3: тайм-аут хоста не короче серверного ожидания /Execute.
    #[test]
    fn addin_timeout_not_shorter_than_server() {
        assert!(ADDIN_REQUEST_TIMEOUT > Duration::from_secs(SERVER_EXECUTE_TIMEOUT_SECS));
    }

    // Ревью 4 п.3: сервер принял запрос и не ответил до тайм-аута — Status=1 с IdCommand
    // из запроса и «опросите GetRezult», а не Status=2.
    #[tokio::test]
    async fn timeout_returns_running_with_id_command() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        assert!(listener.is_ok());
        let Ok(listener) = listener else { return };
        let addr = listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        // Сервер принимает соединение и запрос, но не отвечает.
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let url = format!("http://{addr}/Execute");
        let msg = br#"{"Command":"PayByPaymentCard","NumDevice":2,"IdCommand":"ext-1"}"#.to_vec();
        let out = forward(&client, &url, None, msg).await;
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        assert_eq!(parsed["IdCommand"], "ext-1", "{parsed}");
        assert_eq!(parsed["NumDevice"], 2, "{parsed}");
        assert!(parsed["Message"]
            .as_str()
            .is_some_and(|m| m.contains("GetRezult")));

        // Без IdCommand — тоже «выполняется», без подстановки чужого идентификатора.
        let out = forward(
            &client,
            &url,
            None,
            br#"{"Command":"RegisterCheck"}"#.to_vec(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        // Денежной команде без IdCommand хост присваивает идентификатор до отправки.
        assert!(
            parsed["IdCommand"]
                .as_str()
                .is_some_and(|id| id.starts_with("addin-")),
            "{parsed}"
        );
        server.abort();

        // Сервер недоступен (соединение не установлено) — определённая ошибка Status=2.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .connect_timeout(Duration::from_millis(200))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let out = forward(&client, "http://127.0.0.1:1/Execute", None, b"{}".to_vec()).await;
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 2, "{parsed}");
    }

    /// Мок-сервер: читает запрос целиком (заголовки + тело по Content-Length), передаёт
    /// заголовки и тело в канал и отвечает `reply` (пусто — просто закрывает соединение).
    async fn mock_server(
        reply: Vec<u8>,
    ) -> Option<(
        String,
        tokio::sync::mpsc::UnboundedReceiver<(String, Vec<u8>)>,
    )> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?;
        let addr = listener.local_addr().ok()?.to_string();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = sock.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(pos) = text.find("\r\n\r\n") {
                        let len = text[..pos]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + len {
                            let _ = tx.send((
                                text[..pos].to_owned(),
                                buf[pos + 4..pos + 4 + len].to_vec(),
                            ));
                            break;
                        }
                    }
                }
                if !reply.is_empty() {
                    let _ = sock.write_all(&reply).await;
                }
                drop(sock);
            }
        });
        Some((format!("http://{addr}/Execute"), rx))
    }

    fn has_auto_id_header(headers: &str) -> bool {
        headers.lines().any(|l| {
            l.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case(AUTO_ID_HEADER) && v.trim() == "1"
            })
        })
    }

    // Ревью 5 п.1: сервер прочитал запрос и разорвал соединение, не ответив, — команда могла
    // выполниться. Status=1 + Indeterminate + IdCommand из запроса, а не Status=2.
    #[tokio::test]
    async fn connection_closed_after_request_is_indeterminate() {
        let Some((url, mut rx)) = mock_server(Vec::new()).await else {
            panic_free_fail();
            return;
        };
        let client = reqwest::Client::new();
        let msg = br#"{"Command":"PayByPaymentCard","NumDevice":3,"IdCommand":"ext-7"}"#.to_vec();
        let out = forward(&client, &url, None, msg).await;
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        assert_eq!(parsed["IdCommand"], "ext-7", "{parsed}");
        assert_eq!(parsed["NumDevice"], 3, "{parsed}");
        assert_eq!(parsed["Indeterminate"], true, "{parsed}");
        assert!(parsed["Message"]
            .as_str()
            .is_some_and(|m| m.contains("GetRezult") && m.contains("ext-7")));
        let sent = rx.recv().await;
        assert!(sent.is_some(), "сервер получил запрос");
        // IdCommand учётной системы — не автоматический: заголовка нет.
        assert!(!sent.is_some_and(|(h, _)| has_auto_id_header(&h)));
    }

    // Ревью 5 п.1: денежная команда без IdCommand — хост присваивает идентификатор до отправки,
    // сервер получает его в запросе, а при обрыве он возвращается учётной системе.
    #[tokio::test]
    async fn money_command_without_id_gets_id_before_sending() {
        let Some((url, mut rx)) = mock_server(Vec::new()).await else {
            panic_free_fail();
            return;
        };
        let client = reqwest::Client::new();
        let out = forward(
            &client,
            &url,
            None,
            br#"{"Command":"RegisterCheck","NumDevice":1}"#.to_vec(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        let id = parsed["IdCommand"].as_str().unwrap_or_default().to_owned();
        assert!(id.starts_with("addin-"), "{parsed}");
        let (headers, body) = rx.recv().await.unwrap_or_default();
        let sent: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        assert_eq!(sent["IdCommand"], id.as_str(), "{sent}");
        // Ревью: сервер должен знать, что IdCommand сгенерирован хостом, — иначе повтор
        // из учётной системы с новым идентификатором выполнялся как новая операция.
        assert!(has_auto_id_header(&headers), "{headers}");

        // Обрезанный ответ (заголовки есть, тело короче Content-Length) — тоже Indeterminate.
        let Some((url, _rx)) = mock_server(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\r\n{\"Status\":".to_vec(),
        )
        .await
        else {
            panic_free_fail();
            return;
        };
        let out = forward(
            &client,
            &url,
            None,
            br#"{"Command":"PaymentCash","IdCommand":"c-1"}"#.to_vec(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        assert_eq!(parsed["IdCommand"], "c-1", "{parsed}");

        // Чтение без IdCommand не получает идентификатор, существующий IdCommand не меняется.
        let plain = br#"{"Command":"GetDataKKT"}"#.to_vec();
        let prepared = prepare_request(plain.clone()).map(|p| (p.body, p.auto_id));
        assert_eq!(prepared, Ok((plain, false)));
        let with_id = br#"{"Command":"RegisterCheck","IdCommand":"x"}"#.to_vec();
        let prepared = prepare_request(with_id.clone()).map(|p| (p.body, p.auto_id));
        assert_eq!(prepared, Ok((with_id, false)));
    }

    // Ревью: числовой IdCommand (12345) хост молча заменял сгенерированным UUID — учётная
    // система не находила результат по своему идентификатору.
    #[tokio::test]
    async fn numeric_id_command_is_kept() {
        let numeric = br#"{"Command":"RegisterCheck","IdCommand":12345}"#.to_vec();
        let prepared = prepare_request(numeric.clone()).map(|p| (p.body, p.auto_id));
        assert_eq!(prepared, Ok((numeric.clone(), false)));
        let Some((url, mut rx)) = mock_server(Vec::new()).await else {
            panic_free_fail();
            return;
        };
        let out = forward(&reqwest::Client::new(), &url, None, numeric).await;
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        assert_eq!(parsed["IdCommand"], "12345", "{parsed}");
        let (headers, body) = rx.recv().await.unwrap_or_default();
        let sent: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        assert_eq!(sent["IdCommand"], 12345, "{sent}");
        assert!(!has_auto_id_header(&headers), "{headers}");
    }

    fn panic_free_fail() {
        let started: Option<()> = None;
        assert!(started.is_some(), "не удалось запустить мок-сервер");
    }

    // Ревью: ответ сервера больше 1 МиБ (крупный слип) превращался в Status=2 с пустым
    // IdCommand, хотя оплата могла пройти. Теперь ответ урезается: Status, IdCommand и
    // реквизиты сохраняются, слип заменяется пометкой.
    #[test]
    fn oversized_response_keeps_status_and_id() {
        let request = br#"{"Command":"PayByPaymentCard","IdCommand":"big-1","NumDevice":2}"#;
        let small = br#"{"Status":0}"#.to_vec();
        assert_eq!(limit_response(small.clone(), request), small);
        let slip = "x".repeat(MAX_RESPONSE_LEN + 10);
        let big = serde_json::to_vec(&serde_json::json!({
            "Status": 0, "IdCommand": "big-1", "NumDevice": 2, "Command": "PayByPaymentCard",
            "RRNCode": "123456789012", "Amount": 10.0,
            "Slip": slip.clone(),
            "RezultProcessing": {"Slip": slip, "RRNCode": "123456789012", "Amount": 10.0},
        }))
        .unwrap_or_default();
        let out = limit_response(big, request);
        assert!(out.len() <= MAX_RESPONSE_LEN, "{}", out.len());
        assert!(write_native_message(&mut Vec::new(), &out).is_ok());
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 0, "{parsed}");
        assert_eq!(parsed["IdCommand"], "big-1");
        assert_eq!(parsed["RRNCode"], "123456789012");
        assert_eq!(parsed["RezultProcessing"]["RRNCode"], "123456789012");
        for slip in [&parsed["Slip"], &parsed["RezultProcessing"]["Slip"]] {
            assert!(
                slip.as_str().is_some_and(|s| s.contains("слип не передан")),
                "{slip}"
            );
        }
        assert!(parsed["Warning"]
            .as_str()
            .is_some_and(|w| w.contains("GetRezult")));

        // Ответ из множества мелких значений: остаются скалярные реквизиты.
        let many = serde_json::to_vec(&serde_json::json!({
            "Status": 0, "IdCommand": "big-1",
            "Lines": vec!["a"; MAX_RESPONSE_LEN / 2],
        }))
        .unwrap_or_default();
        let parsed: serde_json::Value =
            serde_json::from_slice(&limit_response(many, request)).unwrap_or_default();
        assert_eq!(
            (parsed["Status"].clone(), parsed["IdCommand"].clone()),
            (0.into(), "big-1".into())
        );

        // Неразбираемый крупный ответ — исход неизвестен (Status=1) с IdCommand запроса.
        let out = limit_response(vec![b'x'; MAX_RESPONSE_LEN + 1], request);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        assert_eq!(parsed["Indeterminate"], true, "{parsed}");
        assert_eq!(parsed["IdCommand"], "big-1", "{parsed}");
    }

    // Ревью: урезание крупного ответа заменяло пометкой длинный IdCommand (строка ≥256 байт),
    // а ответ состоял из массива коротких строк. Служебные поля и реквизиты не урезаются,
    // массив отбрасывается целиком в первую очередь.
    #[test]
    fn shrink_never_touches_service_fields() {
        let request = br#"{"Command":"RegisterCheck","NumDevice":1}"#;
        let long_id = format!("id-{}", "7".repeat(300));
        let long_error = format!("ошибка {}", "е".repeat(300));
        let qr = format!(
            "t=20260101T1200&s=10.00&fn={}&i=12&fp=34&n=1",
            "9".repeat(300)
        );
        let rrn = "R".repeat(300);
        let big = serde_json::to_vec(&serde_json::json!({
            "Status": 0, "IdCommand": long_id, "Command": "RegisterCheck", "NumDevice": 1,
            "Error": long_error, "CheckNumber": 12, "SessionNumber": 3, "QRCode": qr,
            "CheckStrings": vec!["строка слипа"; MAX_RESPONSE_LEN / 8],
            "RezultProcessing": {
                "RRNCode": rrn, "UniversalID": "U".repeat(300), "AuthorizationCode": "A1",
                "Amount": 10.0, "Slip": "s".repeat(1000),
            },
        }))
        .unwrap_or_default();
        assert!(big.len() > MAX_RESPONSE_LEN);
        let out = limit_response(big, request);
        assert!(out.len() <= MAX_RESPONSE_LEN, "{}", out.len());
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["IdCommand"], long_id.as_str());
        assert_eq!(parsed["Error"], long_error.as_str());
        assert_eq!(parsed["QRCode"], qr.as_str());
        assert_eq!(parsed["CheckNumber"], 12);
        assert_eq!(parsed["SessionNumber"], 3);
        assert_eq!(parsed["RezultProcessing"]["RRNCode"], rrn.as_str());
        assert_eq!(
            parsed["RezultProcessing"]["UniversalID"],
            "U".repeat(300).as_str()
        );
        assert_eq!(parsed["RezultProcessing"]["Amount"], 10.0);
        // Массив снят целиком, мелкий слип в результате операции не тронут: лимит уже соблюдён.
        assert!(parsed.get("CheckStrings").is_none(), "{parsed}");
        assert_eq!(
            parsed["RezultProcessing"]["Slip"],
            "s".repeat(1000).as_str()
        );
    }

    // Ревью: защищённые поля сами превышают лимит (огромный Error, QRCode) — ответ
    // по-прежнему был больше 1 МиБ. Теперь — минимальный ответ с урезанными строками.
    #[test]
    fn protected_fields_over_limit_give_minimal_response() {
        let request = br#"{"Command":"PayByPaymentCard","IdCommand":"min-1"}"#;
        let huge = "о".repeat(MAX_RESPONSE_LEN);
        let big = serde_json::to_vec(&serde_json::json!({
            "Status": 0, "IdCommand": "min-1", "Command": "PayByPaymentCard",
            "Error": huge.clone(), "QRCode": huge.clone(), "RRNCode": "123456789012",
            "Indeterminate": false,
            "RezultProcessing": {"RRNCode": huge},
        }))
        .unwrap_or_default();
        let out = limit_response(big, request);
        assert!(out.len() <= MAX_RESPONSE_LEN, "{}", out.len());
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 0, "{parsed}");
        assert_eq!(parsed["IdCommand"], "min-1");
        assert_eq!(parsed["Command"], "PayByPaymentCard");
        assert_eq!(parsed["RRNCode"], "123456789012");
        assert_eq!(parsed["Indeterminate"], false);
        assert!(parsed["Error"]
            .as_str()
            .is_some_and(|e| e.contains("урезано") && e.len() < 4096));
        assert!(parsed["Warning"]
            .as_str()
            .is_some_and(|w| w.contains("GetRezult")));
        // Неизвестный исход сохраняется.
        let big = serde_json::to_vec(&serde_json::json!({
            "Status": 1, "IdCommand": "min-2", "Indeterminate": true,
            "Error": "е".repeat(2 * MAX_RESPONSE_LEN),
        }))
        .unwrap_or_default();
        let parsed: serde_json::Value =
            serde_json::from_slice(&limit_response(big, request)).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        assert_eq!(parsed["Indeterminate"], true);
        assert_eq!(parsed["IdCommand"], "min-2");
        // IdCommand сам огромный — Status=1 и Indeterminate без него.
        let big = serde_json::to_vec(&serde_json::json!({
            "Status": 0, "IdCommand": "i".repeat(2 * MAX_RESPONSE_LEN),
        }))
        .unwrap_or_default();
        let out = limit_response(big, request);
        assert!(out.len() <= MAX_RESPONSE_LEN, "{}", out.len());
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        assert_eq!(parsed["Indeterminate"], true);
        assert!(parsed.get("IdCommand").is_none());
        assert!(parsed["Error"]
            .as_str()
            .is_some_and(|e| e.contains("IdCommand слишком длинный")));
    }

    // Ревью: тело с UTF-8 BOM хост не разбирал — денежная команда без IdCommand уходила
    // без присвоенного идентификатора (сервер BOM принимает и выполнял её). BOM снимается
    // перед разбором, как в сервере.
    #[test]
    fn money_command_with_bom_gets_id() {
        let mut body = b"\xEF\xBB\xBF".to_vec();
        body.extend_from_slice(br#"{"Command":"RegisterCheck","NumDevice":1}"#);
        let prepared = prepare_request(body.clone());
        let Ok(PreparedRequest {
            body: sent,
            auto_id,
        }) = prepared
        else {
            panic_free_fail();
            return;
        };
        assert!(auto_id);
        let parsed: serde_json::Value = serde_json::from_slice(&sent).unwrap_or_default();
        assert!(
            parsed["IdCommand"]
                .as_str()
                .is_some_and(|id| id.starts_with("addin-")),
            "{parsed}"
        );
        assert_eq!(parsed["Command"], "RegisterCheck");
        // Ответ хоста без ответа сервера берёт команду и IdCommand из тела с BOM.
        let mut with_id = b"\xEF\xBB\xBF".to_vec();
        with_id.extend_from_slice(br#"{"Command":"PaymentCash","IdCommand":"bom-1"}"#);
        let lost: serde_json::Value =
            serde_json::from_slice(&connection_lost_json(&with_id, "обрыв")).unwrap_or_default();
        assert_eq!(lost["IdCommand"], "bom-1", "{lost}");
        assert_eq!(lost["Command"], "PaymentCash");
    }

    // Ревью: хост снимал один BOM, а сервер — все начальные. Тело с двумя BOM сервер
    // выполнял, а хост не разбирал: денежная команда уходила без присвоенного IdCommand.
    #[test]
    fn money_command_with_double_bom_gets_id() {
        let mut body = b"\xEF\xBB\xBF\xEF\xBB\xBF".to_vec();
        body.extend_from_slice(br#"{"Command":"RegisterCheck","NumDevice":1}"#);
        let Ok(PreparedRequest {
            body: sent,
            auto_id,
        }) = prepare_request(body)
        else {
            panic_free_fail();
            return;
        };
        assert!(auto_id);
        let parsed: serde_json::Value = serde_json::from_slice(&sent).unwrap_or_default();
        assert!(
            parsed["IdCommand"]
                .as_str()
                .is_some_and(|id| id.starts_with("addin-")),
            "{parsed}"
        );
        let mut with_id = b"\xEF\xBB\xBF\xEF\xBB\xBF\xEF\xBB\xBF".to_vec();
        with_id.extend_from_slice(br#"{"Command":"PaymentCash","IdCommand":"bom-2"}"#);
        let lost: serde_json::Value =
            serde_json::from_slice(&connection_lost_json(&with_id, "обрыв")).unwrap_or_default();
        assert_eq!(lost["IdCommand"], "bom-2", "{lost}");
        // Та же функция, что и в сервере.
        assert_eq!(
            openkkm_core::api::strip_leading_boms_str("\u{feff}\u{feff}{}"),
            "{}"
        );
    }

    // Ревью: минимальный ответ отбрасывал вложенный Rezult, оставляя внешний Status=0 —
    // 1С получала «успешный» GetRezult без статуса операции.
    #[test]
    fn minimal_get_rezult_keeps_operation_status() {
        let request = br#"{"Command":"GetRezult","IdCommand":"gr-1"}"#;
        let huge = "о".repeat(MAX_RESPONSE_LEN);
        let big = serde_json::to_vec(&serde_json::json!({
            "Status": 0, "IdCommand": "gr-1", "Command": "GetRezult", "Error": huge.clone(),
            "Rezult": {
                "Status": 1, "IdCommand": "gr-1", "Command": "RegisterCheck",
                "Indeterminate": true, "Error": huge.clone(), "Slip": huge.clone(),
            },
        }))
        .unwrap_or_default();
        let out = limit_response(big, request);
        assert!(out.len() <= MAX_RESPONSE_LEN, "{}", out.len());
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 0, "{parsed}");
        let rezult = &parsed["Rezult"];
        assert_eq!(rezult["Status"], 1, "{parsed}");
        assert_eq!(rezult["Indeterminate"], true);
        assert_eq!(rezult["IdCommand"], "gr-1");
        assert_eq!(rezult["Command"], "RegisterCheck");
        assert!(rezult["Error"]
            .as_str()
            .is_some_and(|e| e.contains("урезано") && e.len() < 4096));
        assert!(rezult.get("Slip").is_none());
        // Даже минимальный Rezult не помещается — внешний Status=1 и Indeterminate.
        let big = serde_json::json!({
            "Status": 0, "IdCommand": "gr-2", "Command": "GetRezult",
            "Rezult": {"Status": 0, "IdCommand": "gr-2", "Error": "е".repeat(5000)},
        });
        let parsed: serde_json::Value =
            serde_json::from_slice(&minimal_response(&big, 1000)).unwrap_or_default();
        assert_eq!(parsed["Status"], 1, "{parsed}");
        assert_eq!(parsed["Indeterminate"], true);
        assert!(parsed.get("Rezult").is_none());
        assert!(parsed["Error"]
            .as_str()
            .is_some_and(|e| e.contains("исход неизвестен")));
    }

    // Ревью: IdCommand boolean/объект/массив хост заменял сгенерированным и отправлял
    // команду. Теперь, как прямой /Execute, — Status=2 без отправки.
    #[tokio::test]
    async fn invalid_id_command_is_rejected_without_sending() {
        let Some((url, mut rx)) = mock_server(Vec::new()).await else {
            panic_free_fail();
            return;
        };
        for id in ["true", "{\"a\":1}", "[1]", "1.5"] {
            let body = format!(r#"{{"Command":"RegisterCheck","IdCommand":{id},"NumDevice":1}}"#);
            let out = forward(&reqwest::Client::new(), &url, None, body.into_bytes()).await;
            let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
            assert_eq!(parsed["Status"], 2, "{id}: {parsed}");
            assert!(
                parsed["Error"]
                    .as_str()
                    .is_some_and(|e| e.contains("Некорректный IdCommand")),
                "{parsed}"
            );
            assert_eq!(parsed["Command"], "RegisterCheck");
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
                .await
                .is_err(),
            "запрос не должен уйти на сервер"
        );
    }

    // То же через HTTP: сервер отдаёт ответ 2 МиБ — браузер получает Status=0 и IdCommand.
    #[tokio::test]
    async fn oversized_http_response_is_shrunk() {
        let body = serde_json::to_vec(&serde_json::json!({
            "Status": 0, "IdCommand": "http-1", "Slip": "s".repeat(2 * MAX_RESPONSE_LEN),
        }))
        .unwrap_or_default();
        let mut reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        reply.extend_from_slice(&body);
        let Some((url, _rx)) = mock_server(reply).await else {
            panic_free_fail();
            return;
        };
        let out = forward(
            &reqwest::Client::new(),
            &url,
            None,
            br#"{"Command":"PayByPaymentCard","IdCommand":"http-1"}"#.to_vec(),
        )
        .await;
        assert!(out.len() <= MAX_RESPONSE_LEN);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert_eq!(parsed["Status"], 0, "{parsed}");
        assert_eq!(parsed["IdCommand"], "http-1", "{parsed}");
    }

    /// Сервер OpenKKM с зависшей ККТ в слоте 3 (АТОЛ на TCP-порту, который не отвечает).
    async fn real_server() -> Option<(
        String,
        std::sync::Arc<openkkm_server::manager::DeviceManager>,
        std::net::TcpListener,
    )> {
        use openkkm_core::config::{DeviceConfig, DeviceKind, TransportConfig};
        let hung = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        let port = hung.local_addr().ok()?.port();
        let mut cfg = openkkm_core::AppConfig::default();
        cfg.server.allow_emulator = true;
        cfg.server.data_dir = String::new();
        cfg.telemetry.enabled = false;
        let mgr = openkkm_server::manager::DeviceManager::new(cfg, None).ok()?;
        mgr.upsert_device(DeviceConfig {
            num_device: 3,
            id_device: "hung-3".into(),
            name: "Зависшая ККТ".into(),
            kind: DeviceKind::Atol5,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Tcp {
                host: "127.0.0.1".into(),
                port,
                timeout_ms: 3000,
            },
            atol: None,
            dreamkas: None,
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
            atol_online: None,
        })
        .await
        .ok()?;
        let router = openkkm_server::http::build_router(openkkm_server::http::AppState {
            manager: mgr.clone(),
            updater: openkkm_server::updater::AutoUpdater::new(Default::default()),
            auth_user: String::new(),
            auth_password: String::new(),
            shutdown_tx: None,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?;
        let addr = listener.local_addr().ok()?;
        tokio::spawn(async move { axum::serve(listener, router).await });
        Some((format!("http://{addr}/Execute/async"), mgr, hung))
    }

    // Ревью (критично): хост генерировал новый IdCommand на каждый вызов без IdCommand,
    // сервер считал его клиентским и не применял защиту от повтора по содержимому —
    // повтор из учётной системы после потери ответа запускал второе списание/чек.
    #[tokio::test]
    async fn repeated_request_through_addin_runs_once() {
        let Some((url, mgr, _hung)) = real_server().await else {
            panic_free_fail();
            return;
        };
        let client = reqwest::Client::new();
        let check = r#"{"Command":"RegisterCheck","NumDevice":3,"TaxVariant":0,"Cash":10.0,
            "CheckStrings":[{"Register":{"Name":"Кофе","Quantity":1,"Price":10,"Tax":22}}]}"#;
        let first: serde_json::Value =
            serde_json::from_slice(&forward(&client, &url, None, check.as_bytes().to_vec()).await)
                .unwrap_or_default();
        let second: serde_json::Value =
            serde_json::from_slice(&forward(&client, &url, None, check.as_bytes().to_vec()).await)
                .unwrap_or_default();
        let id = first["IdCommand"].as_str().unwrap_or_default();
        assert!(id.starts_with("addin-"), "{first}");
        assert_eq!(second["Status"], 1, "{second}");
        assert_eq!(
            second["IdCommand"], first["IdCommand"],
            "повтор запустил новую операцию: {second}"
        );
        assert!(second["Warning"]
            .as_str()
            .is_some_and(|w| w.contains("без IdCommand")));
        // Команду выполняет только устройство первой операции.
        let total = mgr
            .snapshots()
            .iter()
            .find(|s| s.num_device == 3)
            .map(|s| s.total_commands)
            .unwrap_or_default();
        assert!(total <= 1, "устройство вызвано {total} раз");
        mgr.shutdown_all().await;
    }
}
