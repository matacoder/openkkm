use chrono::{DateTime, Utc};
use openkkm_core::config::UpdateConfig;
use openkkm_core::{OpenKkmError, Result};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{watch, RwLock};

/// Публичный ключ Ed25519 (32 байта), которым подписывается `SHA256SUMS.txt` релиза.
///
/// Начиная с `v0.9.4` ключ встроен в программу (проверено на боевой подписи `v0.9.3`):
/// файл `SHA256SUMS.txt.sig` обязателен и обновление без валидной подписи отклоняется
/// (fail-closed). Порядок ротации ключа описан в `docs/RELEASE.md`.
pub const UPDATE_SIGNING_PUBLIC_KEY: Option<[u8; 32]> = Some([
    0xaf, 0x3d, 0x60, 0xc3, 0xa3, 0x23, 0x05, 0x49, 0x8a, 0x44, 0x9d, 0xd5, 0xdf, 0xb9, 0x36, 0x97,
    0xf2, 0x34, 0x63, 0x12, 0x72, 0xc1, 0x33, 0x64, 0xcd, 0x76, 0x09, 0x1e, 0x4c, 0x6e, 0x61, 0xb6,
]);

/// Имя файла контрольных сумм в релизе.
pub const SHA256SUMS_ASSET: &str = "SHA256SUMS.txt";
/// Имя файла отсоединённой подписи Ed25519 для `SHA256SUMS.txt`.
pub const SHA256SUMS_SIG_ASSET: &str = "SHA256SUMS.txt.sig";

/// Код завершения, с которым сервер выходит после самообновления под systemd
/// (`EX_TEMPFAIL`). В юните `packaging/linux/openkkm.service` указано
/// `RestartForceExitStatus=75` и `SuccessExitStatus=75`.
pub const SYSTEMD_RESTART_EXIT_CODE: i32 = 75;

/// Путь к конфигурации digsig Astra Linux (режим замкнутой программной среды).
pub const ASTRA_DIGSIG_CONF: &str = "/etc/digsig/digsig_initramfs.conf";

static RESTART_REQUEST: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Запомнить, что после остановки сервера нужно запустить обновлённый бинарник `exe`.
#[cfg(not(windows))]
fn request_restart(exe: PathBuf) {
    if let Ok(mut slot) = RESTART_REQUEST.lock() {
        *slot = Some(exe);
    }
}

/// Забрать запрос на перезапуск после самообновления (вызывается из `main` после остановки).
pub fn take_restart_request() -> Option<PathBuf> {
    RESTART_REQUEST.lock().ok().and_then(|mut slot| slot.take())
}

/// Как перезапуститься после самообновления.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPlan {
    /// Завершиться с кодом — перезапуск выполнит супервизор (systemd-юнит OpenKKM).
    ExitForSupervisor(i32),
    /// Заменить текущий процесс новым бинарником (`exec`, PID сохраняется).
    ReExec,
}

/// `true`, если процесс запущен systemd как служба (`INVOCATION_ID` или `NOTIFY_SOCKET`).
pub fn running_under_systemd() -> bool {
    ["INVOCATION_ID", "NOTIFY_SOCKET"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

/// Выбор способа перезапуска.
///
/// Под нашим юнитом systemd (`OPENKKM_SUPERVISED=systemd`, `Restart=always`,
/// `RestartForceExitStatus=75`) процесс завершается с кодом 75 и systemd поднимает новую
/// версию. В остальных случаях — в том числе под чужим юнитом systemd или XDG-автозапуском,
/// где перезапуск не гарантирован, — процесс заменяет себя через `exec`: PID сохраняется,
/// поэтому это корректно и под любым супервизором.
pub fn restart_plan(under_systemd: bool, supervised_env: Option<&str>) -> RestartPlan {
    if under_systemd && supervised_env.is_some_and(|v| v.trim().eq_ignore_ascii_case("systemd")) {
        RestartPlan::ExitForSupervisor(SYSTEMD_RESTART_EXIT_CODE)
    } else {
        RestartPlan::ReExec
    }
}

/// Перезапуск после самообновления (Linux/Unix). На Windows перезапуск выполняет помощник
/// `openkkm-update-*.cmd`, поэтому функция ничего не делает.
pub fn restart_after_update(exe: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let supervised = std::env::var("OPENKKM_SUPERVISED").ok();
        match restart_plan(running_under_systemd(), supervised.as_deref()) {
            RestartPlan::ExitForSupervisor(code) => {
                tracing::info!(
                    code,
                    "Обновление установлено, завершаемся для перезапуска systemd"
                );
                std::process::exit(code);
            }
            RestartPlan::ReExec => {
                tracing::info!(exe = %exe.display(), "Обновление установлено, перезапускаем процесс");
                let err = std::process::Command::new(exe)
                    .args(std::env::args_os().skip(1))
                    .exec();
                tracing::error!(error = %err, "Не удалось перезапустить OpenKKM после обновления — запустите его вручную");
                std::process::exit(1);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = exe;
    }
}

/// Разбор `/etc/digsig/digsig_initramfs.conf`: `true`, если включён контроль подписи
/// исполняемых файлов ELF (`DIGSIG_ELF_MODE=1`, режим ЗПС Astra Linux).
pub fn digsig_elf_mode_enabled(conf: &str) -> bool {
    conf.lines().any(|line| {
        let line = line.split('#').next().unwrap_or_default().trim();
        line.split_once('=').is_some_and(|(k, v)| {
            k.trim() == "DIGSIG_ELF_MODE" && v.trim().trim_matches(['"', '\'']) == "1"
        })
    })
}

/// `true`, если в системе включён режим замкнутой программной среды Astra Linux.
pub fn astra_closed_environment_enabled() -> bool {
    std::fs::read_to_string(ASTRA_DIGSIG_CONF).is_ok_and(|c| digsig_elf_mode_enabled(&c))
}

/// Можно ли создать файл в каталоге (переименование бинарника требует записи в каталог).
fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".openkkm-write-test-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Причина, по которой самостоятельная установка обновления невозможна (только уведомление).
pub fn self_install_block_reason(
    self_install: bool,
    closed_environment: bool,
    exe_dir: Option<&Path>,
    exe_dir_writable: bool,
) -> Option<String> {
    if !self_install {
        return Some(
            "Самостоятельная установка обновлений отключена (updater.self_install = false): \
             установите новую версию вручную или пакетом."
                .into(),
        );
    }
    if closed_environment {
        return Some(
            "Включён режим замкнутой программной среды Astra Linux (DIGSIG_ELF_MODE=1): \
             неподписанный бинарник не запустится. Подпишите новую версию ключом организации \
             (bsign) и установите её вручную — см. docs/LINUX.md."
                .into(),
        );
    }
    if let Some(dir) = exe_dir {
        if !exe_dir_writable {
            return Some(format!(
                "Каталог программы {} недоступен для записи пользователю сервера: \
                 обновите OpenKKM пакетом или скриптом packaging/linux/install.sh.",
                dir.display()
            ));
        }
    }
    None
}

/// Найти ожидаемую сумму SHA-256 для `asset_name` в тексте `SHA256SUMS.txt`
/// (формат `sha256sum`: `<64 hex> [*]<имя>`).
pub fn expected_sha256_for(sums_txt: &str, asset_name: &str) -> Option<String> {
    sums_txt.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let fname = parts.next()?.trim_start_matches('*');
        (fname.eq_ignore_ascii_case(asset_name)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
    })
}

fn decode_signature(raw: &[u8]) -> Option<Vec<u8>> {
    use base64::Engine;
    if raw.len() == 64 {
        return Some(raw.to_vec());
    }
    let text = std::str::from_utf8(raw).ok()?.trim();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text)
        .ok()?;
    (bytes.len() == 64).then_some(bytes)
}

fn integrity_error(message: impl Into<String>) -> OpenKkmError {
    OpenKkmError::Protocol {
        protocol: "Updater".to_string(),
        message: message.into(),
    }
}

/// Проверка подписи Ed25519 файла `SHA256SUMS.txt`.
///
/// `Ok(true)` — подпись проверена; `Ok(false)` — ключ не задан и проверка пропущена.
pub fn verify_sums_signature(
    sums: &[u8],
    signature: Option<&[u8]>,
    public_key: Option<&[u8; 32]>,
) -> Result<bool> {
    let Some(key) = public_key else {
        return Ok(false);
    };
    let sig = signature.ok_or_else(|| {
        integrity_error(format!(
            "В релизе нет подписи {SHA256SUMS_SIG_ASSET} — обновление отклонено"
        ))
    })?;
    let sig = decode_signature(sig).ok_or_else(|| {
        integrity_error(format!(
            "Подпись {SHA256SUMS_SIG_ASSET} повреждена — обновление отклонено"
        ))
    })?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(sums, &sig)
        .map_err(|_| {
            integrity_error(format!(
                "Подпись {SHA256SUMS_ASSET} не прошла проверку — обновление отклонено"
            ))
        })?;
    Ok(true)
}

/// Полная проверка целостности загруженного бинарника (fail-closed):
/// подпись `SHA256SUMS.txt` (если вшит ключ) и обязательное совпадение SHA-256.
/// Возвращает фактическую сумму SHA-256.
pub fn verify_release_integrity(
    binary: &[u8],
    asset_name: &str,
    sums: Option<&[u8]>,
    signature: Option<&[u8]>,
    public_key: Option<&[u8; 32]>,
) -> Result<String> {
    let sums = sums.ok_or_else(|| {
        integrity_error(format!(
            "В релизе нет файла {SHA256SUMS_ASSET} — обновление без проверки целостности отклонено"
        ))
    })?;
    if !verify_sums_signature(sums, signature, public_key)? {
        tracing::warn!(
            "Ключ подписи обновлений не задан: подпись {SHA256SUMS_ASSET} не проверяется, только SHA-256"
        );
    }
    let text = std::str::from_utf8(sums)
        .map_err(|_| integrity_error(format!("Файл {SHA256SUMS_ASSET} повреждён")))?;
    let expected = expected_sha256_for(text, asset_name).ok_or_else(|| {
        integrity_error(format!(
            "В {SHA256SUMS_ASSET} нет суммы для {asset_name} — обновление отклонено"
        ))
    })?;
    let actual = sha256_hex(binary);
    if actual != expected {
        return Err(integrity_error(format!(
            "Несовпадение SHA-256 обновления: ожидалось {expected}, получено {actual}"
        )));
    }
    Ok(actual)
}

fn is_update_artifact(name: &str) -> bool {
    let s = name.to_ascii_lowercase();
    s.starts_with("openkkm")
        && (s.ends_with(".exe.bak")
            || s.ends_with(".exe.new")
            || (s.contains(".old.") && s.ends_with(".exe")))
}

/// Записать файл, которого ещё нет (`create_new`), и сбросить его на диск.
fn write_new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let res = f.write_all(bytes).and_then(|()| f.sync_all());
    if res.is_err() {
        drop(f);
        let _ = std::fs::remove_file(path);
    }
    res
}

/// Права на запуск нового бинарника (0755) и проверка, что он запускается и сообщает
/// версию релиза (`--version`). Любая ошибка отменяет установку.
#[cfg(unix)]
async fn prepare_unix_binary(new_exe: &Path, release_tag: Option<&str>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(new_exe, std::fs::Permissions::from_mode(0o755)).map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось выставить права на запуск нового бинарника ({}): {e}. Обновление отменено",
            new_exe.display()
        ))
    })?;
    let Some(tag) = release_tag else {
        return Err(OpenKkmError::Storage(
            "Неизвестна версия релиза — проверить новый бинарник нельзя. Обновление отменено"
                .into(),
        ));
    };
    verify_binary_version(new_exe, tag, Duration::from_secs(15)).await
}

/// Новый бинарник запускается с `--version` и сообщает версию релиза `tag` (без «v»).
#[cfg_attr(not(unix), allow(dead_code))]
async fn verify_binary_version(exe: &Path, tag: &str, limit: Duration) -> Result<()> {
    let expected = tag.trim().trim_start_matches('v');
    let fail = |reason: String| {
        OpenKkmError::Storage(format!(
            "Новый бинарник не прошёл проверку запуска: {reason}. Обновление отменено"
        ))
    };
    let run = tokio::process::Command::new(exe)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(limit, run)
        .await
        .map_err(|_| fail(format!("нет ответа на --version за {} с", limit.as_secs())))?
        .map_err(|e| fail(format!("не запускается ({e})")))?;
    if !out.status.success() {
        return Err(fail(format!("--version завершился с кодом {}", out.status)));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let reported = text.split_whitespace().last().unwrap_or_default();
    if reported != expected {
        return Err(fail(format!(
            "сообщает версию «{}», ожидалась {expected}",
            text.trim()
        )));
    }
    Ok(())
}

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
        if is_update_artifact(&name.to_string_lossy())
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Сколько помощник обновления ждёт штатного завершения прежнего процесса, прежде чем
/// записать в журнал, что остановка затянулась. Не меньше наибольшего срока штатной
/// остановки: ожидание принятых команд (до [`crate::manager::SHUTDOWN_DRAIN_LIMIT`],
/// например асинхронная проверка связи с терминалом или оплата с вводом ПИН-кода), затем
/// остановка HTTP и устройств — с запасом.
pub const UPDATE_HELPER_EXIT_WAIT: Duration =
    Duration::from_secs(crate::manager::SHUTDOWN_DRAIN_LIMIT.as_secs() + 120);
/// Как часто помощник пишет в журнал, что прежний процесс всё ещё не завершился.
pub const UPDATE_HELPER_LOG_EVERY: Duration = Duration::from_secs(600);
/// Сколько помощник ждёт прежний процесс всего. Пока процесс жив, запускать новый
/// экземпляр нельзя (каталог данных занят); по истечении срока помощник завершается с
/// записью в журнал — прежний процесс при этом всё ещё работает.
pub const UPDATE_HELPER_GIVE_UP: Duration = Duration::from_secs(24 * 3600);
/// Период проверки прежнего процесса.
const UPDATE_HELPER_POLL: Duration = Duration::from_secs(1);

/// Сроки ожидания прежнего процесса помощником обновления.
#[derive(Debug, Clone, Copy)]
pub struct ExitWaitLimits {
    /// После этого срока ожидание считается затянувшимся (запись в журнал).
    pub warn_after: Duration,
    /// Период повторных записей в журнал после `warn_after`.
    pub log_every: Duration,
    /// Предельный срок ожидания.
    pub give_up: Duration,
    /// Период проверки процесса.
    pub poll: Duration,
}

impl Default for ExitWaitLimits {
    fn default() -> Self {
        Self {
            warn_after: UPDATE_HELPER_EXIT_WAIT,
            log_every: UPDATE_HELPER_LOG_EVERY,
            give_up: UPDATE_HELPER_GIVE_UP,
            poll: UPDATE_HELPER_POLL,
        }
    }
}

/// Итог ожидания прежнего процесса.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldProcessExit {
    /// Завершился в срок штатной остановки.
    InTime,
    /// Завершился позже `warn_after` (это записано в журнал).
    Late,
    /// Не завершился за `give_up`.
    StillRunning,
}

/// Ожидание завершения прежнего процесса. `alive` — жив ли процесс, `elapsed` — сколько
/// прошло с начала ожидания, `sleep` — пауза, `log(уровень, текст)` — запись в журнал.
/// Затянувшееся ожидание не прекращается молча: оно пишется в журнал, а ожидание
/// продолжается до `give_up`.
pub fn wait_for_old_process(
    limits: &ExitWaitLimits,
    alive: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    sleep: &mut dyn FnMut(Duration),
    log: &mut dyn FnMut(&str, &str),
) -> OldProcessExit {
    let mut late = false;
    let mut next_log = limits.warn_after;
    loop {
        if !alive() {
            if late {
                log(
                    "WARN",
                    &format!(
                        "Помощник обновления: прежний процесс OpenKKM завершился через {} с — \
                         обновление применяется",
                        elapsed().as_secs()
                    ),
                );
                return OldProcessExit::Late;
            }
            return OldProcessExit::InTime;
        }
        let waited = elapsed();
        if waited >= limits.give_up {
            log(
                "ERROR",
                &format!(
                    "Помощник обновления: прежний процесс OpenKKM не завершился за {} с — \
                     обновление не применено, прежняя версия продолжает работать. \
                     Перезапустите OpenKKM вручную",
                    waited.as_secs()
                ),
            );
            return OldProcessExit::StillRunning;
        }
        if waited >= next_log {
            late = true;
            log(
                "ERROR",
                &format!(
                    "Помощник обновления: прежний процесс OpenKKM не завершился за {} с \
                     (штатная остановка ждёт принятые команды) — ожидание продолжается; после \
                     его завершения будет запущена новая версия",
                    waited.as_secs()
                ),
            );
            next_log = waited + limits.log_every;
        }
        sleep(limits.poll);
    }
}

/// Что запустил помощник обновления после замены файла.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwapOutcome {
    /// Запущена новая версия.
    NewStarted,
    /// Новая версия не установлена или не запустилась — запущена прежняя.
    OldRestarted(String),
    /// Восстановить рабочий файл не удалось — запущена резервная копия прежней версии.
    RecoveryStarted(String),
    /// Ничего запустить не удалось.
    NothingStarted(String),
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Замена бинарника после завершения прежнего процесса: резервная копия `current`
/// (`.bak`), перенос `new` на место `current`, запуск. Если перенос или запуск не удались,
/// восстанавливается и запускается прежняя версия: при любом исходе запускается
/// хотя бы один экземпляр, если это вообще возможно.
pub fn apply_update_swap(
    current: &Path,
    new: &Path,
    launch: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> SwapOutcome {
    let backup = with_suffix(current, ".bak");
    let start_old = |reason: String, launch: &mut dyn FnMut(&Path) -> std::io::Result<()>| {
        match launch(current) {
            Ok(()) => SwapOutcome::OldRestarted(reason),
            Err(e) => {
                SwapOutcome::NothingStarted(format!("{reason}; прежняя версия не запустилась: {e}"))
            }
        }
    };
    if let Err(e) = std::fs::copy(current, &backup) {
        return start_old(format!("не удалось сохранить резервную копию: {e}"), launch);
    }
    if let Err(e) = std::fs::rename(new, current) {
        if current.is_file() {
            return start_old(format!("не удалось заменить исполняемый файл: {e}"), launch);
        }
    } else {
        match launch(current) {
            Ok(()) => return SwapOutcome::NewStarted,
            Err(e) => {
                let reason = format!("новая версия не запустилась: {e}");
                if std::fs::copy(&backup, current).is_ok() {
                    return start_old(reason, launch);
                }
                return start_recovery(&backup, current, reason, launch);
            }
        }
    }
    // Файла `current` нет (перенос не удался после удаления): восстановить из копии.
    let reason = "исполняемый файл отсутствует после неудачной замены".to_owned();
    if std::fs::copy(&backup, current).is_ok() {
        return start_old(reason, launch);
    }
    start_recovery(&backup, current, reason, launch)
}

fn start_recovery(
    backup: &Path,
    current: &Path,
    reason: String,
    launch: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> SwapOutcome {
    let recovery = with_suffix(current, ".recovery.exe");
    match std::fs::copy(backup, &recovery).and_then(|_| launch(&recovery)) {
        Ok(()) => SwapOutcome::RecoveryStarted(reason),
        Err(e) => {
            SwapOutcome::NothingStarted(format!("{reason}; резервная копия не запустилась: {e}"))
        }
    }
}

/// Путь копии сервера, которая работает помощником обновления (удаляется при следующем
/// запуске сервера как остаток обновления).
#[cfg(windows)]
fn update_helper_path(current_exe: &Path, pid: u32) -> PathBuf {
    let stem = current_exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "openkkm-server".into());
    current_exe.with_file_name(format!("{stem}.old.update-helper-{pid}.exe"))
}

/// Помощник обновления (Windows, подкоманда `update-helper`): ждёт завершения прежнего
/// процесса `pid` (штатная остановка — до [`UPDATE_HELPER_EXIT_WAIT`]; затянувшееся
/// ожидание пишется в журнал и продолжается), затем заменяет `current` на `new` и
/// запускает сервер с `args`. Каждый исход пишется в журнал `log_dir`.
#[cfg(windows)]
pub fn run_update_helper(
    pid: u32,
    current: &Path,
    new: &Path,
    log_dir: Option<PathBuf>,
    args: &[String],
) -> i32 {
    use std::os::windows::process::CommandExt;
    use sysinfo::{Pid, ProcessesToUpdate, System};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let log_dir = log_dir.or_else(|| current.parent().map(|d| d.join("logs")));
    let audit = crate::audit_log::AuditLogger::open_dir(log_dir);
    let mut log = |level: &str, msg: &str| {
        match level {
            "ERROR" => tracing::error!("{msg}"),
            _ => tracing::warn!("{msg}"),
        }
        audit.log_system(level, msg);
    };
    // Процесс узнаётся по PID и времени запуска: PID, освободившийся и занятый другим
    // процессом, не считается прежним сервером.
    let pid = Pid::from_u32(pid);
    let mut sys = System::new();
    let mut start_time = || {
        sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        sys.process(pid).map(|p| p.start_time())
    };
    let original = start_time();
    let mut alive = || original.is_some() && start_time() == original;
    let began = std::time::Instant::now();
    let exit = wait_for_old_process(
        &ExitWaitLimits::default(),
        &mut alive,
        &mut || began.elapsed(),
        &mut std::thread::sleep,
        &mut log,
    );
    if exit == OldProcessExit::StillRunning {
        log(
            "ERROR",
            &format!(
                "Помощник обновления: новая версия оставлена в {} и не установлена",
                new.display()
            ),
        );
        return 1;
    }
    let mut launch = |exe: &Path| {
        std::process::Command::new(exe)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(drop)
    };
    match apply_update_swap(current, new, &mut launch) {
        SwapOutcome::NewStarted => {
            audit.log_system("INFO", "Помощник обновления: новая версия OpenKKM запущена");
            0
        }
        SwapOutcome::OldRestarted(reason) => {
            log(
                "ERROR",
                &format!("Обновление не применено ({reason}) — запущена прежняя версия OpenKKM"),
            );
            1
        }
        SwapOutcome::RecoveryStarted(reason) => {
            log(
                "ERROR",
                &format!(
                    "Обновление не применено ({reason}) — запущена резервная копия прежней версии \
                     OpenKKM. Переустановите OpenKKM"
                ),
            );
            1
        }
        SwapOutcome::NothingStarted(reason) => {
            log(
                "ERROR",
                &format!(
                    "Обновление не применено ({reason}) — OpenKKM НЕ ЗАПУЩЕН. Запустите \
                     {} вручную",
                    current.display()
                ),
            );
            1
        }
    }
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

/// Запуск помощника обновления — копии текущего сервера с подкомандой `update-helper`.
#[cfg(windows)]
fn spawn_windows_update_helper(
    current_exe: &Path,
    new_exe: &Path,
    log_dir: Option<PathBuf>,
) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let pid = std::process::id();
    let helper = update_helper_path(current_exe, pid);
    std::fs::copy(current_exe, &helper).map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось подготовить помощник автообновления: {e}"
        ))
    })?;
    let mut cmd = std::process::Command::new(&helper);
    cmd.arg("update-helper")
        .arg("--pid")
        .arg(pid.to_string())
        .arg("--target")
        .arg(current_exe)
        .arg("--new")
        .arg(new_exe);
    if let Some(dir) = log_dir {
        cmd.arg("--log-dir").arg(dir);
    }
    cmd.arg("--")
        .args(collect_relaunch_args())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| {
            let _ = std::fs::remove_file(&helper);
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
    #[serde(default)]
    pub sha256_sig_url: Option<String>,
    pub checked_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub staged_restart_required: bool,
    pub auto_apply: bool,
    pub auto_apply_only_when_shift_closed: bool,
    pub deferred_until_shift_closed: bool,
    /// Автоустановка отложена до окна обновлений сервера парка.
    #[serde(default)]
    pub deferred_until_update_window: bool,
    /// Окно автоустановки от сервера парка («пн, ср 02:00–05:00 (UTC+3)»).
    #[serde(default)]
    pub update_window: Option<String>,
    /// Почему обновление нельзя установить автоматически (только уведомление).
    #[serde(default)]
    pub install_blocked_reason: Option<String>,
}

impl UpdateStatus {
    fn for_new_check(&self) -> Self {
        Self {
            current_version: self.current_version.clone(),
            checked_at: Some(Utc::now()),
            auto_apply: self.auto_apply,
            auto_apply_only_when_shift_closed: self.auto_apply_only_when_shift_closed,
            staged_restart_required: self.staged_restart_required,
            ..Self::default()
        }
    }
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
            sha256_sig_url: None,
            checked_at: None,
            last_error: None,
            staged_restart_required: false,
            auto_apply: false,
            auto_apply_only_when_shift_closed: true,
            deferred_until_shift_closed: false,
            deferred_until_update_window: false,
            update_window: None,
            install_blocked_reason: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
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

/// Файл сервера в релизе: только точное совпадение имени (без учёта регистра) с одним из
/// `candidates`, первый кандидат — предпочтительный. В релизе лежат и другие программы
/// (`openkkm-fleet-server-*`, пакеты), поэтому поиск по префиксу или подстроке недопустим.
fn select_binary_asset<'a>(
    assets: &'a [GithubAsset],
    candidates: &[&str],
) -> Option<&'a GithubAsset> {
    candidates
        .iter()
        .find_map(|c| assets.iter().find(|a| a.name.eq_ignore_ascii_case(c)))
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

/// Причина блокировки автоустановки для текущего процесса и конфигурации.
fn install_block_reason_for(cfg: &UpdateConfig) -> Option<String> {
    #[cfg(unix)]
    {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let writable = exe_dir.as_deref().is_some_and(dir_is_writable);
        self_install_block_reason(
            cfg.self_install,
            astra_closed_environment_enabled(),
            exe_dir.as_deref(),
            writable,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = dir_is_writable;
        self_install_block_reason(cfg.self_install, false, None, true)
    }
}

/// Сколько установка обновления ждёт завершения уже принятых команд `/Execute`.
pub const INSTALL_GATE_WAIT: Duration = Duration::from_secs(5);

/// Текст отказа командам, пришедшим во время установки обновления.
pub const UPDATE_IN_PROGRESS_MESSAGE: &str =
    "Идёт установка обновления OpenKKM — повторите команду после перезапуска сервера";

/// Текст отказа командам, пришедшим во время остановки сервера.
pub const SHUTDOWN_IN_PROGRESS_MESSAGE: &str =
    "Сервер OpenKKM останавливается — повторите команду после его запуска";

const SHUTDOWN_OPERATION_ACTIVE_MESSAGE: &str = "Выполняется фискальная или банковская операция. Дождитесь её завершения и повторите остановку OpenKKM";
const SHUTDOWN_GATE_BUSY_MESSAGE: &str = "OpenKKM уже останавливается или устанавливает обновление";

#[derive(Default)]
struct GateInner {
    installing: std::sync::atomic::AtomicBool,
    /// Сервер останавливается: барьер закрыт до выхода процесса и не открывается снова,
    /// даже если параллельная установка обновления отпустит свою блокировку.
    exiting: std::sync::atomic::AtomicBool,
    entered: std::sync::atomic::AtomicUsize,
    /// Почему барьер закрыт (обновление или остановка) — текст отказа командам.
    reason: Mutex<&'static str>,
}

/// Барьер между установкой обновления и командами `/Execute`.
///
/// Команда входит через [`InstallGate::enter`] и держит разрешение до конца выполнения.
/// Установка закрывает барьер ([`InstallGate::lock`]): новые команды сразу получают отказ
/// «идёт обновление», а установка ждёт завершения уже принятых. Барьер остаётся закрытым,
/// пока жива [`InstallLock`] — до остановки процесса после замены бинарника.
#[derive(Default, Clone)]
pub struct InstallGate {
    inner: Arc<GateInner>,
}

/// Разрешение на выполнение команды; освобождается при уничтожении.
pub struct CommandPermit(Arc<GateInner>);

impl Drop for CommandPermit {
    fn drop(&mut self) {
        self.0
            .entered
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Закрытый барьер установки; при уничтожении команды снова принимаются.
pub struct InstallLock(Arc<GateInner>);

impl Drop for InstallLock {
    fn drop(&mut self) {
        self.0
            .installing
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl InstallGate {
    /// Разрешение на команду; `None` — идёт установка обновления.
    pub fn enter(&self) -> Option<CommandPermit> {
        use std::sync::atomic::Ordering::SeqCst;
        self.inner.entered.fetch_add(1, SeqCst);
        let permit = CommandPermit(Arc::clone(&self.inner));
        if self.inner.installing.load(SeqCst) || self.inner.exiting.load(SeqCst) {
            return None;
        }
        Some(permit)
    }

    /// Закрыть барьер до завершения процесса (остановка сервера): новые команды сразу
    /// получают отказ «сервер останавливается». Уже принятые команды не прерываются —
    /// их завершения ждёт [`crate::manager::DeviceManager::drain_for_shutdown`].
    pub fn close_for_exit(&self) {
        self.inner
            .exiting
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Сколько команд прошло барьер и ещё выполняется.
    pub fn entered(&self) -> usize {
        self.inner.entered.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Закрыть барьер и дождаться завершения принятых команд (не дольше `wait`).
    pub async fn lock(&self, wait: Duration) -> Result<InstallLock> {
        self.lock_for(wait, UPDATE_IN_PROGRESS_MESSAGE).await
    }

    /// Как [`InstallGate::lock`], но новые команды получают отказ с текстом `reason`.
    pub async fn lock_for(&self, wait: Duration, reason: &'static str) -> Result<InstallLock> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.inner.exiting.load(SeqCst) {
            return Err(OpenKkmError::InvalidRequest(
                SHUTDOWN_IN_PROGRESS_MESSAGE.into(),
            ));
        }
        if self.inner.installing.swap(true, SeqCst) {
            return Err(OpenKkmError::InvalidRequest(
                ALREADY_INSTALLING_MESSAGE.into(),
            ));
        }
        if let Ok(mut r) = self.inner.reason.lock() {
            *r = reason;
        }
        let lock = InstallLock(Arc::clone(&self.inner));
        let deadline = tokio::time::Instant::now() + wait;
        while self.inner.entered.load(SeqCst) > 0 {
            if tokio::time::Instant::now() >= deadline {
                return Err(operation_active_error());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(lock)
    }

    /// Текст отказа команде, не прошедшей барьер.
    pub fn refusal_message(&self) -> &'static str {
        if !self.is_installing() && self.inner.exiting.load(std::sync::atomic::Ordering::SeqCst) {
            return SHUTDOWN_IN_PROGRESS_MESSAGE;
        }
        match self.inner.reason.lock() {
            Ok(r) if !r.is_empty() => *r,
            _ => UPDATE_IN_PROGRESS_MESSAGE,
        }
    }

    /// Идёт ли установка обновления.
    pub fn is_installing(&self) -> bool {
        self.inner
            .installing
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Состояние касс, от которого зависит безопасность установки обновления.
pub trait UpdateSafety: Send + Sync {
    /// Хотя бы одна смена открыта или её состояние неизвестно.
    fn shift_open(&self) -> bool;
    /// Выполняется команда или фоновая операция на устройстве (оплата на PIN-pad и т. п.).
    fn operation_active(&self) -> bool;
    /// Каталог журнала сервера (для записей помощника обновления).
    fn log_dir(&self) -> Option<PathBuf> {
        None
    }
}

impl UpdateSafety for crate::manager::DeviceManager {
    fn shift_open(&self) -> bool {
        self.is_any_shift_open()
    }
    /// Любая команда у устройства (в том числе только чтения, например асинхронная
    /// проверка связи с терминалом) и фоновые операции: штатная остановка ждёт их до
    /// [`crate::manager::SHUTDOWN_DRAIN_LIMIT`], и обновление в этот момент оставило бы
    /// сервер остановленным на всё это время.
    fn operation_active(&self) -> bool {
        self.has_active_command() || self.has_device_work()
    }
    fn log_dir(&self) -> Option<PathBuf> {
        self.audit().log_dir().map(Path::to_path_buf)
    }
}

fn operation_active_error() -> OpenKkmError {
    OpenKkmError::InvalidRequest(OPERATION_ACTIVE_MESSAGE.into())
}

fn shift_open_error() -> OpenKkmError {
    OpenKkmError::InvalidRequest(SHIFT_OPEN_MESSAGE.into())
}

/// Ошибка установки: проверить наличие новой версии не удалось.
fn update_check_failed(reason: &str) -> OpenKkmError {
    OpenKkmError::Transport {
        endpoint: "GitHub Releases".into(),
        message: format!("Не удалось проверить обновления: {reason}"),
    }
}

/// Отказ установки из-за состояния касс (смена, операция в полёте, параллельная
/// установка): текст для ответа 409 без служебного префикса ошибки.
pub fn safety_refusal_message(e: &OpenKkmError) -> Option<&str> {
    match e {
        OpenKkmError::InvalidRequest(m)
            if [
                OPERATION_ACTIVE_MESSAGE,
                SHIFT_OPEN_MESSAGE,
                ALREADY_INSTALLING_MESSAGE,
            ]
            .contains(&m.as_str()) =>
        {
            Some(m)
        }
        _ => None,
    }
}

const OPERATION_ACTIVE_MESSAGE: &str =
    "Выполняется фискальная или банковская операция — обновление отложено до её завершения";
const SHIFT_OPEN_MESSAGE: &str =
    "Смена открыта или её состояние неизвестно. Проверьте ККТ перед обновлением.";
const ALREADY_INSTALLING_MESSAGE: &str = "Установка обновления уже выполняется";
const AUTO_APPLY_DISABLED_MESSAGE: &str =
    "Автоустановка обновлений отключена в настройках — замена бинарника отменена";
const OUTSIDE_UPDATE_WINDOW_MESSAGE: &str =
    "Сейчас вне окна обновлений, опубликованного сервером парка, — автоустановка отложена";
const AUTO_APPLY_SETTINGS_CHANGED_MESSAGE: &str =
    "Настройки автоустановки изменились во время установки — замена бинарника отменена";

/// Проверка перед установкой: операции в полёте запрещают её всегда, открытая смена —
/// только без `force`.
fn check_update_safety(force: bool, safety: &dyn UpdateSafety) -> Result<()> {
    if safety.operation_active() {
        return Err(operation_active_error());
    }
    if !force && safety.shift_open() {
        return Err(shift_open_error());
    }
    Ok(())
}

/// Ограничение автоустановки от сервера парка (FLT-01).
#[derive(Debug, Clone)]
enum WindowPolicy {
    /// Без ограничений (мониторинг парка выключен или сервер окна не задал).
    Unrestricted,
    /// Мониторинг включён, ответа сервера парка ещё не было.
    AwaitingFleet,
    Window(openkkm_fleet::window::UpdateWindow),
    /// Сервер парка прислал некорректное окно: автоустановка запрещена в любое время
    /// (безопасный отказ).
    Invalid,
}

impl WindowPolicy {
    /// Ограничение по окну из ответа сервера парка: нет окна — без ограничений,
    /// некорректное окно — запрет.
    fn from_fleet(window: Option<openkkm_fleet::window::UpdateWindow>) -> Self {
        match window {
            None => Self::Unrestricted,
            Some(w) if w.validate().is_ok() => Self::Window(w),
            Some(_) => Self::Invalid,
        }
    }
}

/// Окно автоустановки и поколение отправки «пульса», которой разрешено его менять.
#[derive(Debug, Clone)]
struct WindowState {
    policy: WindowPolicy,
    /// Растёт при каждом применении настроек мониторинга парка
    /// ([`AutoUpdater::begin_fleet_window`]): ответ прежней отправки (прежние сервер,
    /// точка или выключенный мониторинг) окно уже не меняет.
    generation: u64,
}

/// Как обойтись с окном автоустановки при применении настроек мониторинга парка.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetWindowStart {
    /// Мониторинг выключен, не соблюдает окно или настроен неверно — без ограничений.
    Release,
    /// Новый сервер или точка — автоустановка ждёт первого ответа.
    AwaitFirst,
    /// Те же сервер и точка — действует полученное ранее окно.
    Keep,
}

pub struct AutoUpdater {
    config: RwLock<UpdateConfig>,
    status: RwLock<UpdateStatus>,
    http: reqwest::Client,
    gate: InstallGate,
    held: Mutex<Option<InstallLock>>,
    /// Идёт установка (от проверки релиза до замены бинарника): второй вызов сразу
    /// получает отказ, а не скачивает обновление параллельно.
    install_running: Arc<std::sync::atomic::AtomicBool>,
    /// Адрес API релизов (в тестах — локальный сервер).
    releases_api: String,
    /// Окно автоустановки, опубликованное сервером парка (FLT-01); `None` — без ограничений.
    /// Действует только на автоустановку: ручная установка из веб-интерфейса не ограничена.
    update_window: Mutex<WindowState>,
    /// Сколько раз применялись настройки (проверка, что применение — одно на сохранение).
    #[cfg(test)]
    pub(crate) config_applies: std::sync::atomic::AtomicUsize,
}

/// Право на единственную установку обновления; освобождается при уничтожении.
pub struct InstallSlot(Arc<std::sync::atomic::AtomicBool>);

impl Drop for InstallSlot {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Уникальный путь для скачанного бинарника рядом с текущим (`<имя>.<pid>-<n>.exe.new`):
/// параллельные установки не пишут в один файл, а остатки убирает
/// [`cleanup_old_update_artifacts`].
fn unique_download_path(current_exe: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    let stem = current_exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "openkkm-server".into());
    current_exe.with_file_name(format!("{stem}.{}-{n}-{nanos}.exe.new", std::process::id()))
}

impl AutoUpdater {
    /// Занять единственный слот установки; `Err` — установка уже идёт (ответ 409).
    pub fn begin_install(&self) -> Result<InstallSlot> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.gate.is_installing() || self.install_running.swap(true, SeqCst) {
            return Err(OpenKkmError::InvalidRequest(
                ALREADY_INSTALLING_MESSAGE.into(),
            ));
        }
        Ok(InstallSlot(Arc::clone(&self.install_running)))
    }

    /// Барьер установки обновления для обработчика `/Execute`.
    pub fn gate(&self) -> &InstallGate {
        &self.gate
    }

    /// Барьер перед заменой бинарника при автоустановке. Скачивание длится долго: за это
    /// время автообновление или автоустановку могли выключить, а «только при закрытой
    /// смене» — включить. Поэтому настройки перечитываются до и после закрытия барьера;
    /// если автоустановка выключена, замена отменяется, барьер открывается.
    async fn acquire_auto_install_lock(&self, safety: &dyn UpdateSafety) -> Result<InstallLock> {
        let force = self.auto_install_force().await?;
        let lock = self.acquire_install_lock(force, safety).await?;
        // Под барьером — ещё раз: настройки могли измениться, пока ждали команды.
        if self.auto_install_force().await? != force {
            drop(lock);
            return Err(OpenKkmError::InvalidRequest(
                AUTO_APPLY_SETTINGS_CHANGED_MESSAGE.into(),
            ));
        }
        Ok(lock)
    }

    fn with_window<T>(&self, f: impl FnOnce(&mut WindowState) -> T) -> T {
        match self.update_window.lock() {
            Ok(mut w) => f(&mut w),
            Err(e) => f(&mut e.into_inner()),
        }
    }

    fn set_window_policy(&self, policy: WindowPolicy) {
        self.with_window(|w| w.policy = policy);
    }

    fn window_policy(&self) -> WindowPolicy {
        self.with_window(|w| w.policy.clone())
    }

    /// Применение настроек мониторинга парка: новое поколение и начальное окно — одной
    /// операцией под блокировкой окна. Возвращает поколение для
    /// [`Self::set_fleet_update_window`]: окно из ответа отправки прежнего поколения
    /// больше не применяется, даже если её ответ пришёл уже после смены настроек.
    pub async fn begin_fleet_window(&self, start: FleetWindowStart) -> u64 {
        let generation = self.with_window(|w| {
            w.generation = w.generation.wrapping_add(1);
            match start {
                FleetWindowStart::Release => w.policy = WindowPolicy::Unrestricted,
                FleetWindowStart::AwaitFirst => w.policy = WindowPolicy::AwaitingFleet,
                FleetWindowStart::Keep => {}
            }
            w.generation
        });
        if start == FleetWindowStart::Release {
            self.status.write().await.deferred_until_update_window = false;
        }
        generation
    }

    /// Окно из ответа сервера парка от отправки поколения `generation`. Применяется, только
    /// если это поколение действующее (проверка и запись — под одной блокировкой);
    /// `false` — устаревший ответ отброшен.
    pub fn set_fleet_update_window(
        &self,
        generation: u64,
        window: Option<openkkm_fleet::window::UpdateWindow>,
    ) -> bool {
        self.with_window(|w| {
            if w.generation != generation {
                return false;
            }
            w.policy = WindowPolicy::from_fleet(window);
            true
        })
    }

    /// Задать окно автоустановки от сервера парка (`None` — сервер ограничений не задал).
    pub fn set_update_window(&self, window: Option<openkkm_fleet::window::UpdateWindow>) {
        self.set_window_policy(WindowPolicy::from_fleet(window));
    }

    /// Снять ограничение окном сервера парка (мониторинг выключен или окно не соблюдается):
    /// автоустановка больше не считается отложенной до окна.
    pub async fn release_update_window(&self) {
        self.begin_fleet_window(FleetWindowStart::Release).await;
    }

    /// Мониторинг парка включён, но ответа сервера парка ещё не было: автоустановка
    /// откладывается до первого ответа (иначе сразу после запуска она прошла бы вне окна).
    pub fn await_fleet_update_window(&self) {
        self.with_window(|w| {
            w.generation = w.generation.wrapping_add(1);
            w.policy = WindowPolicy::AwaitingFleet;
        });
    }

    /// Текущее окно автоустановки от сервера парка.
    pub fn update_window(&self) -> Option<openkkm_fleet::window::UpdateWindow> {
        match self.window_policy() {
            WindowPolicy::Window(w) => Some(w),
            _ => None,
        }
    }

    /// Разрешает ли окно сервера парка автоустановку в момент `now`.
    pub fn update_window_allows(&self, now: DateTime<Utc>) -> bool {
        match self.window_policy() {
            WindowPolicy::Unrestricted => true,
            WindowPolicy::AwaitingFleet | WindowPolicy::Invalid => false,
            WindowPolicy::Window(w) => w.allows(now),
        }
    }

    fn update_window_label(&self) -> Option<String> {
        match self.window_policy() {
            WindowPolicy::Unrestricted => None,
            WindowPolicy::AwaitingFleet => Some("ожидается от сервера парка".into()),
            WindowPolicy::Invalid => Some(crate::fleet::INVALID_WINDOW_LABEL.into()),
            WindowPolicy::Window(w) => Some(w.describe()),
        }
    }

    /// Разрешена ли автоустановка по актуальным настройкам; `force` — без проверки смены.
    /// Окно сервера парка перепроверяется и перед заменой бинарника: если за время
    /// скачивания окно закрылось, замена отменяется.
    async fn auto_install_force(&self) -> Result<bool> {
        let cfg = self.config.read().await;
        if !cfg.enabled || !cfg.auto_apply {
            return Err(OpenKkmError::InvalidRequest(
                AUTO_APPLY_DISABLED_MESSAGE.into(),
            ));
        }
        if !self.update_window_allows(Utc::now()) {
            return Err(OpenKkmError::InvalidRequest(
                OUTSIDE_UPDATE_WINDOW_MESSAGE.into(),
            ));
        }
        Ok(!cfg.auto_apply_only_when_shift_closed)
    }

    /// Закрыть барьер для новых команд и повторно проверить кассы: после скачивания
    /// могла начаться оплата или открыться смена.
    pub async fn acquire_install_lock(
        &self,
        force: bool,
        safety: &dyn UpdateSafety,
    ) -> Result<InstallLock> {
        // Быстрый отказ, не закрывая барьер для новых команд.
        check_update_safety(force, safety)?;
        let lock = self.gate.lock(INSTALL_GATE_WAIT).await?;
        check_update_safety(force, safety)?;
        Ok(lock)
    }

    /// Подготовка к штатной остановке сервера: закрыть приём новых команд (они получают
    /// отказ «сервер останавливается»), дождаться завершения принятых и повторно проверить
    /// операции в полёте. При успехе барьер остаётся закрытым до выхода процесса; при
    /// отказе приём команд открывается снова, а текст ошибки — для ответа 409.
    pub async fn close_for_shutdown(
        &self,
        safety: &dyn UpdateSafety,
    ) -> std::result::Result<(), &'static str> {
        if safety.operation_active() {
            return Err(SHUTDOWN_OPERATION_ACTIVE_MESSAGE);
        }
        let lock = match self
            .gate
            .lock_for(INSTALL_GATE_WAIT, SHUTDOWN_IN_PROGRESS_MESSAGE)
            .await
        {
            Ok(lock) => lock,
            Err(OpenKkmError::InvalidRequest(m))
                if m == ALREADY_INSTALLING_MESSAGE || m == SHUTDOWN_IN_PROGRESS_MESSAGE =>
            {
                return Err(SHUTDOWN_GATE_BUSY_MESSAGE)
            }
            Err(_) => return Err(SHUTDOWN_OPERATION_ACTIVE_MESSAGE),
        };
        if safety.operation_active() {
            drop(lock);
            return Err(SHUTDOWN_OPERATION_ACTIVE_MESSAGE);
        }
        self.hold_until_exit(lock);
        Ok(())
    }

    /// Держать барьер закрытым до завершения процесса (остановка уже запущена).
    pub fn hold_until_exit(&self, lock: InstallLock) {
        if let Ok(mut slot) = self.held.lock() {
            *slot = Some(lock);
        } else {
            // Отравленный мьютекс: барьер всё равно не должен открыться до выхода.
            std::mem::forget(lock);
        }
    }

    pub fn new(cfg: UpdateConfig) -> Arc<Self> {
        Self::with_releases_api(cfg, "https://api.github.com".into())
    }

    fn with_releases_api(cfg: UpdateConfig, releases_api: String) -> Arc<Self> {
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
            gate: InstallGate::default(),
            held: Mutex::new(None),
            install_running: Arc::default(),
            releases_api,
            update_window: Mutex::new(WindowState {
                policy: WindowPolicy::Unrestricted,
                generation: 0,
            }),
            #[cfg(test)]
            config_applies: Default::default(),
        })
    }

    pub async fn status(&self) -> UpdateStatus {
        let cfg = self.config.read().await.clone();
        let mut st = self.status.read().await.clone();
        st.update_window = self.update_window_label();
        st.auto_apply = cfg.auto_apply;
        st.auto_apply_only_when_shift_closed = cfg.auto_apply_only_when_shift_closed;
        st
    }

    pub async fn config_snapshot(&self) -> UpdateConfig {
        self.config.read().await.clone()
    }

    pub async fn update_config(&self, cfg: UpdateConfig) {
        #[cfg(test)]
        self.config_applies
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
            "{}/repos/{}/releases/latest",
            self.releases_api.trim_end_matches('/'),
            cfg.github_repo.trim_matches('/')
        );

        let previous = self.status.read().await.clone();
        let mut st = previous.for_new_check();

        match self.http.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.json::<GithubRelease>().await {
                Ok(rel) => {
                    let newer = is_newer_version(&st.current_version, &rel.tag_name);
                    let candidates = expected_binary_asset_names();
                    let bin_asset = select_binary_asset(&rel.assets, candidates);
                    let sha_asset = rel
                        .assets
                        .iter()
                        .find(|a| a.name.eq_ignore_ascii_case(SHA256SUMS_ASSET));
                    let sig_asset = rel
                        .assets
                        .iter()
                        .find(|a| a.name.eq_ignore_ascii_case(SHA256SUMS_SIG_ASSET));

                    st.latest_version = Some(rel.tag_name);
                    st.update_available = newer;
                    st.release_url = Some(rel.html_url);
                    st.release_notes =
                        Some(rel.body.unwrap_or_default().chars().take(1200).collect());
                    st.asset_name = bin_asset.map(|a| a.name.clone());
                    st.asset_download_url = bin_asset.map(|a| a.browser_download_url.clone());
                    st.sha256_url = sha_asset.map(|a| a.browser_download_url.clone());
                    st.sha256_sig_url = sig_asset.map(|a| a.browser_download_url.clone());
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

        st.install_blocked_reason = install_block_reason_for(&cfg);
        *self.status.write().await = st.clone();
        st
    }

    async fn fetch(&self, url: &str, what: &str) -> Result<Vec<u8>> {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| OpenKkmError::Transport {
                endpoint: url.to_string(),
                message: format!("Ошибка загрузки {what}: {e}"),
            })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(OpenKkmError::Transport {
                endpoint: url.to_string(),
                message: format!("Ошибка загрузки {what}: сервер вернул HTTP {status}"),
            });
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| OpenKkmError::Transport {
                endpoint: url.to_string(),
                message: format!("Ошибка чтения {what}: {e}"),
            })
    }

    /// Скачать обновление, проверить SHA-256 по `SHA256SUMS.txt` и заменить бинарник.
    ///
    /// Кассы проверяются дважды: до скачивания и непосредственно перед заменой — под
    /// закрытым барьером [`InstallGate`], чтобы оплата или открытие смены во время
    /// скачивания не потерялись. `force` пропускает только проверку смены, но не
    /// операций в полёте. При успешной замене возвращается закрытый барьер: вызывающий
    /// держит его до остановки ([`AutoUpdater::hold_until_exit`]) или отпускает, если
    /// перезапуска не будет.
    pub async fn apply_update(
        &self,
        force: bool,
        safety: &dyn UpdateSafety,
    ) -> Result<(UpdateStatus, Option<InstallLock>)> {
        self.apply_update_with(Some(force), safety).await
    }

    /// Автоустановка: как [`AutoUpdater::apply_update`], но разрешение и режим
    /// (`force`) берутся из актуальных настроек и перечитываются перед заменой бинарника —
    /// выключенная во время скачивания автоустановка отменяет замену.
    pub async fn apply_auto_update(
        &self,
        safety: &dyn UpdateSafety,
    ) -> Result<(UpdateStatus, Option<InstallLock>)> {
        self.apply_update_with(None, safety).await
    }

    /// `manual_force`: `Some(force)` — установка по запросу пользователя, `None` —
    /// автоустановка по настройкам.
    async fn apply_update_with(
        &self,
        manual_force: Option<bool>,
        safety: &dyn UpdateSafety,
    ) -> Result<(UpdateStatus, Option<InstallLock>)> {
        #[cfg(windows)]
        if std::env::args().skip(1).any(|arg| arg == "service") {
            return Err(OpenKkmError::InvalidRequest("Для обновления службы остановите её командой sc.exe stop OpenKKM, замените EXE и выполните sc.exe start OpenKKM".into()));
        }
        // До проверки релиза и скачивания: вторая установка сразу получает отказ.
        let _slot = self.begin_install()?;
        let force = match manual_force {
            Some(force) => force,
            None => self.auto_install_force().await?,
        };
        check_update_safety(force, safety)?;
        let st = self.check_now().await;
        // Проверка не удалась (нет связи, отказ GitHub, неразборчивый ответ) — это не
        // «установлена актуальная версия»: о новой версии ничего не известно.
        if let Some(err) = st.last_error.as_deref() {
            return Err(update_check_failed(err));
        }
        if !st.update_available {
            return Ok((st, None));
        }
        if let Some(reason) = st.install_blocked_reason.clone() {
            return Err(OpenKkmError::InvalidRequest(reason));
        }
        let download_url = st.asset_download_url.clone().ok_or_else(|| {
            OpenKkmError::Storage("В релизе не найден бинарный файл для текущей платформы".into())
        })?;
        let asset_name = st.asset_name.clone().unwrap_or_default();
        // Без файла контрольных сумм обновление не скачиваем вовсе (fail-closed).
        let sha_url = st.sha256_url.clone().ok_or_else(|| {
            integrity_error(format!(
                "В релизе нет файла {SHA256SUMS_ASSET} — обновление без проверки целостности отклонено"
            ))
        })?;

        let bytes = self.fetch(&download_url, "обновления").await?;

        if bytes.len() < 100_000 {
            return Err(OpenKkmError::Protocol {
                protocol: "Updater".to_string(),
                message: "Загруженный файл обновления слишком мал и выглядит повреждённым".into(),
            });
        }

        let sums = self.fetch(&sha_url, SHA256SUMS_ASSET).await?;
        let signature = match (&st.sha256_sig_url, UPDATE_SIGNING_PUBLIC_KEY) {
            (Some(url), Some(_)) => Some(self.fetch(url, SHA256SUMS_SIG_ASSET).await?),
            _ => None,
        };
        let actual_hash = verify_release_integrity(
            &bytes,
            &asset_name,
            Some(&sums),
            signature.as_deref(),
            UPDATE_SIGNING_PUBLIC_KEY.as_ref(),
        )?;
        tracing::info!(sha256 = %actual_hash, "Целостность обновления подтверждена (SHA-256)");

        let current_exe: PathBuf = std::env::current_exe().map_err(|e| {
            OpenKkmError::Storage(format!(
                "Не удалось определить путь к текущему бинарнику: {e}"
            ))
        })?;
        let new_exe = unique_download_path(&current_exe);

        write_new_file(&new_exe, &bytes).map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                OpenKkmError::Storage(
                    "Папка с программой защищена от записи (например, Program Files). Перенесите openkkm-server.exe в папку пользователя (например, C:\\Users\\...\\OpenKKM).".into()
                )
            } else {
                OpenKkmError::Storage(format!("Ошибка записи нового бинарника: {e}"))
            }
        })?;

        // Без прав на запуск или если новый бинарник не запускается и не сообщает версию
        // релиза, рабочий бинарник не заменяется: после перезапуска служба не поднялась бы.
        #[cfg(unix)]
        if let Err(e) = prepare_unix_binary(&new_exe, st.latest_version.as_deref()).await {
            let _ = std::fs::remove_file(&new_exe);
            return Err(e);
        }

        // Повторная проверка под барьером: новые команды с этого момента отклоняются.
        let lock = match manual_force {
            Some(_) => self.acquire_install_lock(force, safety).await,
            None => self.acquire_auto_install_lock(safety).await,
        };
        let lock = match lock {
            Ok(lock) => lock,
            Err(e) => {
                let _ = std::fs::remove_file(&new_exe);
                return Err(e);
            }
        };

        #[cfg(windows)]
        spawn_windows_update_helper(&current_exe, &new_exe, safety.log_dir())?;

        #[cfg(not(windows))]
        {
            let old_exe = current_exe.with_extension(format!("old.{}.exe", std::process::id()));
            std::fs::rename(&current_exe, &old_exe).map_err(|e| {
                OpenKkmError::Storage(format!("Ошибка сохранения предыдущей версии: {e}"))
            })?;
            if let Err(e) = std::fs::rename(&new_exe, &current_exe) {
                std::fs::rename(&old_exe, &current_exe).map_err(|rollback| {
                    OpenKkmError::Storage(format!(
                        "Ошибка обновления: {e}. Ошибка отката: {rollback}"
                    ))
                })?;
                return Err(OpenKkmError::Storage(format!(
                    "Выполнен откат обновления: {e}"
                )));
            }
            request_restart(current_exe.clone());
        }

        let mut updated = self.status.write().await;
        updated.staged_restart_required = true;
        updated.last_error = None;
        tracing::info!(
            version = ?updated.latest_version,
            "OpenKKM binary updated; initiating graceful restart"
        );
        Ok((updated.clone(), Some(lock)))
    }

    pub fn spawn_background_checker(
        self: &Arc<Self>,
        mut shutdown_rx: watch::Receiver<bool>,
        safety: Arc<dyn UpdateSafety>,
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
                        if let Some(reason) = st.install_blocked_reason.as_deref() {
                            tracing::warn!(
                                latest = ?st.latest_version,
                                reason,
                                "Доступно обновление, автоустановка невозможна — только уведомление"
                            );
                        } else {
                            let shift_open = safety.shift_open();
                            let in_window = updater.update_window_allows(Utc::now());
                            updater.status.write().await.deferred_until_update_window = !in_window;
                            if !in_window {
                                tracing::info!(
                                    latest = ?st.latest_version,
                                    window = ?updater.update_window_label(),
                                    "Автоустановка отложена до окна обновлений сервера парка"
                                );
                            } else if cfg.auto_apply_only_when_shift_closed && shift_open {
                                updater.status.write().await.deferred_until_shift_closed = true;
                                tracing::info!(
                                    latest = ?st.latest_version,
                                    "Auto-update deferred because a fiscal shift is currently open"
                                );
                            } else {
                                updater.status.write().await.deferred_until_shift_closed = false;
                                match updater.apply_auto_update(safety.as_ref()).await {
                                    Ok((applied, lock)) if applied.staged_restart_required => {
                                        tracing::info!(
                                            version = ?applied.latest_version,
                                            "Background auto-update applied; triggering graceful restart"
                                        );
                                        if let Some(ref tx) = shutdown_tx {
                                            // Новые команды отклоняются до выхода процесса.
                                            if let Some(lock) = lock {
                                                updater.hold_until_exit(lock);
                                            }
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
                }
                let deferred = {
                    let st = updater.status.read().await;
                    st.deferred_until_shift_closed || st.deferred_until_update_window
                };
                let interval_secs = if deferred {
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
    fn release_with_null_body_is_valid() -> serde_json::Result<()> {
        let release: GithubRelease = serde_json::from_str(
            r#"{"tag_name":"v0.9.6","html_url":"https://openkkm.ru","body":null}"#,
        )?;
        assert!(release.body.is_none());
        Ok(())
    }
    use std::sync::atomic::{AtomicBool, Ordering};

    fn release_assets(names: &[&str]) -> Vec<GithubAsset> {
        names
            .iter()
            .map(|n| GithubAsset {
                name: (*n).to_string(),
                browser_download_url: format!("https://example.invalid/{n}"),
            })
            .collect()
    }

    const WIN_CANDIDATES: &[&str] = &["openkkm-server-windows-x86_64.exe", "openkkm-server.exe"];
    const LINUX_CANDIDATES: &[&str] = &["openkkm-server-linux-x86_64", "openkkm-server"];

    /// В релизе рядом с сервером лежит сервер парка с похожим именем: самообновление
    /// должно выбрать только файл openkkm-server, в каком бы порядке ни шли файлы.
    #[test]
    fn binary_asset_selection_ignores_fleet_server_and_packages() {
        let mut assets = release_assets(&[
            "openkkm-fleet-server-windows-x86_64.exe",
            "openkkm-fleet-server-linux-x86_64",
            "openkkm-fleet_0.9.3_amd64.deb",
            "openkkm-fleet-0.9.3-1.x86_64.rpm",
            "openkkm-linux-x86_64-packaging.tar.gz",
            "openkkm_0.8.1_amd64.deb",
            "openkkm-0.8.1-1.x86_64.rpm",
            "openkkm-server-windows-x86_64.exe",
            "openkkm-server-linux-x86_64",
            "SHA256SUMS.txt",
            "SHA256SUMS.txt.sig",
        ]);
        for _ in 0..2 {
            let win = select_binary_asset(&assets, WIN_CANDIDATES);
            assert_eq!(
                win.map(|a| a.name.as_str()),
                Some("openkkm-server-windows-x86_64.exe")
            );
            let lin = select_binary_asset(&assets, LINUX_CANDIDATES);
            assert_eq!(
                lin.map(|a| a.name.as_str()),
                Some("openkkm-server-linux-x86_64")
            );
            assets.reverse();
        }
        for c in expected_binary_asset_names() {
            assert!(
                !c.contains("fleet"),
                "кандидат {c} указывает на сервер парка"
            );
        }
        let current = select_binary_asset(&assets, expected_binary_asset_names());
        assert!(current.is_none_or(|a| a.name.starts_with("openkkm-server")));
    }

    /// Релиз только с сервером парка (без файла сервера) не даёт файла для обновления.
    #[test]
    fn binary_asset_selection_without_server_asset_is_none() {
        let assets = release_assets(&[
            "openkkm-fleet-server-windows-x86_64.exe",
            "openkkm-fleet-server-linux-x86_64",
            "openkkm-fleet_0.9.3_amd64.deb",
            "openkkm-fleet-0.9.3-1.x86_64.rpm",
            "openkkm-server-linux-x86_64.sig",
            "SHA256SUMS.txt",
        ]);
        assert!(select_binary_asset(&assets, WIN_CANDIDATES).is_none());
        assert!(select_binary_asset(&assets, LINUX_CANDIDATES).is_none());
    }

    /// Предпочтителен первый кандидат, даже если запасное имя идёт в релизе раньше.
    #[test]
    fn binary_asset_selection_prefers_first_candidate() {
        let assets = release_assets(&["openkkm-server", "openkkm-server-linux-x86_64"]);
        let lin = select_binary_asset(&assets, LINUX_CANDIDATES);
        assert_eq!(
            lin.map(|a| a.name.as_str()),
            Some("openkkm-server-linux-x86_64")
        );
    }

    /// Ревью: новый бинарник, который не запускается или не сообщает версию релиза, не
    /// должен заменять рабочий.
    #[tokio::test]
    async fn new_binary_that_fails_version_check_is_rejected() {
        let missing =
            std::env::temp_dir().join(format!("openkkm-missing-{}", uuid::Uuid::new_v4()));
        let err = verify_binary_version(&missing, "v9.9.9", Duration::from_secs(5)).await;
        assert!(err.is_err_and(|e| e.to_string().contains("не запускается")));
        // Тестовый бинарник не понимает --version и завершается с ошибкой.
        if let Ok(exe) = std::env::current_exe() {
            let err = verify_binary_version(&exe, "v9.9.9", Duration::from_secs(30)).await;
            assert!(err.is_err_and(|e| e.to_string().contains("Обновление отменено")));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_binary_requires_permissions_and_matching_version() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("openkkm-upd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        // Ошибка выставления прав (файла нет) — отмена установки.
        let err = prepare_unix_binary(&dir.join("absent"), Some("v9.9.9")).await;
        assert!(err.is_err_and(|e| e.to_string().contains("права на запуск")));

        let script = dir.join("openkkm-server.new");
        std::fs::write(&script, "#!/bin/sh\necho \"openkkm-server 9.9.9\"\n")?;
        prepare_unix_binary(&script, Some("v9.9.9")).await?;
        let mode = std::fs::metadata(&script)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let err = prepare_unix_binary(&script, Some("v9.9.10")).await;
        assert!(err.is_err_and(|e| e.to_string().contains("ожидалась 9.9.10")));
        assert!(prepare_unix_binary(&script, None).await.is_err());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[derive(Default)]
    struct FakeSafety {
        shift_open: AtomicBool,
        busy: AtomicBool,
    }

    impl UpdateSafety for FakeSafety {
        fn shift_open(&self) -> bool {
            self.shift_open.load(Ordering::SeqCst)
        }
        fn operation_active(&self) -> bool {
            self.busy.load(Ordering::SeqCst)
        }
    }

    #[tokio::test]
    async fn force_skips_only_shift_check_not_operations_in_flight() {
        let updater = AutoUpdater::new(UpdateConfig::default());
        let safety = FakeSafety::default();
        safety.shift_open.store(true, Ordering::SeqCst);
        let refused = updater.acquire_install_lock(false, &safety).await;
        assert!(refused
            .as_ref()
            .err()
            .and_then(safety_refusal_message)
            .is_some_and(|m| m.contains("Смена открыта")));
        assert!(!updater.gate().is_installing(), "отказ не держит барьер");
        let forced = updater.acquire_install_lock(true, &safety).await;
        assert!(forced.is_ok());
        drop(forced);

        safety.busy.store(true, Ordering::SeqCst);
        let busy = updater.acquire_install_lock(true, &safety).await;
        assert!(busy
            .as_ref()
            .err()
            .and_then(safety_refusal_message)
            .is_some_and(|m| m.contains("операция")));
        assert!(!updater.gate().is_installing());
        assert!(updater.gate().enter().is_some());
    }

    #[tokio::test]
    async fn install_lock_rejects_new_commands_until_released() {
        let updater = AutoUpdater::new(UpdateConfig::default());
        let safety = FakeSafety::default();
        let lock = updater.acquire_install_lock(false, &safety).await;
        assert!(lock.is_ok());
        assert!(
            updater.gate().enter().is_none(),
            "новая команда во время установки"
        );
        assert!(updater.gate().enter().is_none());
        // Повторная установка не открывает чужой барьер.
        assert!(updater.acquire_install_lock(true, &safety).await.is_err());
        assert!(updater.gate().enter().is_none());
        if let Ok(lock) = lock {
            updater.hold_until_exit(lock);
        }
        assert!(
            updater.gate().enter().is_none(),
            "барьер держится до выхода"
        );
    }

    #[tokio::test]
    async fn install_waits_for_accepted_command_and_rechecks_safety() {
        let updater = AutoUpdater::new(UpdateConfig::default());
        let safety = Arc::new(FakeSafety::default());
        let permit = updater.gate().enter();
        assert!(permit.is_some());
        // Команда уже принята и за время ожидания начала оплату.
        let s = Arc::clone(&safety);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            s.busy.store(true, Ordering::SeqCst);
            drop(permit);
        });
        let res = updater.acquire_install_lock(true, safety.as_ref()).await;
        assert!(res.is_err(), "оплата, начатая до барьера, запрещает замену");
        assert!(updater.gate().enter().is_some());
    }

    fn auto_cfg() -> UpdateConfig {
        UpdateConfig {
            enabled: true,
            auto_apply: true,
            auto_apply_only_when_shift_closed: false,
            ..UpdateConfig::default()
        }
    }

    /// Окно, закрытое сейчас: весь день, но только послезавтра по МСК.
    fn closed_window() -> openkkm_fleet::window::UpdateWindow {
        use chrono::Datelike;
        let day = (Utc::now() + chrono::Duration::hours(3) + chrono::Duration::days(2))
            .weekday()
            .number_from_monday();
        openkkm_fleet::window::UpdateWindow {
            days: vec![u8::try_from(day).unwrap_or(1)],
            start: "00:00".into(),
            end: "00:00".into(),
            utc_offset_minutes: openkkm_fleet::window::MSK_OFFSET_MINUTES,
        }
    }

    /// FLT-01: окно сервера парка ограничивает только автоустановку; вне окна замена
    /// бинарника отменяется (проверка повторяется перед заменой), без окна — как раньше.
    #[tokio::test]
    async fn fleet_update_window_gates_auto_install_only() -> TestResult {
        let updater = AutoUpdater::new(auto_cfg());
        assert!(updater.update_window_allows(Utc::now()));
        assert!(updater.auto_install_force().await.is_ok());
        updater.set_update_window(Some(closed_window()));
        assert!(!updater.update_window_allows(Utc::now()));
        let refused = updater.auto_install_force().await;
        assert!(
            matches!(&refused, Err(OpenKkmError::InvalidRequest(m)) if m == OUTSIDE_UPDATE_WINDOW_MESSAGE),
            "{refused:?}"
        );
        let st = updater.status().await;
        assert!(st
            .update_window
            .as_deref()
            .is_some_and(|w| w.contains("00:00–00:00")));
        // Ручная установка окном не ограничивается.
        let safety = FakeSafety::default();
        assert!(updater.acquire_install_lock(true, &safety).await.is_ok());
        // Открытое окно (каждый день, весь день) и снятие окна разрешают автоустановку.
        updater.set_update_window(Some(openkkm_fleet::window::UpdateWindow {
            days: vec![],
            ..closed_window()
        }));
        assert!(updater.auto_install_force().await.is_ok());
        updater.set_update_window(None);
        assert!(updater.auto_install_force().await.is_ok());
        assert_eq!(updater.status().await.update_window, None);
        // До первого ответа сервера парка автоустановка отложена.
        updater.await_fleet_update_window();
        assert!(!updater.update_window_allows(Utc::now()));
        assert!(updater.auto_install_force().await.is_err());
        assert_eq!(
            updater.status().await.update_window.as_deref(),
            Some("ожидается от сервера парка")
        );
        Ok(())
    }

    /// Ревью: прежняя отправка «пульса» проверила «не остановлена» до смены настроек, а
    /// окно записала после — и возвращала ограничение после выключения мониторинга или
    /// снимала ожидание первого ответа нового сервера. Теперь окно прежнего поколения
    /// отбрасывается под той же блокировкой, под которой задаётся новое.
    #[tokio::test]
    async fn stale_fleet_sender_cannot_overwrite_window() -> TestResult {
        let updater = AutoUpdater::new(auto_cfg());
        // Отправка 1 (сервер A) работает и задаёт окно.
        let old = updater
            .begin_fleet_window(FleetWindowStart::AwaitFirst)
            .await;
        assert!(updater.set_fleet_update_window(old, None));
        assert!(updater.update_window_allows(Utc::now()));
        // Отправка 1 получила ответ (закрытое окно) и прошла проверку «не остановлена»;
        // в этот момент мониторинг выключают.
        let off = updater.begin_fleet_window(FleetWindowStart::Release).await;
        // …и только теперь отправка 1 передаёт окно — оно отброшено.
        assert!(!updater.set_fleet_update_window(old, Some(closed_window())));
        assert!(updater.update_window_allows(Utc::now()));
        assert_eq!(updater.status().await.update_window, None);

        // Смена сервера: новая отправка ждёт первого ответа; ответ прежней без окна
        // («без ограничений») ожидание не снимает.
        let new = updater
            .begin_fleet_window(FleetWindowStart::AwaitFirst)
            .await;
        assert!(!updater.set_fleet_update_window(off, None));
        assert!(!updater.update_window_allows(Utc::now()));
        assert_eq!(
            updater.status().await.update_window.as_deref(),
            Some("ожидается от сервера парка")
        );
        // Ответ действующей отправки применяется; «те же настройки» окно сохраняют.
        assert!(updater.set_fleet_update_window(new, Some(closed_window())));
        let kept = updater.begin_fleet_window(FleetWindowStart::Keep).await;
        assert!(!updater.update_window_allows(Utc::now()));
        assert!(!updater.set_fleet_update_window(new, None));
        assert!(updater.set_fleet_update_window(kept, None));
        assert!(updater.update_window_allows(Utc::now()));
        Ok(())
    }

    /// Ревью: некорректное окно от сервера парка превращалось в «без ограничений».
    /// Теперь автоустановка запрещена в любое время (безопасный отказ).
    #[tokio::test]
    async fn invalid_fleet_window_blocks_auto_install_at_any_time() -> TestResult {
        let updater = AutoUpdater::new(auto_cfg());
        let generation = updater
            .begin_fleet_window(FleetWindowStart::AwaitFirst)
            .await;
        let invalid = openkkm_fleet::window::UpdateWindow {
            days: vec![],
            start: "25:00".into(),
            end: "05:00".into(),
            utc_offset_minutes: openkkm_fleet::window::MSK_OFFSET_MINUTES,
        };
        assert!(updater.set_fleet_update_window(generation, Some(invalid.clone())));
        for hours in 0..24 {
            let at = Utc::now() + chrono::Duration::hours(hours);
            assert!(!updater.update_window_allows(at), "{at}");
        }
        assert_eq!(updater.update_window(), None);
        assert_eq!(
            updater.status().await.update_window.as_deref(),
            Some(crate::fleet::INVALID_WINDOW_LABEL)
        );
        updater.set_update_window(Some(invalid));
        assert!(!updater.update_window_allows(Utc::now()));
        Ok(())
    }

    /// Ревью: выключение автоустановки не отменяло уже начатый цикл — после скачивания
    /// бинарник всё равно заменялся. Теперь настройки перечитываются перед заменой.
    #[tokio::test]
    async fn auto_install_rechecks_settings_before_replacing_binary() -> TestResult {
        let safety = FakeSafety::default();
        let updater = AutoUpdater::new(auto_cfg());
        drop(updater.acquire_auto_install_lock(&safety).await?);

        for disabled in [
            UpdateConfig {
                auto_apply: false,
                ..auto_cfg()
            },
            UpdateConfig {
                enabled: false,
                ..auto_cfg()
            },
        ] {
            updater.update_config(disabled).await;
            let refused = updater.acquire_auto_install_lock(&safety).await;
            assert!(
                matches!(&refused, Err(OpenKkmError::InvalidRequest(m)) if m == AUTO_APPLY_DISABLED_MESSAGE),
                "{:?}",
                refused.err()
            );
            assert!(!updater.gate().is_installing(), "отказ не держит барьер");
            assert!(updater.gate().enter().is_some());
        }

        // Во время скачивания включили «только при закрытой смене», а смена открыта.
        updater
            .update_config(UpdateConfig {
                auto_apply_only_when_shift_closed: true,
                ..auto_cfg()
            })
            .await;
        safety.shift_open.store(true, Ordering::SeqCst);
        let refused = updater.acquire_auto_install_lock(&safety).await;
        assert!(refused
            .as_ref()
            .err()
            .and_then(safety_refusal_message)
            .is_some_and(|m| m.contains("Смена открыта")));
        assert!(updater.gate().enter().is_some());
        Ok(())
    }

    /// Автоустановку выключили, пока барьер ждал завершения принятой команды.
    #[tokio::test]
    async fn auto_install_disabled_while_waiting_for_gate_is_cancelled() {
        let safety = FakeSafety::default();
        let updater = AutoUpdater::new(auto_cfg());
        let permit = updater.gate().enter();
        assert!(permit.is_some());
        let u = Arc::clone(&updater);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            u.update_config(UpdateConfig {
                auto_apply: false,
                ..auto_cfg()
            })
            .await;
            drop(permit);
        });
        let res = updater.acquire_auto_install_lock(&safety).await;
        assert!(res.is_err(), "замена после выключения автоустановки");
        assert!(!updater.gate().is_installing());
        assert!(updater.gate().enter().is_some());
    }

    #[tokio::test]
    async fn install_gives_up_when_command_does_not_finish() {
        let gate = InstallGate::default();
        let _permit = gate.enter();
        assert!(gate.lock(Duration::from_millis(100)).await.is_err());
        assert!(!gate.is_installing());
    }

    #[test]
    fn failed_check_has_no_cached_release() {
        let cached = UpdateStatus {
            update_available: true,
            asset_download_url: Some("https://example.invalid/app".into()),
            deferred_until_shift_closed: true,
            ..UpdateStatus::default()
        };
        let fresh = cached.for_new_check();
        assert!(!fresh.update_available && !fresh.deferred_until_shift_closed);
        assert!(fresh.asset_download_url.is_none());
    }

    #[test]
    fn cleanup_only_matches_openkkm_files() {
        for suffix in [
            ".exe.new",
            ".exe.bak",
            ".old.123.exe",
            ".old.update-helper-42.exe",
        ] {
            assert!(is_update_artifact(&format!("OpenKKM-server{suffix}")));
            assert!(!is_update_artifact(&format!("other{suffix}")));
        }
        assert!(!is_update_artifact("openkkm-server.exe"));
    }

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

    const ASSET: &str = "openkkm-server-linux-x86_64";

    fn sums_for(bin: &[u8]) -> String {
        format!(
            "{}  openkkm-server-windows-x86_64.exe\n{}  {ASSET}\n",
            "0".repeat(64),
            sha256_hex(bin)
        )
    }

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn integrity_fails_closed_without_sums_file() {
        let res = verify_release_integrity(b"bin", ASSET, None, None, None);
        assert!(res.is_err_and(|e| e.to_string().contains("SHA256SUMS.txt")));
    }

    #[test]
    fn integrity_fails_closed_without_line_for_asset() {
        let sums = format!("{}  other-file\n", sha256_hex(b"bin"));
        let res = verify_release_integrity(b"bin", ASSET, Some(sums.as_bytes()), None, None);
        assert!(res.is_err_and(|e| e.to_string().contains("нет суммы")));
    }

    #[test]
    fn integrity_rejects_mismatch_and_malformed_hash() {
        let sums = sums_for(b"other");
        assert!(
            verify_release_integrity(b"bin", ASSET, Some(sums.as_bytes()), None, None).is_err()
        );
        // «Сумма» не из 64 hex-символов (например, HTML-страница ошибки) не принимается.
        let html = format!("<html>  {ASSET}\n");
        assert!(
            verify_release_integrity(b"bin", ASSET, Some(html.as_bytes()), None, None).is_err()
        );
        assert_eq!(expected_sha256_for(&html, ASSET), None);
    }

    #[test]
    fn integrity_accepts_matching_hash_without_key() -> TestResult {
        let sums = sums_for(b"bin");
        let got = verify_release_integrity(b"bin", ASSET, Some(sums.as_bytes()), None, None)?;
        assert_eq!(got, sha256_hex(b"bin"));
        // Формат `sha256sum -b` со звёздочкой.
        let star = format!("{} *{ASSET}\n", sha256_hex(b"bin"));
        assert!(verify_release_integrity(b"bin", ASSET, Some(star.as_bytes()), None, None).is_ok());
        Ok(())
    }

    fn test_key() -> std::result::Result<ring::signature::Ed25519KeyPair, Box<dyn std::error::Error>>
    {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| "генерация ключа")?;
        Ok(ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
            .map_err(|_| "разбор ключа")?)
    }

    fn public_key(
        kp: &ring::signature::Ed25519KeyPair,
    ) -> std::result::Result<[u8; 32], Box<dyn std::error::Error>> {
        use ring::signature::KeyPair;
        Ok(kp.public_key().as_ref().try_into()?)
    }

    #[test]
    fn signature_required_when_key_is_embedded() -> TestResult {
        let kp = test_key()?;
        let pk = public_key(&kp)?;
        let sums = sums_for(b"bin");
        // Нет подписи — отказ, даже если хеш совпадает.
        assert!(
            verify_release_integrity(b"bin", ASSET, Some(sums.as_bytes()), None, Some(&pk))
                .is_err()
        );
        // Подпись другого содержимого — отказ.
        let wrong = kp.sign(b"tampered");
        assert!(verify_release_integrity(
            b"bin",
            ASSET,
            Some(sums.as_bytes()),
            Some(wrong.as_ref()),
            Some(&pk)
        )
        .is_err());
        // Мусор вместо подписи — отказ.
        assert!(verify_sums_signature(sums.as_bytes(), Some(b"garbage"), Some(&pk)).is_err());
        Ok(())
    }

    #[test]
    fn valid_signature_raw_and_base64_is_accepted() -> TestResult {
        use base64::Engine;
        let kp = test_key()?;
        let pk = public_key(&kp)?;
        let sums = sums_for(b"bin");
        let sig = kp.sign(sums.as_bytes());
        assert!(verify_sums_signature(
            sums.as_bytes(),
            Some(sig.as_ref()),
            Some(&pk)
        )?);
        let b64 = format!(
            "{}\n",
            base64::engine::general_purpose::STANDARD.encode(sig.as_ref())
        );
        assert!(verify_sums_signature(
            sums.as_bytes(),
            Some(b64.as_bytes()),
            Some(&pk)
        )?);
        verify_release_integrity(
            b"bin",
            ASSET,
            Some(sums.as_bytes()),
            Some(sig.as_ref()),
            Some(&pk),
        )?;
        // Без вшитого ключа подпись пропускается, но хеш обязателен.
        assert!(!verify_sums_signature(sums.as_bytes(), None, None)?);
        Ok(())
    }

    #[test]
    fn restart_plan_matches_systemd_unit() {
        assert_eq!(
            restart_plan(true, Some("systemd")),
            RestartPlan::ExitForSupervisor(SYSTEMD_RESTART_EXIT_CODE)
        );
        assert_eq!(SYSTEMD_RESTART_EXIT_CODE, 75);
        // Чужой юнит или XDG-автозапуск под systemd --user: перезапуск не гарантирован.
        assert_eq!(restart_plan(true, None), RestartPlan::ReExec);
        assert_eq!(restart_plan(false, None), RestartPlan::ReExec);
        assert_eq!(restart_plan(false, Some("systemd")), RestartPlan::ReExec);
    }

    #[test]
    fn restart_request_is_taken_once() {
        RESTART_REQUEST
            .lock()
            .map(|mut s| *s = Some(PathBuf::from("/usr/local/bin/openkkm-server")))
            .ok();
        assert_eq!(
            take_restart_request(),
            Some(PathBuf::from("/usr/local/bin/openkkm-server"))
        );
        assert_eq!(take_restart_request(), None);
    }

    #[test]
    fn detects_astra_closed_environment() {
        assert!(digsig_elf_mode_enabled("# ЗПС\nDIGSIG_ELF_MODE=1\n"));
        assert!(digsig_elf_mode_enabled("DIGSIG_ELF_MODE = \"1\"  # вкл"));
        assert!(!digsig_elf_mode_enabled("DIGSIG_ELF_MODE=0\n"));
        assert!(!digsig_elf_mode_enabled("#DIGSIG_ELF_MODE=1\n"));
        assert!(!digsig_elf_mode_enabled("DIGSIG_XATTR_MODE=1"));
    }

    #[test]
    fn self_install_is_blocked_with_clear_reason() {
        assert_eq!(
            self_install_block_reason(true, false, Some(Path::new("/opt/kassa")), true),
            None
        );
        let disabled = self_install_block_reason(false, false, None, true);
        assert!(disabled.is_some_and(|r| r.contains("self_install")));
        let zps = self_install_block_reason(true, true, None, true);
        assert!(zps.is_some_and(|r| r.contains("bsign")));
        let ro = self_install_block_reason(true, false, Some(Path::new("/usr/local/bin")), false);
        assert!(ro.is_some_and(|r| r.contains("/usr/local/bin") && r.contains("пакетом")));
    }

    #[test]
    fn writable_probe_detects_missing_dir() {
        assert!(dir_is_writable(&std::env::temp_dir()));
        assert!(!dir_is_writable(
            &std::env::temp_dir().join("openkkm-нет-такого-каталога")
        ));
    }

    #[test]
    fn signing_key_is_configured() {
        // Начиная с v0.9.4 публичный ключ Ed25519 встроен в бинарник (SEC-03, fail-closed).
        assert!(UPDATE_SIGNING_PUBLIC_KEY.is_some());
    }

    #[tokio::test]
    async fn second_apply_update_is_refused_while_install_runs() -> TestResult {
        let updater = AutoUpdater::new(UpdateConfig::default());
        let safety = FakeSafety::default();
        let slot = updater.begin_install()?;
        // Вторая установка отказывает сразу, до проверки релиза и скачивания.
        let refused =
            tokio::time::timeout(Duration::from_secs(2), updater.apply_update(true, &safety))
                .await?;
        assert_eq!(
            refused.as_ref().err().and_then(safety_refusal_message),
            Some(ALREADY_INSTALLING_MESSAGE)
        );
        drop(slot);
        // После завершения первой слот свободен.
        let again = updater.begin_install();
        assert!(again.is_ok());
        drop(again);
        // Удерживаемый до выхода барьер (обновление уже установлено) тоже не даёт начать.
        let lock = updater.acquire_install_lock(true, &safety).await?;
        updater.hold_until_exit(lock);
        assert!(updater.begin_install().is_err());
        Ok(())
    }

    #[test]
    fn download_paths_are_unique_and_cleaned_up() -> TestResult {
        let exe = std::env::temp_dir().join("openkkm-server.exe");
        let a = unique_download_path(&exe);
        let b = unique_download_path(&exe);
        assert_ne!(a, b);
        assert_eq!(a.parent(), exe.parent());
        for p in [&a, &b] {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
            assert!(name.as_deref().is_some_and(is_update_artifact), "{p:?}");
        }
        write_new_file(&a, b"one")?;
        // Существующий файл не перезаписывается.
        assert!(write_new_file(&a, b"two").is_err());
        assert_eq!(std::fs::read(&a)?, b"one");
        std::fs::remove_file(&a)?;
        Ok(())
    }

    /// Мини-HTTP-сервер для проверки fail-closed поведения `apply_update`.
    async fn serve_release(
        sums_status: &'static str,
    ) -> std::result::Result<String, Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let (status, body): (&str, Vec<u8>) = if req.starts_with("GET /bin ") {
                    ("200 OK", vec![7u8; 200_000])
                } else {
                    (sums_status, b"<html>not found</html>".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });
        Ok(base)
    }

    /// Ревью: ошибка проверки обновлений (нет связи, отказ GitHub, неразборчивый ответ)
    /// выдавалась за «установлена актуальная версия». Теперь установка возвращает ошибку
    /// с причиной, а статус проверки — `last_error` без признака доступной версии.
    #[tokio::test]
    async fn failed_update_check_is_error_not_up_to_date() -> TestResult {
        let forbidden = serve_release("403 Forbidden").await?;
        let garbage = serve_release("200 OK").await?;
        // Порт закрытого слушателя: соединение отклоняется.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0")?;
            format!("http://{}", l.local_addr()?)
        };
        let safety = FakeSafety::default();
        for (api, reason) in [
            (forbidden, "403"),
            (garbage, "разбора ответа"),
            (closed, "Нет связи"),
        ] {
            let updater = AutoUpdater::with_releases_api(UpdateConfig::default(), api);
            let res = updater.apply_update(true, &safety).await;
            let err = res.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(err.contains("Не удалось проверить обновления"), "{err}");
            assert!(err.contains(reason), "{err}");
            assert!(!updater.gate().is_installing(), "отказ не держит барьер");
            let st = updater.check_now().await;
            assert!(!st.update_available);
            assert!(st.last_error.is_some_and(|e| e.contains(reason)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn fetch_checks_http_status() -> TestResult {
        let base = serve_release("404 Not Found").await?;
        let upd = AutoUpdater::new(UpdateConfig::default());
        let res = upd
            .fetch(&format!("{base}/SHA256SUMS.txt"), SHA256SUMS_ASSET)
            .await;
        assert!(res.is_err_and(|e| e.to_string().contains("404")));
        assert_eq!(
            upd.fetch(&format!("{base}/bin"), "обновления").await?.len(),
            200_000
        );
        Ok(())
    }
    /// Ожидание прежнего процесса на поддельных часах: процесс завершается на `exits_at`
    /// (`None` — никогда). Возвращает итог, записи журнала и сколько ждали.
    fn simulate_wait(
        limits: &ExitWaitLimits,
        exits_at: Option<Duration>,
    ) -> (OldProcessExit, Vec<(String, String)>, Duration) {
        let now = std::cell::Cell::new(Duration::ZERO);
        let mut logs = Vec::new();
        let exit = wait_for_old_process(
            limits,
            &mut || exits_at.is_none_or(|t| now.get() < t),
            &mut || now.get(),
            &mut |d| now.set(now.get() + d),
            &mut |level, msg| logs.push((level.to_owned(), msg.to_owned())),
        );
        (exit, logs, now.get())
    }

    /// Ревью: помощник ждал прежний процесс ~30 с и удалял себя без перезапуска, а штатная
    /// остановка ждёт принятые команды до 300 с (асинхронная проверка связи с терминалом —
    /// 45 с) — сервер оставался выключенным. Ожидание не короче штатной остановки с запасом.
    #[test]
    fn update_helper_waits_for_graceful_stop() {
        assert!(
            UPDATE_HELPER_EXIT_WAIT
                >= crate::manager::SHUTDOWN_DRAIN_LIMIT + Duration::from_secs(60)
        );
        let limits = ExitWaitLimits::default();
        for exits_at in [45, 299, 360] {
            let (exit, logs, _) = simulate_wait(&limits, Some(Duration::from_secs(exits_at)));
            assert_eq!(exit, OldProcessExit::InTime, "выход на {exits_at} с");
            assert!(logs.is_empty(), "{logs:?}");
        }
    }

    /// Прежний процесс завершился позже срока: это пишется в журнал, а обновление всё равно
    /// применяется (помощник не завершается молча).
    #[test]
    fn update_helper_logs_late_exit_and_still_proceeds() {
        let limits = ExitWaitLimits::default();
        let late = UPDATE_HELPER_EXIT_WAIT + UPDATE_HELPER_LOG_EVERY * 2 + Duration::from_secs(5);
        let (exit, logs, waited) = simulate_wait(&limits, Some(late));
        assert_eq!(exit, OldProcessExit::Late);
        assert!(waited >= late);
        let errors = logs.iter().filter(|(l, _)| l == "ERROR").count();
        assert_eq!(errors, 3, "{logs:?}");
        assert!(logs
            .last()
            .is_some_and(|(l, m)| l == "WARN" && m.contains("применяется")));
    }

    /// Процесс так и не завершился: помощник сдаётся только через сутки и с записью в
    /// журнал (прежний процесс при этом работает).
    #[test]
    fn update_helper_gives_up_only_with_log_entry() {
        let limits = ExitWaitLimits {
            warn_after: Duration::from_secs(10),
            log_every: Duration::from_secs(10),
            give_up: Duration::from_secs(35),
            poll: Duration::from_secs(1),
        };
        let (exit, logs, waited) = simulate_wait(&limits, None);
        assert_eq!(exit, OldProcessExit::StillRunning);
        assert_eq!(waited, Duration::from_secs(35));
        assert!(logs
            .last()
            .is_some_and(|(l, m)| l == "ERROR" && m.contains("не применено")));
        assert!(UPDATE_HELPER_GIVE_UP >= Duration::from_secs(3600));
    }

    fn swap_dir(name: &str) -> std::io::Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!(
            "openkkm-swap-{name}-{}-{}",
            std::process::id(),
            sha256_hex(name.as_bytes()).get(..8).unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Замена бинарника помощником: новая версия на месте прежней и запущена; если новая
    /// не запустилась или её файла нет — восстанавливается и запускается прежняя.
    #[test]
    fn update_swap_always_starts_some_version() -> TestResult {
        let dir = swap_dir("ok")?;
        let cur = dir.join("openkkm-server.exe");
        let new = dir.join("openkkm-server.exe.new");
        std::fs::write(&cur, b"old")?;
        std::fs::write(&new, b"new")?;
        let mut started = Vec::new();
        let out = apply_update_swap(&cur, &new, &mut |p| {
            started.push(std::fs::read(p)?);
            Ok(())
        });
        assert_eq!(out, SwapOutcome::NewStarted);
        assert_eq!(started, vec![b"new".to_vec()]);
        assert_eq!(std::fs::read(dir.join("openkkm-server.exe.bak"))?, b"old");

        // Новая версия не запускается — прежняя восстановлена и запущена.
        std::fs::write(&cur, b"old")?;
        std::fs::write(&new, b"new")?;
        let mut started = Vec::new();
        let out = apply_update_swap(&cur, &new, &mut |p| {
            let body = std::fs::read(p)?;
            if body == b"new" {
                return Err(std::io::Error::other("не запускается"));
            }
            started.push(body);
            Ok(())
        });
        assert!(matches!(out, SwapOutcome::OldRestarted(_)), "{out:?}");
        assert_eq!(started, vec![b"old".to_vec()]);
        assert_eq!(std::fs::read(&cur)?, b"old");

        // Файла новой версии нет — запускается прежняя.
        let mut started = Vec::new();
        let out = apply_update_swap(&cur, &dir.join("missing.exe"), &mut |p| {
            started.push(std::fs::read(p)?);
            Ok(())
        });
        assert!(matches!(out, SwapOutcome::OldRestarted(_)), "{out:?}");
        assert_eq!(started, vec![b"old".to_vec()]);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
