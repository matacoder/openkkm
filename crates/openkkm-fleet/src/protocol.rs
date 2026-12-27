//! Протокол «пульса» точки (heartbeat) между OpenKKM на кассе и сервером парка сети.
//!
//! Состав сообщения закрыт: только технические показатели оборудования. Содержимое чеков,
//! суммы, ИНН, ФИО кассиров, номер ФН и регистрационный номер ККТ не передаются.
//! Заводской номер ККТ передаётся открыто только при явном разрешении на точке
//! (`send_serial_number = true`), по умолчанию — в виде HMAC-SHA-256 псевдонима.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::window::UpdateWindow;

/// Версия схемы сообщения. Сервер отклоняет неизвестные старшие версии.
pub const SCHEMA_VERSION: u32 = 1;
/// Путь приёма «пульса» на сервере парка.
pub const HEARTBEAT_PATH: &str = "/api/v1/heartbeat";
/// Наибольший размер тела «пульса», байт (одинаков для отправителя и сервера).
pub const MAX_HEARTBEAT_BYTES: usize = 32 * 1024;
/// Наибольшее число устройств в одном сообщении.
pub const MAX_DEVICES: usize = 16;
/// Наибольшая длина идентификатора точки.
pub const MAX_POINT_ID_LEN: usize = 64;
/// Наибольшая длина текстовых полей устройства (модель, ошибка), символов.
pub const MAX_TEXT_LEN: usize = 200;

/// Состояние связи с устройством (как в `DeviceHealth` сервера OpenKKM).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceLink {
    Online,
    Degraded,
    Offline,
    Disabled,
}

impl DeviceLink {
    pub fn label(self) -> &'static str {
        match self {
            Self::Online => "на связи",
            Self::Degraded => "с ошибками",
            Self::Offline => "нет связи",
            Self::Disabled => "выключено",
        }
    }
}

/// Показатели одного устройства точки.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetDevice {
    /// Номер устройства в OpenKKM (1, 2, …).
    pub num_device: u32,
    /// Тип устройства из белого списка (`Atol5`, `ShtrihM`, `InpasSmartSale`, …).
    pub kind: String,
    /// Модель/название устройства после обезличивания.
    #[serde(default)]
    pub model: String,
    pub link: DeviceLink,
    /// Фискальное устройство (ККТ): для него заполнены поля ФН, ОФД и ФФД.
    #[serde(default)]
    pub fiscal: bool,
    /// Заводской номер ККТ — только при `send_serial_number = true` на точке.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Псевдоним заводского номера: HMAC-SHA-256 (ключ — токен точки), 16 hex-символов.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_hash: Option<String>,
    #[serde(default)]
    pub firmware: String,
    #[serde(default)]
    pub ffd_version: String,
    /// Дата окончания срока действия ФН.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fn_expires_on: Option<NaiveDate>,
    /// Память ФН заполнена более чем на 95 % (ресурс почти исчерпан).
    #[serde(default)]
    pub fn_memory_almost_full: bool,
    /// Число документов, не переданных в ОФД.
    #[serde(default)]
    pub ofd_unsent_count: u64,
    /// Возраст самого старого непереданного документа, секунд.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ofd_oldest_unsent_age_secs: Option<u64>,
    /// Ошибка обмена с ОФД (обезличенный текст).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ofd_error: Option<String>,
    /// Последняя ошибка устройства (обезличенный текст).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Закончилась чековая лента.
    #[serde(default)]
    pub paper_out: bool,
}

/// «Пульс» точки: отправляется периодически, сервер хранит последнее состояние.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetHeartbeat {
    pub schema: u32,
    /// Идентификатор точки, выданный сетью (например, `msk-001`).
    pub point_id: String,
    pub openkkm_version: String,
    pub os: String,
    pub arch: String,
    pub sent_at: DateTime<Utc>,
    #[serde(default)]
    pub devices: Vec<FleetDevice>,
}

/// Ответ сервера парка на «пульс».
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    pub accepted: bool,
    pub server_time: DateTime<Utc>,
    /// Разрешённое окно автоустановки обновлений для точки; `None` — без ограничений.
    #[serde(default)]
    pub update_window: Option<UpdateWindow>,
}

/// Допустимый идентификатор точки: латиница, цифры, `-`, `_`, `.`; 1–64 символа.
pub fn is_valid_point_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_POINT_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Обрезать строку до `max` символов (по границе символа).
pub fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_id_rules() {
        assert!(is_valid_point_id("msk-001"));
        assert!(is_valid_point_id("store_12.kassa2"));
        assert!(!is_valid_point_id(""));
        assert!(!is_valid_point_id("магазин"));
        assert!(!is_valid_point_id("a b"));
        assert!(!is_valid_point_id(&"x".repeat(65)));
    }

    #[test]
    fn device_roundtrip_skips_empty_optionals() -> Result<(), serde_json::Error> {
        let d = FleetDevice {
            num_device: 1,
            kind: "Atol5".into(),
            model: String::new(),
            link: DeviceLink::Online,
            fiscal: true,
            serial: None,
            serial_hash: None,
            firmware: "5.16.0".into(),
            ffd_version: "1.2".into(),
            fn_expires_on: None,
            fn_memory_almost_full: false,
            ofd_unsent_count: 0,
            ofd_oldest_unsent_age_secs: None,
            ofd_error: None,
            last_error: None,
            paper_out: false,
        };
        let text = serde_json::to_string(&d)?;
        assert!(!text.contains("serial"), "{text}");
        assert_eq!(serde_json::from_str::<FleetDevice>(&text)?, d);
        Ok(())
    }
}
