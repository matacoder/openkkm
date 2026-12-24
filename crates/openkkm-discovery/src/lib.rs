pub mod lan;
pub mod probe;
pub mod usb;

use openkkm_core::config::{
    AtolDeviceSettings, DeviceConfig, DeviceKind, DiscoveryConfig, InpasDeviceSettings,
    TransportConfig,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::Duration;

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
            shtrih: None,
            inpas,
            sberbank: None,
            scale: None,
        }
    }
}

/// Snapshot of currently attached serial ports (used to detect USB plug/unplug events cheaply).
pub fn serial_port_signature() -> Vec<String> {
    let mut ports: Vec<String> = usb::enumerate_serial_candidates()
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
    let mut inpas_managed_by_dc = busy_endpoints
        .iter()
        .any(|e| e.starts_with("dualconnector-dll://"));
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

    // 0c. If INPAS DualConnector.dll is installed on Windows, prefer it automatically over raw COM probing
    // so USB terminals configured for PC Host-Proxy work in 1 click without touching COM ports directly!
    if !inpas_managed_by_dc {
        if let Some(dll_path) =
            openkkm_driver_inpas::dualconnector_dll::find_installed_dualconnector_dll()
        {
            inpas_managed_by_dc = true;
            let path_str = dll_path.display().to_string();
            let ep = format!("dualconnector-dll://{path_str}");
            let hw_id = "inpas:dualconnector-dll".to_string();
            if !busy_endpoints.contains(&ep) && seen_hw_ids.insert(hw_id.clone()) {
                found.push(DiscoveredDevice {
                    kind: DeviceKind::InpasSmartSale,
                    display_name: "INPAS: DualConnector (ПО банка)".to_string(),
                    hardware_id: hw_id,
                    transport: TransportConfig::DualConnectorDll {
                        dll_path: Some(path_str),
                        timeout_ms: 60_000,
                    },
                    serial_number: None,
                    terminal_id: None,
                    mac_address: None,
                    usb_vid_pid: None,
                    firmware_version: Some("INPAS-DC-DLL".to_string()),
                });
            }
        }
    }

    // 1. Scan USB / Serial ports in parallel
    let serial_candidates = usb::enumerate_serial_candidates();
    let mut serial_tasks = Vec::new();
    for cand in serial_candidates {
        // Never touch PAX/INPAS USB-COM ports when DualConnector (HTTP or DLL) is installed on this PC
        if inpas_managed_by_dc && cand.hint == usb::UsbVendorHint::InpasTerminal {
            continue;
        }
        let canonical = openkkm_transport::serial::canonical_port_name(&cand.port_name);
        let ep_key = format!("serial://{canonical}");
        if busy_endpoints.contains(&ep_key)
            || openkkm_transport::serial::is_port_held_by_self(&canonical)
        {
            continue;
        }
        let bauds = cfg.serial_baud_rates.clone();
        serial_tasks.push(tokio::spawn(async move {
            probe::probe_serial_candidate(&cand, &bauds).await
        }));
    }

    for task in serial_tasks {
        if let Ok(Some(dev)) = task.await {
            if inpas_managed_by_dc && dev.kind == DeviceKind::InpasSmartSale {
                continue;
            }
            if seen_hw_ids.insert(dev.hardware_id.clone()) {
                found.push(dev);
            }
        }
    }

    // 2. Scan LAN ARP neighbors (PAX Q25 / PAX S300 Ethernet terminals & network ATOL KKT)
    if cfg.scan_lan {
        let lan_candidates = lan::enumerate_lan_candidates();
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
