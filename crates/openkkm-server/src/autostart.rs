//! Cross-platform user-level autostart, self-installation into `%LOCALAPPDATA%\OpenKKM`,
//! and Desktop / Start Menu shortcut manager (works WITHOUT administrator rights).
//!
//! - **Windows**:
//!   - Relocates freshly downloaded `.exe` binaries from Downloads/Desktop/Temp into a permanent
//!     `%LOCALAPPDATA%\OpenKKM\openkkm-server.exe` folder on first install only. If OpenKKM
//!     is already installed, the downloaded copy never stops it and never serves commands
//!     itself: it opens the running instance's web panel or launches the installed binary.
//!   - Creates `OpenKKM.lnk` on the Desktop and in the Start Menu with our custom `.ico` icon.
//!   - Registers the executable itself (`"<exe>" --config "<config>" run --silent`) in
//!     `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\OpenKKM`. Earlier versions went
//!     through a hidden `openkkm-autostart.vbs`; when that file disappeared, Windows showed a
//!     "script file not found" window at every logon. Such entries are replaced on a normal start.
//! - **Linux**: creates `~/.config/autostart/openkkm.desktop` and `~/.local/share/applications/openkkm.desktop`.

#[cfg(any(windows, test))]
use openkkm_core::AppConfig;
use openkkm_core::{OpenKkmError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Почему запись автозапуска есть, но OpenKKM при входе в систему не запустится.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutostartProblem {
    /// Файл, на который указывает запись, не найден (путь — в [`AutostartStatus::target`]).
    Broken,
    /// Запись исправна, но автозапуск отключён средствами Windows (Диспетчер задач).
    DisabledByWindows,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub method: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<AutostartProblem>,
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

#[cfg_attr(not(windows), allow(dead_code))]
fn write_utf16le_with_bom(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, encode_utf16le_with_bom(text))
}

/// Предел длины команды в разделе реестра `Run` (символы UTF-16): более длинную Windows
/// при входе в систему не запускает.
#[cfg_attr(not(windows), allow(dead_code))]
const RUN_COMMAND_LIMIT: usize = 260;

/// Команда автозапуска для `HKCU\…\Run`: сама программа, без промежуточного сценария.
/// Окна консоли нет — выпускаемая сборка не консольная.
#[cfg_attr(not(windows), allow(dead_code))]
fn build_run_command(exe_path: &Path, config_path: &Path) -> Result<String> {
    let command = format!(
        "\"{}\" --config \"{}\" run --silent",
        exe_path.display(),
        config_path.display()
    );
    let len = command.encode_utf16().count();
    if len > RUN_COMMAND_LIMIT {
        return Err(OpenKkmError::Storage(format!(
            "Команда автозапуска слишком длинная: {len} символов, Windows допускает не больше \
             {RUN_COMMAND_LIMIT}. Перенесите OpenKKM и файл настроек в папку с более коротким путём"
        )));
    }
    Ok(command)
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

/// Путь в нижнем регистре и с обратной косой чертой — для сравнения путей Windows.
fn normalized_windows_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// Стандартная папка сборки Cargo (`target\debug`, `target\release`, `target\x86_64-…`).
fn in_cargo_target_dir(normalized: &str) -> bool {
    normalized.contains("\\target\\debug\\")
        || normalized.contains("\\target\\release\\")
        || normalized.contains("\\target\\x86_64")
}

/// Пробная сборка: отладочная, из папки `target` или лежащая рядом со служебными файлами
/// Cargo — так узнаётся и сборка в нестандартной папке вроде `E:\openkkm-build\integ\debug`.
fn is_trial_build(exe_path: &Path, debug_build: bool) -> bool {
    debug_build
        || in_cargo_target_dir(&normalized_windows_path(exe_path))
        || exe_path.parent().is_some_and(|dir| {
            dir.join(".cargo-lock").exists() || dir.join(".fingerprint").exists()
        })
}

/// Работающая копия — пробная сборка. При запуске она не забирает автозапуск и ярлыки у
/// установленной программы: папку сборки очистят, и запись укажет на пустое место. На Linux
/// собранная из исходников выпускаемая сборка — обычный способ установки, поэтому там
/// пробной считается только отладочная.
pub fn current_exe_is_trial_build() -> bool {
    let debug_build = cfg!(debug_assertions);
    if cfg!(windows) {
        std::env::current_exe().map_or(debug_build, |exe| is_trial_build(&exe, debug_build))
    } else {
        debug_build
    }
}

/// Decide whether `exe_path` looks like a freshly downloaded release executable
/// (e.g. `Downloads\openkkm-server-windows-x86_64 (3).exe`) that should be automatically
/// installed into `install_dir\openkkm-server.exe`.
pub fn should_relocate_exe(exe_path: &Path, install_dir: &Path) -> bool {
    let exe_norm = normalized_windows_path(exe_path);
    let target_norm = normalized_windows_path(&install_dir.join("openkkm-server.exe"));

    if exe_norm == target_norm {
        return false;
    }

    // Never relocate developer Cargo builds
    if in_cargo_target_dir(&exe_norm) {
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
    if probe_running_version(port).await.as_deref() == Some(env!("CARGO_PKG_VERSION")) {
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

#[cfg(any(windows, test))]
fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if entry.metadata()?.file_attributes() & 0x400 != 0 {
                return Err(std::io::Error::other(
                    "Точка повторной обработки в каталоге данных",
                ));
            }
        }
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else if ty.is_file() {
            let len = entry.metadata()?.len();
            if std::fs::copy(entry.path(), &dst_path)? != len {
                return Err(std::io::Error::other("Неполная копия файла данных"));
            }
        } else {
            return Err(std::io::Error::other("Неподдерживаемый тип файла данных"));
        }
    }
    Ok(())
}

/// Время изменения журнала команд в каталоге данных (`None` — журнала нет).
#[cfg(any(windows, test))]
fn wal_modified(dir: &Path) -> std::io::Result<Option<std::time::SystemTime>> {
    let wal = dir.join(openkkm_core::idempotency::WAL_FILE_NAME);
    match std::fs::metadata(&wal) {
        Ok(meta) if meta.is_file() => Ok(Some(meta.modified()?)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Каталог данных конфигурации `config` (`None` — данные не хранятся).
#[cfg(any(windows, test))]
fn configured_data_dir(config: &Path) -> std::io::Result<Option<PathBuf>> {
    let cfg = AppConfig::load_or_default(config).map_err(std::io::Error::other)?;
    if cfg.server.data_dir.is_empty() {
        return Ok(None);
    }
    let base = config.parent().unwrap_or_else(|| Path::new("."));
    Ok(Some(base.join(&cfg.server.data_dir)))
}

/// В каталоге установки уже есть конфигурация. Если журнал команд в исходном каталоге
/// новее журнала установленной копии (прежние версии работали из исходного каталога
/// после установки), запуск установленной копии отменяется: молча переключиться на
/// установленную копию — значит потерять более новые записи журнала (повтор оплаты или
/// чека с тем же IdCommand не был бы распознан).
#[cfg(any(windows, test))]
fn check_reinstall_wal(config: &Path, installed_config: &Path) -> std::io::Result<()> {
    let (Some(source), Some(installed)) = (
        configured_data_dir(config)?,
        configured_data_dir(installed_config)?,
    ) else {
        return Ok(());
    };
    let same = match (source.canonicalize(), installed.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => source == installed,
    };
    if same {
        return Ok(());
    }
    let Some(source_time) = wal_modified(&source)? else {
        return Ok(());
    };
    if wal_modified(&installed)?.is_some_and(|t| t >= source_time) {
        return Ok(());
    }
    let exe = installed_config
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("openkkm-server.exe");
    Err(std::io::Error::other(format!(
        "журнал команд в исходном каталоге {src} новее, чем в каталоге установки {dst}. \
         Установка отменена, OpenKKM не запущен (ни скачанная, ни установленная копия). Чтобы \
         перейти на установленную копию: сохраните копию каталога {dst}, замените \
         его содержимое содержимым {src} и запустите {exe}",
        src = source.display(),
        dst = installed.display(),
        exe = exe.display(),
    )))
}

/// Копирует (не переносит) конфигурацию и данные в каталог установки `dst`, если там ещё
/// нет конфигурации. Возвращает созданные пути — для отката, если установленная копия не
/// запустится; исходный каталог не меняется.
#[cfg(any(windows, test))]
fn migrate_config_and_data_if_needed(config: &Path, dst: &Path) -> std::io::Result<Vec<PathBuf>> {
    use std::{fs, io};
    let final_config = dst.join("openkkm.toml");
    if final_config.try_exists()? {
        check_reinstall_wal(config, &final_config)?;
        return Ok(Vec::new());
    }
    let base = config
        .parent()
        .ok_or_else(|| io::Error::other("Нет каталога конфигурации"))?;
    let has_config = config.try_exists()?;
    let mut cfg = AppConfig::load_or_default(config).map_err(io::Error::other)?;
    let source = base.join(&cfg.server.data_dir);
    let data = dst.join("data");
    let copy_data = !cfg.server.data_dir.is_empty() && source.try_exists()?;
    if copy_data {
        let src = source.canonicalize()?;
        if dst.canonicalize()?.starts_with(&src) || data.try_exists()? {
            return Err(io::Error::other(
                "Каталоги данных пересекаются или назначение уже существует",
            ));
        }
    }
    if !has_config && !copy_data {
        return Ok(Vec::new());
    }
    for path in [&mut cfg.server.tls_cert_path, &mut cfg.server.tls_key_path]
        .into_iter()
        .flatten()
    {
        let absolute = base.join(&*path);
        let rewritten = if copy_data {
            let normalized = if absolute.try_exists()? {
                absolute.canonicalize()?
            } else {
                absolute.clone()
            };
            normalized
                .strip_prefix(source.canonicalize()?)
                .or_else(|_| absolute.strip_prefix(&source))
                .map(|tail| data.join(tail))
                .unwrap_or(absolute)
        } else {
            absolute
        };
        *path = rewritten.display().to_string();
    }
    if !cfg.server.data_dir.is_empty() {
        cfg.server.data_dir = data.display().to_string();
    }
    let stage = dst.join("data.migrating");
    fs::create_dir(&stage)?;
    let pending = stage.join("data");
    let staged_config = stage.join("openkkm.toml");
    let result = (|| {
        if copy_data {
            copy_dir_recursive(&source, &pending)?;
        }
        cfg.save(&staged_config).map_err(io::Error::other)?;
        if copy_data {
            fs::rename(&pending, &data)?;
        }
        if let Err(e) = fs::rename(&staged_config, &final_config) {
            if copy_data {
                fs::rename(&data, &pending)?;
            }
            return Err(e);
        }
        let mut created = vec![final_config.clone()];
        if copy_data {
            created.push(data.clone());
        }
        Ok(created)
    })();
    if let Err(e) = fs::remove_dir_all(&stage) {
        tracing::warn!(error=%e,"Не удалось удалить временный каталог миграции");
    }
    result
}

/// Установка копии в каталог `%LOCALAPPDATA%\OpenKKM` как транзакция: сначала копируется
/// и сверяется исполняемый файл, затем копируются (не переносятся) конфигурация и данные,
/// затем подменяется установленный исполняемый файл. Переключение на установленную копию
/// фиксируется ([`InstallTxn::commit`]) только после её успешного запуска; при любой
/// ошибке [`InstallTxn::rollback`] удаляет всё скопированное и возвращает прежний
/// исполняемый файл — единственным рабочим остаётся исходный каталог.
#[cfg(any(windows, test))]
struct InstallTxn {
    target_exe: PathBuf,
    staging: PathBuf,
    backup: PathBuf,
    had_old: bool,
    swapped: bool,
    /// Созданные миграцией пути (конфигурация, каталог данных).
    migrated: Vec<PathBuf>,
    /// Время изменения скопированного журнала команд сразу после копирования.
    copied_wal_time: Option<std::time::SystemTime>,
}

#[cfg(any(windows, test))]
impl InstallTxn {
    fn prepare(
        current_exe: &Path,
        config_path: &Path,
        install_dir: &Path,
        tag: &str,
    ) -> std::io::Result<Self> {
        let target_exe = install_dir.join("openkkm-server.exe");
        let staging = install_dir.join(format!("openkkm-server.{tag}.exe.new"));
        let backup = install_dir.join(format!("openkkm-server.{tag}.old"));
        let mut txn = Self {
            had_old: false,
            swapped: false,
            migrated: Vec::new(),
            copied_wal_time: None,
            target_exe,
            staging,
            backup,
        };
        let staged = (|| {
            std::fs::copy(current_exe, &txn.staging)?;
            if std::fs::read(current_exe)? != std::fs::read(&txn.staging)? {
                return Err(std::io::Error::other(
                    "копия openkkm-server.exe не совпадает с исходным файлом",
                ));
            }
            Ok(())
        })();
        if let Err(e) = staged {
            txn.rollback();
            return Err(e);
        }
        match migrate_config_and_data_if_needed(config_path, install_dir) {
            Ok(created) => {
                txn.copied_wal_time = created
                    .iter()
                    .filter(|p| p.is_dir())
                    .find_map(|p| wal_modified(p).ok().flatten());
                txn.migrated = created;
            }
            Err(e) => {
                txn.rollback();
                return Err(e);
            }
        }
        Ok(txn)
    }

    /// Подмена установленного исполняемого файла подготовленной копией.
    fn swap(&mut self) -> std::io::Result<()> {
        self.had_old = self.target_exe.try_exists()?;
        if self.had_old {
            std::fs::rename(&self.target_exe, &self.backup)?;
        }
        if let Err(e) = std::fs::rename(&self.staging, &self.target_exe) {
            if self.had_old {
                std::fs::rename(&self.backup, &self.target_exe)?;
                self.had_old = false;
            }
            return Err(e);
        }
        self.swapped = true;
        Ok(())
    }

    fn commit(self) {
        if self.had_old {
            let _ = std::fs::remove_file(&self.backup);
        }
    }

    fn rollback(&mut self) {
        if self.swapped {
            let restored = if self.had_old {
                std::fs::rename(&self.backup, &self.target_exe)
            } else {
                std::fs::remove_file(&self.target_exe)
            };
            if let Err(e) = restored {
                tracing::error!(error=%e,backup=%self.backup.display(),"Не удалось восстановить прежний openkkm-server.exe");
            }
            self.swapped = false;
        }
        let _ = std::fs::remove_file(&self.staging);
        for path in self.migrated.drain(..).rev() {
            let removed = if path.is_dir() {
                // Журнал скопированных данных изменился (установленная копия успела
                // принять команду) — каталог не удаляется, а откладывается для сверки.
                let changed = wal_modified(&path).ok().flatten() != self.copied_wal_time;
                if changed {
                    let aside = path.with_file_name(format!(
                        "data.failed-{}",
                        chrono::Utc::now().format("%Y%m%d%H%M%S")
                    ));
                    tracing::error!(dir=%aside.display(),"Журнал команд установленной копии изменился; каталог сохранён для сверки");
                    std::fs::rename(&path, &aside)
                } else {
                    std::fs::remove_dir_all(&path)
                }
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(e) = removed {
                tracing::error!(error=%e,path=%path.display(),"Не удалось откатить скопированные данные установки");
            }
        }
    }
}

/// Переменная окружения с путём к файлу подтверждения установки. Установленная копия,
/// запущенная с ней, ждёт появления файла до открытия журнала команд и приёма команд:
/// пока установка не зафиксирована, установленная копия ничего не обслуживает, поэтому
/// откат после её запуска безопасен.
pub const INSTALL_COMMIT_ENV: &str = "OPENKKM_INSTALL_COMMIT";

/// Сколько установленная копия ждёт подтверждения установки.
const INSTALL_COMMIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Ожидает появления файла подтверждения `marker` не дольше `timeout`. `true` — файл
/// появился (он удаляется), `false` — подтверждения нет.
async fn wait_for_install_commit(marker: &Path, timeout: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if marker.is_file() {
            let _ = std::fs::remove_file(marker);
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Вызывается установленной копией до открытия журнала команд и приёма команд. Если копия
/// запущена установщиком ([`INSTALL_COMMIT_ENV`]), ждёт подтверждения установки; без
/// подтверждения возвращает ошибку — копия должна завершиться, ничего не обслужив.
pub async fn await_install_commit() -> std::result::Result<(), String> {
    let Some(marker) = std::env::var_os(INSTALL_COMMIT_ENV) else {
        return Ok(());
    };
    // Дочерние процессы (перезапуск после обновления) подтверждения не ждут.
    std::env::remove_var(INSTALL_COMMIT_ENV);
    let marker = PathBuf::from(marker);
    if wait_for_install_commit(&marker, INSTALL_COMMIT_TIMEOUT).await {
        Ok(())
    } else {
        Err(format!(
            "установка OpenKKM не подтверждена за {} с (файл {}); установленная копия \
             завершается, не приняв ни одной команды",
            INSTALL_COMMIT_TIMEOUT.as_secs(),
            marker.display()
        ))
    }
}

/// Запущенная установленная копия (в тестах — заглушка).
#[cfg(any(windows, test))]
trait InstalledChild {
    /// `Ok(None)` — процесс работает, `Ok(Some(код))` — завершился.
    fn try_wait(&mut self) -> std::io::Result<Option<String>>;
    /// Остановить процесс и дождаться завершения.
    fn kill_and_wait(&mut self);
}

#[cfg(windows)]
impl InstalledChild for std::process::Child {
    fn try_wait(&mut self) -> std::io::Result<Option<String>> {
        std::process::Child::try_wait(self).map(|s| s.map(|s| s.to_string()))
    }
    fn kill_and_wait(&mut self) {
        let _ = self.kill();
        let _ = self.wait();
    }
}

/// Установленная копия, запущенная после фиксации установки (для проверки её готовности).
#[cfg(any(windows, test))]
struct CommittedChild(Box<dyn InstalledChild>);

#[cfg(any(windows, test))]
impl std::fmt::Debug for CommittedChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommittedChild")
    }
}

/// Сколько ждать готовности (`/health`) установленной копии после фиксации первой установки.
#[cfg(windows)]
const INSTALLED_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// После фиксации первой установки исходная копия уже не может продолжать работу (данные
/// перенесены), поэтому установленная копия обязана заработать. Ждёт её готовности
/// (`ready` — ответ на `/health`) до `wait`. Копия завершилась, не став готовой (например,
/// журнал команд или порт недоступны), — установленный файл запускается ещё раз
/// (`relaunch`). Не заработала и после этого или работает, но не отвечает — `Err` с
/// понятным текстом и путём установки: сервер не остаётся неработающим молча.
#[cfg(any(windows, test))]
async fn ensure_installed_ready<F, Fut>(
    first: CommittedChild,
    mut ready: F,
    relaunch: impl FnOnce() -> std::io::Result<Box<dyn InstalledChild>>,
    target_exe: &Path,
    wait: std::time::Duration,
    poll: std::time::Duration,
) -> std::result::Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let manual = format!(
        "Сервер OpenKKM сейчас не работает. Запустите {} вручную (ярлык «OpenKKM» на \
         рабочем столе); если он снова не запустится, проверьте, не занят ли порт другой \
         программой и доступен ли каталог данных рядом с ним",
        target_exe.display()
    );
    let mut child = first.0;
    let mut relaunch = Some(relaunch);
    loop {
        let deadline = tokio::time::Instant::now() + wait;
        let exited = loop {
            if ready().await {
                return Ok(());
            }
            if let Ok(Some(code)) = child.try_wait() {
                break code;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "Установленный OpenKKM запущен, но не ответил за {} с. {manual}",
                    wait.as_secs()
                ));
            }
            tokio::time::sleep(poll).await;
        };
        let Some(again) = relaunch.take() else {
            return Err(format!(
                "Установленный OpenKKM завершился при запуске (код {exited}), повторный \
                 запуск тоже не удался. {manual}"
            ));
        };
        tracing::warn!(
            code = %exited,
            "Установленный OpenKKM завершился, не начав работу; запускаю его ещё раз"
        );
        child = again().map_err(|e| {
            format!(
                "Установленный OpenKKM завершился при запуске (код {exited}), повторно \
                 запустить его не удалось: {e}. {manual}"
            )
        })?;
    }
}

/// Окно с ошибкой для пользователя (Windows); текст также пишется в журнал вызывающим.
#[cfg(windows)]
#[allow(unsafe_code)]
fn show_error_window(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let wide = |s: &str| {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let body = wide(text);
    let title = wide("OpenKKM");
    // SAFETY: обе строки — корректные UTF-16 с завершающим нулём, живут до конца вызова.
    unsafe {
        MessageBoxW(0, body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

/// Итог запуска установленной копии.
#[cfg(any(windows, test))]
#[derive(Debug)]
// Вне Windows перечисление собирается только для тестов, и текст причины там не читается.
#[cfg_attr(not(windows), allow(dead_code))]
enum InstallLaunch {
    /// Установка зафиксирована, работает установленная копия.
    Committed(CommittedChild),
    /// Установленная копия не запустилась до фиксации и ничего не обслужила; установка
    /// откачена, можно продолжать работу из исходного каталога.
    RolledBack(String),
    /// Нельзя ни продолжать исходную копию, ни считать установку успешной.
    Fatal(String),
}

/// Запускает установленную копию (`spawn` получает путь к файлу подтверждения для
/// [`INSTALL_COMMIT_ENV`]), ждёт `probe`, и если копия жива — фиксирует установку и только
/// затем разрешает ей работать. Откат выполняется лишь пока копия гарантированно не
/// обслужила ни одной команды (ждёт подтверждения); после подтверждения отката нет.
#[cfg(any(windows, test))]
async fn launch_installed_copy(
    mut txn: InstallTxn,
    marker: &Path,
    probe: std::time::Duration,
    spawn: impl FnOnce(&Path) -> std::io::Result<Box<dyn InstalledChild>>,
) -> InstallLaunch {
    if let Err(e) = std::fs::remove_file(marker) {
        if e.kind() != std::io::ErrorKind::NotFound {
            txn.rollback();
            return InstallLaunch::RolledBack(format!(
                "не удалось удалить старый файл подтверждения {}: {e}",
                marker.display()
            ));
        }
    }
    let mut child = match txn.swap().and_then(|_| spawn(marker)) {
        Ok(child) => child,
        Err(e) => {
            txn.rollback();
            return InstallLaunch::RolledBack(e.to_string());
        }
    };
    tokio::time::sleep(probe).await;
    match child.try_wait() {
        Ok(None) => {}
        Ok(Some(status)) => {
            txn.rollback();
            return InstallLaunch::RolledBack(format!("процесс завершился с кодом {status}"));
        }
        Err(e) => {
            // Состояние не читается — копия не подтверждена и не обслуживает команды:
            // останавливаем её и откатываем установку.
            child.kill_and_wait();
            txn.rollback();
            return InstallLaunch::RolledBack(format!(
                "не удалось проверить запущенный процесс: {e}"
            ));
        }
    }
    let tmp = marker.with_extension("tmp");
    let written = std::fs::write(&tmp, b"commit").and_then(|_| std::fs::rename(&tmp, marker));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        child.kill_and_wait();
        if marker.exists() {
            // Подтверждение могло дойти до копии — она могла принять команды.
            return InstallLaunch::Fatal(format!(
                "не удалось подтвердить установку ({e}); установленная копия могла начать \
                 работу. Запустите OpenKKM из каталога установки {}",
                txn.target_exe.display()
            ));
        }
        txn.rollback();
        return InstallLaunch::RolledBack(format!("не удалось подтвердить установку: {e}"));
    }
    txn.commit();
    InstallLaunch::Committed(CommittedChild(child))
}

/// Исходная запись автозапуска целиком — для точного отката: не только «включён ли»,
/// но и куда указывает (значение HKCU Run и прежний VBS-скрипт на Windows, `.desktop` и
/// юнит systemd на Linux).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct AutostartSnapshot {
    /// Значение `HKCU\…\Run\OpenKKM` (`None` — значения нет). На Linux не используется.
    pub(crate) entry: Option<String>,
    /// Содержимое файла запуска (VBS прежних версий на Windows, `openkkm.desktop` на Linux);
    /// `None` — нет.
    pub(crate) file: Option<Vec<u8>>,
    /// Автозапуск юнита systemd, если юнит установлен (Linux).
    pub(crate) systemd_enabled: Option<bool>,
    /// Windows: файлы, на которые указывает запись `entry`, на месте
    /// ([`run_entry_launches`]). На Linux не используется.
    pub(crate) launches: bool,
    /// Windows: автозапуск OpenKKM отключён в Диспетчере задач. Это выбор человека:
    /// программа его только показывает. На Linux всегда `false`.
    pub(crate) disabled_by_windows: bool,
}

impl AutostartSnapshot {
    /// Запись есть, но файла, на который она указывает, нет.
    pub(crate) fn is_broken(&self) -> bool {
        self.entry.is_some() && !self.launches
    }
}

/// Автозапуск при старте рабочей копии. Включён в настройках — запись переписывается на эту
/// копию. Выключен — удаляется только неисправная запись, из-за которой Windows показывает
/// ошибку при входе; исправная остаётся, новая не создаётся.
pub(crate) fn refresh_autostart_on_start(
    ops: &dyn AutostartOps,
    auto_start: bool,
    config_path: Option<&Path>,
) -> Result<()> {
    if auto_start {
        ops.enable(config_path)?;
    } else if ops.snapshot()?.is_broken() {
        ops.disable()?;
        tracing::info!("Удалена неисправная запись автозапуска OpenKKM");
    }
    Ok(())
}

/// Операции с автозапуском текущего пользователя (в тестах подменяются, чтобы не менять
/// реестр и автозапуск системы).
pub(crate) trait AutostartOps: Send + Sync {
    fn enable(&self, config_path: Option<&Path>) -> Result<AutostartStatus>;
    fn disable(&self) -> Result<AutostartStatus>;
    /// Прочитать текущую запись автозапуска целиком.
    fn snapshot(&self) -> Result<AutostartSnapshot>;
    /// Вернуть запись автозапуска, прочитанную [`AutostartOps::snapshot`]; успех
    /// подтверждается повторным чтением.
    fn restore(&self, snapshot: &AutostartSnapshot) -> Result<()>;
}

/// Автозапуск операционной системы (HKCU Run, XDG Autostart, systemd).
pub(crate) struct SystemAutostart;

impl AutostartOps for SystemAutostart {
    fn enable(&self, config_path: Option<&Path>) -> Result<AutostartStatus> {
        enable_autostart(config_path)
    }
    fn disable(&self) -> Result<AutostartStatus> {
        disable_autostart()
    }
    fn snapshot(&self) -> Result<AutostartSnapshot> {
        snapshot_autostart()
    }
    fn restore(&self, snapshot: &AutostartSnapshot) -> Result<()> {
        restore_autostart(snapshot)?;
        if snapshot_autostart()? != *snapshot {
            return Err(OpenKkmError::Storage(
                "Не удалось вернуть исходную запись автозапуска: после восстановления она \
                 отличается от исходной"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Команда `autostart on|off`: тот же порядок, что у веб-интерфейса — прочитать
/// конфигурацию и исходную запись автозапуска (ошибка — ничего не меняется), изменить
/// автозапуск, сохранить `auto_start` в конфигурации; ошибка изменения или сохранения —
/// автозапуск возвращается к исходной записи, результат — ошибка.
pub fn set_autostart_and_save(config_path: &Path, enabled: bool) -> Result<AutostartStatus> {
    change_autostart_in_config(&SystemAutostart, config_path, enabled)
}

pub(crate) fn change_autostart_in_config(
    ops: &dyn AutostartOps,
    config_path: &Path,
    enabled: bool,
) -> Result<AutostartStatus> {
    // Межпроцессная блокировка конфигурации держится всю операцию — чтение, изменение
    // автозапуска в ОС, сохранение и откат: параллельные `autostart on` и `off` не
    // расходятся (иначе ОС менялась бы в одном порядке, а конфигурация — в обратном).
    openkkm_core::config::with_config_lock(config_path, |guard| {
        change_autostart_locked(ops, guard, enabled)
    })
    .map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось заблокировать конфигурацию, автозапуск не изменён: {e}"
        ))
    })?
}

fn change_autostart_locked(
    ops: &dyn AutostartOps,
    guard: &openkkm_core::config::ConfigGuard,
    enabled: bool,
) -> Result<AutostartStatus> {
    let config_path = guard.path();
    let cfg = guard.load().map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось прочитать конфигурацию, автозапуск не изменён: {e}"
        ))
    })?;
    let original = ops.snapshot().map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось прочитать текущую запись автозапуска, автозапуск не изменён: {e}"
        ))
    })?;
    let restore = |reason: String| -> OpenKkmError {
        match ops.restore(&original) {
            Ok(()) => OpenKkmError::Storage(format!(
                "{reason}. Автозапуск возвращён к прежнему состоянию"
            )),
            Err(e) => OpenKkmError::Storage(format!(
                "{reason}. Вернуть прежнее состояние автозапуска не удалось: {e}"
            )),
        }
    };
    let action = if enabled {
        "включить"
    } else {
        "отключить"
    };
    let changed = if enabled {
        ops.enable(Some(config_path))
    } else {
        ops.disable()
    };
    let status = changed.map_err(|e| restore(format!("Не удалось {action} автозапуск: {e}")))?;
    // Меняется только auto_start — в конфигурации, прочитанной с диска под блокировкой:
    // параллельные сохранения работающего сервера (устройства, пароль) не затираются.
    guard
        .save_with(&cfg, |c| c.server.auto_start = enabled)
        .map_err(|e| {
            restore(format!(
                "Не удалось сохранить настройку автозапуска в {}: {e}",
                config_path.display()
            ))
        })?;
    Ok(status)
}

/// Содержимое файла (`None` — файла нет; прочие ошибки чтения — ошибка).
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(OpenKkmError::Storage(format!(
            "Не удалось прочитать {}: {e}",
            path.display()
        ))),
    }
}

/// Записать (`Some`) или удалить (`None`) файл.
fn write_optional(path: &Path, content: Option<&[u8]>) -> Result<()> {
    let result = match content {
        Some(bytes) => std::fs::write(path, bytes),
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    };
    result.map_err(|e| {
        OpenKkmError::Storage(format!("Не удалось восстановить {}: {e}", path.display()))
    })
}

/// Признаки уже установленного экземпляра в каталоге установки: исполняемый файл,
/// конфигурация или каталог данных. Ошибка проверки — ошибка, а не «не установлен».
#[cfg(any(windows, test))]
fn installed_instance_exists(install_dir: &Path) -> std::io::Result<bool> {
    for name in ["openkkm-server.exe", "openkkm.toml", "data"] {
        if install_dir.join(name).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Что сделала скачанная копия, передав работу установленному экземпляру.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
enum HandOver {
    /// Установленный экземпляр работает — открыта его веб-панель. `update_hint` —
    /// скачанная версия новее работающей (обновление — через веб-панель или трей).
    Focused { url: String, update_hint: bool },
    /// Установленный экземпляр не работал — запущен установленный исполняемый файл.
    Launched(PathBuf),
}

/// Копирует исполняемый файл `current_exe` в отсутствующий `target`: через временный файл
/// со сверкой содержимого; существующий файл не перезаписывается.
#[cfg(any(windows, test))]
fn place_missing_exe(current_exe: &Path, target: &Path) -> std::io::Result<()> {
    let staging = target.with_file_name("openkkm-server.exe.new");
    let result = (|| {
        std::fs::copy(current_exe, &staging)?;
        if std::fs::read(current_exe)? != std::fs::read(&staging)? {
            return Err(std::io::Error::other(
                "копия openkkm-server.exe не совпадает с исходным файлом",
            ));
        }
        if target.try_exists()? {
            return Err(std::io::Error::other(format!(
                "{} уже существует",
                target.display()
            )));
        }
        std::fs::rename(&staging, target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

/// OpenKKM уже установлен в `install_dir`. Скачанная копия никогда не останавливает
/// установленный экземпляр и не работает сама (со своим журналом команд):
/// - установленный экземпляр отвечает на `probe` — открывается его веб-панель;
/// - не отвечает — запускается установленный исполняемый файл (не скачанный); если
///   его нет, а конфигурация и данные есть, скачанный файл сначала копируется на его
///   место (работающего экземпляра из этого пути нет);
/// - журнал команд рядом со скачанным файлом новее журнала установленного (прежние
///   версии работали из Загрузок) — ничего не запускается, ошибка с инструкцией.
///
/// `Err` — скачанная копия должна завершиться, не приняв ни одной команды.
#[cfg(any(windows, test))]
async fn hand_over_to_installed<Fut>(
    config_path: &Path,
    current_exe: &Path,
    install_dir: &Path,
    probe: impl FnOnce(u16) -> Fut,
    open: impl FnOnce(&str),
    spawn: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::result::Result<HandOver, String>
where
    Fut: std::future::Future<Output = Option<String>>,
{
    let installed_config = install_dir.join("openkkm.toml");
    let has_config = installed_config
        .try_exists()
        .map_err(|e| format!("не удалось проверить {}: {e}", installed_config.display()))?;
    let port = if has_config {
        AppConfig::load_or_default(&installed_config)
            .map_err(|e| {
                format!(
                    "не удалось прочитать конфигурацию установленного OpenKKM {}: {e}",
                    installed_config.display()
                )
            })?
            .server
            .port
    } else {
        AppConfig::default().server.port
    };
    if let Some(running) = probe(port).await {
        let url = format!("http://127.0.0.1:{port}/");
        let update_hint = crate::updater::is_newer_version(&running, env!("CARGO_PKG_VERSION"));
        if update_hint {
            tracing::info!(
                running = %running,
                downloaded = env!("CARGO_PKG_VERSION"),
                "OpenKKM уже установлен и работает; скачанная версия новее — обновите его через веб-панель или меню в трее"
            );
        }
        open(&url);
        return Ok(HandOver::Focused { url, update_hint });
    }
    if has_config {
        check_reinstall_wal(config_path, &installed_config).map_err(|e| e.to_string())?;
    }
    let target = install_dir.join("openkkm-server.exe");
    let has_exe = target
        .try_exists()
        .map_err(|e| format!("не удалось проверить {}: {e}", target.display()))?;
    if !has_exe {
        place_missing_exe(current_exe, &target).map_err(|e| {
            format!(
                "не удалось восстановить установленный {}: {e}",
                target.display()
            )
        })?;
    }
    spawn(&target, install_dir).map_err(|e| {
        format!(
            "не удалось запустить установленный OpenKKM {}: {e}. Запустите его вручную",
            target.display()
        )
    })?;
    Ok(HandOver::Launched(target))
}

/// Сколько ждать ответа работающего OpenKKM на `/health`, прежде чем считать, что он не
/// работает: занятый фискальной операцией или только что запущенный экземпляр может
/// отвечать дольше одной попытки.
const PROBE_TOTAL: std::time::Duration = std::time::Duration::from_secs(3);
/// Тайм-аут одной попытки проверки `/health`.
const PROBE_ATTEMPT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Версия OpenKKM, отвечающего на `http://127.0.0.1:{port}/health` (`None` — не отвечает).
/// Повторяет проверку в течение [`PROBE_TOTAL`]; порт никем не слушается — сразу `None`.
async fn probe_running_version(port: u16) -> Option<String> {
    probe_running_version_within("127.0.0.1", port, PROBE_TOTAL, PROBE_ATTEMPT).await
}

/// Адрес для обращения к серверу, слушающему `bind_addr`, с этого же компьютера:
/// `0.0.0.0` (и пустой) → `127.0.0.1`, `::` → `[::1]`, конкретный адрес — как есть
/// (IPv6 — в квадратных скобках), имя узла — как есть.
#[cfg(any(windows, test))]
fn local_probe_host(bind_addr: &str) -> String {
    let raw = bind_addr.trim();
    let bare = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    if bare.is_empty() {
        return "127.0.0.1".into();
    }
    match bare.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) if ip.is_unspecified() => "127.0.0.1".into(),
        Ok(std::net::IpAddr::V4(ip)) => ip.to_string(),
        Ok(std::net::IpAddr::V6(ip)) if ip.is_unspecified() => "[::1]".into(),
        Ok(std::net::IpAddr::V6(ip)) => format!("[{ip}]"),
        Err(_) => bare.to_string(),
    }
}

/// Проверка готовности установленной копии: `/health` по адресу из конфигурации
/// (`server.bind_addr`), а не всегда `127.0.0.1` — сервер на `::1` или конкретном адресе
/// на `127.0.0.1` не отвечает.
#[cfg(any(windows, test))]
async fn installed_ready_probe(bind_addr: &str, port: u16) -> bool {
    probe_running_version_within(
        &local_probe_host(bind_addr),
        port,
        PROBE_ATTEMPT,
        PROBE_ATTEMPT,
    )
    .await
    .is_some()
}

async fn probe_running_version_within(
    host: &str,
    port: u16,
    total: std::time::Duration,
    attempt: std::time::Duration,
) -> Option<String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(attempt)
        .build()
        .ok()?;
    let started = std::time::Instant::now();
    loop {
        match probe_health_once(&client, host, port).await {
            Ok(version) => return Some(version),
            Err(ProbeMiss::NotListening) => return None,
            Err(ProbeMiss::NoAnswer) => {}
        }
        if started.elapsed() + std::time::Duration::from_millis(200) >= total {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

enum ProbeMiss {
    /// Порт никем не слушается (соединение отклонено).
    NotListening,
    /// Не ответил вовремя или ответил не как OpenKKM.
    NoAnswer,
}

async fn probe_health_once(
    client: &reqwest::Client,
    host: &str,
    port: u16,
) -> std::result::Result<String, ProbeMiss> {
    let resp = client
        .get(format!("http://{host}:{port}/health"))
        .send()
        .await
        .map_err(|e| {
            if e.is_connect() && !e.is_timeout() {
                ProbeMiss::NotListening
            } else {
                ProbeMiss::NoAnswer
            }
        })?;
    let json = resp
        .error_for_status()
        .map_err(|_| ProbeMiss::NoAnswer)?
        .json::<serde_json::Value>()
        .await
        .map_err(|_| ProbeMiss::NoAnswer)?;
    let is_openkkm = json
        .get("server")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("OpenKKM"));
    if !is_openkkm {
        return Err(ProbeMiss::NoAnswer);
    }
    Ok(json
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string())
}

/// Команда запуска установленного OpenKKM из скачанной копии: с запретом захвата порта
/// ([`crate::service::NO_TAKEOVER_ENV`]) — если установленный экземпляр всё же работает
/// (не успел ответить на проверку), запущенная копия не останавливает его, а только
/// открывает его веб-панель и завершается.
#[cfg(any(windows, test))]
fn installed_instance_command(exe: &Path, dir: &Path, args: &[String]) -> std::process::Command {
    let mut cmd = std::process::Command::new(exe);
    cmd.current_dir(dir)
        .args(args)
        .env(crate::service::NO_TAKEOVER_ENV, "1");
    cmd
}

/// Скачанный EXE (Загрузки, Рабочий стол, Temp или имя файла релиза) на Windows.
///
/// - OpenKKM ещё не установлен (`%LOCALAPPDATA%\OpenKKM` пуст) — первая установка:
///   копия переносится в `%LOCALAPPDATA%\OpenKKM\openkkm-server.exe`, создаются ярлыки,
///   запускается установленная копия; `Ok(true)` — скачанная копия завершается.
///   `Ok(false)` — установка откачена до того, как установленная копия начала работу:
///   можно работать из исходного каталога (установленного экземпляра нет).
/// - OpenKKM уже установлен — см. [`hand_over_to_installed`]: скачанная копия не
///   останавливает установленный экземпляр и сама не работает; `Ok(true)` или `Err`.
///
/// `Err` — исходная копия не должна продолжать работу; текст — для пользователя. После
/// фиксации первой установки установленная копия должна ответить на `/health` (упавшая
/// до готовности запускается ещё раз); не ответила — окно с ошибкой и `Err`.
pub async fn maybe_relocate_to_install_dir(
    config_path: &Path,
    bind: &str,
    port: u16,
    forward_args: &[String],
) -> std::result::Result<bool, String> {
    #[cfg(not(windows))]
    {
        let _ = (config_path, bind, port, forward_args);
        Ok(false)
    }

    #[cfg(windows)]
    {
        if !current_exe_needs_relocation() {
            return Ok(false);
        }
        let Some(install_dir) = default_windows_install_dir() else {
            return Ok(false);
        };
        let current_exe = std::env::current_exe()
            .map_err(|e| format!("не удалось определить путь к openkkm-server: {e}"))?;
        let target_exe = install_dir.join("openkkm-server.exe");

        let installed = installed_instance_exists(&install_dir).map_err(|e| {
            format!(
                "не удалось проверить установленный OpenKKM в {}: {e}",
                install_dir.display()
            )
        })?;
        if installed {
            let outcome = hand_over_to_installed(
                config_path,
                &current_exe,
                &install_dir,
                probe_running_version,
                crate::browsers::open_settings_window,
                |exe, dir| {
                    installed_instance_command(exe, dir, forward_args)
                        .spawn()
                        .map(|_| ())
                },
            )
            .await?;
            tracing::info!(?outcome, "Работа передана установленному OpenKKM");
            let _ = ensure_desktop_shortcuts_for(&target_exe);
            return Ok(true);
        }

        // Первая установка: установленного экземпляра нет.
        if let Err(e) = std::fs::create_dir_all(&install_dir) {
            tracing::warn!(
                error = %e,
                dir = %install_dir.display(),
                "Could not create LocalAppData OpenKKM directory; running in place"
            );
            return Ok(false);
        }

        let Ok(addr) = crate::service::server_addr(bind, port) else {
            return Ok(false);
        };
        let token = crate::service::TakeoverToken::read_for_config(config_path);
        let bound = match crate::service::graceful_bind(addr, &token).await {
            Ok(b) => Some(b),
            // Первая установка, порт занят чужой программой: с подтверждения пользователя
            // она останавливается и отключается, затем порт занимается ещё раз.
            Err(e) => {
                tracing::warn!(%addr, error = %e, "Порт занят при первой установке");
                let cfg = config_path.to_path_buf();
                let record = install_dir.join(crate::port_conflict::RECORD_FILE);
                let freed = tokio::task::spawn_blocking(move || {
                    crate::port_conflict::offer_to_free_port(port, Some(&cfg), Some(&record))
                })
                .await
                .unwrap_or(false);
                if freed {
                    crate::service::graceful_bind(addr, &token).await.ok()
                } else {
                    None
                }
            }
        };
        let Some((listener, replaced)) = bound else {
            tracing::warn!(%addr,"Порт занят, перенос данных отменён");
            return Ok(false);
        };
        if replaced {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let pid = std::process::id().to_string();
        let txn = match InstallTxn::prepare(&current_exe, config_path, &install_dir, &pid) {
            Ok(txn) => txn,
            Err(e) => {
                tracing::error!(error=%e,"Установка в LocalAppData отменена, запуск из исходного каталога");
                return Ok(false);
            }
        };
        drop(listener);
        let marker = install_dir.join(format!("openkkm-install.{pid}.commit"));
        let launch = launch_installed_copy(
            txn,
            &marker,
            std::time::Duration::from_millis(1500),
            |marker| {
                std::process::Command::new(&target_exe)
                    .current_dir(&install_dir)
                    .args(forward_args)
                    .env("OPENKKM_RELOCATED", "1")
                    .env(INSTALL_COMMIT_ENV, marker)
                    .spawn()
                    .map(|c| Box::new(c) as Box<dyn InstalledChild>)
            },
        )
        .await;
        let child = match launch {
            InstallLaunch::Committed(child) => child,
            InstallLaunch::RolledBack(reason) => {
                tracing::error!(error=%reason,"Не удалось запустить установленную копию OpenKKM; установка отменена, запуск из исходного каталога");
                return Ok(false);
            }
            InstallLaunch::Fatal(reason) => return Err(reason),
        };
        let _ = ensure_desktop_shortcuts_for(&target_exe);
        // После фиксации отката нет: установленная копия обязана заработать, иначе — окно
        // с ошибкой, а не молча неработающий сервер.
        let ready = ensure_installed_ready(
            child,
            || async move { installed_ready_probe(bind, port).await },
            || {
                std::process::Command::new(&target_exe)
                    .current_dir(&install_dir)
                    .args(forward_args)
                    .env("OPENKKM_RELOCATED", "1")
                    .spawn()
                    .map(|c| Box::new(c) as Box<dyn InstalledChild>)
            },
            &target_exe,
            INSTALLED_READY_TIMEOUT,
            std::time::Duration::from_millis(500),
        )
        .await;
        if let Err(reason) = ready {
            tracing::error!(error = %reason, "Установленный OpenKKM не начал работу");
            show_error_window(&reason);
            return Err(reason);
        }
        Ok(true)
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
        let desktop_path = std::iter::once(desktop_path.clone())
            .chain(
                ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
                    .into_iter()
                    .filter_map(std::env::var_os)
                    .filter(|s| !s.is_empty())
                    .flat_map(|od| {
                        ["Desktop", "Рабочий стол"]
                            .map(|d| PathBuf::from(&od).join(d).join("OpenKKM.lnk"))
                    }),
            )
            .find(|p| p.is_file())
            .unwrap_or(desktop_path);
        let desktop_exists = desktop_path.is_file();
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
        if let Some(reason) = current_linux_service_reason() {
            tracing::debug!(reason, "Ярлыки рабочего стола не создаются");
            return Ok(check_shortcuts());
        }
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

#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_AUTOSTART_METHOD: &str = "Windows HKCU Run (без прав администратора)";

#[cfg(windows)]
pub fn enable_autostart(config_path: Option<&Path>) -> Result<AutostartStatus> {
    let (_, exe, cfg) = resolve_paths(config_path)?;
    let command = register_run_entry(&HkcuValue::run(), &exe, &cfg, &autostart_vbs_path()?)?;
    tracing::info!(
        target = %command,
        "OpenKKM registered in Windows HKCU autostart (no admin required)"
    );
    Ok(windows_autostart_status(
        Some(command),
        autostart_disabled_by_windows(),
    ))
}

#[cfg(windows)]
pub fn disable_autostart() -> Result<AutostartStatus> {
    remove_run_entry(&HkcuValue::run())?;
    if let Ok(vbs) = autostart_vbs_path() {
        remove_legacy_vbs(&vbs);
    }
    tracing::info!("OpenKKM removed from Windows HKCU autostart");
    Ok(windows_autostart_status(None, false))
}

/// Состояние автозапуска на Windows: см. [`windows_autostart_status`].
#[cfg(windows)]
pub fn check_autostart() -> Result<AutostartStatus> {
    Ok(windows_autostart_status(
        read_run_entry(&HkcuValue::run())?,
        autostart_disabled_by_windows(),
    ))
}

/// Записать прямой запуск программы в `Run`. Сценарий прежних версий (`legacy_vbs`)
/// удаляется только после подтверждённой записи; при любой ошибке прежний способ запуска
/// остаётся рабочим.
#[cfg_attr(not(windows), allow(dead_code))]
fn register_run_entry(
    store: &dyn RunValueStore,
    exe: &Path,
    config: &Path,
    legacy_vbs: &Path,
) -> Result<String> {
    let command = build_run_command(exe, config)?;
    write_run_entry(store, &command)?;
    remove_legacy_vbs(legacy_vbs);
    Ok(command)
}

/// Удалить сценарий прежних версий: его уже ничто не запускает, поэтому сбой не критичен.
#[cfg_attr(not(windows), allow(dead_code))]
fn remove_legacy_vbs(path: &Path) {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => tracing::warn!(
            error = %e,
            path = %path.display(),
            "Не удалось удалить прежний сценарий автозапуска"
        ),
        _ => {}
    }
}

/// Состояние по записи `Run` и отметке Диспетчера задач. Включён — файлы из записи на месте
/// и Windows её не отключила. Для неисправной записи `target` — путь к файлу, которого нет.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_autostart_status(entry: Option<String>, disabled_by_windows: bool) -> AutostartStatus {
    let missing = entry.as_deref().and_then(run_entry_missing);
    let problem = if missing.is_some() {
        Some(AutostartProblem::Broken)
    } else if entry.is_some() && disabled_by_windows {
        Some(AutostartProblem::DisabledByWindows)
    } else {
        None
    };
    let note = match problem {
        Some(AutostartProblem::Broken) => "; запись повреждена — файл не найден",
        Some(AutostartProblem::DisabledByWindows) => "; отключён в Диспетчере задач",
        None => "",
    };
    AutostartStatus {
        enabled: entry.is_some() && problem.is_none(),
        method: format!("{WINDOWS_AUTOSTART_METHOD}{note}"),
        target: missing.or(entry).unwrap_or_default(),
        problem,
    }
}

/// Раздел с отметками Диспетчера задач о записях `Run` текущего пользователя.
#[cfg(windows)]
const STARTUP_APPROVED_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// Отметка Диспетчера задач: нечётный первый байт — автозапуск отключён. Формат официально
/// не описан, поэтому отсутствующее или пустое значение — «не отключён».
#[cfg_attr(not(windows), allow(dead_code))]
fn startup_approved_disables(value: Option<&[u8]>) -> bool {
    value
        .and_then(|bytes| bytes.first())
        .is_some_and(|flag| flag % 2 == 1)
}

/// Отключён ли OpenKKM в Диспетчере задач. Отметка только читается.
#[cfg(windows)]
fn autostart_disabled_by_windows() -> bool {
    match win_registry::get_binary(STARTUP_APPROVED_SUBKEY, RUN_VALUE_NAME) {
        Ok(value) => startup_approved_disables(value.as_deref()),
        Err(e) => {
            tracing::debug!(error = %e, "Отметка Диспетчера задач об автозапуске не прочитана");
            false
        }
    }
}

/// Раздел автозапуска текущего пользователя (относительно `HKEY_CURRENT_USER`).
#[cfg_attr(not(windows), allow(dead_code))]
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Имя значения OpenKKM в разделе `Run`.
#[cfg_attr(not(windows), allow(dead_code))]
const RUN_VALUE_NAME: &str = "OpenKKM";

/// Строковое значение реестра автозапуска (`HKCU\…\Run\OpenKKM`); в тестах подменяется.
/// Строки передаются в UTF-16 без перекодирования: кириллица в путях не искажается.
#[cfg_attr(not(windows), allow(dead_code))]
trait RunValueStore {
    /// `Ok(None)` — нет значения или раздела. Отказ доступа, значение не типа `REG_SZ`
    /// и прочие сбои — ошибка, а не «нет значения».
    fn get(&self) -> std::io::Result<Option<String>>;
    /// Записать значение `REG_SZ` (раздел создаётся при необходимости).
    fn set(&self, value: &str) -> std::io::Result<()>;
    /// Удалить значение; если его нет — успех.
    fn delete(&self) -> std::io::Result<()>;
}

/// Текущее значение автозапуска (`None` — нет).
#[cfg_attr(not(windows), allow(dead_code))]
fn read_run_entry(store: &dyn RunValueStore) -> Result<Option<String>> {
    store.get().map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось прочитать автозапуск OpenKKM в HKCU Run: {e}"
        ))
    })
}

/// Записать значение автозапуска; успех подтверждается повторным чтением.
#[cfg_attr(not(windows), allow(dead_code))]
fn write_run_entry(store: &dyn RunValueStore, value: &str) -> Result<()> {
    store
        .set(value)
        .map_err(|e| OpenKkmError::Storage(format!("Ошибка записи HKCU Run: {e}")))?;
    if read_run_entry(store)?.as_deref() != Some(value) {
        return Err(OpenKkmError::Storage(
            "Ошибка записи HKCU Run: после записи значение отличается от записанного".into(),
        ));
    }
    Ok(())
}

/// Удалить значение автозапуска; успех подтверждается повторным чтением: отказ ОС —
/// ошибка, а не ложный успех.
#[cfg_attr(not(windows), allow(dead_code))]
fn remove_run_entry(store: &dyn RunValueStore) -> Result<()> {
    if read_run_entry(store)?.is_none() {
        return Ok(());
    }
    store.delete().map_err(|e| {
        OpenKkmError::Storage(format!("Не удалось удалить OpenKKM из HKCU Run: {e}"))
    })?;
    if read_run_entry(store)?.is_some() {
        return Err(OpenKkmError::Storage(
            "Не удалось удалить OpenKKM из HKCU Run: значение осталось".into(),
        ));
    }
    Ok(())
}

/// Что запускает значение `Run`.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum RunTarget {
    /// Сама программа: `"<exe>" --config "<config>" run --silent`.
    Exe(PathBuf),
    /// Запись прежних версий: `wscript.exe "<сценарий>"`.
    Vbs(PathBuf),
}

/// Разобрать значение `Run`. `None` — программа или сценарий в нём не указаны.
#[cfg_attr(not(windows), allow(dead_code))]
fn run_entry_target(entry: &str) -> Option<RunTarget> {
    let entry = entry.trim();
    let (program, rest) = match entry.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"')?,
        None => {
            // Путь без кавычек может содержать пробелы: программа заканчивается на «.exe».
            let end = entry
                .to_ascii_lowercase()
                .find(".exe")
                .map(|pos| pos + ".exe".len())
                .or_else(|| entry.find(char::is_whitespace))
                .unwrap_or(entry.len());
            entry.split_at(end)
        }
    };
    if program.is_empty() {
        return None;
    }
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program);
    if !name.eq_ignore_ascii_case("wscript.exe") {
        return Some(RunTarget::Exe(PathBuf::from(program)));
    }
    let rest = rest.trim_start();
    let script = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"')?.0,
        None => rest.split_whitespace().next()?,
    };
    (!script.is_empty()).then(|| RunTarget::Vbs(PathBuf::from(script)))
}

/// Путь к исполняемому файлу из VBS-скрипта автозапуска прежних версий:
/// строка `ws.Run """<exe>"" …`. Скрипт — UTF-16LE с BOM (или UTF-8).
#[cfg_attr(not(windows), allow(dead_code))]
fn exe_path_from_vbs(bytes: &[u8]) -> Option<PathBuf> {
    let text = match bytes {
        [0xFF, 0xFE, rest @ ..] => {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16(&units).ok()?
        }
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    let line = text
        .lines()
        .find(|l| l.trim_start().to_ascii_lowercase().starts_with("ws.run"))?;
    let start = line.find("\"\"\"")? + 3;
    let rest = line.get(start..)?;
    let exe = &rest[..rest.find("\"\"")?];
    (!exe.is_empty()).then(|| PathBuf::from(exe))
}

/// Путь к файлу, без которого запись `Run` не запустит OpenKKM; `None` — запись исправна.
/// Для прежних записей проверяются и сценарий, и программа, которую он запускает.
#[cfg_attr(not(windows), allow(dead_code))]
fn run_entry_missing(entry: &str) -> Option<String> {
    let exe = match run_entry_target(entry) {
        Some(RunTarget::Exe(exe)) => exe,
        Some(RunTarget::Vbs(vbs)) => {
            let launched = std::fs::read(&vbs)
                .ok()
                .and_then(|bytes| exe_path_from_vbs(&bytes));
            match launched {
                Some(exe) => exe,
                None => return Some(vbs.display().to_string()),
            }
        }
        None => return Some(entry.trim().to_string()),
    };
    (!exe.is_file()).then(|| exe.display().to_string())
}

/// Запись автозапуска действительно запустит OpenKKM: все её файлы на месте.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn run_entry_launches(entry: &str) -> bool {
    run_entry_missing(entry).is_none()
}

/// Строковое значение в разделе `HKEY_CURRENT_USER` через WinAPI (UTF-16), без reg.exe:
/// вывод reg.exe в кодировке OEM искажал кириллицу в путях.
#[cfg(windows)]
struct HkcuValue {
    subkey: String,
    name: String,
}

#[cfg(windows)]
impl HkcuValue {
    fn run() -> Self {
        Self {
            subkey: RUN_SUBKEY.to_string(),
            name: RUN_VALUE_NAME.to_string(),
        }
    }
}

#[cfg(windows)]
impl RunValueStore for HkcuValue {
    fn get(&self) -> std::io::Result<Option<String>> {
        win_registry::get_string(&self.subkey, &self.name)
    }
    fn set(&self, value: &str) -> std::io::Result<()> {
        win_registry::set_string(&self.subkey, &self.name, value)
    }
    fn delete(&self) -> std::io::Result<()> {
        win_registry::delete_value(&self.subkey, &self.name)
    }
}

/// Тонкая обёртка над функциями реестра WinAPI для `HKEY_CURRENT_USER`.
#[cfg(windows)]
#[allow(unsafe_code)]
mod win_registry {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegGetValueW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_BINARY,
        RRF_RT_REG_SZ,
    };

    pub(super) fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn os_error(code: u32) -> std::io::Error {
        std::io::Error::from_raw_os_error(code as i32)
    }

    /// Значение `REG_SZ`; `Ok(None)` — нет значения или раздела.
    pub(super) fn get_string(subkey: &str, name: &str) -> std::io::Result<Option<String>> {
        let subkey_w = wide(subkey);
        let name_w = wide(name);
        let mut buf: Vec<u16> = vec![0; 260];
        loop {
            let mut bytes = u32::try_from(buf.len() * 2)
                .map_err(|_| std::io::Error::other("слишком длинное значение реестра"))?;
            // SAFETY: строки завершены нулём и живут до конца вызова; буфер `buf` длиной
            // `bytes` байт принадлежит нам, `bytes` — его размер.
            let rc = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    name_w.as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            match rc {
                ERROR_SUCCESS => {
                    let units = (bytes as usize / 2).min(buf.len());
                    let mut value = &buf[..units];
                    while let [rest @ .., 0] = value {
                        value = rest;
                    }
                    return String::from_utf16(value)
                        .map(Some)
                        .map_err(|_| std::io::Error::other("значение реестра — не UTF-16"));
                }
                ERROR_FILE_NOT_FOUND => return Ok(None),
                ERROR_MORE_DATA => {
                    let need = (bytes as usize).div_ceil(2) + 1;
                    if need <= buf.len() || need > 64 * 1024 {
                        return Err(std::io::Error::other("слишком длинное значение реестра"));
                    }
                    buf = vec![0; need];
                }
                other => return Err(os_error(other)),
            }
        }
    }

    /// Значение `REG_BINARY` не длиннее 64 байт; `Ok(None)` — нет значения или раздела.
    pub(super) fn get_binary(subkey: &str, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        const CAPACITY: u32 = 64;
        let subkey_w = wide(subkey);
        let name_w = wide(name);
        let mut buf = vec![0u8; CAPACITY as usize];
        let mut bytes = CAPACITY;
        // SAFETY: строки завершены нулём и живут до конца вызова; буфер `buf` длиной
        // `bytes` байт принадлежит нам, `bytes` — его размер.
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                name_w.as_ptr(),
                RRF_RT_REG_BINARY,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        match rc {
            ERROR_SUCCESS => {
                buf.truncate(bytes as usize);
                Ok(Some(buf))
            }
            ERROR_FILE_NOT_FOUND => Ok(None),
            other => Err(os_error(other)),
        }
    }

    /// Записать значение `REG_SZ`, создав раздел при необходимости.
    pub(super) fn set_string(subkey: &str, name: &str, value: &str) -> std::io::Result<()> {
        let subkey_w = wide(subkey);
        let name_w = wide(name);
        let value_w = wide(value);
        let bytes = u32::try_from(value_w.len() * 2)
            .map_err(|_| std::io::Error::other("слишком длинное значение реестра"))?;
        let mut key: HKEY = 0;
        // SAFETY: строки завершены нулём; `key` — выходной параметр.
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(os_error(rc));
        }
        // SAFETY: `key` открыт выше; данные — `bytes` байт строки UTF-16 с нулём в конце.
        let rc = unsafe {
            RegSetValueExW(
                key,
                name_w.as_ptr(),
                0,
                REG_SZ,
                value_w.as_ptr().cast(),
                bytes,
            )
        };
        // SAFETY: `key` открыт выше и закрывается один раз.
        unsafe {
            RegCloseKey(key);
        }
        if rc != ERROR_SUCCESS {
            return Err(os_error(rc));
        }
        Ok(())
    }

    /// Удалить значение; нет значения или раздела — успех.
    pub(super) fn delete_value(subkey: &str, name: &str) -> std::io::Result<()> {
        let subkey_w = wide(subkey);
        let name_w = wide(name);
        // SAFETY: строки завершены нулём и живут до конца вызова.
        let rc =
            unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, subkey_w.as_ptr(), name_w.as_ptr()) };
        match rc {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
            other => Err(os_error(other)),
        }
    }
}

/// Сценарий автозапуска прежних версий рядом с программой.
#[cfg(windows)]
fn autostart_vbs_path() -> Result<PathBuf> {
    let (exe_dir, _, _) = resolve_paths(None)?;
    Ok(exe_dir.join("openkkm-autostart.vbs"))
}

#[cfg(windows)]
fn snapshot_autostart() -> Result<AutostartSnapshot> {
    let entry = read_run_entry(&HkcuValue::run())?;
    Ok(AutostartSnapshot {
        launches: entry.as_deref().is_some_and(run_entry_launches),
        entry,
        file: read_optional(&autostart_vbs_path()?)?,
        systemd_enabled: None,
        disabled_by_windows: autostart_disabled_by_windows(),
    })
}

#[cfg(windows)]
fn restore_autostart(snapshot: &AutostartSnapshot) -> Result<()> {
    write_optional(&autostart_vbs_path()?, snapshot.file.as_deref())?;
    let store = HkcuValue::run();
    match &snapshot.entry {
        Some(value) => write_run_entry(&store, value),
        None => remove_run_entry(&store),
    }
    .map_err(|e| OpenKkmError::Storage(format!("Не удалось восстановить HKCU Run: {e}")))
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

/// Результат внешней команды (для `systemctl`).
#[derive(Debug, Clone, Default)]
pub struct CmdOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Запуск внешних команд; в тестах подменяется заглушкой.
pub trait CommandRunner {
    fn run(&self, program: &str, args: &[&str]) -> std::io::Result<CmdOutput>;
}

/// Настоящий запуск процесса.
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, program: &str, args: &[&str]) -> std::io::Result<CmdOutput> {
        let out = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()?;
        Ok(CmdOutput {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Имя системного юнита OpenKKM.
pub const SYSTEMD_UNIT: &str = "openkkm.service";
const SYSTEMD_METHOD: &str = "systemd (openkkm.service)";

/// Включён ли постоянный автозапуск юнита (`systemctl is-enabled`).
///
/// Включённым считается только `enabled`: юнит запускается при каждой загрузке.
/// Остальные известные состояния — «не включён»:
/// - `enabled-runtime`, `linked-runtime` — включение действует только до перезагрузки;
/// - `static` — у юнита нет секции `[Install]`: включить автозапуск нельзя, юнит
///   запускается только как зависимость другого юнита;
/// - `alias` — `openkkm.service` лишь псевдоним другого юнита: автозапуск определяется
///   основным юнитом и по псевдониму не подтверждается;
/// - `linked`, `indirect`, `generated`, `transient`, `masked`, `masked-runtime`,
///   `disabled`, `not-found`.
///
/// Ошибка запуска `systemctl` или непонятный ответ (systemd не запущен, нет доступа к
/// менеджеру служб) — ошибка, а не «выключен»: иначе отключение автозапуска сообщило бы
/// об успехе, не проверив юнит.
pub fn systemd_unit_enabled(runner: &dyn CommandRunner) -> Result<bool> {
    let out = runner
        .run("systemctl", &["is-enabled", SYSTEMD_UNIT])
        .map_err(|e| {
            OpenKkmError::Storage(format!(
                "Не удалось проверить автозапуск службы systemd openkkm.service \
                 (systemctl is-enabled не запустился: {e})"
            ))
        })?;
    parse_is_enabled(&out)
}

fn parse_is_enabled(out: &CmdOutput) -> Result<bool> {
    match out.stdout.trim() {
        "enabled" => Ok(true),
        "enabled-runtime" | "linked" | "linked-runtime" | "alias" | "masked" | "masked-runtime"
        | "static" | "indirect" | "generated" | "transient" | "disabled" | "not-found" => Ok(false),
        other => {
            let detail = [other, out.stderr.trim()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("; ");
            let detail = if detail.is_empty() {
                "пустой ответ".to_string()
            } else {
                detail
            };
            Err(OpenKkmError::Storage(format!(
                "Не удалось определить состояние автозапуска службы systemd openkkm.service \
                 (systemctl is-enabled: {detail})"
            )))
        }
    }
}

/// Состояние автозапуска через systemd, если юнит установлен; ошибка — состояние
/// определить не удалось.
pub fn systemd_autostart_status(
    unit_installed: bool,
    runner: &dyn CommandRunner,
) -> Option<Result<AutostartStatus>> {
    unit_installed.then(|| {
        Ok(AutostartStatus {
            enabled: systemd_unit_enabled(runner)?,
            method: SYSTEMD_METHOD.to_string(),
            target: "systemctl enable --now openkkm".to_string(),
            problem: None,
        })
    })
}

/// Отключить автозапуск юнита. Без прав (не root, polkit не разрешил) или без ответа
/// `systemctl` — понятная ошибка, а не ложный успех; успех подтверждается повторной
/// проверкой.
pub fn disable_systemd_autostart(runner: &dyn CommandRunner) -> Result<()> {
    if !systemd_unit_enabled(runner)? {
        return Ok(());
    }
    let out = runner
        .run("systemctl", &["--no-ask-password", "disable", SYSTEMD_UNIT])
        .map_err(|e| OpenKkmError::Storage(format!("Не удалось вызвать systemctl: {e}")))?;
    if out.success && !systemd_unit_enabled(runner)? {
        tracing::info!("Автозапуск службы systemd openkkm.service отключён");
        return Ok(());
    }
    let detail = out.stderr.trim();
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(" ({detail})")
    };
    Err(OpenKkmError::Storage(format!(
        "Не удалось отключить автозапуск службы systemd openkkm.service{detail}. \
         Выполните от root: sudo systemctl disable openkkm"
    )))
}

/// Включить автозапуск юнита (`systemctl enable`). Уже включённый юнит не трогается;
/// успех подтверждается повторной проверкой `is-enabled`. Без прав или без юнита —
/// ошибка с подсказкой, а не ложный успех (иначе `auto_start = true` сохранился бы зря).
pub fn enable_systemd_autostart(
    unit_installed: bool,
    runner: &dyn CommandRunner,
) -> Result<AutostartStatus> {
    let status = || AutostartStatus {
        enabled: true,
        method: SYSTEMD_METHOD.to_string(),
        target: "systemctl enable --now openkkm".to_string(),
        problem: None,
    };
    if !unit_installed {
        return Err(OpenKkmError::Storage(
            "Служба systemd openkkm.service не установлена. Установите её: sudo sh install.sh"
                .into(),
        ));
    }
    if systemd_unit_enabled(runner)? {
        return Ok(status());
    }
    let out = runner
        .run("systemctl", &["--no-ask-password", "enable", SYSTEMD_UNIT])
        .map_err(|e| OpenKkmError::Storage(format!("Не удалось вызвать systemctl: {e}")))?;
    if out.success && systemd_unit_enabled(runner)? {
        tracing::info!("Автозапуск службы systemd openkkm.service включён");
        return Ok(status());
    }
    let detail = out.stderr.trim();
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(" ({detail})")
    };
    Err(OpenKkmError::Storage(format!(
        "Не удалось включить автозапуск службы systemd openkkm.service{detail}. \
         Выполните от root: sudo systemctl enable openkkm"
    )))
}

/// Пути, где может лежать системный юнит OpenKKM.
pub const SYSTEMD_UNIT_PATHS: &[&str] = &[
    "/etc/systemd/system/openkkm.service",
    "/lib/systemd/system/openkkm.service",
    "/usr/lib/systemd/system/openkkm.service",
];

/// Почему на Linux не нужно создавать пользовательский XDG-автозапуск и ярлыки:
/// запуск от root, установлен системный юнит или процесс уже работает как служба systemd.
pub fn linux_system_service_reason(
    is_root: bool,
    unit_installed: bool,
    under_systemd: bool,
) -> Option<&'static str> {
    if is_root {
        Some("запуск от root — используйте systemd-юнит openkkm.service")
    } else if unit_installed {
        Some("установлен systemd-юнит openkkm.service")
    } else if under_systemd {
        Some("OpenKKM запущен как служба systemd")
    } else {
        None
    }
}

#[cfg(not(windows))]
fn current_linux_service_reason() -> Option<&'static str> {
    linux_system_service_reason(
        openkkm_core::config::is_effective_root(),
        SYSTEMD_UNIT_PATHS.iter().any(|p| Path::new(p).exists()),
        crate::updater::running_under_systemd(),
    )
}

#[cfg(not(windows))]
fn systemd_unit_installed() -> bool {
    SYSTEMD_UNIT_PATHS.iter().any(|p| Path::new(p).exists())
}

#[cfg(not(windows))]
pub fn enable_autostart(config_path: Option<&Path>) -> Result<AutostartStatus> {
    if let Some(reason) = current_linux_service_reason() {
        tracing::info!(reason, "XDG-автозапуск не создаётся");
        let mut st = enable_systemd_autostart(systemd_unit_installed(), &SystemRunner)?;
        st.method = format!("{SYSTEMD_METHOD}: {reason}");
        return Ok(st);
    }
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
        problem: None,
    })
}

/// Удалить файл XDG-автозапуска. Файла нет — успех; прочие ошибки удаления — ошибка;
/// успех подтверждается проверкой, что файла больше нет.
#[cfg_attr(windows, allow(dead_code))]
fn remove_xdg_entry(path: &Path) -> Result<()> {
    let fail = |detail: String| {
        OpenKkmError::Storage(format!(
            "Не удалось удалить файл автозапуска {}: {detail}",
            path.display()
        ))
    };
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(fail(e.to_string())),
    }
    match path.try_exists() {
        Ok(false) => Ok(()),
        Ok(true) => Err(fail("файл остался на месте".into())),
        Err(e) => Err(fail(e.to_string())),
    }
}

#[cfg(not(windows))]
pub fn disable_autostart() -> Result<AutostartStatus> {
    if let Ok(path) = linux_desktop_path() {
        remove_xdg_entry(&path)?;
    }
    // Включённый системный юнит запустил бы OpenKKM снова: отключаем и его.
    if systemd_unit_installed() {
        disable_systemd_autostart(&SystemRunner)?;
        return Ok(AutostartStatus {
            enabled: false,
            method: SYSTEMD_METHOD.to_string(),
            target: String::new(),
            problem: None,
        });
    }
    Ok(AutostartStatus {
        enabled: false,
        method: "Linux XDG Autostart (~/.config/autostart)".to_string(),
        target: String::new(),
        problem: None,
    })
}

#[cfg(not(windows))]
pub fn check_autostart() -> Result<AutostartStatus> {
    let xdg = linux_desktop_path().ok().filter(|p| p.exists());
    if let Some(st) = systemd_autostart_status(systemd_unit_installed(), &SystemRunner) {
        let st = st?;
        if st.enabled || xdg.is_none() {
            return Ok(st);
        }
    }
    Ok(match xdg {
        Some(p) => AutostartStatus {
            enabled: true,
            method: "Linux XDG Autostart (~/.config/autostart)".to_string(),
            target: p.display().to_string(),
            problem: None,
        },
        None => AutostartStatus {
            enabled: false,
            method: "Linux XDG Autostart (~/.config/autostart)".to_string(),
            target: String::new(),
            problem: None,
        },
    })
}

#[cfg(not(windows))]
fn snapshot_autostart() -> Result<AutostartSnapshot> {
    let systemd_enabled = if systemd_unit_installed() {
        Some(systemd_unit_enabled(&SystemRunner)?)
    } else {
        None
    };
    Ok(AutostartSnapshot {
        entry: None,
        file: read_optional(&linux_desktop_path()?)?,
        systemd_enabled,
        launches: false,
        disabled_by_windows: false,
    })
}

#[cfg(not(windows))]
fn restore_autostart(snapshot: &AutostartSnapshot) -> Result<()> {
    write_optional(&linux_desktop_path()?, snapshot.file.as_deref())?;
    match snapshot.systemd_enabled {
        Some(true) => enable_systemd_autostart(systemd_unit_installed(), &SystemRunner).map(|_| ()),
        Some(false) => disable_systemd_autostart(&SystemRunner),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Заглушка systemctl: состояние юнита и результат `disable`.
    struct FakeSystemctl {
        state: RefCell<&'static str>,
        disable_ok: bool,
        disable_takes_effect: bool,
        calls: RefCell<Vec<String>>,
    }

    impl FakeSystemctl {
        fn new(state: &'static str, disable_ok: bool) -> Self {
            Self {
                state: RefCell::new(state),
                disable_ok,
                disable_takes_effect: true,
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for FakeSystemctl {
        fn run(&self, program: &str, args: &[&str]) -> std::io::Result<CmdOutput> {
            self.calls
                .borrow_mut()
                .push(format!("{program} {}", args.join(" ")));
            if args.contains(&"is-enabled") {
                let state = *self.state.borrow();
                return Ok(CmdOutput {
                    success: state == "enabled",
                    stdout: format!("{state}\n"),
                    stderr: String::new(),
                });
            }
            if args.contains(&"enable") {
                if !self.disable_ok {
                    return Ok(CmdOutput {
                        success: false,
                        stdout: String::new(),
                        stderr: "Failed to enable unit: Access denied\n".into(),
                    });
                }
                if self.disable_takes_effect {
                    *self.state.borrow_mut() = "enabled";
                }
                return Ok(CmdOutput {
                    success: true,
                    ..CmdOutput::default()
                });
            }
            if args.contains(&"disable") {
                if !self.disable_ok {
                    return Ok(CmdOutput {
                        success: false,
                        stdout: String::new(),
                        stderr: "Failed to disable unit: Access denied\n".into(),
                    });
                }
                if self.disable_takes_effect {
                    *self.state.borrow_mut() = "disabled";
                }
                return Ok(CmdOutput {
                    success: true,
                    ..CmdOutput::default()
                });
            }
            Err(std::io::Error::other("неожиданная команда"))
        }
    }

    struct NoSystemctl;
    impl CommandRunner for NoSystemctl {
        fn run(&self, _: &str, _: &[&str]) -> std::io::Result<CmdOutput> {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        }
    }

    #[test]
    fn systemd_check_reports_enabled_unit_as_autostart_on() {
        let on = FakeSystemctl::new("enabled", true);
        let st = systemd_autostart_status(true, &on);
        assert!(st.as_ref().is_some_and(|s| s
            .as_ref()
            .is_ok_and(|s| s.enabled && s.method.starts_with("systemd"))));
        let off = FakeSystemctl::new("disabled", true);
        assert!(systemd_autostart_status(true, &off).is_some_and(|s| s.is_ok_and(|s| !s.enabled)));
        assert!(systemd_autostart_status(false, &on).is_none());
    }

    /// systemctl, отвечающий как без запущенного systemd (WSL, контейнер): пустой stdout,
    /// текст ошибки в stderr.
    struct NoSystemdManager;
    impl CommandRunner for NoSystemdManager {
        fn run(&self, _: &str, _: &[&str]) -> std::io::Result<CmdOutput> {
            Ok(CmdOutput {
                success: false,
                stdout: String::new(),
                stderr: "System has not been booted with systemd as init system (PID 1). Can't operate.\n"
                    .into(),
            })
        }
    }

    // Ревью п.5: ошибка выполнения `systemctl is-enabled` трактовалась как «выключен», и
    // отключение автозапуска сообщало об успехе, не проверив юнит.
    #[test]
    fn systemctl_failure_is_an_error_not_disabled() {
        for runner in [&NoSystemctl as &dyn CommandRunner, &NoSystemdManager] {
            let status = systemd_autostart_status(true, runner);
            assert!(
                matches!(status, Some(Err(_))),
                "состояние неизвестно, а не «выключен»: {status:?}"
            );
            let err = disable_systemd_autostart(runner)
                .err()
                .map(|e| e.to_string());
            assert!(
                err.as_deref()
                    .is_some_and(|e| e.contains("openkkm.service") && e.contains("is-enabled")),
                "{err:?}"
            );
            assert!(enable_systemd_autostart(true, runner).is_err());
        }
        let detail = disable_systemd_autostart(&NoSystemdManager)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            detail.contains("has not been booted with systemd"),
            "{detail}"
        );
    }

    // Ревью п.6: включённым считается только постоянный `enabled`; `enabled-runtime`
    // (до перезагрузки), `static` (нет [Install]) и `alias` автозапуск не подтверждают.
    #[test]
    fn only_persistent_enabled_counts_as_autostart() -> Result<()> {
        assert!(parse_is_enabled(&CmdOutput {
            success: true,
            stdout: "enabled\n".into(),
            stderr: String::new(),
        })?);
        for state in [
            "enabled-runtime",
            "static",
            "alias",
            "linked",
            "linked-runtime",
            "indirect",
            "generated",
            "transient",
            "masked",
            "masked-runtime",
            "disabled",
            "not-found",
        ] {
            let out = CmdOutput {
                success: false,
                stdout: format!("{state}\n"),
                stderr: String::new(),
            };
            assert!(!parse_is_enabled(&out)?, "{state}");
        }
        assert!(parse_is_enabled(&CmdOutput::default()).is_err());
        assert!(parse_is_enabled(&CmdOutput {
            success: false,
            stdout: "bad\n".into(),
            stderr: String::new(),
        })
        .is_err());

        // Юнит включён только до перезагрузки — включение выполняет постоянный enable.
        let runtime = FakeSystemctl::new("enabled-runtime", true);
        let st = enable_systemd_autostart(true, &runtime)?;
        assert!(st.enabled);
        assert!(runtime
            .calls
            .borrow()
            .iter()
            .any(|c| c == "systemctl --no-ask-password enable openkkm.service"));
        let runtime = FakeSystemctl::new("enabled-runtime", true);
        assert!(
            systemd_autostart_status(true, &runtime).is_some_and(|s| s.is_ok_and(|s| !s.enabled))
        );
        Ok(())
    }

    #[test]
    fn systemd_disable_succeeds_only_when_unit_really_disabled() -> Result<()> {
        let ok = FakeSystemctl::new("enabled", true);
        disable_systemd_autostart(&ok)?;
        assert!(ok
            .calls
            .borrow()
            .iter()
            .any(|c| c == "systemctl --no-ask-password disable openkkm.service"));
        assert!(!systemd_unit_enabled(&ok)?);

        let already = FakeSystemctl::new("disabled", true);
        disable_systemd_autostart(&already)?;
        assert!(!already
            .calls
            .borrow()
            .iter()
            .any(|c| c.contains("disable ")));
        Ok(())
    }

    #[test]
    fn systemd_disable_without_rights_is_an_error_not_false_success() {
        let denied = FakeSystemctl::new("enabled", false);
        let err = disable_systemd_autostart(&denied)
            .err()
            .map(|e| e.to_string());
        assert!(
            err.as_deref().is_some_and(
                |e| e.contains("Access denied") && e.contains("sudo systemctl disable")
            ),
            "{err:?}"
        );
        let mut silent = FakeSystemctl::new("enabled", true);
        silent.disable_takes_effect = false;
        assert!(disable_systemd_autostart(&silent).is_err());
    }

    // Ревью: включение для установленного, но отключённого юнита только читало статус и
    // сообщало об успехе.
    #[test]
    fn systemd_enable_runs_systemctl_and_verifies() -> Result<()> {
        let off = FakeSystemctl::new("disabled", true);
        let st = enable_systemd_autostart(true, &off)?;
        assert!(st.enabled);
        assert!(off
            .calls
            .borrow()
            .iter()
            .any(|c| c == "systemctl --no-ask-password enable openkkm.service"));
        assert!(systemd_unit_enabled(&off)?);

        let on = FakeSystemctl::new("enabled", true);
        enable_systemd_autostart(true, &on)?;
        assert!(!on
            .calls
            .borrow()
            .iter()
            .any(|c| c.contains("enable openkkm")));
        Ok(())
    }

    #[test]
    fn systemd_enable_without_rights_is_an_error_not_false_success() {
        let denied = FakeSystemctl::new("disabled", false);
        let err = enable_systemd_autostart(true, &denied)
            .err()
            .map(|e| e.to_string());
        assert!(
            err.as_deref().is_some_and(
                |e| e.contains("Access denied") && e.contains("sudo systemctl enable openkkm")
            ),
            "{err:?}"
        );
        let mut silent = FakeSystemctl::new("disabled", true);
        silent.disable_takes_effect = false;
        assert!(enable_systemd_autostart(true, &silent).is_err());
        assert!(enable_systemd_autostart(true, &NoSystemctl).is_err());
        let missing = FakeSystemctl::new("disabled", true);
        assert!(enable_systemd_autostart(false, &missing).is_err());
        assert!(missing.calls.borrow().is_empty());
    }

    #[test]
    fn xdg_autostart_skipped_for_root_and_systemd() {
        assert!(linux_system_service_reason(true, false, false).is_some());
        assert!(linux_system_service_reason(false, true, false).is_some());
        assert!(linux_system_service_reason(false, false, true).is_some());
        assert_eq!(linux_system_service_reason(false, false, false), None);
    }

    /// Под root (как в контейнере CI) XDG-файл не должен появляться в домашнем каталоге.
    #[cfg(target_os = "linux")]
    #[test]
    fn enable_autostart_does_not_write_xdg_as_root() -> Result<()> {
        if !openkkm_core::config::is_effective_root() {
            return Ok(());
        }
        // Без юнита или без прав — ошибка, но не XDG-файл.
        match enable_autostart(None) {
            Ok(st) => assert!(st.method.starts_with("systemd")),
            Err(e) => assert!(e.to_string().contains("systemd"), "{e}"),
        }
        Ok(())
    }

    #[test]
    fn migration_retries_and_respects_path_components(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dst = root.join("installed");
        std::fs::create_dir_all(&dst)?;
        let config = root.join("openkkm.toml");
        let mut cfg = AppConfig::default();
        cfg.server.data_dir = "store".into();
        cfg.server.tls_cert_path = Some("store/tls/cert".into());
        cfg.server.tls_key_path = Some("store2/key".into());
        cfg.save(&config)?;
        std::fs::write(root.join("store"), "ошибка")?;
        assert!(migrate_config_and_data_if_needed(&config, &dst).is_err());
        assert!(!dst.join("data.migrating").exists() && !dst.join("openkkm.toml").exists());
        std::fs::remove_file(root.join("store"))?;
        std::fs::create_dir(root.join("store"))?;
        std::fs::write(root.join("store/wal"), "123")?;
        migrate_config_and_data_if_needed(&config, &dst)?;
        let migrated = AppConfig::load_or_default(&dst.join("openkkm.toml"))?;
        assert_eq!(std::fs::read(dst.join("data/wal"))?, b"123");
        assert_eq!(
            migrated.server.tls_cert_path.map(PathBuf::from),
            Some(dst.join("data/tls/cert"))
        );
        assert_eq!(
            migrated.server.tls_key_path.map(PathBuf::from),
            Some(root.join("store2/key"))
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Каталог с исходной установкой: исполняемый файл, конфигурация и журнал команд.
    fn install_sandbox(
        wal: &str,
    ) -> std::result::Result<(PathBuf, PathBuf, PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("openkkm-install-{}", uuid::Uuid::new_v4()));
        let src = root.join("Downloads");
        let dst = root.join("OpenKKM");
        std::fs::create_dir_all(src.join("data"))?;
        std::fs::create_dir_all(&dst)?;
        let exe = src.join("openkkm-server-windows-x86_64.exe");
        std::fs::write(&exe, b"NEW-EXE")?;
        let config = src.join("openkkm.toml");
        let mut cfg = AppConfig::default();
        cfg.server.data_dir = "data".into();
        cfg.save(&config)?;
        std::fs::write(
            src.join("data")
                .join(openkkm_core::idempotency::WAL_FILE_NAME),
            wal,
        )?;
        Ok((root, exe, config, dst))
    }

    fn wal_of(dir: &Path) -> std::io::Result<String> {
        std::fs::read_to_string(dir.join(openkkm_core::idempotency::WAL_FILE_NAME))
    }

    /// Ревью: при неудачном запуске установленной копии конфиг и данные оставались в
    /// LocalAppData, сервер продолжал работу из исходного каталога, а следующая установка
    /// пропускала миграцию (две расходящиеся копии журнала). Теперь неудачная установка
    /// откатывается целиком, а повторная копирует актуальные данные заново.
    #[test]
    fn failed_launch_rolls_back_install_and_next_install_copies_fresh_data(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("A\n")?;
        let target = dst.join("openkkm-server.exe");
        std::fs::write(&target, b"OLD-EXE")?;

        let mut txn = InstallTxn::prepare(&exe, &config, &dst, "t1")?;
        assert!(dst.join("openkkm.toml").exists());
        assert_eq!(wal_of(&dst.join("data"))?, "A\n");
        txn.swap()?;
        assert_eq!(std::fs::read(&target)?, b"NEW-EXE");
        // Заглушка запуска: установленная копия завершилась — откат.
        txn.rollback();
        assert_eq!(std::fs::read(&target)?, b"OLD-EXE");
        assert!(!dst.join("openkkm.toml").exists());
        assert!(!dst.join("data").exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dst)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec!["openkkm-server.exe".to_owned()]);
        // Исходный каталог не тронут и остаётся единственным рабочим.
        assert_eq!(wal_of(&config.with_file_name("data"))?, "A\n");
        assert!(exe.exists() && config.exists());

        // Сервер поработал из исходного каталога; новая установка копирует свежий журнал.
        std::fs::write(
            config
                .with_file_name("data")
                .join(openkkm_core::idempotency::WAL_FILE_NAME),
            "A\nB\n",
        )?;
        let mut txn = InstallTxn::prepare(&exe, &config, &dst, "t2")?;
        assert_eq!(wal_of(&dst.join("data"))?, "A\nB\n");
        txn.swap()?;
        txn.commit();
        assert_eq!(std::fs::read(&target)?, b"NEW-EXE");
        assert!(!dst.join("openkkm-server.t2.old").exists());
        assert!(!dst.join("openkkm-server.t2.exe.new").exists());
        let installed = AppConfig::load_or_default(&dst.join("openkkm.toml"))?;
        assert_eq!(PathBuf::from(installed.server.data_dir), dst.join("data"));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Копирование исполняемого файла выполняется до данных: если оно не удалось, данные
    /// в каталог установки не копируются.
    #[test]
    fn exe_copy_failure_copies_no_data() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("A\n")?;
        std::fs::remove_file(&exe)?;
        assert!(InstallTxn::prepare(&exe, &config, &dst, "t").is_err());
        assert_eq!(std::fs::read_dir(&dst)?.count(), 0);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Установленная копия за время ожидания запуска успела изменить журнал — при откате
    /// её каталог данных не удаляется, а откладывается для сверки.
    #[test]
    fn rollback_keeps_changed_installed_wal_aside(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("A\n")?;
        let mut txn = InstallTxn::prepare(&exe, &config, &dst, "t")?;
        txn.swap()?;
        let wal = dst
            .join("data")
            .join(openkkm_core::idempotency::WAL_FILE_NAME);
        std::fs::write(&wal, "A\nC\n")?;
        std::fs::File::options()
            .write(true)
            .open(&wal)?
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))?;
        txn.rollback();
        assert!(!dst.join("data").exists());
        assert!(!dst.join("openkkm-server.exe").exists());
        let aside = std::fs::read_dir(&dst)?
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().starts_with("data.failed-"))
            .ok_or("каталог данных не отложен")?;
        assert_eq!(wal_of(&aside.path())?, "A\nC\n");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Заглушка установленной копии: состояние процесса меняет задача-«копия».
    struct FakeInstalled {
        exited: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        killed: std::sync::Arc<std::sync::atomic::AtomicBool>,
        wait_fails: bool,
    }

    impl InstalledChild for FakeInstalled {
        fn try_wait(&mut self) -> std::io::Result<Option<String>> {
            if self.wait_fails {
                return Err(std::io::Error::other("нет доступа к процессу"));
            }
            Ok(self
                .exited
                .lock()
                .map_err(|_| std::io::Error::other("lock"))?
                .clone())
        }
        fn kill_and_wait(&mut self) {
            self.killed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// «Установленная копия» как в `main`: ждёт подтверждения установки, затем выполняет
    /// команду (дописывает журнал) и сразу падает. Если `crash_before_commit` — падает при
    /// старте, не дождавшись подтверждения.
    fn fake_installed(
        wal: PathBuf,
        crash_before_commit: bool,
        wait_fails: bool,
    ) -> impl FnOnce(&Path) -> std::io::Result<Box<dyn InstalledChild>> {
        move |marker: &Path| {
            let exited = std::sync::Arc::new(std::sync::Mutex::new(None));
            let killed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let marker = marker.to_path_buf();
            let state = exited.clone();
            let stop = killed.clone();
            tokio::spawn(async move {
                if crash_before_commit {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                } else if wait_for_install_commit(&marker, std::time::Duration::from_secs(5)).await
                    && !stop.load(std::sync::atomic::Ordering::SeqCst)
                {
                    use std::io::Write;
                    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&wal) {
                        let _ = f.write_all(b"PAY-1\n");
                    }
                }
                if let Ok(mut s) = state.lock() {
                    *s = Some("1".into());
                }
            });
            Ok(Box::new(FakeInstalled {
                exited,
                killed,
                wait_fails,
            }) as Box<dyn InstalledChild>)
        }
    }

    /// Автозапуск в памяти для `change_autostart_in_config`: журнал вызовов.
    struct MemAutostart {
        state: std::sync::Mutex<AutostartSnapshot>,
        calls: std::sync::Mutex<Vec<&'static str>>,
        /// Выполняется сразу после изменения автозапуска (параллельное сохранение
        /// сервером, задержка); аргумент — вызов (`enable`/`disable`).
        during_change: Option<Box<dyn Fn(&'static str) + Send + Sync>>,
    }

    impl MemAutostart {
        fn state(&self) -> AutostartSnapshot {
            self.state.lock().map(|s| s.clone()).unwrap_or_default()
        }
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().map(|c| c.clone()).unwrap_or_default()
        }
        fn set(&self, call: &'static str, entry: Option<String>) -> Result<AutostartStatus> {
            if let Ok(mut c) = self.calls.lock() {
                c.push(call);
            }
            if let Ok(mut s) = self.state.lock() {
                s.launches = entry.is_some();
                s.entry = entry;
            }
            if let Some(hook) = &self.during_change {
                hook(call);
            }
            Ok(AutostartStatus {
                enabled: self.state().entry.is_some(),
                method: "тест".into(),
                target: String::new(),
                problem: None,
            })
        }
    }

    impl AutostartOps for MemAutostart {
        fn enable(&self, _config_path: Option<&Path>) -> Result<AutostartStatus> {
            self.set("enable", Some("новая запись".into()))
        }
        fn disable(&self) -> Result<AutostartStatus> {
            self.set("disable", None)
        }
        fn snapshot(&self) -> Result<AutostartSnapshot> {
            Ok(self.state())
        }
        fn restore(&self, snapshot: &AutostartSnapshot) -> Result<()> {
            if let Ok(mut c) = self.calls.lock() {
                c.push("restore");
            }
            if let Ok(mut s) = self.state.lock() {
                *s = snapshot.clone();
            }
            Ok(())
        }
    }

    /// Ревью: CLI `autostart on|off` завершался успехом при ошибке сохранения конфигурации и
    /// пропускал ошибку её чтения. Теперь: ошибка чтения — ошибка без изменения автозапуска;
    /// ошибка сохранения — откат к исходной записи и ошибка; успех — автозапуск и
    /// `auto_start` в конфигурации согласованы.
    #[test]
    fn cli_autostart_change_reads_saves_and_rolls_back() -> std::result::Result<(), String> {
        let dir =
            std::env::temp_dir().join(format!("openkkm-cli-autostart-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let cfg = dir.join("openkkm.toml");
        let mem = || MemAutostart {
            state: std::sync::Mutex::new(AutostartSnapshot::default()),
            calls: std::sync::Mutex::new(Vec::new()),
            during_change: None,
        };

        // Повреждённая конфигурация: автозапуск не трогается.
        std::fs::write(&cfg, "[server\nport = ").map_err(|e| e.to_string())?;
        let ops = mem();
        let err = change_autostart_in_config(&ops, &cfg, true).err();
        assert!(
            err.as_ref()
                .is_some_and(|e| e.to_string().contains("не изменён")),
            "{err:?}"
        );
        assert!(ops.calls().is_empty(), "{:?}", ops.calls());

        // Блокировку конфигурации взять нельзя (на месте файла блокировки — каталог):
        // автозапуск не трогается.
        openkkm_core::AppConfig::default()
            .save(&cfg)
            .map_err(|e| e.to_string())?;
        let blocker = cfg.with_added_extension("lock");
        let _ = std::fs::remove_file(&blocker);
        std::fs::create_dir_all(blocker.join("x")).map_err(|e| e.to_string())?;
        let ops = mem();
        let err = change_autostart_in_config(&ops, &cfg, true).err();
        assert!(
            err.as_ref()
                .is_some_and(|e| e.to_string().contains("не изменён")),
            "{err:?}"
        );
        assert!(ops.calls().is_empty(), "{:?}", ops.calls());
        std::fs::remove_dir_all(&blocker).map_err(|e| e.to_string())?;

        // Сохранение невозможно (во время изменения на месте конфигурации появился
        // каталог): откат и ошибка.
        let blocked_cfg = cfg.clone();
        let ops = MemAutostart {
            during_change: Some(Box::new(move |_| {
                let _ = std::fs::remove_file(&blocked_cfg);
                let _ = std::fs::create_dir_all(blocked_cfg.join("x"));
            })),
            ..mem()
        };
        let err = change_autostart_in_config(&ops, &cfg, true).err();
        assert!(
            err.as_ref()
                .is_some_and(|e| e.to_string().contains("возвращён к прежнему")),
            "{err:?}"
        );
        assert_eq!(ops.calls(), vec!["enable", "restore"]);
        assert_eq!(ops.state(), AutostartSnapshot::default());
        std::fs::remove_dir_all(&cfg).map_err(|e| e.to_string())?;
        openkkm_core::AppConfig::default()
            .save(&cfg)
            .map_err(|e| e.to_string())?;

        // Успех: автозапуск включён, в конфигурации auto_start = true.
        let ops = mem();
        assert!(change_autostart_in_config(&ops, &cfg, true).is_ok());
        assert!(ops.state().entry.is_some());
        let saved = openkkm_core::AppConfig::load_or_default(&cfg).map_err(|e| e.to_string())?;
        assert!(saved.server.auto_start);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// Ревью: CLI читал конфигурацию до изменения автозапуска и сохранял её целиком —
    /// устройства и пароль, сохранённые работающим сервером в это время, затирались.
    /// Теперь CLI меняет только `auto_start` в конфигурации, прочитанной с диска при записи.
    #[test]
    fn cli_autostart_keeps_concurrent_server_save() -> std::result::Result<(), String> {
        let dir =
            std::env::temp_dir().join(format!("openkkm-cli-concurrent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let cfg = dir.join("openkkm.toml");
        let mut initial = AppConfig::default();
        initial.server.auto_start = false;
        initial.save(&cfg).map_err(|e| e.to_string())?;
        let server_cfg = cfg.clone();
        type SaveThread = std::thread::JoinHandle<openkkm_core::Result<()>>;
        let server_save: std::sync::Arc<std::sync::Mutex<Option<SaveThread>>> =
            std::sync::Arc::default();
        let server_save_result = std::sync::Arc::clone(&server_save);
        let ops = MemAutostart {
            state: std::sync::Mutex::new(AutostartSnapshot::default()),
            calls: std::sync::Mutex::new(Vec::new()),
            // Работающий сервер (другой поток) сохраняет пароль, пока CLI меняет
            // автозапуск: его сохранение ждёт блокировку конфигурации.
            during_change: Some(Box::new(move |_| {
                let path = server_cfg.clone();
                let save = std::thread::spawn(move || {
                    AppConfig::save_with(&path, &AppConfig::default(), |c| {
                        c.server.auth_password = "новый-пароль".into();
                    })
                    .map(drop)
                });
                if let Ok(mut s) = server_save.lock() {
                    *s = Some(save);
                }
            })),
        };
        let res = change_autostart_in_config(&ops, &cfg, true).map(|_| ());
        let save = server_save_result.lock().ok().and_then(|mut s| s.take());
        let server_saved = save
            .ok_or("сохранение сервером не запускалось")?
            .join()
            .map_err(|_| "поток сохранения сервером упал")?;
        server_saved.map_err(|e| e.to_string())?;
        let saved = AppConfig::load_or_default(&cfg).map_err(|e| e.to_string());
        let _ = std::fs::remove_dir_all(&dir);
        res.map_err(|e| e.to_string())?;
        let saved = saved?;
        assert!(saved.server.auto_start, "auto_start из CLI не сохранён");
        assert_eq!(
            saved.server.auth_password, "новый-пароль",
            "CLI затёр пароль, сохранённый сервером"
        );
        Ok(())
    }

    /// Ревью: межпроцессная блокировка охватывала только сохранение конфигурации — два
    /// параллельных `autostart on` и `off` меняли ОС в одном порядке, а конфигурацию в
    /// обратном (итог: автозапуск выключен, в конфигурации включён). Блокировка держится
    /// всю операцию: итог в ОС и в файле совпадает.
    #[test]
    fn parallel_cli_on_off_end_consistent() -> std::result::Result<(), String> {
        let dir = std::env::temp_dir().join(format!("openkkm-cli-on-off-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let cfg = dir.join("openkkm.toml");
        AppConfig::default().save(&cfg).map_err(|e| e.to_string())?;
        // Включение долго сохраняет конфигурацию после изменения ОС, отключение — быстро.
        let ops = MemAutostart {
            state: std::sync::Mutex::new(AutostartSnapshot::default()),
            calls: std::sync::Mutex::new(Vec::new()),
            during_change: Some(Box::new(|call| {
                if call == "enable" {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            })),
        };
        let mut mismatches = Vec::new();
        for round in 0..3 {
            std::thread::scope(|scope| {
                let on = scope.spawn(|| change_autostart_in_config(&ops, &cfg, true).map(drop));
                std::thread::sleep(std::time::Duration::from_millis(40));
                let off = scope.spawn(|| change_autostart_in_config(&ops, &cfg, false).map(drop));
                let _ = on.join();
                let _ = off.join();
            });
            let os = ops.state().entry.is_some();
            let file = AppConfig::load_or_default(&cfg)
                .map_err(|e| e.to_string())?
                .server
                .auto_start;
            if os != file {
                mismatches.push(format!("раунд {round}: ОС {os}, конфигурация {file}"));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(mismatches.is_empty(), "{mismatches:?}");
        Ok(())
    }

    /// Установленная копия для проверки готовности: `exited` — уже завершилась.
    fn ready_child(exited: bool) -> Box<dyn InstalledChild> {
        Box::new(FakeInstalled {
            exited: std::sync::Arc::new(std::sync::Mutex::new(exited.then(|| "1".to_string()))),
            killed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            wait_fails: false,
        })
    }

    /// Ревью: после фиксации первой установки установленная копия упала до готовности
    /// (журнал или порт недоступны) — родитель запускает её ещё раз; заработала — успех.
    #[tokio::test]
    async fn first_install_relaunches_installed_copy_that_exited_before_ready() {
        let relaunched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = relaunched.clone();
        let probe_flag = relaunched.clone();
        let res = ensure_installed_ready(
            CommittedChild(ready_child(true)),
            move || {
                let up = probe_flag.load(std::sync::atomic::Ordering::SeqCst);
                async move { up }
            },
            move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(ready_child(false))
            },
            Path::new(r"C:\OpenKKM\openkkm-server.exe"),
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(10),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert!(relaunched.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// Ревью: установленная копия не заработала и после повторного запуска (или жива, но не
    /// отвечает) — ошибка с путём установки, а не молча неработающий сервер.
    #[tokio::test]
    async fn first_install_reports_error_when_installed_copy_never_becomes_ready() {
        let target = Path::new(r"C:\OpenKKM\openkkm-server.exe");
        let relaunches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = relaunches.clone();
        let res = ensure_installed_ready(
            CommittedChild(ready_child(true)),
            || async { false },
            move || {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ready_child(true))
            },
            target,
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(10),
        )
        .await;
        let err = res.err().unwrap_or_default();
        assert!(err.contains("не работает"), "{err}");
        assert!(err.contains(&target.display().to_string()), "{err}");
        assert_eq!(relaunches.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Повторный запуск невозможен — ошибка.
        let res = ensure_installed_ready(
            CommittedChild(ready_child(true)),
            || async { false },
            || Err(std::io::Error::other("файл заблокирован")),
            target,
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(10),
        )
        .await;
        assert!(
            res.as_ref().is_err_and(|e| e.contains("файл заблокирован")),
            "{res:?}"
        );

        // Жива, но не отвечает до тайм-аута — ошибка без повторного запуска.
        let started = std::time::Instant::now();
        let res = ensure_installed_ready(
            CommittedChild(ready_child(false)),
            || async { false },
            || Err(std::io::Error::other("не должен вызываться")),
            target,
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(10),
        )
        .await;
        assert!(
            res.as_ref().is_err_and(|e| e.contains("не ответил")),
            "{res:?}"
        );
        assert!(started.elapsed() >= std::time::Duration::from_millis(200));

        // Готова сразу — успех без повторного запуска.
        let res = ensure_installed_ready(
            CommittedChild(ready_child(false)),
            || async { true },
            || Err(std::io::Error::other("не должен вызываться")),
            target,
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(10),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
    }

    fn failed_dirs(dst: &Path) -> std::io::Result<usize> {
        Ok(std::fs::read_dir(dst)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("data.failed-"))
            .count())
    }

    /// Ревью (критично): установленная копия принимала оплату в первые 1,5 с и падала,
    /// откат откладывал её журнал, а исходная копия продолжала работу со старым журналом —
    /// повтор с тем же IdCommand выполнялся бы заново. Теперь копия не принимает команды до
    /// фиксации установки, а после фиксации отката нет: исходная копия не продолжает работу.
    #[tokio::test]
    async fn installed_copy_serves_only_after_commit_and_is_never_rolled_back_after(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("A\n")?;
        let txn = InstallTxn::prepare(&exe, &config, &dst, "t")?;
        let wal = dst
            .join("data")
            .join(openkkm_core::idempotency::WAL_FILE_NAME);
        let marker = dst.join("openkkm-install.t.commit");
        let outcome = launch_installed_copy(
            txn,
            &marker,
            std::time::Duration::from_millis(300),
            fake_installed(wal.clone(), false, false),
        )
        .await;
        assert!(
            matches!(outcome, InstallLaunch::Committed(_)),
            "{outcome:?}"
        );
        // Копия выполнила команду после фиксации и упала — её данные остаются рабочими.
        for _ in 0..100 {
            if wal_of(&dst.join("data"))? == "A\nPAY-1\n" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(wal_of(&dst.join("data"))?, "A\nPAY-1\n");
        assert_eq!(std::fs::read(dst.join("openkkm-server.exe"))?, b"NEW-EXE");
        assert!(dst.join("openkkm.toml").exists());
        assert_eq!(failed_dirs(&dst)?, 0);
        assert!(!marker.exists());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Копия упала при старте (до подтверждения) — она ничего не обслужила, откат безопасен.
    #[tokio::test]
    async fn installed_copy_crash_before_commit_rolls_back_untouched_data(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("A\n")?;
        let txn = InstallTxn::prepare(&exe, &config, &dst, "t")?;
        let wal = dst
            .join("data")
            .join(openkkm_core::idempotency::WAL_FILE_NAME);
        let marker = dst.join("openkkm-install.t.commit");
        let outcome = launch_installed_copy(
            txn,
            &marker,
            std::time::Duration::from_millis(300),
            fake_installed(wal, true, false),
        )
        .await;
        assert!(
            matches!(outcome, InstallLaunch::RolledBack(_)),
            "{outcome:?}"
        );
        assert!(!dst.join("data").exists() && !dst.join("openkkm.toml").exists());
        assert!(!dst.join("openkkm-server.exe").exists());
        assert_eq!(failed_dirs(&dst)?, 0);
        assert!(!marker.exists());
        assert_eq!(wal_of(&config.with_file_name("data"))?, "A\n");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Состояние копии не читается — она не подтверждается: копия останавливается до
    /// приёма команд, установка откатывается (раньше такая копия считалась работающей).
    #[tokio::test]
    async fn unreadable_installed_copy_is_stopped_before_commit(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("A\n")?;
        let txn = InstallTxn::prepare(&exe, &config, &dst, "t")?;
        let wal = dst
            .join("data")
            .join(openkkm_core::idempotency::WAL_FILE_NAME);
        let marker = dst.join("openkkm-install.t.commit");
        let outcome = launch_installed_copy(
            txn,
            &marker,
            std::time::Duration::from_millis(100),
            fake_installed(wal, false, true),
        )
        .await;
        assert!(
            matches!(outcome, InstallLaunch::RolledBack(_)),
            "{outcome:?}"
        );
        assert!(!marker.exists());
        assert!(!dst.join("data").exists());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn install_commit_wait_times_out_without_marker() {
        let marker = std::env::temp_dir().join(format!("openkkm-commit-{}", uuid::Uuid::new_v4()));
        assert!(!wait_for_install_commit(&marker, std::time::Duration::from_millis(100)).await);
    }

    /// Ревью: при повторной установке, когда журнал в исходном каталоге новее журнала
    /// установленной копии, установка не должна молча переключаться на устаревшие данные.
    #[test]
    fn reinstall_with_newer_source_wal_is_refused(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("A\nB\n")?;
        let mut installed = AppConfig::default();
        installed.server.data_dir = dst.join("data").display().to_string();
        installed.save(&dst.join("openkkm.toml"))?;
        std::fs::create_dir_all(dst.join("data"))?;
        let installed_wal = dst
            .join("data")
            .join(openkkm_core::idempotency::WAL_FILE_NAME);
        std::fs::write(&installed_wal, "A\n")?;
        let source_wal = config
            .with_file_name("data")
            .join(openkkm_core::idempotency::WAL_FILE_NAME);
        let now = std::time::SystemTime::now();
        std::fs::File::options()
            .write(true)
            .open(&installed_wal)?
            .set_modified(now - std::time::Duration::from_secs(3600))?;
        std::fs::File::options()
            .write(true)
            .open(&source_wal)?
            .set_modified(now)?;

        let err = InstallTxn::prepare(&exe, &config, &dst, "t")
            .err()
            .map(|e| e.to_string())
            .ok_or("установка не отменена")?;
        assert!(
            err.contains("новее") && err.contains("Установка отменена"),
            "{err}"
        );
        assert!(!dst.join("openkkm-server.t.exe.new").exists());
        assert_eq!(wal_of(&dst.join("data"))?, "A\n");

        // Журнал установленной копии новее — обычная повторная установка без миграции.
        std::fs::File::options()
            .write(true)
            .open(&installed_wal)?
            .set_modified(now + std::time::Duration::from_secs(3600))?;
        let txn = InstallTxn::prepare(&exe, &config, &dst, "t")?;
        assert!(txn.migrated.is_empty());
        assert_eq!(wal_of(&dst.join("data"))?, "A\n");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Значение реестра автозапуска в памяти: отказ чтения, «молчаливый» отказ записи
    /// (вызов успешен, значение не изменилось) и отказ удаления — по запросу.
    #[derive(Default)]
    struct FakeRunValue {
        value: RefCell<Option<String>>,
        deny_get: bool,
        ignore_set: bool,
        ignore_delete: bool,
    }

    impl RunValueStore for FakeRunValue {
        fn get(&self) -> std::io::Result<Option<String>> {
            if self.deny_get {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
            }
            Ok(self.value.borrow().clone())
        }
        fn set(&self, value: &str) -> std::io::Result<()> {
            if !self.ignore_set {
                *self.value.borrow_mut() = Some(value.to_string());
            }
            Ok(())
        }
        fn delete(&self) -> std::io::Result<()> {
            if !self.ignore_delete {
                *self.value.borrow_mut() = None;
            }
            Ok(())
        }
    }

    // Ревью 22 п.5: значение читается и записывается целиком, кириллица в пути не
    // искажается; запись и удаление подтверждаются повторным чтением.
    #[test]
    fn run_entry_roundtrip_and_verification() -> Result<()> {
        let value = r#"wscript.exe "C:\Users\Иван Петров\OpenKKM\openkkm-autostart.vbs""#;
        let store = FakeRunValue::default();
        assert_eq!(read_run_entry(&store)?, None);
        write_run_entry(&store, value)?;
        assert_eq!(read_run_entry(&store)?.as_deref(), Some(value));
        remove_run_entry(&store)?;
        assert_eq!(read_run_entry(&store)?, None);
        // Удаление отсутствующего значения — успех.
        remove_run_entry(&store)?;

        let silent = FakeRunValue {
            ignore_set: true,
            ..FakeRunValue::default()
        };
        assert!(
            write_run_entry(&silent, value).is_err(),
            "ложный успех записи"
        );

        let stuck = FakeRunValue {
            value: RefCell::new(Some(value.into())),
            ignore_delete: true,
            ..FakeRunValue::default()
        };
        assert!(remove_run_entry(&stuck).is_err(), "ложный успех удаления");

        // Отказ доступа — ошибка, а не «автозапуска нет».
        let denied = FakeRunValue {
            deny_get: true,
            ..FakeRunValue::default()
        };
        assert!(read_run_entry(&denied).is_err());
        assert!(remove_run_entry(&denied).is_err());
        Ok(())
    }

    // Ревью 22 п.5: настоящий реестр через WinAPI во временном разделе
    // HKCU\Software\OpenKKM-test-<pid> (удаляется после теста).
    #[cfg(windows)]
    #[test]
    #[allow(unsafe_code)]
    fn hkcu_value_roundtrip_with_cyrillic_in_real_registry() -> Result<()> {
        struct TempKey(String);
        impl Drop for TempKey {
            #[allow(unsafe_code)]
            fn drop(&mut self) {
                let w = win_registry::wide(&self.0);
                // SAFETY: строка завершена нулём и живёт до конца вызова.
                unsafe {
                    windows_sys::Win32::System::Registry::RegDeleteTreeW(
                        windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
                        w.as_ptr(),
                    );
                }
            }
        }
        let key = TempKey(format!(
            r"Software\OpenKKM-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let store = HkcuValue {
            subkey: key.0.clone(),
            name: RUN_VALUE_NAME.into(),
        };
        // Раздела ещё нет — значения нет.
        assert_eq!(read_run_entry(&store)?, None);
        let value =
            r#"wscript.exe "C:\Users\Иван Петров\Рабочий стол\ОпенККМ\openkkm-autostart.vbs""#;
        write_run_entry(&store, value)?;
        assert_eq!(read_run_entry(&store)?.as_deref(), Some(value));
        // Длинное значение (больше начального буфера чтения).
        let long = format!("wscript.exe \"C:\\{}\\x.vbs\"", "Каталог".repeat(80));
        write_run_entry(&store, &long)?;
        assert_eq!(read_run_entry(&store)?.as_deref(), Some(long.as_str()));
        remove_run_entry(&store)?;
        assert_eq!(read_run_entry(&store)?, None);
        remove_run_entry(&store)?;
        // Двоичного значения (отметки Диспетчера задач) нет — это не ошибка.
        assert!(matches!(
            win_registry::get_binary(&key.0, RUN_VALUE_NAME),
            Ok(None)
        ));
        // Значение другого типа — ошибка, а не «нет значения».
        {
            let sub = win_registry::wide(&key.0);
            let name = win_registry::wide(RUN_VALUE_NAME);
            let data: u32 = 1;
            // SAFETY: строки завершены нулём; данные — 4 байта `data`.
            let rc = unsafe {
                windows_sys::Win32::System::Registry::RegSetKeyValueW(
                    windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
                    sub.as_ptr(),
                    name.as_ptr(),
                    windows_sys::Win32::System::Registry::REG_DWORD,
                    std::ptr::from_ref(&data).cast(),
                    4,
                )
            };
            assert_eq!(rc, 0, "не удалось записать тестовое значение DWORD");
        }
        assert!(
            read_run_entry(&store).is_err(),
            "значение DWORD принято за строку"
        );
        drop(key);
        Ok(())
    }

    /// Сценарий, который записывали прежние версии: нужен для проверки перехода с него.
    fn legacy_vbs(exe_dir: &Path, exe: &Path, config: &Path) -> String {
        format!(
            "Set ws = CreateObject(\"WScript.Shell\")\r\n\
             ws.CurrentDirectory = \"{}\"\r\n\
             ws.Run \"\"\"{}\"\" --config \"\"{}\"\" run --silent\", 0, False\r\n",
            exe_dir.display(),
            exe.display(),
            config.display()
        )
    }

    // Запись исправна, только если на месте все её файлы; иначе называется недостающий.
    #[test]
    fn run_entry_of_both_kinds_launches_only_when_files_exist(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("openkkm-runvbs-{}", uuid::Uuid::new_v4()));
        let dir = root.join("Иван Петров").join("OpenKKM");
        std::fs::create_dir_all(&dir)?;
        let exe = dir.join("openkkm-server.exe");
        let vbs = dir.join("openkkm-autostart.vbs");
        let config = dir.join("openkkm.toml");
        std::fs::write(&exe, b"MZ")?;
        write_utf16le_with_bom(&vbs, &legacy_vbs(&dir, &exe, &config))?;
        let legacy = format!("wscript.exe \"{}\"", vbs.display());
        let direct = format!(
            "\"{}\" --config \"{}\" run --silent",
            exe.display(),
            config.display()
        );
        assert_eq!(run_entry_target(&legacy), Some(RunTarget::Vbs(vbs.clone())));
        assert_eq!(run_entry_target(&direct), Some(RunTarget::Exe(exe.clone())));
        assert_eq!(
            exe_path_from_vbs(&std::fs::read(&vbs)?).as_deref(),
            Some(exe.as_path())
        );
        assert!(run_entry_launches(&legacy), "исправная прежняя запись");
        assert!(run_entry_launches(&direct), "исправная новая запись");

        std::fs::remove_file(&exe)?;
        let exe_text = exe.display().to_string();
        assert_eq!(run_entry_missing(&legacy), Some(exe_text.clone()));
        assert_eq!(run_entry_missing(&direct), Some(exe_text));
        std::fs::write(&exe, b"MZ")?;
        std::fs::remove_file(&vbs)?;
        assert_eq!(run_entry_missing(&legacy), Some(vbs.display().to_string()));
        assert!(run_entry_launches(&direct), "новой записи сценарий не нужен");
        assert!(!run_entry_launches("wscript.exe"));
        assert!(!run_entry_launches(""));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn run_entry_target_reads_windows_command_lines() {
        let vbs = |p: &str| Some(RunTarget::Vbs(PathBuf::from(p)));
        let exe = |p: &str| Some(RunTarget::Exe(PathBuf::from(p)));
        assert_eq!(
            run_entry_target(r#""C:\Windows\System32\wscript.exe" "C:\Касса 1\a.vbs""#),
            vbs(r"C:\Касса 1\a.vbs")
        );
        assert_eq!(
            run_entry_target(r"WScript.exe C:\kkm\a.vbs"),
            vbs(r"C:\kkm\a.vbs")
        );
        assert_eq!(
            run_entry_target(r"C:\Program Files\OpenKKM\openkkm-server.exe run --silent"),
            exe(r"C:\Program Files\OpenKKM\openkkm-server.exe")
        );
        // Имя обработчика сценариев в аргументах не делает запись прежней.
        assert_eq!(
            run_entry_target(r#""C:\kkm\a.exe" --config "C:\wscript.exe\b.toml" run"#),
            exe(r"C:\kkm\a.exe")
        );
    }

    #[test]
    fn run_command_starts_program_directly() -> Result<()> {
        let command = build_run_command(
            Path::new(r"C:\Иван Петров\openkkm-server.exe"),
            Path::new(r"C:\Иван Петров\openkkm.toml"),
        )?;
        assert_eq!(
            command,
            r#""C:\Иван Петров\openkkm-server.exe" --config "C:\Иван Петров\openkkm.toml" run --silent"#
        );
        Ok(())
    }

    // Предел Windows — 260 символов, а не байтов: кириллица в UTF-8 занимает по два байта.
    #[test]
    fn run_command_length_limit_keeps_previous_entry(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let config = Path::new("c");
        let overhead = build_run_command(Path::new(""), config)?
            .encode_utf16()
            .count();
        let longest = "я".repeat(RUN_COMMAND_LIMIT - overhead);
        assert!(build_run_command(Path::new(&longest), config).is_ok());
        let too_long = format!("{longest}я");

        let dir = std::env::temp_dir().join(format!("openkkm-runlen-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let vbs = dir.join("openkkm-autostart.vbs");
        std::fs::write(&vbs, b"x")?;
        let previous = format!("wscript.exe \"{}\"", vbs.display());
        let store = FakeRunValue {
            value: RefCell::new(Some(previous.clone())),
            ..FakeRunValue::default()
        };
        let err = register_run_entry(&store, Path::new(&too_long), config, &vbs)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("слишком длинная"), "{err}");
        assert_eq!(read_run_entry(&store)?, Some(previous));
        assert!(vbs.exists(), "сценарий удалён, хотя запись не изменена");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn legacy_script_is_removed_only_after_confirmed_write(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("openkkm-runmig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let exe = dir.join("openkkm-server.exe");
        let config = dir.join("openkkm.toml");
        let vbs = dir.join("openkkm-autostart.vbs");
        std::fs::write(&exe, b"MZ")?;
        std::fs::write(&vbs, b"x")?;

        // Windows не записала значение: сценарий остаётся.
        let silent = FakeRunValue {
            ignore_set: true,
            ..FakeRunValue::default()
        };
        assert!(register_run_entry(&silent, &exe, &config, &vbs).is_err());
        assert!(vbs.exists());

        let lost = r#"wscript.exe "E:\openkkm-build\integ\debug\openkkm-autostart.vbs""#;
        let store = FakeRunValue {
            value: RefCell::new(Some(lost.into())),
            ..FakeRunValue::default()
        };
        let command = register_run_entry(&store, &exe, &config, &vbs)?;
        assert_eq!(read_run_entry(&store)?.as_deref(), Some(command.as_str()));
        assert!(!command.contains("wscript") && !command.contains(".vbs"));
        assert!(command.contains(&config.display().to_string()));
        assert!(run_entry_launches(&command));
        assert!(!vbs.exists());
        // Сценария уже нет — повторная запись проходит так же.
        register_run_entry(&store, &exe, &config, &vbs)?;
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn windows_status_names_missing_file_and_task_manager_switch(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        const LOST: &str = r"E:\openkkm-build\integ\debug\openkkm-autostart.vbs";
        // Сломанная запись важнее отметки Диспетчера задач: сначала её нужно исправить.
        for disabled in [false, true] {
            let st = windows_autostart_status(Some(format!("wscript.exe \"{LOST}\"")), disabled);
            assert!(!st.enabled);
            assert_eq!(st.problem, Some(AutostartProblem::Broken));
            assert_eq!(st.target, LOST);
        }
        let exe = std::env::current_exe()?;
        let entry = format!("\"{}\" run --silent", exe.display());
        let st = windows_autostart_status(Some(entry.clone()), false);
        assert!(st.enabled && st.problem.is_none());
        assert_eq!(st.target, entry);
        assert!(serde_json::to_value(&st)?.get("problem").is_none());

        let st = windows_autostart_status(Some(entry), true);
        assert!(!st.enabled);
        let json = serde_json::to_value(&st)?;
        assert_eq!(json["problem"], "disabled_by_windows");

        // Записи нет: отметка от прежней записи ничего не значит.
        let st = windows_autostart_status(None, true);
        assert!(!st.enabled && st.problem.is_none());
        Ok(())
    }

    #[test]
    fn task_manager_mark_is_read_by_first_byte() {
        assert!(!startup_approved_disables(None));
        assert!(!startup_approved_disables(Some(&[])));
        assert!(!startup_approved_disables(Some(&[2, 0, 0, 0])));
        assert!(!startup_approved_disables(Some(&[6, 0, 0, 0])));
        assert!(startup_approved_disables(Some(&[3, 0, 0, 0, 9, 9])));
        assert!(startup_approved_disables(Some(&[7])));
    }

    #[test]
    fn trial_builds_are_recognised() -> std::io::Result<()> {
        assert!(is_trial_build(
            Path::new(r"E:\openkkm-build\integ\debug\openkkm-server.exe"),
            true
        ));
        for path in [
            r"C:\dev\openkkm\target\release\openkkm-server.exe",
            r"C:\dev\openkkm\target\debug\openkkm-server.exe",
            r"C:\dev\openkkm\target\x86_64-pc-windows-msvc\release\openkkm-server.exe",
        ] {
            assert!(is_trial_build(Path::new(path), false), "{path}");
        }
        for path in [
            r"C:\POS\OpenKKM\openkkm-server.exe",
            r"C:\Users\cashier\AppData\Local\OpenKKM\openkkm-server.exe",
        ] {
            assert!(!is_trial_build(Path::new(path), false), "{path}");
        }
        // Своя папка сборки узнаётся по служебным файлам Cargo рядом с программой.
        let root = std::env::temp_dir().join(format!("openkkm-trial-{}", uuid::Uuid::new_v4()));
        for trace in [".cargo-lock", ".fingerprint"] {
            let dir = root.join(trace.trim_start_matches('.'));
            std::fs::create_dir_all(&dir)?;
            let exe = dir.join("openkkm-server.exe");
            assert!(!is_trial_build(&exe, false));
            std::fs::write(dir.join(trace), b"")?;
            assert!(is_trial_build(&exe, false), "{trace}");
        }
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn start_refreshes_entry_and_drops_only_broken_one_when_autostart_is_off() -> Result<()> {
        fn mem(entry: Option<&str>, launches: bool) -> MemAutostart {
            MemAutostart {
                state: std::sync::Mutex::new(AutostartSnapshot {
                    entry: entry.map(str::to_string),
                    launches,
                    ..AutostartSnapshot::default()
                }),
                calls: std::sync::Mutex::new(Vec::new()),
                during_change: None,
            }
        }
        // Включён в настройках: запись переписывается на работающую копию.
        for ops in [
            mem(None, false),
            mem(Some("чужая"), true),
            mem(Some("старая"), false),
        ] {
            refresh_autostart_on_start(&ops, true, None)?;
            assert_eq!(ops.calls(), vec!["enable"]);
        }
        // Выключен: неисправная запись удаляется, исправная остаётся, новой не появляется.
        let broken = mem(Some("старая"), false);
        refresh_autostart_on_start(&broken, false, None)?;
        assert_eq!(broken.calls(), vec!["disable"]);
        for ops in [mem(None, false), mem(Some("рабочая"), true)] {
            refresh_autostart_on_start(&ops, false, None)?;
            assert!(ops.calls().is_empty(), "{:?}", ops.calls());
        }
        Ok(())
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

    /// Итог передачи работы установленному экземпляру в тестовом каталоге.
    struct HandOverRun {
        outcome: std::result::Result<HandOver, String>,
        opened: Vec<String>,
        spawned: Vec<PathBuf>,
    }

    async fn run_hand_over(
        config: &Path,
        exe: &Path,
        dst: &Path,
        running: Option<&str>,
        spawn_ok: bool,
    ) -> HandOverRun {
        let opened = RefCell::new(Vec::new());
        let spawned = RefCell::new(Vec::new());
        let running = running.map(str::to_string);
        let outcome = hand_over_to_installed(
            config,
            exe,
            dst,
            |_port| async move { running },
            |url| opened.borrow_mut().push(url.to_string()),
            |exe, _dir| {
                spawned.borrow_mut().push(exe.to_path_buf());
                if spawn_ok {
                    Ok(())
                } else {
                    Err(std::io::Error::other("отказано в доступе"))
                }
            },
        )
        .await;
        HandOverRun {
            outcome,
            opened: opened.into_inner(),
            spawned: spawned.into_inner(),
        }
    }

    /// Установленный экземпляр: конфигурация, журнал и исполняемый файл в `dst`.
    fn make_installed(
        dst: &Path,
        wal: &str,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        std::fs::create_dir_all(dst.join("data"))?;
        let mut cfg = AppConfig::default();
        cfg.server.data_dir = dst.join("data").display().to_string();
        cfg.server.port = 18123;
        cfg.save(&dst.join("openkkm.toml"))?;
        std::fs::write(
            dst.join("data")
                .join(openkkm_core::idempotency::WAL_FILE_NAME),
            wal,
        )?;
        std::fs::write(dst.join("openkkm-server.exe"), b"OLD-EXE")?;
        Ok(())
    }

    // Ревью (критично): скачанная копия останавливала работающий установленный экземпляр
    // по токену и при сбое продолжала работу из Загрузок со своим журналом. Теперь при
    // установленном экземпляре она только открывает его веб-панель или запускает его.
    #[test]
    fn installed_instance_detected_by_exe_config_or_data(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("openkkm-inst-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)?;
        assert!(!installed_instance_exists(&root)?);
        assert!(!installed_instance_exists(&root.join("нет"))?);
        for name in ["openkkm-server.exe", "openkkm.toml"] {
            std::fs::write(root.join(name), b"x")?;
            assert!(installed_instance_exists(&root)?, "{name}");
            std::fs::remove_file(root.join(name))?;
        }
        std::fs::create_dir(root.join("data"))?;
        assert!(installed_instance_exists(&root)?);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn downloaded_copy_focuses_running_installed_and_never_touches_it(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("SRC\n")?;
        make_installed(&dst, "A\nB\n")?;
        let run = run_hand_over(&config, &exe, &dst, Some("0.0.1"), true).await;
        assert_eq!(
            run.outcome,
            Ok(HandOver::Focused {
                url: "http://127.0.0.1:18123/".into(),
                update_hint: true
            })
        );
        assert_eq!(run.opened, vec!["http://127.0.0.1:18123/".to_string()]);
        assert!(run.spawned.is_empty());
        assert_eq!(std::fs::read(dst.join("openkkm-server.exe"))?, b"OLD-EXE");
        assert_eq!(wal_of(&dst.join("data"))?, "A\nB\n");

        let same = run_hand_over(&config, &exe, &dst, Some(env!("CARGO_PKG_VERSION")), true).await;
        assert!(matches!(
            same.outcome,
            Ok(HandOver::Focused {
                update_hint: false,
                ..
            })
        ));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn downloaded_copy_launches_installed_exe_not_itself(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("SRC\n")?;
        make_installed(&dst, "A\n")?;
        // Журнал установленного новее журнала рядом со скачанным файлом.
        std::fs::File::options()
            .write(true)
            .open(
                dst.join("data")
                    .join(openkkm_core::idempotency::WAL_FILE_NAME),
            )?
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))?;
        let target = dst.join("openkkm-server.exe");
        let run = run_hand_over(&config, &exe, &dst, None, true).await;
        assert_eq!(run.outcome, Ok(HandOver::Launched(target.clone())));
        assert_eq!(run.spawned, vec![target.clone()]);
        assert!(run.opened.is_empty());
        // Установленный файл не подменён, данные не тронуты.
        assert_eq!(std::fs::read(&target)?, b"OLD-EXE");
        assert_eq!(wal_of(&dst.join("data"))?, "A\n");

        // Запуск не удался — ошибка (скачанная копия не начинает работать сама).
        let failed = run_hand_over(&config, &exe, &dst, None, false).await;
        assert!(
            failed
                .outcome
                .as_ref()
                .is_err_and(|e| e.contains("не удалось запустить")),
            "{:?}",
            failed.outcome
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Конфигурация и данные установлены, исполняемого файла нет — скачанный файл
    /// копируется на его место и запускается именно установленный путь.
    #[tokio::test]
    async fn missing_installed_exe_is_restored_and_launched(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("SRC\n")?;
        make_installed(&dst, "A\n")?;
        std::fs::remove_file(dst.join("openkkm-server.exe"))?;
        std::fs::File::options()
            .write(true)
            .open(
                dst.join("data")
                    .join(openkkm_core::idempotency::WAL_FILE_NAME),
            )?
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))?;
        let target = dst.join("openkkm-server.exe");
        let run = run_hand_over(&config, &exe, &dst, None, true).await;
        assert_eq!(run.outcome, Ok(HandOver::Launched(target.clone())));
        assert_eq!(std::fs::read(&target)?, b"NEW-EXE");
        assert!(!dst.join("openkkm-server.exe.new").exists());
        assert_eq!(wal_of(&dst.join("data"))?, "A\n");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Прежние версии работали из Загрузок: журнал там новее — установленный экземпляр
    /// не запускается (потерял бы записи), скачанная копия завершается с инструкцией.
    #[tokio::test]
    async fn newer_downloaded_wal_refuses_to_launch_installed(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (root, exe, config, dst) = install_sandbox("SRC\nNEW\n")?;
        make_installed(&dst, "A\n")?;
        std::fs::File::options()
            .write(true)
            .open(
                dst.join("data")
                    .join(openkkm_core::idempotency::WAL_FILE_NAME),
            )?
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))?;
        let run = run_hand_over(&config, &exe, &dst, None, true).await;
        assert!(
            run.outcome.as_ref().is_err_and(|e| e.contains("новее")),
            "{:?}",
            run.outcome
        );
        assert!(run.spawned.is_empty());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    // Ревью: ошибка удаления openkkm.desktop игнорировалась — отключение автозапуска
    // сообщало об успехе, а файл оставался и запускал OpenKKM при входе.
    #[test]
    fn xdg_entry_removal_failure_is_an_error() -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        let root = std::env::temp_dir().join(format!("openkkm-xdg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)?;
        let entry = root.join("openkkm.desktop");
        // Файла нет — успех.
        remove_xdg_entry(&entry)?;
        std::fs::write(&entry, "[Desktop Entry]\n")?;
        remove_xdg_entry(&entry)?;
        assert!(!entry.exists());
        // Удалить не удаётся (на месте файла — непустой каталог) — ошибка.
        std::fs::create_dir_all(entry.join("x"))?;
        let err = remove_xdg_entry(&entry).err().map(|e| e.to_string());
        assert!(
            err.as_deref()
                .is_some_and(|e| e.contains("openkkm.desktop")),
            "{err:?}"
        );
        assert!(entry.exists());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    // Ревью 22 п.3: работающий установленный экземпляр, ответивший на /health позже 500 мс
    // (занят операцией), считался «не запущенным» — скачанная копия запускала установленный
    // файл, и тот мог штатно захватить порт. Проверка ждёт ответа до ~3 с с повторами.
    #[tokio::test]
    async fn slow_health_answer_still_counts_as_running(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
                    let body = r#"{"status":"ok","server":"OpenKKM","version":"9.9.9"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        let version = probe_running_version(port).await;
        server.abort();
        assert_eq!(
            version.as_deref(),
            Some("9.9.9"),
            "медленный ответ /health принят за «не запущен»"
        );
        Ok(())
    }

    // Ревью: проверка готовности первой установки всегда обращалась к 127.0.0.1 — при
    // bind_addr = ::1 или конкретном адресе установка заканчивалась ложной ошибкой.
    #[test]
    fn probe_host_follows_bind_addr() {
        for (bind, host) in [
            ("0.0.0.0", "127.0.0.1"),
            ("", "127.0.0.1"),
            ("127.0.0.1", "127.0.0.1"),
            ("192.168.1.10", "192.168.1.10"),
            ("::", "[::1]"),
            ("[::]", "[::1]"),
            ("::1", "[::1]"),
            ("[::1]", "[::1]"),
            ("fe80::1", "[fe80::1]"),
            ("localhost", "localhost"),
        ] {
            assert_eq!(local_probe_host(bind), host, "bind_addr = {bind:?}");
        }
    }

    #[tokio::test]
    async fn installed_ready_probe_uses_configured_address(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Конкретный адрес, на котором 127.0.0.1 не отвечает.
        let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let body = r#"{"status":"ok","server":"OpenKKM","version":"9.9.9"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        let ready = installed_ready_probe("127.0.0.2", port).await;
        server.abort();
        assert!(ready, "сервер на bind_addr = 127.0.0.2 не признан готовым");
        Ok(())
    }

    // Порт никем не слушается — проверка ограничена по времени (~3 с).
    #[tokio::test]
    async fn probe_of_free_port_is_bounded() -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let started = std::time::Instant::now();
        assert_eq!(probe_running_version(port).await, None);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        Ok(())
    }

    // Ревью 22 п.3: установленный файл запускается с запретом захвата порта.
    #[test]
    fn installed_instance_is_launched_without_port_takeover() {
        let cmd = installed_instance_command(
            Path::new("C:/OpenKKM/openkkm-server.exe"),
            Path::new("C:/OpenKKM"),
            &["run".to_string()],
        );
        let forbids = cmd.get_envs().any(|(k, v)| {
            k == std::ffi::OsStr::new(crate::service::NO_TAKEOVER_ENV)
                && v == Some(std::ffi::OsStr::new("1"))
        });
        assert!(
            forbids,
            "установленная копия запускается с правом захвата порта"
        );
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["run"]);
    }
}
