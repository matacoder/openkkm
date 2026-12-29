//! Dynamic runtime loader for ATOL Driver v10 (`fptr10.dll` / `libfptr10.so`).
//!
//! This module loads the vendor C library dynamically at runtime when present on the host OS,
//! isolating all FFI calls behind a single per-device actor with strict timeouts and automatic
//! handle teardown on failure. If the library is absent, OpenKKM falls back cleanly to the
//! pure-Rust transport protocol without failing to start.

#![allow(unsafe_code)]

use crate::marking_diag;
use openkkm_core::reboot::MANUAL_REBOOT_STEPS;
use openkkm_core::{OpenKkmError, Result, TransportConfig};
use serde_json::Value;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Arc;

pub const LIBFPTR_PARAM_JSON_DATA: i32 = 65645;
pub const LIBFPTR_PORT_COM: &str = "0";
pub const LIBFPTR_PORT_USB: &str = "1";
pub const LIBFPTR_PORT_TCPIP: &str = "2";
pub const LIBFPTR_MODEL_ATOL_AUTO: &str = "500";
/// `LIBFPTR_PARAM_RECEIPT_TYPE` (libfptr10.h, `enum libfptr_param`): тип открытого чека.
pub const LIBFPTR_PARAM_RECEIPT_TYPE: i32 = 65545;
/// `LIBFPTR_PARAM_DATA_TYPE` (libfptr10.h): тип запрашиваемых данных `libfptr_query_data`.
pub const LIBFPTR_PARAM_DATA_TYPE: i32 = 65587;
/// `LIBFPTR_DT_STATUS` (libfptr10.h, `enum libfptr_kkt_data_type`): общая информация и статус ККТ.
pub const LIBFPTR_DT_STATUS: u32 = 0;
/// `LIBFPTR_RT_CLOSED` (libfptr10.h, `enum libfptr_receipt_type`): чек закрыт.
pub const LIBFPTR_RT_CLOSED: u32 = 0;
/// `LIBFPTR_ERROR_NO_CONNECTION` (libfptr10.h, `enum libfptr_error`): нет связи с ККТ.
pub const LIBFPTR_ERROR_NO_CONNECTION: i32 = 2;
/// `LIBFPTR_ERROR_CONNECTION_DISABLED` (libfptr10.h, `enum libfptr_error`): соединение не
/// установлено.
pub const LIBFPTR_ERROR_CONNECTION_DISABLED: i32 = 1;
/// `LIBFPTR_ERROR_PORT_BUSY` (libfptr10.h, `enum libfptr_error`): порт занят.
pub const LIBFPTR_ERROR_PORT_BUSY: i32 = 3;
/// `LIBFPTR_ERROR_PORT_NOT_AVAILABLE` (libfptr10.h, `enum libfptr_error`): порт недоступен.
pub const LIBFPTR_ERROR_PORT_NOT_AVAILABLE: i32 = 4;

/// Код ошибки ДТО 10 — сбой связи с ККТ (соединение не установлено, нет связи, порт занят
/// или недоступен), а не ответ ККТ.
pub fn is_link_error_code(code: i32) -> bool {
    matches!(
        code,
        LIBFPTR_ERROR_CONNECTION_DISABLED
            | LIBFPTR_ERROR_NO_CONNECTION
            | LIBFPTR_ERROR_PORT_BUSY
            | LIBFPTR_ERROR_PORT_NOT_AVAILABLE
    )
}

#[cfg(windows)]
type WChar = u16;
#[cfg(unix)]
type WChar = i32;

type FnCreate = unsafe extern "C" fn(*mut *mut c_void) -> i32;
type FnDestroy = unsafe extern "C" fn(*mut *mut c_void);
type FnSetSingleSetting = unsafe extern "C" fn(*mut c_void, *const WChar, *const WChar);
type FnApplySingleSettings = unsafe extern "C" fn(*mut c_void) -> i32;
type FnOpen = unsafe extern "C" fn(*mut c_void) -> i32;
type FnClose = unsafe extern "C" fn(*mut c_void) -> i32;
type FnIsOpened = unsafe extern "C" fn(*mut c_void) -> i32;
type FnSetParamStr = unsafe extern "C" fn(*mut c_void, i32, *const WChar);
type FnProcessJson = unsafe extern "C" fn(*mut c_void) -> i32;
type FnGetParamStr = unsafe extern "C" fn(*mut c_void, i32, *mut WChar, i32) -> i32;
type FnErrorCode = unsafe extern "C" fn(*mut c_void) -> i32;
type FnErrorDescription = unsafe extern "C" fn(*mut c_void, *mut WChar, i32) -> i32;
/// `int libfptr_device_reboot(libfptr_handle)`, `int libfptr_query_data(libfptr_handle)`.
type FnHandleCall = unsafe extern "C" fn(*mut c_void) -> i32;
type FnSetParamInt = unsafe extern "C" fn(*mut c_void, i32, u32);
type FnGetParamInt = unsafe extern "C" fn(*mut c_void, i32) -> u32;

fn to_wide_nul(s: &str) -> Vec<WChar> {
    #[cfg(windows)]
    {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    #[cfg(unix)]
    {
        s.chars()
            .map(|c| c as WChar)
            .chain(std::iter::once(0))
            .collect()
    }
}

fn from_wide_slice(buf: &[WChar]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    #[cfg(windows)]
    {
        String::from_utf16_lossy(&buf[..end])
    }
    #[cfg(unix)]
    {
        buf[..end]
            .iter()
            .filter_map(|&c| char::from_u32(c as u32))
            .collect()
    }
}

struct DynLib {
    #[cfg(windows)]
    module: windows_sys::Win32::Foundation::HMODULE,
    #[cfg(unix)]
    module: *mut c_void,
    create: FnCreate,
    destroy: FnDestroy,
    set_single_setting: FnSetSingleSetting,
    apply_single_settings: FnApplySingleSettings,
    open: FnOpen,
    close: FnClose,
    is_opened: FnIsOpened,
    set_param_str: FnSetParamStr,
    process_json: FnProcessJson,
    get_param_str: FnGetParamStr,
    error_code: FnErrorCode,
    error_description: FnErrorDescription,
    /// Необязательные символы: в старых версиях ДТО 10 их может не быть — библиотека всё
    /// равно загружается, а команда, которой символ нужен, отклоняется с понятной ошибкой.
    device_reboot: Option<FnHandleCall>,
    query_data: Option<FnHandleCall>,
    set_param_int: Option<FnSetParamInt>,
    get_param_int: Option<FnGetParamInt>,
}

unsafe impl Send for DynLib {}
unsafe impl Sync for DynLib {}

impl Drop for DynLib {
    fn drop(&mut self) {
        unsafe {
            #[cfg(windows)]
            {
                if self.module != 0 {
                    windows_sys::Win32::Foundation::FreeLibrary(self.module);
                }
            }
            #[cfg(unix)]
            {
                if !self.module.is_null() {
                    libc::dlclose(self.module);
                }
            }
        }
    }
}

/// Diagnostic information about installed ATOL Driver v10 (`fptr10.dll` / `libfptr10.so`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AtolDriverInfo {
    pub installed: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    pub arch: String,
    pub wrong_arch_detected: bool,
    pub note: String,
}

/// Probe the host OS for an installed ATOL Driver v10 library and read its exact version string.
pub fn probe_driver_info(custom_path: Option<&str>) -> AtolDriverInfo {
    let arch = std::env::consts::ARCH.to_string();
    let candidates = candidate_library_paths(custom_path);
    let mut existing_but_unloadable: Option<PathBuf> = None;

    for path in candidates {
        if let Some((ver, resolved)) = probe_single_library(&path) {
            return AtolDriverInfo {
                installed: true,
                version: ver,
                path: Some(resolved),
                arch,
                wrong_arch_detected: false,
                note: "Драйвер ККТ АТОЛ (ДТО 10) обнаружен и готов к работе по USB Auto и COM."
                    .to_string(),
            };
        }
        if path.exists() && existing_but_unloadable.is_none() {
            existing_but_unloadable = Some(path);
        }
    }

    if let Some(p) = existing_but_unloadable {
        return AtolDriverInfo {
            installed: false,
            version: None,
            path: Some(p.display().to_string()),
            arch,
            wrong_arch_detected: true,
            note: "Файл fptr10.dll найден, но его разрядность не совпадает с OpenKKM (скорее всего установлена 32-битная версия ДТО 10). Установите 64-битный ДТО 10 (x64) с fs.atol.ru.".to_string(),
        };
    }

    AtolDriverInfo {
        installed: false,
        version: None,
        path: None,
        arch,
        wrong_arch_detected: false,
        note: "Библиотека fptr10.dll / libfptr10.so не найдена. OpenKKM может работать через встроенный Rust-драйвер по COM/TCP, но для надёжного USB Auto подключения АТОЛ 55Ф/22Ф/30Ф рекомендуется установить ДТО 10 (x64).".to_string(),
    }
}

#[cfg(windows)]
fn probe_single_library(path: &std::path::Path) -> Option<(Option<String>, String)> {
    use std::ffi::{c_char, CStr};
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetProcAddress};

    type FnGetVersionString = unsafe extern "C" fn() -> *const c_char;

    let module = crate::native_path::load_library_windows(path).ok()?;

    let mut path_buf = vec![0u16; 512];
    let len = unsafe { GetModuleFileNameW(module, path_buf.as_mut_ptr(), path_buf.len() as u32) };
    let resolved = if len > 0 {
        String::from_utf16_lossy(&path_buf[..len as usize])
    } else {
        path.display().to_string()
    };

    let version = unsafe {
        GetProcAddress(module, c"libfptr_get_version_string".as_ptr().cast()).and_then(|f| {
            let func =
                std::mem::transmute::<unsafe extern "system" fn() -> isize, FnGetVersionString>(f);
            let ptr = func();
            if ptr.is_null() {
                None
            } else {
                Some(CStr::from_ptr(ptr).to_string_lossy().trim().to_string())
            }
        })
    };

    unsafe {
        windows_sys::Win32::Foundation::FreeLibrary(module);
    }
    Some((version.filter(|v| !v.is_empty()), resolved))
}

#[cfg(unix)]
fn probe_single_library(path: &std::path::Path) -> Option<(Option<String>, String)> {
    use std::ffi::{c_char, CStr};

    type FnGetVersionString = unsafe extern "C" fn() -> *const c_char;

    let module = crate::native_path::load_library_unix(path, libc::RTLD_LAZY).ok()?;

    let version = unsafe {
        let sym = libc::dlsym(module, c"libfptr_get_version_string".as_ptr());
        if sym.is_null() {
            None
        } else {
            let func = std::mem::transmute::<*mut c_void, FnGetVersionString>(sym);
            let ptr = func();
            if ptr.is_null() {
                None
            } else {
                Some(CStr::from_ptr(ptr).to_string_lossy().trim().to_string())
            }
        }
    };

    unsafe {
        libc::dlclose(module);
    }
    Some((
        version.filter(|v| !v.is_empty()),
        path.display().to_string(),
    ))
}

/// Штатные каталоги установки ДТО 10 (автопоиск): только абсолютные пути в каталогах,
/// куда без прав администратора писать нельзя. Голое имя файла, каталог приложения,
/// текущий каталог и `PATH` не используются (защита от подмены DLL).
#[cfg(windows)]
pub const AUTO_LIBRARY_PATHS: &[&str] = &[
    r"C:\Program Files\ATOL\Drivers10\KKT\bin\fptr10.dll",
    r"C:\Program Files (x86)\ATOL\Drivers10\KKT\bin\fptr10.dll",
];
/// Штатные каталоги установки ДТО 10 (автопоиск): только `/usr/lib`, `/usr/local/lib`, `/opt`.
#[cfg(not(windows))]
pub const AUTO_LIBRARY_PATHS: &[&str] = &["/usr/lib/libfptr10.so", "/usr/local/lib/libfptr10.so"];

/// Candidate paths searched when locating ATOL Driver v10 on the host OS.
///
/// Путь из настроек и `OPENKKM_FPTR10_PATH` берутся как есть, но перед загрузкой проходят
/// [`crate::native_path::check_library_path`] (абсолютный локальный путь, без UNC и `..`).
pub fn candidate_library_paths(custom_path: Option<&str>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = custom_path.filter(|s| !s.trim().is_empty()) {
        paths.push(PathBuf::from(p.trim()));
    }
    if let Ok(env_p) = std::env::var("OPENKKM_FPTR10_PATH") {
        if !env_p.trim().is_empty() {
            paths.push(PathBuf::from(env_p.trim()));
        }
    }
    paths.extend(AUTO_LIBRARY_PATHS.iter().map(PathBuf::from));
    paths
}

impl DynLib {
    fn load_any(custom_path: Option<&str>) -> Option<Arc<Self>> {
        for path in candidate_library_paths(custom_path) {
            if let Ok(lib) = Self::load_path(&path) {
                tracing::info!(library = %path.display(), "Loaded ATOL DTO10 library dynamically");
                return Some(Arc::new(lib));
            }
        }
        None
    }

    #[cfg(windows)]
    fn load_path(path: &std::path::Path) -> Result<Self> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
        let module = crate::native_path::load_library_windows(path)?;
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let ptr = unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr()) };
                match ptr {
                    Some(f) => unsafe {
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(f)
                    },
                    None => {
                        unsafe { windows_sys::Win32::Foundation::FreeLibrary(module) };
                        return Err(OpenKkmError::Protocol {
                            protocol: "ATOL-DTO10".to_string(),
                            message: format!("Отсутствует символ {} в fptr10.dll", $name),
                        });
                    }
                }
            }};
        }
        macro_rules! opt_sym {
            ($name:literal, $ty:ty) => {{
                let ptr = unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr()) };
                ptr.map(|f| unsafe {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(f)
                })
            }};
        }
        Ok(Self {
            module,
            create: sym!("libfptr_create", FnCreate),
            destroy: sym!("libfptr_destroy", FnDestroy),
            set_single_setting: sym!("libfptr_set_single_setting", FnSetSingleSetting),
            apply_single_settings: sym!("libfptr_apply_single_settings", FnApplySingleSettings),
            open: sym!("libfptr_open", FnOpen),
            close: sym!("libfptr_close", FnClose),
            is_opened: sym!("libfptr_is_opened", FnIsOpened),
            set_param_str: sym!("libfptr_set_param_str", FnSetParamStr),
            process_json: sym!("libfptr_process_json", FnProcessJson),
            get_param_str: sym!("libfptr_get_param_str", FnGetParamStr),
            error_code: sym!("libfptr_error_code", FnErrorCode),
            error_description: sym!("libfptr_error_description", FnErrorDescription),
            device_reboot: opt_sym!("libfptr_device_reboot", FnHandleCall),
            query_data: opt_sym!("libfptr_query_data", FnHandleCall),
            set_param_int: opt_sym!("libfptr_set_param_int", FnSetParamInt),
            get_param_int: opt_sym!("libfptr_get_param_int", FnGetParamInt),
        })
    }

    #[cfg(unix)]
    fn load_path(path: &std::path::Path) -> Result<Self> {
        let module = crate::native_path::load_library_unix(path, libc::RTLD_LAZY)?;
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let ptr = unsafe { libc::dlsym(module, concat!($name, "\0").as_ptr().cast()) };
                if ptr.is_null() {
                    unsafe { libc::dlclose(module) };
                    return Err(OpenKkmError::Protocol {
                        protocol: "ATOL-DTO10".to_string(),
                        message: format!("Отсутствует символ {} в libfptr10.so", $name),
                    });
                }
                unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) }
            }};
        }
        macro_rules! opt_sym {
            ($name:literal, $ty:ty) => {{
                let ptr = unsafe { libc::dlsym(module, concat!($name, "\0").as_ptr().cast()) };
                if ptr.is_null() {
                    None
                } else {
                    Some(unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) })
                }
            }};
        }
        Ok(Self {
            module,
            create: sym!("libfptr_create", FnCreate),
            destroy: sym!("libfptr_destroy", FnDestroy),
            set_single_setting: sym!("libfptr_set_single_setting", FnSetSingleSetting),
            apply_single_settings: sym!("libfptr_apply_single_settings", FnApplySingleSettings),
            open: sym!("libfptr_open", FnOpen),
            close: sym!("libfptr_close", FnClose),
            is_opened: sym!("libfptr_is_opened", FnIsOpened),
            set_param_str: sym!("libfptr_set_param_str", FnSetParamStr),
            process_json: sym!("libfptr_process_json", FnProcessJson),
            get_param_str: sym!("libfptr_get_param_str", FnGetParamStr),
            error_code: sym!("libfptr_error_code", FnErrorCode),
            error_description: sym!("libfptr_error_description", FnErrorDescription),
            device_reboot: opt_sym!("libfptr_device_reboot", FnHandleCall),
            query_data: opt_sym!("libfptr_query_data", FnHandleCall),
            set_param_int: opt_sym!("libfptr_set_param_int", FnSetParamInt),
            get_param_int: opt_sym!("libfptr_get_param_int", FnGetParamInt),
        })
    }
}

/// Safe wrapper around an ATOL DTO10 driver handle with RAII cleanup.
pub struct AtolDto10Session {
    lib: Arc<DynLib>,
    handle: *mut c_void,
    transport_cfg: TransportConfig,
}

unsafe impl Send for AtolDto10Session {}

impl Drop for AtolDto10Session {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                (self.lib.close)(self.handle);
                (self.lib.destroy)(&mut self.handle);
            }
        }
    }
}

impl AtolDto10Session {
    /// Attempt to open an ATOL DTO10 session if `fptr10.dll` / `libfptr10.so` is installed.
    pub fn try_create(
        transport_cfg: TransportConfig,
        custom_lib_path: Option<&str>,
    ) -> Option<Self> {
        let lib = DynLib::load_any(custom_lib_path)?;
        let mut handle: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { (lib.create)(&mut handle) };
        if rc != 0 || handle.is_null() {
            tracing::warn!(rc, "libfptr_create failed");
            return None;
        }
        let session = Self {
            lib,
            handle,
            transport_cfg,
        };
        session.configure_settings();
        Some(session)
    }

    fn set_setting(&self, key: &str, value: &str) {
        let k = to_wide_nul(key);
        let v = to_wide_nul(value);
        unsafe {
            (self.lib.set_single_setting)(self.handle, k.as_ptr(), v.as_ptr());
        }
    }

    fn configure_settings(&self) {
        self.set_setting("Model", LIBFPTR_MODEL_ATOL_AUTO);
        match &self.transport_cfg {
            TransportConfig::UsbAuto => {
                self.set_setting("Port", LIBFPTR_PORT_USB);
            }
            TransportConfig::Serial {
                port, baud_rate, ..
            } => {
                self.set_setting("Port", LIBFPTR_PORT_COM);
                self.set_setting("ComFile", port);
                self.set_setting("BaudRate", &baud_rate.to_string());
            }
            TransportConfig::Tcp { host, port, .. } => {
                self.set_setting("Port", LIBFPTR_PORT_TCPIP);
                self.set_setting("IPAddress", host);
                self.set_setting("IPPort", &port.to_string());
            }
            TransportConfig::Http { .. }
            | TransportConfig::DualConnectorDll { .. }
            | TransportConfig::Virtual => {}
        }
        unsafe {
            (self.lib.apply_single_settings)(self.handle);
        }
    }

    fn last_error(&self) -> (i32, String) {
        let code = unsafe { (self.lib.error_code)(self.handle) };
        let mut buf = vec![0 as WChar; 512];
        let needed = unsafe {
            (self.lib.error_description)(self.handle, buf.as_mut_ptr(), buf.len() as i32)
        };
        if let Ok(req_len) = usize::try_from(needed) {
            if req_len > buf.len() && req_len <= 16 * 1024 * 1024 {
                buf.resize(req_len + 1, 0 as WChar);
                unsafe {
                    (self.lib.error_description)(self.handle, buf.as_mut_ptr(), buf.len() as i32);
                }
            }
        }
        (code, from_wide_slice(&buf))
    }

    pub fn ensure_open(&self) -> Result<()> {
        let opened = unsafe { (self.lib.is_opened)(self.handle) };
        if opened != 0 {
            return Ok(());
        }
        let rc = unsafe { (self.lib.open)(self.handle) };
        if rc != 0 {
            let (code, desc) = self.last_error();
            return Err(OpenKkmError::Transport {
                endpoint: format!("{:?}", self.transport_cfg),
                message: format!("Не удалось открыть АТОЛ DTO10 (код {code}): {desc}"),
            });
        }
        Ok(())
    }

    /// Открыто ли соединение сессии с ККТ.
    pub fn is_opened(&self) -> bool {
        unsafe { (self.lib.is_opened)(self.handle) != 0 }
    }

    pub fn close(&self) {
        unsafe {
            (self.lib.close)(self.handle);
        }
    }

    /// Тип открытого чека (`LIBFPTR_PARAM_RECEIPT_TYPE`) из запроса статуса ККТ
    /// `libfptr_query_data` с `LIBFPTR_DT_STATUS`; `LIBFPTR_RT_CLOSED` (0) — чек закрыт.
    pub fn open_receipt_type(&self) -> Result<u32> {
        let (Some(set_int), Some(query), Some(get_int)) = (
            self.lib.set_param_int,
            self.lib.query_data,
            self.lib.get_param_int,
        ) else {
            return Err(missing_symbol(
                "libfptr_query_data / libfptr_set_param_int / libfptr_get_param_int",
            ));
        };
        self.ensure_open()?;
        let rc = unsafe {
            set_int(self.handle, LIBFPTR_PARAM_DATA_TYPE, LIBFPTR_DT_STATUS);
            query(self.handle)
        };
        if rc != 0 {
            let (code, desc) = self.last_error();
            return Err(OpenKkmError::FiscalDevice {
                code,
                message: format!("АТОЛ: не удалось запросить статус ККТ: {desc}"),
            });
        }
        Ok(unsafe { get_int(self.handle, LIBFPTR_PARAM_RECEIPT_TYPE) })
    }

    /// Перезагрузка ККТ методом `libfptr_device_reboot` (C API ДТО 10).
    pub fn device_reboot(&self) -> Result<()> {
        let Some(reboot) = self.lib.device_reboot else {
            return Err(missing_symbol("libfptr_device_reboot"));
        };
        self.ensure_open()?;
        let rc = unsafe { reboot(self.handle) };
        if rc != 0 {
            let (code, desc) = self.last_error();
            return Err(OpenKkmError::FiscalDevice {
                code,
                message: if desc.is_empty() {
                    format!("АТОЛ: ошибка перезагрузки ККТ, код {rc}")
                } else {
                    desc
                },
            });
        }
        Ok(())
    }

    pub fn process_json(&self, task: &Value) -> Result<Value> {
        self.ensure_open()?;
        let json_str = serde_json::to_string(task).map_err(|e| {
            OpenKkmError::Internal(format!("Ошибка сериализации JSON-задания АТОЛ: {e}"))
        })?;
        let wide = to_wide_nul(&json_str);
        unsafe {
            (self.lib.set_param_str)(self.handle, LIBFPTR_PARAM_JSON_DATA, wide.as_ptr());
        }
        let rc = unsafe { (self.lib.process_json)(self.handle) };

        let mut buf = vec![0 as WChar; 8192];
        let needed = unsafe {
            (self.lib.get_param_str)(
                self.handle,
                LIBFPTR_PARAM_JSON_DATA,
                buf.as_mut_ptr(),
                buf.len() as i32,
            )
        };
        if let Ok(req_len) = usize::try_from(needed) {
            if req_len > buf.len() && req_len <= 16 * 1024 * 1024 {
                buf.resize(req_len + 1, 0 as WChar);
                unsafe {
                    (self.lib.get_param_str)(
                        self.handle,
                        LIBFPTR_PARAM_JSON_DATA,
                        buf.as_mut_ptr(),
                        buf.len() as i32,
                    );
                }
            }
        }
        let resp_str = from_wide_slice(&buf);

        if rc != 0 {
            let (code, desc) = self.last_error();
            return Err(marking_diag::explain(OpenKkmError::FiscalDevice {
                code,
                message: if desc.is_empty() {
                    format!("Ошибка АТОЛ DTO10, код {rc}")
                } else {
                    desc
                },
            }));
        }

        parse_dll_response(&resp_str)
    }
}

/// В установленной версии ДТО 10 нет символа `name`.
fn missing_symbol(name: &str) -> OpenKkmError {
    OpenKkmError::UnsupportedCommand(format!(
        "АТОЛ: установленная версия драйвера ККТ v10 (ДТО 10) не содержит {name} — перезагрузка \
         ККТ не выполнялась. Обновите ДТО 10 с fs.atol.ru или перезагрузите ККТ вручную. {MANUAL_REBOOT_STEPS}"
    ))
}

/// Разбор JSON-ответа `processJson` при rc == 0.
///
/// Пустой ответ возвращается как пустой объект без каких-либо «синтетических»
/// признаков успеха: для фискальных заданий отсутствие реквизитов проверяется
/// драйвером единообразно для DTO10 и прямого протокола (см. `Atol5Driver::run_json_task`).
pub(crate) fn parse_dll_response(resp_str: &str) -> Result<Value> {
    if resp_str.trim().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    let response: Value = serde_json::from_str(resp_str).map_err(|e| OpenKkmError::Protocol {
        protocol: "ATOL-DTO10".to_string(),
        message: format!("Невалидный JSON от fptr10: {e}"),
    })?;
    if let Some(code) = response
        .get("errorCode")
        .and_then(Value::as_i64)
        .filter(|code| *code != 0)
    {
        return Err(marking_diag::explain(OpenKkmError::FiscalDevice {
            code: code as i32,
            message: response
                .get("errorDescription")
                .and_then(Value::as_str)
                .unwrap_or("Ошибка задания АТОЛ DTO10")
                .to_owned(),
        }));
    }
    Ok(response)
}

/// Quick check whether ATOL DTO10 is installed and can auto-connect to a USB ATOL KKT.
pub fn probe_usb_atol_dto10(custom_lib_path: Option<&str>) -> Option<Value> {
    let session = AtolDto10Session::try_create(TransportConfig::UsbAuto, custom_lib_path)?;
    let info = session
        .process_json(&serde_json::json!({ "type": "getDeviceInfo" }))
        .ok()?;
    session.close();
    Some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_dll_response_is_not_reported_as_success() -> Result<()> {
        // Раньше пустой ответ превращался в {"status":"ok"}.
        let parsed = parse_dll_response("  ")?;
        assert!(parsed.get("status").is_none());
        assert_eq!(parsed, Value::Object(serde_json::Map::new()));
        assert!(matches!(
            parse_dll_response(r#"{"errorCode":5,"errorDescription":"x"}"#),
            Err(OpenKkmError::FiscalDevice { code: 5, .. })
        ));
        Ok(())
    }

    /// Ошибка маркировки из ответа задания дополняется причиной и порядком действий,
    /// которые `/Execute` переносит в `Message`.
    #[test]
    fn marking_error_reply_carries_reason_and_steps() {
        let parsed = parse_dll_response(r#"{"errorCode":417,"errorDescription":"Ошибка"}"#);
        assert!(parsed.is_err(), "ошибка не распознана");
        let Err(err) = parsed else { return };
        let resp = openkkm_core::CommandResponse::from_error("RegisterCheck", "1", 0, &err);
        assert!(
            resp.error
                .contains("есть неотправленные уведомления (LIBFPTR_ERROR_HAS_NOT_SEND_NOTICES)"),
            "{}",
            resp.error
        );
        assert!(
            resp.message.starts_with("Что сделать: 1) "),
            "{}",
            resp.message
        );
    }

    /// Автопоиск не содержит голых имён/относительных путей и путей вне каталогов установки.
    #[test]
    fn auto_search_uses_only_absolute_trusted_paths() {
        for p in candidate_library_paths(None).iter().filter(|p| {
            std::env::var_os("OPENKKM_FPTR10_PATH")
                .map(PathBuf::from)
                .as_ref()
                != Some(*p)
        }) {
            let s = p.to_string_lossy();
            assert!(crate::native_path::check_library_path(p).is_ok(), "{s}");
            #[cfg(windows)]
            assert!(
                s.starts_with(r"C:\Program Files\") || s.starts_with(r"C:\Program Files (x86)\"),
                "{s}"
            );
            #[cfg(not(windows))]
            assert!(
                ["/usr/lib/", "/usr/local/lib/", "/opt/"]
                    .iter()
                    .any(|r| s.starts_with(r)),
                "{s}"
            );
        }
        assert!(!candidate_library_paths(None)
            .iter()
            .any(|p| p.as_os_str() == "fptr10.dll" || p.as_os_str() == "libfptr10.so"));
    }

    mod fake {
        use super::{c_void, WChar};
        use std::sync::atomic::{AtomicUsize, Ordering};
        pub static REBOOTS: AtomicUsize = AtomicUsize::new(0);
        pub unsafe extern "C" fn create(_: *mut *mut c_void) -> i32 {
            0
        }
        pub unsafe extern "C" fn destroy(_: *mut *mut c_void) {}
        pub unsafe extern "C" fn set_setting(_: *mut c_void, _: *const WChar, _: *const WChar) {}
        pub unsafe extern "C" fn handle_call(_: *mut c_void) -> i32 {
            0
        }
        pub unsafe extern "C" fn opened(_: *mut c_void) -> i32 {
            1
        }
        pub unsafe extern "C" fn set_str(_: *mut c_void, _: i32, _: *const WChar) {}
        pub unsafe extern "C" fn get_str(_: *mut c_void, _: i32, _: *mut WChar, _: i32) -> i32 {
            0
        }
        pub unsafe extern "C" fn error_description(_: *mut c_void, _: *mut WChar, _: i32) -> i32 {
            0
        }
        pub unsafe extern "C" fn reboot(_: *mut c_void) -> i32 {
            REBOOTS.fetch_add(1, Ordering::SeqCst);
            0
        }
        pub unsafe extern "C" fn set_int(_: *mut c_void, _: i32, _: u32) {}
        pub unsafe extern "C" fn get_receipt_type(_: *mut c_void, param: i32) -> u32 {
            if param == super::LIBFPTR_PARAM_RECEIPT_TYPE {
                1
            } else {
                0
            }
        }
    }

    /// Библиотека-заглушка; `with_optional` — есть ли необязательные символы
    /// (`libfptr_device_reboot`, `libfptr_query_data`, параметры int).
    fn fake_session(with_optional: bool) -> AtolDto10Session {
        let lib = DynLib {
            #[cfg(windows)]
            module: 0,
            #[cfg(unix)]
            module: std::ptr::null_mut(),
            create: fake::create,
            destroy: fake::destroy,
            set_single_setting: fake::set_setting,
            apply_single_settings: fake::handle_call,
            open: fake::handle_call,
            close: fake::handle_call,
            is_opened: fake::opened,
            set_param_str: fake::set_str,
            process_json: fake::handle_call,
            get_param_str: fake::get_str,
            error_code: fake::handle_call,
            error_description: fake::error_description,
            device_reboot: with_optional.then_some(fake::reboot as FnHandleCall),
            query_data: with_optional.then_some(fake::handle_call as FnHandleCall),
            set_param_int: with_optional.then_some(fake::set_int as FnSetParamInt),
            get_param_int: with_optional.then_some(fake::get_receipt_type as FnGetParamInt),
        };
        AtolDto10Session {
            lib: Arc::new(lib),
            handle: std::ptr::null_mut(),
            transport_cfg: TransportConfig::Virtual,
        }
    }

    /// Старый ДТО 10 без `libfptr_device_reboot`: библиотека работает, а перезагрузка
    /// отклоняется как неподдерживаемая — с порядком ручной перезагрузки.
    #[test]
    fn missing_reboot_symbol_is_unsupported_command() {
        use std::sync::atomic::Ordering;
        let old = fake_session(false);
        let before = fake::REBOOTS.load(Ordering::SeqCst);
        for res in [old.device_reboot(), old.open_receipt_type().map(|_| ())] {
            assert!(
                matches!(&res, Err(OpenKkmError::UnsupportedCommand(m))
                    if m.contains("ДТО 10") && m.contains("кнопкой питания")),
                "{res:?}"
            );
        }
        assert_eq!(fake::REBOOTS.load(Ordering::SeqCst), before);

        let new = fake_session(true);
        assert!(new.device_reboot().is_ok());
        assert_eq!(fake::REBOOTS.load(Ordering::SeqCst), before + 1);
        assert!(matches!(new.open_receipt_type(), Ok(1)));
    }

    /// Голое имя файла / относительный / UNC путь отклоняется до вызова загрузчика ОС.
    #[test]
    fn load_path_rejects_bare_relative_and_unc_paths() {
        for bad in [
            "fptr10.dll",
            "libfptr10.so",
            r"bin\fptr10.dll",
            r"\\server\share\fptr10.dll",
        ] {
            assert!(
                matches!(
                    DynLib::load_path(std::path::Path::new(bad)),
                    Err(OpenKkmError::InvalidRequest(_))
                ),
                "{bad}"
            );
        }
    }
}
