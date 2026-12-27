//! Окно автоустановки обновлений, которое сервер парка публикует для точки или группы.
//!
//! Окно задаётся днями недели (ISO: 1 — понедельник … 7 — воскресенье), временем начала и
//! окончания `ЧЧ:ММ` и смещением часового пояса от UTC в минутах (по умолчанию МСК, +180).
//! Окно может переходить через полночь (`23:00`–`03:00`): тогда день недели — день начала
//! окна. Одинаковые начало и конец означают «весь день» в перечисленные дни.

use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use serde::{Deserialize, Serialize};

/// Смещение МСК от UTC, минут.
pub const MSK_OFFSET_MINUTES: i32 = 180;

fn default_offset() -> i32 {
    MSK_OFFSET_MINUTES
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateWindow {
    /// Дни недели (1–7). Пустой список — каждый день.
    #[serde(default)]
    pub days: Vec<u8>,
    /// Начало окна, `ЧЧ:ММ` местного времени.
    pub start: String,
    /// Конец окна (не включительно), `ЧЧ:ММ`.
    pub end: String,
    /// Смещение местного времени от UTC, минут.
    #[serde(default = "default_offset")]
    pub utc_offset_minutes: i32,
}

/// Минуты от начала суток для `ЧЧ:ММ`.
fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    let h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    (h < 24 && m < 60).then_some(h * 60 + m)
}

impl UpdateWindow {
    /// Проверка окна; текст ошибки — для журнала сервера парка.
    pub fn validate(&self) -> Result<(), String> {
        if parse_hhmm(&self.start).is_none() {
            return Err(format!(
                "некорректное начало окна «{}» (нужно ЧЧ:ММ)",
                self.start
            ));
        }
        if parse_hhmm(&self.end).is_none() {
            return Err(format!(
                "некорректный конец окна «{}» (нужно ЧЧ:ММ)",
                self.end
            ));
        }
        if let Some(d) = self.days.iter().find(|d| !(1..=7).contains(*d)) {
            return Err(format!("некорректный день недели {d} (нужно 1–7)"));
        }
        if !(-12 * 60..=14 * 60).contains(&self.utc_offset_minutes) {
            return Err(format!(
                "некорректное смещение часового пояса {} мин",
                self.utc_offset_minutes
            ));
        }
        Ok(())
    }

    fn day_allowed(&self, iso_day: u32) -> bool {
        self.days.is_empty() || self.days.iter().any(|d| u32::from(*d) == iso_day)
    }

    /// Разрешена ли установка обновления в момент `now`. Некорректное окно ничего не
    /// разрешает (безопасный отказ: обновление откладывается, кассы работают).
    pub fn allows(&self, now: DateTime<Utc>) -> bool {
        let (Some(start), Some(end)) = (parse_hhmm(&self.start), parse_hhmm(&self.end)) else {
            return false;
        };
        if self.validate().is_err() {
            return false;
        }
        let local = now + Duration::minutes(i64::from(self.utc_offset_minutes));
        let t = local.hour() * 60 + local.minute();
        let today = local.weekday().number_from_monday();
        let yesterday = (local - Duration::days(1)).weekday().number_from_monday();
        if start == end {
            self.day_allowed(today)
        } else if start < end {
            self.day_allowed(today) && (start..end).contains(&t)
        } else {
            (t >= start && self.day_allowed(today)) || (t < end && self.day_allowed(yesterday))
        }
    }

    /// Описание окна для интерфейса и журнала: «пн, ср 02:00–05:00 (UTC+3)».
    pub fn describe(&self) -> String {
        const NAMES: [&str; 7] = ["пн", "вт", "ср", "чт", "пт", "сб", "вс"];
        let days = if self.days.is_empty() {
            "ежедневно".to_string()
        } else {
            self.days
                .iter()
                .filter_map(|d| NAMES.get(usize::from(*d).wrapping_sub(1)))
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        };
        let off = self.utc_offset_minutes;
        let sign = if off < 0 { '-' } else { '+' };
        let tz = if off % 60 == 0 {
            format!("UTC{sign}{}", off.abs() / 60)
        } else {
            format!("UTC{sign}{}:{:02}", off.abs() / 60, off.abs() % 60)
        };
        format!("{days} {}–{} ({tz})", self.start, self.end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn w(days: &[u8], start: &str, end: &str) -> UpdateWindow {
        UpdateWindow {
            days: days.to_vec(),
            start: start.into(),
            end: end.into(),
            utc_offset_minutes: MSK_OFFSET_MINUTES,
        }
    }

    /// Момент по московскому времени (UTC+3).
    fn msk(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .map(|t| t - Duration::hours(3))
            .unwrap_or_default()
    }

    #[test]
    fn simple_window_same_day() {
        // 2026-12-28 — понедельник.
        let win = w(&[], "02:00", "05:00");
        assert!(win.allows(msk(2026, 12, 28, 2, 0)));
        assert!(win.allows(msk(2026, 12, 28, 4, 59)));
        assert!(!win.allows(msk(2026, 12, 28, 5, 0)));
        assert!(!win.allows(msk(2026, 12, 28, 1, 59)));
        assert!(!win.allows(msk(2026, 12, 28, 12, 0)));
    }

    #[test]
    fn days_of_week_are_respected() {
        let win = w(&[6, 7], "00:00", "00:00");
        assert!(!win.allows(msk(2026, 12, 28, 10, 0))); // пн
        assert!(win.allows(msk(2027, 1, 2, 10, 0))); // сб
        assert!(win.allows(msk(2027, 1, 3, 23, 59))); // вс
    }

    #[test]
    fn window_across_midnight_uses_start_day() {
        // Только понедельник, 23:00–03:00: захватывает ночь на вторник.
        let win = w(&[1], "23:00", "03:00");
        assert!(win.allows(msk(2026, 12, 28, 23, 30))); // пн 23:30
        assert!(win.allows(msk(2026, 12, 29, 2, 30))); // вт 02:30 (окно пн)
        assert!(!win.allows(msk(2026, 12, 28, 2, 30))); // пн 02:30 — окно вс, не разрешено
        assert!(!win.allows(msk(2026, 12, 29, 23, 30))); // вт 23:30
        assert!(!win.allows(msk(2026, 12, 29, 3, 0)));
    }

    #[test]
    fn utc_offset_is_applied() {
        let mut win = w(&[], "02:00", "03:00");
        win.utc_offset_minutes = 0;
        let t = Utc.with_ymd_and_hms(2026, 12, 28, 2, 30, 0).single();
        assert!(t.is_some_and(|t| win.allows(t)));
        win.utc_offset_minutes = 7 * 60; // Новосибирск: 02:30 UTC = 09:30 местного
        assert!(t.is_some_and(|t| !win.allows(t)));
    }

    #[test]
    fn invalid_window_allows_nothing() {
        for bad in [
            w(&[], "25:00", "03:00"),
            w(&[], "02:00", "3"),
            w(&[8], "02:00", "03:00"),
            w(&[], "", "03:00"),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
            assert!(!bad.allows(msk(2026, 12, 28, 2, 30)), "{bad:?}");
        }
        let mut off = w(&[], "02:00", "03:00");
        off.utc_offset_minutes = 20 * 60;
        assert!(off.validate().is_err());
    }

    #[test]
    fn describe_is_human_readable() {
        assert_eq!(
            w(&[1, 3], "02:00", "05:00").describe(),
            "пн, ср 02:00–05:00 (UTC+3)"
        );
        let mut e = w(&[], "23:00", "01:00");
        e.utc_offset_minutes = 330;
        assert_eq!(e.describe(), "ежедневно 23:00–01:00 (UTC+5:30)");
    }

    #[test]
    fn offset_defaults_to_msk_in_json() -> Result<(), serde_json::Error> {
        let win: UpdateWindow = serde_json::from_str(r#"{"start":"02:00","end":"04:00"}"#)?;
        assert_eq!(win.utc_offset_minutes, MSK_OFFSET_MINUTES);
        assert!(win.days.is_empty());
        Ok(())
    }
}
