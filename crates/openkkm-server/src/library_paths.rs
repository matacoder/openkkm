//! Проверка путей к нативным библиотекам драйверов, которые OpenKKM загружает в свой процесс
//! (ДТО 10 АТОЛ `fptr10.dll` / `libfptr10.so`, Сбербанк UPOS `pilot_nt.dll` / `libpilot_nt.so`).
//!
//! Путь к библиотеке приходит из настроек устройства (Web UI / `POST /api/devices`), поэтому
//! произвольный путь означает выполнение произвольного кода. Разрешаются только:
//! * абсолютные локальные пути (без UNC `\\server\share`, `\\?\`, `\\.\`, без `..`);
//! * файл с ожидаемым именем (`fptr10.dll`, `pilot_nt.dll`, …) и расширением `.dll`/`.so`;
//! * расположение в каталогах, куда без прав администратора писать нельзя:
//!   Windows — `Program Files`, `Program Files (x86)`, `Windows\System32`, `Windows\SysWOW64`;
//!   Linux — `/usr/lib`, `/usr/local/lib`, `/opt`.
//!   Для Сбербанка дополнительно допускаются штатные каталоги установки UPOS
//!   (`C:\sc552`, `C:\Sberbank`, `C:\upos`), которые указывает документация банка.
//!
//! Если файл существует, проверка повторяется для канонического пути (защита от символических
//! ссылок и junction-точек, ведущих за пределы разрешённых каталогов).

use openkkm_core::{OpenKkmError, Result};

/// Вид нативной библиотеки драйвера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeLibraryKind {
    /// ДТО 10 АТОЛ: `fptr10.dll` / `libfptr10.so`.
    AtolFptr10,
    /// Сбербанк UPOS: `pilot_nt.dll` / `libpilot_nt.so`.
    SberbankPilotNt,
}

impl NativeLibraryKind {
    #[cfg(any(windows, test))]
    fn windows_file_names(self) -> &'static [&'static str] {
        match self {
            Self::AtolFptr10 => &["fptr10.dll"],
            Self::SberbankPilotNt => &["pilot_nt.dll"],
        }
    }

    #[cfg(any(not(windows), test))]
    fn unix_file_names(self) -> &'static [&'static str] {
        match self {
            Self::AtolFptr10 => &["libfptr10.so"],
            Self::SberbankPilotNt => &["libpilot_nt.so"],
        }
    }

    #[cfg(any(windows, test))]
    fn windows_vendor_roots(self) -> &'static [&'static str] {
        match self {
            Self::AtolFptr10 => &[],
            Self::SberbankPilotNt => &[r"C:\sc552", r"C:\Sberbank", r"C:\upos"],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::AtolFptr10 => "ДТО 10 АТОЛ (fptr10)",
            Self::SberbankPilotNt => "Сбербанк UPOS (pilot_nt)",
        }
    }
}

fn invalid(kind: NativeLibraryKind, reason: &str) -> OpenKkmError {
    OpenKkmError::InvalidRequest(format!(
        "Недопустимый путь к библиотеке {}: {reason}",
        kind.label()
    ))
}

/// Проверяет путь к нативной библиотеке драйвера. Пустой путь допустим (автопоиск).
pub fn validate_native_library_path(kind: NativeLibraryKind, path: &str) -> Result<()> {
    let path = path.trim();
    if path.is_empty() {
        return Ok(());
    }
    validate_for_current_os(kind, path)?;
    // Канонический путь (символические ссылки, junction, 8.3-имена) тоже должен быть разрешён.
    if let Ok(canonical) = std::fs::canonicalize(path) {
        let canonical = canonical.to_string_lossy().into_owned();
        #[cfg(windows)]
        let canonical = canonical
            .strip_prefix(r"\\?\")
            .map(str::to_string)
            .unwrap_or(canonical);
        validate_for_current_os(kind, &canonical)?;
    }
    Ok(())
}

/// Проверяет необязательный путь из настроек (`None` и пустая строка — автопоиск).
pub fn validate_optional_native_library_path(
    kind: NativeLibraryKind,
    path: Option<&str>,
) -> Result<()> {
    path.map_or(Ok(()), |p| validate_native_library_path(kind, p))
}

fn validate_for_current_os(kind: NativeLibraryKind, path: &str) -> Result<()> {
    #[cfg(windows)]
    {
        validate_windows_path(kind, path, &windows_trusted_roots())
    }
    #[cfg(not(windows))]
    {
        validate_unix_path(kind, path)
    }
}

#[cfg(any(windows, test))]
fn windows_trusted_roots() -> Vec<String> {
    let mut roots = Vec::new();
    for (var, fallback) in [
        ("ProgramFiles", r"C:\Program Files"),
        ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
        ("ProgramW6432", r"C:\Program Files"),
    ] {
        roots.push(fallback.to_string());
        if let Ok(v) = std::env::var(var) {
            roots.push(v);
        }
    }
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    for sys in [&system_root, r"C:\Windows"] {
        roots.push(format!(r"{sys}\System32"));
        roots.push(format!(r"{sys}\SysWOW64"));
    }
    roots
}

#[cfg(any(windows, test))]
/// Проверка по правилам Windows (чисто строковая — тестируется на любой ОС).
pub(crate) fn validate_windows_path(
    kind: NativeLibraryKind,
    path: &str,
    trusted_roots: &[String],
) -> Result<()> {
    let normalized = path.replace('/', "\\");
    if normalized.starts_with("\\\\") || normalized.starts_with('\\') {
        return Err(invalid(kind, "сетевые (UNC) и аппаратные пути запрещены"));
    }
    let bytes = normalized.as_bytes();
    let has_drive =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    if !has_drive {
        return Err(invalid(
            kind,
            "нужен абсолютный путь с буквой диска, например C:\\Program Files\\…",
        ));
    }
    let rest = &normalized[3..];
    if rest.contains(':') {
        return Err(invalid(kind, "альтернативные потоки NTFS запрещены"));
    }
    let components: Vec<&str> = rest.split('\\').collect();
    for c in &components {
        if c.is_empty() || *c == "." || *c == ".." {
            return Err(invalid(
                kind,
                "относительные сегменты пути (. и ..) запрещены",
            ));
        }
        if c.ends_with('.') || c.ends_with(' ') {
            return Err(invalid(
                kind,
                "имена с точкой или пробелом в конце запрещены",
            ));
        }
        if c.contains(['*', '?', '"', '<', '>', '|']) {
            return Err(invalid(kind, "недопустимые символы в пути"));
        }
    }
    let file_name = components.last().copied().unwrap_or_default();
    if !kind
        .windows_file_names()
        .iter()
        .any(|n| n.eq_ignore_ascii_case(file_name))
    {
        return Err(invalid(
            kind,
            &format!("ожидается файл {}", kind.windows_file_names().join(" или ")),
        ));
    }
    let lower = normalized.to_ascii_lowercase();
    let under = |root: &str| {
        let root = root.trim_end_matches(['\\', '/']).replace('/', "\\");
        let root = root.to_ascii_lowercase();
        !root.is_empty() && lower.starts_with(&format!("{root}\\"))
    };
    let trusted = trusted_roots.iter().any(|r| under(r))
        || kind.windows_vendor_roots().iter().any(|r| under(r));
    if !trusted {
        return Err(invalid(
            kind,
            "библиотека должна находиться в Program Files, Program Files (x86) или системном каталоге Windows",
        ));
    }
    Ok(())
}

#[cfg(any(not(windows), test))]
/// Проверка по правилам Linux/Unix (чисто строковая — тестируется на любой ОС).
pub(crate) fn validate_unix_path(kind: NativeLibraryKind, path: &str) -> Result<()> {
    if !path.starts_with('/') || path.starts_with("//") {
        return Err(invalid(kind, "нужен абсолютный локальный путь"));
    }
    let components: Vec<&str> = path[1..].split('/').collect();
    if components
        .iter()
        .any(|c| c.is_empty() || *c == "." || *c == "..")
    {
        return Err(invalid(
            kind,
            "относительные сегменты пути (. и ..) запрещены",
        ));
    }
    let file_name = components.last().copied().unwrap_or_default();
    if !kind.unix_file_names().contains(&file_name) {
        return Err(invalid(
            kind,
            &format!("ожидается файл {}", kind.unix_file_names().join(" или ")),
        ));
    }
    const ROOTS: [&str; 4] = ["/usr/lib/", "/usr/lib64/", "/usr/local/lib/", "/opt/"];
    if !ROOTS.iter().any(|r| path.starts_with(r)) {
        return Err(invalid(
            kind,
            "библиотека должна находиться в /usr/lib, /usr/local/lib или /opt",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use NativeLibraryKind::{AtolFptr10, SberbankPilotNt};

    fn roots() -> Vec<String> {
        vec![
            r"C:\Program Files".to_string(),
            r"C:\Program Files (x86)".to_string(),
            r"C:\Windows\System32".to_string(),
            r"C:\Windows\SysWOW64".to_string(),
        ]
    }

    #[test]
    fn windows_accepts_standard_vendor_installations() {
        for p in [
            r"C:\Program Files\ATOL\Drivers10\KKT\bin\fptr10.dll",
            r"C:\Program Files (x86)\ATOL\Drivers10\KKT\bin\FPTR10.DLL",
            r"c:/program files/ATOL/Drivers10/KKT/bin/fptr10.dll",
            r"C:\Windows\System32\fptr10.dll",
        ] {
            assert!(
                validate_windows_path(AtolFptr10, p, &roots()).is_ok(),
                "{p}"
            );
        }
        for p in [
            r"C:\sc552\pilot_nt.dll",
            r"C:\Program Files\Sberbank\UPOS\pilot_nt.dll",
            r"C:\upos\pilot_nt.dll",
        ] {
            assert!(
                validate_windows_path(SberbankPilotNt, p, &roots()).is_ok(),
                "{p}"
            );
        }
    }

    #[test]
    fn windows_rejects_unc_relative_and_user_paths() {
        for p in [
            r"\\attacker\share\fptr10.dll",
            r"//attacker/share/fptr10.dll",
            r"\\?\C:\Program Files\ATOL\fptr10.dll",
            r"\\.\pipe\fptr10.dll",
            r"\Program Files\ATOL\fptr10.dll",
            "fptr10.dll",
            r"..\fptr10.dll",
            r"C:fptr10.dll",
            r"C:\Users\kassa\Downloads\fptr10.dll",
            r"C:\Program Files\..\Users\kassa\fptr10.dll",
            r"C:\Program Files Evil\fptr10.dll",
            r"C:\Program Files\ATOL\fptr10.dll:evil",
            r"C:\Program Files\ATOL\fptr10.dll.",
            r"C:\Program Files\ATOL\evil.dll",
            r"C:\Program Files\ATOL\fptr10.exe",
            r"C:\Windows\Temp\fptr10.dll",
            // Каталоги UPOS разрешены только для библиотеки Сбербанка.
            r"C:\sc552\fptr10.dll",
        ] {
            assert!(
                validate_windows_path(AtolFptr10, p, &roots()).is_err(),
                "{p}"
            );
        }
        assert!(
            validate_windows_path(SberbankPilotNt, r"C:\sc552evil\pilot_nt.dll", &roots()).is_err()
        );
        assert!(
            validate_windows_path(SberbankPilotNt, r"D:\share\pilot_nt.dll", &roots()).is_err()
        );
    }

    #[test]
    fn unix_rules() {
        for p in [
            "/usr/lib/libfptr10.so",
            "/usr/local/lib/libfptr10.so",
            "/opt/atol/lib/libfptr10.so",
        ] {
            assert!(validate_unix_path(AtolFptr10, p).is_ok(), "{p}");
        }
        assert!(validate_unix_path(SberbankPilotNt, "/opt/sberbank/libpilot_nt.so").is_ok());
        for p in [
            "libfptr10.so",
            "./libfptr10.so",
            "/home/kassa/libfptr10.so",
            "/tmp/libfptr10.so",
            "/opt/../tmp/libfptr10.so",
            "//server/share/libfptr10.so",
            "/usr/lib/evil.so",
            "/usr/libx/libfptr10.so",
        ] {
            assert!(validate_unix_path(AtolFptr10, p).is_err(), "{p}");
        }
    }

    #[test]
    fn empty_path_means_autodetect() {
        assert!(validate_native_library_path(AtolFptr10, "  ").is_ok());
        assert!(validate_optional_native_library_path(SberbankPilotNt, None).is_ok());
        assert!(validate_optional_native_library_path(
            SberbankPilotNt,
            Some(r"\\evil\x\pilot_nt.dll")
        )
        .is_err());
    }

    #[test]
    fn current_os_rejects_temp_dir_library() {
        let dir = std::env::temp_dir().join(format!("openkkm_lib_{}", uuid::Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&dir);
        let name = if cfg!(windows) {
            "fptr10.dll"
        } else {
            "libfptr10.so"
        };
        let file = dir.join(name);
        let _ = std::fs::write(&file, b"MZ");
        assert!(validate_native_library_path(AtolFptr10, &file.to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_default_roots_cover_program_files() {
        let r = windows_trusted_roots();
        assert!(r.iter().any(|x| x == r"C:\Program Files"));
        assert!(r.iter().any(|x| x == r"C:\Program Files (x86)"));
    }
}
