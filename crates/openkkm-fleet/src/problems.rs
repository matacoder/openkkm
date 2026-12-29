//! Выявление проблем точки по последнему «пульсу».

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::config::Thresholds;
use crate::protocol::{DeviceLink, FleetHeartbeat};
use crate::window::MSK_OFFSET_MINUTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warn,
    Error,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Warn => "предупреждение",
            Self::Error => "ошибка",
        }
    }
}

impl Problem {
    /// Ключ проблемы для истории и уведомлений: код и номер устройства (текст сообщения
    /// может меняться от цикла к циклу, например длительность «нет связи»). У ступеней
    /// одной проблемы ([`ESCALATIONS`]) ключ общий.
    pub fn key(&self) -> String {
        problem_key(self.kind, self.num_device)
    }
}

/// Ступени одной проблемы: (исходная, более тяжёлая). Переход между ними — изменение той же
/// проблемы («ухудшение»/«улучшение»), а не устранение одной и появление другой.
pub const ESCALATIONS: &[(&str, &str)] = &[
    ("fn_expiring", "fn_expired"),
    ("device_degraded", "device_offline"),
];

/// Код, по которому строится ключ проблемы: для ступеней из [`ESCALATIONS`] — исходная.
pub fn problem_family(kind: &str) -> &str {
    ESCALATIONS
        .iter()
        .find(|(_, worse)| *worse == kind)
        .map_or(kind, |(base, _)| base)
}

/// Переход `from` → `to` — ухудшение (`Some(true)`), улучшение (`Some(false)`) или
/// не переход между ступенями одной проблемы (`None`).
pub fn escalation(from: &str, to: &str) -> Option<bool> {
    ESCALATIONS.iter().find_map(|(base, worse)| {
        if from == *base && to == *worse {
            Some(true)
        } else if from == *worse && to == *base {
            Some(false)
        } else {
            None
        }
    })
}

/// Текст об изменении той же проблемы: другая ступень ([`ESCALATIONS`]) или другая важность.
pub fn changed_text(
    from_kind: &str,
    from: Severity,
    to_kind: &str,
    to: Severity,
    message: &str,
) -> String {
    match escalation(from_kind, to_kind) {
        Some(true) => format!("Ухудшение: {message}"),
        Some(false) => format!("Улучшение: {message}"),
        None if from == to => format!("Изменение: {message}"),
        None => format!(
            "Важность изменилась ({} → {}): {message}",
            from.label(),
            to.label()
        ),
    }
}

pub fn problem_key(kind: &str, num_device: Option<u32>) -> String {
    let kind = problem_family(kind);
    match num_device {
        Some(n) => format!("{kind}#{n}"),
        None => kind.to_string(),
    }
}

/// Текст об устранении проблемы.
pub fn resolved_text(kind: &str, message: &str) -> String {
    match kind {
        "offline" => "Связь с точкой восстановлена".to_string(),
        "never_seen" => "Точка впервые вышла на связь с сервером парка".to_string(),
        _ => format!("Устранено: {message}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub severity: Severity,
    /// Машинный код проблемы: `offline`, `never_seen`, `device_offline`, `device_degraded`,
    /// `ofd_unsent`, `ofd_error`, `fn_expiring`, `fn_expired`, `fn_memory`,
    /// `firmware_outdated`, `ffd_outdated`, `openkkm_outdated`, `paper`.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_device: Option<u32>,
    pub message: String,
}

fn problem(severity: Severity, kind: &'static str, num: Option<u32>, message: String) -> Problem {
    Problem {
        severity,
        kind,
        num_device: num,
        message,
    }
}

/// Числовые части версии (`v5.16.0-rc1` → `[5, 16, 0]`); `None`, если версия не разобрана.
pub fn version_parts(v: &str) -> Option<Vec<u64>> {
    let clean = v.trim().trim_start_matches(['v', 'V']);
    let clean = clean.split(['-', ' ', '+']).next()?;
    let parts: Option<Vec<u64>> = clean.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

/// `actual` строго меньше `minimum` (недостающие части считаются нулями).
pub fn version_below(actual: &str, minimum: &str) -> bool {
    let (Some(mut a), Some(mut m)) = (version_parts(actual), version_parts(minimum)) else {
        return false;
    };
    let n = a.len().max(m.len());
    a.resize(n, 0);
    m.resize(n, 0);
    a < m
}

fn human_age(secs: u64) -> String {
    let h = secs / 3600;
    if h >= 48 {
        format!("{} дн.", h / 24)
    } else if h >= 1 {
        format!("{h} ч")
    } else {
        format!("{} мин", secs / 60)
    }
}

/// Проблемы точки. `last` — последний «пульс» и время его приёма сервером.
pub fn detect(
    last: Option<(&FleetHeartbeat, DateTime<Utc>)>,
    th: &Thresholds,
    now: DateTime<Utc>,
) -> Vec<Problem> {
    use Severity::{Error, Warn};
    let Some((hb, seen_at)) = last else {
        return vec![problem(
            Warn,
            "never_seen",
            None,
            "Точка ещё ни разу не выходила на связь с сервером парка".into(),
        )];
    };
    let mut out = Vec::new();
    let silent = now - seen_at;
    if silent > Duration::minutes(i64::try_from(th.offline_minutes).unwrap_or(i64::MAX)) {
        out.push(problem(
            Error,
            "offline",
            None,
            format!(
                "Нет связи с точкой {} (последний «пульс» {} UTC)",
                human_age(u64::try_from(silent.num_seconds()).unwrap_or_default()),
                seen_at.format("%d.%m.%Y %H:%M")
            ),
        ));
    }
    if let Some(min) = th.min_openkkm_version.as_deref().filter(|m| !m.is_empty()) {
        if version_below(&hb.openkkm_version, min) {
            out.push(problem(
                Warn,
                "openkkm_outdated",
                None,
                format!(
                    "Устаревшая версия OpenKKM {} (минимальная для сети — {min})",
                    hb.openkkm_version
                ),
            ));
        }
    }
    // Даты ФН сравниваются по московскому календарю: так же их показывает касса.
    let today = (now + Duration::minutes(i64::from(MSK_OFFSET_MINUTES))).date_naive();
    for d in &hb.devices {
        let n = Some(d.num_device);
        let who = format!("Устройство №{}", d.num_device);
        match d.link {
            DeviceLink::Disabled => continue,
            DeviceLink::Offline => out.push(problem(
                Error,
                "device_offline",
                n,
                format!("{who}: нет связи с устройством"),
            )),
            DeviceLink::Degraded => out.push(problem(
                Warn,
                "device_degraded",
                n,
                format!("{who}: работает с ошибками"),
            )),
            DeviceLink::Online => {}
        }
        if d.paper_out {
            out.push(problem(
                Warn,
                "paper",
                n,
                format!("{who}: закончилась чековая лента"),
            ));
        }
        if let Some(min) = th.min_firmware.get(&d.kind) {
            if !d.firmware.is_empty() && version_below(&d.firmware, min) {
                out.push(problem(
                    Warn,
                    "firmware_outdated",
                    n,
                    format!("{who}: прошивка {} старше рекомендуемой {min}", d.firmware),
                ));
            }
        }
        if !d.fiscal {
            continue;
        }
        let ffd = d.ffd_version.trim();
        if !ffd.is_empty() && th.outdated_ffd.iter().any(|v| v == ffd) {
            out.push(problem(
                Warn,
                "ffd_outdated",
                n,
                format!("{who}: устаревший ФФД {ffd}, рекомендуется ФФД 1.2"),
            ));
        }
        let limit_secs = th.ofd_unsent_hours.saturating_mul(3600);
        match d.ofd_oldest_unsent_age_secs {
            Some(age) if d.ofd_unsent_count > 0 && age > limit_secs => out.push(problem(
                Error,
                "ofd_unsent",
                n,
                format!(
                    "{who}: {} док. не переданы в ОФД, самый старый — {} назад",
                    d.ofd_unsent_count,
                    human_age(age)
                ),
            )),
            _ => {}
        }
        if let Some(err) = d.ofd_error.as_deref().filter(|e| !e.is_empty()) {
            out.push(problem(
                Warn,
                "ofd_error",
                n,
                format!("{who}: ошибка обмена с ОФД: {err}"),
            ));
        }
        if d.fn_memory_almost_full {
            out.push(problem(
                Error,
                "fn_memory",
                n,
                format!("{who}: память ФН почти заполнена, требуется замена ФН"),
            ));
        }
        if let Some(end) = d.fn_expires_on {
            let days = (end - today).num_days();
            if days < 0 {
                out.push(problem(
                    Error,
                    "fn_expired",
                    n,
                    format!("{who}: срок действия ФН истёк {}", end.format("%d.%m.%Y")),
                ));
            } else if days <= th.fn_expiry_days {
                out.push(problem(
                    if days <= 7 { Error } else { Warn },
                    "fn_expiring",
                    n,
                    format!(
                        "{who}: срок действия ФН истекает через {days} дн. ({})",
                        end.format("%d.%m.%Y")
                    ),
                ));
            }
        }
    }
    out.sort_by_key(|p| std::cmp::Reverse(p.severity));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{FleetDevice, SCHEMA_VERSION};
    use chrono::NaiveDate;

    fn device() -> FleetDevice {
        FleetDevice {
            num_device: 1,
            kind: "Atol5".into(),
            model: "АТОЛ 30Ф".into(),
            link: DeviceLink::Online,
            fiscal: true,
            serial: None,
            serial_hash: Some("0123456789abcdef".into()),
            firmware: "5.16.2".into(),
            ffd_version: "1.2".into(),
            fn_expires_on: NaiveDate::from_ymd_opt(2028, 1, 1),
            fn_memory_almost_full: false,
            ofd_unsent_count: 0,
            ofd_oldest_unsent_age_secs: None,
            ofd_error: None,
            last_error: None,
            paper_out: false,
        }
    }

    fn hb(devices: Vec<FleetDevice>) -> FleetHeartbeat {
        FleetHeartbeat {
            schema: SCHEMA_VERSION,
            point_id: "msk-001".into(),
            openkkm_version: "0.8.0".into(),
            os: "windows".into(),
            arch: "x86_64".into(),
            sent_at: Utc::now(),
            devices,
        }
    }

    fn kinds(p: &[Problem]) -> Vec<&'static str> {
        p.iter().map(|p| p.kind).collect()
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-27T12:00:00Z")
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_default()
    }

    #[test]
    fn healthy_point_has_no_problems() {
        let h = hb(vec![device()]);
        assert!(detect(Some((&h, now())), &Thresholds::default(), now()).is_empty());
    }

    #[test]
    fn never_seen_and_offline() {
        let th = Thresholds::default();
        assert_eq!(kinds(&detect(None, &th, now())), ["never_seen"]);
        let h = hb(vec![device()]);
        let p = detect(Some((&h, now() - Duration::minutes(31))), &th, now());
        assert_eq!(kinds(&p), ["offline"]);
        assert_eq!(p.first().map(|p| p.severity), Some(Severity::Error));
        assert!(detect(Some((&h, now() - Duration::minutes(29))), &th, now()).is_empty());
    }

    #[test]
    fn ofd_unsent_older_than_threshold() {
        let th = Thresholds::default();
        let mut d = device();
        d.ofd_unsent_count = 3;
        d.ofd_oldest_unsent_age_secs = Some(23 * 3600);
        assert!(detect(Some((&hb(vec![d.clone()]), now())), &th, now()).is_empty());
        d.ofd_oldest_unsent_age_secs = Some(25 * 3600);
        let p = detect(Some((&hb(vec![d]), now())), &th, now());
        assert_eq!(kinds(&p), ["ofd_unsent"]);
        assert!(p.iter().any(|p| p.message.contains("3 док.")));
    }

    #[test]
    fn fn_expiry_within_30_days() {
        let th = Thresholds::default();
        let mut d = device();
        d.fn_expires_on = NaiveDate::from_ymd_opt(2027, 1, 20); // 24 дня
        let p = detect(Some((&hb(vec![d.clone()]), now())), &th, now());
        assert_eq!(kinds(&p), ["fn_expiring"]);
        assert_eq!(p.first().map(|p| p.severity), Some(Severity::Warn));
        d.fn_expires_on = NaiveDate::from_ymd_opt(2027, 1, 2);
        let p = detect(Some((&hb(vec![d.clone()]), now())), &th, now());
        assert_eq!(p.first().map(|p| p.severity), Some(Severity::Error));
        d.fn_expires_on = NaiveDate::from_ymd_opt(2026, 12, 1);
        assert_eq!(
            kinds(&detect(Some((&hb(vec![d.clone()]), now())), &th, now())),
            ["fn_expired"]
        );
        d.fn_expires_on = NaiveDate::from_ymd_opt(2027, 2, 1); // 36 дней
        assert!(detect(Some((&hb(vec![d]), now())), &th, now()).is_empty());
    }

    #[test]
    fn outdated_firmware_ffd_and_openkkm() {
        let th = Thresholds {
            min_openkkm_version: Some("0.8.0".into()),
            ..Thresholds::default()
        };
        let mut d = device();
        d.firmware = "5.8.13".into();
        d.ffd_version = "1.05".into();
        let mut h = hb(vec![d]);
        h.openkkm_version = "0.7.1".into();
        let mut k = kinds(&detect(Some((&h, now())), &th, now()));
        k.sort_unstable();
        assert_eq!(k, ["ffd_outdated", "firmware_outdated", "openkkm_outdated"]);
    }

    #[test]
    fn device_state_and_disabled_devices() {
        let th = Thresholds::default();
        let mut off = device();
        off.link = DeviceLink::Offline;
        let mut disabled = device();
        disabled.num_device = 2;
        disabled.link = DeviceLink::Disabled;
        disabled.fn_memory_almost_full = true;
        let mut term = device();
        term.num_device = 3;
        term.kind = "InpasSmartSale".into();
        term.fiscal = false;
        term.ffd_version = "1.05".into();
        term.paper_out = true;
        let p = detect(Some((&hb(vec![off, disabled, term]), now())), &th, now());
        assert_eq!(kinds(&p), ["device_offline", "paper"]);
    }

    #[test]
    fn escalation_steps_share_key() {
        assert_eq!(problem_key("fn_expired", Some(1)), "fn_expiring#1");
        assert_eq!(problem_key("fn_expiring", Some(1)), "fn_expiring#1");
        assert_eq!(problem_key("device_offline", Some(2)), "device_degraded#2");
        assert_eq!(problem_key("paper", Some(2)), "paper#2");
        assert_eq!(escalation("fn_expiring", "fn_expired"), Some(true));
        assert_eq!(escalation("device_offline", "device_degraded"), Some(false));
        assert_eq!(escalation("paper", "fn_expired"), None);
        let t = changed_text(
            "fn_expiring",
            Severity::Error,
            "fn_expired",
            Severity::Error,
            "ФН истёк",
        );
        assert_eq!(t, "Ухудшение: ФН истёк");
    }

    #[test]
    fn version_comparison() {
        assert!(version_below("5.8.13", "5.16"));
        assert!(!version_below("5.16", "5.16.0"));
        assert!(!version_below("v5.17.1", "5.16"));
        assert!(version_below("0.7.1", "0.8.0"));
        assert!(!version_below("непонятно", "5.16"));
    }
}
