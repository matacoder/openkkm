use serialport::{available_ports, SerialPortType};

/// Known USB Vendor IDs for Russian fiscal registers and POS acquiring terminals.
pub const VID_ATOL: u16 = 0x2912;
pub const VID_PAX: u16 = 0x2FB8;
pub const VID_VERIFONE: u16 = 0x11CA;
pub const VID_INGENICO: u16 = 0x0B00;
pub const VID_FTDI: u16 = 0x0403;
pub const VID_SILABS_CP210X: u16 = 0x10C4;
pub const VID_PROLIFIC: u16 = 0x067B;
pub const VID_WCH_CH340: u16 = 0x1A86;
pub const VID_STMICRO: u16 = 0x0483;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbVendorHint {
    Atol,
    InpasTerminal,
    GenericSerialAdapter,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct SerialCandidate {
    pub port_name: String,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    pub usb_serial: Option<String>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub hint: UsbVendorHint,
}

pub fn classify_usb(
    vid: Option<u16>,
    manufacturer: Option<&str>,
    product: Option<&str>,
) -> UsbVendorHint {
    if let Some(v) = vid {
        match v {
            VID_ATOL => return UsbVendorHint::Atol,
            VID_PAX | VID_VERIFONE | VID_INGENICO => return UsbVendorHint::InpasTerminal,
            VID_FTDI | VID_SILABS_CP210X | VID_PROLIFIC | VID_WCH_CH340 | VID_STMICRO => {
                return UsbVendorHint::GenericSerialAdapter;
            }
            _ => {}
        }
    }
    let m = manufacturer.unwrap_or("").to_ascii_lowercase();
    let p = product.unwrap_or("").to_ascii_lowercase();
    if m.contains("atol") || p.contains("atol") || p.contains("атол") || p.contains("fptr") {
        return UsbVendorHint::Atol;
    }
    if m.contains("pax")
        || p.contains("pax")
        || p.contains("s300")
        || p.contains("q25")
        || m.contains("verifone")
        || m.contains("ingenico")
        || m.contains("inpas")
    {
        return UsbVendorHint::InpasTerminal;
    }
    UsbVendorHint::Unknown
}

pub fn enumerate_serial_candidates() -> Vec<SerialCandidate> {
    let Ok(ports) = available_ports() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(ports.len());
    for info in ports {
        let (vid, pid, usb_serial, manufacturer, product) = match info.port_type {
            SerialPortType::UsbPort(usb) => (
                Some(usb.vid),
                Some(usb.pid),
                usb.serial_number,
                usb.manufacturer,
                usb.product,
            ),
            _ => (None, None, None, None, None),
        };
        let hint = classify_usb(vid, manufacturer.as_deref(), product.as_deref());
        out.push(SerialCandidate {
            port_name: info.port_name,
            vid,
            pid,
            usb_serial,
            manufacturer,
            product,
            hint,
        });
    }
    // Sort known ATOL & PAX devices first so they get discovered fastest
    out.sort_by_key(|c| match c.hint {
        UsbVendorHint::Atol => 0,
        UsbVendorHint::InpasTerminal => 1,
        UsbVendorHint::GenericSerialAdapter => 2,
        UsbVendorHint::Unknown => 3,
    });
    out
}

/// Асинхронная версия [`enumerate_serial_candidates`]: перечисление портов (SetupAPI / sysfs)
/// выполняется в пуле блокирующих задач и не останавливает рабочие потоки tokio.
pub async fn enumerate_serial_candidates_async() -> Vec<SerialCandidate> {
    tokio::task::spawn_blocking(enumerate_serial_candidates)
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_atol_and_pax_usb_ids() {
        assert_eq!(
            classify_usb(Some(VID_ATOL), None, None),
            UsbVendorHint::Atol
        );
        assert_eq!(
            classify_usb(Some(VID_PAX), None, None),
            UsbVendorHint::InpasTerminal
        );
        assert_eq!(
            classify_usb(None, Some("PAX Technology"), Some("Q25")),
            UsbVendorHint::InpasTerminal
        );
        assert_eq!(
            classify_usb(Some(VID_FTDI), None, None),
            UsbVendorHint::GenericSerialAdapter
        );
    }
}
