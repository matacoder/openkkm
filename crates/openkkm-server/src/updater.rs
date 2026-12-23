use chrono::{DateTime, Utc};
use openkkm_core::config::UpdateConfig;
use openkkm_core::{OpenKkmError, Result};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, RwLock};

/// Clean up leftover temporary files from a previous self-update (`.old.*.exe`, `.exe.bak`, `.exe.new`).
pub fn cleanup_old_update_artifacts() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy().to_ascii_lowercase();
        if s.ends_with(".exe.bak")
            || s.ends_with(".exe.new")
            || (s.contains(".old.") && s.ends_with(".exe"))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(windows)]
fn build_windows_update_helper_script(
    old_pid: u32,
    current_exe: &Path,
    new_exe: Option<&Path>,
    relaunch_args: &[String],
) -> String {
    let cur = current_exe.display();
    let args_str = relaunch_args
        .iter()
        .map(|a| {
            if a.contains(' ') || a.contains('\t') {
                format!("\"{}\"", a.replace('"', "\"\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    let mut script = String::from("@echo off\r\nchcp 65001 >nul\r\n");
    // Wait until the old openkkm-server.exe PID actually exits (up to ~15 seconds)
    script.push_str("set WAIT_LEFT=30\r\n");
    script.push_str(":wait_exit\r\n");
    script.push_str(&format!(
        "tasklist /FI \"PID eq {old_pid}\" /NH 2>nul | findstr /C:\"{old_pid}\" >nul\r\n"
    ));
    script.push_str("if errorlevel 1 goto apply_swap\r\n");
    script.push_str("set /a WAIT_LEFT-=1\r\n");
    script.push_str("if %WAIT_LEFT% LEQ 0 goto apply_swap\r\n");
    script.push_str("ping -n 2 127.0.0.1 >nul\r\n");
    script.push_str("goto wait_exit\r\n");
    script.push_str(":apply_swap\r\n");

    if let Some(new_path) = new_exe {
        let new_p = new_path.display();
        script.push_str("set RETRIES=20\r\n");
        script.push_str(":loop\r\n");
        script.push_str(&format!("move /Y \"{new_p}\" \"{cur}\" >nul 2>&1\r\n"));
        script.push_str("if not errorlevel 1 goto launch\r\n");
        script.push_str("set /a RETRIES-=1\r\n");
        script.push_str("if %RETRIES% LEQ 0 goto cleanup\r\n");
        script.push_str("ping -n 2 127.0.0.1 >nul\r\n");
        script.push_str("goto loop\r\n");
    }

    script.push_str(":launch\r\n");
    if args_str.is_empty() {
        script.push_str(&format!("start \"\" \"{cur}\" run --silent\r\n"));
    } else {
        script.push_str(&format!("start \"\" \"{cur}\" {args_str}\r\n"));
    }
    script.push_str(":cleanup\r\n");
    script.push_str("del \"%~f0\" >nul 2>&1\r\n");
    script
}

#[cfg(windows)]
fn collect_relaunch_args() -> Vec<String> {
    let mut raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.is_empty() {
        return vec!["run".to_string(), "--silent".to_string()];
    }
    if !raw.iter().any(|a| a == "--silent") {
        // Ensure a silent restart in the tray so the existing browser tab reloads cleanly
        if !raw.iter().any(|a| a == "run" || a == "service") {
            raw.push("run".to_string());
        }
        if !raw.iter().any(|a| a == "service") {
            raw.push("--silent".to_string());
        }
    }
    raw
}

#[cfg(windows)]
fn spawn_windows_update_helper(current_exe: &Path, new_exe: Option<&Path>) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let pid = std::process::id();
    let script_path = std::env::temp_dir().join(format!("openkkm-update-{pid}.cmd"));
    let args = collect_relaunch_args();
    let script = build_windows_update_helper_script(pid, current_exe, new_exe, &args);
    std::fs::write(&script_path, script.as_bytes()).map_err(|e| {
        OpenKkmError::Storage(format!("Не удалось создать скрипт автообновления: {e}"))
    })?;

    std::process::Command::new("cmd.exe")
        .args(["/C", &script_path.to_string_lossy()])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| {
            OpenKkmError::Storage(format!("Не удалось запустить помощник автообновления: {e}"))
        })?;
    Ok(())
}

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
    pub auto_apply: bool,
    pub auto_apply_only_when_shift_closed: bool,
    pub deferred_until_shift_closed: bool,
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
            auto_apply: false,
            auto_apply_only_when_shift_closed: true,
            deferred_until_shift_closed: false,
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
        let st = UpdateStatus {
            auto_apply: cfg.auto_apply,
            auto_apply_only_when_shift_closed: cfg.auto_apply_only_when_shift_closed,
            ..UpdateStatus::default()
        };
        Arc::new(Self {
            config: RwLock::new(cfg),
            status: RwLock::new(st),
            http,
        })
    }

    pub async fn status(&self) -> UpdateStatus {
        let cfg = self.config.read().await.clone();
        let mut st = self.status.read().await.clone();
        st.auto_apply = cfg.auto_apply;
        st.auto_apply_only_when_shift_closed = cfg.auto_apply_only_when_shift_closed;
        st
    }

    pub async fn config_snapshot(&self) -> UpdateConfig {
        self.config.read().await.clone()
    }

    pub async fn update_config(&self, cfg: UpdateConfig) {
        {
            let mut st = self.status.write().await;
            st.auto_apply = cfg.auto_apply;
            st.auto_apply_only_when_shift_closed = cfg.auto_apply_only_when_shift_closed;
            if !cfg.auto_apply {
                st.deferred_until_shift_closed = false;
            }
        }
        *self.config.write().await = cfg;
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
        let pid = std::process::id();
        let new_exe = current_exe.with_extension("exe.new");
        let old_exe = current_exe.with_extension(format!("old.{pid}.exe"));

        std::fs::write(&new_exe, &bytes).map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                OpenKkmError::Storage(
                    "Папка с программой защищена от записи (например, Program Files). Перенесите openkkm-server.exe в папку пользователя (например, C:\\Users\\...\\OpenKKM).".into()
                )
            } else {
                OpenKkmError::Storage(format!("Ошибка записи нового бинарника: {e}"))
            }
        })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&new_exe, std::fs::Permissions::from_mode(0o755));
        }

        let swapped_directly = match std::fs::rename(&current_exe, &old_exe) {
            Ok(()) => match std::fs::rename(&new_exe, &current_exe) {
                Ok(()) => true,
                Err(e) => {
                    let _ = std::fs::rename(&old_exe, &current_exe);
                    let _ = std::fs::remove_file(&new_exe);
                    return Err(OpenKkmError::Storage(format!(
                        "Не удалось активировать новый бинарник (выполнен откат): {e}"
                    )));
                }
            },
            Err(e) => {
                #[cfg(windows)]
                {
                    // On Windows, AV/Defender or NTFS image locks can return os error 5 (Access Denied)
                    // or os error 32 (Sharing Violation) when renaming a running .exe in place.
                    // Fall back to a hidden post-exit helper that waits for this process to exit,
                    // atomically moves new_exe -> current_exe, and relaunches OpenKKM automatically.
                    tracing::info!(
                        error = %e,
                        "Direct in-place exe rename blocked on Windows; using post-exit helper"
                    );
                    false
                }
                #[cfg(not(windows))]
                {
                    let _ = std::fs::remove_file(&new_exe);
                    return Err(OpenKkmError::Storage(format!(
                        "Не удалось переименовать текущий исполняемый файл: {e}"
                    )));
                }
            }
        };

        #[cfg(windows)]
        {
            let pending_new = if swapped_directly {
                None
            } else {
                Some(new_exe.as_path())
            };
            spawn_windows_update_helper(&current_exe, pending_new)?;
        }

        #[cfg(not(windows))]
        let _ = swapped_directly;

        let mut updated = self.status.write().await;
        updated.staged_restart_required = true;
        updated.last_error = None;
        tracing::info!(
            version = ?updated.latest_version,
            "OpenKKM binary updated; initiating graceful restart"
        );
        Ok(updated.clone())
    }

    pub fn spawn_background_checker(
        self: &Arc<Self>,
        mut shutdown_rx: watch::Receiver<bool>,
        is_any_shift_open: Arc<dyn Fn() -> bool + Send + Sync>,
        shutdown_tx: Option<watch::Sender<bool>>,
    ) {
        let updater = Arc::clone(self);
        tokio::spawn(async move {
            // Delay initial check slightly so startup is instant
            tokio::select! {
                _ = shutdown_rx.changed() => return,
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            }

            loop {
                let cfg = updater.config.read().await.clone();
                if cfg.enabled {
                    let st = updater.check_now().await;
                    if st.update_available && cfg.auto_apply {
                        let shift_open = is_any_shift_open();
                        if cfg.auto_apply_only_when_shift_closed && shift_open {
                            updater.status.write().await.deferred_until_shift_closed = true;
                            tracing::info!(
                                latest = ?st.latest_version,
                                "Auto-update deferred because a fiscal shift is currently open"
                            );
                        } else {
                            updater.status.write().await.deferred_until_shift_closed = false;
                            match updater.apply_update().await {
                                Ok(applied) if applied.staged_restart_required => {
                                    tracing::info!(
                                        version = ?applied.latest_version,
                                        "Background auto-update applied; triggering graceful restart"
                                    );
                                    if let Some(ref tx) = shutdown_tx {
                                        let _ = tx.send(true);
                                        break;
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    tracing::warn!(error = %e, "Background auto-update failed");
                                }
                            }
                        }
                    }
                }
                let interval_secs = if updater.status.read().await.deferred_until_shift_closed {
                    // Check every 10 minutes while waiting for shift close
                    600
                } else {
                    cfg.check_interval_hours.max(1) * 3600
                };
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(interval_secs)) => {}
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

    #[cfg(windows)]
    #[test]
    fn builds_windows_post_exit_update_script() {
        let cur = Path::new(r"C:\Users\Cashier\OpenKKM\openkkm-server.exe");
        let new = Path::new(r"C:\Users\Cashier\OpenKKM\openkkm-server.exe.new");
        let s = build_windows_update_helper_script(
            4242,
            cur,
            Some(new),
            &["run".to_string(), "--silent".to_string()],
        );
        assert!(s.contains("PID eq 4242"));
        assert!(s.contains("move /Y"));
        assert!(s.contains("openkkm-server.exe.new"));
        assert!(s.contains("run --silent"));
    }
}
