//! Конфигурация сервера парка (`fleet-server.toml`).
//!
//! Сервер парка размещает сама сеть (свой сервер или виртуальная машина). Точки и их
//! токены перечисляются явно: «пульс» от неизвестной точки отклоняется, поэтому объём
//! хранимого состояния ограничен списком точек.

use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use crate::protocol::is_valid_point_id;
use crate::window::UpdateWindow;

/// Наибольшее число точек в конфигурации.
pub const MAX_POINTS: usize = 5_000;

fn default_bind() -> String {
    "127.0.0.1:8790".to_string()
}

fn default_state_file() -> PathBuf {
    PathBuf::from("fleet-state.json")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetServerConfig {
    /// Адрес и порт приёма (`127.0.0.1:8790`). Снаружи — через обратный прокси с HTTPS.
    #[serde(default = "default_bind")]
    pub bind: String,
    /// SHA-256 токена администратора (страница и JSON API списка точек).
    pub admin_token_sha256: String,
    /// Файл последнего состояния точек (переживает перезапуск сервера).
    #[serde(default = "default_state_file")]
    pub state_file: PathBuf,
    #[serde(default)]
    pub thresholds: Thresholds,
    /// Группы точек (регион, формат магазина) с общим окном обновлений.
    #[serde(default)]
    pub groups: BTreeMap<String, GroupConfig>,
    #[serde(default)]
    pub points: Vec<PointConfig>,
}

/// Пороги выявления проблем.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Thresholds {
    /// Документ не передан в ОФД дольше этого числа часов — проблема.
    pub ofd_unsent_hours: u64,
    /// До окончания срока ФН осталось не больше этого числа дней — проблема.
    pub fn_expiry_days: i64,
    /// Точка не присылала «пульс» дольше этого числа минут — «нет связи».
    pub offline_minutes: u64,
    /// Минимальная рекомендуемая прошивка по типу устройства (`Atol5 = "5.16"`).
    pub min_firmware: BTreeMap<String, String>,
    /// Устаревшие версии ФФД.
    pub outdated_ffd: Vec<String>,
    /// Минимальная версия OpenKKM на точках (пусто — не проверять).
    pub min_openkkm_version: Option<String>,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            ofd_unsent_hours: 24,
            fn_expiry_days: 30,
            offline_minutes: 30,
            min_firmware: BTreeMap::from([("Atol5".to_string(), "5.16".to_string())]),
            outdated_ffd: vec!["1.0".into(), "1.05".into(), "1.1".into()],
            min_openkkm_version: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupConfig {
    /// Окно автоустановки обновлений для всех точек группы.
    #[serde(default)]
    pub update_window: Option<UpdateWindow>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointConfig {
    /// Идентификатор точки (тот же, что `point_id` в `[fleet]` на кассе).
    pub id: String,
    /// SHA-256 токена точки (сам токен хранится только на кассе).
    pub token_sha256: String,
    /// Название точки для страницы парка (например, «Москва, Тверская 1»).
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub group: Option<String>,
    /// Окно обновлений точки; приоритетнее окна группы.
    #[serde(default)]
    pub update_window: Option<UpdateWindow>,
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl FleetServerConfig {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let cfg: Self =
            toml::from_str(text).map_err(|e| format!("ошибка разбора конфигурации: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !is_sha256_hex(self.admin_token_sha256.trim()) {
            return Err(
                "admin_token_sha256: нужен SHA-256 токена администратора (64 hex-символа)".into(),
            );
        }
        if self.points.len() > MAX_POINTS {
            return Err(format!("слишком много точек: больше {MAX_POINTS}"));
        }
        for (name, g) in &self.groups {
            if let Some(w) = &g.update_window {
                w.validate().map_err(|e| format!("группа «{name}»: {e}"))?;
            }
        }
        let mut seen = HashSet::new();
        for p in &self.points {
            if !is_valid_point_id(&p.id) {
                return Err(format!(
                    "некорректный id точки «{}»: латиница, цифры, «-», «_», «.», до 64 символов",
                    p.id
                ));
            }
            if !seen.insert(p.id.as_str()) {
                return Err(format!("точка «{}» описана дважды", p.id));
            }
            if !is_sha256_hex(p.token_sha256.trim()) {
                return Err(format!(
                    "точка «{}»: token_sha256 должен быть SHA-256 токена (64 hex-символа)",
                    p.id
                ));
            }
            if let Some(g) = &p.group {
                if !self.groups.contains_key(g) {
                    return Err(format!(
                        "точка «{}»: группа «{g}» не описана в [groups]",
                        p.id
                    ));
                }
            }
            if let Some(w) = &p.update_window {
                w.validate().map_err(|e| format!("точка «{}»: {e}", p.id))?;
            }
        }
        Ok(())
    }

    /// Окно обновлений точки: собственное, иначе окно группы, иначе без ограничений.
    pub fn update_window_for(&self, point: &PointConfig) -> Option<UpdateWindow> {
        point.update_window.clone().or_else(|| {
            point
                .group
                .as_ref()
                .and_then(|g| self.groups.get(g))
                .and_then(|g| g.update_window.clone())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn text(extra: &str) -> String {
        format!("admin_token_sha256 = \"{H}\"\n{extra}")
    }

    #[test]
    fn minimal_config_has_safe_defaults() -> Result<(), String> {
        let cfg = FleetServerConfig::from_toml(&text(""))?;
        assert_eq!(cfg.bind, "127.0.0.1:8790");
        assert_eq!(cfg.thresholds.ofd_unsent_hours, 24);
        assert_eq!(cfg.thresholds.fn_expiry_days, 30);
        assert_eq!(
            cfg.thresholds.min_firmware.get("Atol5").map(String::as_str),
            Some("5.16")
        );
        assert!(cfg.points.is_empty());
        Ok(())
    }

    #[test]
    fn point_window_overrides_group_window() -> Result<(), String> {
        let cfg = FleetServerConfig::from_toml(&text(&format!(
            r#"
[groups.msk]
update_window = {{ start = "02:00", end = "05:00" }}

[[points]]
id = "msk-001"
token_sha256 = "{H}"
group = "msk"

[[points]]
id = "msk-002"
token_sha256 = "{H}"
group = "msk"
update_window = {{ days = [7], start = "06:00", end = "07:00" }}

[[points]]
id = "spb-001"
token_sha256 = "{H}"
"#
        )))?;
        let w = |i: usize| cfg.points.get(i).and_then(|p| cfg.update_window_for(p));
        assert_eq!(w(0).map(|w| w.start), Some("02:00".to_string()));
        assert_eq!(w(1).map(|w| w.start), Some("06:00".to_string()));
        assert_eq!(w(2), None);
        Ok(())
    }

    #[test]
    fn invalid_configs_are_rejected() {
        for bad in [
            "admin_token_sha256 = \"short\"".to_string(),
            text(&format!("[[points]]\nid = \"магазин\"\ntoken_sha256 = \"{H}\"")),
            text("[[points]]\nid = \"a\"\ntoken_sha256 = \"plain-token\""),
            text(&format!("[[points]]\nid = \"a\"\ntoken_sha256 = \"{H}\"\ngroup = \"nope\"")),
            text(&format!(
                "[[points]]\nid = \"a\"\ntoken_sha256 = \"{H}\"\n[[points]]\nid = \"a\"\ntoken_sha256 = \"{H}\""
            )),
            text("[groups.x]\nupdate_window = { start = \"99:00\", end = \"01:00\" }"),
            text("unknown_field = 1"),
            text("[[points]]\nid = \"a\"\ntoken = \"plaintext-token-in-config\""),
        ] {
            assert!(FleetServerConfig::from_toml(&bad).is_err(), "{bad}");
        }
    }
}
