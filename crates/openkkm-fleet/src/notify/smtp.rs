//! SMTP с обязательным переходом на TLS в режиме STARTTLS.
//! Текст ответа сервера может содержать секреты, наружу отдаём только код.
use super::{Duration, Failure, Utc, MAX_BACKOFF};
use crate::config::{EmailConfig, SmtpTlsMode};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use std::sync::Arc;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
type Socket = BufReader<Box<dyn Stream>>;
const WAIT: Duration = Duration::from_secs(15);
fn network<T>(_: T) -> Failure {
    Failure::Retry("SMTP: нет ответа или соединение прервано".into(), None)
}

async fn secure(tcp: TcpStream, host: &str) -> Result<Socket, Failure> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // В рабочем пространстве выбран поставщик ring.
    #[allow(deprecated)]
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(network)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| Failure::Fatal("SMTP: неверное имя узла".into()))?;
    let tls = timeout(
        WAIT,
        TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .map_err(network)?
    .map_err(network)?;
    Ok(BufReader::new(Box::new(tls)))
}

async fn command<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    line: &str,
    expected: &[u16],
) -> Result<String, Failure> {
    timeout(WAIT, async {
        if !line.is_empty() {
            io.write_all(line.as_bytes()).await.map_err(network)?;
            io.write_all(b"\r\n").await.map_err(network)?;
            io.flush().await.map_err(network)?;
        }
        let mut reply = String::new();
        let mut code = None;
        for _ in 0..64 {
            let mut buf = Vec::new();
            while buf.len() < 1024 {
                let b = io.read_u8().await.map_err(network)?;
                if b == b'\n' {
                    break;
                }
                buf.push(b);
            }
            if buf.len() >= 1024 {
                return Err(network(()));
            }
            let s = std::str::from_utf8(&buf).map_err(network)?;
            let n = s
                .get(..3)
                .and_then(|v| v.parse::<u16>().ok())
                .ok_or_else(|| network(()))?;
            if code.replace(n).is_some_and(|prev| prev != n) {
                return Err(network(()));
            }
            reply.push_str(s.get(4..).unwrap_or_default());
            reply.push('\n');
            if buf.get(3) == Some(&b'-') {
                continue;
            }
            if expected.contains(&n) {
                return Ok(reply);
            }
            let msg = format!("SMTP: код ответа {n}");
            return Err(if (500..600).contains(&n) {
                Failure::Fatal(msg)
            } else {
                Failure::Retry(msg, None)
            });
        }
        Err(network(()))
    })
    .await
    .map_err(network)?
}

pub(super) fn stuff(line: &str) -> String {
    line.split("\r\n")
        .map(|s| {
            if s.starts_with('.') {
                format!(".{s}")
            } else {
                s.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn message(c: &EmailConfig, text: &str) -> String {
    let subject = format!("{} Уведомление", c.subject_prefix);
    let mut remaining = subject.as_str();
    let mut words = Vec::new();
    while !remaining.is_empty() {
        let end = remaining.floor_char_boundary(42.min(remaining.len()));
        let (part, rest) = remaining.split_at(end);
        words.push(format!("=?UTF-8?B?{}?=", B64.encode(part)));
        remaining = rest;
    }
    let body = B64.encode(text.replace("\r\n", "\n").replace('\n', "\r\n"));
    let lines = body
        .as_bytes()
        .chunks(76)
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join("\r\n");
    let headers=format!("From: {}\r\nTo: {}\r\nDate: {}\r\nSubject: {}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64",c.from,c.to.join(",\r\n "),Utc::now().to_rfc2822(),words.join("\r\n "));
    format!("{}\r\n.", stuff(&format!("{headers}\r\n\r\n{lines}")))
}

async fn attempt(c: &EmailConfig, text: &str) -> Result<(), Failure> {
    let tcp = timeout(
        Duration::from_secs(10),
        TcpStream::connect((c.smtp_host.as_str(), c.smtp_port)),
    )
    .await
    .map_err(network)?
    .map_err(network)?;
    let ehlo = "EHLO localhost";
    let mut io: Socket = match c.tls {
        SmtpTlsMode::Tls => secure(tcp, &c.smtp_host).await?,
        SmtpTlsMode::None => BufReader::new(Box::new(tcp)),
        SmtpTlsMode::Starttls => {
            let mut plain = BufReader::new(tcp);
            command(&mut plain, "", &[220]).await?;
            command(&mut plain, ehlo, &[250]).await?;
            command(&mut plain, "STARTTLS", &[220]).await?;
            secure(plain.into_inner(), &c.smtp_host).await?
        }
    };
    if c.tls != SmtpTlsMode::Starttls {
        command(&mut io, "", &[220]).await?;
    }
    let caps = command(&mut io, ehlo, &[250]).await?.to_ascii_uppercase();
    if let (Some(user), Some(pass)) = (&c.username, &c.password) {
        let pass = pass.expose();
        let auth = |method: &str| {
            caps.lines()
                .any(|l| l.starts_with("AUTH ") && l.split_whitespace().any(|x| x == method))
        };
        if auth("LOGIN") && !auth("PLAIN") {
            command(&mut io, "AUTH LOGIN", &[334]).await?;
            command(&mut io, &B64.encode(user), &[334]).await?;
            command(&mut io, &B64.encode(pass), &[235]).await?;
        } else {
            let data = B64.encode(format!("\0{user}\0{pass}"));
            command(&mut io, &format!("AUTH PLAIN {data}"), &[235]).await?;
        }
    }
    command(&mut io, &format!("MAIL FROM:<{}>", c.from), &[250]).await?;
    for to in &c.to {
        command(&mut io, &format!("RCPT TO:<{to}>"), &[250, 251, 252]).await?;
    }
    command(&mut io, "DATA", &[354]).await?;
    command(&mut io, &message(c, text), &[250]).await?;
    // После подтверждения DATA сбой QUIT не должен дублировать письмо.
    let _ = command(&mut io, "QUIT", &[221]).await;
    Ok(())
}

pub(super) async fn send(
    c: &EmailConfig,
    text: &str,
    retries: u32,
    mut pause: Duration,
) -> Result<(), Failure> {
    for _ in 0..retries {
        match attempt(c, text).await {
            Err(Failure::Retry(..)) => tokio::time::sleep(pause).await,
            result => return result,
        }
        pause = (pause * 2).min(MAX_BACKOFF);
    }
    attempt(c, text).await
}
