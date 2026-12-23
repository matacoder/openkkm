use clap::Parser;
use openkkm_core::api::{CommandResponse, ExecuteStatus};
use serde_json::json;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

const MAX_NATIVE_MSG_LEN: usize = 400_000;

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
}

/// Read one length-prefixed Native Messaging JSON frame (4-byte LE uint32 + UTF-8 JSON).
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
        vec!["chrome-extension://REPLACE_WITH_YOUR_EXTENSION_ID/".to_string()]
    } else {
        allowed_origins.to_vec()
    };

    let extensions: Vec<String> = if allowed_extensions.is_empty() {
        vec!["bridge@openkkm.org".to_string()]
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
        .timeout(Duration::from_secs(310))
        .connect_timeout(Duration::from_secs(3))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();

    loop {
        let msg = match read_native_message(&mut stdin) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(e) => {
                let err_resp = CommandResponse::error(
                    "",
                    "",
                    0,
                    ExecuteStatus::Error,
                    format!("Native host read error: {e}"),
                );
                if let Ok(bytes) = serde_json::to_vec(&err_resp) {
                    let _ = write_native_message(&mut stdout, &bytes);
                }
                break;
            }
        };

        let response_bytes = match client
            .post(&cli.url)
            .header("Content-Type", "application/json; charset=UTF-8")
            .body(msg)
            .send()
            .await
        {
            Ok(resp) => match resp.bytes().await {
                Ok(b) => b.to_vec(),
                Err(e) => {
                    let err_resp = CommandResponse::error(
                        "",
                        "",
                        0,
                        ExecuteStatus::Error,
                        format!("Ошибка чтения ответа OpenKKM: {e}"),
                    );
                    serde_json::to_vec(&err_resp).unwrap_or_default()
                }
            },
            Err(e) => {
                let err_resp = CommandResponse::error(
                    "",
                    "",
                    0,
                    ExecuteStatus::Error,
                    format!("Сервер OpenKKM недоступен ({}): {e}", cli.url),
                );
                serde_json::to_vec(&err_resp).unwrap_or_default()
            }
        };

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
}
