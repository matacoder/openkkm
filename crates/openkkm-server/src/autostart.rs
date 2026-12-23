//! Cross-platform user-level autostart manager (works WITHOUT administrator rights).
//!
//! - **Windows**: writes a hidden VBS launcher (`openkkm-autostart.vbs`) next to the executable
//!   and registers it in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\OpenKKM` via `reg.exe`.
//! - **Linux**: creates `~/.config/autostart/openkkm.desktop`.

use openkkm_core::{OpenKkmError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub method: String,
    pub target: String,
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

#[cfg(windows)]
pub fn enable_autostart(config_path: Option<&Path>) -> Result<AutostartStatus> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let (exe_dir, exe, cfg) = resolve_paths(config_path)?;
    let vbs_path = exe_dir.join("openkkm-autostart.vbs");
    let vbs_content = build_windows_vbs(&exe_dir, &exe, &cfg);
    std::fs::write(&vbs_path, vbs_content).map_err(|e| {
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
    fn generates_valid_linux_desktop_entry() {
        let d = build_linux_desktop(
            Path::new("/home/pos/openkkm/openkkm-server"),
            Path::new("/home/pos/openkkm/openkkm.toml"),
        );
        assert!(d.contains("[Desktop Entry]"));
        assert!(d.contains("X-GNOME-Autostart-enabled=true"));
    }
}
