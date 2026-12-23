//! Live driver diagnostics for ATOL (DTO 10) and INPAS SmartSale (built-in Rust + USB VCP).

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverLink {
    pub label: String,
    pub url: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverCheckItem {
    pub id: String,
    pub vendor: String,
    pub name: String,
    pub installed: bool,
    pub status: String, // "ok" | "warn" | "missing"
    pub version: Option<String>,
    pub path: Option<String>,
    pub summary: String,
    pub recommendation: String,
    pub links: Vec<DriverLink>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsbPortSummary {
    pub port_name: String,
    pub vid: Option<String>,
    pub pid: Option<String>,
    pub product: Option<String>,
    pub vendor_guess: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriversDiagnosticReport {
    pub os: String,
    pub arch: String,
    pub openkkm_version: String,
    pub drivers: Vec<DriverCheckItem>,
    pub usb_ports: Vec<UsbPortSummary>,
}

/// Run full non-blocking diagnostics of installed fiscal & acquiring drivers and USB serial ports.
pub fn diagnose_drivers() -> DriversDiagnosticReport {
    let atol = openkkm_driver_atol::dto10::probe_driver_info(None);
    let ports = serialport::available_ports().unwrap_or_default();

    let mut usb_ports = Vec::new();
    let mut atol_usb_count = 0usize;
    let mut pax_usb_count = 0usize;

    for p in ports {
        let (vid, pid, product) = match p.port_type {
            serialport::SerialPortType::UsbPort(u) => {
                (Some(u.vid), Some(u.pid), u.product.or(u.manufacturer))
            }
            _ => (None, None, None),
        };
        let vendor_guess = match vid {
            Some(0x2912) => {
                atol_usb_count += 1;
                "АТОЛ (ККТ / EoU)".to_string()
            }
            Some(0x2FB8) => {
                pax_usb_count += 1;
                "INPAS / PAX".to_string()
            }
            Some(0x11CA) => {
                pax_usb_count += 1;
                "Verifone".to_string()
            }
            Some(0x0B00) => {
                pax_usb_count += 1;
                "Ingenico".to_string()
            }
            Some(0x0403) => "FTDI USB-COM".to_string(),
            Some(0x10C4) => "Silicon Labs CP210x".to_string(),
            Some(0x1A86) => "CH340 USB-COM".to_string(),
            Some(0x067B) => "Prolific USB-COM".to_string(),
            _ => "Другое USB/COM устройство".to_string(),
        };
        usb_ports.push(UsbPortSummary {
            port_name: p.port_name,
            vid: vid.map(|v| format!("0x{v:04X}")),
            pid: pid.map(|v| format!("0x{v:04X}")),
            product,
            vendor_guess,
        });
    }

    let atol_status = if atol.installed {
        "ok".to_string()
    } else if atol.wrong_arch_detected {
        "warn".to_string()
    } else {
        "missing".to_string()
    };

    let atol_rec = if atol.installed {
        "Отлично! ДТО 10 установлен и готов к работе. Для АТОЛ 55Ф/22Ф/30Ф подключите USB-кабель — OpenKKM найдёт кассу автоматически без поиска COM-портов.".to_string()
    } else if atol.wrong_arch_detected {
        "Установите 64-битную сборку ДТО 10 (x64) из Центра загрузок АТОЛ (fs.atol.ru → Драйвер ККТ 10 → Windows x64), затем нажмите «Проверить снова».".to_string()
    } else {
        "Скачайте «Драйвер ККТ АТОЛ 10.x (x64)» с официального Центра загрузок fs.atol.ru. Если касса подключена по COM или TCP — встроенный Rust-драйвер OpenKKM сможет работать и без ДТО 10.".to_string()
    };

    let atol_item = DriverCheckItem {
        id: "atol_dto10".to_string(),
        vendor: "АТОЛ".to_string(),
        name: "Драйвер ККТ АТОЛ (ДТО 10 / fptr10)".to_string(),
        installed: atol.installed,
        status: atol_status,
        version: atol.version,
        path: atol.path,
        summary: atol.note,
        recommendation: atol_rec,
        links: vec![
            DriverLink {
                label: "Скачать ДТО 10 (Центр загрузок АТОЛ fs.atol.ru)".to_string(),
                url: "https://fs.atol.ru/".to_string(),
                note: "Выберите: Программное обеспечение → ДТО → Драйвер ККТ v.10 → Windows x64 (или Linux DEB/RPM)".to_string(),
            },
            DriverLink {
                label: "Документация по установке ДТО 10 (integration.atol.ru)".to_string(),
                url: "https://integration.atol.ru/".to_string(),
                note: "Официальное руководство по настройке USB/COM и ОФД".to_string(),
            },
        ],
    };

    let (inpas_vendor_path, inpas_vendor_ver) = probe_inpas_vendor_files();
    let inpas_summary = if let Some(ref vp) = inpas_vendor_path {
        format!(
            "Встроенный Rust-драйвер INPAS SmartSale v{} активен (внешние DLL не требуются). Также обнаружены компоненты INPAS ({vp}).",
            env!("CARGO_PKG_VERSION")
        )
    } else if pax_usb_count > 0 {
        format!(
            "Встроенный Rust-драйвер INPAS SmartSale v{} активен + обнаружен USB-COM порт терминала PAX/Verifone ({pax_usb_count} шт.).",
            env!("CARGO_PKG_VERSION")
        )
    } else {
        format!(
            "Встроенный Rust-драйвер INPAS SmartSale v{} активен — Ethernet-терминалы (PAX Q25, PAX S300 по сети) работают сразу без установки сторонних драйверов!",
            env!("CARGO_PKG_VERSION")
        )
    };

    let inpas_item = DriverCheckItem {
        id: "inpas_smartsale".to_string(),
        vendor: "INPAS / PAX".to_string(),
        name: "INPAS SmartSale (PAX S300 / PAX Q25 / Verifone)".to_string(),
        installed: true,
        status: "ok".to_string(),
        version: Some(match inpas_vendor_ver {
            Some(v) => format!("Встроенный Rust {} + ПО INPAS {}", env!("CARGO_PKG_VERSION"), v),
            None => format!("Встроенный Rust {} (внешний драйвер не нужен для LAN)", env!("CARGO_PKG_VERSION")),
        }),
        path: inpas_vendor_path.or_else(|| Some("Встроен в openkkm-server".to_string())),
        summary: inpas_summary,
        recommendation: "Для подключения PAX по Ethernet (LAN) ничего дополнительно ставить не нужно — главное перевести терминал в режим «Интеграция с ККМ». Если подключаете PAX по USB-кабелю и в Диспетчере устройств нет COM-порта — поставьте USB VCP драйвер PAX с сайта INPAS.".to_string(),
        links: vec![
            DriverLink {
                label: "Поддержка и драйверы INPAS (inpas.ru)".to_string(),
                url: "https://www.inpas.ru/support/".to_string(),
                note: "USB-драйверы PAX (USB VCP) и документация SmartSale".to_string(),
            },
            DriverLink {
                label: "USB-драйверы PAX (paxtechnology.com)".to_string(),
                url: "https://www.paxtechnology.com/".to_string(),
                note: "Официальный сайт PAX для S300 / Q25 / D230".to_string(),
            },
        ],
    };

    let atol_usb_note = if atol_usb_count > 0 {
        format!("Обнаружено USB-COM портов АТОЛ: {atol_usb_count}")
    } else {
        "USB-COM порты АТОЛ сейчас не видны (проверьте кабель или включение кассы)".to_string()
    };
    let usb_vcp_item = DriverCheckItem {
        id: "usb_vcp".to_string(),
        vendor: "USB / COM".to_string(),
        name: "Системные USB-COM драйверы (АТОЛ USB / PAX VCP)".to_string(),
        installed: !usb_ports.is_empty(),
        status: if !usb_ports.is_empty() {
            "ok".to_string()
        } else {
            "warn".to_string()
        },
        version: Some(format!("Найдено COM-портов: {}", usb_ports.len())),
        path: if usb_ports.is_empty() {
            None
        } else {
            Some(
                usb_ports
                    .iter()
                    .map(|p| p.port_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        },
        summary: atol_usb_note,
        recommendation: "На Windows 10/11 базовые USB CDC драйверы встроены в систему. Если устройство в Диспетчере устройств отображается с жёлтым восклицательным знаком — установите ДТО 10 (для АТОЛ) или PAX USB VCP драйвер (для INPAS).".to_string(),
        links: vec![],
    };

    DriversDiagnosticReport {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        openkkm_version: env!("CARGO_PKG_VERSION").to_string(),
        drivers: vec![atol_item, inpas_item, usb_vcp_item],
        usb_ports,
    }
}

fn probe_inpas_vendor_files() -> (Option<String>, Option<String>) {
    #[cfg(windows)]
    {
        let candidates = [
            r"C:\Program Files\INPAS\DualConnector\DualConnector.dll",
            r"C:\Program Files (x86)\INPAS\DualConnector\DualConnector.dll",
            r"C:\DualConnector\DualConnector.dll",
            r"C:\Program Files\INPAS\SmartSale\SmartSale.dll",
            r"C:\Program Files (x86)\INPAS\SmartSale\SmartSale.dll",
        ];
        for c in candidates {
            let p = Path::new(c);
            if p.exists() {
                return (Some(c.to_string()), Some("установлено".to_string()));
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = Path::new("/opt/inpas");
    }
    (None, None)
}
