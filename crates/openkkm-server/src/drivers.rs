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
    let dc_dll_installed =
        openkkm_driver_inpas::dualconnector_dll::find_installed_dualconnector_dll();
    let dc_port = openkkm_driver_inpas::dualconnector::detect_local_dualconnector_port();
    let dc_running = openkkm_driver_inpas::dualconnector::is_local_dualconnector_listening(dc_port);
    let inpas_summary = if dc_running {
        format!(
            "Служба INPAS DualConnector 2.0 (DC Service / хост-прокси) активна на http://127.0.0.1:{dc_port} — OpenKKM автоматически работает через неё (проксирование в банк через ПК включено)."
        )
    } else if let Some(ref dll_p) = dc_dll_installed {
        format!(
            "Установлен официальный INPAS DualConnector ({}) — OpenKKM автоматически использует его для связи с терминалом и хост-прокси банка без ручной настройки COM-портов.",
            dll_p.display()
        )
    } else if let Some(ref vp) = inpas_vendor_path {
        format!(
            "Встроенный Rust-драйвер INPAS SmartSale v{} активен. Найдены файлы INPAS ({vp}), но служба DC Service на 127.0.0.1:{dc_port} сейчас не запущена.",
            env!("CARGO_PKG_VERSION")
        )
    } else if pax_usb_count > 0 {
        format!(
            "Встроенный Rust-драйвер INPAS SmartSale v{} активен + обнаружен USB-COM порт терминала PAX/Verifone ({pax_usb_count} шт.). ПО INPAS DualConnector не установлено.",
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
        name: "INPAS SmartSale и хост-прокси DualConnector (PAX S300 / Q25)".to_string(),
        installed: true,
        status: "ok".to_string(),
        version: Some(if dc_running {
            format!("Rust {} + DC Service (127.0.0.1:{dc_port})", env!("CARGO_PKG_VERSION"))
        } else if dc_dll_installed.is_some() {
            format!("Rust {} + DualConnector.dll (авто хост-прокси)", env!("CARGO_PKG_VERSION"))
        } else {
            match inpas_vendor_ver {
                Some(v) => format!("Встроенный Rust {} + ПО INPAS {}", env!("CARGO_PKG_VERSION"), v),
                None => format!("Встроенный Rust {} (LAN без доп. ПО)", env!("CARGO_PKG_VERSION")),
            }
        }),
        path: if dc_running {
            Some(format!("http://127.0.0.1:{dc_port}"))
        } else if let Some(ref dll_p) = dc_dll_installed {
            Some(dll_p.display().to_string())
        } else {
            inpas_vendor_path.or_else(|| Some("Встроен в openkkm-server".to_string()))
        },
        summary: inpas_summary,
        recommendation: if dc_running {
            format!("DualConnector 2.0 (DC Service) уже слушает http://127.0.0.1:{dc_port}. Нажмите «Найти оборудование» на вкладке «Устройства» — OpenKKM подключится к терминалу через хост-прокси автоматически.")
        } else if dc_dll_installed.is_some() {
            "DualConnector.dll найден и готов к работе в 1 клик. Нажмите «Найти оборудование» на вкладке «Устройства» — OpenKKM сам переключит терминал INPAS на DualConnector.dll и освободит COM-порт.".to_string()
        } else {
            "Если PAX подключён по Ethernet (LAN) — работает напрямую без доп. ПО. Если PAX подключён ТОЛЬКО по USB и отвечает «НЕТ ОТВЕТА ОТ ХОСТА» (нет своего интернета): установите INPAS DualConnector (папка Integrirovannye kassovye resheniya в облаке INPAS) — OpenKKM найдёт и подключит его автоматически.".to_string()
        },
        links: vec![
            DriverLink {
                label: "Скачать DualConnector 2.0 и USB-драйверы (cloud.inpas.ru)".to_string(),
                url: "https://cloud.inpas.ru/index.php/s/Z466fTKq5rXYLNR".to_string(),
                note: "Официальное облако ПО INPAS → Integrirovannye kassovye resheniya (DualConnector 2.0 / Common Connectors Installer) и USB-драйверы PAX".to_string(),
            },
            DriverLink {
                label: "Дополнительное ПО INPAS (inpas.ru)".to_string(),
                url: "https://www.inpas.ru/software/dopolnitelnoe-po/".to_string(),
                note: "Официальная страница дополнительного ПО и коннекторов INPAS".to_string(),
            },
            DriverLink {
                label: "Официальный сайт PAX (paxtechnology.com)".to_string(),
                url: "https://www.paxtechnology.com/".to_string(),
                note: "Технические спецификации терминалов PAX S300 / Q25 / D230".to_string(),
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
        links: vec![
            DriverLink {
                label: "ДТО 10.x (USB-драйверы АТОЛ)".to_string(),
                url: "https://fs.atol.ru/SitePages/%D0%A6%D0%B5%D0%BD%D1%82%D1%80%20%D0%B7%D0%B0%D0%B3%D1%80%D1%83%D0%B7%D0%BA%D0%B8.aspx?raz1=%D0%9F%D1%80%D0%BE%D0%B3%D1%80%D0%B0%D0%BC%D0%BC%D0%BD%D0%BE%D0%B5%20%D0%BE%D0%B1%D0%B5%D1%81%D0%BF%D0%B5%D1%87%D0%B5%D0%BD%D0%B8%D0%B5&raz2=%D0%94%D0%A2%D0%9E&raz3=10.x".to_string(),
                note: "Ставит USB-COM драйверы для всех ККТ АТОЛ".to_string(),
            },
            DriverLink {
                label: "USB-драйверы FTDI VCP".to_string(),
                url: "https://ftdichip.com/drivers/vcp-drivers/".to_string(),
                note: "Для переходников USB-COM, весов и сканеров на чипе FTDI".to_string(),
            },
        ],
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
            "Нужен только для терминалов Сбербанка (для INPAS не требуется). Как установить: 1) запросите дистрибутив UPOS / WinCLI (x64) в личном кабинете СберБизнес или у менеджера эквайринга; 2) распакуйте в C:\\sc552\\ (чтобы появился C:\\sc552\\pilot_nt.dll); 3) пропишите COM-порт в pinpad.ini (COMPORT=N).".to_string()
        },
        links: vec![
            DriverLink {
                label: "Торговый эквайринг СберБизнес".to_string(),
                url: "https://www.sberbank.ru/ru/s_m_business/bankingservice/acquiring_total"
                    .to_string(),
                note: "Подключение терминалов Сбербанка и поддержка UPOS".to_string(),
            },
            DriverLink {
                label: "Личный кабинет СберБизнес".to_string(),
                url: "https://sbi.sberbank.ru:9443/".to_string(),
                note: "Запрос дистрибутива UPOS / pilot_nt.dll у поддержки эквайринга".to_string(),
            },
            DriverLink {
                label: "Портал разработчиков Сбера".to_string(),
                url: "https://developers.sber.ru/".to_string(),
                note: "Официальная документация по интеграции эквайринга".to_string(),
            },
        ],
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
        recommendation: "Подключите кассу Штрих-М / Ритейл по USB-COM или Ethernet и добавьте её на вкладке «Устройства». Если нужен драйвер USB-COM или тест-драйвера — скачайте на сайте Штрих-М.".to_string(),
        links: vec![
            DriverLink {
                label: "Центр загрузок Штрих-М".to_string(),
                url: "https://www.shtrih-m.ru/support/download/".to_string(),
                note: "USB-драйверы и утилиты настройки ККТ Штрих-М / Ритейл".to_string(),
            },
            DriverLink {
                label: "Открытый драйвер fr_drv_ng (GitHub)".to_string(),
                url: "https://github.com/shtrih-m/fr_drv_ng".to_string(),
                note: "Официальный открытый репозиторий протокола Штрих-М".to_string(),
            },
        ],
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
            "Если продаёте маркировку (вода, молочка, одежда, обувь, табак): 1) скачайте One Click Installer (Windows x64) на честныйзнак.рф/local-module/; 2) запустите установщик от имени администратора, отметьте «Автозапуск» и задайте логин/пароль администратора ЛМ; 3) в OpenKKM на вкладке «Честный ЗНАК» введите X-API-KEY + логин/пароль ЛМ и нажмите «Инициализировать ЛМ ЧЗ».".to_string()
        },
        links: vec![
            DriverLink {
                label: "Скачать ЛМ ЧЗ (честныйзнак.рф/local-module)".to_string(),
                url: "https://xn--80ajghhoc2aj1c8b.xn--p1ai/local-module/".to_string(),
                note: "Официальный One Click Installer для Windows x64, Linux и Docker".to_string(),
            },
            DriverLink {
                label: "Инструкция по установке ЛМ ЧЗ (markirovka.ru)".to_string(),
                url: "https://markirovka.ru/community/rezhim-proverok-na-kassakh/lokalnyy-modul-chestnogo-znaka".to_string(),
                note: "Пошаговое руководство, AutoUpdateLM и частые вопросы ЦРПТ".to_string(),
            },
            DriverLink {
                label: "Разрешительный режим и ТС ПИоТ".to_string(),
                url: "https://xn--80ajghhoc2aj1c8b.xn--p1ai/business/projects/kassa/".to_string(),
                note: "Требования ПП РФ № 1944 и список совместимых решений".to_string(),
            },
        ],
    };

    DriversDiagnosticReport {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        openkkm_version: env!("CARGO_PKG_VERSION").to_string(),
        drivers: vec![
            atol_item,
            inpas_item,
            shtrih_item,
            sber_item,
            lm_chz_item,
            usb_vcp_item,
        ],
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
