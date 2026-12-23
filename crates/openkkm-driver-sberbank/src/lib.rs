//! Sberbank Acquiring Driver (`pilot_nt.dll` / `libpilot_nt.so` — UPOS / SC552).
//!
//! Dynamically loads the official Sberbank `pilot_nt` library at runtime (zero compile-time SDK
//! dependency, works on both Windows and Linux), executes PIN-pad operations on an isolated
//! blocking thread with a hard timeout so a slow terminal never freezes OpenKKM, and decodes
//! CP1251 banking slips cleanly to UTF-8.

use async_trait::async_trait;
use chrono::Utc;
use encoding_rs::WINDOWS_1251;
use openkkm_core::api::{CommandRequest, CommandResponse, ExecuteStatus, UnitListItem};
use openkkm_core::config::{DeviceConfig, SberbankDeviceSettings};
use openkkm_core::driver::DeviceDriver;
use openkkm_core::{OpenKkmError, Result};
use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Official Sberbank `pilot_nt` operation type codes (`TType`).
pub mod ops {
    use std::ffi::c_int;
    pub const SALE: c_int = 1;
    pub const RETURN: c_int = 3;
    pub const CANCEL: c_int = 3;
    pub const SETTLEMENT: c_int = 7;
    pub const REPORT: c_int = 9;
    pub const PRE_AUTH: c_int = 51;
    pub const AUTH_CONFIRM: c_int = 52;
    pub const SBP_PAY: c_int = 1;
}

/// Official Sberbank `pilot_nt.h` `struct auth_answer` (packed C ABI).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AuthAnswer {
    pub t_type: c_int,
    pub amount: c_uint,
    pub r_code: [c_char; 3],
    pub a_message: [c_char; 16],
    pub c_type: c_int,
    pub check: *mut c_char,
}

impl Default for AuthAnswer {
    fn default() -> Self {
        Self {
            t_type: 0,
            amount: 0,
            r_code: [0; 3],
            a_message: [0; 16],
            c_type: 0,
            check: std::ptr::null_mut(),
        }
    }
}

/// Official Sberbank `pilot_nt.h` `struct auth_answer14` (extended with RRN, AuthCode, Card, TerminalID).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AuthAnswer14 {
    pub ans: AuthAnswer,
    pub auth_code: [c_char; 7],
    pub card_id: [c_char; 25],
    pub error_code: c_int,
    pub trans_date: [c_char; 20],
    pub trans_number: c_int,
    pub sber_own_card: c_int,
    pub hash: [c_char; 41],
    pub track3: [c_char; 108],
    pub request_id: c_uint,
    pub department: c_uint,
    pub rrn: [c_char; 13],
    pub currency_code: c_uint,
    pub card_entry_mode: c_char,
    pub card_name: [c_char; 33],
    pub aid: [c_char; 33],
    pub full_error_text: [c_char; 128],
    pub goods_price: c_uint,
    pub goods_volume: c_uint,
    pub goods_code: [c_char; 25],
    pub goods_name: [c_char; 25],
    pub flags: c_uint,
}

impl Default for AuthAnswer14 {
    fn default() -> Self {
        Self {
            ans: AuthAnswer::default(),
            auth_code: [0; 7],
            card_id: [0; 25],
            error_code: 0,
            trans_date: [0; 20],
            trans_number: 0,
            sber_own_card: 0,
            hash: [0; 41],
            track3: [0; 108],
            request_id: 0,
            department: 0,
            rrn: [0; 13],
            currency_code: 643,
            card_entry_mode: 0,
            card_name: [0; 33],
            aid: [0; 33],
            full_error_text: [0; 128],
            goods_price: 0,
            goods_volume: 0,
            goods_code: [0; 25],
            goods_name: [0; 25],
            flags: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SberbankDriverInfo {
    pub installed: bool,
    pub wrong_arch_detected: bool,
    pub path: Option<String>,
    pub note: String,
}

/// Candidate paths where Sberbank UPOS / SC552 installs `pilot_nt.dll` / `libpilot_nt.so`.
pub fn candidate_pilot_paths(custom: Option<&str>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(c) = custom.filter(|s| !s.trim().is_empty()) {
        out.push(PathBuf::from(c.trim()));
    }
    #[cfg(windows)]
    {
        for p in [
            r"C:\sc552\pilot_nt.dll",
            r"C:\Program Files\Sberbank\UPOS\pilot_nt.dll",
            r"C:\Program Files (x86)\Sberbank\UPOS\pilot_nt.dll",
            r"C:\Sberbank\pilot_nt.dll",
            r"C:\upos\pilot_nt.dll",
            "pilot_nt.dll",
        ] {
            out.push(PathBuf::from(p));
        }
    }
    #[cfg(not(windows))]
    {
        for p in [
            "/opt/sberbank/libpilot_nt.so",
            "/usr/local/lib/libpilot_nt.so",
            "/usr/lib/libpilot_nt.so",
            "libpilot_nt.so",
        ] {
            out.push(PathBuf::from(p));
        }
    }
    out
}

/// Non-blocking diagnostics check for `pilot_nt.dll` / `libpilot_nt.so`.
pub fn probe_driver_info(custom_path: Option<&str>) -> SberbankDriverInfo {
    let candidates = candidate_pilot_paths(custom_path);
    let mut found_existing: Option<PathBuf> = None;

    for p in &candidates {
        if p.is_absolute() && p.exists() {
            found_existing = Some(p.clone());
            break;
        }
    }

    match PilotLibrary::load(custom_path) {
        Ok(lib) => SberbankDriverInfo {
            installed: true,
            wrong_arch_detected: false,
            path: Some(lib.path.display().to_string()),
            note: "Библиотека Сбербанк pilot_nt загружена и готова к работе с PIN-pad.".to_string(),
        },
        Err(e) => {
            let wrong_arch = found_existing.is_some();
            let note = if let Some(ref p) = found_existing {
                format!(
                    "Файл {} найден, но не загружен ({e}). Проверьте разрядность DLL (x64) или зависимости UPOS.",
                    p.display()
                )
            } else {
                "Библиотека Сбербанк pilot_nt.dll не найдена (нужна только при работе с терминалами Сбербанка UPOS/SC552).".to_string()
            };
            SberbankDriverInfo {
                installed: false,
                wrong_arch_detected: wrong_arch,
                path: found_existing.map(|p| p.display().to_string()),
                note,
            }
        }
    }
}

/// Decode a NUL-terminated CP1251 C string buffer into UTF-8.
pub fn decode_cp1251_c_buf(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let (cow, _, _) = WINDOWS_1251.decode(&bytes);
    cow.trim().to_string()
}

/// Format an amount in rubles into integer kopecks (clamped to `u32`).
pub fn rubles_to_kopecks(amount: f64) -> c_uint {
    (amount.max(0.0) * 100.0).round() as c_uint
}

/// Parsed response from a Sberbank `pilot_nt` call.
#[derive(Debug, Clone)]
pub struct PilotCallOutcome {
    pub exit_code: i32,
    pub r_code: String,
    pub message: String,
    pub auth_code: String,
    pub card_number: String,
    pub rrn: String,
    pub trans_date: String,
    pub trans_number: i32,
    pub slip: String,
    pub full_error: String,
}

type FnCardAuthorize15 = unsafe extern "C" fn(
    track2: *const c_char,
    auth_answer: *mut AuthAnswer14,
    pay_req: *mut c_void,
    goods_data: *mut c_void,
    goods_count: c_int,
) -> c_int;
type FnCardAuthorize8 = unsafe extern "C" fn(track2: *const c_char, auth_answer: *mut AuthAnswer14) -> c_int;
type FnCloseDay = unsafe extern "C" fn(auth_answer: *mut AuthAnswer) -> c_int;
type FnGetStatistics = unsafe extern "C" fn(auth_answer: *mut AuthAnswer) -> c_int;
type FnTestPinpad = unsafe extern "C" fn() -> c_int;
type FnRollbackTrx = unsafe extern "C" fn(amount: c_uint, track2: *const c_char) -> c_int;
type FnDone = unsafe extern "C" fn();

#[allow(unsafe_code)]
struct PilotLibrary {
    path: PathBuf,
    #[cfg(windows)]
    handle: isize,
    #[cfg(unix)]
    handle: *mut c_void,
    card_authorize15: Option<FnCardAuthorize15>,
    card_authorize8: Option<FnCardAuthorize8>,
    close_day: Option<FnCloseDay>,
    get_statistics: Option<FnGetStatistics>,
    test_pinpad: Option<FnTestPinpad>,
    rollback_trx: Option<FnRollbackTrx>,
    done: Option<FnDone>,
}

#[allow(unsafe_code)]
unsafe impl Send for PilotLibrary {}

#[allow(unsafe_code)]
impl Drop for PilotLibrary {
    fn drop(&mut self) {
        if let Some(done) = self.done {
            unsafe { done() };
        }
        #[cfg(windows)]
        {
            if self.handle != 0 {
                unsafe {
                    windows_sys::Win32::Foundation::FreeLibrary(self.handle);
                }
            }
        }
        #[cfg(unix)]
        {
            if !self.handle.is_null() {
                unsafe {
                    libc::dlclose(self.handle);
                }
            }
        }
    }
}

#[allow(unsafe_code)]
impl PilotLibrary {
    fn load(custom_path: Option<&str>) -> Result<Self> {
        let candidates = candidate_pilot_paths(custom_path);
        let mut last_err = String::from("pilot_nt.dll не найден");

        for cand in candidates {
            if let Ok(lib) = Self::try_load_one(&cand) {
                return Ok(lib);
            } else if cand.exists() {
                last_err = format!("Не удалось загрузить {}", cand.display());
            }
        }

        Err(OpenKkmError::Transport {
            endpoint: "pilot_nt".to_string(),
            message: format!("Драйвер Сбербанк UPOS ({last_err}). Убедитесь, что установлен UPOS / SC552 (x64)."),
        })
    }

    #[cfg(windows)]
    fn try_load_one(path: &Path) -> Result<Self> {
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

        let wide: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
        if handle == 0 {
            return Err(OpenKkmError::Transport {
                endpoint: path.display().to_string(),
                message: "LoadLibraryW вернул NULL".to_string(),
            });
        }

        unsafe {
            let resolve = |names: &[&CStr]| -> *const c_void {
                for n in names {
                    let p = GetProcAddress(handle, n.as_ptr().cast());
                    if let Some(f) = p {
                        return f as *const c_void;
                    }
                }
                std::ptr::null()
            };

            let p_auth15 = resolve(&[c"_card_authorize15", c"card_authorize15"]);
            let p_auth8 = resolve(&[c"_card_authorize8", c"card_authorize8"]);
            let p_close = resolve(&[c"_close_day", c"close_day"]);
            let p_stats = resolve(&[c"_get_statistics", c"get_statistics"]);
            let p_test = resolve(&[c"_TestPinpad", c"TestPinpad"]);
            let p_roll = resolve(&[c"_rollback_trx", c"rollback_trx"]);
            let p_done = resolve(&[c"_Done", c"Done"]);

            Ok(Self {
                path: path.to_path_buf(),
                handle,
                card_authorize15: (!p_auth15.is_null()).then(|| std::mem::transmute(p_auth15)),
                card_authorize8: (!p_auth8.is_null()).then(|| std::mem::transmute(p_auth8)),
                close_day: (!p_close.is_null()).then(|| std::mem::transmute(p_close)),
                get_statistics: (!p_stats.is_null()).then(|| std::mem::transmute(p_stats)),
                test_pinpad: (!p_test.is_null()).then(|| std::mem::transmute(p_test)),
                rollback_trx: (!p_roll.is_null()).then(|| std::mem::transmute(p_roll)),
                done: (!p_done.is_null()).then(|| std::mem::transmute(p_done)),
            })
        }
    }

    #[cfg(unix)]
    fn try_load_one(path: &Path) -> Result<Self> {
        let c_path = std::ffi::CString::new(path.to_string_lossy().as_bytes()).map_err(|_| {
            OpenKkmError::InvalidRequest("Некорректный путь к libpilot_nt.so".into())
        })?;
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW) };
        if handle.is_null() {
            return Err(OpenKkmError::Transport {
                endpoint: path.display().to_string(),
                message: "dlopen вернул NULL".to_string(),
            });
        }
        unsafe {
            let resolve = |names: &[&CStr]| -> *const c_void {
                for n in names {
                    let p = libc::dlsym(handle, n.as_ptr());
                    if !p.is_null() {
                        return p.cast();
                    }
                }
                std::ptr::null()
            };

            let p_auth15 = resolve(&[c"_card_authorize15", c"card_authorize15"]);
            let p_auth8 = resolve(&[c"_card_authorize8", c"card_authorize8"]);
            let p_close = resolve(&[c"_close_day", c"close_day"]);
            let p_stats = resolve(&[c"_get_statistics", c"get_statistics"]);
            let p_test = resolve(&[c"_TestPinpad", c"TestPinpad"]);
            let p_roll = resolve(&[c"_rollback_trx", c"rollback_trx"]);
            let p_done = resolve(&[c"_Done", c"Done"]);

            Ok(Self {
                path: path.to_path_buf(),
                handle,
                card_authorize15: (!p_auth15.is_null()).then(|| std::mem::transmute(p_auth15)),
                card_authorize8: (!p_auth8.is_null()).then(|| std::mem::transmute(p_auth8)),
                close_day: (!p_close.is_null()).then(|| std::mem::transmute(p_close)),
                get_statistics: (!p_stats.is_null()).then(|| std::mem::transmute(p_stats)),
                test_pinpad: (!p_test.is_null()).then(|| std::mem::transmute(p_test)),
                rollback_trx: (!p_roll.is_null()).then(|| std::mem::transmute(p_roll)),
                done: (!p_done.is_null()).then(|| std::mem::transmute(p_done)),
            })
        }
    }

    fn take_slip(ptr: *mut c_char) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let slip = unsafe {
            let bytes = CStr::from_ptr(ptr).to_bytes();
            let (cow, _, _) = WINDOWS_1251.decode(bytes);
            cow.into_owned()
        };
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::Foundation::GlobalFree(ptr.cast());
        }
        slip
    }

    fn execute_auth(
        &self,
        t_type: c_int,
        amount_kopecks: c_uint,
        flags: c_uint,
        rrn_opt: Option<&str>,
    ) -> Result<PilotCallOutcome> {
        let mut ans14 = AuthAnswer14::default();
        ans14.ans.t_type = t_type;
        ans14.ans.amount = amount_kopecks;
        ans14.flags = flags;
        if let Some(rrn) = rrn_opt {
            for (dst, &b) in ans14.rrn.iter_mut().zip(rrn.as_bytes().iter().take(12)) {
                *dst = b as c_char;
            }
        }

        let code = if let Some(f15) = self.card_authorize15 {
            unsafe {
                f15(
                    std::ptr::null(),
                    &mut ans14,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                )
            }
        } else if let Some(f8) = self.card_authorize8 {
            unsafe { f8(std::ptr::null(), &mut ans14) }
        } else {
            return Err(OpenKkmError::UnsupportedCommand(
                "В pilot_nt отсутствует card_authorize15/card_authorize8".into(),
            ));
        };

        let slip = Self::take_slip(ans14.ans.check);
        Ok(PilotCallOutcome {
            exit_code: code,
            r_code: decode_cp1251_c_buf(&ans14.ans.r_code),
            message: decode_cp1251_c_buf(&ans14.ans.a_message),
            auth_code: decode_cp1251_c_buf(&ans14.auth_code),
            card_number: decode_cp1251_c_buf(&ans14.card_id),
            rrn: decode_cp1251_c_buf(&ans14.rrn),
            trans_date: decode_cp1251_c_buf(&ans14.trans_date),
            trans_number: ans14.trans_number,
            slip,
            full_error: decode_cp1251_c_buf(&ans14.full_error_text),
        })
    }

    fn execute_close_day(&self) -> Result<PilotCallOutcome> {
        let Some(f) = self.close_day else {
            return Err(OpenKkmError::UnsupportedCommand(
                "В pilot_nt отсутствует close_day".into(),
            ));
        };
        let mut ans = AuthAnswer {
            t_type: ops::SETTLEMENT,
            ..AuthAnswer::default()
        };
        let code = unsafe { f(&mut ans) };
        let slip = Self::take_slip(ans.check);
        Ok(PilotCallOutcome {
            exit_code: code,
            r_code: decode_cp1251_c_buf(&ans.r_code),
            message: decode_cp1251_c_buf(&ans.a_message),
            auth_code: String::new(),
            card_number: String::new(),
            rrn: String::new(),
            trans_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            trans_number: 0,
            slip,
            full_error: String::new(),
        })
    }

    fn execute_report(&self) -> Result<PilotCallOutcome> {
        let Some(f) = self.get_statistics else {
            return Err(OpenKkmError::UnsupportedCommand(
                "В pilot_nt отсутствует get_statistics".into(),
            ));
        };
        let mut ans = AuthAnswer {
            t_type: ops::REPORT,
            ..AuthAnswer::default()
        };
        let code = unsafe { f(&mut ans) };
        let slip = Self::take_slip(ans.check);
        Ok(PilotCallOutcome {
            exit_code: code,
            r_code: decode_cp1251_c_buf(&ans.r_code),
            message: decode_cp1251_c_buf(&ans.a_message),
            auth_code: String::new(),
            card_number: String::new(),
            rrn: String::new(),
            trans_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            trans_number: 0,
            slip,
            full_error: String::new(),
        })
    }

    fn execute_test_pinpad(&self) -> Result<i32> {
        let Some(f) = self.test_pinpad else {
            return Ok(0);
        };
        Ok(unsafe { f() })
    }

    fn execute_rollback(&self, amount_kopecks: c_uint) -> Result<i32> {
        let Some(f) = self.rollback_trx else {
            return Err(OpenKkmError::UnsupportedCommand(
                "В pilot_nt отсутствует rollback_trx".into(),
            ));
        };
        Ok(unsafe { f(amount_kopecks, std::ptr::null()) })
    }
}

/// High-level Sberbank UPOS (`pilot_nt`) acquiring driver.
pub struct SberbankDriver {
    config: DeviceConfig,
    settings: SberbankDeviceSettings,
    lib: Arc<Mutex<Option<PilotLibrary>>>,
}

impl SberbankDriver {
    pub fn new(config: DeviceConfig) -> Self {
        let settings = config.sberbank.clone().unwrap_or_default();
        Self {
            config,
            settings,
            lib: Arc::new(Mutex::new(None)),
        }
    }

    fn ensure_loaded_sync<'a>(
        guard: &'a mut Option<PilotLibrary>,
        custom_path: Option<&str>,
    ) -> Result<&'a PilotLibrary> {
        if guard.is_none() {
            *guard = Some(PilotLibrary::load(custom_path)?);
        }
        guard
            .as_ref()
            .ok_or_else(|| OpenKkmError::Internal("pilot_nt handle missing".into()))
    }

    fn map_outcome(&self, req: &CommandRequest, out: PilotCallOutcome) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;
        let ok = out.exit_code == 0 || out.r_code == "00";

        let mut resp = if ok {
            CommandResponse::ok(&req.command, id_cmd, num)
        } else {
            let err_msg = if !out.full_error.is_empty() {
                out.full_error
            } else if !out.message.is_empty() {
                format!("Сбербанк (код {}): {}", out.exit_code, out.message)
            } else {
                format!("Сбербанк отклонил операцию (код {})", out.exit_code)
            };
            CommandResponse::error(&req.command, id_cmd, num, ExecuteStatus::Error, err_msg)
        };

        resp.amount = req.amount;
        if !out.card_number.is_empty() {
            resp.card_number = Some(out.card_number);
        }
        if !out.rrn.is_empty() {
            resp.rrn_code = Some(out.rrn.clone());
        }
        if !out.auth_code.is_empty() {
            resp.authorization_code = Some(out.auth_code.clone());
        }
        if !out.rrn.is_empty() || !out.auth_code.is_empty() {
            resp.universal_id = Some(format!(
                "{};{};{}",
                out.rrn, out.auth_code, out.trans_number
            ));
        }
        if !out.trans_date.is_empty() {
            resp.trans_date = Some(out.trans_date);
        }
        if !out.slip.is_empty() {
            resp.slip = Some(out.slip);
        }
        resp.print_slip_on_terminal = Some(self.settings.print_slip_on_terminal);
        resp.message = if out.message.is_empty() {
            if ok { "ОДОБРЕНО".to_string() } else { resp.error.clone() }
        } else {
            out.message
        };
        resp
    }
}

#[async_trait]
impl DeviceDriver for SberbankDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        let lib = Arc::clone(&self.lib);
        let custom = self.settings.pilot_library_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = lib
                .lock()
                .map_err(|_| OpenKkmError::Internal("Mutex poisoned (sberbank)".into()))?;
            let loaded = Self::ensure_loaded_sync(&mut guard, custom.as_deref())?;
            let code = loaded.execute_test_pinpad()?;
            if code != 0 {
                return Err(OpenKkmError::Transport {
                    endpoint: "pilot_nt".to_string(),
                    message: format!("PIN-pad Сбербанка не отвечает (TestPinpad код {code})"),
                });
            }
            Ok(())
        })
        .await
        .map_err(|e| OpenKkmError::Internal(format!("Sberbank init join error: {e}")))?
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let timeout_ms = request
            .timeout
            .map(|s| s * 1000)
            .unwrap_or(self.settings.command_timeout_ms)
            .max(10_000);
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        if request.command == "PrintSlipOnTerminal" {
            let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
            resp.print_slip_on_terminal = Some(self.settings.print_slip_on_terminal);
            return Ok(resp);
        }

        let lib = Arc::clone(&self.lib);
        let custom = self.settings.pilot_library_path.clone();
        let req_clone = request.clone();

        let fut = tokio::task::spawn_blocking(move || -> Result<Result<PilotCallOutcome>> {
            let mut guard = lib
                .lock()
                .map_err(|_| OpenKkmError::Internal("Mutex poisoned (sberbank)".into()))?;
            let loaded = Self::ensure_loaded_sync(&mut guard, custom.as_deref())?;

            let res = match req_clone.command.as_str() {
                "DeviceTest" | "GetDataKKT" => {
                    let code = loaded.execute_test_pinpad()?;
                    Ok(PilotCallOutcome {
                        exit_code: code,
                        r_code: if code == 0 { "00".to_string() } else { code.to_string() },
                        message: if code == 0 {
                            "PIN-pad Сбербанка на связи".to_string()
                        } else {
                            format!("PIN-pad не отвечает (код {code})")
                        },
                        auth_code: String::new(),
                        card_number: String::new(),
                        rrn: String::new(),
                        trans_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
                        trans_number: 0,
                        slip: String::new(),
                        full_error: String::new(),
                    })
                }
                "PayByPaymentCard" => {
                    let amt = req_clone.amount.ok_or_else(|| {
                        OpenKkmError::InvalidRequest("Не указана сумма Amount".into())
                    })?;
                    let flags = if req_clone.on_sbp == Some(true) { 0x10 } else { 0 };
                    loaded.execute_auth(ops::SALE, rubles_to_kopecks(amt), flags, None)
                }
                "ReturnPaymentByPaymentCard" | "CancelPaymentByPaymentCard" => {
                    let amt = req_clone.amount.ok_or_else(|| {
                        OpenKkmError::InvalidRequest("Не указана сумма Amount для возврата".into())
                    })?;
                    let rrn = req_clone.rrn_code.as_deref().or_else(|| {
                        req_clone
                            .universal_id
                            .as_deref()
                            .and_then(|u| u.split(';').next())
                            .filter(|s| !s.is_empty())
                    });
                    loaded.execute_auth(ops::RETURN, rubles_to_kopecks(amt), 0, rrn)
                }
                "AuthorisationByPaymentCard" => {
                    let amt = req_clone.amount.ok_or_else(|| {
                        OpenKkmError::InvalidRequest("Не указана сумма Amount".into())
                    })?;
                    loaded.execute_auth(ops::PRE_AUTH, rubles_to_kopecks(amt), 0, None)
                }
                "AuthConfirmationByPaymentCard" => {
                    let amt = req_clone.amount.ok_or_else(|| {
                        OpenKkmError::InvalidRequest("Не указана сумма Amount".into())
                    })?;
                    loaded.execute_auth(
                        ops::AUTH_CONFIRM,
                        rubles_to_kopecks(amt),
                        0,
                        req_clone.rrn_code.as_deref(),
                    )
                }
                "EmergencyReversal" => {
                    let amt = req_clone.amount.unwrap_or(0.0);
                    let code = loaded.execute_rollback(rubles_to_kopecks(amt))?;
                    Ok(PilotCallOutcome {
                        exit_code: code,
                        r_code: if code == 0 { "00".to_string() } else { code.to_string() },
                        message: if code == 0 {
                            "Аварийная отмена выполнена".to_string()
                        } else {
                            format!("Ошибка rollback_trx (код {code})")
                        },
                        auth_code: String::new(),
                        card_number: String::new(),
                        rrn: String::new(),
                        trans_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
                        trans_number: 0,
                        slip: String::new(),
                        full_error: String::new(),
                    })
                }
                "Settlement" => loaded.execute_close_day(),
                "TerminalReport" => loaded.execute_report(),
                other => Err(OpenKkmError::UnsupportedCommand(format!(
                    "Терминал Сбербанк (pilot_nt) не поддерживает команду {other}"
                ))),
            };
            Ok(res)
        });

        let outer = tokio::time::timeout(Duration::from_millis(timeout_ms), fut)
            .await
            .map_err(|_| OpenKkmError::Timeout {
                timeout_ms,
                context: format!("Тайм-аут операции Сбербанк ({})", request.command),
            })?
            .map_err(|e| OpenKkmError::Internal(format!("Sberbank worker error: {e}")))??;

        let outcome = outer?;
        Ok(self.map_outcome(request, outcome))
    }

    fn list_item(&self, active: bool) -> UnitListItem {
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: "Sberbank-pilot_nt".to_string(),
            ip: String::new(),
            port: self
                .settings
                .pilot_library_path
                .clone()
                .unwrap_or_else(|| "pilot_nt.dll".to_string()),
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            ..Default::default()
        }
    }

    async fn reset_connection(&mut self) {
        if let Ok(mut guard) = self.lib.lock() {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_rubles_and_decodes_cp1251_c_strings() {
        assert_eq!(rubles_to_kopecks(1250.55), 125_055);
        assert_eq!(rubles_to_kopecks(-10.0), 0);

        // "ОДОБРЕНО" in Windows-1251
        let raw: [u8; 9] = [0xCE, 0xC4, 0xCE, 0xC1, 0xD0, 0xC5, 0xCD, 0xCE, 0x00];
        let c_chars: Vec<c_char> = raw.iter().map(|&b| b as c_char).collect();
        assert_eq!(decode_cp1251_c_buf(&c_chars), "ОДОБРЕНО");
    }

    #[test]
    fn candidate_paths_prioritize_custom_path() {
        let paths = candidate_pilot_paths(Some(r"D:\custom\pilot_nt.dll"));
        assert!(!paths.is_empty());
        assert_eq!(paths[0], PathBuf::from(r"D:\custom\pilot_nt.dll"));
    }
}
