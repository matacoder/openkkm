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
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::Duration;

/// Official Sberbank `pilot_nt` operation type codes (`TType`).
pub mod ops {
    use std::ffi::c_int;
    pub const SALE: c_int = 1;
    pub const RETURN: c_int = 3;
    /// Отмена (void) пока проводится тем же `TType`, что и возврат: отдельный код отмены
    /// не зафиксирован в источниках `docs/STANDARDS.md` (требует сверки с `pilot_nt.h`).
    pub const CANCEL: c_int = 3;
    pub const SETTLEMENT: c_int = 7;
    pub const REPORT: c_int = 9;
    pub const PRE_AUTH: c_int = 51;
    pub const AUTH_CONFIRM: c_int = 52;
    pub const SBP_PAY: c_int = 1;
}

/// Структура `auth_answer` из `pilot_nt.h`.
///
/// Раскладка задана как `#[repr(C)]` с естественным выравниванием (без `packed`).
/// Официальный заголовок `pilot_nt.h` в источниках `docs/STANDARDS.md` не зафиксирован,
/// поэтому выравнивание полей требует сверки с заголовком из дистрибутива UPOS.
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

pub mod native_path;

/// Штатные каталоги установки UPOS / SC552 (автопоиск): только абсолютные пути.
/// Голое имя файла (поиск в каталоге приложения, текущем каталоге и `PATH`) не используется —
/// защита от подмены DLL.
#[cfg(windows)]
pub const AUTO_PILOT_PATHS: &[&str] = &[
    r"C:\sc552\pilot_nt.dll",
    r"C:\Program Files\Sberbank\UPOS\pilot_nt.dll",
    r"C:\Program Files (x86)\Sberbank\UPOS\pilot_nt.dll",
    r"C:\Sberbank\pilot_nt.dll",
    r"C:\upos\pilot_nt.dll",
];
/// Штатные каталоги установки UPOS (автопоиск): только `/opt`, `/usr/local/lib`, `/usr/lib`.
#[cfg(not(windows))]
pub const AUTO_PILOT_PATHS: &[&str] = &[
    "/opt/sberbank/libpilot_nt.so",
    "/usr/local/lib/libpilot_nt.so",
    "/usr/lib/libpilot_nt.so",
];

/// Candidate paths where Sberbank UPOS / SC552 installs `pilot_nt.dll` / `libpilot_nt.so`.
///
/// Путь из настроек перед загрузкой проходит [`native_path::check_library_path`].
pub fn candidate_pilot_paths(custom: Option<&str>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(c) = custom.filter(|s| !s.trim().is_empty()) {
        out.push(PathBuf::from(c.trim()));
    }
    out.extend(AUTO_PILOT_PATHS.iter().map(PathBuf::from));
    out
}

/// Единственный на процесс экземпляр загруженной `pilot_nt`.
///
/// Все обращения к библиотеке (загрузка, вызовы, `Done()` + выгрузка) выполняются только под этим
/// мьютексом: `pilot_nt` хранит глобальное состояние, и выгрузка модуля посреди оплаты
/// (например, из диагностики) недопустима.
static PILOT: Mutex<Option<PilotLibrary>> = Mutex::new(None);

/// Последний результат диагностики — отдаётся, пока `pilot_nt` занята операцией.
static PROBE_CACHE: Mutex<Option<SberbankDriverInfo>> = Mutex::new(None);

fn lock_ignore_poison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Выполняет операцию `f` с `pilot_nt` под глобальной блокировкой, но только если ожидание
/// ответа кассе ещё не истекло: после захвата блокировки операция «стартует» через `gate`.
/// Если тайм-аут уже наступил (операция отменена до старта) — DLL не вызывается и
/// возвращается определённая ошибка «операция не начиналась».
fn with_pilot_gated<T>(
    gate: &OpGate,
    custom_path: Option<&str>,
    f: impl FnOnce(&PilotLibrary) -> Result<T>,
) -> Result<T> {
    let mut guard = lock_ignore_poison(&PILOT);
    if !gate.try_start() {
        drop(guard);
        return Err(not_started_error());
    }
    let wanted = custom_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let (Some(lib), Some(want)) = (guard.as_ref(), wanted.as_ref()) {
        if &lib.path != want {
            *guard = None;
        }
    }
    if guard.is_none() {
        *guard = Some(PilotLibrary::load(custom_path)?);
    }
    let lib = guard
        .as_ref()
        .ok_or_else(|| OpenKkmError::Internal("pilot_nt handle missing".into()))?;
    f(lib)
}

/// Non-blocking diagnostics check for `pilot_nt.dll` / `libpilot_nt.so`.
///
/// Никогда не выгружает библиотеку, которой пользуется идущая операция: если `pilot_nt` занята,
/// возвращается последний кэшированный результат диагностики.
pub fn probe_driver_info(custom_path: Option<&str>) -> SberbankDriverInfo {
    let guard = match PILOT.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
        Err(TryLockError::WouldBlock) => {
            return lock_ignore_poison(&PROBE_CACHE)
                .clone()
                .unwrap_or_else(|| SberbankDriverInfo {
                    installed: true,
                    wrong_arch_detected: false,
                    path: None,
                    note: "Библиотека Сбербанк pilot_nt занята текущей операцией на PIN-pad, диагностика отложена.".to_string(),
                });
        }
    };
    let info = probe_driver_info_locked(&guard, custom_path);
    drop(guard);
    *lock_ignore_poison(&PROBE_CACHE) = Some(info.clone());
    info
}

/// Диагностика при удерживаемой глобальной блокировке `PILOT`: временно загруженный экземпляр
/// выгружается здесь же, до освобождения блокировки.
fn probe_driver_info_locked(
    guard: &MutexGuard<'_, Option<PilotLibrary>>,
    custom_path: Option<&str>,
) -> SberbankDriverInfo {
    if let Some(lib) = guard.as_ref() {
        return SberbankDriverInfo {
            installed: true,
            wrong_arch_detected: false,
            path: Some(lib.path.display().to_string()),
            note: "Библиотека Сбербанк pilot_nt загружена и готова к работе с PIN-pad.".to_string(),
        };
    }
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

/// Проверяет сумму операции и переводит её в копейки.
///
/// Отрицательная, нулевая, `NaN`/бесконечная или не помещающаяся в `u32` сумма — ошибка запроса
/// (никаких молчаливых `abs()`/обнулений).
pub fn checked_kopecks(amount: Option<f64>, what: &str) -> Result<c_uint> {
    let amt = amount
        .ok_or_else(|| OpenKkmError::InvalidRequest(format!("Не указана сумма Amount {what}")))?;
    if !amt.is_finite() || amt <= 0.0 {
        return Err(OpenKkmError::InvalidRequest(format!(
            "Некорректная сумма Amount {what}: {amt} (должна быть положительным числом)"
        )));
    }
    let kop = (amt * 100.0).round();
    if kop < 1.0 || kop > f64::from(c_uint::MAX) {
        return Err(OpenKkmError::InvalidRequest(format!(
            "Сумма Amount {what} вне допустимого диапазона: {amt}"
        )));
    }
    Ok(kop as c_uint)
}

/// Значение поля из `UniversalID`: канонический формат `KEY:VALUE;...` (`RRN:...;AC:...`)
/// или позиционный `RRN;AUTH;TRX`, который формирует этот драйвер.
fn universal_id_field(uid: &str, key: &str, position: usize) -> Option<String> {
    if uid.contains(':') {
        uid.split(';').find_map(|chunk| {
            let (k, v) = chunk.split_once(':')?;
            let v = v.trim();
            (k.trim().eq_ignore_ascii_case(key) && !v.is_empty()).then(|| v.to_string())
        })
    } else {
        uid.split(';')
            .nth(position)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
}

fn non_empty(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// RRN исходной операции: `RRNCode` либо поле `RRN` из `UniversalID`.
pub fn request_rrn(req: &CommandRequest) -> Option<String> {
    non_empty(req.rrn_code.as_deref()).or_else(|| {
        req.universal_id
            .as_deref()
            .and_then(|u| universal_id_field(u, "RRN", 0))
    })
}

/// Код авторизации исходной операции: `AuthorizationCode` либо поле `AC` из `UniversalID`.
pub fn request_auth_code(req: &CommandRequest) -> Option<String> {
    non_empty(req.authorization_code.as_deref()).or_else(|| {
        req.universal_id
            .as_deref()
            .and_then(|u| universal_id_field(u, "AC", 1))
    })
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
type FnCardAuthorize8 =
    unsafe extern "C" fn(track2: *const c_char, auth_answer: *mut AuthAnswer14) -> c_int;
type FnCloseDay = unsafe extern "C" fn(auth_answer: *mut AuthAnswer) -> c_int;
type FnGetStatistics = unsafe extern "C" fn(auth_answer: *mut AuthAnswer) -> c_int;
type FnTestPinpad = unsafe extern "C" fn() -> c_int;
type FnRollbackTrx = unsafe extern "C" fn(amount: c_uint, auth_code: *const c_char) -> c_int;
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
            match Self::try_load_one(&cand) {
                Ok(lib) => return Ok(lib),
                Err(OpenKkmError::InvalidRequest(reason)) => last_err = reason,
                Err(_) if cand.exists() => {
                    last_err = format!("Не удалось загрузить {}", cand.display());
                }
                Err(_) => {}
            }
        }

        Err(OpenKkmError::Transport {
            endpoint: "pilot_nt".to_string(),
            message: format!(
                "Драйвер Сбербанк UPOS ({last_err}). Убедитесь, что установлен UPOS / SC552 (x64)."
            ),
        })
    }

    #[cfg(windows)]
    fn try_load_one(path: &Path) -> Result<Self> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

        let handle = native_path::load_library_windows(path)?;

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
        let handle = native_path::load_library_unix(path, libc::RTLD_NOW)?;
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
        // На Unix функция освобождения буфера слипа в источниках `docs/STANDARDS.md` не описана,
        // а вызывать `free()` для памяти неизвестного аллокатора `libpilot_nt.so` нельзя.
        // Требует сверки с документацией `libpilot_nt.so` (до сверки возможна утечка буфера слипа).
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

    fn execute_rollback(&self, amount_kopecks: c_uint, auth_code: Option<&str>) -> Result<i32> {
        let Some(f) = self.rollback_trx else {
            return Err(OpenKkmError::UnsupportedCommand(
                "В pilot_nt отсутствует rollback_trx".into(),
            ));
        };
        let c_auth = match auth_code {
            Some(a) => Some(std::ffi::CString::new(a).map_err(|_| {
                OpenKkmError::InvalidRequest("Некорректный код авторизации".into())
            })?),
            None => None,
        };
        let p_auth = c_auth.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
        Ok(unsafe { f(amount_kopecks, p_auth) })
    }
}

/// Команды, меняющие деньги на карте клиента (исход которых нельзя «угадывать»).
pub fn is_financial_command(command: &str) -> bool {
    matches!(
        command,
        "PayByPaymentCard"
            | "ReturnPaymentByPaymentCard"
            | "CancelPaymentByPaymentCard"
            | "AuthorisationByPaymentCard"
            | "AuthConfirmationByPaymentCard"
            | "EmergencyReversal"
    )
}

/// Минимальный тайм-аут финансовой операции: покупатель должен успеть приложить карту и ввести PIN.
pub const MIN_FINANCIAL_TIMEOUT_MS: u64 = 180_000;
/// Минимальный тайм-аут сервисной операции.
pub const MIN_SERVICE_TIMEOUT_MS: u64 = 10_000;

/// Итоговый тайм-аут: `Timeout` запроса (секунды) имеет приоритет над настройкой устройства.
pub fn effective_timeout_ms(
    request_timeout_s: Option<u64>,
    settings_ms: u64,
    financial: bool,
) -> u64 {
    match request_timeout_s {
        Some(s) => s.saturating_mul(1000).max(MIN_SERVICE_TIMEOUT_MS),
        None if financial => settings_ms.max(MIN_FINANCIAL_TIMEOUT_MS),
        None => settings_ms.max(MIN_SERVICE_TIMEOUT_MS),
    }
}

/// Тайм-аут, который драйвер Сбербанка применит к команде: столько касса может ждать ответа.
/// `None` — команда выполняется без обращения к PIN-pad (`PrintSlipOnTerminal`).
pub fn effective_command_timeout(
    settings: &SberbankDeviceSettings,
    req: &CommandRequest,
) -> Option<Duration> {
    if req.command == "PrintSlipOnTerminal" {
        return None;
    }
    Some(Duration::from_millis(effective_timeout_ms(
        req.timeout,
        settings.command_timeout_ms,
        is_financial_command(&req.command),
    )))
}

/// Разобранная (и проверенная) операция `pilot_nt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PilotOp {
    TestPinpad,
    Auth {
        t_type: c_int,
        kopecks: c_uint,
        flags: c_uint,
        rrn: Option<String>,
    },
    Rollback {
        kopecks: c_uint,
        auth_code: Option<String>,
    },
    CloseDay,
    Report,
}

/// Проверяет запрос и строит операцию `pilot_nt` до каких-либо обращений к PIN-pad.
pub fn plan_operation(req: &CommandRequest) -> Result<PilotOp> {
    match req.command.as_str() {
        "DeviceTest" | "GetDataKKT" => Ok(PilotOp::TestPinpad),
        "PayByPaymentCard" => Ok(PilotOp::Auth {
            t_type: ops::SALE,
            kopecks: checked_kopecks(req.amount, "для оплаты")?,
            flags: if req.on_sbp == Some(true) { 0x10 } else { 0 },
            rrn: None,
        }),
        "ReturnPaymentByPaymentCard" => Ok(PilotOp::Auth {
            t_type: ops::RETURN,
            kopecks: checked_kopecks(req.amount, "для возврата")?,
            flags: 0,
            rrn: request_rrn(req),
        }),
        "CancelPaymentByPaymentCard" => Ok(PilotOp::Auth {
            t_type: ops::CANCEL,
            kopecks: checked_kopecks(req.amount, "для отмены")?,
            flags: 0,
            rrn: request_rrn(req),
        }),
        "AuthorisationByPaymentCard" => Ok(PilotOp::Auth {
            t_type: ops::PRE_AUTH,
            kopecks: checked_kopecks(req.amount, "для преавторизации")?,
            flags: 0,
            rrn: None,
        }),
        "AuthConfirmationByPaymentCard" => Ok(PilotOp::Auth {
            t_type: ops::AUTH_CONFIRM,
            kopecks: checked_kopecks(req.amount, "для подтверждения")?,
            flags: 0,
            rrn: request_rrn(req),
        }),
        "EmergencyReversal" => Ok(PilotOp::Rollback {
            kopecks: checked_kopecks(req.amount, "исходной операции для аварийной отмены")?,
            auth_code: request_auth_code(req),
        }),
        "Settlement" => Ok(PilotOp::CloseDay),
        "TerminalReport" => Ok(PilotOp::Report),
        other => Err(OpenKkmError::UnsupportedCommand(format!(
            "Терминал Сбербанк (pilot_nt) не поддерживает команду {other}"
        ))),
    }
}

/// Итог функции `pilot_nt`, которая возвращает только код возврата (`TestPinpad`,
/// `rollback_trx`) и не передаёт код ответа банка.
///
/// Код возврата хранится только в `exit_code`; `r_code` (код ответа банка) остаётся пустым при
/// ошибке — иначе классификатор принял бы ошибку связи за подтверждённый отказ банка.
/// При коде `0` библиотека сама подтверждает выполнение, это отражается как `00`.
fn simple_outcome(code: i32, ok_msg: &str, err_msg: String) -> PilotCallOutcome {
    PilotCallOutcome {
        exit_code: code,
        r_code: if code == 0 {
            "00".to_string()
        } else {
            String::new()
        },
        message: if code == 0 {
            ok_msg.to_string()
        } else {
            err_msg
        },
        auth_code: String::new(),
        card_number: String::new(),
        rrn: String::new(),
        trans_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
        trans_number: 0,
        slip: String::new(),
        full_error: String::new(),
    }
}

/// Текст «PIN-pad не отвечает» с порядком действий кассира: перезагрузить PIN-pad командой
/// нельзя, коды ошибок связи UPOS здесь не расшифровываются — шаги общие.
fn pinpad_no_link(text: String) -> String {
    use openkkm_core::acquiring_actions::{actions, append_actions, FailureClass, TerminalFamily};
    append_actions(
        &text,
        actions(TerminalFamily::SberbankUpos, FailureClass::NoLink),
    )
}

fn run_op(lib: &PilotLibrary, op: &PilotOp) -> Result<PilotCallOutcome> {
    match op {
        PilotOp::TestPinpad => {
            let code = lib.execute_test_pinpad()?;
            Ok(simple_outcome(
                code,
                "PIN-pad Сбербанка на связи",
                pinpad_no_link(format!("PIN-pad не отвечает (код {code})")),
            ))
        }
        PilotOp::Auth {
            t_type,
            kopecks,
            flags,
            rrn,
        } => lib.execute_auth(*t_type, *kopecks, *flags, rrn.as_deref()),
        PilotOp::Rollback { kopecks, auth_code } => {
            let code = lib.execute_rollback(*kopecks, auth_code.as_deref())?;
            Ok(simple_outcome(
                code,
                "Аварийная отмена выполнена",
                format!("Ошибка rollback_trx (код {code})"),
            ))
        }
        PilotOp::CloseDay => lib.execute_close_day(),
        PilotOp::Report => lib.execute_report(),
    }
}

/// Итог разбора ответа `pilot_nt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PilotVerdict {
    /// Оба признака успеха: код библиотеки `0` и код ответа `00`.
    Approved,
    /// Явный отказ: библиотека вернула ошибку и хост прислал код ответа отказа.
    Declined,
    /// Противоречивый или неизвестный результат финансовой операции — требуется сверка.
    Indeterminate,
}

/// Классифицирует ответ `pilot_nt`.
///
/// Финансовая операция одобрена только при `exit_code == 0` **и** `r_code == "00"`.
/// Отказ — только ненулевой код библиотеки вместе с корректным двузначным кодом отказа хоста
/// (см. [`is_host_decline_code`]). Противоречие (`0` + код отказа, ошибка + код одобрения),
/// ошибка без кода ответа хоста (обрыв связи) и повреждённый код ответа (обрезанный «0»,
/// мусор «?») — `Indeterminate`.
pub fn classify_outcome(financial: bool, out: &PilotCallOutcome) -> PilotVerdict {
    let r_code = out.r_code.trim();
    let lib_ok = out.exit_code == 0;
    if !financial {
        return if lib_ok && (r_code.is_empty() || r_code == "00") {
            PilotVerdict::Approved
        } else {
            PilotVerdict::Declined
        };
    }
    match (lib_ok, r_code) {
        (true, "00") => PilotVerdict::Approved,
        (false, code) if is_host_decline_code(code) => PilotVerdict::Declined,
        _ => PilotVerdict::Indeterminate,
    }
}

/// Коды ответа хоста (поле 39 ISO 8583), означающие одобрение операции.
///
/// Вместе с ненулевым кодом библиотеки они противоречивы, поэтому отказом не считаются.
const HOST_APPROVAL_CODES: [&str; 7] = ["00", "08", "10", "11", "16", "Y1", "Y3"];

/// Код ответа хоста — подтверждённый отказ.
///
/// `pilot_nt` передаёт код ответа в поле `RCode` (`char[3]`: два символа и завершающий ноль),
/// формат поля 39 ISO 8583 — ровно два символа из цифр и заглавных латинских букв. Пустой,
/// обрезанный («0»), более длинный или содержащий иные символы («?», пробел, кириллица) код —
/// не ответ хоста, а повреждённые данные: исход финансовой операции неизвестен. Коды одобрения
/// отказом тоже не считаются.
fn is_host_decline_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    bytes.len() == 2
        && bytes
            .iter()
            .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        && !HOST_APPROVAL_CODES.contains(&code)
}

/// Результат операции, завершившейся на PIN-pad уже после тайм-аута ответа кассе.
#[derive(Debug, Clone)]
pub struct LateOperationResult {
    pub command: String,
    pub id_command: String,
    pub finished_at: String,
    /// Сумма исходного запроса (руб.) — для `Amount` и `RezultProcessing.Amount` позднего ответа.
    pub amount: Option<f64>,
    pub outcome: std::result::Result<PilotCallOutcome, String>,
}

/// Сколько поздних результатов хранится до вызова `GetRezult` (старые вытесняются).
pub const LATE_RESULTS_LIMIT: usize = 32;

const PHASE_IDLE: u8 = 0;
const PHASE_PENDING: u8 = 1;
const PHASE_STARTED: u8 = 2;
const PHASE_CANCELLED: u8 = 3;

/// Фаза текущей операции: ожидает `pilot_nt` → начата (DLL вызвана) или отменена до старта.
/// Переходы атомарны, поэтому тайм-аут и старт операции не могут «выиграть» оба.
#[derive(Default)]
pub struct OpGate {
    phase: AtomicU8,
}

impl OpGate {
    /// Помечает операцию начатой. `false` — тайм-аут уже наступил, DLL вызывать нельзя.
    pub fn try_start(&self) -> bool {
        self.phase
            .compare_exchange(
                PHASE_PENDING,
                PHASE_STARTED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Отменяет операцию, если она ещё не начата. `false` — операция уже идёт в DLL.
    fn try_cancel(&self) -> bool {
        self.phase
            .compare_exchange(
                PHASE_PENDING,
                PHASE_CANCELLED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    fn phase(&self) -> u8 {
        self.phase.load(Ordering::SeqCst)
    }
}

fn not_started_error() -> OpenKkmError {
    OpenKkmError::AcquiringDevice {
        code: "NOT_STARTED".to_string(),
        message: "Сбербанк: тайм-аут ожидания наступил до начала операции на PIN-pad (библиотека pilot_nt была занята) — операция не начиналась, деньги не списаны. Повторите операцию.".to_string(),
    }
}

#[derive(Default)]
struct OpState {
    busy: AtomicBool,
    gate: OpGate,
    /// Очередь поздних результатов (ключ — `IdCommand` операции): следующий поздний результат
    /// не перезаписывает предыдущий, пока тот не забран.
    late: Mutex<std::collections::VecDeque<LateOperationResult>>,
    /// Вызывается ожидающей стороной после тайм-аута, до решения «результат не заберу»
    /// (детерминированная проверка гонки с завершением операции в тестах).
    #[cfg(test)]
    before_abandon: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// Передача результата операции из рабочего потока ожидающей стороне.
///
/// Рабочий поток всегда сохраняет результат здесь, а сторона ожидания при тайм-ауте под
/// той же блокировкой отказывается от него. Поэтому результат либо доставлен ожидающему,
/// либо попадает в очередь поздних результатов — окна, где он теряется, нет.
enum Handoff {
    /// Ожидающая сторона ждёт результат.
    Waiting,
    /// Результат сохранён рабочим потоком и ещё не забран.
    Done(Result<PilotCallOutcome>),
    /// Ожидающая сторона отказалась от результата (тайм-аут или результат забран).
    Abandoned,
}

impl OpState {
    fn push_late(&self, result: LateOperationResult) {
        let mut queue = lock_ignore_poison(&self.late);
        while queue.len() >= LATE_RESULTS_LIMIT {
            if let Some(dropped) = queue.pop_front() {
                tracing::warn!(
                    command = %dropped.command,
                    id_command = %dropped.id_command,
                    "Сбербанк: очередь поздних результатов переполнена, самый старый результат вытеснен"
                );
            }
        }
        queue.push_back(result);
    }
}

/// Снимает флаг «занято» при любом завершении фоновой операции (в том числе при панике потока).
struct BusyGuard(Arc<OpState>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.gate.phase.store(PHASE_IDLE, Ordering::SeqCst);
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

fn busy_error() -> OpenKkmError {
    OpenKkmError::AcquiringDevice {
        code: "BUSY".to_string(),
        message: "PIN-pad Сбербанка занят предыдущей операцией (возможно, прерванной по тайм-ауту). Дождитесь её завершения и выполните сверку итогов.".to_string(),
    }
}

/// High-level Sberbank UPOS (`pilot_nt`) acquiring driver.
pub struct SberbankDriver {
    config: DeviceConfig,
    settings: SberbankDeviceSettings,
    state: Arc<OpState>,
}

impl SberbankDriver {
    pub fn new(config: DeviceConfig) -> Self {
        let settings = config.sberbank.clone().unwrap_or_default();
        Self {
            config,
            settings,
            state: Arc::new(OpState::default()),
        }
    }

    /// Забирает самый ранний из ещё не забранных результатов операций, завершившихся на PIN-pad
    /// после тайм-аута (по одному за вызов, в порядке завершения).
    pub fn take_late_operation(&self) -> Option<LateOperationResult> {
        lock_ignore_poison(&self.state.late).pop_front()
    }

    /// Есть ли несобранные поздние результаты операций.
    pub fn has_late_results(&self) -> bool {
        !lock_ignore_poison(&self.state.late).is_empty()
    }

    /// Ответ кассе по операции, завершившейся на PIN-pad после тайм-аута.
    ///
    /// Одобрение и явный отказ разбираются так же, как обычный ответ `pilot_nt`; ошибка потока
    /// или противоречивый ответ остаются «исходом неизвестен» с пометкой о сверке.
    fn late_to_response(&self, late: LateOperationResult) -> CommandResponse {
        let num = self.config.num_device;
        let req = CommandRequest {
            command: late.command.clone(),
            id_command: Some(late.id_command.clone()),
            num_device: num,
            amount: late.amount,
            ..Default::default()
        };
        let mut resp = match late.outcome {
            Ok(out) => self.map_outcome(&req, out).unwrap_or_else(|e| {
                CommandResponse::from_error(&late.command, &late.id_command, num, &e)
            }),
            Err(msg) => CommandResponse::from_error(
                &late.command,
                &late.id_command,
                num,
                &OpenKkmError::Indeterminate(format!(
                    "Сбербанк: операция {} завершилась после тайм-аута ошибкой ({msg}); требуется сверка итогов",
                    late.command
                )),
            ),
        };
        resp.amount = late.amount;
        resp.warning = format!(
            "Результат операции получен от PIN-pad Сбербанка в {} — после тайм-аута ответа кассе",
            late.finished_at
        );
        resp
    }

    /// Идёт ли сейчас операция на PIN-pad (в том числе продолжающаяся после тайм-аута).
    pub fn is_busy(&self) -> bool {
        self.state.busy.load(Ordering::SeqCst)
    }

    /// Идёт ли операция, которая может обратиться к PIN-pad: ожидает `pilot_nt` или уже
    /// выполняется в DLL (в том числе в фоне после тайм-аута ответа кассе). Операция,
    /// отменённая по тайм-ауту до старта, не считается: DLL для неё вызвана не будет.
    ///
    /// Поздний результат завершившейся операции кладётся в очередь до снятия «занято»;
    /// сервер забирает его по [`DeviceDriver::has_pending_late_results`], независимо от
    /// этого признака.
    pub fn operation_in_flight(&self) -> bool {
        self.is_busy() && matches!(self.state.gate.phase(), PHASE_PENDING | PHASE_STARTED)
    }

    /// Тайм-аут, который драйвер применит к команде (`None` — команда выполняется без PIN-pad).
    pub fn command_timeout(&self, req: &CommandRequest) -> Option<Duration> {
        effective_command_timeout(&self.settings, req)
    }

    /// Выполняет блокирующую операцию `pilot_nt` в отдельном потоке.
    ///
    /// По тайм-ауту поток не прерывается (это невозможно для вызова в DLL): финансовая операция
    /// возвращает `Indeterminate`, а её фактический результат сохраняется в
    /// [`Self::take_late_result`] и пишется в журнал. Пока операция не завершилась, новые
    /// команды получают ошибку «занято».
    async fn run_blocking<F>(
        &self,
        command: &str,
        id_command: &str,
        amount: Option<f64>,
        financial: bool,
        timeout_ms: u64,
        job: F,
    ) -> Result<PilotCallOutcome>
    where
        F: FnOnce(&OpGate) -> Result<PilotCallOutcome> + Send + 'static,
    {
        if self
            .state
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(busy_error());
        }
        self.state.gate.phase.store(PHASE_PENDING, Ordering::SeqCst);
        let guard = BusyGuard(Arc::clone(&self.state));
        // Канал только будит ожидающую сторону; сам результат передаётся через `handoff`.
        // Закрытие канала без результата — аварийное завершение потока.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handoff = Arc::new(Mutex::new(Handoff::Waiting));
        let worker_handoff = Arc::clone(&handoff);
        let state = Arc::clone(&self.state);
        let cmd = command.to_string();
        let idc = id_command.to_string();

        drop(tokio::task::spawn_blocking(move || {
            let res = job(&state.gate);
            let unsent = {
                let mut slot = lock_ignore_poison(&worker_handoff);
                match *slot {
                    Handoff::Waiting => {
                        *slot = Handoff::Done(res);
                        None
                    }
                    Handoff::Done(_) | Handoff::Abandoned => Some(res),
                }
            };
            let _ = tx.send(());
            if let Some(unsent) = unsent {
                if state.gate.phase() == PHASE_CANCELLED {
                    // Операция не начиналась: кассе уже ответили «не начиналась», DLL не вызывалась.
                    tracing::info!(
                        command = %cmd,
                        id_command = %idc,
                        "Сбербанк: операция отменена по тайм-ауту до вызова pilot_nt"
                    );
                    drop(guard);
                    return;
                }
                match &unsent {
                    Ok(out) => tracing::warn!(
                        command = %cmd,
                        id_command = %idc,
                        exit_code = out.exit_code,
                        r_code = %out.r_code,
                        rrn = %out.rrn,
                        "Сбербанк: операция завершилась на PIN-pad после тайм-аута, требуется сверка"
                    ),
                    Err(e) => tracing::warn!(
                        command = %cmd,
                        id_command = %idc,
                        error = %e,
                        "Сбербанк: операция завершилась ошибкой после тайм-аута"
                    ),
                }
                state.push_late(LateOperationResult {
                    command: cmd,
                    id_command: idc,
                    finished_at: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
                    amount,
                    outcome: unsent.map_err(|e| e.to_string()),
                });
            }
            drop(guard);
        }));

        let waited = tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await;
        #[cfg(test)]
        if waited.is_err() {
            let hook = lock_ignore_poison(&self.state.before_abandon).take();
            if let Some(hook) = hook {
                hook();
            }
        }
        // Результат, сохранённый рабочим потоком (в том числе одновременно с тайм-аутом),
        // доставляется; иначе ожидающая сторона отказывается от него под той же
        // блокировкой — рабочий поток положит его в очередь поздних результатов.
        let delivered = {
            let mut slot = lock_ignore_poison(&handoff);
            match std::mem::replace(&mut *slot, Handoff::Abandoned) {
                Handoff::Done(res) => Some(res),
                Handoff::Waiting | Handoff::Abandoned => None,
            }
        };
        if let Some(res) = delivered {
            return res;
        }
        match waited {
            Ok(Ok(())) => Err(OpenKkmError::Internal(format!(
                "Sberbank worker error: поток операции {command} не передал результат"
            ))),
            Ok(Err(_)) if financial => Err(OpenKkmError::Indeterminate(format!(
                "Сбербанк: поток операции {command} завершился аварийно, исход неизвестен — требуется сверка"
            ))),
            Ok(Err(_)) => Err(OpenKkmError::Internal(format!(
                "Sberbank worker error: поток операции {command} завершился аварийно"
            ))),
            // Тайм-аут до начала операции (pilot_nt занята другим слотом): DLL не вызывалась
            // и вызвана не будет — исход определён.
            Err(_) if self.state.gate.try_cancel() => Err(not_started_error()),
            Err(_) if financial => Err(OpenKkmError::Indeterminate(format!(
                "Сбербанк: операция {command} не завершилась за {} с; операция на PIN-pad ещё может завершиться, требуется сверка",
                timeout_ms / 1000
            ))),
            Err(_) => Err(OpenKkmError::Timeout {
                timeout_ms,
                context: format!("Тайм-аут операции Сбербанк ({command})"),
            }),
        }
    }

    fn map_outcome(&self, req: &CommandRequest, out: PilotCallOutcome) -> Result<CommandResponse> {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;
        let verdict = classify_outcome(is_financial_command(&req.command), &out);

        if verdict == PilotVerdict::Indeterminate {
            let rrn = if out.rrn.is_empty() {
                String::new()
            } else {
                format!(", RRN {}", out.rrn)
            };
            return Err(OpenKkmError::Indeterminate(format!(
                "Сбербанк: противоречивый или неполный результат операции {} (код библиотеки {}, код ответа «{}»{rrn}); операция могла пройти — требуется сверка итогов",
                req.command, out.exit_code, out.r_code
            )));
        }
        let ok = verdict == PilotVerdict::Approved;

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
            if ok {
                "ОДОБРЕНО".to_string()
            } else {
                resp.error.clone()
            }
        } else {
            out.message
        };
        Ok(resp)
    }
}

#[async_trait]
impl DeviceDriver for SberbankDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        let custom = self.settings.pilot_library_path.clone();
        let out = self
            .run_blocking(
                "Init",
                "",
                None,
                false,
                MIN_SERVICE_TIMEOUT_MS * 3,
                move |gate| {
                    with_pilot_gated(gate, custom.as_deref(), |lib| {
                        run_op(lib, &PilotOp::TestPinpad)
                    })
                },
            )
            .await?;
        if out.exit_code != 0 {
            return Err(OpenKkmError::Transport {
                endpoint: "pilot_nt".to_string(),
                message: pinpad_no_link(format!(
                    "PIN-pad Сбербанка не отвечает (TestPinpad код {})",
                    out.exit_code
                )),
            });
        }
        Ok(())
    }

    fn operation_in_flight(&self) -> bool {
        SberbankDriver::operation_in_flight(self)
    }

    fn effective_command_timeout(&self, req: &CommandRequest) -> Option<Duration> {
        self.command_timeout(req)
    }

    fn take_late_result(&mut self) -> Option<CommandResponse> {
        let late = self.take_late_operation()?;
        Some(self.late_to_response(late))
    }

    fn has_pending_late_results(&self) -> bool {
        self.has_late_results()
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        if request.command == "PrintSlipOnTerminal" {
            let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
            resp.print_slip_on_terminal = Some(self.settings.print_slip_on_terminal);
            return Ok(resp);
        }

        let financial = is_financial_command(&request.command);
        // Проверка параметров (сумма, RRN) — до любых обращений к PIN-pad.
        let op = plan_operation(request)?;
        let timeout_ms =
            effective_timeout_ms(request.timeout, self.settings.command_timeout_ms, financial);
        let custom = self.settings.pilot_library_path.clone();

        let outcome = self
            .run_blocking(
                &request.command,
                &id_cmd,
                request.amount,
                financial,
                timeout_ms,
                move |gate| with_pilot_gated(gate, custom.as_deref(), |lib| run_op(lib, &op)),
            )
            .await?;
        self.map_outcome(request, outcome)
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
        if self.is_busy() {
            tracing::warn!(
                "Сбербанк: сброс соединения пропущен — на PIN-pad ещё идёт операция, pilot_nt не выгружается"
            );
            return;
        }
        // `Done()` + выгрузка библиотеки — блокирующие вызовы: выполняем вне async-потока и
        // только если `pilot_nt` никем не занята (try_lock, без ожидания).
        let res = tokio::task::spawn_blocking(|| match PILOT.try_lock() {
            Ok(mut g) => {
                *g = None;
                true
            }
            Err(TryLockError::Poisoned(p)) => {
                *p.into_inner() = None;
                true
            }
            Err(TryLockError::WouldBlock) => false,
        })
        .await;
        if !matches!(res, Ok(true)) {
            tracing::warn!(
                "Сбербанк: сброс соединения пропущен — pilot_nt занята другой операцией"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::config::{DeviceKind, TransportConfig};

    fn cfg() -> DeviceConfig {
        DeviceConfig {
            num_device: 5,
            id_device: "sber-test".to_string(),
            name: "Сбербанк".to_string(),
            kind: DeviceKind::SberbankPilot,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: None,
            dreamkas: None,
            shtrih: None,
            inpas: None,
            sberbank: None,
            scale: None,
            atol_online: None,
        }
    }

    fn outcome(exit_code: i32, r_code: &str) -> PilotCallOutcome {
        PilotCallOutcome {
            exit_code,
            r_code: r_code.to_string(),
            message: String::new(),
            auth_code: "123456".to_string(),
            card_number: String::new(),
            rrn: "000011112222".to_string(),
            trans_date: String::new(),
            trans_number: 7,
            slip: String::new(),
            full_error: String::new(),
        }
    }

    fn req(command: &str, amount: Option<f64>) -> CommandRequest {
        CommandRequest {
            command: command.to_string(),
            num_device: 5,
            amount,
            ..Default::default()
        }
    }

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

    /// Отказ финансовой операции — только ненулевой код библиотеки и корректный двузначный код
    /// отказа хоста; обрезанный, пустой, мусорный код или код одобрения — исход неизвестен.
    #[test]
    fn decline_requires_well_formed_host_decline_code() {
        use PilotVerdict::{Approved, Declined, Indeterminate};
        let table: &[(i32, &str, PilotVerdict)] = &[
            (0, "00", Approved),
            (4, "05", Declined),
            (4, "51", Declined),
            (2000, "91", Declined),
            (4, "Z3", Declined),
            (4, " 05 ", Declined),
            // Обрезанный код ответа.
            (4, "0", Indeterminate),
            (4, "5", Indeterminate),
            // Мусор вместо кода ответа.
            (4, "?", Indeterminate),
            (4, "??", Indeterminate),
            (4, "0?", Indeterminate),
            (4, "\u{FFFD}", Indeterminate),
            (4, "ОК", Indeterminate),
            (4, "a5", Indeterminate),
            (4, "0 5", Indeterminate),
            (4, "005", Indeterminate),
            (4, "", Indeterminate),
            // Ошибка библиотеки вместе с кодом одобрения — противоречие.
            (4, "00", Indeterminate),
            (4, "08", Indeterminate),
            (4, "10", Indeterminate),
            (4, "11", Indeterminate),
            (4, "16", Indeterminate),
            (4, "Y1", Indeterminate),
            (4, "Y3", Indeterminate),
            // Успех библиотеки без кода одобрения.
            (0, "05", Indeterminate),
            (0, "0", Indeterminate),
            (0, "?", Indeterminate),
            (0, "", Indeterminate),
        ];
        let d = SberbankDriver::new(cfg());
        let pay = req("PayByPaymentCard", Some(100.0));
        for &(exit, code, want) in table {
            let out = outcome(exit, code);
            assert_eq!(
                classify_outcome(true, &out),
                want,
                "exit {exit}, r_code {code:?}"
            );
            let mapped = d.map_outcome(&pay, out);
            match want {
                Approved => assert!(
                    matches!(mapped, Ok(ref r) if r.status == ExecuteStatus::Ok),
                    "exit {exit}, r_code {code:?}: {mapped:?}"
                ),
                Declined => assert!(
                    matches!(mapped, Ok(ref r) if r.status == ExecuteStatus::Error),
                    "exit {exit}, r_code {code:?}: {mapped:?}"
                ),
                Indeterminate => assert!(
                    matches!(mapped, Err(OpenKkmError::Indeterminate(_))),
                    "exit {exit}, r_code {code:?}: {mapped:?}"
                ),
            }
        }
    }

    #[test]
    fn contradictory_pilot_answer_is_never_approved() {
        let d = SberbankDriver::new(cfg());
        let pay = req("PayByPaymentCard", Some(100.0));
        // Ошибка библиотеки, но код ответа «00».
        assert!(matches!(
            d.map_outcome(&pay, outcome(4, "00")),
            Err(OpenKkmError::Indeterminate(_))
        ));
        // Успех библиотеки, но код ответа отказа.
        assert!(matches!(
            d.map_outcome(&pay, outcome(0, "05")),
            Err(OpenKkmError::Indeterminate(_))
        ));
        // Успех библиотеки без кода ответа хоста.
        assert!(matches!(
            d.map_outcome(&pay, outcome(0, "")),
            Err(OpenKkmError::Indeterminate(_))
        ));
        // Ошибка без кода ответа (обрыв связи после начала авторизации).
        assert!(matches!(
            d.map_outcome(&pay, outcome(2000, "")),
            Err(OpenKkmError::Indeterminate(_))
        ));
    }

    #[test]
    fn approval_requires_both_success_signs_and_explicit_decline_is_error() -> Result<()> {
        let d = SberbankDriver::new(cfg());
        let pay = req("PayByPaymentCard", Some(100.0));
        let ok = d.map_outcome(&pay, outcome(0, "00"))?;
        assert_eq!(ok.status, ExecuteStatus::Ok);
        let declined = d.map_outcome(&pay, outcome(4, "05"))?;
        assert_eq!(declined.status, ExecuteStatus::Error);
        // Сервисная операция (сверка) без кода ответа — успех.
        let settle = d.map_outcome(&req("Settlement", None), outcome(0, ""))?;
        assert_eq!(settle.status, ExecuteStatus::Ok);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_negative_nan_infinite_and_zero_amounts_before_touching_pinpad() {
        let mut d = SberbankDriver::new(cfg());
        for cmd in [
            "PayByPaymentCard",
            "ReturnPaymentByPaymentCard",
            "CancelPaymentByPaymentCard",
            "AuthorisationByPaymentCard",
            "AuthConfirmationByPaymentCard",
            "EmergencyReversal",
        ] {
            for amt in [-1500.0, f64::NAN, f64::INFINITY, 0.0] {
                let res = d.execute(&req(cmd, Some(amt))).await;
                assert!(
                    matches!(res, Err(OpenKkmError::InvalidRequest(_))),
                    "{cmd} {amt}: {res:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn emergency_reversal_requires_original_amount_and_passes_auth_code() -> Result<()> {
        let mut d = SberbankDriver::new(cfg());
        let res = d.execute(&req("EmergencyReversal", None)).await;
        assert!(matches!(res, Err(OpenKkmError::InvalidRequest(_))));

        let mut r = req("EmergencyReversal", Some(15.5));
        r.universal_id = Some("000011112222;654321;7".to_string());
        assert_eq!(
            plan_operation(&r)?,
            PilotOp::Rollback {
                kopecks: 1550,
                auth_code: Some("654321".to_string())
            }
        );
        Ok(())
    }

    #[test]
    fn rrn_is_parsed_from_canonical_and_positional_universal_id() -> Result<()> {
        let mut r = req("CancelPaymentByPaymentCard", Some(10.0));
        r.universal_id = Some("RN:5;RRN:12345678;AC:777".to_string());
        assert_eq!(
            plan_operation(&r)?,
            PilotOp::Auth {
                t_type: ops::CANCEL,
                kopecks: 1000,
                flags: 0,
                rrn: Some("12345678".to_string())
            }
        );
        let mut r = req("ReturnPaymentByPaymentCard", Some(10.0));
        r.universal_id = Some("000011112222;777;3".to_string());
        assert_eq!(request_rrn(&r).as_deref(), Some("000011112222"));
        r.rrn_code = Some("999".to_string());
        assert_eq!(request_rrn(&r).as_deref(), Some("999"));
        Ok(())
    }

    #[test]
    fn timeout_uses_saturating_math_and_long_default_for_payments() {
        assert_eq!(effective_timeout_ms(Some(u64::MAX), 60_000, true), u64::MAX);
        assert_eq!(
            effective_timeout_ms(None, 60_000, true),
            MIN_FINANCIAL_TIMEOUT_MS
        );
        assert_eq!(effective_timeout_ms(None, 60_000, false), 60_000);
        assert_eq!(
            effective_timeout_ms(Some(1), 60_000, true),
            MIN_SERVICE_TIMEOUT_MS
        );
    }

    #[tokio::test]
    async fn timeout_of_payment_is_indeterminate_and_late_result_is_kept() {
        let d = SberbankDriver::new(cfg());
        let res = d
            .run_blocking("PayByPaymentCard", "id-1", Some(10.0), true, 30, |g| {
                assert!(g.try_start());
                std::thread::sleep(Duration::from_millis(250));
                Ok(outcome(0, "00"))
            })
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );

        // Пока операция на PIN-pad не завершилась — новые операции отклоняются как «занято».
        let busy = d
            .run_blocking("PayByPaymentCard", "id-2", Some(10.0), true, 30, |g| {
                assert!(g.try_start());
                Ok(outcome(0, "00"))
            })
            .await;
        assert!(
            matches!(busy, Err(OpenKkmError::AcquiringDevice { ref code, .. }) if code == "BUSY"),
            "{busy:?}"
        );

        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!d.is_busy());
        let late = d.take_late_operation();
        assert!(
            matches!(late, Some(ref l) if l.id_command == "id-1" && matches!(l.outcome, Ok(ref o) if o.r_code == "00")),
            "результат операции после тайм-аута потерян: {late:?}"
        );
    }

    #[tokio::test]
    async fn late_result_is_exposed_through_device_driver_trait() {
        let mut d = SberbankDriver::new(cfg());
        let res = d
            .run_blocking("PayByPaymentCard", "id-late", Some(10.0), true, 30, |g| {
                assert!(g.try_start());
                std::thread::sleep(Duration::from_millis(200));
                Ok(outcome(0, "00"))
            })
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
        assert!(DeviceDriver::take_late_result(&mut d).is_none());
        tokio::time::sleep(Duration::from_millis(500)).await;
        let late = DeviceDriver::take_late_result(&mut d);
        assert!(
            matches!(late, Some(ref r) if r.id_command == "id-late"
                && r.status == ExecuteStatus::Ok
                && r.amount == Some(10.0)
                && !r.indeterminate
                && r.warning.contains("после тайм-аута")),
            "{late:?}"
        );
        assert!(DeviceDriver::take_late_result(&mut d).is_none());

        // Противоречивый поздний ответ (код 0 + отказ) остаётся «исходом неизвестен».
        let _ = d
            .run_blocking("PayByPaymentCard", "id-odd", Some(10.0), true, 30, |g| {
                assert!(g.try_start());
                std::thread::sleep(Duration::from_millis(200));
                Ok(outcome(0, "05"))
            })
            .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let odd = DeviceDriver::take_late_result(&mut d);
        assert!(
            matches!(odd, Some(ref r) if r.id_command == "id-odd" && r.indeterminate),
            "{odd:?}"
        );
    }

    /// Гонка: операция завершилась после тайм-аута раньше, чем сервер проверил
    /// `operation_in_flight()`. Признак операции — только «идёт операция», а несобранный
    /// поздний результат сервер видит по `has_pending_late_results()` и забирает.
    #[tokio::test]
    async fn late_result_finished_before_in_flight_check_is_collected() {
        let mut d = SberbankDriver::new(cfg());
        let res = d
            .run_blocking("PayByPaymentCard", "id-race", Some(10.0), true, 20, |g| {
                assert!(g.try_start());
                std::thread::sleep(Duration::from_millis(60));
                Ok(outcome(0, "00"))
            })
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
        for _ in 0..100 {
            if !d.is_busy() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!d.is_busy());
        assert!(!DeviceDriver::operation_in_flight(&d));
        assert!(
            DeviceDriver::has_pending_late_results(&d),
            "несобранный поздний результат не должен быть потерян"
        );
        let mut collected = Vec::new();
        while let Some(late) = DeviceDriver::take_late_result(&mut d) {
            collected.push(late);
        }
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].id_command, "id-race");
        assert!(!DeviceDriver::has_pending_late_results(&d));
        assert!(!DeviceDriver::operation_in_flight(&d));
    }

    /// Ревью: тайм-аут ожидания уже наступил, а операция завершилась до того, как ожидающая
    /// сторона отказалась от результата (получатель ещё жив). Результат не теряется: он либо
    /// доставлен ожидающему, либо лежит в очереди поздних результатов.
    #[tokio::test]
    async fn result_finished_right_after_timeout_is_not_lost() {
        let d = SberbankDriver::new(cfg());
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let job_barrier = Arc::clone(&barrier);
        let state = Arc::clone(&d.state);
        *lock_ignore_poison(&d.state.before_abandon) = Some(Box::new(move || {
            // Тайм-аут сработал: отпускаем операцию и ждём, пока рабочий поток завершится
            // (результат сохранён, «занято» снято) — до решения «не заберу».
            barrier.wait();
            for _ in 0..500 {
                if !state.busy.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }));
        let res = d
            .run_blocking(
                "PayByPaymentCard",
                "id-edge",
                Some(10.0),
                true,
                20,
                move |g| {
                    assert!(g.try_start());
                    job_barrier.wait();
                    Ok(outcome(0, "00"))
                },
            )
            .await;
        assert!(!d.is_busy());
        let late = d.take_late_operation();
        let delivered = matches!(&res, Ok(o) if o.r_code == "00");
        let queued = matches!(&late, Some(l) if l.id_command == "id-edge");
        assert!(
            delivered ^ queued,
            "результат операции потерян или учтён дважды: {res:?} / {late:?}"
        );
    }

    /// Результат, забранный до опроса признака (GetRezult), не оставляет ложной «операции».
    #[tokio::test]
    async fn taken_late_result_clears_in_flight_signal() {
        let mut d = SberbankDriver::new(cfg());
        let _ = d
            .run_blocking("PayByPaymentCard", "id-taken", Some(10.0), true, 20, |g| {
                assert!(g.try_start());
                std::thread::sleep(Duration::from_millis(60));
                Ok(outcome(0, "00"))
            })
            .await;
        for _ in 0..100 {
            if !d.is_busy() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(DeviceDriver::take_late_result(&mut d).is_some());
        assert!(!DeviceDriver::operation_in_flight(&d));
    }

    /// Второй поздний результат не затирает первый, пока тот не забран через GetRezult.
    #[tokio::test]
    async fn late_results_are_queued_not_overwritten() {
        let mut d = SberbankDriver::new(cfg());
        for id in ["id-a", "id-b"] {
            let res = d
                .run_blocking("PayByPaymentCard", id, Some(10.0), true, 20, |g| {
                    assert!(g.try_start());
                    std::thread::sleep(Duration::from_millis(150));
                    Ok(outcome(0, "00"))
                })
                .await;
            assert!(
                matches!(res, Err(OpenKkmError::Indeterminate(_))),
                "{res:?}"
            );
            for _ in 0..100 {
                if !d.is_busy() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(!d.is_busy());
        }
        let first = DeviceDriver::take_late_result(&mut d);
        let second = DeviceDriver::take_late_result(&mut d);
        assert!(
            matches!(first, Some(ref r) if r.id_command == "id-a"),
            "{first:?}"
        );
        assert!(
            matches!(second, Some(ref r) if r.id_command == "id-b"),
            "{second:?}"
        );
        assert!(DeviceDriver::take_late_result(&mut d).is_none());
    }

    /// Тайм-аут наступил, пока pilot_nt занята другим слотом: операция не начиналась,
    /// DLL не вызывается и после освобождения библиотеки, исход определён (не Indeterminate).
    #[tokio::test]
    async fn timeout_before_start_never_calls_pilot_and_is_definite() {
        let d = SberbankDriver::new(cfg());
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _g = lock_ignore_poison(&PILOT);
            let _ = locked_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        let _ = locked_rx.recv_timeout(Duration::from_secs(5));

        let called = Arc::new(AtomicBool::new(false));
        let called_c = Arc::clone(&called);
        let res = d
            .run_blocking(
                "PayByPaymentCard",
                "id-wait",
                Some(10.0),
                true,
                50,
                move |gate| {
                    with_pilot_gated(gate, None, |_| {
                        called_c.store(true, Ordering::SeqCst);
                        Ok(outcome(0, "00"))
                    })
                },
            )
            .await;
        assert!(
            matches!(&res, Err(OpenKkmError::AcquiringDevice { code, message })
                if code == "NOT_STARTED" && message.contains("не начиналась")),
            "{res:?}"
        );
        assert!(
            !d.operation_in_flight(),
            "отменённая до старта операция не идёт"
        );

        let _ = release_tx.send(());
        let _ = holder.join();
        for _ in 0..100 {
            if !d.is_busy() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!d.is_busy());
        assert!(
            !called.load(Ordering::SeqCst),
            "pilot_nt вызвана после тайм-аута"
        );
        assert!(d.take_late_operation().is_none());
    }

    /// После тайм-аута операция продолжается на PIN-pad — драйвер сообщает об этом серверу.
    #[tokio::test]
    async fn background_operation_is_reported_in_flight() {
        let d = SberbankDriver::new(cfg());
        assert!(!DeviceDriver::operation_in_flight(&d));
        let res = d
            .run_blocking("PayByPaymentCard", "id-bg", Some(10.0), true, 30, |g| {
                assert!(g.try_start());
                std::thread::sleep(Duration::from_millis(300));
                Ok(outcome(0, "00"))
            })
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::Indeterminate(_))),
            "{res:?}"
        );
        assert!(DeviceDriver::operation_in_flight(&d));
        for _ in 0..100 {
            if !d.is_busy() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!DeviceDriver::operation_in_flight(&d));
        let late = d.take_late_operation();
        assert!(
            matches!(late, Some(ref l) if l.amount == Some(10.0)),
            "{late:?}"
        );
    }

    /// Фактический тайм-аут драйвера: минимум 180 с для оплаты без Timeout, Timeout запроса
    /// имеет приоритет, команда без PIN-pad — без тайм-аута.
    #[test]
    fn effective_command_timeout_matches_driver_timeout() {
        let d = SberbankDriver::new(cfg());
        let pay = req("PayByPaymentCard", Some(10.0));
        assert_eq!(
            DeviceDriver::effective_command_timeout(&d, &pay),
            Some(Duration::from_millis(MIN_FINANCIAL_TIMEOUT_MS))
        );
        let mut pay30 = pay.clone();
        pay30.timeout = Some(30);
        assert_eq!(
            DeviceDriver::effective_command_timeout(&d, &pay30),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            DeviceDriver::effective_command_timeout(&d, &req("PrintSlipOnTerminal", None)),
            None
        );
    }

    #[test]
    fn late_results_queue_is_bounded() {
        let state = OpState::default();
        for i in 0..(LATE_RESULTS_LIMIT + 5) {
            state.push_late(LateOperationResult {
                command: "PayByPaymentCard".into(),
                id_command: format!("id-{i}"),
                finished_at: String::new(),
                amount: None,
                outcome: Err("x".into()),
            });
        }
        let queue = lock_ignore_poison(&state.late);
        assert_eq!(queue.len(), LATE_RESULTS_LIMIT);
        assert_eq!(queue.front().map(|r| r.id_command.as_str()), Some("id-5"));
    }

    /// Ненулевой код возврата rollback_trx — не код ответа банка: исход отмены неизвестен.
    #[test]
    fn rollback_error_code_is_not_treated_as_bank_decline() -> Result<()> {
        let d = SberbankDriver::new(cfg());
        let rev = req("EmergencyReversal", Some(10.0));
        for code in [1, 4, 2000, -1] {
            let out = simple_outcome(code, "ok", format!("Ошибка rollback_trx (код {code})"));
            assert_eq!(out.exit_code, code);
            assert!(out.r_code.is_empty(), "код {code} попал в r_code");
            assert_eq!(classify_outcome(true, &out), PilotVerdict::Indeterminate);
            assert!(matches!(
                d.map_outcome(&rev, out),
                Err(OpenKkmError::Indeterminate(_))
            ));
        }
        let done = d.map_outcome(
            &rev,
            simple_outcome(0, "Аварийная отмена выполнена", String::new()),
        )?;
        assert_eq!(done.status, ExecuteStatus::Ok);
        // Сервисная проверка PIN-pad с ошибкой — обычная ошибка, не «неизвестный исход».
        let test = d.map_outcome(
            &req("DeviceTest", None),
            simple_outcome(3, "ok", "PIN-pad не отвечает (код 3)".into()),
        )?;
        assert_eq!(test.status, ExecuteStatus::Error);
        Ok(())
    }

    #[test]
    fn pinpad_no_link_has_steps_without_card_data() {
        let text = pinpad_no_link("PIN-pad не отвечает (код 3)".into());
        assert!(
            text.starts_with(
                "PIN-pad не отвечает (код 3). Что сделать: 1) проверьте питание и кабель PIN-pad"
            ),
            "{text}"
        );
        assert!(text.contains("перезагрузите PIN-pad"), "{text}");
        let resp = CommandResponse::from_error(
            "DeviceTest",
            "id",
            1,
            &OpenKkmError::Transport {
                endpoint: "pilot_nt".into(),
                message: text,
            },
        );
        assert!(
            resp.message.starts_with("Что сделать: 1) "),
            "{}",
            resp.message
        );
    }

    /// Автопоиск pilot_nt — только абсолютные пути из штатных каталогов установки.
    #[test]
    fn auto_search_uses_only_absolute_trusted_paths() {
        let auto = candidate_pilot_paths(None);
        assert!(!auto.is_empty());
        for p in &auto {
            let s = p.to_string_lossy();
            assert!(native_path::check_library_path(p).is_ok(), "{s}");
            #[cfg(windows)]
            assert!(
                [
                    r"C:\Program Files\",
                    r"C:\Program Files (x86)\",
                    r"C:\sc552\",
                    r"C:\Sberbank\",
                    r"C:\upos\"
                ]
                .iter()
                .any(|r| s.starts_with(r)),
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
    }

    /// Голое имя, относительный и UNC-путь отклоняются до вызова загрузчика ОС.
    #[test]
    fn load_rejects_bare_relative_and_unc_paths() {
        for bad in [
            "pilot_nt.dll",
            "libpilot_nt.so",
            r"sc552\pilot_nt.dll",
            r"\\server\share\pilot_nt.dll",
        ] {
            assert!(
                matches!(
                    PilotLibrary::try_load_one(Path::new(bad)),
                    Err(OpenKkmError::InvalidRequest(_))
                ),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn reset_and_probe_never_block_or_unload_while_pilot_is_in_use() {
        let mut d = SberbankDriver::new(cfg());
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _g = lock_ignore_poison(&PILOT);
            let _ = locked_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        let _ = locked_rx.recv_timeout(Duration::from_secs(5));

        let reset = tokio::time::timeout(Duration::from_millis(500), d.reset_connection()).await;
        assert!(
            reset.is_ok(),
            "reset_connection заблокировался на занятой pilot_nt"
        );

        let started = std::time::Instant::now();
        let _info = probe_driver_info(None);
        assert!(started.elapsed() < Duration::from_millis(500));

        let _ = release_tx.send(());
        let _ = holder.join();
    }
}
