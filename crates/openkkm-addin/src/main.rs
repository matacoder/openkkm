use clap::Parser;
use openkkm_core::api::{CommandResponse, ExecuteStatus};
use serde_json::json;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

/// ID расширения OpenKKM (вычисляется из ключа в manifest.json, см. openkkm-server/browsers.rs).
pub const OPENKKM_EXTENSION_ID: &str = "gfgegkbibglpojnficdeadglobcinlkf";

const MAX_NATIVE_MSG_LEN: usize = 400_000;

/// Максимальный размер ответа хоста браузеру (ограничение Native Messaging — 1 МБ).
pub const MAX_RESPONSE_LEN: usize = 1024 * 1024;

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

/// Ответ при тайм-ауте ожидания сервера: запрос отправлен и, возможно, выполняется —
/// Status=1 с IdCommand из запроса (если был), чтобы учётная система опросила GetRezult,
/// а не повторила операцию.
pub fn still_running_json(request: &[u8]) -> Vec<u8> {
    let parsed: serde_json::Value = serde_json::from_slice(request).unwrap_or_default();
    let field = |name: &str| {
        parsed
            .get(name)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let (command, id) = (field("Command"), field("IdCommand"));
    let num = parsed
        .get("NumDevice")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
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

/// Подготавливает запрос к отправке: денежной команде без `IdCommand` присваивается
/// идентификатор ДО отправки, чтобы при обрыве связи вернуть его учётной системе для опроса
/// `GetRezult` (а не допустить повтор операции с новым идентификатором).
pub fn prepare_request(msg: Vec<u8>) -> Vec<u8> {
    let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_slice::<serde_json::Value>(&msg)
    else {
        return msg;
    };
    let is_money = obj
        .get("Command")
        .and_then(serde_json::Value::as_str)
        .is_some_and(is_money_command);
    let has_id = obj
        .get("IdCommand")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.trim().is_empty());
    if !is_money || has_id {
        return msg;
    }
    obj.insert(
        "IdCommand".into(),
        serde_json::Value::String(format!("addin-{}", uuid::Uuid::new_v4())),
    );
    serde_json::to_vec(&serde_json::Value::Object(obj)).unwrap_or(msg)
}

/// Ответ при обрыве связи ПОСЛЕ начала отправки запроса (запись тела, чтение или разбор
/// ответа): сервер мог принять и выполнить команду, поэтому `Status=1` + `Indeterminate`
/// и IdCommand из запроса — учётная система опрашивает `GetRezult`, а не повторяет операцию.
pub fn connection_lost_json(request: &[u8], reason: &str) -> Vec<u8> {
    let parsed: serde_json::Value = serde_json::from_slice(request).unwrap_or_default();
    let field = |name: &str| {
        parsed
            .get(name)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let (command, id) = (field("Command"), field("IdCommand"));
    let num = parsed
        .get("NumDevice")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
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
    let msg = prepare_request(msg);
    let mut request = client
        .post(url)
        .header("Content-Type", "application/json; charset=UTF-8")
        .body(msg.clone());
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

/// Ответ сервера, пригодный для передачи браузеру: больше 1 МБ — понятная ошибка.
pub fn limit_response(body: Vec<u8>) -> Vec<u8> {
    if body.len() > MAX_RESPONSE_LEN {
        return error_json(format!(
            "Ответ OpenKKM слишком большой для браузерного расширения ({} байт, допустимо не более {} байт). Запросите данные частями или используйте HTTP API напрямую.",
            body.len(),
            MAX_RESPONSE_LEN
        ));
    }
    body
}

/// Читает тело ответа, прекращая чтение после превышения лимита (не держит в памяти лишнее).
async fn read_limited(mut resp: reqwest::Response, request: &[u8]) -> Vec<u8> {
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_LEN as u64)
    {
        return limit_response(vec![0; MAX_RESPONSE_LEN + 1]);
    }
    let http_status = resp.status();
    let mut buf = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                buf.extend_from_slice(&chunk);
                if buf.len() > MAX_RESPONSE_LEN {
                    return limit_response(buf);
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
    buf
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

    /// Мок-сервер: читает запрос целиком (заголовки + тело по Content-Length), передаёт его
    /// в канал и отвечает `reply` (пусто — просто закрывает соединение).
    async fn mock_server(
        reply: &'static [u8],
    ) -> Option<(String, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>)> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?;
        let addr = listener.local_addr().ok()?.to_string();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        break;
                    };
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
                            let _ = tx.send(buf[pos + 4..pos + 4 + len].to_vec());
                            break;
                        }
                    }
                }
                if !reply.is_empty() {
                    let _ = sock.write_all(reply).await;
                }
                drop(sock);
            }
        });
        Some((format!("http://{addr}/Execute"), rx))
    }

    // Ревью 5 п.1: сервер прочитал запрос и разорвал соединение, не ответив, — команда могла
    // выполниться. Status=1 + Indeterminate + IdCommand из запроса, а не Status=2.
    #[tokio::test]
    async fn connection_closed_after_request_is_indeterminate() {
        let Some((url, mut rx)) = mock_server(b"").await else {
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
        assert!(rx.recv().await.is_some(), "сервер получил запрос");
    }

    // Ревью 5 п.1: денежная команда без IdCommand — хост присваивает идентификатор до отправки,
    // сервер получает его в запросе, а при обрыве он возвращается учётной системе.
    #[tokio::test]
    async fn money_command_without_id_gets_id_before_sending() {
        let Some((url, mut rx)) = mock_server(b"").await else {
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
        let sent: serde_json::Value =
            serde_json::from_slice(&rx.recv().await.unwrap_or_default()).unwrap_or_default();
        assert_eq!(sent["IdCommand"], id.as_str(), "{sent}");

        // Обрезанный ответ (заголовки есть, тело короче Content-Length) — тоже Indeterminate.
        let Some((url, _rx)) = mock_server(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\r\n{\"Status\":",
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
        assert_eq!(prepare_request(plain.clone()), plain);
        let with_id = br#"{"Command":"RegisterCheck","IdCommand":"x"}"#.to_vec();
        assert_eq!(prepare_request(with_id.clone()), with_id);
    }

    fn panic_free_fail() {
        let started: Option<()> = None;
        assert!(started.is_some(), "не удалось запустить мок-сервер");
    }

    #[test]
    fn oversized_response_is_replaced_with_error() {
        let small = br#"{"Status":0}"#.to_vec();
        assert_eq!(limit_response(small.clone()), small);
        let big = vec![b'x'; MAX_RESPONSE_LEN + 1];
        let out = limit_response(big);
        assert!(out.len() < MAX_RESPONSE_LEN);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        assert!(parsed["Error"]
            .as_str()
            .is_some_and(|e| e.contains("слишком большой")));
        assert!(write_native_message(&mut Vec::new(), &out).is_ok());
    }
}
