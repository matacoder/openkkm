//! Программа, занявшая HTTP-порт OpenKKM: кто это, можно ли её остановить и как вернуть
//! то, что OpenKKM отключил по просьбе пользователя.
//!
//! Владелец порта определяется только по данным операционной системы во время работы
//! (слушающий сокет → PID → имя и путь процесса → служба Windows или юнит systemd): имена
//! сторонних программ в коде не зашиваются, пользователю показывается то, что сообщила ОС.
//!
//! Ничего не останавливается без явного подтверждения пользователя. Не трогаются: сам
//! OpenKKM (для него действует штатный захват порта), системные процессы (PID 0/4, процессы
//! из каталога Windows без своей службы, PID 1 на Linux), процессы с несколькими службами
//! и системные службы Windows — о них только сообщается.

// Часть разборщиков и построителей сценариев нужна только в одной из ОС (остальное — тесты).
#![cfg_attr(not(windows), allow(dead_code))]

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Файл со списком отключённого (для «Вернуть отключённую программу»).
pub const RECORD_FILE: &str = "disabled-programs.json";

/// Служба Windows, работающая в процессе-владельце порта.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRef {
    pub name: String,
    pub display_name: String,
}

/// Процесс, слушающий порт.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortOwner {
    pub pid: u32,
    /// Имя файла процесса (`name.exe`) или `comm` на Linux.
    pub name: String,
    /// Полный путь к исполняемому файлу, если ОС его сообщила.
    pub exe_path: Option<String>,
    /// Службы Windows в этом процессе.
    pub services: Vec<ServiceRef>,
    /// Юнит systemd процесса (Linux, по `/proc/<pid>/cgroup`).
    pub systemd_unit: Option<String>,
    /// Открытые процессом последовательные порты (Linux, по `/proc/<pid>/fd`).
    pub serial_devices: Vec<String>,
}

/// Кто слушает порт.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortListeners {
    pub owners: Vec<PortOwner>,
    /// Есть слушающие сокеты, владельца которых определить не удалось (нет прав).
    pub unidentified: bool,
}

/// Что можно сделать с владельцем порта.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// Порт держит OpenKKM — действует штатный захват порта, здесь ничего не делается.
    OpenKkm,
    /// Только сообщить: действие небезопасно или невозможно (причина и что сделать вручную).
    InfoOnly(String),
    /// Остановить и отключить эту службу Windows (через диспетчер служб).
    StopService(ServiceRef),
    /// Завершить процесс и отключить его автозапуск (Run, папка «Автозагрузка»).
    TerminateProcess,
}

impl Resolution {
    /// Можно ли предложить пользователю остановить владельца порта.
    pub fn is_actionable(&self) -> bool {
        matches!(self, Self::StopService(_) | Self::TerminateProcess)
    }
}

// ---------------------------------------------------------------------------------------
// Разбор таблиц ОС (чистые функции, проверяются тестами на любой платформе).
// ---------------------------------------------------------------------------------------

/// Состояние `LISTEN` в таблице TCP Windows (`MIB_TCP_STATE_LISTEN`).
const WIN_TCP_STATE_LISTEN: u32 = 2;

/// Семейство адресов таблицы `GetExtendedTcpTable` (`TCP_TABLE_OWNER_PID_LISTENER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TcpFamily {
    /// `MIB_TCPROW_OWNER_PID`: state, local addr, local port, remote addr, remote port, pid.
    V4,
    /// `MIB_TCP6ROW_OWNER_PID`: local addr[16], scope, local port, remote addr[16], scope,
    /// remote port, state, pid.
    V6,
}

impl TcpFamily {
    /// (размер строки, смещение state, смещение local port, смещение pid).
    fn layout(self) -> (usize, usize, usize, usize) {
        match self {
            Self::V4 => (24, 0, 8, 20),
            Self::V6 => (56, 48, 20, 52),
        }
    }
}

fn read_u32_ne(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_ne_bytes(bytes))
}

/// PID процессов, слушающих `port`, из буфера `GetExtendedTcpTable` (заголовок
/// `dwNumEntries`, затем строки таблицы). Порт в строке — в сетевом порядке байт в младших
/// двух байтах поля `dwLocalPort`. Обрезанный буфер не читается за пределами.
pub(crate) fn parse_tcp_owner_table(buf: &[u8], family: TcpFamily, port: u16) -> Vec<u32> {
    let (row, state_off, port_off, pid_off) = family.layout();
    let Some(count) = read_u32_ne(buf, 0) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for i in 0..count as usize {
        let Some(base) = i.checked_mul(row).and_then(|o| o.checked_add(4)) else {
            break;
        };
        let Some(r) = buf.get(base..base.saturating_add(row)) else {
            break;
        };
        if r.len() < row {
            break;
        }
        let (Some(state), Some(pid)) = (read_u32_ne(r, state_off), read_u32_ne(r, pid_off)) else {
            break;
        };
        let p = u16::from_be_bytes([r[port_off], r[port_off + 1]]);
        if state == WIN_TCP_STATE_LISTEN && p == port {
            pids.push(pid);
        }
    }
    pids
}

/// Иноды слушающих сокетов порта `port` из `/proc/net/tcp` или `/proc/net/tcp6`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_net_tcp_listen_inodes(text: &str, port: u16) -> Vec<u64> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        // sl local rem st tx:rx tr:when retrnsmt uid timeout inode
        if f.len() < 10 || f[3] != "0A" {
            continue;
        }
        let Some((_, port_hex)) = f[1].rsplit_once(':') else {
            continue;
        };
        if u16::from_str_radix(port_hex, 16).ok() != Some(port) {
            continue;
        }
        if let Ok(inode) = f[9].parse::<u64>() {
            if inode != 0 && !out.contains(&inode) {
                out.push(inode);
            }
        }
    }
    out
}

/// Инод сокета из ссылки `/proc/<pid>/fd/<n>` (`socket:[12345]`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn socket_inode_from_link(link: &str) -> Option<u64> {
    link.strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
}

/// Ссылка дескриптора указывает на последовательный порт.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_serial_device_path(path: &str) -> bool {
    let Some(name) = path.strip_prefix("/dev/") else {
        return false;
    };
    ["ttyS", "ttyUSB", "ttyACM", "ttyAMA", "rfcomm"]
        .iter()
        .any(|p| name.strip_prefix(p).is_some_and(|n| !n.is_empty()))
}

/// Юнит systemd процесса по содержимому `/proc/<pid>/cgroup` (cgroup v2 `0::/…` или v1
/// `N:name=systemd:/…`): последний компонент пути с окончанием `.service`. Процессы
/// пользовательского менеджера (`user@….service/…`) и сеансов (`session-N.scope`) не
/// относятся к системным службам — `None`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn systemd_unit_from_cgroup(text: &str) -> Option<String> {
    let mut v2 = None;
    let mut v1 = None;
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_id), Some(ctrl), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if ctrl.is_empty() {
            v2 = Some(path);
        } else if ctrl == "name=systemd" {
            v1 = Some(path);
        }
    }
    let path = v2.or(v1)?;
    if path.contains("/user@") || path.starts_with("/user.slice") {
        return None;
    }
    path.rsplit('/')
        .find(|c| c.ends_with(".service") && c.len() > ".service".len())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------------------
// Решение: что можно предложить пользователю.
// ---------------------------------------------------------------------------------------

/// Системные службы Windows, которые OpenKKM не предлагает останавливать никогда.
const CRITICAL_WINDOWS_SERVICES: &[&str] = &[
    "audioendpointbuilder",
    "audiosrv",
    "bfe",
    "bits",
    "brokerinfrastructure",
    "coremessagingregistrar",
    "cryptsvc",
    "dcomlaunch",
    "dhcp",
    "dns",
    "dnscache",
    "eventlog",
    "gpsvc",
    "http",
    "iphlpsvc",
    "kdc",
    "lanmanserver",
    "lanmanworkstation",
    "lsm",
    "mpssvc",
    "netlogon",
    "nsi",
    "ntds",
    "plugplay",
    "power",
    "profsvc",
    "rpceptmapper",
    "rpcss",
    "samss",
    "schedule",
    "sens",
    "systemeventsbroker",
    "termservice",
    "w32time",
    "windefend",
    "winmgmt",
    "winrm",
    "wuauserv",
];

/// Это сам OpenKKM (другой экземпляр): имя файла процесса или юнит.
fn looks_like_openkkm(owner: &PortOwner) -> bool {
    let name = owner.name.to_ascii_lowercase();
    let file = owner
        .exe_path
        .as_deref()
        .and_then(|p| p.rsplit(['\\', '/']).next())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    name.starts_with("openkkm-server")
        || file.starts_with("openkkm-server")
        || owner.systemd_unit.as_deref() == Some("openkkm.service")
        || owner
            .services
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case("OpenKKM"))
}

/// Путь `path` лежит внутри каталога `dir` (Windows: без учёта регистра, `/` = `\`).
pub(crate) fn windows_path_within(path: &str, dir: &str) -> bool {
    let norm = |s: &str| s.trim().replace('/', "\\").to_lowercase();
    let (p, d) = (norm(path), norm(dir));
    let d = d.trim_end_matches('\\');
    !d.is_empty() && p.len() > d.len() && p.starts_with(d) && p[d.len()..].starts_with('\\')
}

/// Решение для владельца порта в Windows. `system_root` — `%SystemRoot%` (обычно
/// `C:\Windows`).
pub(crate) fn decide_windows(owner: &PortOwner, own_pid: u32, system_root: &str) -> Resolution {
    if owner.pid == own_pid || looks_like_openkkm(owner) {
        return Resolution::OpenKkm;
    }
    if owner.pid == 0 || owner.pid == 4 {
        return Resolution::InfoOnly(
            "порт открыт ядром Windows (процесс «System»): обычно это драйвер HTTP.sys по \
             заявке другой программы — какой именно, покажет команда «netsh http show \
             servicestate» от имени администратора"
                .into(),
        );
    }
    match owner.services.as_slice() {
        [] => {}
        [svc] => {
            if CRITICAL_WINDOWS_SERVICES.contains(&svc.name.to_ascii_lowercase().as_str()) {
                return Resolution::InfoOnly(format!(
                    "«{}» — системная служба Windows, OpenKKM её не останавливает",
                    svc.display_name
                ));
            }
            if !crate::diagnostics::is_safe_service_name(&svc.name) {
                return Resolution::InfoOnly(format!(
                    "имя службы «{}» содержит недопустимые символы — остановите её вручную в \
                     «Службах» (services.msc)",
                    svc.name
                ));
            }
            return Resolution::StopService(svc.clone());
        }
        many => {
            let names: Vec<&str> = many.iter().map(|s| s.display_name.as_str()).collect();
            return Resolution::InfoOnly(format!(
                "в этом процессе работают несколько служб ({}) — какая из них заняла порт, \
                 неизвестно; остановите нужную вручную в «Службах» (services.msc)",
                names.join(", ")
            ));
        }
    }
    let Some(exe) = owner.exe_path.as_deref().filter(|p| !p.trim().is_empty()) else {
        return Resolution::InfoOnly(
            "Windows не сообщила путь к файлу программы (нет прав) — закройте её вручную".into(),
        );
    };
    if windows_path_within(exe, system_root) {
        return Resolution::InfoOnly(
            "это системный процесс Windows, OpenKKM его не завершает".into(),
        );
    }
    Resolution::TerminateProcess
}

/// Решение для владельца порта в Linux. Служба OpenKKM работает от непривилегированного
/// пользователя и чужие службы не останавливает: только сообщает точную команду.
pub(crate) fn decide_linux(owner: &PortOwner, own_pid: u32) -> Resolution {
    if owner.pid == own_pid || looks_like_openkkm(owner) {
        return Resolution::OpenKkm;
    }
    if owner.pid == 1 {
        return Resolution::InfoOnly(
            "порт открыт самим systemd (активация по сокету) — найдите юнит командой \
             «systemctl list-sockets» и отключите его: sudo systemctl disable --now <юнит>.socket"
                .into(),
        );
    }
    match owner.systemd_unit.as_deref() {
        Some(unit) => Resolution::InfoOnly(format!(
            "остановите и отключите службу командой: sudo systemctl disable --now {unit} \
             (или повторите установку с ключом --stop-conflicting)"
        )),
        None => Resolution::InfoOnly(format!(
            "завершите процесс (PID {}) или уберите его из автозапуска",
            owner.pid
        )),
    }
}

/// Решение для текущей ОС.
pub fn decide(owner: &PortOwner) -> Resolution {
    let own = std::process::id();
    if cfg!(windows) {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        decide_windows(owner, own, &root)
    } else {
        decide_linux(owner, own)
    }
}

/// Описание владельца для пользователя: «имя» (путь, служба «…»), PID.
pub fn describe(owner: &PortOwner) -> String {
    let mut extra = Vec::new();
    if let Some(p) = owner.exe_path.as_deref().filter(|p| !p.is_empty()) {
        extra.push(p.to_string());
    }
    for s in &owner.services {
        if s.display_name.is_empty() || s.display_name == s.name {
            extra.push(format!("служба «{}»", s.name));
        } else {
            extra.push(format!("служба «{}» ({})", s.display_name, s.name));
        }
    }
    if let Some(u) = &owner.systemd_unit {
        extra.push(format!("служба systemd {u}"));
    }
    extra.push(format!("PID {}", owner.pid));
    let name = if owner.name.is_empty() {
        "без имени"
    } else {
        owner.name.as_str()
    };
    format!("«{name}» ({})", extra.join(", "))
}

/// Текст вопроса при запуске: остановить ли владельца порта.
pub fn confirm_text(port: u16, owner: &PortOwner) -> String {
    format!(
        "Порт {port} занят программой {}. Она мешает работе OpenKKM.\n\n\
         Остановить её и отключить автозапуск?\n\n\
         Отключённую программу можно вернуть: веб-панель OpenKKM → «Диагностика» → \
         «Вернуть отключённую программу».",
        describe(owner)
    )
}

/// Подсказка, как обойтись без остановки программы: другой порт OpenKKM.
pub fn other_port_hint(port: u16, config_path: Option<&Path>) -> String {
    let file = config_path
        .map(|p| format!("файла {}", p.display()))
        .unwrap_or_else(|| "файла конфигурации openkkm.toml".to_string());
    format!(
        "Чтобы OpenKKM работал вместе с этой программой, укажите ему другой порт: параметр \
         port в разделе [server] {file} (например, port = {}), и запустите OpenKKM снова. \
         Новый порт нужно указать и в учётной системе.",
        port.saturating_add(1)
    )
}

/// Сводка для журнала и сообщения об ошибке: кто занял порт.
pub fn summarize(listeners: &PortListeners) -> Option<String> {
    let mut parts: Vec<String> = listeners.owners.iter().map(describe).collect();
    if listeners.unidentified {
        parts.push(
            "владелец не определён (нет прав; проверьте от администратора: \
             sudo ss -ltnp или netstat -ano)"
                .to_string(),
        );
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

// ---------------------------------------------------------------------------------------
// Поиск владельцев порта в ОС.
// ---------------------------------------------------------------------------------------

/// Процессы, слушающие TCP-порт `port` (IPv4 и IPv6).
pub fn find_port_owners(port: u16) -> PortListeners {
    #[cfg(windows)]
    {
        win::find_port_owners(port)
    }
    #[cfg(target_os = "linux")]
    {
        linux::find_port_owners(Path::new("/proc"), port)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = port;
        PortListeners::default()
    }
}

#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux {
    use super::*;

    /// Владельцы порта по дереву `proc_root` (обычно `/proc`).
    pub(crate) fn find_port_owners(proc_root: &Path, port: u16) -> PortListeners {
        let mut inodes = Vec::new();
        for table in ["net/tcp", "net/tcp6"] {
            if let Ok(text) = std::fs::read_to_string(proc_root.join(table)) {
                for i in parse_proc_net_tcp_listen_inodes(&text, port) {
                    if !inodes.contains(&i) {
                        inodes.push(i);
                    }
                }
            }
        }
        if inodes.is_empty() {
            return PortListeners::default();
        }
        let mut found = Vec::new();
        let mut matched = Vec::new();
        let Ok(dir) = std::fs::read_dir(proc_root) else {
            return PortListeners {
                owners: Vec::new(),
                unidentified: true,
            };
        };
        let mut pids: Vec<u32> = dir
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .collect();
        pids.sort_unstable();
        for pid in pids {
            let base = proc_root.join(pid.to_string());
            let Ok(fds) = std::fs::read_dir(base.join("fd")) else {
                continue;
            };
            let mut holds = false;
            let mut serial = Vec::new();
            for fd in fds.flatten() {
                let Ok(link) = std::fs::read_link(fd.path()) else {
                    continue;
                };
                let link = link.to_string_lossy();
                if let Some(i) = socket_inode_from_link(&link) {
                    if inodes.contains(&i) {
                        holds = true;
                        if !matched.contains(&i) {
                            matched.push(i);
                        }
                    }
                } else if is_serial_device_path(&link) && !serial.contains(&link.to_string()) {
                    serial.push(link.to_string());
                }
            }
            if !holds {
                continue;
            }
            serial.sort();
            let name = std::fs::read_to_string(base.join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let exe_path = std::fs::read_link(base.join("exe"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            let systemd_unit = std::fs::read_to_string(base.join("cgroup"))
                .ok()
                .and_then(|t| systemd_unit_from_cgroup(&t));
            found.push(PortOwner {
                pid,
                name,
                exe_path,
                services: Vec::new(),
                systemd_unit,
                serial_devices: serial,
            });
        }
        PortListeners {
            unidentified: matched.len() < inodes.len(),
            owners: found,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Список отключённого OpenKKM (для возврата).
// ---------------------------------------------------------------------------------------

/// Что OpenKKM отключил по подтверждению пользователя.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DisabledEntry {
    /// Служба Windows: остановлена, тип запуска изменён на «Отключена».
    WindowsService {
        name: String,
        display_name: String,
        /// Прежний тип запуска для `sc.exe config start=`: `auto`, `delayed-auto`, `demand`.
        previous_start: String,
    },
    /// Значение автозапуска `…\CurrentVersion\Run` удалено.
    RunValue {
        /// `HKCU` или `HKLM`.
        hive: String,
        key: String,
        name: String,
        value: String,
        /// Тип `REG_EXPAND_SZ` (иначе `REG_SZ`).
        expand: bool,
    },
    /// Ярлык из папки «Автозагрузка» перенесён в каталог OpenKKM.
    StartupFile { original: String, moved_to: String },
    /// Процесс завершён (при возврате запускается снова).
    Process { name: String, exe_path: String },
}

impl DisabledEntry {
    /// Ключ для исключения повторов: повторное отключение не затирает прежнее состояние.
    fn identity(&self) -> String {
        match self {
            Self::WindowsService { name, .. } => format!("svc:{}", name.to_ascii_lowercase()),
            Self::RunValue {
                hive, key, name, ..
            } => {
                format!("run:{hive}\\{}\\{name}", key.to_ascii_lowercase())
            }
            Self::StartupFile { original, .. } => format!("lnk:{}", original.to_lowercase()),
            Self::Process { exe_path, .. } => format!("proc:{}", exe_path.to_lowercase()),
        }
    }

    /// Описание для пользователя.
    pub fn describe(&self) -> String {
        match self {
            Self::WindowsService {
                name, display_name, ..
            } => format!("служба «{display_name}» ({name})"),
            Self::RunValue {
                hive, name, value, ..
            } => format!("автозапуск {hive} «{name}» ({value})"),
            Self::StartupFile { original, .. } => format!("ярлык автозагрузки {original}"),
            Self::Process { name, exe_path } => format!("программа «{name}» ({exe_path})"),
        }
    }
}

/// Файл [`RECORD_FILE`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisabledRecord {
    #[serde(default)]
    pub entries: Vec<DisabledEntry>,
}

impl DisabledRecord {
    /// Прочитать; нет файла — пустой список.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("файл {} повреждён: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("не удалось прочитать {}: {e}", path.display())),
        }
    }

    /// Записать атомарно (временный файл и переименование); пустой список удаляет файл.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if self.entries.is_empty() {
            return match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("не удалось удалить {}: {e}", path.display())),
            };
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("не удалось создать каталог {}: {e}", dir.display()))?;
        }
        let json = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)
            .and_then(|()| std::fs::rename(&tmp, path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("не удалось записать {}: {e}", path.display())
            })
    }

    /// Добавить записи; уже записанное (та же служба, значение, ярлык) не заменяется —
    /// в списке остаётся состояние до первого отключения.
    pub fn merge(&mut self, new: Vec<DisabledEntry>) {
        for e in new {
            let id = e.identity();
            if !self.entries.iter().any(|x| x.identity() == id) {
                self.entries.push(e);
            }
        }
    }
}

/// Список служб, отключённых установщиком Linux (`install.sh --stop-conflicting`), в
/// каталоге данных: строки «юнит автозапуск работа».
pub const LINUX_CONFLICTS_FILE: &str = "disabled-conflicts.list";

/// Службы из списка установщика Linux.
pub fn parse_linux_conflicts_list(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|u| u.ends_with(".service"))
        .map(str::to_string)
        .collect()
}

/// Где хранится список отключённого: в Windows — `%LOCALAPPDATA%\OpenKKM` (каталог
/// установки; одинаков для первого запуска, установленной копии и веб-панели), иначе — в
/// каталоге данных.
pub fn record_path(data_dir: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(dir) = crate::autostart::default_windows_install_dir() {
        return Some(dir.join(RECORD_FILE));
    }
    (!data_dir.is_empty()).then(|| Path::new(data_dir).join(RECORD_FILE))
}

// ---------------------------------------------------------------------------------------
// Автозапуск процесса в Windows (чистые функции сопоставления).
// ---------------------------------------------------------------------------------------

/// Разделы автозапуска, которые OpenKKM просматривает и может вернуть.
pub(crate) const RUN_KEYS: &[(&str, &str)] = &[
    ("HKCU", r"Software\Microsoft\Windows\CurrentVersion\Run"),
    ("HKLM", r"Software\Microsoft\Windows\CurrentVersion\Run"),
    (
        "HKLM",
        r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Run",
    ),
];

/// Значение раздела Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunEntry {
    pub hive: String,
    pub key: String,
    pub name: String,
    pub value: String,
    pub expand: bool,
}

/// Подставить переменные `%NAME%` (неизвестные остаются как есть).
pub(crate) fn expand_env_vars(s: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match lookup(name) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Программа командной строки: в кавычках, иначе до `.exe` включительно, иначе до пробела.
pub(crate) fn command_line_program(cmd: &str) -> Option<String> {
    let cmd = cmd.trim();
    if let Some(rest) = cmd.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(rest[..end].to_string()).filter(|s| !s.is_empty());
    }
    let lower = cmd.to_ascii_lowercase();
    if let Some(pos) = lower.find(".exe") {
        let end = pos + 4;
        if lower[end..].is_empty() || lower[end..].starts_with(char::is_whitespace) {
            return Some(cmd[..end].to_string());
        }
    }
    cmd.split_whitespace().next().map(str::to_string)
}

/// Одинаковые пути Windows (без учёта регистра, `/` = `\`).
pub(crate) fn same_windows_path(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().replace('/', "\\").to_lowercase();
    !a.trim().is_empty() && norm(a) == norm(b)
}

/// Значение Run запускает именно `exe`.
pub(crate) fn run_value_launches(
    value: &str,
    exe: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> bool {
    command_line_program(&expand_env_vars(value, lookup))
        .is_some_and(|p| same_windows_path(&p, exe))
}

/// Ярлык (`.lnk`) указывает на `exe`: полный путь встречается в файле в UTF-16LE или в
/// кодировке ANSI (cp1251) — так его хранит Windows в LinkInfo и StringData.
pub(crate) fn shortcut_mentions(bytes: &[u8], exe: &str) -> bool {
    let needle = exe.trim().replace('/', "\\").to_lowercase();
    if needle.is_empty() {
        return false;
    }
    for shift in 0..2 {
        let units: Vec<u16> = bytes
            .get(shift..)
            .unwrap_or_default()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        if String::from_utf16_lossy(&units)
            .to_lowercase()
            .contains(&needle)
        {
            return true;
        }
    }
    let (ansi, _, _) = encoding_rs::WINDOWS_1251.decode(bytes);
    ansi.to_lowercase().contains(&needle)
}

// ---------------------------------------------------------------------------------------
// Сценарии PowerShell (строятся чистыми функциями; выполняются только в Windows).
// ---------------------------------------------------------------------------------------

/// Строка PowerShell в одинарных кавычках. Удваиваются `'` и типографские одинарные
/// кавычки, которые PowerShell тоже считает кавычками.
pub(crate) fn ps_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

fn registry_ps_path(hive: &str, key: &str) -> Option<String> {
    let root = match hive {
        "HKCU" => "HKEY_CURRENT_USER",
        "HKLM" => "HKEY_LOCAL_MACHINE",
        _ => return None,
    };
    RUN_KEYS
        .iter()
        .any(|(h, k)| *h == hive && k.eq_ignore_ascii_case(key))
        .then(|| format!("Registry::{root}\\{key}"))
}

/// Что отключить (собирается в Windows по владельцу порта).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DisablePlan {
    pub service: Option<String>,
    /// PID и путь процесса: завершается, только если по этому PID работает тот же файл.
    pub terminate: Option<(u32, String)>,
    pub run_values: Vec<RunEntry>,
    /// (исходный ярлык, куда перенести).
    pub startup_moves: Vec<(String, String)>,
}

/// Сценарий отключения. Повторный запуск безопасен (каждый шаг проверяет состояние):
/// сначала выполняется без прав администратора, при отказе — тот же сценарий через UAC.
pub(crate) fn build_disable_script(plan: &DisablePlan) -> String {
    let mut s = String::from("$ErrorActionPreference = 'Stop'\n");
    for rv in &plan.run_values {
        let Some(path) = registry_ps_path(&rv.hive, &rv.key) else {
            continue;
        };
        let (p, n) = (ps_quote(&path), ps_quote(&rv.name));
        s.push_str(&format!(
            "if ((Get-Item -LiteralPath {p}).GetValueNames() -contains {n}) {{ Remove-ItemProperty -LiteralPath {p} -Name {n} }}\n"
        ));
    }
    for (src, dst) in &plan.startup_moves {
        let (q_src, q_dst) = (ps_quote(src), ps_quote(dst));
        let dir = Path::new(dst)
            .parent()
            .map(|d| ps_quote(&d.to_string_lossy()))
            .unwrap_or_else(|| ps_quote("."));
        s.push_str(&format!(
            "if (Test-Path -LiteralPath {q_src}) {{ New-Item -ItemType Directory -Force -Path {dir} | Out-Null; Move-Item -LiteralPath {q_src} -Destination {q_dst} -Force }}\n"
        ));
    }
    if let Some(svc) = &plan.service {
        let q = ps_quote(svc);
        s.push_str(&format!(
            r#"$s = Get-Service -Name {q}
if ($s.Status -ne 'Stopped') {{
    sc.exe stop {q} | Out-Null
    if ($LASTEXITCODE -ne 0) {{ throw ('Не удалось остановить службу ' + {q} + ': код ' + $LASTEXITCODE) }}
    $s.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(20))
}}
$s.Refresh()
if ($s.Status -ne 'Stopped') {{ throw ('Служба ' + {q} + ' не остановилась') }}
sc.exe config {q} start= disabled | Out-Null
if ($LASTEXITCODE -ne 0) {{ throw ('Не удалось отключить службу ' + {q} + ': код ' + $LASTEXITCODE) }}
"#
        ));
    }
    if let Some((pid, exe)) = &plan.terminate {
        let q = ps_quote(exe);
        s.push_str(&format!(
            r#"$p = Get-Process -Id {pid} -ErrorAction SilentlyContinue
if ($p) {{
    if ($p.Path -and ($p.Path -ne {q})) {{ throw 'PID {pid}: это уже другая программа' }}
    if (Get-CimInstance Win32_Service -Filter 'ProcessId = {pid}') {{ throw 'PID {pid}: в процессе работает служба' }}
    $p.Kill()
    if (-not $p.WaitForExit(5000)) {{ throw 'PID {pid}: процесс не завершился' }}
}}
"#
        ));
    }
    s
}

/// Тип запуска для `sc.exe config start=` из записи (другие значения не принимаются).
fn sc_start_value(previous: &str) -> Option<&'static str> {
    match previous {
        "auto" => Some("auto"),
        "delayed-auto" => Some("delayed-auto"),
        "demand" => Some("demand"),
        _ => None,
    }
}

/// Сценарий возврата. Записи проверяются: только разделы [`RUN_KEYS`], безопасные имена
/// служб, ярлыки — обратно из каталога OpenKKM (`moved_dir`). Неподходящие записи
/// пропускаются (второй элемент — их описания).
pub(crate) fn build_restore_script(
    entries: &[DisabledEntry],
    moved_dir: Option<&Path>,
) -> (String, Vec<String>) {
    let mut s = String::from("$ErrorActionPreference = 'Stop'\n");
    let mut skipped = Vec::new();
    for e in entries {
        match e {
            DisabledEntry::WindowsService {
                name,
                previous_start,
                ..
            } => {
                let start = sc_start_value(previous_start);
                let critical =
                    CRITICAL_WINDOWS_SERVICES.contains(&name.to_ascii_lowercase().as_str());
                let (Some(start), true, false) = (
                    start,
                    crate::diagnostics::is_safe_service_name(name),
                    critical,
                ) else {
                    skipped.push(e.describe());
                    continue;
                };
                let q = ps_quote(name);
                s.push_str(&format!(
                    "sc.exe config {q} start= {start} | Out-Null\nif ($LASTEXITCODE -ne 0) {{ throw ('Не удалось вернуть тип запуска службы ' + {q}) }}\nStart-Service -Name {q} -ErrorAction Continue\n"
                ));
            }
            DisabledEntry::RunValue {
                hive,
                key,
                name,
                value,
                expand,
            } => {
                let Some(path) = registry_ps_path(hive, key) else {
                    skipped.push(e.describe());
                    continue;
                };
                let kind = if *expand { "ExpandString" } else { "String" };
                s.push_str(&format!(
                    "New-ItemProperty -LiteralPath {} -Name {} -Value {} -PropertyType {kind} -Force | Out-Null\n",
                    ps_quote(&path),
                    ps_quote(name),
                    ps_quote(value)
                ));
            }
            DisabledEntry::StartupFile { original, moved_to } => {
                let inside =
                    moved_dir.is_some_and(|d| windows_path_within(moved_to, &d.to_string_lossy()));
                let lower = original.to_lowercase();
                let to_startup = lower.ends_with(".lnk")
                    && lower
                        .replace('/', "\\")
                        .contains("\\start menu\\programs\\startup\\");
                if !inside || !to_startup {
                    skipped.push(e.describe());
                    continue;
                }
                s.push_str(&format!(
                    "if (Test-Path -LiteralPath {m}) {{ Move-Item -LiteralPath {m} -Destination {o} -Force }}\n",
                    m = ps_quote(moved_to),
                    o = ps_quote(original)
                ));
            }
            // Процесс запускается после сценария от имени пользователя (не администратора).
            DisabledEntry::Process { .. } => {}
        }
    }
    (s, skipped)
}

// ---------------------------------------------------------------------------------------
// Действия (Windows).
// ---------------------------------------------------------------------------------------

/// Остановить владельца порта по решению [`Resolution`] и записать отключённое в `record`.
/// Возвращает описание сделанного.
pub fn stop_owner(
    owner: &PortOwner,
    resolution: &Resolution,
    record: Option<&Path>,
) -> Result<String, String> {
    #[cfg(windows)]
    {
        win::stop_owner(owner, resolution, record)
    }
    #[cfg(not(windows))]
    {
        let _ = (owner, resolution, record);
        Err(
            "Автоматическая остановка программ доступна только в Windows; в Linux \
             используйте sudo sh install.sh --stop-conflicting"
                .to_string(),
        )
    }
}

/// Вернуть всё из списка `record`: тип запуска служб, автозапуск, ярлыки; завершённые
/// программы запускаются снова. Возвращённые записи удаляются из списка.
pub fn restore_all(record: &Path) -> Result<String, String> {
    #[cfg(windows)]
    {
        win::restore_all(record)
    }
    #[cfg(not(windows))]
    {
        let _ = record;
        Err(
            "Возврат отключённых программ доступен только в Windows; в Linux используйте \
             sudo sh install.sh --restore-conflicting"
                .to_string(),
        )
    }
}

/// При запуске (Windows, есть рабочий стол): порт занят чужой программой — спросить
/// пользователя, остановить ли её. `true` — программа остановлена, порт можно занимать
/// снова. Ничего не делает без ответа «Да»; при «Нет» объясняет, как сменить порт.
pub fn offer_to_free_port(port: u16, config_path: Option<&Path>, record: Option<&Path>) -> bool {
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        // Пользователь уже ответил в этом запуске (первая установка, затем запуск из
        // исходного каталога) — второй раз не спрашиваем.
        static ANSWERED: AtomicBool = AtomicBool::new(false);
        if ANSWERED.load(Ordering::SeqCst) {
            return false;
        }
        let freed = win::offer_to_free_port(port, config_path, record);
        if !freed {
            ANSWERED.store(true, Ordering::SeqCst);
        }
        freed
    }
    #[cfg(not(windows))]
    {
        let _ = (port, config_path, record);
        false
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win {
    use super::*;
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn from_wide_ptr(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        // SAFETY: `p` указывает на строку UTF-16 с завершающим нулём внутри буфера,
        // заполненного Windows; длина ограничена разумным пределом.
        unsafe {
            let mut len = 0usize;
            while len < 32_768 && *p.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        }
    }

    /// Таблица слушающих сокетов одного семейства.
    fn listener_table(af: u16) -> Option<Vec<u8>> {
        use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
        };
        let mut size: u32 = 0;
        for _ in 0..4 {
            let mut buf = vec![0u8; size as usize];
            let ptr = if buf.is_empty() {
                std::ptr::null_mut()
            } else {
                buf.as_mut_ptr().cast()
            };
            // SAFETY: буфер `buf` длиной `size` байт принадлежит нам (или null при size 0
            // для запроса размера); остальные аргументы — константы.
            let rc = unsafe {
                GetExtendedTcpTable(
                    ptr,
                    &mut size,
                    0,
                    u32::from(af),
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            match rc {
                NO_ERROR => return Some(buf),
                ERROR_INSUFFICIENT_BUFFER => {
                    size = size.saturating_add(1024);
                }
                _ => return None,
            }
        }
        None
    }

    pub(super) fn listening_pids(port: u16) -> Vec<u32> {
        use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
        let mut pids = Vec::new();
        for (af, fam) in [(AF_INET, TcpFamily::V4), (AF_INET6, TcpFamily::V6)] {
            if let Some(buf) = listener_table(af) {
                for pid in parse_tcp_owner_table(&buf, fam, port) {
                    if !pids.contains(&pid) {
                        pids.push(pid);
                    }
                }
            }
        }
        pids
    }

    pub(super) fn process_image_path(pid: u32) -> Option<String> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: обычный вызов WinAPI; дескриптор закрывается ниже.
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h == 0 {
            return None;
        }
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` длиной `len` символов принадлежит нам; `h` открыт выше.
        let ok = unsafe {
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
        };
        // SAFETY: `h` открыт выше и закрывается один раз.
        unsafe {
            CloseHandle(h);
        }
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]))
    }

    /// Активные службы Win32 и их PID.
    pub(super) fn active_services() -> Vec<(ServiceRef, u32)> {
        use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
        use windows_sys::Win32::System::Services::{
            CloseServiceHandle, EnumServicesStatusExW, OpenSCManagerW,
            ENUM_SERVICE_STATUS_PROCESSW, SC_ENUM_PROCESS_INFO, SC_MANAGER_CONNECT,
            SC_MANAGER_ENUMERATE_SERVICE, SERVICE_ACTIVE, SERVICE_WIN32,
        };
        // SAFETY: обычный вызов WinAPI; дескриптор закрывается ниже.
        let scm = unsafe {
            OpenSCManagerW(
                std::ptr::null(),
                std::ptr::null(),
                SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE,
            )
        };
        if scm == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut resume: u32 = 0;
        // Буфер из u64 — выравнивание для структур с указателями.
        let mut buf: Vec<u64> = vec![0; 64 * 1024 / 8];
        loop {
            let mut needed: u32 = 0;
            let mut returned: u32 = 0;
            let bytes = u32::try_from(buf.len() * 8).unwrap_or(u32::MAX);
            // SAFETY: буфер `buf` размером `bytes` принадлежит нам; `scm` открыт выше.
            let ok = unsafe {
                EnumServicesStatusExW(
                    scm,
                    SC_ENUM_PROCESS_INFO,
                    SERVICE_WIN32,
                    SERVICE_ACTIVE,
                    buf.as_mut_ptr().cast(),
                    bytes,
                    &mut needed,
                    &mut returned,
                    &mut resume,
                    std::ptr::null(),
                )
            };
            // SAFETY: вызов без аргументов; код ошибки читается сразу после неудачного вызова.
            let more = ok == 0
                && unsafe { windows_sys::Win32::Foundation::GetLastError() } == ERROR_MORE_DATA;
            if ok == 0 && !more {
                break;
            }
            let items = buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>();
            for i in 0..returned as usize {
                // SAFETY: Windows записала `returned` структур в начало буфера; строки, на
                // которые указывают поля, лежат в том же буфере.
                let item = unsafe { *items.add(i) };
                out.push((
                    ServiceRef {
                        name: from_wide_ptr(item.lpServiceName),
                        display_name: from_wide_ptr(item.lpDisplayName),
                    },
                    item.ServiceStatusProcess.dwProcessId,
                ));
            }
            if !more {
                break;
            }
            if needed as usize > buf.len() * 8 {
                buf = vec![0; (needed as usize).div_ceil(8) + 1];
            }
        }
        // SAFETY: `scm` открыт выше и закрывается один раз.
        unsafe {
            CloseServiceHandle(scm);
        }
        out
    }

    pub(super) fn find_port_owners(port: u16) -> PortListeners {
        let pids = listening_pids(port);
        if pids.is_empty() {
            return PortListeners::default();
        }
        let services = active_services();
        let owners = pids
            .into_iter()
            .map(|pid| {
                let exe_path = process_image_path(pid);
                let name = exe_path
                    .as_deref()
                    .and_then(|p| p.rsplit('\\').next())
                    .map(str::to_string)
                    .unwrap_or_else(|| match pid {
                        0 => "System Idle Process".to_string(),
                        4 => "System".to_string(),
                        _ => String::new(),
                    });
                PortOwner {
                    pid,
                    name,
                    exe_path,
                    services: services
                        .iter()
                        .filter(|(_, p)| *p == pid && pid != 0)
                        .map(|(s, _)| s.clone())
                        .collect(),
                    systemd_unit: None,
                    serial_devices: Vec::new(),
                }
            })
            .collect();
        PortListeners {
            owners,
            unidentified: false,
        }
    }

    /// Значения разделов [`RUN_KEYS`].
    pub(super) fn run_entries() -> Vec<RunEntry> {
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
            KEY_READ, REG_EXPAND_SZ, REG_SZ,
        };
        let mut out = Vec::new();
        for (hive, key) in RUN_KEYS {
            let root = if *hive == "HKCU" {
                HKEY_CURRENT_USER
            } else {
                HKEY_LOCAL_MACHINE
            };
            let key_w = wide(key);
            let mut h: HKEY = 0;
            // SAFETY: строка завершена нулём; `h` — выходной параметр.
            if unsafe { RegOpenKeyExW(root, key_w.as_ptr(), 0, KEY_READ, &mut h) } != ERROR_SUCCESS
            {
                continue;
            }
            for index in 0..1024u32 {
                let mut name = vec![0u16; 16_384];
                let mut name_len = name.len() as u32;
                let mut data = vec![0u16; 16_384];
                let mut data_len = (data.len() * 2) as u32;
                let mut kind: u32 = 0;
                // SAFETY: буферы принадлежат нам, длины переданы в правильных единицах
                // (символы для имени, байты для данных); `h` открыт выше.
                let rc = unsafe {
                    RegEnumValueW(
                        h,
                        index,
                        name.as_mut_ptr(),
                        &mut name_len,
                        std::ptr::null(),
                        &mut kind,
                        data.as_mut_ptr().cast(),
                        &mut data_len,
                    )
                };
                if rc != ERROR_SUCCESS {
                    break;
                }
                if kind != REG_SZ && kind != REG_EXPAND_SZ {
                    continue;
                }
                let n = String::from_utf16_lossy(&name[..(name_len as usize).min(name.len())]);
                let units = (data_len as usize / 2).min(data.len());
                let mut v = &data[..units];
                while let [rest @ .., 0] = v {
                    v = rest;
                }
                out.push(RunEntry {
                    hive: (*hive).to_string(),
                    key: (*key).to_string(),
                    name: n,
                    value: String::from_utf16_lossy(v),
                    expand: kind == REG_EXPAND_SZ,
                });
            }
            // SAFETY: `h` открыт выше и закрывается один раз.
            unsafe {
                RegCloseKey(h);
            }
        }
        out
    }

    fn env_lookup(name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    /// Папки «Автозагрузка» пользователя и общая.
    fn startup_dirs() -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(a) = std::env::var_os("APPDATA") {
            dirs.push(PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\Startup"));
        }
        if let Some(p) = std::env::var_os("ProgramData") {
            dirs.push(PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs\StartUp"));
        }
        dirs
    }

    /// Каталог OpenKKM, куда переносятся отключённые ярлыки.
    pub(super) fn moved_startup_dir() -> Option<PathBuf> {
        crate::autostart::default_windows_install_dir().map(|d| d.join("disabled-startup"))
    }

    fn startup_shortcuts_for(exe: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for dir in startup_dirs() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                let is_lnk = p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk"));
                if !is_lnk {
                    continue;
                }
                if std::fs::read(&p).is_ok_and(|b| b.len() < 1 << 20 && shortcut_mentions(&b, exe))
                {
                    out.push(p);
                }
            }
        }
        out
    }

    /// Тип запуска службы для записи: `auto`, `delayed-auto`, `demand`; `None` — уже
    /// отключена или неизвестно.
    fn service_start_type(name: &str) -> Option<String> {
        use windows_service::service::{ServiceAccess, ServiceStartType};
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        let svc = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .and_then(|m| m.open_service(name, ServiceAccess::QUERY_CONFIG))
            .ok()?;
        let cfg = svc.query_config().ok()?;
        match cfg.start_type {
            ServiceStartType::AutoStart => {
                let delayed = std::process::Command::new("reg.exe")
                    .args([
                        "query",
                        &format!(r"HKLM\SYSTEM\CurrentControlSet\Services\{name}"),
                        "/v",
                        "DelayedAutostart",
                    ])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()
                    .is_ok_and(|o| {
                        o.status.success() && String::from_utf8_lossy(&o.stdout).contains("0x1")
                    });
                Some(if delayed { "delayed-auto" } else { "auto" }.to_string())
            }
            ServiceStartType::OnDemand => Some("demand".to_string()),
            _ => None,
        }
    }

    fn service_disabled(name: &str) -> bool {
        use windows_service::service::{ServiceAccess, ServiceStartType};
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .and_then(|m| m.open_service(name, ServiceAccess::QUERY_CONFIG))
            .and_then(|s| s.query_config())
            .is_ok_and(|c| c.start_type == ServiceStartType::Disabled)
    }

    /// Выполнить сценарий: сначала без прав администратора, при ошибке — через UAC.
    fn run_script(body: &str, timeout_secs: u64) -> Result<bool, String> {
        let wrapped = format!("try {{\n{body}\n}} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}\nexit 0\n");
        let encoded = crate::diagnostics::encode_powershell_command(&wrapped);
        let plain = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if plain.as_ref().is_ok_and(|o| o.status.success()) {
            return Ok(false);
        }
        if let Ok(o) = &plain {
            tracing::info!(
                stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                "Без прав администратора не получилось — запрашиваю UAC"
            );
        }
        let done = std::env::temp_dir().join(format!("openkkm-port-{}.done", uuid::Uuid::new_v4()));
        let script = format!(
            "try {{\n{body}\n$result = 'OK'\n}} catch {{ $result = 'ERR: ' + $_.Exception.Message }}\n[IO.File]::WriteAllText({}, $result)\n",
            ps_quote(&done.to_string_lossy())
        );
        let params = crate::diagnostics::elevated_powershell_params(&script).ok_or_else(|| {
            "Слишком длинная команда для запуска от имени администратора".to_string()
        })?;
        if !crate::diagnostics::launch_elevated_powershell(&params) {
            return Err(
                "Запрос прав администратора (UAC) отклонён — ничего не изменено".to_string(),
            );
        }
        for _ in 0..timeout_secs * 10 {
            if let Ok(status) = std::fs::read_to_string(&done) {
                if !status.is_empty() {
                    let _ = std::fs::remove_file(&done);
                    return if status.trim() == "OK" {
                        Ok(true)
                    } else {
                        Err(status.trim().to_string())
                    };
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = std::fs::remove_file(&done);
        Err(
            "Истекло время ожидания выполнения от имени администратора — подтвердите окно \
             UAC и повторите"
                .to_string(),
        )
    }

    pub(super) fn stop_owner(
        owner: &PortOwner,
        resolution: &Resolution,
        record: Option<&Path>,
    ) -> Result<String, String> {
        let mut plan = DisablePlan::default();
        let mut entries = Vec::new();
        let mut previous = None;
        match resolution {
            Resolution::StopService(svc) => {
                previous = service_start_type(&svc.name);
                plan.service = Some(svc.name.clone());
            }
            Resolution::TerminateProcess => {
                let exe = owner
                    .exe_path
                    .clone()
                    .ok_or_else(|| "не известен путь к программе".to_string())?;
                plan.run_values = run_entries()
                    .into_iter()
                    .filter(|r| run_value_launches(&r.value, &exe, &env_lookup))
                    .collect();
                if let Some(dir) = moved_startup_dir() {
                    for lnk in startup_shortcuts_for(&exe) {
                        let file = lnk
                            .file_name()
                            .map(|f| f.to_os_string())
                            .unwrap_or_default();
                        let dst = dir.join(format!(
                            "{}-{}",
                            chrono::Utc::now().format("%Y%m%d%H%M%S"),
                            PathBuf::from(file).display()
                        ));
                        plan.startup_moves
                            .push((lnk.display().to_string(), dst.display().to_string()));
                    }
                }
                plan.terminate = Some((owner.pid, exe));
            }
            Resolution::OpenKkm | Resolution::InfoOnly(_) => {
                return Err("эту программу OpenKKM не останавливает".to_string());
            }
        }
        let script = build_disable_script(&plan);
        let result = run_script(&script, 40);

        // Записывается то, что действительно отключено (даже при частичном успехе).
        if let Some(svc) = &plan.service {
            if let (Some(prev), true) = (previous, service_disabled(svc)) {
                let display = owner
                    .services
                    .iter()
                    .find(|s| &s.name == svc)
                    .map(|s| s.display_name.clone())
                    .unwrap_or_else(|| svc.clone());
                entries.push(DisabledEntry::WindowsService {
                    name: svc.clone(),
                    display_name: display,
                    previous_start: prev,
                });
            }
        }
        let still: Vec<RunEntry> = run_entries();
        for rv in &plan.run_values {
            if !still
                .iter()
                .any(|s| s.hive == rv.hive && s.key == rv.key && s.name == rv.name)
            {
                entries.push(DisabledEntry::RunValue {
                    hive: rv.hive.clone(),
                    key: rv.key.clone(),
                    name: rv.name.clone(),
                    value: rv.value.clone(),
                    expand: rv.expand,
                });
            }
        }
        for (src, dst) in &plan.startup_moves {
            if !Path::new(src).exists() && Path::new(dst).exists() {
                entries.push(DisabledEntry::StartupFile {
                    original: src.clone(),
                    moved_to: dst.clone(),
                });
            }
        }
        if let Some((_, exe)) = &plan.terminate {
            if result.is_ok() {
                entries.push(DisabledEntry::Process {
                    name: owner.name.clone(),
                    exe_path: exe.clone(),
                });
            }
        }
        let summary: Vec<String> = entries.iter().map(DisabledEntry::describe).collect();
        if let (Some(path), false) = (record, entries.is_empty()) {
            let mut rec = DisabledRecord::load(path).unwrap_or_default();
            rec.merge(entries);
            if let Err(e) = rec.save(path) {
                tracing::warn!(error = %e, "Не удалось записать список отключённых программ");
            }
        }
        let elevated = result?;
        let mut msg = if summary.is_empty() {
            format!("{} остановлена", describe(owner))
        } else {
            format!("Отключено: {}", summary.join("; "))
        };
        if elevated {
            msg.push_str(" (от имени администратора)");
        }
        Ok(msg)
    }

    pub(super) fn restore_all(record: &Path) -> Result<String, String> {
        let rec = DisabledRecord::load(record)?;
        if rec.entries.is_empty() {
            return Ok("Отключённых программ нет".to_string());
        }
        let (script, skipped) = build_restore_script(&rec.entries, moved_startup_dir().as_deref());
        run_script(&script, 60)?;
        let mut started = Vec::new();
        for e in &rec.entries {
            if let DisabledEntry::Process { exe_path, name } = e {
                let exe = Path::new(exe_path);
                if exe.is_file() {
                    let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
                    match std::process::Command::new(exe).current_dir(dir).spawn() {
                        Ok(_) => started.push(name.clone()),
                        Err(e) => {
                            tracing::warn!(error = %e, exe = %exe_path, "Не удалось запустить программу")
                        }
                    }
                }
            }
        }
        let restored: Vec<String> = rec
            .entries
            .iter()
            .map(DisabledEntry::describe)
            .filter(|d| !skipped.contains(d))
            .collect();
        let left = DisabledRecord {
            entries: rec
                .entries
                .iter()
                .filter(|e| skipped.contains(&e.describe()))
                .cloned()
                .collect(),
        };
        left.save(record)?;
        let mut msg = format!("Возвращено: {}", restored.join("; "));
        if !started.is_empty() {
            msg.push_str(&format!("; запущено: {}", started.join(", ")));
        }
        if !skipped.is_empty() {
            msg.push_str(&format!(
                "; не возвращено (запись не прошла проверку): {}",
                skipped.join("; ")
            ));
        }
        Ok(msg)
    }

    fn message_box(text: &str, style: u32) -> i32 {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_SETFOREGROUND, MB_TOPMOST,
        };
        let body = wide(text);
        let title = wide("OpenKKM");
        // SAFETY: обе строки — корректные UTF-16 с завершающим нулём, живут до конца вызова.
        unsafe {
            MessageBoxW(
                0,
                body.as_ptr(),
                title.as_ptr(),
                style | MB_SETFOREGROUND | MB_TOPMOST,
            )
        }
    }

    pub(super) fn offer_to_free_port(
        port: u16,
        config_path: Option<&Path>,
        record: Option<&Path>,
    ) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO,
        };
        let listeners = find_port_owners(port);
        let foreign: Vec<(PortOwner, Resolution)> = listeners
            .owners
            .into_iter()
            .map(|o| {
                let r = decide(&o);
                (o, r)
            })
            .filter(|(_, r)| *r != Resolution::OpenKkm)
            .collect();
        if foreign.is_empty() {
            return false;
        }
        let hint = other_port_hint(port, config_path);
        if let Some((owner, info)) = foreign.iter().find(|(_, r)| !r.is_actionable()) {
            let reason = match info {
                Resolution::InfoOnly(r) => r.as_str(),
                _ => "",
            };
            tracing::warn!(owner = %describe(owner), reason, "Порт занят программой, которую OpenKKM не останавливает");
            message_box(
                &format!(
                    "Порт {port} занят программой {}. Она мешает работе OpenKKM.\n\n\
                     OpenKKM не может остановить её сам: {reason}.\n\n{hint}",
                    describe(owner)
                ),
                MB_OK | MB_ICONWARNING,
            );
            return false;
        }
        for (owner, resolution) in &foreign {
            tracing::warn!(owner = %describe(owner), "Порт занят другой программой — спрашиваю пользователя");
            if message_box(
                &confirm_text(port, owner),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            ) != IDYES
            {
                tracing::info!("Пользователь отказался останавливать программу");
                message_box(&hint, MB_OK | MB_ICONINFORMATION);
                return false;
            }
            match stop_owner(owner, resolution, record) {
                Ok(msg) => tracing::info!(result = %msg, "Программа, занимавшая порт, остановлена"),
                Err(e) => {
                    tracing::error!(error = %e, "Не удалось остановить программу");
                    message_box(
                        &format!("Не удалось остановить {}: {e}\n\n{hint}", describe(owner)),
                        MB_OK | MB_ICONERROR,
                    );
                    return false;
                }
            }
        }
        // Порт освобождается не мгновенно после завершения процесса.
        for _ in 0..40 {
            if listening_pids(port).is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type R = Result<(), Box<dyn std::error::Error>>;

    /// Временный каталог, удаляемый после теста.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> std::io::Result<Self> {
            let p = std::env::temp_dir().join(format!("openkkm-portconf-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p)?;
            Ok(Self(p))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn v4_row(state: u32, port: u16, pid: u32) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(&state.to_ne_bytes());
        r.extend_from_slice(&[127, 0, 0, 1]);
        let mut p = [0u8; 4];
        p[..2].copy_from_slice(&port.to_be_bytes());
        r.extend_from_slice(&p);
        r.extend_from_slice(&[0; 8]);
        r.extend_from_slice(&pid.to_ne_bytes());
        r
    }

    fn v6_row(state: u32, port: u16, pid: u32) -> Vec<u8> {
        let mut r = vec![0u8; 16];
        r.extend_from_slice(&0u32.to_ne_bytes());
        let mut p = [0u8; 4];
        p[..2].copy_from_slice(&port.to_be_bytes());
        r.extend_from_slice(&p);
        r.extend_from_slice(&[0u8; 24]);
        r.extend_from_slice(&state.to_ne_bytes());
        r.extend_from_slice(&pid.to_ne_bytes());
        r
    }

    fn table(rows: &[Vec<u8>]) -> Vec<u8> {
        let mut buf = (rows.len() as u32).to_ne_bytes().to_vec();
        for r in rows {
            buf.extend_from_slice(r);
        }
        buf
    }

    #[test]
    fn windows_tcp_table_rows_are_decoded() {
        let buf = table(&[v4_row(2, 5893, 1200), v4_row(2, 80, 4), v4_row(5, 5893, 77)]);
        assert_eq!(v4_row(2, 1, 1).len(), 24);
        assert_eq!(parse_tcp_owner_table(&buf, TcpFamily::V4, 5893), vec![1200]);
        // Порт 5893 = 0x1705: в поле лежат байты 0x17, 0x05 (сетевой порядок).
        assert_eq!(&buf[4 + 8..4 + 10], &[0x17, 0x05]);
        let buf6 = table(&[v6_row(2, 5893, 3300), v6_row(2, 5894, 3301)]);
        assert_eq!(v6_row(2, 1, 1).len(), 56);
        assert_eq!(
            parse_tcp_owner_table(&buf6, TcpFamily::V6, 5893),
            vec![3300]
        );
    }

    #[test]
    fn truncated_windows_table_is_not_read_past_end() {
        let mut buf = table(&[v4_row(2, 5893, 10), v4_row(2, 5893, 11)]);
        buf.truncate(buf.len() - 3);
        assert_eq!(parse_tcp_owner_table(&buf, TcpFamily::V4, 5893), vec![10]);
        // Заявлено больше строк, чем есть.
        let mut lie = table(&[v4_row(2, 5893, 12)]);
        lie[..4].copy_from_slice(&1000u32.to_ne_bytes());
        assert_eq!(parse_tcp_owner_table(&lie, TcpFamily::V4, 5893), vec![12]);
        assert!(parse_tcp_owner_table(&[1, 0], TcpFamily::V6, 5893).is_empty());
    }

    const PROC_TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:1705 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 41234 1 0000000000000000 100 0 0 10 0
   1: 0100007F:0CEA 00000000:0000 0A 00000000:00000000 00:00000000 00000000   999        0 41300 1 0000000000000000 100 0 0 10 0
   2: 0100007F:1705 0100007F:C350 01 00000000:00000000 00:00000000 00000000     0        0 41999 1 0000000000000000 20 4 30 10 -1
";
    const PROC_TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:1705 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 52000 1 0000000000000000 100 0 0 10 0
";

    #[test]
    fn proc_net_tcp_listeners_are_found_by_port() {
        assert_eq!(
            parse_proc_net_tcp_listen_inodes(PROC_TCP, 5893),
            vec![41234]
        );
        assert_eq!(
            parse_proc_net_tcp_listen_inodes(PROC_TCP, 3306),
            vec![41300]
        );
        assert!(parse_proc_net_tcp_listen_inodes(PROC_TCP, 80).is_empty());
        assert_eq!(
            parse_proc_net_tcp_listen_inodes(PROC_TCP6, 5893),
            vec![52000]
        );
        assert!(parse_proc_net_tcp_listen_inodes("мусор\nбез полей", 5893).is_empty());
    }

    #[test]
    fn fd_links_and_cgroups_are_parsed() {
        assert_eq!(socket_inode_from_link("socket:[41234]"), Some(41234));
        assert_eq!(socket_inode_from_link("pipe:[41234]"), None);
        assert_eq!(socket_inode_from_link("/dev/null"), None);
        assert!(is_serial_device_path("/dev/ttyACM0"));
        assert!(is_serial_device_path("/dev/ttyUSB12"));
        assert!(is_serial_device_path("/dev/ttyS3"));
        assert!(!is_serial_device_path("/dev/tty"));
        assert!(!is_serial_device_path("/dev/pts/1"));
        assert_eq!(
            systemd_unit_from_cgroup("0::/system.slice/pos-http.service\n").as_deref(),
            Some("pos-http.service")
        );
        assert_eq!(
            systemd_unit_from_cgroup(
                "12:pids:/system.slice/x.service\n1:name=systemd:/system.slice/kassa-web.service\n"
            )
            .as_deref(),
            Some("kassa-web.service")
        );
        assert_eq!(
            systemd_unit_from_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/thing.service\n"
            ),
            None
        );
        assert_eq!(
            systemd_unit_from_cgroup("0::/user.slice/user-1000.slice/session-2.scope\n"),
            None
        );
        assert_eq!(systemd_unit_from_cgroup("0::/init.scope\n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn proc_tree_lookup_finds_pid_unit_and_serial_ports() -> R {
        let dir = TempDir::new()?;
        let root = dir.path();
        std::fs::create_dir_all(root.join("net"))?;
        std::fs::write(root.join("net/tcp"), PROC_TCP)?;
        std::fs::write(root.join("net/tcp6"), PROC_TCP6)?;
        let p = root.join("4242");
        std::fs::create_dir_all(p.join("fd"))?;
        std::fs::write(p.join("comm"), "web-kassa\n")?;
        std::fs::write(p.join("cgroup"), "0::/system.slice/web-kassa.service\n")?;
        std::os::unix::fs::symlink("socket:[41234]", p.join("fd/3"))?;
        std::os::unix::fs::symlink("/dev/ttyACM0", p.join("fd/4"))?;
        std::os::unix::fs::symlink("/opt/vendor/bin/web-kassa", p.join("exe"))?;
        let other = root.join("4300");
        std::fs::create_dir_all(other.join("fd"))?;
        std::os::unix::fs::symlink("socket:[999]", other.join("fd/3"))?;
        let found = linux::find_port_owners(root, 5893);
        assert_eq!(found.owners.len(), 1);
        let o = &found.owners[0];
        assert_eq!(o.pid, 4242);
        assert_eq!(o.name, "web-kassa");
        assert_eq!(o.systemd_unit.as_deref(), Some("web-kassa.service"));
        assert_eq!(o.serial_devices, vec!["/dev/ttyACM0".to_string()]);
        assert_eq!(o.exe_path.as_deref(), Some("/opt/vendor/bin/web-kassa"));
        // Сокет IPv6 (52000) никому не принадлежит из видимых — владелец не определён.
        assert!(found.unidentified);
        assert!(linux::find_port_owners(root, 1).owners.is_empty());
        Ok(())
    }

    fn owner(pid: u32, exe: Option<&str>, services: &[(&str, &str)]) -> PortOwner {
        PortOwner {
            pid,
            name: exe
                .and_then(|e| e.rsplit('\\').next())
                .unwrap_or("")
                .to_string(),
            exe_path: exe.map(str::to_string),
            services: services
                .iter()
                .map(|(n, d)| ServiceRef {
                    name: (*n).into(),
                    display_name: (*d).into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    const ROOT: &str = r"C:\Windows";

    #[test]
    fn windows_decision_distinguishes_openkkm_foreign_and_protected() {
        let own = 100;
        // Сам OpenKKM — только штатный захват.
        let me = owner(own, Some(r"C:\x\any.exe"), &[]);
        assert_eq!(decide_windows(&me, own, ROOT), Resolution::OpenKkm);
        let other_copy = owner(
            5,
            Some(r"C:\Users\u\AppData\Local\OpenKKM\openkkm-server.exe"),
            &[],
        );
        assert_eq!(decide_windows(&other_copy, own, ROOT), Resolution::OpenKkm);
        let our_service = owner(6, Some(r"C:\OpenKKM\srv.exe"), &[("OpenKKM", "OpenKKM")]);
        assert_eq!(decide_windows(&our_service, own, ROOT), Resolution::OpenKkm);

        // Чужая программа без службы — завершить процесс.
        let plain = owner(7, Some(r"C:\Program Files\Vendor\cash-http.exe"), &[]);
        assert_eq!(
            decide_windows(&plain, own, ROOT),
            Resolution::TerminateProcess
        );

        // Своя служба в своём процессе — остановить именно службу.
        let svc = owner(
            8,
            Some(r"C:\Program Files\Vendor\svc.exe"),
            &[("VendorHttp", "Касса HTTP")],
        );
        assert_eq!(
            decide_windows(&svc, own, ROOT),
            Resolution::StopService(ServiceRef {
                name: "VendorHttp".into(),
                display_name: "Касса HTTP".into()
            })
        );
        // svchost с одной службой — служба, а не процесс.
        let host1 = owner(
            9,
            Some(r"C:\Windows\System32\svchost.exe"),
            &[("SomeSvc", "Some")],
        );
        assert!(matches!(
            decide_windows(&host1, own, ROOT),
            Resolution::StopService(_)
        ));
    }

    #[test]
    fn windows_protected_processes_are_info_only() {
        let own = 100;
        for pid in [0, 4] {
            let sys = owner(pid, None, &[]);
            assert!(matches!(
                decide_windows(&sys, own, ROOT),
                Resolution::InfoOnly(_)
            ));
        }
        let host = owner(
            9,
            Some(r"C:\Windows\System32\svchost.exe"),
            &[("A", "Служба A"), ("B", "Служба B")],
        );
        let r = decide_windows(&host, own, ROOT);
        assert!(
            matches!(&r, Resolution::InfoOnly(why) if why.contains("Служба A") && why.contains("Служба B")),
            "svchost с несколькими службами нельзя трогать: {r:?}"
        );
        let critical = owner(
            10,
            Some(r"C:\Windows\System32\svchost.exe"),
            &[("RpcSs", "RPC")],
        );
        assert!(matches!(
            decide_windows(&critical, own, ROOT),
            Resolution::InfoOnly(_)
        ));
        let sys_exe = owner(11, Some(r"c:\windows\system32\lsass.exe"), &[]);
        assert!(matches!(
            decide_windows(&sys_exe, own, ROOT),
            Resolution::InfoOnly(_)
        ));
        let unknown = owner(12, None, &[]);
        assert!(matches!(
            decide_windows(&unknown, own, ROOT),
            Resolution::InfoOnly(_)
        ));
        let bad_name = owner(13, Some(r"C:\P\a.exe"), &[("bad'name;", "x")]);
        assert!(matches!(
            decide_windows(&bad_name, own, ROOT),
            Resolution::InfoOnly(_)
        ));
        // Каталог с похожим началом имени — не системный.
        let lookalike = owner(14, Some(r"C:\WindowsApps2\tool.exe"), &[]);
        assert_eq!(
            decide_windows(&lookalike, own, ROOT),
            Resolution::TerminateProcess
        );
    }

    #[test]
    fn linux_decision_never_acts_and_gives_exact_command() {
        let own = 100;
        let mut o = PortOwner {
            pid: 300,
            name: "web-kassa".into(),
            systemd_unit: Some("web-kassa.service".into()),
            ..Default::default()
        };
        let r = decide_linux(&o, own);
        assert!(
            matches!(&r, Resolution::InfoOnly(w) if w.contains("sudo systemctl disable --now web-kassa.service")),
            "{r:?}"
        );
        o.systemd_unit = Some("openkkm.service".into());
        assert_eq!(decide_linux(&o, own), Resolution::OpenKkm);
        let init = PortOwner {
            pid: 1,
            name: "systemd".into(),
            ..Default::default()
        };
        let r = decide_linux(&init, own);
        assert!(matches!(&r, Resolution::InfoOnly(w) if w.contains("list-sockets")));
        assert!(!r.is_actionable());
    }

    #[test]
    fn description_contains_runtime_names() {
        let o = owner(
            8,
            Some(r"C:\Program Files\Vendor\svc.exe"),
            &[("VendorHttp", "Касса HTTP")],
        );
        let d = describe(&o);
        assert!(d.contains("«svc.exe»"));
        assert!(d.contains(r"C:\Program Files\Vendor\svc.exe"));
        assert!(d.contains("служба «Касса HTTP» (VendorHttp)"));
        assert!(d.contains("PID 8"));
        let q = confirm_text(5893, &o);
        assert!(q.starts_with("Порт 5893 занят программой «svc.exe»"));
        assert!(q.contains("Остановить её и отключить автозапуск?"));
        assert!(other_port_hint(5893, None).contains("port = 5894"));
    }

    #[test]
    fn record_roundtrip_merge_keeps_first_state() -> R {
        let dir = TempDir::new()?;
        let path = dir.path().join("sub").join(RECORD_FILE);
        assert_eq!(DisabledRecord::load(&path)?, DisabledRecord::default());
        let mut rec = DisabledRecord::default();
        rec.merge(vec![
            DisabledEntry::WindowsService {
                name: "VendorHttp".into(),
                display_name: "Касса HTTP".into(),
                previous_start: "delayed-auto".into(),
            },
            DisabledEntry::RunValue {
                hive: "HKCU".into(),
                key: RUN_KEYS[0].1.into(),
                name: "Касса".into(),
                value: r#""C:\P\k.exe" /tray"#.into(),
                expand: false,
            },
        ]);
        // Повторное отключение той же службы не затирает прежний тип запуска.
        rec.merge(vec![DisabledEntry::WindowsService {
            name: "vendorhttp".into(),
            display_name: "Касса HTTP".into(),
            previous_start: "demand".into(),
        }]);
        assert_eq!(rec.entries.len(), 2);
        rec.save(&path)?;
        let back = DisabledRecord::load(&path)?;
        assert_eq!(back, rec);
        let text = std::fs::read_to_string(&path)?;
        assert!(text.contains("\"kind\": \"windows_service\""));
        assert!(text.contains("delayed-auto"));
        // Пустой список удаляет файл.
        DisabledRecord::default().save(&path)?;
        assert!(!path.exists());
        std::fs::write(&path, "{не json")?;
        assert!(DisabledRecord::load(&path).is_err());
        Ok(())
    }

    #[test]
    fn run_values_and_shortcuts_are_matched_by_full_path() {
        let env = |n: &str| (n == "ProgramFiles").then(|| r"C:\Program Files".to_string());
        let exe = r"C:\Program Files\Vendor\cash-http.exe";
        assert!(run_value_launches(
            r#""C:\Program Files\Vendor\cash-http.exe" -tray"#,
            exe,
            &env
        ));
        assert!(run_value_launches(
            r"c:\program files\vendor\CASH-HTTP.EXE /min",
            exe,
            &env
        ));
        assert!(run_value_launches(
            r"%ProgramFiles%\Vendor\cash-http.exe",
            exe,
            &env
        ));
        assert!(!run_value_launches(
            r"C:\Program Files\Vendor\cash-http-updater.exe",
            exe,
            &env
        ));
        assert!(!run_value_launches(
            r#""C:\Other\cash-http.exe""#,
            exe,
            &env
        ));
        assert_eq!(expand_env_vars("100%", &env), "100%");
        assert_eq!(expand_env_vars("%NOPE%\\a", &env), "%NOPE%\\a");

        let mut lnk = vec![0x4c, 0, 0, 0, 1, 2, 3];
        lnk.extend(exe.encode_utf16().flat_map(u16::to_le_bytes));
        assert!(shortcut_mentions(&lnk, &exe.to_uppercase()));
        let mut odd = vec![7u8];
        odd.extend_from_slice(&lnk);
        assert!(shortcut_mentions(&odd, exe));
        let (cp, _, _) = encoding_rs::WINDOWS_1251.encode(r"C:\Касса\web.exe");
        let mut ansi = b"L\0\0\0".to_vec();
        ansi.extend_from_slice(&cp);
        assert!(shortcut_mentions(&ansi, r"c:\касса\web.exe"));
        assert!(!shortcut_mentions(&ansi, r"C:\Касса\other.exe"));
    }

    #[test]
    fn powershell_strings_cannot_break_out_of_quotes() {
        assert_eq!(ps_quote("a'b"), "'a''b'");
        assert_eq!(ps_quote("x\u{2019}; rm"), "'x\u{2019}\u{2019}; rm'");
        let plan = DisablePlan {
            service: Some("VendorHttp".into()),
            terminate: Some((42, r"C:\P\it's.exe".into())),
            run_values: vec![RunEntry {
                hive: "HKCU".into(),
                key: RUN_KEYS[0].1.into(),
                name: "x'; Remove-Item C:\\ -Recurse; '".into(),
                value: String::new(),
                expand: false,
            }],
            startup_moves: vec![],
        };
        let s = build_disable_script(&plan);
        assert!(s.contains("-Name 'x''; Remove-Item C:\\ -Recurse; '''"));
        assert!(s.contains("sc.exe config 'VendorHttp' start= disabled"));
        assert!(s.contains(r"($p.Path -ne 'C:\P\it''s.exe')"));
        assert!(s.contains("Get-Process -Id 42"));
    }

    #[test]
    fn restore_script_only_accepts_known_locations() {
        let moved = Path::new(r"C:\Users\u\AppData\Local\OpenKKM\disabled-startup");
        let entries = vec![
            DisabledEntry::WindowsService {
                name: "VendorHttp".into(),
                display_name: "Касса".into(),
                previous_start: "delayed-auto".into(),
            },
            DisabledEntry::WindowsService {
                name: "RpcSs".into(),
                display_name: "RPC".into(),
                previous_start: "auto".into(),
            },
            DisabledEntry::WindowsService {
                name: "Other".into(),
                display_name: "Other".into(),
                previous_start: "boot".into(),
            },
            DisabledEntry::RunValue {
                hive: "HKLM".into(),
                key: r"Software\Microsoft\Windows\CurrentVersion\RunOnce".into(),
                name: "evil".into(),
                value: "x".into(),
                expand: false,
            },
            DisabledEntry::RunValue {
                hive: "HKCU".into(),
                key: RUN_KEYS[0].1.into(),
                name: "Касса".into(),
                value: r"%ProgramFiles%\V\k.exe".into(),
                expand: true,
            },
            DisabledEntry::StartupFile {
                original: r"C:\Users\u\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Startup\K.lnk".into(),
                moved_to: r"C:\Users\u\AppData\Local\OpenKKM\disabled-startup\1-K.lnk".into(),
            },
            DisabledEntry::StartupFile {
                original: r"C:\Windows\System32\drivers\etc\hosts".into(),
                moved_to: r"C:\Users\u\AppData\Local\OpenKKM\disabled-startup\hosts".into(),
            },
        ];
        let (s, skipped) = build_restore_script(&entries, Some(moved));
        assert!(s.contains("sc.exe config 'VendorHttp' start= delayed-auto"));
        assert!(s.contains("Start-Service -Name 'VendorHttp'"));
        assert!(!s.contains("RpcSs") && !s.contains("'Other'") && !s.contains("RunOnce"));
        assert!(s.contains("-PropertyType ExpandString"));
        assert!(s.contains("K.lnk"));
        assert!(!s.contains("hosts"));
        assert_eq!(skipped.len(), 4);
    }

    /// Настоящая таблица ОС: собственный слушающий сокет находится с PID и путём файла.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn real_lookup_finds_own_listener() -> R {
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = l.local_addr()?.port();
        let found = find_port_owners(port);
        let me = found
            .owners
            .iter()
            .find(|o| o.pid == std::process::id())
            .ok_or("собственный сокет не найден")?;
        assert!(me.exe_path.as_deref().is_some_and(|p| !p.is_empty()));
        assert_eq!(decide(me), Resolution::OpenKkm);
        drop(l);
        Ok(())
    }

    #[test]
    fn linux_installer_list_is_read() {
        let units = parse_linux_conflicts_list(
            "kassa-web.service enabled active\n\nmalformed\nother.service disabled inactive\n",
        );
        assert_eq!(units, vec!["kassa-web.service", "other.service"]);
    }

    #[test]
    fn command_line_program_handles_quotes_and_arguments() {
        assert_eq!(
            command_line_program(r#""C:\A B\x.exe" -a"#).as_deref(),
            Some(r"C:\A B\x.exe")
        );
        assert_eq!(
            command_line_program(r"C:\A B\x.exe -a").as_deref(),
            Some(r"C:\A B\x.exe")
        );
        assert_eq!(command_line_program("prog --x").as_deref(), Some("prog"));
        assert_eq!(command_line_program(r#""unterminated"#), None);
        assert!(windows_path_within(
            r"C:\Windows\System32\a.exe",
            r"C:\Windows\"
        ));
        assert!(!windows_path_within(r"C:\Windows", r"C:\Windows"));
        assert!(same_windows_path("C:/A/b.EXE", r"c:\a\B.exe"));
    }
}
