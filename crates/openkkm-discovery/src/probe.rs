use crate::lan::LanCandidate;
use crate::usb::{SerialCandidate, UsbVendorHint};
use crate::DiscoveredDevice;
use openkkm_core::config::{DeviceKind, TransportConfig};
use openkkm_driver_atol::protocol as atol_proto;
use openkkm_driver_inpas::protocol::{
    self as inpas_proto, ops as inpas_ops, tags as inpas_tags, SmartSaleMessage,
};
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

    let reply = reply?;
    if reply.fields.is_empty()
        || reply
            .get_str(inpas_tags::OPERATION_CODE)
            .is_some_and(|op| op != inpas_ops::SERVICE)
    {
        return None;
    }
    let tid = reply.get_str(inpas_tags::TERMINAL_ID).unwrap_or_default();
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

/// Какие активные зонды допустимо послать в COM-порт: `(АТОЛ 5.x, INPAS SmartSale)`.
///
/// В порты без известного VID производителя ККТ/терминала (весы, дисплеи покупателя, ККТ других
/// протоколов, универсальные USB-COM адаптеры) активные кадры шлются только при явном разрешении
/// `allow_unknown` — чужое устройство может воспринять кадр как команду.
pub fn serial_probe_plan(
    hint: UsbVendorHint,
    allow_inpas: bool,
    allow_unknown: bool,
) -> (bool, bool) {
    match hint {
        UsbVendorHint::Atol => (true, false),
        UsbVendorHint::InpasTerminal => (false, allow_inpas),
        UsbVendorHint::GenericSerialAdapter | UsbVendorHint::Unknown => {
            if allow_unknown {
                (true, allow_inpas)
            } else {
                (false, false)
            }
        }
    }
}

/// Probe a USB/COM candidate across candidate baud rates using vendor hint prioritization.
pub async fn probe_serial_candidate(
    cand: &SerialCandidate,
    bauds: &[u32],
    allow_inpas: bool,
    allow_unknown: bool,
) -> Option<DiscoveredDevice> {
    let (try_atol_first, try_inpas) = serial_probe_plan(cand.hint, allow_inpas, allow_unknown);
    if !try_atol_first && !try_inpas {
        return None;
    }
    // Never probe a COM port currently held by an active OpenKKM actor/probe!
    if openkkm_transport::serial::is_port_held_by_self(&cand.port_name) {
        return None;
    }

    let vid_pid = match (cand.vid, cand.pid) {
        (Some(v), Some(p)) => Some(format!("{v:04X}:{p:04X}")),
        _ => None,
    };

    for &baud in bauds {
        let tr_cfg = TransportConfig::Serial {
            port: cand.port_name.clone(),
            baud_rate: baud,
            timeout_ms: 5_000,
        };

        if try_atol_first {
            let mut tr = SerialTransport::new(cand.port_name.clone(), baud, PROBE_IO_TIMEOUT);
            if let Some(dev) =
                probe_atol5_transport(&mut tr, tr_cfg.clone(), vid_pid.clone(), None).await
            {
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
            if let Some(dev) =
                probe_inpas_transport(&mut tr, tr_cfg.clone(), vid_pid.clone(), None).await
            {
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
    if crate::lan::may_be_network_kkt(host) {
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
    use openkkm_driver_atol::protocol::{
        encode_frame, unescape_bytes, CMD_ACK, CMD_REQ, ERR_NOT_FOUND, STATE_ERROR, STATE_RESULT,
    };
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
            if unesc[1] == CMD_REQ {
                // Проверка TID перед ADD: задание не найдено.
                return vec![MockAction::Bytes(
                    encode_frame(tid, &[STATE_ERROR, ERR_NOT_FOUND]).unwrap_or_default(),
                )];
            }
            let mut body = vec![STATE_RESULT];
            body.extend_from_slice(
                r#"{"modelName":"АТОЛ 55Ф","serialNumber":"00106225250011","firmwareVersion":"5.12.0"}"#.as_bytes(),
            );
            vec![MockAction::Bytes(
                encode_frame(tid, &body).unwrap_or_default(),
            )]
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

    #[test]
    fn unknown_serial_ports_are_not_probed_without_permission() {
        for hint in [UsbVendorHint::Unknown, UsbVendorHint::GenericSerialAdapter] {
            assert_eq!(serial_probe_plan(hint, true, false), (false, false));
            assert_eq!(serial_probe_plan(hint, true, true), (true, true));
            assert_eq!(serial_probe_plan(hint, false, true), (true, false));
        }
        assert_eq!(
            serial_probe_plan(UsbVendorHint::Atol, true, false),
            (true, false)
        );
        assert_eq!(
            serial_probe_plan(UsbVendorHint::InpasTerminal, true, false),
            (false, true)
        );
        assert_eq!(
            serial_probe_plan(UsbVendorHint::InpasTerminal, false, false),
            (false, false)
        );
    }

    #[tokio::test]
    async fn unknown_vid_candidate_is_skipped_immediately() {
        let cand = SerialCandidate {
            port_name: "COM250".into(),
            vid: Some(0x1234),
            pid: Some(0x5678),
            usb_serial: None,
            manufacturer: Some("Весы".into()),
            product: None,
            hint: UsbVendorHint::Unknown,
        };
        let started = std::time::Instant::now();
        assert!(
            probe_serial_candidate(&cand, &[115_200, 9_600], true, false)
                .await
                .is_none()
        );
        // Ни одной попытки открыть порт: результат мгновенный, без тайм-аутов зондов.
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[tokio::test]
    async fn ack_without_frame_does_not_confirm_terminal() {
        let mut mock = MockTransport::with_responder("ack", |_| {
            vec![MockAction::Bytes(vec![ACK]), MockAction::Disconnect]
        });
        let config = TransportConfig::Tcp {
            host: "127.0.0.1".into(),
            port: 5555,
            timeout_ms: 100,
        };
        assert!(probe_inpas_transport(&mut mock, config, None, None)
            .await
            .is_none());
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
