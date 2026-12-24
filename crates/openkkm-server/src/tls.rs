//! Trusted localhost HTTPS certificate generator & user-level installer (works WITHOUT admin rights on Windows).

use openkkm_core::{OpenKkmError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TlsInstallResult {
    pub cert_path: String,
    pub key_path: String,
    pub https_port: u16,
    pub trusted_installed: bool,
    pub message: String,
}

fn reusable_certificate(crt: &Path, key: &Path) -> Result<Option<Vec<u8>>> {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName};
    let (Ok(cert), Ok(secret)) = (
        CertificateDer::from_pem_file(crt),
        PrivateKeyDer::from_pem_file(key),
    ) else {
        return Ok(None);
    };
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let Ok(pair) = rustls::sign::CertifiedKey::from_der(vec![cert.clone()], secret, &provider)
    else {
        return Ok(None);
    };
    let Ok(parsed) = rustls::server::ParsedCertificate::try_from(&cert) else {
        return Ok(None);
    };
    if pair.keys_match().is_err()
        || !["localhost", "127.0.0.1"].iter().all(|s| {
            ServerName::try_from(*s)
                .is_ok_and(|name| rustls::client::verify_server_name(&parsed, &name).is_ok())
        })
    {
        return Ok(None);
    }
    #[cfg(windows)]
    let status = {
        use base64::Engine;
        use std::os::windows::process::CommandExt;
        std::process::Command::new("powershell.exe")
            .args(["-NoProfile","-NonInteractive","-Command",r#"
$ErrorActionPreference = 'Stop'
$c = [Security.Cryptography.X509Certificates.X509Certificate2]::new([Convert]::FromBase64String($env:OPENKKM_CERT))
$now = Get-Date
if ($now -lt $c.NotBefore -or $now -ge $c.NotAfter) { exit 2 }
exit 0
"#])
            .env("OPENKKM_CERT",base64::engine::general_purpose::STANDARD.encode(cert.as_ref()))
            .creation_flags(0x0800_0000).status()
    };
    #[cfg(not(windows))]
    let status = std::process::Command::new("openssl")
        .args(["verify", "-CAfile"])
        .arg(crt)
        .arg(crt)
        .status();
    let status = status.map_err(|e| {
        OpenKkmError::Internal(format!("Не удалось проверить срок сертификата: {e}"))
    })?;
    match status.code() {
        Some(0) => Ok(Some(cert.to_vec())),
        Some(2) => Ok(None),
        _ => Err(OpenKkmError::Internal(
            "Ошибка проверки срока сертификата".into(),
        )),
    }
}

/// Generate a persistent PEM + DER certificate for `localhost` / `127.0.0.1` inside `<data_dir>/tls/`.
pub fn generate_localhost_cert_files(data_dir: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base_dir = if data_dir.is_absolute() {
        data_dir.to_path_buf()
    } else if let Ok(exe) = std::env::current_exe() {
        exe.parent()
            .map(|p| p.join(data_dir))
            .unwrap_or_else(|| data_dir.to_path_buf())
    } else {
        data_dir.to_path_buf()
    };
    let tls_dir = base_dir.join("tls");
    std::fs::create_dir_all(&tls_dir).map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось создать каталог TLS {}: {e}",
            tls_dir.display()
        ))
    })?;

    let cert_path = tls_dir.join("openkkm-localhost.crt");
    let key_path = tls_dir.join("openkkm-localhost.key");
    let der_path = tls_dir.join("openkkm-localhost.cer");
    if let Some(der) = reusable_certificate(&cert_path, &key_path)? {
        if std::fs::read(&der_path).ok().as_ref() != Some(&der) {
            std::fs::write(&der_path, der).map_err(|e| {
                OpenKkmError::Storage(format!("Ошибка сохранения сертификата: {e}"))
            })?;
        }
        return Ok((cert_path, key_path, der_path));
    }

    let mut params =
        rcgen::CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .map_err(|e| OpenKkmError::Internal(format!("Ошибка параметров сертификата: {e}")))?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "OpenKKM Localhost HTTPS");
    params
        .distinguished_name
        .push(rcgen::DnType::OrganizationName, "OpenKKM");
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::DigitalSignature,
        rcgen::KeyUsagePurpose::KeyEncipherment,
        rcgen::KeyUsagePurpose::KeyCertSign,
    ];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];

    let key_pair = rcgen::KeyPair::generate()
        .map_err(|e| OpenKkmError::Internal(format!("Ошибка генерации ключа TLS: {e}")))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| OpenKkmError::Internal(format!("Ошибка подписи сертификата TLS: {e}")))?;

    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    let cert_der = cert.der().to_vec();

    std::fs::write(&cert_path, cert_pem).map_err(|e| {
        OpenKkmError::Storage(format!("Не удалось записать {}: {e}", cert_path.display()))
    })?;
    std::fs::write(&key_path, key_pem).map_err(|e| {
        OpenKkmError::Storage(format!("Не удалось записать {}: {e}", key_path.display()))
    })?;
    std::fs::write(&der_path, cert_der).map_err(|e| {
        OpenKkmError::Storage(format!("Не удалось записать {}: {e}", der_path.display()))
    })?;

    Ok((cert_path, key_path, der_path))
}

/// Generate a persistent localhost certificate and install it into the current user's
/// Trusted Root store on Windows (`certutil -user -addstore Root` — NO admin rights required!).
pub fn install_trusted_localhost_cert(
    data_dir: &Path,
    https_port: u16,
) -> Result<TlsInstallResult> {
    let (cert_path, key_path, der_path) = generate_localhost_cert_files(data_dir)?;

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let output = std::process::Command::new("certutil")
            .args(["-user", "-addstore", "Root", &der_path.to_string_lossy()])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match output {
            Ok(out) if out.status.success() => Ok(TlsInstallResult {
                cert_path: cert_path.display().to_string(),
                key_path: key_path.display().to_string(),
                https_port,
                trusted_installed: true,
                message: format!(
                    "Сертификат установлен в доверенное хранилище текущего пользователя Windows (без прав админа). Перезапустите OpenKKM — HTTPS заработает на https://localhost:{https_port}/Execute."
                ),
            }),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                let std_o = String::from_utf8_lossy(&out.stdout);
                Ok(TlsInstallResult {
                    cert_path: cert_path.display().to_string(),
                    key_path: key_path.display().to_string(),
                    https_port,
                    trusted_installed: false,
                    message: format!(
                        "Сертификат создан ({}), но certutil не подтвердил установку: {} {}",
                        cert_path.display(),
                        std_o.trim(),
                        err.trim()
                    ),
                })
            }
            Err(e) => Ok(TlsInstallResult {
                cert_path: cert_path.display().to_string(),
                key_path: key_path.display().to_string(),
                https_port,
                trusted_installed: false,
                message: format!("Сертификат создан, но не удалось запустить certutil: {e}"),
            }),
        }
    }

    #[cfg(not(windows))]
    {
        let _ = der_path;
        Ok(TlsInstallResult {
            cert_path: cert_path.display().to_string(),
            key_path: key_path.display().to_string(),
            https_port,
            trusted_installed: false,
            message: format!(
                "Сертификат создан: {}. На Linux добавьте его в хранилище браузера или выполните `sudo trust anchor {}`.",
                cert_path.display(),
                cert_path.display()
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_localhost_cert_and_key_files() {
        let tmp = std::env::temp_dir().join(format!("openkkm_tls_test_{}", uuid::Uuid::new_v4()));
        let res = generate_localhost_cert_files(&tmp);
        assert!(res.is_ok());
        if let Ok((crt, key, der)) = res {
            assert!(crt.exists());
            assert!(key.exists());
            let before = std::fs::read(&key).ok();
            assert!(generate_localhost_cert_files(&tmp).is_ok());
            assert_eq!(before, std::fs::read(&key).ok());
            assert!(der.exists());
            let pem = std::fs::read_to_string(&crt).unwrap_or_default();
            assert!(pem.contains("BEGIN CERTIFICATE"));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
