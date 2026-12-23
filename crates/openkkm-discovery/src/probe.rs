use crate::lan::LanCandidate;
use crate::usb::{SerialCandidate, UsbVendorHint};
use crate::DiscoveredDevice;
use openkkm_core::config::{DeviceKind, TransportConfig};
use openkkm_driver_atol::protocol as atol_proto;
use openkkm_driver_inpas::protocol::{self as inpas_proto, ops as inpas_ops, tags as inpas_tags, SmartSaleMessage};
use openkkm_transport::serial::SerialTransport;
use openkkm_transport::tcp::TcpTransport;
use openkkm_transport::ByteTransport;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;

const PROBE_IO_TIMEOUT: Duration = Duration::from_millis(700);
const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_millis(1400);
const INPAS_PROBE_IO_TIMEOUT: Duration = Duration::from_millis(1000);
const INPAS_PROBE_TOTAL_TIMEOUT: Duration = Duration::from_millis(2200);
const TCP_PROBE_CONNECT_TIMEOUT: Duration = Duration::from_millis(350);

/// Probe a single transport for ATOL Platform 5.0 (`getDeviceStatus`).
pub async fn probe_atol5_transport(
    transport: &mut dyn ByteTransport,
    transport_cfg: TransportConfig,
    usb_vid_pid: Option<String>,
    mac_address: Option<String>,
) -> Option<DiscoveredDevice> {
    if transport.connect().await.is_err() {
        return None;
    }
    let payload = serde_json::to_vec(&json!({ "type": "getDeviceStatus" })).ok()?;
    let res = atol_proto::execute_task_buffer(
        transport,
        0x01,
        &payload,
        PROBE_IO_TIMEOUT,
        PROBE_TOTAL_TIMEOUT,
    )
    .await;
    transport.disconnect().await;

    let bytes = res.ok()?;
    let status: Value = serde_json::from_slice(&bytes).ok()?;
    let sn = status
        .get("serialNumber")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let model = status
        .get("modelName")
        .and_then(Value::as_str)
        .unwrap_or("АТОЛ 5.x");
    let fw = status
        .get("firmwareVersion")
        .and_then(Value::as_str)
        .map(String::from);

    let hw_id = if !sn.is_empty() {
        format!("atol:{sn}")
    } else {
        format!("atol:{}", transport.endpoint())
    };
    let display_name = if sn.is_empty() {
        model.to_string()
    } else {
        format!("{model} ({sn})")
    };

    Some(DiscoveredDevice {
        kind: DeviceKind::Atol5,
        display_name,
        hardware_id: hw_id,
        transport: transport_cfg,
        serial_number: if sn.is_empty() { None } else { Some(sn) },
        terminal_id: None,
        mac_address,
        usb_vid_pid,
        firmware_version: fw,
    })
}

/// Probe a single transport for an INPAS SmartSale (PAX S300 / Q25 / Verifone) acquiring terminal.
pub async fn probe_inpas_transport(
    transport: &mut dyn ByteTransport,
    transport_cfg: TransportConfig,
    usb_vid_pid: Option<String>,
    mac_address: Option<String>,
) -> Option<DiscoveredDevice> {
    if transport.connect().await.is_err() {
        return None;
    }
    let mut ping = SmartSaleMessage::new();
    ping.set_str(inpas_tags::OPERATION_CODE, inpas_ops::SERVICE);
    ping.set_str(inpas_tags::COMMAND_MODE, "1");
    ping.set_str(inpas_tags::MODEL_NO, "EFT:SW:OpenKKM;0.1;;SA:;2;");

    transport.purge_rx().await;
    let outcome = match inpas_proto::send_frame(transport, &ping, INPAS_PROBE_IO_TIMEOUT).await {
        Ok(o) => o,
        Err(_) => {
            transport.disconnect().await;
            return None;
        }
    };
    let reply = inpas_proto::receive_frame_ex(
        transport,
        INPAS_PROBE_IO_TIMEOUT,
        INPAS_PROBE_TOTAL_TIMEOUT,
        outcome == inpas_proto::SendOutcome::IncomingStx,
    )
    .await
    .ok();
    transport.disconnect().await;

    // Even if Op=63 timed out waiting for the full TLV frame (e.g. PAX S300 busy after Settlement),
    // receiving a valid SA link-level ACK/ENQ/STX to our CRC-16 frame already identifies an INPAS terminal.
    let tid = reply
        .as_ref()
        .and_then(|r| r.get_str(inpas_tags::TERMINAL_ID))
        .unwrap_or_default();
    let hw_id = if !tid.is_empty() {
        format!("inpas:{tid}")
    } else if let Some(ref mac) = mac_address {
        format!("inpas:mac:{mac}")
    } else {
        format!("inpas:{}", transport.endpoint())
    };
    let display_name = if tid.is_empty() {
        "INPAS: Платежный терминал".to_string()
    } else {
        format!("INPAS: Платежный терминал (TID {tid})")
    };

    Some(DiscoveredDevice {
        kind: DeviceKind::InpasSmartSale,
        display_name,
        hardware_id: hw_id,
        transport: transport_cfg,
        serial_number: None,
        terminal_id: if tid.is_empty() { None } else { Some(tid) },
        mac_address,
        usb_vid_pid,
        firmware_version: Some("INPAS-SA".to_string()),
    })
}

/// Probe a USB/COM candidate across candidate baud rates using vendor hint prioritization.
pub async fn probe_serial_candidate(
    cand: &SerialCandidate,
    bauds: &[u32],
) -> Option<DiscoveredDevice> {
    // Never probe a COM port currently held by an active OpenKKM actor/probe!
    if openkkm_transport::serial::is_port_held_by_self(&cand.port_name) {
        return None;
    }

    let vid_pid = match (cand.vid, cand.pid) {
        (Some(v), Some(p)) => Some(format!("{v:04X}:{p:04X}")),
        _ => None,
    };

    let try_atol_first = matches!(
        cand.hint,
        UsbVendorHint::Atol | UsbVendorHint::GenericSerialAdapter | UsbVendorHint::Unknown
    );
    let try_inpas = matches!(
        cand.hint,
        UsbVendorHint::InpasTerminal | UsbVendorHint::GenericSerialAdapter | UsbVendorHint::Unknown
    );

    for &baud in bauds {
        let tr_cfg = TransportConfig::Serial {
            port: cand.port_name.clone(),
            baud_rate: baud,
            timeout_ms: 5_000,
        };

        if try_atol_first {
            let mut tr = SerialTransport::new(cand.port_name.clone(), baud, PROBE_IO_TIMEOUT);
            if let Some(dev) = probe_atol5_transport(&mut tr, tr_cfg.clone(), vid_pid.clone(), None).await {
                tracing::info!(
                    port = %cand.port_name,
                    baud,
                    hw_id = %dev.hardware_id,
                    "Auto-discovered ATOL 5.x on serial port"
                );
                return Some(dev);
            }
        }

        if try_inpas {
            let mut tr = SerialTransport::new(cand.port_name.clone(), baud, INPAS_PROBE_IO_TIMEOUT);
            if let Some(dev) = probe_inpas_transport(&mut tr, tr_cfg.clone(), vid_pid.clone(), None).await {
                tracing::info!(
                    port = %cand.port_name,
                    baud,
                    hw_id = %dev.hardware_id,
                    "Auto-discovered INPAS SmartSale on serial port"
                );
                return Some(dev);
            }
        }
    }

    // USB VID/PID fallback: if Windows explicitly identifies this COM port as a PAX / Verifone /
    // Ingenico POS terminal, still surface it on 115200 even if the terminal was momentarily busy
    // or did not answer the fast Op=63 probe in time.
    if cand.hint == UsbVendorHint::InpasTerminal {
        let baud = bauds.first().copied().unwrap_or(115_200);
        let hw_id = match cand.usb_serial.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(sn) => format!("inpas:usb:{sn}"),
            None => format!("inpas:serial://{}@{baud}", cand.port_name),
        };
        let label = match cand.product.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(p) if p.contains(&cand.port_name) => format!("INPAS: {p}"),
            Some(p) => format!("INPAS: {p} ({})", cand.port_name),
            None => format!("INPAS: Платежный терминал ({})", cand.port_name),
        };
        tracing::info!(
            port = %cand.port_name,
            baud,
            hw_id = %hw_id,
            "Auto-discovered INPAS terminal via USB VID/PID fallback"
        );
        return Some(DiscoveredDevice {
            kind: DeviceKind::InpasSmartSale,
            display_name: label,
            hardware_id: hw_id,
            transport: TransportConfig::Serial {
                port: cand.port_name.clone(),
                baud_rate: baud,
                timeout_ms: 5_000,
            },
            serial_number: None,
            terminal_id: None,
            mac_address: None,
            usb_vid_pid: vid_pid,
            firmware_version: Some("INPAS-SA".to_string()),
        });
    }

    None
}

/// Probe a LAN ARP neighbor (e.g., PAX Q25 / PAX S300 Ethernet) for INPAS or network ATOL.
pub async fn probe_lan_candidate(
    host: &LanCandidate,
    inpas_ports: &[u16],
    atol_ports: &[u16],
    busy_endpoints: &HashSet<String>,
) -> Option<DiscoveredDevice> {
    // 1. Probe INPAS SmartSale TCP ports (especially high-priority for PAX OUI MACs)
    for &port in inpas_ports {
        let ep = format!("tcp://{}:{port}", host.ip);
        if busy_endpoints.contains(&ep) {
            continue;
        }
        let mut tr = TcpTransport::new(host.ip.clone(), port, TCP_PROBE_CONNECT_TIMEOUT);
        let tr_cfg = TransportConfig::Tcp {
            host: host.ip.clone(),
            port,
            timeout_ms: 5_000,
        };
        if let Some(dev) =
            probe_inpas_transport(&mut tr, tr_cfg, None, Some(host.mac.clone())).await
        {
            tracing::info!(
                ip = %host.ip,
                port,
                mac = %host.mac,
                hw_id = %dev.hardware_id,
                "Auto-discovered INPAS SmartSale over LAN"
            );
            return Some(dev);
        }
    }

    // 2. Probe network ATOL 5.x TCP ports (skip if host is already known to be a PAX terminal)
    if !host.is_known_pos_vendor {
        for &port in atol_ports {
            let ep = format!("tcp://{}:{port}", host.ip);
            if busy_endpoints.contains(&ep) {
                continue;
            }
            let mut tr = TcpTransport::new(host.ip.clone(), port, TCP_PROBE_CONNECT_TIMEOUT);
            let tr_cfg = TransportConfig::Tcp {
                host: host.ip.clone(),
                port,
                timeout_ms: 5_000,
            };
            if let Some(dev) =
                probe_atol5_transport(&mut tr, tr_cfg, None, Some(host.mac.clone())).await
            {
                tracing::info!(
                    ip = %host.ip,
                    port,
                    hw_id = %dev.hardware_id,
                    "Auto-discovered ATOL 5.x over LAN"
                );
                return Some(dev);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_driver_atol::protocol::{encode_frame, unescape_bytes, CMD_ACK, STATE_RESULT};
    use openkkm_driver_inpas::protocol::ACK;
    use openkkm_transport::mock::{MockAction, MockTransport};

    #[tokio::test]
    async fn probes_atol5_device_and_extracts_serial() {
        let mut mock = MockTransport::with_responder("probe-atol", |written| {
            let unesc = unescape_bytes(&written[3..]).unwrap_or_default();
            let tid = unesc[0];
            if unesc[1] == CMD_ACK {
                return vec![];
            }
            let mut body = vec![STATE_RESULT];
            body.extend_from_slice(
                r#"{"modelName":"АТОЛ 55Ф","serialNumber":"00106225250011","firmwareVersion":"5.12.0"}"#.as_bytes(),
            );
            vec![MockAction::Bytes(encode_frame(tid, &body).unwrap_or_default())]
        });
        let dev = probe_atol5_transport(
            &mut mock,
            TransportConfig::Serial {
                port: "COM7".to_string(),
                baud_rate: 115200,
                timeout_ms: 5000,
            },
            Some("2912:0019".to_string()),
            None,
        )
        .await;
        assert!(dev.is_some());
        let dev = dev.unwrap_or_else(|| unreachable!());
        assert_eq!(dev.kind, DeviceKind::Atol5);
        assert_eq!(dev.hardware_id, "atol:00106225250011");
        assert!(dev.display_name.contains("АТОЛ 55Ф"));
    }

    #[tokio::test]
    async fn probes_inpas_pax_and_extracts_terminal_id() {
        let mut mock = MockTransport::with_responder("probe-inpas", |written| {
            if written.len() == 1 && written[0] == ACK {
                return vec![];
            }
            let mut reply = SmartSaleMessage::new();
            reply.set_str(inpas_tags::STATUS, "1");
            reply.set_str(inpas_tags::TERMINAL_ID, "95039854");
            let mut bytes = vec![ACK];
            bytes.extend_from_slice(&reply.encode_frame().unwrap_or_default());
            vec![MockAction::Bytes(bytes)]
        });
        let dev = probe_inpas_transport(
            &mut mock,
            TransportConfig::Tcp {
                host: "192.168.1.45".to_string(),
                port: 5555,
                timeout_ms: 5000,
            },
            None,
            Some("C8:40:52:E4:7E:C5".to_string()),
        )
        .await;
        assert!(dev.is_some());
        let dev = dev.unwrap_or_else(|| unreachable!());
        assert_eq!(dev.kind, DeviceKind::InpasSmartSale);
        assert_eq!(dev.hardware_id, "inpas:95039854");
        assert_eq!(dev.terminal_id.as_deref(), Some("95039854"));
    }
}
