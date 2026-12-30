pub mod lan;
pub mod probe;
pub mod usb;

use openkkm_core::config::{
    AtolDeviceSettings, DeviceConfig, DeviceKind, DiscoveryConfig, InpasDeviceSettings,
    TransportConfig,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

async fn confirm_dualconnector(url: &str) -> bool {
    use openkkm_driver_inpas::{
        dualconnector::DualConnectorHttpClient,
        protocol::{ops, tags, SmartSaleMessage},
    };
    let Ok(client) = DualConnectorHttpClient::new(url.to_owned()) else {
        return false;
    };
    let mut ping = SmartSaleMessage::new();
    ping.set_str(tags::OPERATION_CODE, ops::SERVICE);
    ping.set_str(tags::COMMAND_MODE, "1");
    let limit = Duration::from_secs(3);
    let Ok(Ok(reply)) = tokio::time::timeout(limit, client.exchange(&ping, limit)).await else {
        return false;
    };
    reply.get_str(tags::OPERATION_CODE).as_deref() == Some(ops::SERVICE)
        && [
            tags::TERMINAL_ID,
            tags::STATUS,
            tags::COMMAND_RESULT,
            tags::DEVICE_SER_NUMBER,
        ]
        .iter()
        .any(|&tag| reply.get_str(tag).is_some_and(|v| !v.trim().is_empty()))
}

/// A physical device detected via USB/COM or LAN Plug-and-Play probing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredDevice {
    pub kind: DeviceKind,
    pub display_name: String,
    /// Stable hardware identity (KKT serial number, INPAS TerminalID, USB serial, or MAC).
    pub hardware_id: String,
    pub transport: TransportConfig,
    pub serial_number: Option<String>,
    pub terminal_id: Option<String>,
    pub mac_address: Option<String>,
    pub usb_vid_pid: Option<String>,
    pub firmware_version: Option<String>,
}

impl DiscoveredDevice {
    /// Convert a discovered physical device into a ready-to-run `DeviceConfig`.
    pub fn to_device_config(&self, num_device: u32, existing_id: Option<String>) -> DeviceConfig {
        let atol = if self.kind == DeviceKind::Atol5 {
            Some(AtolDeviceSettings::default())
        } else {
            None
        };
        let inpas = if self.kind == DeviceKind::InpasSmartSale {
            let mut s = InpasDeviceSettings::default();
            if let Some(ref tid) = self.terminal_id {
                if !tid.is_empty() {
                    s.terminal_id = tid.clone();
                }
            }
            Some(s)
        } else {
            None
        };
        DeviceConfig {
            num_device,
            id_device: existing_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            name: self.display_name.clone(),
            kind: self.kind,
            enabled: true,
            hardware_id: Some(self.hardware_id.clone()),
            auto_managed: true,
            transport: self.transport.clone(),
            atol,
            dreamkas: None,
            shtrih: None,
            inpas,
            sberbank: None,
            scale: None,
            atol_online: None,
        }
    }
}

/// Интервал по умолчанию между зондами DualConnector.dll (каждый зонд — служебная операция на
/// терминале через PowerShell/DLL, поэтому повторять его на каждом цикле скана нельзя).
pub const DEFAULT_DLL_PROBE_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Параметры активного зондирования при скане Plug-and-Play.
///
/// Умолчания безопасны: активные кадры уходят только в порты/хосты известных производителей.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Разрешить активные кадры АТОЛ 5.x / INPAS в COM-порты без известного VID
    /// (универсальные USB-COM адаптеры, неизвестные устройства).
    pub probe_unknown_serial: bool,
    /// Разрешить зондирование LAN-соседей без OUI известных производителей терминалов/ККТ.
    pub probe_unknown_lan: bool,
    /// Минимальный интервал между зондами DualConnector.dll в пределах процесса.
    pub dll_probe_min_interval: Duration,
    /// Эквайринговое устройство сейчас выполняет операцию — зонд DualConnector запрещён.
    pub acquiring_busy: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            probe_unknown_serial: false,
            probe_unknown_lan: false,
            dll_probe_min_interval: DEFAULT_DLL_PROBE_INTERVAL,
            acquiring_busy: false,
        }
    }
}

/// Пора ли выполнять очередной зонд DualConnector.dll.
pub fn dll_probe_due(last: Option<Instant>, now: Instant, interval: Duration) -> bool {
    match last {
        None => true,
        Some(prev) => now.saturating_duration_since(prev) >= interval,
    }
}

/// Результат последнего зонда DualConnector.dll: момент запуска и найденный терминал.
#[derive(Debug, Default)]
struct DllProbeState {
    last: Option<Instant>,
    device: Option<DiscoveredDevice>,
}

/// Решение о зонде DualConnector.dll на текущем скане.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // короткоживущее значение, не хранится
enum DllProbeDecision {
    /// Зонд пора выполнить (окно занято на текущий момент).
    Run,
    /// Зонд выполнялся недавно — используется его результат.
    Cached(Option<DiscoveredDevice>),
}

/// Атомарно решает, выполнять ли зонд: при `Run` момент запуска сразу фиксируется в `state`,
/// поэтому параллельный скан в том же окне получит `Cached`.
fn decide_dll_probe(
    state: &mut DllProbeState,
    now: Instant,
    interval: Duration,
) -> DllProbeDecision {
    if dll_probe_due(state.last, now, interval) {
        state.last = Some(now);
        state.device = None;
        DllProbeDecision::Run
    } else {
        DllProbeDecision::Cached(state.device.clone())
    }
}

static LAST_DLL_PROBE: Mutex<DllProbeState> = Mutex::new(DllProbeState {
    last: None,
    device: None,
});

fn with_dll_probe_state<T>(f: impl FnOnce(&mut DllProbeState) -> T) -> T {
    let mut guard = LAST_DLL_PROBE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut guard)
}

/// Snapshot of currently attached serial ports (used to detect USB plug/unplug events cheaply).
pub fn serial_port_signature() -> Vec<String> {
    signature_of(usb::enumerate_serial_candidates())
}

/// Асинхронная версия [`serial_port_signature`] для вызова из async-кода (перечисление портов
/// выполняется в `spawn_blocking`).
pub async fn serial_port_signature_async() -> Vec<String> {
    signature_of(usb::enumerate_serial_candidates_async().await)
}

fn signature_of(candidates: Vec<usb::SerialCandidate>) -> Vec<String> {
    let mut ports: Vec<String> = candidates
        .into_iter()
        .map(|c| {
            format!(
                "{}:{:04x}:{:04x}:{}",
                c.port_name,
                c.vid.unwrap_or(0),
                c.pid.unwrap_or(0),
                c.usb_serial.as_deref().unwrap_or("")
            )
        })
        .collect();
    ports.sort();
    ports
}

/// Run a full Plug-and-Play discovery scan across USB/COM ports and (optionally) LAN ARP neighbors.
/// Skips endpoints already actively owned by `busy_endpoints` so running devices are never disturbed!
pub async fn scan_all(
    cfg: &DiscoveryConfig,
    busy_endpoints: &HashSet<String>,
) -> Vec<DiscoveredDevice> {
    scan_all_with(cfg, busy_endpoints, &ScanOptions::default()).await
}

/// То же, что [`scan_all`], с явными параметрами активного зондирования.
pub async fn scan_all_with(
    cfg: &DiscoveryConfig,
    busy_endpoints: &HashSet<String>,
    opts: &ScanOptions,
) -> Vec<DiscoveredDevice> {
    let mut found = Vec::new();
    let mut seen_hw_ids = HashSet::new();

    // 0. Fast USB Auto-Probe for ATOL via installed ATOL Driver v10 (fptr10.dll / libfptr10.so)
    static USB_PROBE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    if let Some(guard) = (!busy_endpoints.contains("usb://atol"))
        .then(|| USB_PROBE.try_lock().ok())
        .flatten()
    {
        let dto_probe = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                openkkm_driver_atol::dto10::probe_usb_atol_dto10(None)
            }),
        )
        .await;
        if let Ok(Ok(Some(info))) = dto_probe {
            let root = info.get("deviceInfo").unwrap_or(&info);
            let sn = root
                .get("serialNumber")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string();
            let model = root
                .get("modelName")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("АТОЛ 5.x");
            let fw = root
                .get("configurationVersion")
                .or_else(|| root.get("firmwareVersion"))
                .and_then(serde_json::Value::as_str)
                .map(String::from);
            let hw_id = if !sn.is_empty() {
                format!("atol:{sn}")
            } else {
                "atol:usb-auto".to_string()
            };
            let display_name = if sn.is_empty() {
                model.to_string()
            } else {
                format!("{model} ({sn})")
            };
            if seen_hw_ids.insert(hw_id.clone()) {
                found.push(DiscoveredDevice {
                    kind: DeviceKind::Atol5,
                    display_name,
                    hardware_id: hw_id,
                    transport: TransportConfig::UsbAuto,
                    serial_number: if sn.is_empty() { None } else { Some(sn) },
                    terminal_id: None,
                    mac_address: None,
                    usb_vid_pid: Some("2912:AUTO".to_string()),
                    firmware_version: fw,
                });
            }
        }
    }

    // 0b. Fast local probe for INPAS DualConnector 2.0 (DC Service / DCProxy HTTP XML on 127.0.0.1:9015)
    let mut inpas_managed_by_dc = busy_endpoints.iter().any(|e| {
        e.starts_with("dualconnector-dll://")
            || e.starts_with("http://")
            || e.starts_with("https://")
    });
    let dc_probe = tokio::task::spawn_blocking(
        openkkm_driver_inpas::dualconnector::detect_local_dualconnector_port,
    )
    .await;
    if let Ok(dc_port) = dc_probe {
        let http_url = format!("http://127.0.0.1:{dc_port}");
        if busy_endpoints.contains(&http_url) {
            inpas_managed_by_dc = true;
        } else if confirm_dualconnector(&http_url).await {
            inpas_managed_by_dc = true;
            let hw_id = format!("inpas:dualconnector-http-{dc_port}");
            if seen_hw_ids.insert(hw_id.clone()) {
                found.push(DiscoveredDevice {
                    kind: DeviceKind::InpasSmartSale,
                    display_name: format!("INPAS DualConnector 2.0 (127.0.0.1:{dc_port})"),
                    hardware_id: hw_id,
                    transport: TransportConfig::Http {
                        url: http_url,
                        timeout_ms: 60_000,
                    },
                    serial_number: None,
                    terminal_id: None,
                    mac_address: None,
                    usb_vid_pid: None,
                    firmware_version: Some("INPAS-DC-2.0-HTTP".to_string()),
                });
            }
        }
    }

    if !inpas_managed_by_dc {
        use openkkm_driver_inpas::dualconnector_dll::DualConnectorDllClient;
        if let Ok(client) = DualConnectorDllClient::new(None) {
            // DualConnector.dll установлен: зонд (служебная операция на терминале) выполняется не
            // чаще `dll_probe_min_interval` и никогда — во время операции эквайринга.
            let decision = if opts.acquiring_busy {
                None
            } else {
                Some(with_dll_probe_state(|s| {
                    decide_dll_probe(s, Instant::now(), opts.dll_probe_min_interval)
                }))
            };
            let dll_device = match decision {
                Some(DllProbeDecision::Run) => {
                    let probed = client
                        .probe_terminal(std::time::Duration::from_secs(10))
                        .await
                        .ok()
                        .map(|tid| DiscoveredDevice {
                            kind: DeviceKind::InpasSmartSale,
                            display_name: format!("INPAS DualConnector №{tid}"),
                            hardware_id: format!("inpas:{tid}"),
                            transport: TransportConfig::DualConnectorDll {
                                dll_path: Some(client.dll_path().display().to_string()),
                                timeout_ms: 180_000,
                            },
                            serial_number: None,
                            terminal_id: Some(tid),
                            mac_address: None,
                            usb_vid_pid: None,
                            firmware_version: Some("INPAS-DC-DLL".into()),
                        });
                    with_dll_probe_state(|s| s.device = probed.clone());
                    probed
                }
                Some(DllProbeDecision::Cached(cached)) => cached,
                None => {
                    // Идёт операция эквайринга: PAX-порты на этом скане не трогаем вовсе.
                    inpas_managed_by_dc = true;
                    None
                }
            };
            if let Some(dev) = dll_device {
                inpas_managed_by_dc = true;
                if seen_hw_ids.insert(dev.hardware_id.clone()) {
                    found.push(dev);
                }
            }
        }
    }

    // 1. Scan USB / Serial ports in parallel
    let serial_candidates = usb::enumerate_serial_candidates_async().await;
    let mut serial_tasks = Vec::new();
    for cand in serial_candidates {
        // Never touch PAX/INPAS USB-COM ports when DualConnector (HTTP or DLL) is installed on this PC
        if inpas_managed_by_dc && cand.hint != usb::UsbVendorHint::Atol {
            continue;
        }
        if probe::serial_probe_plan(cand.hint, !inpas_managed_by_dc, opts.probe_unknown_serial)
            == (false, false)
        {
            continue;
        }
        let allow_unknown = opts.probe_unknown_serial;
        let canonical = openkkm_transport::serial::canonical_port_name(&cand.port_name);
        let ep_key = format!("serial://{canonical}");
        if busy_endpoints.contains(&ep_key)
            || openkkm_transport::serial::is_port_held_by_self(&canonical)
        {
            continue;
        }
        let bauds = cfg.serial_baud_rates.clone();
        serial_tasks.push(tokio::spawn(async move {
            probe::probe_serial_candidate(&cand, &bauds, !inpas_managed_by_dc, allow_unknown).await
        }));
    }

    for task in serial_tasks {
        if let Ok(Some(dev)) = task.await {
            if seen_hw_ids.insert(dev.hardware_id.clone()) {
                found.push(dev);
            }
        }
    }

    // 2. Scan LAN ARP neighbors (PAX Q25 / PAX S300 Ethernet terminals & network ATOL KKT)
    if cfg.scan_lan {
        let lan_candidates = lan::select_lan_probe_targets(
            lan::enumerate_lan_candidates_async().await,
            opts.probe_unknown_lan,
        );
        let mut lan_tasks = Vec::new();
        for host in lan_candidates {
            let inpas_ports = cfg.inpas_tcp_ports.clone();
            let atol_ports = cfg.atol_tcp_ports.clone();
            let busy = busy_endpoints.clone();
            lan_tasks.push(tokio::spawn(async move {
                probe::probe_lan_candidate(&host, &inpas_ports, &atol_ports, &busy).await
            }));
        }
        for task in lan_tasks {
            if let Ok(Some(dev)) = task.await {
                if seen_hw_ids.insert(dev.hardware_id.clone()) {
                    found.push(dev);
                }
            }
        }
    }

    tracing::info!(discovered = found.len(), "Plug-and-Play scan finished");
    found
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn default_scan_options_are_conservative() {
        let opts = ScanOptions::default();
        assert!(!opts.probe_unknown_serial);
        assert!(!opts.probe_unknown_lan);
        assert!(!opts.acquiring_busy);
        assert!(opts.dll_probe_min_interval >= Duration::from_secs(60));
    }

    #[test]
    fn dll_probe_is_rate_limited_and_reuses_last_result() {
        let interval = Duration::from_secs(600);
        let t0 = Instant::now();
        let mut state = DllProbeState::default();
        assert!(matches!(
            decide_dll_probe(&mut state, t0, interval),
            DllProbeDecision::Run
        ));
        state.device = Some(DiscoveredDevice {
            kind: DeviceKind::InpasSmartSale,
            display_name: "INPAS DualConnector №1".into(),
            hardware_id: "inpas:00000001".into(),
            transport: TransportConfig::Virtual,
            serial_number: None,
            terminal_id: Some("00000001".into()),
            mac_address: None,
            usb_vid_pid: None,
            firmware_version: None,
        });
        // Повторный скан через минуту — без зонда, с прежним результатом.
        match decide_dll_probe(&mut state, t0 + Duration::from_secs(60), interval) {
            DllProbeDecision::Cached(Some(dev)) => assert_eq!(dev.hardware_id, "inpas:00000001"),
            other => unreachable!("ожидался кэш, получено {other:?}"),
        }
        // По истечении интервала — снова зонд.
        assert!(matches!(
            decide_dll_probe(&mut state, t0 + interval, interval),
            DllProbeDecision::Run
        ));
        assert!(dll_probe_due(None, t0, interval));
        assert!(!dll_probe_due(
            Some(t0),
            t0 + Duration::from_secs(1),
            interval
        ));
    }

    #[tokio::test]
    async fn async_port_signature_matches_sync() {
        let a = serial_port_signature_async().await;
        let b = serial_port_signature();
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn only_service_xml_confirms_dc() -> std::io::Result<()> {
        for (body, confirmed) in [
            ("<html>OK</html>", false),
            (
                r#"<response><field id="25">1</field><field id="39">1</field></response>"#,
                false,
            ),
            (
                r#"<response><field id="25">63</field><field id="27">123</field></response>"#,
                true,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}", listener.local_addr()?);
            let serve = async {
                let (mut socket, _) = listener.accept().await?;
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await?;
                assert!(buf[..n].starts_with(b"POST "));
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await
            };
            let (response, found) = tokio::join!(serve, confirm_dualconnector(&url));
            response?;
            assert_eq!(found, confirmed);
        }
        Ok(())
    }
}
