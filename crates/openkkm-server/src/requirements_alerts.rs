//! Предупреждения о требованиях к кассам 2027 года (`STD-05`, `STD-06`) для `/api/alerts`:
//! устаревшая прошивка АТОЛ, отмена ФФД ниже 1.2 и чеки, которые касса пока не принимает.

use crate::manager::DeviceAlert;
use chrono::NaiveDate;
use openkkm_core::config::DeviceKind;

/// Касса, по которой строятся предупреждения: включённая, фискальная и на связи.
pub struct KktState<'a> {
    pub num_device: u32,
    pub name: &'a str,
    pub kind: DeviceKind,
    pub ffd_version: &'a str,
    pub firmware_version: &'a str,
}

/// С этой версии прошивка АТОЛ поддерживает НДС 22% и реквизиты приказа ЕД-7-20/236@.
const ATOL_MIN_FIRMWARE_MINOR: u32 = 16;
const IN_FORCE: &str = "Уже действует";

fn atol_firmware_outdated(version: &str) -> bool {
    let mut parts = version.trim().split('.');
    parts.next() == Some("5")
        && parts
            .next()
            .and_then(|minor| minor.parse::<u32>().ok())
            .is_some_and(|minor| minor < ATOL_MIN_FIRMWARE_MINOR)
}

/// Предупреждения всех касс: сначала действующие требования, затем ближайшие по сроку.
pub fn alerts(devices: &[KktState<'_>], today: NaiveDate) -> Vec<DeviceAlert> {
    let mut dated: Vec<(Option<NaiveDate>, DeviceAlert)> =
        devices.iter().flat_map(|d| device_alerts(d, today)).collect();
    dated.sort_by_key(|(date, alert)| (*date, alert.num_device));
    dated.into_iter().map(|(_, alert)| alert).collect()
}

fn device_alerts(d: &KktState<'_>, today: NaiveDate) -> Vec<(Option<NaiveDate>, DeviceAlert)> {
    // `None` — требование уже действует.
    let upcoming = |date: Option<NaiveDate>| date.filter(|date| *date > today);
    let alert = |kind: &str, title: String, due: &str, badge: &str, message: String| DeviceAlert {
        num_device: d.num_device,
        device_name: d.name.to_string(),
        severity: "warn".to_string(),
        kind: kind.to_string(),
        message,
        title: Some(title),
        due: Some(due.to_string()),
        badge: Some(badge.to_string()),
        steps: Vec::new(),
    };
    let num = d.num_device;
    let mut out = Vec::new();

    let firmware = d.firmware_version.trim();
    if d.kind == DeviceKind::Atol5 && atol_firmware_outdated(firmware) {
        let mut a = alert(
            "firmware_outdated",
            format!("устарела прошивка {firmware}"),
            IN_FORCE,
            "Обновите прошивку",
            "Касса может не передавать НДС 22% и обязательные реквизиты чека.".to_string(),
        );
        a.steps = vec![
            "Закройте смену и дождитесь отправки чеков в ОФД.".to_string(),
            format!(
                "Обновите прошивку до 5.{ATOL_MIN_FIRMWARE_MINOR} или новее — сами или через \
                 сервисный центр АТОЛ."
            ),
            format!("Нажмите «Состояние» у кассы №{num}: предупреждение исчезнет."),
        ];
        out.push((None, a));
    }

    if d.kind == DeviceKind::DreamkasPirit {
        let date = upcoming(NaiveDate::from_ymd_opt(2027, 3, 1));
        let (due, badge, first_step) = if date.is_some() {
            (
                "С 1 марта 2027",
                "Ограничения с 1 марта",
                "Если такие продажи есть, подготовьте для них другую кассу до 1 марта.",
            )
        } else {
            (
                IN_FORCE,
                "Не все чеки",
                "Если такие продажи есть, пробивайте их на другой кассе.",
            )
        };
        let mut a = alert(
            "requirements_2027",
            "не все чеки по новым правилам".to_string(),
            due,
            badge,
            "Чеки с АУСН, дистанционной продажей маркировки и цифровой валютой OpenKKM отклонит \
             до списания денег. Чеки с НДС 5%, 7% и 22% на этой кассе тоже пока не пробиваются."
                .to_string(),
        );
        a.steps = vec![
            first_step.to_string(),
            "Когда Дримкас выпустит новую прошивку, обновите кассу и OpenKKM.".to_string(),
        ];
        out.push((date, a));
    }

    let ffd = d.ffd_version.trim();
    if matches!(ffd, "1.0" | "1.05" | "1.1") {
        let date = upcoming(NaiveDate::from_ymd_opt(2027, 9, 1));
        let (title, due, message) = if date.is_some() {
            (
                format!("ФФД {ffd} будет запрещён"),
                "С 1 сентября 2027",
                "С этой даты чеки можно пробивать только в формате ФФД 1.2.",
            )
        } else {
            (
                format!("ФФД {ffd} запрещён"),
                IN_FORCE,
                "Чеки можно пробивать только в формате ФФД 1.2.",
            )
        };
        let mut a = alert(
            "ffd_outdated",
            title,
            due,
            "Перейдите на ФФД 1.2",
            message.to_string(),
        );
        a.steps = vec![
            "Уточните в сервисном центре, подходит ли фискальный накопитель для ФФД 1.2."
                .to_string(),
            "Обновите прошивку кассы.".to_string(),
            "Перерегистрируйте кассу в ФНС на ФФД 1.2.".to_string(),
        ];
        out.push((date, a));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kkt(num: u32, kind: DeviceKind, ffd: &'static str, fw: &'static str) -> KktState<'static> {
        KktState {
            num_device: num,
            name: "Касса",
            kind,
            ffd_version: ffd,
            firmware_version: fw,
        }
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap_or_default()
    }

    #[test]
    fn alerts_are_sorted_by_due_date_and_have_steps() {
        let devices = [
            kkt(1, DeviceKind::Atol5, "1.05", "5.16.3"),
            kkt(2, DeviceKind::DreamkasPirit, "1.2", "1.0"),
            kkt(3, DeviceKind::Atol5, "1.2", "5.14"),
        ];
        let list = alerts(&devices, day(2027, 1, 1));
        let view: Vec<_> = list
            .iter()
            .map(|a| (a.num_device, a.kind.as_str(), a.due.as_deref()))
            .collect();
        assert_eq!(
            view,
            [
                (3, "firmware_outdated", Some("Уже действует")),
                (2, "requirements_2027", Some("С 1 марта 2027")),
                (1, "ffd_outdated", Some("С 1 сентября 2027")),
            ]
        );
        assert_eq!(list[0].title.as_deref(), Some("устарела прошивка 5.14"));
        assert!(list
            .iter()
            .all(|a| !a.steps.is_empty() && a.badge.is_some() && a.severity == "warn"));
    }

    #[test]
    fn due_date_switches_to_in_force() {
        let devices = [
            kkt(1, DeviceKind::Atol5, "1.1", "5.20"),
            kkt(2, DeviceKind::DreamkasPirit, "1.2", ""),
        ];
        let due = |today| -> Vec<(u32, String)> {
            alerts(&devices, today)
                .into_iter()
                .map(|a| (a.num_device, a.due.unwrap_or_default()))
                .collect()
        };
        assert_eq!(due(day(2027, 2, 28))[0], (2, "С 1 марта 2027".to_string()));
        assert_eq!(due(day(2027, 3, 1))[0], (2, "Уже действует".to_string()));
        assert_eq!(due(day(2027, 8, 31))[1], (1, "С 1 сентября 2027".to_string()));
        assert_eq!(due(day(2027, 9, 1))[0], (1, "Уже действует".to_string()));
    }

    #[test]
    fn ready_or_unknown_devices_have_no_alerts() {
        let devices = [
            kkt(1, DeviceKind::Atol5, "1.2", "5.16"),
            kkt(2, DeviceKind::Atol5, "", ""),
            kkt(3, DeviceKind::Atol5, "1.2", "10.5"),
            // Нумерация прошивок других производителей с АТОЛ не сравнивается.
            kkt(4, DeviceKind::ShtrihM, "1.2", "5.8"),
            kkt(5, DeviceKind::KktEmulator, "1.2", "5.1"),
        ];
        assert!(alerts(&devices, day(2027, 1, 1)).is_empty());
    }
}
