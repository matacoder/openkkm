//! Безопасная загрузка нативной библиотеки производителя в процесс OpenKKM.
//!
//! Загрузка по голому имени файла (`pilot_nt.dll`) или относительному пути заставляет ОС искать
//! библиотеку в каталоге приложения, текущем каталоге и `PATH` — туда может быть подложена
//! чужая DLL. Поэтому загружаются только абсолютные локальные пути (без UNC `\\server\share`,
//! `\\?\`, `\\.\` и без `..`), а на Windows — через `LoadLibraryExW` с
//! `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`, чтобы и зависимости
//! библиотеки искались только в её собственном каталоге и в `System32`.

#![allow(unsafe_code)]

use openkkm_core::{OpenKkmError, Result};
use std::path::Path;

fn rejected(path: &str, reason: &str) -> OpenKkmError {
    OpenKkmError::InvalidRequest(format!(
        "Путь к нативной библиотеке «{path}» отклонён: {reason}"
    ))
}

/// Проверка пути по правилам Windows (чисто строковая — тестируется на любой ОС).
pub fn check_windows_path(path: &str) -> Result<()> {
    let normalized = path.trim().replace('/', "\\");
    if normalized.starts_with('\\') {
        return Err(rejected(path, "сетевые (UNC) и аппаратные пути запрещены"));
    }
    let bytes = normalized.as_bytes();
    let has_drive =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    if !has_drive {
        return Err(rejected(
            path,
            "нужен абсолютный путь с буквой диска (голое имя файла и относительный путь запрещены)",
        ));
    }
    let rest = &normalized[3..];
    if rest.contains(':') {
        return Err(rejected(path, "альтернативные потоки NTFS запрещены"));
    }
    if rest.split('\\').any(|c| c == "..") {
        return Err(rejected(
            path,
            "переход в родительский каталог («..») запрещён",
        ));
    }
    Ok(())
}

/// Проверка пути по правилам Linux/Unix (чисто строковая — тестируется на любой ОС).
pub fn check_unix_path(path: &str) -> Result<()> {
    let path_t = path.trim();
    if !path_t.starts_with('/') {
        return Err(rejected(
            path,
            "нужен абсолютный путь (голое имя файла и относительный путь запрещены)",
        ));
    }
    if path_t.contains('\0') {
        return Err(rejected(path, "недопустимый символ NUL"));
    }
    if path_t.split('/').any(|c| c == "..") {
        return Err(rejected(
            path,
            "переход в родительский каталог («..») запрещён",
        ));
    }
    Ok(())
}

/// Проверка пути для текущей ОС.
pub fn check_library_path(path: &Path) -> Result<()> {
    let s = path.to_string_lossy();
    #[cfg(windows)]
    {
        check_windows_path(&s)
    }
    #[cfg(not(windows))]
    {
        check_unix_path(&s)
    }
}

/// Загружает DLL только по проверенному абсолютному пути; зависимости ищутся лишь в каталоге
/// самой библиотеки и в `System32`. Ошибка, если путь недопустим или загрузить не удалось.
#[cfg(windows)]
pub fn load_library_windows(path: &Path) -> Result<isize> {
    use windows_sys::Win32::System::LibraryLoader::{
        LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    check_library_path(path)?;
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .replace('/', "\\")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            0,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module == 0 {
        return Err(OpenKkmError::Transport {
            endpoint: path.display().to_string(),
            message: "LoadLibraryExW вернул NULL".to_string(),
        });
    }
    Ok(module)
}

/// `dlopen` только по проверенному абсолютному пути.
#[cfg(unix)]
pub fn load_library_unix(path: &Path, flags: std::ffi::c_int) -> Result<*mut std::ffi::c_void> {
    check_library_path(path)?;
    let c_path = std::ffi::CString::new(path.to_string_lossy().as_bytes()).map_err(|_| {
        OpenKkmError::InvalidRequest(format!(
            "Некорректный путь к нативной библиотеке: {}",
            path.display()
        ))
    })?;
    let handle = unsafe { libc::dlopen(c_path.as_ptr(), flags) };
    if handle.is_null() {
        return Err(OpenKkmError::Transport {
            endpoint: path.display().to_string(),
            message: "dlopen вернул NULL".to_string(),
        });
    }
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_rules_reject_bare_relative_and_unc() {
        for bad in [
            "fptr10.dll",
            "pilot_nt.dll",
            r"bin\fptr10.dll",
            r".\fptr10.dll",
            r"..\fptr10.dll",
            r"\\server\share\fptr10.dll",
            "//server/share/fptr10.dll",
            r"\\?\C:\Program Files\x.dll",
            r"\\.\pipe\x",
            r"\Windows\x.dll",
            r"C:fptr10.dll",
            r"C:\Program Files\..\Temp\fptr10.dll",
            r"C:\Program Files\x.dll:stream",
            "",
        ] {
            assert!(check_windows_path(bad).is_err(), "{bad}");
        }
        for good in [
            r"C:\Program Files\ATOL\Drivers10\KKT\bin\fptr10.dll",
            "C:/sc552/pilot_nt.dll",
        ] {
            assert!(check_windows_path(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn unix_rules_reject_bare_and_relative() {
        for bad in [
            "libfptr10.so",
            "lib/libfptr10.so",
            "./libfptr10.so",
            "/usr/lib/../../tmp/libfptr10.so",
            "",
        ] {
            assert!(check_unix_path(bad).is_err(), "{bad}");
        }
        assert!(check_unix_path("/usr/lib/libfptr10.so").is_ok());
    }

    #[test]
    fn current_os_rejects_bare_file_name_before_loading() {
        assert!(matches!(
            check_library_path(Path::new("fptr10.dll")),
            Err(OpenKkmError::InvalidRequest(_))
        ));
        assert!(check_library_path(Path::new("libfptr10.so")).is_err());
    }
}
