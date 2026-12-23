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
        "ДТО 10 (x64) установлен и готов к работе. Подключите кассу АТОЛ по USB — OpenKKM найдёт её автоматически без поиска COM-портов.".to_string()
    } else if atol.wrong_arch_detected {
        "Сейчас стоит 32-битная версия ДТО 10. Для OpenKKM нужна 64-битная (x64): на fs.atol.ru откройте Программное обеспечение → ДТО → 10.x и скачайте KKT10-…-windows64-setup (Инсталлер x64, ~240 МБ; полный архив 1,21 ГБ качать не нужно).".to_string()
    } else {
        "Для кассы АТОЛ по USB откройте на fs.atol.ru: Программное обеспечение → ДТО → 10.x и скачайте KKT10-…-windows64-setup (Инсталлер x64, ~240 МБ).".to_string()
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
                label: "Скачать ДТО 10.x на fs.atol.ru".to_string(),
                url: "https://fs.atol.ru/SitePages/%D0%A6%D0%B5%D0%BD%D1%82%D1%80%20%D0%B7%D0%B0%D0%B3%D1%80%D1%83%D0%B7%D0%BA%D0%B8.aspx?raz1=%D0%9F%D1%80%D0%BE%D0%B3%D1%80%D0%B0%D0%BC%D0%BC%D0%BD%D0%BE%D0%B5%20%D0%BE%D0%B1%D0%B5%D1%81%D0%BF%D0%B5%D1%87%D0%B5%D0%BD%D0%B8%D0%B5&raz2=%D0%94%D0%A2%D0%9E&raz3=10.x".to_string(),
                note: "Откроется сразу раздел ДТО 10.x → скачайте KKT10-…-windows64-setup (Инсталлер x64)".to_string(),
            },
            DriverLink {
                label: "Документация ДТО 10 (integration.atol.ru)".to_string(),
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

    let sber = openkkm_driver_sberbank::probe_driver_info(None);
    let sber_item = DriverCheckItem {
        id: "sberbank_pilot".to_string(),
        vendor: "Сбербанк".to_string(),
        name: "Эквайринг Сбербанк (UPOS / pilot_nt.dll)".to_string(),
        installed: sber.installed,
        status: if sber.installed {
            "ok".to_string()
        } else if sber.wrong_arch_detected {
            "warn".to_string()
        } else {
            "missing".to_string()
        },
        version: sber.installed.then(|| "pilot_nt (x64)".to_string()),
        path: sber.path,
        summary: sber.note,
        recommendation: if sber.installed {
            "Библиотека pilot_nt.dll готова к работе. Добавьте терминал Сбербанка на вкладке «Устройства».".to_string()
        } else {
            "Нужен только если на кассе стоит терминал Сбербанка (UPOS / C:\\sc552\\pilot_nt.dll). Для терминалов INPAS не требуется.".to_string()
        },
        links: vec![],
    };

    let shtrih_item = DriverCheckItem {
        id: "shtrih_m".to_string(),
        vendor: "Штрих-М".to_string(),
        name: "ККТ Штрих-М / Ритейл-01Ф / Элвес-МФ (ФФД 1.2)".to_string(),
        installed: true,
        status: "ok".to_string(),
        version: Some(format!("Встроенный Rust {}", env!("CARGO_PKG_VERSION"))),
        path: Some("Встроен в openkkm-server".to_string()),
        summary: "Бинарный протокол Штрих-М (COM / USB-COM / TCP) полностью встроен в OpenKKM без сторонних DLL.".to_string(),
        recommendation: "Подключите кассу Штрих-М / Ритейл по USB-COM или Ethernet и добавьте её на вкладке «Устройства».".to_string(),
        links: vec![],
    };

    let lm_chz_running = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], 5995)),
        std::time::Duration::from_millis(180),
    )
    .is_ok();
    let lm_chz_item = DriverCheckItem {
        id: "lm_chz".to_string(),
        vendor: "ЦРПТ".to_string(),
        name: "Локальный модуль «Честный ЗНАК» (ЛМ ЧЗ, localhost:5995)".to_string(),
        installed: lm_chz_running,
        status: if lm_chz_running {
            "ok".to_string()
        } else {
            "warn".to_string()
        },
        version: lm_chz_running.then(|| "Активен на 127.0.0.1:5995".to_string()),
        path: Some("http://127.0.0.1:5995".to_string()),
        summary: if lm_chz_running {
            "Локальный модуль ЧЗ запущен и готов к резервным офлайн-проверкам маркировки (ПП РФ № 1944).".to_string()
        } else {
            "Локальный модуль ЧЗ на порту 5995 не обнаружен. Нужен только для розничной продажи маркированных товаров в офлайн-режиме.".to_string()
        },
        recommendation: if lm_chz_running {
            "Перейдите на вкладку «Честный ЗНАК», укажите X-API-KEY и при необходимости нажмите «Инициализировать ЛМ ЧЗ».".to_string()
        } else {
            "Если продаёте маркировку (вода, молочка, одежда, обувь, табак) — установите бесплатный Локальный модуль ЧЗ с сайта честныйзнак.рф для бесперебойной работы при обрыве интернета.".to_string()
        },
        links: vec![DriverLink {
            label: "Локальный модуль на честныйзнак.рф".to_string(),
            url: "https://xn--80ajghhoc2aj1c8b.xn--p1ai/".to_string(),
            note: "Официальный портал ЦРПТ: Локальный модуль ЧЗ и ТС ПИоТ".to_string(),
        }],
    };

    DriversDiagnosticReport {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        openkkm_version: env!("CARGO_PKG_VERSION").to_string(),
        drivers: vec![atol_item, inpas_item, shtrih_item, sber_item, lm_chz_item, usb_vcp_item],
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
