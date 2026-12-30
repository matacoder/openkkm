//! Trusted localhost HTTPS certificate generator & user-level installer (works WITHOUT admin rights on Windows).
//!
//! Формат сертификата (версия 2):
//! * самоподписанный сертификат, который одновременно служит доверенным корнем и серверным
//!   сертификатом; он помечен как CA только с `pathLen = 0` и **NameConstraints** — разрешены
//!   исключительно `localhost`, `127.0.0.1` и `::1`. Даже при утечке ключа им нельзя подписать
//!   сертификат для внешнего сайта, который примет браузер;
//! * срок действия — 2 года (перевыпуск за 30 дней до окончания);
//! * закрытый ключ доступен только текущему пользователю (0600 на Unix, ACL на Windows);
//! * рядом хранится файл метаданных `openkkm-localhost.meta.json` (формат, SHA-256, срок),
//!   по которому сертификат проверяется без внешних утилит (`openssl`, PowerShell);
//! * сертификаты старого формата (без метаданных) перевыпускаются автоматически, а отпечатки
//!   заменённых сертификатов сохраняются в `openkkm-localhost.stale`, чтобы удалить их из
//!   хранилища доверенных корней при следующей установке.

use openkkm_core::{OpenKkmError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Текущая версия формата сертификата.
pub const CERT_FORMAT_VERSION: u32 = 2;
/// Срок действия сертификата в днях (2 года).
pub const CERT_VALIDITY_DAYS: i64 = 730;
/// За сколько дней до окончания срока сертификат перевыпускается.
pub const CERT_RENEW_BEFORE_DAYS: i64 = 30;

const CERT_FILE: &str = "openkkm-localhost.crt";
const KEY_FILE: &str = "openkkm-localhost.key";
const DER_FILE: &str = "openkkm-localhost.cer";
const META_FILE: &str = "openkkm-localhost.meta.json";
const STALE_FILE: &str = "openkkm-localhost.stale";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TlsInstallResult {
    pub cert_path: String,
    pub key_path: String,
    pub https_port: u16,
    pub trusted_installed: bool,
    pub message: String,
}

/// Метаданные сертификата, сохраняемые рядом с ним.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CertMeta {
    pub format: u32,
    /// SHA-256 от DER сертификата (hex).
    pub sha256: String,
    /// Дата окончания действия (UTC, `YYYY-MM-DD`).
    pub not_after: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(der: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, der).as_ref())
}

/// SHA-1 отпечаток (так его принимает `certutil -delstore`).
fn sha1_thumbprint(der: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, der).as_ref())
}

fn read_meta(path: &Path) -> Option<CertMeta> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Можно ли продолжать использовать сертификат (по метаданным и текущей дате).
fn meta_is_current(meta: &CertMeta, der: &[u8], today: chrono::NaiveDate) -> bool {
    let Ok(not_after) = chrono::NaiveDate::parse_from_str(&meta.not_after, "%Y-%m-%d") else {
        return false;
    };
    meta.format == CERT_FORMAT_VERSION
        && meta.sha256 == sha256_hex(der)
        && (not_after - today).num_days() > CERT_RENEW_BEFORE_DAYS
}

fn reusable_certificate(crt: &Path, key: &Path, meta: &Path) -> Option<Vec<u8>> {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName};
    let (Ok(cert), Ok(secret)) = (
        CertificateDer::from_pem_file(crt),
        PrivateKeyDer::from_pem_file(key),
    ) else {
        return None;
    };
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let pair = rustls::sign::CertifiedKey::from_der(vec![cert.clone()], secret, &provider).ok()?;
    let parsed = rustls::server::ParsedCertificate::try_from(&cert).ok()?;
    if pair.keys_match().is_err()
        || !["localhost", "127.0.0.1"].iter().all(|s| {
            ServerName::try_from(*s)
                .is_ok_and(|name| rustls::client::verify_server_name(&parsed, &name).is_ok())
        })
    {
        return None;
    }
    let meta = read_meta(meta)?;
    meta_is_current(&meta, cert.as_ref(), chrono::Utc::now().date_naive()).then(|| cert.to_vec())
}

fn resolve_tls_dir(data_dir: &Path) -> PathBuf {
    let base_dir = if data_dir.is_absolute() {
        data_dir.to_path_buf()
    } else if let Ok(exe) = std::env::current_exe() {
        exe.parent()
            .map(|p| p.join(data_dir))
            .unwrap_or_else(|| data_dir.to_path_buf())
    } else {
        data_dir.to_path_buf()
    };
    base_dir.join("tls")
}

/// Нужен ли перевыпуск сертификата (нет файлов, старый формат, истекает срок).
/// Вызывается, например, при старте HTTPS, чтобы предупредить о необходимости переустановки.
pub fn localhost_cert_needs_upgrade(data_dir: &Path) -> bool {
    let dir = resolve_tls_dir(data_dir);
    reusable_certificate(
        &dir.join(CERT_FILE),
        &dir.join(KEY_FILE),
        &dir.join(META_FILE),
    )
    .is_none()
}

/// Компоненты даты для `rcgen::date_time_ymd` (дата из chrono всегда корректна).
fn ymd(date: chrono::NaiveDate) -> (i32, u8, u8) {
    use chrono::Datelike;
    (
        date.year(),
        u8::try_from(date.month()).unwrap_or(1),
        u8::try_from(date.day()).unwrap_or(1),
    )
}

/// Параметры сертификата версии 2.
fn certificate_params(today: chrono::NaiveDate) -> Result<rcgen::CertificateParams> {
    let mut params = rcgen::CertificateParams::new(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ])
    .map_err(|e| OpenKkmError::Internal(format!("Ошибка параметров сертификата: {e}")))?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "OpenKKM Localhost HTTPS");
    params
        .distinguished_name
        .push(rcgen::DnType::OrganizationName, "OpenKKM");
    // Сертификат устанавливается в доверенные корни, поэтому он CA — но без промежуточных
    // (pathLen = 0) и только для локальных имён.
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    params.name_constraints = Some(rcgen::NameConstraints {
        permitted_subtrees: vec![
            rcgen::GeneralSubtree::DnsName("localhost".to_string()),
            rcgen::GeneralSubtree::IpAddress(rcgen::CidrSubnet::V4(
                [127, 0, 0, 1],
                [255, 255, 255, 255],
            )),
            rcgen::GeneralSubtree::IpAddress(rcgen::CidrSubnet::V6(
                std::net::Ipv6Addr::LOCALHOST.octets(),
                [0xff; 16],
            )),
        ],
        excluded_subtrees: Vec::new(),
    });
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::DigitalSignature,
        rcgen::KeyUsagePurpose::KeyEncipherment,
        rcgen::KeyUsagePurpose::KeyCertSign,
    ];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let not_before = today - chrono::Duration::days(1);
    let (y, m, d) = ymd(not_before);
    params.not_before = rcgen::date_time_ymd(y, m, d);
    let (y, m, d) = ymd(today + chrono::Duration::days(CERT_VALIDITY_DAYS));
    params.not_after = rcgen::date_time_ymd(y, m, d);
    Ok(params)
}

fn storage_err(path: &Path, e: std::io::Error) -> OpenKkmError {
    OpenKkmError::Storage(format!("Не удалось записать {}: {e}", path.display()))
}

/// Записывает закрытый ключ с доступом только для текущего пользователя.
fn write_private_key(path: &Path, pem: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| storage_err(path, e))?;
        // Если файл уже существовал, mode() не применяется — выставляем права явно.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| storage_err(path, e))?;
        f.write_all(pem.as_bytes())
            .map_err(|e| storage_err(path, e))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, pem).map_err(|e| storage_err(path, e))?;
    }
    #[cfg(windows)]
    restrict_windows_acl(path);
    Ok(())
}

/// SID текущего пользователя (через стандартную утилиту `whoami`).
#[cfg(windows)]
fn current_user_sid() -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .creation_flags(0x0800_0000)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let sid = text.trim().rsplit(',').next()?.trim().trim_matches('"');
    sid.starts_with("S-1-").then(|| sid.to_string())
}

/// Ограничивает ACL файла ключа: текущий пользователь, SYSTEM и Администраторы.
#[cfg(windows)]
fn restrict_windows_acl(path: &Path) {
    use std::os::windows::process::CommandExt;
    let Some(sid) = current_user_sid() else {
        tracing::warn!("Не удалось определить SID пользователя — права на ключ TLS не ограничены");
        return;
    };
    let status = std::process::Command::new("icacls")
        .arg(path)
        .args([
            "/inheritance:r",
            "/grant:r",
            &format!("*{sid}:F"),
            "/grant:r",
            "*S-1-5-18:F",
            "/grant:r",
            "*S-1-5-32-544:F",
        ])
        .creation_flags(0x0800_0000)
        .output();
    match status {
        Ok(o) if o.status.success() => {}
        Ok(o) => tracing::warn!(
            "icacls не ограничил права на ключ TLS: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => tracing::warn!("Не удалось запустить icacls для ключа TLS: {e}"),
    }
}

fn read_stale_thumbprints(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| l.len() == 40 && l.chars().all(|c| c.is_ascii_hexdigit()))
        .collect()
}

fn write_stale_thumbprints(path: &Path, list: &[String]) -> Result<()> {
    if list.is_empty() {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    std::fs::write(path, list.join("\n") + "\n").map_err(|e| storage_err(path, e))
}

/// Отпечатки заменённых сертификатов, которые нужно удалить из хранилища доверенных корней.
pub fn stale_thumbprints(data_dir: &Path) -> Vec<String> {
    read_stale_thumbprints(&resolve_tls_dir(data_dir).join(STALE_FILE))
}

/// Generate a persistent PEM + DER certificate for `localhost` / `127.0.0.1` / `::1` inside `<data_dir>/tls/`.
pub fn generate_localhost_cert_files(data_dir: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tls_dir = resolve_tls_dir(data_dir);
    std::fs::create_dir_all(&tls_dir).map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось создать каталог TLS {}: {e}",
            tls_dir.display()
        ))
    })?;

    let cert_path = tls_dir.join(CERT_FILE);
    let key_path = tls_dir.join(KEY_FILE);
    let der_path = tls_dir.join(DER_FILE);
    let meta_path = tls_dir.join(META_FILE);
    let stale_path = tls_dir.join(STALE_FILE);
    if let Some(der) = reusable_certificate(&cert_path, &key_path, &meta_path) {
        if std::fs::read(&der_path).ok().as_ref() != Some(&der) {
            std::fs::write(&der_path, der).map_err(|e| storage_err(&der_path, e))?;
        }
        return Ok((cert_path, key_path, der_path));
    }

    // Запоминаем отпечатки заменяемых сертификатов, чтобы удалить их из доверенных корней.
    let mut stale = read_stale_thumbprints(&stale_path);
    let old_ders = [std::fs::read(&der_path).ok(), {
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        CertificateDer::from_pem_file(&cert_path)
            .ok()
            .map(|c| c.to_vec())
    }];
    for der in old_ders.into_iter().flatten() {
        let tp = sha1_thumbprint(&der);
        if !stale.contains(&tp) {
            stale.push(tp);
        }
    }

    let params = certificate_params(chrono::Utc::now().date_naive())?;
    let key_pair = rcgen::KeyPair::generate()
        .map_err(|e| OpenKkmError::Internal(format!("Ошибка генерации ключа TLS: {e}")))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| OpenKkmError::Internal(format!("Ошибка подписи сертификата TLS: {e}")))?;

    let cert_der = cert.der().to_vec();
    let meta = CertMeta {
        format: CERT_FORMAT_VERSION,
        sha256: sha256_hex(&cert_der),
        not_after: (chrono::Utc::now().date_naive() + chrono::Duration::days(CERT_VALIDITY_DAYS))
            .format("%Y-%m-%d")
            .to_string(),
    };
    let new_tp = sha1_thumbprint(&cert_der);
    stale.retain(|t| t != &new_tp);

    write_private_key(&key_path, &key_pair.serialize_pem())?;
    std::fs::write(&cert_path, cert.pem()).map_err(|e| storage_err(&cert_path, e))?;
    std::fs::write(&der_path, &cert_der).map_err(|e| storage_err(&der_path, e))?;
    let meta_json = serde_json::to_string_pretty(&meta)
        .map_err(|e| OpenKkmError::Internal(format!("Ошибка метаданных сертификата: {e}")))?;
    std::fs::write(&meta_path, meta_json).map_err(|e| storage_err(&meta_path, e))?;
    write_stale_thumbprints(&stale_path, &stale)?;

    Ok((cert_path, key_path, der_path))
}

/// Проверяет именно настроенный сертификат, в том числе после отмены установки.
#[cfg(windows)]
pub(crate) fn trusted_by_current_user(path: &str) -> bool {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    use std::os::windows::process::CommandExt;

    let Ok(cert) = CertificateDer::from_pem_file(path) else {
        return false;
    };
    std::process::Command::new("certutil")
        .args(["-user", "-store", "Root", &sha1_thumbprint(&cert)])
        .creation_flags(0x0800_0000)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Удаляет из хранилища доверенных корней текущего пользователя заменённые сертификаты OpenKKM.
/// Возвращает число удалённых. Windows может показать окно подтверждения, поэтому функция
/// вызывается только по действию пользователя (установка сертификата).
#[cfg(windows)]
fn remove_stale_from_user_root(data_dir: &Path) -> usize {
    use std::os::windows::process::CommandExt;
    let stale_path = resolve_tls_dir(data_dir).join(STALE_FILE);
    let mut left = Vec::new();
    let mut removed = 0;
    for tp in read_stale_thumbprints(&stale_path) {
        let ok = std::process::Command::new("certutil")
            .args(["-user", "-delstore", "Root", &tp])
            .creation_flags(0x0800_0000)
            .output()
            .is_ok_and(|o| o.status.success());
        if ok {
            removed += 1;
        } else {
            left.push(tp);
        }
    }
    if let Err(e) = write_stale_thumbprints(&stale_path, &left) {
        tracing::warn!("Не удалось обновить список заменённых сертификатов: {e}");
    }
    removed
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
        let removed = remove_stale_from_user_root(data_dir);
        let removed_note = if removed > 0 {
            format!(" Удалено устаревших сертификатов OpenKKM из хранилища: {removed}.")
        } else {
            String::new()
        };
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
                    "Сертификат установлен в доверенное хранилище текущего пользователя Windows (без прав админа).{removed_note} Перезапустите OpenKKM — HTTPS заработает на https://localhost:{https_port}/Execute."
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
        let stale = stale_thumbprints(data_dir);
        let stale_note = if stale.is_empty() {
            String::new()
        } else {
            " Если ранее устанавливался старый сертификат OpenKKM, удалите его из хранилища браузера.".to_string()
        };
        Ok(TlsInstallResult {
            cert_path: cert_path.display().to_string(),
            key_path: key_path.display().to_string(),
            https_port,
            trusted_installed: false,
            message: format!(
                "Сертификат создан: {}. На Linux добавьте его в хранилище браузера или выполните `sudo trust anchor {}`.{stale_note}",
                cert_path.display(),
                cert_path.display()
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("openkkm_tls_test_{}", uuid::Uuid::new_v4()))
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn generates_localhost_cert_and_key_files() {
        let tmp = tmp_dir();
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
            assert!(!localhost_cert_needs_upgrade(&tmp));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn certificate_is_name_constrained_ca_with_path_len_zero_and_two_year_validity() {
        let tmp = tmp_dir();
        let res = generate_localhost_cert_files(&tmp);
        assert!(res.is_ok());
        if let Ok((_, _, der_path)) = res {
            let der = std::fs::read(&der_path).unwrap_or_default();
            // OID 2.5.29.30 (nameConstraints).
            assert!(contains(&der, &[0x06, 0x03, 0x55, 0x1d, 0x1e]));
            // BasicConstraints { cA: TRUE, pathLenConstraint: 0 }.
            assert!(contains(
                &der,
                &[0x30, 0x06, 0x01, 0x01, 0xff, 0x02, 0x01, 0x00]
            ));
            // Неограниченный CA ({ cA: TRUE } без pathLen) больше не выпускается.
            assert!(!contains(&der, &[0x30, 0x03, 0x01, 0x01, 0xff]));
            // Разрешённое имя localhost внутри NameConstraints.
            assert!(contains(&der, b"localhost"));
            let meta = read_meta(&tmp.join("tls").join(META_FILE));
            assert!(meta.is_some());
            if let Some(meta) = meta {
                assert_eq!(meta.format, CERT_FORMAT_VERSION);
                assert_eq!(meta.sha256, sha256_hex(&der));
                let na = chrono::NaiveDate::parse_from_str(&meta.not_after, "%Y-%m-%d");
                assert!(na.is_ok());
                if let Ok(na) = na {
                    let days = (na - chrono::Utc::now().date_naive()).num_days();
                    assert!((CERT_VALIDITY_DAYS - 1..=CERT_VALIDITY_DAYS).contains(&days));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn legacy_certificate_without_metadata_is_reissued_and_marked_stale() {
        let tmp = tmp_dir();
        let tls = tmp.join("tls");
        assert!(std::fs::create_dir_all(&tls).is_ok());
        // Сертификат старого формата: неограниченный CA без метаданных.
        let mut params =
            rcgen::CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
                .unwrap_or_else(|_| unreachable!());
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let kp = rcgen::KeyPair::generate().unwrap_or_else(|_| unreachable!());
        let old = params.self_signed(&kp).unwrap_or_else(|_| unreachable!());
        let _ = std::fs::write(tls.join(CERT_FILE), old.pem());
        let _ = std::fs::write(tls.join(KEY_FILE), kp.serialize_pem());
        let _ = std::fs::write(tls.join(DER_FILE), old.der().as_ref());
        assert!(localhost_cert_needs_upgrade(&tmp));

        assert!(generate_localhost_cert_files(&tmp).is_ok());
        let new_der = std::fs::read(tls.join(DER_FILE)).unwrap_or_default();
        assert_ne!(new_der, old.der().to_vec());
        assert!(contains(&new_der, &[0x06, 0x03, 0x55, 0x1d, 0x1e]));
        assert_eq!(stale_thumbprints(&tmp), vec![sha1_thumbprint(old.der())]);
        assert!(!localhost_cert_needs_upgrade(&tmp));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn expiring_or_tampered_metadata_forces_renewal() {
        let today = chrono::Utc::now().date_naive();
        let der = b"cert";
        let meta = |days: i64, format: u32, sha: String| CertMeta {
            format,
            sha256: sha,
            not_after: (today + chrono::Duration::days(days))
                .format("%Y-%m-%d")
                .to_string(),
        };
        assert!(meta_is_current(&meta(400, 2, sha256_hex(der)), der, today));
        assert!(!meta_is_current(&meta(10, 2, sha256_hex(der)), der, today));
        assert!(!meta_is_current(&meta(400, 1, sha256_hex(der)), der, today));
        assert!(!meta_is_current(
            &meta(400, 2, sha256_hex(b"x")),
            der,
            today
        ));
    }

    #[cfg(unix)]
    #[test]
    fn private_key_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tmp_dir();
        let res = generate_localhost_cert_files(&tmp);
        assert!(res.is_ok());
        if let Ok((_, key, _)) = res {
            let mode = std::fs::metadata(&key)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0);
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
