//! Cross-platform user-level autostart, self-installation into `%LOCALAPPDATA%\OpenKKM`,
//! and Desktop / Start Menu shortcut manager (works WITHOUT administrator rights).
//!
//! - **Windows**:
//!   - Relocates freshly downloaded `.exe` binaries from Downloads/Desktop/Temp into a permanent
//!     `%LOCALAPPDATA%\OpenKKM\openkkm-server.exe` folder (preserving existing config/data).
//!   - Creates `OpenKKM.lnk` on the Desktop and in the Start Menu with our custom `.ico` icon.
//!   - Writes a hidden UTF-16LE VBS launcher (`openkkm-autostart.vbs`) next to the executable
//!     and registers it in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\OpenKKM`.
//! - **Linux**: creates `~/.config/autostart/openkkm.desktop` and `~/.local/share/applications/openkkm.desktop`.

use openkkm_core::{AppConfig, OpenKkmError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub method: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShortcutStatus {
    pub exe_path: String,
    pub install_dir: String,
    pub desktop_shortcut: String,
    pub start_menu_shortcut: String,
    pub desktop_exists: bool,
}

/// Encode text as UTF-16LE with BOM so Windows `wscript.exe` handles Cyrillic usernames
/// and descriptions identically on any system locale.
pub fn encode_utf16le_with_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.push(0xFF);
    bytes.push(0xFE);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn write_utf16le_with_bom(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, encode_utf16le_with_bom(text))
}

/// Build the hidden VBS launcher script content for Windows (runs OpenKKM with no console window).
pub fn build_windows_vbs(exe_dir: &Path, exe_path: &Path, config_path: &Path) -> String {
    let dir = exe_dir.to_string_lossy().replace('"', "\"\"");
    let exe = exe_path.to_string_lossy().replace('"', "\"\"");
    let cfg = config_path.to_string_lossy().replace('"', "\"\"");
    format!(
        "Set ws = CreateObject(\"WScript.Shell\")\r\n\
         ws.CurrentDirectory = \"{dir}\"\r\n\
         ws.Run \"\"\"{exe}\"\" --config \"\"{cfg}\"\" run --silent\", 0, False\r\n"
    )
}

/// Build a VBScript that creates `OpenKKM.lnk` on the current user's Desktop and Start Menu.
pub fn build_windows_shortcuts_vbs(exe_dir: &Path, exe_path: &Path, icon_path: &Path) -> String {
    let dir = exe_dir.to_string_lossy().replace('"', "\"\"");
    let exe = exe_path.to_string_lossy().replace('"', "\"\"");
    let ico = icon_path.to_string_lossy().replace('"', "\"\"");
    format!(
        "On Error Resume Next\r\n\
         Set ws = CreateObject(\"WScript.Shell\")\r\n\
         desk = ws.SpecialFolders(\"Desktop\")\r\n\
         If desk <> \"\" Then\r\n\
           Set sc = ws.CreateShortcut(desk & \"\\OpenKKM.lnk\")\r\n\
           sc.TargetPath = \"{exe}\"\r\n\
           sc.WorkingDirectory = \"{dir}\"\r\n\
           sc.IconLocation = \"{ico},0\"\r\n\
           sc.Description = \"OpenKKM — Настройки кассы и эквайринга\"\r\n\
           sc.Save\r\n\
         End If\r\n\
         progs = ws.SpecialFolders(\"Programs\")\r\n\
         If progs <> \"\" Then\r\n\
           Set sc2 = ws.CreateShortcut(progs & \"\\OpenKKM.lnk\")\r\n\
           sc2.TargetPath = \"{exe}\"\r\n\
           sc2.WorkingDirectory = \"{dir}\"\r\n\
           sc2.IconLocation = \"{ico},0\"\r\n\
           sc2.Description = \"OpenKKM — Настройки кассы и эквайринга\"\r\n\
           sc2.Save\r\n\
         End If\r\n"
    )
}

/// Build the XDG autostart `.desktop` file content for Linux.
pub fn build_linux_desktop(exe_path: &Path, config_path: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=OpenKKM\n\
         Comment=OpenKKM Fiscal & Acquiring Bridge\n\
         Exec=\"{}\" --config \"{}\" run --silent\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        exe_path.display(),
        config_path.display()
    )
}

/// Default permanent per-user installation directory on Windows (`%LOCALAPPDATA%\OpenKKM`).
pub fn default_windows_install_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|base| PathBuf::from(base).join("OpenKKM"))
}

/// Permanent Windows executable path (`%LOCALAPPDATA%\OpenKKM\openkkm-server.exe`).
pub fn installed_exe_path() -> Option<PathBuf> {
    default_windows_install_dir().map(|d| d.join("openkkm-server.exe"))
}

/// Returns `true` on Windows when `%LOCALAPPDATA%\OpenKKM\openkkm-server.exe` already exists.
pub fn installed_exe_exists() -> bool {
    #[cfg(windows)]
    {
        installed_exe_path().is_some_and(|p| p.exists())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Decide whether `exe_path` looks like a freshly downloaded release executable
/// (e.g. `Downloads\openkkm-server-windows-x86_64 (3).exe`) that should be automatically
/// installed into `install_dir\openkkm-server.exe`.
pub fn should_relocate_exe(exe_path: &Path, install_dir: &Path) -> bool {
    let normalize = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };

    let exe_norm = normalize(exe_path);
    let target_norm = normalize(&install_dir.join("openkkm-server.exe"));

    if exe_norm == target_norm {
        return false;
    }

    // Never relocate developer Cargo builds
    if exe_norm.contains("\\target\\debug\\")
        || exe_norm.contains("\\target\\release\\")
        || exe_norm.contains("\\target\\x86_64")
    {
        return false;
    }

    let file_name = exe_path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    // Downloaded release binary name (e.g. openkkm-server-windows-x86_64.exe or ... (3).exe)
    if file_name.starts_with("openkkm-server-windows") {
        return true;
    }

    // Launched directly from Downloads / Desktop / Temp folders
    let transient_markers = [
        "\\downloads\\",
        "\\загрузки\\",
        "\\desktop\\",
        "\\рабочий стол\\",
        "\\appdata\\local\\temp\\",
        "\\temp\\",
    ];
    transient_markers.iter().any(|m| exe_norm.contains(m))
}

/// Returns `true` when the currently running binary should relocate itself into
/// `%LOCALAPPDATA%\OpenKKM\openkkm-server.exe`.
pub fn current_exe_needs_relocation() -> bool {
    #[cfg(windows)]
    {
        if std::env::var("OPENKKM_NO_RELOCATE").ok().as_deref() == Some("1")
            || std::env::var("OPENKKM_RELOCATED").ok().as_deref() == Some("1")
        {
            return false;
        }
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Some(install_dir) = default_windows_install_dir() else {
            return false;
        };
        should_relocate_exe(&exe, &install_dir)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Probe `http://127.0.0.1:{port}/health`; if the exact same OpenKKM version is already running,
/// open its Settings window in the browser and return `true` so the caller can exit cleanly
/// without restarting the active server or interrupting an open fiscal shift.
pub async fn try_focus_running_same_version(port: u16) -> bool {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(350))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let url = format!("http://127.0.0.1:{port}/health");
    let Ok(resp) = client.get(&url).send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return false;
    };
    let is_openkkm = json
        .get("server")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("OpenKKM"));
    let same_ver = json
        .get("version")
        .and_then(|v| v.as_str())
        .is_some_and(|v| v == env!("CARGO_PKG_VERSION"));
    if is_openkkm && same_ver {
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            port,
            "OpenKKM is already running — opening Settings window without restarting"
        );
        crate::browsers::open_settings_window(&format!("http://127.0.0.1:{port}/"));
        return true;
    }
    false
}

#[cfg(windows)]
fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else if ty.is_file() && !dst_path.exists() {
            let _ = std::fs::copy(entry.path(), dst_path);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn migrate_config_and_data_if_needed(src_dir: &Path, dst_dir: &Path) {
    let dst_cfg_path = dst_dir.join("openkkm.toml");
    if dst_cfg_path.exists() || src_dir == dst_dir {
        return;
    }

    let src_data = src_dir.join("data");
    let dst_data = dst_dir.join("data");
    if src_data.is_dir() && !dst_data.exists() {
        if let Err(e) = copy_dir_recursive(&src_data, &dst_data) {
            tracing::warn!(error = %e, "Could not migrate existing data/ directory into LocalAppData");
        }
    }

    let src_cfg_path = src_dir.join("openkkm.toml");
    if src_cfg_path.is_file() {
        if let Ok(mut cfg) = AppConfig::load_or_default(&src_cfg_path) {
            let src_prefix = src_dir.to_string_lossy().to_string();
            let dst_prefix = dst_dir.to_string_lossy().to_string();
            let rewrite = |val: &str| -> String {
                if val.to_lowercase().starts_with(&src_prefix.to_lowercase()) {
                    format!("{dst_prefix}{}", &val[src_prefix.len()..])
                } else {
                    val.to_string()
                }
            };
            if !cfg.server.data_dir.is_empty() {
                cfg.server.data_dir = rewrite(&cfg.server.data_dir);
            }
            if let Some(ref c) = cfg.server.tls_cert_path {
                cfg.server.tls_cert_path = Some(rewrite(c));
            }
            if let Some(ref k) = cfg.server.tls_key_path {
                cfg.server.tls_key_path = Some(rewrite(k));
            }
            if let Err(e) = cfg.save(&dst_cfg_path) {
                tracing::warn!(error = %e, "Could not save migrated openkkm.toml into LocalAppData");
            } else {
                tracing::info!(
                    from = %src_cfg_path.display(),
                    to = %dst_cfg_path.display(),
                    "Migrated existing OpenKKM configuration into LocalAppData"
                );
            }
        }
    }
}

/// On Windows, when launched from a transient folder (Downloads / Desktop / Temp) or under a
/// release download filename (`openkkm-server-windows-x86_64 (3).exe`), automatically install into
/// `%LOCALAPPDATA%\OpenKKM\openkkm-server.exe`, create Desktop & Start Menu shortcuts, launch the
/// installed copy, and return `true` so the temporary downloader binary exits cleanly.
pub async fn maybe_relocate_to_install_dir(port: u16, forward_args: &[String]) -> bool {
    #[cfg(not(windows))]
    {
        let _ = (port, forward_args);
        false
    }

    #[cfg(windows)]
    {
        if !current_exe_needs_relocation() {
            return false;
        }
        let Ok(current_exe) = std::env::current_exe() else {
            return false;
        };
        let Some(install_dir) = default_windows_install_dir() else {
            return false;
        };
        let target_exe = install_dir.join("openkkm-server.exe");

        if let Err(e) = std::fs::create_dir_all(&install_dir) {
            tracing::warn!(
                error = %e,
                dir = %install_dir.display(),
                "Could not create LocalAppData OpenKKM directory; running in place"
            );
            return false;
        }

        if let Some(src_dir) = current_exe.parent() {
            migrate_config_and_data_if_needed(src_dir, &install_dir);
        }

        // Ask any running OpenKKM instance to shut down gracefully so we can replace the binary cleanly
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(1200))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let _ = client
            .post(format!("http://127.0.0.1:{port}/api/shutdown"))
            .header("X-OpenKKM-Takeover", "1")
            .send()
            .await;

        // Brief wait for previous instance to release files & ports
        tokio::time::sleep(std::time::Duration::from_millis(450)).await;

        let pid = std::process::id();
        let staging = install_dir.join(format!("openkkm-server.{pid}.exe.new"));
        if let Err(e) = std::fs::copy(&current_exe, &staging) {
            tracing::warn!(
                error = %e,
                "Could not stage openkkm-server.exe into LocalAppData; running in place"
            );
            return false;
        }

        let old_backup = install_dir.join(format!("openkkm-server.old.{pid}.exe"));
        let mut installed = false;
        for attempt in 0..8 {
            if attempt == 2 {
                let _ = crate::service::terminate_other_openkkm_instances_windows();
            }
            if target_exe.exists() {
                let _ = std::fs::remove_file(&old_backup);
                // Windows allows renaming an executable even if a stale handle exists
                if std::fs::rename(&target_exe, &old_backup).is_err() {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    continue;
                }
            }
            match std::fs::rename(&staging, &target_exe) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&old_backup);
                    installed = true;
                    break;
                }
                Err(_) => {
                    // Roll back backup if rename failed
                    if old_backup.exists() && !target_exe.exists() {
                        let _ = std::fs::rename(&old_backup, &target_exe);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
        }

        if !installed {
            let _ = std::fs::remove_file(&staging);
            tracing::warn!(
                target = %target_exe.display(),
                "Could not replace installed openkkm-server.exe; running in place"
            );
            return false;
        }

        // Write .ico and create Desktop + Start Menu shortcuts pointing to the permanent binary
        let _ = ensure_desktop_shortcuts_for(&target_exe);

        tracing::info!(
            from = %current_exe.display(),
            to = %target_exe.display(),
            "Installed OpenKKM into LocalAppData and launching permanent copy"
        );

        let mut cmd = std::process::Command::new(&target_exe);
        cmd.current_dir(&install_dir)
            .args(forward_args)
            .env("OPENKKM_RELOCATED", "1");
        match cmd.spawn() {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    target = %target_exe.display(),
                    "Failed to spawn installed OpenKKM binary; running in place"
                );
                false
            }
        }
    }
}

fn resolve_paths(config_path: Option<&Path>) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let exe = std::env::current_exe().map_err(|e| {
        OpenKkmError::Storage(format!("Не удалось определить путь к openkkm-server: {e}"))
    })?;
    let exe_dir = exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let cfg = match config_path {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => exe_dir.join(p),
        None => exe_dir.join("openkkm.toml"),
    };
    Ok((exe_dir, exe, cfg))
}

fn preferred_shortcut_exe() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        if current_exe_needs_relocation() {
            if let Some(installed) = installed_exe_path().filter(|p| p.exists()) {
                return Ok(installed);
            }
        }
    }
    std::env::current_exe().map_err(|e| {
        OpenKkmError::Storage(format!("Не удалось определить путь к openkkm-server: {e}"))
    })
}

/// Inspect Desktop & Start Menu shortcut status without modifying files.
pub fn check_shortcuts() -> ShortcutStatus {
    let exe = preferred_shortcut_exe().unwrap_or_else(|_| PathBuf::from("openkkm-server.exe"));
    let install_dir = exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    #[cfg(windows)]
    {
        let desktop_path = std::env::var_os("USERPROFILE")
            .map(|h| PathBuf::from(h).join("Desktop").join("OpenKKM.lnk"))
            .unwrap_or_default();
        let start_menu_path = std::env::var_os("APPDATA")
            .map(|a| {
                PathBuf::from(a)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs")
                    .join("OpenKKM.lnk")
            })
            .unwrap_or_default();
        // Also check OneDrive Desktop if standard Desktop doesn't have the shortcut
        let desktop_exists = desktop_path.exists()
            || std::env::var_os("OneDrive")
                .map(|od| PathBuf::from(od).join("Desktop").join("OpenKKM.lnk").exists())
                .unwrap_or(false)
            || std::env::var_os("OneDrive")
                .map(|od| {
                    PathBuf::from(od)
                        .join("Рабочий стол")
                        .join("OpenKKM.lnk")
                        .exists()
                })
                .unwrap_or(false);
        ShortcutStatus {
            exe_path: exe.display().to_string(),
            install_dir: install_dir.display().to_string(),
            desktop_shortcut: desktop_path.display().to_string(),
            start_menu_shortcut: start_menu_path.display().to_string(),
            desktop_exists,
        }
    }

    #[cfg(not(windows))]
    {
        let home = std::env::var("HOME").unwrap_or_default();
        let desktop_path = PathBuf::from(&home).join("Desktop").join("OpenKKM.desktop");
        let app_path = PathBuf::from(&home)
            .join(".local")
            .join("share")
            .join("applications")
            .join("openkkm.desktop");
        ShortcutStatus {
            exe_path: exe.display().to_string(),
            install_dir: install_dir.display().to_string(),
            desktop_shortcut: desktop_path.display().to_string(),
            start_menu_shortcut: app_path.display().to_string(),
            desktop_exists: desktop_path.exists() || app_path.exists(),
        }
    }
}

/// Create or update the Desktop and Start Menu shortcuts for the active OpenKKM binary.
pub fn ensure_desktop_shortcuts() -> Result<ShortcutStatus> {
    let exe = preferred_shortcut_exe()?;
    ensure_desktop_shortcuts_for(&exe)
}

/// Create or update Desktop & Start Menu shortcuts pointing explicitly to `exe_path`.
pub fn ensure_desktop_shortcuts_for(exe_path: &Path) -> Result<ShortcutStatus> {
    let exe_dir = exe_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let icon_path = exe_dir.join("openkkm.ico");
        let ico_bytes = crate::tray::build_windows_ico_bytes();
        let _ = std::fs::write(&icon_path, ico_bytes);

        let vbs_path = exe_dir.join(format!("openkkm-shortcuts-{}.vbs", std::process::id()));
        let vbs = build_windows_shortcuts_vbs(&exe_dir, exe_path, &icon_path);
        write_utf16le_with_bom(&vbs_path, &vbs).map_err(|e| {
            OpenKkmError::Storage(format!(
                "Не удалось создать временный скрипт ярлыков {}: {e}",
                vbs_path.display()
            ))
        })?;

        let output = Command::new("wscript.exe")
            .args(["//B", "//Nologo"])
            .arg(&vbs_path)
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let _ = std::fs::remove_file(&vbs_path);

        let out = output.map_err(|e| {
            OpenKkmError::Storage(format!("Не удалось запустить wscript.exe для ярлыков: {e}"))
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(OpenKkmError::Storage(format!(
                "Ошибка создания ярлыка: {}",
                stderr.trim()
            )));
        }

        let mut st = check_shortcuts();
        st.exe_path = exe_path.display().to_string();
        st.install_dir = exe_dir.display().to_string();
        st.desktop_exists = true;
        tracing::info!(
            exe = %exe_path.display(),
            "Desktop and Start Menu shortcuts ensured for OpenKKM"
        );
        Ok(st)
    }

    #[cfg(not(windows))]
    {
        let home = std::env::var("HOME")
            .map_err(|_| OpenKkmError::Storage("Переменная HOME не задана".to_string()))?;
        let app_path = PathBuf::from(&home)
            .join(".local")
            .join("share")
            .join("applications")
            .join("openkkm.desktop");
        if let Some(parent) = app_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let content = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=OpenKKM\n\
             Comment=OpenKKM — Настройки кассы и эквайринга\n\
             Exec=\"{}\" run\n\
             Terminal=false\n\
             Categories=Office;Utility;\n",
            exe_path.display()
        );
        std::fs::write(&app_path, &content)
            .map_err(|e| OpenKkmError::Storage(format!("Не удалось создать ярлык: {e}")))?;

        let desktop_dir = PathBuf::from(&home).join("Desktop");
        let desktop_path = desktop_dir.join("OpenKKM.desktop");
        if desktop_dir.is_dir() {
            let _ = std::fs::write(&desktop_path, &content);
        }

        Ok(ShortcutStatus {
            exe_path: exe_path.display().to_string(),
            install_dir: exe_dir.display().to_string(),
            desktop_shortcut: desktop_path.display().to_string(),
            start_menu_shortcut: app_path.display().to_string(),
            desktop_exists: desktop_path.exists() || app_path.exists(),
        })
    }
}

#[cfg(windows)]
pub fn enable_autostart(config_path: Option<&Path>) -> Result<AutostartStatus> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let (exe_dir, exe, cfg) = resolve_paths(config_path)?;
    let vbs_path = exe_dir.join("openkkm-autostart.vbs");
    let vbs_content = build_windows_vbs(&exe_dir, &exe, &cfg);
    write_utf16le_with_bom(&vbs_path, &vbs_content).map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось создать скрипт автозапуска {}: {e}",
            vbs_path.display()
        ))
    })?;

    let cmd_value = format!("wscript.exe \"{}\"", vbs_path.display());
    let output = Command::new("reg")
        .args([
            "add",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "OpenKKM",
            "/t",
            "REG_SZ",
            "/d",
            &cmd_value,
            "/f",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| OpenKkmError::Storage(format!("Не удалось вызвать reg.exe: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(OpenKkmError::Storage(format!(
            "Ошибка записи HKCU Run: {}",
            stderr.trim()
        )));
    }

    tracing::info!(
        target = %vbs_path.display(),
        "OpenKKM registered in Windows HKCU autostart (no admin required)"
    );
    Ok(AutostartStatus {
        enabled: true,
        method: "Windows HKCU Run (без прав администратора)".to_string(),
        target: cmd_value,
    })
}

#[cfg(windows)]
pub fn disable_autostart() -> Result<AutostartStatus> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let _ = Command::new("reg")
        .args([
            "delete",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "OpenKKM",
            "/f",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    if let Ok((exe_dir, _, _)) = resolve_paths(None) {
        let _ = std::fs::remove_file(exe_dir.join("openkkm-autostart.vbs"));
    }

    tracing::info!("OpenKKM removed from Windows HKCU autostart");
    Ok(AutostartStatus {
        enabled: false,
        method: "Windows HKCU Run (без прав администратора)".to_string(),
        target: String::new(),
    })
}

#[cfg(windows)]
pub fn check_autostart() -> AutostartStatus {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let output = Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "OpenKKM",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let target = stdout
                .lines()
                .find(|l| l.contains("OpenKKM") && l.contains("REG_SZ"))
                .and_then(|l| l.split("REG_SZ").nth(1))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            AutostartStatus {
                enabled: true,
                method: "Windows HKCU Run (без прав администратора)".to_string(),
                target,
            }
        }
        _ => AutostartStatus {
            enabled: false,
            method: "Windows HKCU Run (без прав администратора)".to_string(),
            target: String::new(),
        },
    }
}

#[cfg(not(windows))]
fn linux_desktop_path() -> Result<PathBuf> {
    let home = std::env::var("HOME")
        .map_err(|_| OpenKkmError::Storage("Переменная HOME не задана".to_string()))?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("autostart")
        .join("openkkm.desktop"))
}

#[cfg(not(windows))]
pub fn enable_autostart(config_path: Option<&Path>) -> Result<AutostartStatus> {
    let (_, exe, cfg) = resolve_paths(config_path)?;
    let desktop_path = linux_desktop_path()?;
    if let Some(parent) = desktop_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            OpenKkmError::Storage(format!("Не удалось создать каталог autostart: {e}"))
        })?;
    }
    let content = build_linux_desktop(&exe, &cfg);
    std::fs::write(&desktop_path, content)
        .map_err(|e| OpenKkmError::Storage(format!("Не удалось записать openkkm.desktop: {e}")))?;

    Ok(AutostartStatus {
        enabled: true,
        method: "Linux XDG Autostart (~/.config/autostart)".to_string(),
        target: desktop_path.display().to_string(),
    })
}

#[cfg(not(windows))]
pub fn disable_autostart() -> Result<AutostartStatus> {
    if let Ok(path) = linux_desktop_path() {
        let _ = std::fs::remove_file(path);
    }
    Ok(AutostartStatus {
        enabled: false,
        method: "Linux XDG Autostart (~/.config/autostart)".to_string(),
        target: String::new(),
    })
}

#[cfg(not(windows))]
pub fn check_autostart() -> AutostartStatus {
    match linux_desktop_path() {
        Ok(p) if p.exists() => AutostartStatus {
            enabled: true,
            method: "Linux XDG Autostart (~/.config/autostart)".to_string(),
            target: p.display().to_string(),
        },
        _ => AutostartStatus {
            enabled: false,
            method: "Linux XDG Autostart (~/.config/autostart)".to_string(),
            target: String::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_windows_hidden_vbs() {
        let vbs = build_windows_vbs(
            Path::new(r"C:\Users\cashier\AppData\Local\OpenKKM"),
            Path::new(r"C:\Users\cashier\AppData\Local\OpenKKM\openkkm-server.exe"),
            Path::new(r"C:\Users\cashier\AppData\Local\OpenKKM\openkkm.toml"),
        );
        assert!(vbs.contains("WScript.Shell"));
        assert!(vbs.contains("openkkm-server.exe"));
        assert!(vbs.contains("--config"));
        assert!(vbs.contains("run --silent\", 0, False"));
    }

    #[test]
    fn generates_valid_windows_shortcuts_vbs() {
        let vbs = build_windows_shortcuts_vbs(
            Path::new(r"C:\Users\cashier\AppData\Local\OpenKKM"),
            Path::new(r"C:\Users\cashier\AppData\Local\OpenKKM\openkkm-server.exe"),
            Path::new(r"C:\Users\cashier\AppData\Local\OpenKKM\openkkm.ico"),
        );
        assert!(vbs.contains("SpecialFolders(\"Desktop\")"));
        assert!(vbs.contains("SpecialFolders(\"Programs\")"));
        assert!(vbs.contains("OpenKKM.lnk"));
        assert!(vbs.contains("openkkm.ico,0"));
    }

    #[test]
    fn encodes_utf16le_with_bom_for_cyrillic_paths() {
        let bytes = encode_utf16le_with_bom("Касса");
        assert_eq!(&bytes[0..2], &[0xFF, 0xFE]);
        assert_eq!(bytes.len(), 2 + 5 * 2);
    }

    #[test]
    fn relocation_decision_handles_downloads_installed_and_dev_builds() {
        let install_dir = Path::new(r"C:\Users\cashier\AppData\Local\OpenKKM");

        // Freshly downloaded binaries in Downloads / Desktop / numbered copy -> relocate
        assert!(should_relocate_exe(
            Path::new(r"C:\Users\cashier\Downloads\openkkm-server-windows-x86_64 (3).exe"),
            install_dir
        ));
        assert!(should_relocate_exe(
            Path::new(r"C:\Users\Кассир\Загрузки\openkkm-server.exe"),
            install_dir
        ));
        assert!(should_relocate_exe(
            Path::new(r"C:\Users\cashier\Desktop\openkkm-server.exe"),
            install_dir
        ));
        assert!(should_relocate_exe(
            Path::new(r"D:\Temp\openkkm-server-windows-x86_64.exe"),
            install_dir
        ));

        // Already installed in LocalAppData -> do NOT relocate
        assert!(!should_relocate_exe(
            Path::new(r"C:\Users\cashier\AppData\Local\OpenKKM\openkkm-server.exe"),
            install_dir
        ));

        // Developer Cargo build -> do NOT relocate
        assert!(!should_relocate_exe(
            Path::new(r"C:\Users\dmata\dev\openkkm\target\release\openkkm-server.exe"),
            install_dir
        ));
        assert!(!should_relocate_exe(
            Path::new(r"C:\Users\dmata\dev\openkkm\target\debug\openkkm-server.exe"),
            install_dir
        ));

        // Custom portable admin folder -> do NOT relocate
        assert!(!should_relocate_exe(
            Path::new(r"C:\POS\OpenKKM\openkkm-server.exe"),
            install_dir
        ));
    }

    #[test]
    fn generates_valid_linux_desktop_entry() {
        let d = build_linux_desktop(
            Path::new("/home/pos/openkkm/openkkm-server"),
            Path::new("/home/pos/openkkm/openkkm.toml"),
        );
        assert!(d.contains("[Desktop Entry]"));
        assert!(d.contains("X-GNOME-Autostart-enabled=true"));
    }
}
