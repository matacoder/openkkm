use chrono::{DateTime, Utc};
use openkkm_core::config::UpdateConfig;
use openkkm_core::{OpenKkmError, Result};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, RwLock};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub release_url: Option<String>,
    pub release_notes: Option<String>,
    pub asset_name: Option<String>,
    pub asset_download_url: Option<String>,
    pub sha256_url: Option<String>,
    pub checked_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub staged_restart_required: bool,
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            latest_version: None,
            update_available: false,
            release_url: None,
            release_notes: None,
            asset_name: None,
            asset_download_url: None,
            sha256_url: None,
            checked_at: None,
            last_error: None,
            staged_restart_required: false,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// Compare two semver strings (e.g., `"0.1.0"` vs `"v0.2.0"`).
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let parse = |s: &str| -> Option<(u64, u64, u64)> {
        let clean = s.trim().trim_start_matches('v').split('-').next()?;
        let mut parts = clean.split('.');
        let maj = parts.next()?.parse().ok()?;
        let min = parts.next().unwrap_or("0").parse().ok()?;
        let pat = parts.next().unwrap_or("0").parse().ok()?;
        Some((maj, min, pat))
    };
    match (parse(current), parse(candidate)) {
        (Some(c), Some(n)) => n > c,
        _ => false,
    }
}

fn expected_binary_asset_names() -> &'static [&'static str] {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        &["openkkm-server-windows-x86_64.exe", "openkkm-server.exe"]
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        &["openkkm-server-linux-x86_64", "openkkm-server"]
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        &["openkkm-server"]
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(bytes);
    let digest = ctx.finish();
    let mut out = String::with_capacity(64);
    for b in digest.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub struct AutoUpdater {
    config: RwLock<UpdateConfig>,
    status: RwLock<UpdateStatus>,
    http: reqwest::Client,
}

impl AutoUpdater {
    pub fn new(cfg: UpdateConfig) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .user_agent(format!("OpenKKM/{}", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(Self {
            config: RwLock::new(cfg),
            status: RwLock::new(UpdateStatus::default()),
            http,
        })
    }

    pub async fn status(&self) -> UpdateStatus {
        self.status.read().await.clone()
    }

    pub async fn check_now(&self) -> UpdateStatus {
        let cfg = self.config.read().await.clone();
        let url = format!(
            "https://api.github.com/repos/{}/releases/latest",
            cfg.github_repo.trim_matches('/')
        );

        let mut st = self.status.read().await.clone();
        st.checked_at = Some(Utc::now());

        match self.http.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.json::<GithubRelease>().await {
                Ok(rel) => {
                    let newer = is_newer_version(&st.current_version, &rel.tag_name);
                    let candidates = expected_binary_asset_names();
                    let bin_asset = rel
                        .assets
                        .iter()
                        .find(|a| candidates.iter().any(|c| a.name.eq_ignore_ascii_case(c)));
                    let sha_asset = rel
                        .assets
                        .iter()
                        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"));

                    st.latest_version = Some(rel.tag_name);
                    st.update_available = newer;
                    st.release_url = Some(rel.html_url);
                    st.release_notes = Some(rel.body.chars().take(1200).collect());
                    st.asset_name = bin_asset.map(|a| a.name.clone());
                    st.asset_download_url = bin_asset.map(|a| a.browser_download_url.clone());
                    st.sha256_url = sha_asset.map(|a| a.browser_download_url.clone());
                    st.last_error = None;
                }
                Err(e) => {
                    st.last_error = Some(format!("Ошибка разбора ответа GitHub Releases: {e}"));
                }
            },
            Ok(resp) => {
                st.last_error = Some(format!(
                    "GitHub Releases вернул статус {} (возможно релизов ещё нет)",
                    resp.status()
                ));
            }
            Err(e) => {
                st.last_error = Some(format!("Нет связи с сервером обновлений: {e}"));
            }
        }

        *self.status.write().await = st.clone();
        st
    }

    /// Download latest binary, verify SHA-256 against `SHA256SUMS.txt` (when available),
    /// and atomically swap the current executable (`openkkm-server.exe -> .bak`, new -> `.exe`).
    pub async fn apply_update(&self) -> Result<UpdateStatus> {
        let st = self.check_now().await;
        if !st.update_available {
            return Ok(st);
        }
        let download_url = st.asset_download_url.clone().ok_or_else(|| {
            OpenKkmError::Storage("В релизе не найден бинарный файл для текущей платформы".into())
        })?;
        let asset_name = st.asset_name.clone().unwrap_or_default();

        let bytes = self
            .http
            .get(&download_url)
            .send()
            .await
            .map_err(|e| OpenKkmError::Transport {
                endpoint: download_url.clone(),
                message: format!("Ошибка загрузки обновления: {e}"),
            })?
            .bytes()
            .await
            .map_err(|e| OpenKkmError::Transport {
                endpoint: download_url,
                message: format!("Ошибка чтения тела обновления: {e}"),
            })?;

        if bytes.len() < 100_000 {
            return Err(OpenKkmError::Protocol {
                protocol: "Updater".to_string(),
                message: "Загруженный файл обновления слишком мал и выглядит повреждённым".into(),
            });
        }

        // Verify SHA-256 checksum if SHA256SUMS.txt is published in the release
        if let Some(ref sha_url) = st.sha256_url {
            if let Ok(resp) = self.http.get(sha_url).send().await {
                if let Ok(sums_txt) = resp.text().await {
                    let expected = sums_txt.lines().find_map(|line| {
                        let mut parts = line.split_whitespace();
                        let hash = parts.next()?;
                        let fname = parts.next()?.trim_start_matches('*');
                        if fname.eq_ignore_ascii_case(&asset_name) {
                            Some(hash.to_ascii_lowercase())
                        } else {
                            None
                        }
                    });
                    if let Some(exp_hash) = expected {
                        let actual_hash = sha256_hex(&bytes);
                        if actual_hash != exp_hash {
                            return Err(OpenKkmError::Protocol {
                                protocol: "Updater".to_string(),
                                message: format!(
                                    "Несовпадение SHA-256 обновления: ожидалось {exp_hash}, получено {actual_hash}"
                                ),
                            });
                        }
                        tracing::info!(sha256 = %actual_hash, "Update SHA-256 verified");
                    }
                }
            }
        }

        let current_exe: PathBuf = std::env::current_exe().map_err(|e| {
            OpenKkmError::Storage(format!("Не удалось определить путь к текущему бинарнику: {e}"))
        })?;
        let new_exe = current_exe.with_extension("exe.new");
        let bak_exe = current_exe.with_extension("exe.bak");

        std::fs::write(&new_exe, &bytes)
            .map_err(|e| OpenKkmError::Storage(format!("Ошибка записи нового бинарника: {e}")))?;

        let _ = std::fs::remove_file(&bak_exe);
        std::fs::rename(&current_exe, &bak_exe).map_err(|e| {
            let _ = std::fs::remove_file(&new_exe);
            OpenKkmError::Storage(format!("Не удалось переименовать текущий исполняемый файл: {e}"))
        })?;
        if let Err(e) = std::fs::rename(&new_exe, &current_exe) {
            let _ = std::fs::rename(&bak_exe, &current_exe);
            return Err(OpenKkmError::Storage(format!(
                "Не удалось активировать новый бинарник (выполнен откат): {e}"
            )));
        }

        let mut updated = self.status.write().await;
        updated.staged_restart_required = true;
        updated.last_error = None;
        tracing::info!(
            version = ?updated.latest_version,
            "OpenKKM binary updated on disk; restart service/process to apply"
        );
        Ok(updated.clone())
    }

    pub fn spawn_background_checker(
        self: &Arc<Self>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let updater = Arc::clone(self);
        tokio::spawn(async move {
            let cfg = updater.config.read().await.clone();
            if !cfg.enabled {
                return;
            }
            let interval = Duration::from_secs(cfg.check_interval_hours.max(1) * 3600);

            // Delay initial check slightly so startup is instant
            tokio::select! {
                _ = shutdown_rx.changed() => return,
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            }

            loop {
                let st = updater.check_now().await;
                if st.update_available && updater.config.read().await.auto_apply {
                    if let Err(e) = updater.apply_update().await {
                        tracing::warn!(error = %e, "Background auto-update failed");
                    }
                }
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(interval) => {}
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_versions_correctly() {
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.9.9", "1.0.0"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));
        assert!(!is_newer_version("0.1.0", "v0.1.0"));
    }

    #[test]
    fn computes_standard_sha256() {
        // Official NIST FIPS 180-4 SHA-256 vector for "abc"
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
