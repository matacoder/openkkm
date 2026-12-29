//! История состояния точек: события при изменении набора проблем точки.
//!
//! После каждого пересчёта проблем набор текущих проблем точки сравнивается с последним
//! известным; новые проблемы, устранённые проблемы и изменение важности записываются как
//! события. История ограничена числом событий на точку и их возрастом.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

use crate::config::HistoryConfig;
use crate::problems::{resolved_text, Problem, Severity};

/// Вид события.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// Появилась проблема.
    Problem,
    /// Изменилась важность проблемы (например, срок ФН: предупреждение → ошибка).
    Changed,
    /// Проблема устранена.
    Resolved,
    /// Пропала связь с точкой.
    Offline,
    /// Связь с точкой восстановлена.
    Online,
    /// Точка впервые вышла на связь.
    FirstSeen,
}

impl EventKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Problem => "проблема",
            Self::Changed => "изменение",
            Self::Resolved => "устранено",
            Self::Offline => "нет связи",
            Self::Online => "связь восстановлена",
            Self::FirstSeen => "первый выход на связь",
        }
    }

    /// Событие об исправлении (а не о новой проблеме).
    pub fn is_recovery(self) -> bool {
        matches!(self, Self::Resolved | Self::Online | Self::FirstSeen)
    }
}

/// Событие истории точки.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetEvent {
    /// Время по часам сервера (UTC).
    pub at: DateTime<Utc>,
    pub point_id: String,
    pub kind: EventKind,
    /// Код проблемы (`offline`, `ofd_unsent`, …).
    pub problem: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_device: Option<u32>,
    /// Важность проблемы, к которой относится событие.
    pub severity: Severity,
    pub message: String,
}

/// Последняя известная проблема точки (для сравнения на следующем цикле).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownProblem {
    pub problem: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_device: Option<u32>,
    pub severity: Severity,
    pub message: String,
}

impl KnownProblem {
    pub fn from_problem(p: &Problem) -> Self {
        Self {
            problem: p.kind.to_string(),
            num_device: p.num_device,
            severity: p.severity,
            message: p.message.clone(),
        }
    }
}

pub type KnownSet = BTreeMap<String, KnownProblem>;

/// Текущий набор проблем по ключам.
pub fn known_set(problems: &[Problem]) -> KnownSet {
    problems
        .iter()
        .map(|p| (p.key(), KnownProblem::from_problem(p)))
        .collect()
}

/// Сравнить прежний и текущий наборы проблем точки. Возвращает события и новый известный
/// набор (у неизменившихся проблем сохраняется прежний текст, чтобы не переписывать файл
/// состояния каждый цикл из-за меняющейся длительности «нет связи»).
pub fn diff(
    point_id: &str,
    prev: &KnownSet,
    current: KnownSet,
    now: DateTime<Utc>,
) -> (Vec<FleetEvent>, KnownSet) {
    let mut events = Vec::new();
    let event = |kind, k: &KnownProblem, message: String| FleetEvent {
        at: now,
        point_id: point_id.to_string(),
        kind,
        problem: k.problem.clone(),
        num_device: k.num_device,
        severity: k.severity,
        message,
    };
    // Сначала устранённые (в том числе «связь восстановлена»), затем новые.
    for (key, old) in prev {
        if !current.contains_key(key) {
            let kind = match old.problem.as_str() {
                "offline" => EventKind::Online,
                "never_seen" => EventKind::FirstSeen,
                _ => EventKind::Resolved,
            };
            events.push(event(kind, old, resolved_text(&old.problem, &old.message)));
        }
    }
    let mut next = KnownSet::new();
    for (key, cur) in current {
        match prev.get(&key) {
            None => {
                let kind = if cur.problem == "offline" {
                    EventKind::Offline
                } else {
                    EventKind::Problem
                };
                events.push(event(kind, &cur, cur.message.clone()));
                next.insert(key, cur);
            }
            Some(old) if old.severity != cur.severity => {
                let text = format!(
                    "Важность изменилась ({} → {}): {}",
                    old.severity.label(),
                    cur.severity.label(),
                    cur.message
                );
                events.push(event(EventKind::Changed, &cur, text));
                next.insert(key, cur);
            }
            Some(old) => {
                next.insert(key, old.clone());
            }
        }
    }
    (events, next)
}

/// Удалить события сверх лимита и старше срока. Возвращает, было ли что-то удалено.
pub fn prune(events: &mut VecDeque<FleetEvent>, cfg: &HistoryConfig, now: DateTime<Utc>) -> bool {
    let before = events.len();
    let oldest = now - Duration::days(i64::from(cfg.max_age_days));
    while events.front().is_some_and(|e| e.at < oldest) {
        events.pop_front();
    }
    while events.len() > cfg.max_events_per_point {
        events.pop_front();
    }
    events.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(kind: &'static str, num: Option<u32>, severity: Severity, message: &str) -> Problem {
        Problem {
            severity,
            kind,
            num_device: num,
            message: message.into(),
        }
    }

    #[test]
    fn transitions_produce_events() {
        let now = Utc::now();
        let prev = known_set(&[
            p("never_seen", None, Severity::Warn, "ещё не выходила"),
            p(
                "fn_expiring",
                Some(1),
                Severity::Warn,
                "ФН истекает через 20 дн.",
            ),
        ]);
        let cur = known_set(&[
            p(
                "fn_expiring",
                Some(1),
                Severity::Error,
                "ФН истекает через 5 дн.",
            ),
            p("ofd_unsent", Some(1), Severity::Error, "не переданы в ОФД"),
        ]);
        let (events, next) = diff("msk-001", &prev, cur, now);
        let kinds: Vec<EventKind> = events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [EventKind::FirstSeen, EventKind::Changed, EventKind::Problem]
        );
        assert!(events
            .iter()
            .all(|e| e.point_id == "msk-001" && e.at == now));
        assert!(events
            .iter()
            .any(|e| e.message.contains("предупреждение → ошибка")));
        assert_eq!(next.len(), 2);

        // Тот же набор с другим текстом — событий нет, текст прежний.
        let again = known_set(&[
            p(
                "fn_expiring",
                Some(1),
                Severity::Error,
                "ФН истекает через 4 дн.",
            ),
            p("ofd_unsent", Some(1), Severity::Error, "другой текст"),
        ]);
        let (events, same) = diff("msk-001", &next, again, now);
        assert!(events.is_empty());
        assert_eq!(same, next);
    }

    #[test]
    fn offline_and_online() {
        let now = Utc::now();
        let (events, next) = diff(
            "a",
            &KnownSet::new(),
            known_set(&[p("offline", None, Severity::Error, "Нет связи")]),
            now,
        );
        assert_eq!(events.first().map(|e| e.kind), Some(EventKind::Offline));
        let (events, next) = diff("a", &next, KnownSet::new(), now);
        assert_eq!(events.first().map(|e| e.kind), Some(EventKind::Online));
        assert_eq!(
            events.first().map(|e| e.message.as_str()),
            Some("Связь с точкой восстановлена")
        );
        assert!(next.is_empty());
    }

    #[test]
    fn prune_by_count_and_age() {
        let now = Utc::now();
        let cfg = HistoryConfig {
            max_events_per_point: 3,
            max_age_days: 30,
            ..HistoryConfig::default()
        };
        let ev = |days: i64, i: usize| FleetEvent {
            at: now - Duration::days(days),
            point_id: "a".into(),
            kind: EventKind::Problem,
            problem: "paper".into(),
            num_device: None,
            severity: Severity::Warn,
            message: format!("№{i}"),
        };
        let mut q: VecDeque<FleetEvent> = (0..6).map(|i| ev(1, i)).collect();
        q.push_front(ev(40, 99));
        assert!(prune(&mut q, &cfg, now));
        assert_eq!(q.len(), 3);
        assert_eq!(q.front().map(|e| e.message.as_str()), Some("№3"));
        assert!(!prune(&mut q, &cfg, now));
    }
}
