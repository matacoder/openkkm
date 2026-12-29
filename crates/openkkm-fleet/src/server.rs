//! HTTP-сервер парка: приём «пульса» точек, хранение последнего состояния, страница и
//! JSON API списка точек с проблемами.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

use crate::auth::{sha256_hex, token_matches};
use crate::config::{parse_public_url, FleetServerConfig, PointConfig};
use crate::history::{diff, known_set, prune, rekey, FleetEvent, KnownSet};
use crate::notify::{self, Alert};
use crate::problems::{detect, Problem, Severity};
use crate::protocol::{
    clip, is_valid_point_id, FleetHeartbeat, HeartbeatResponse, HEARTBEAT_PATH, MAX_DEVICES,
    MAX_HEARTBEAT_BYTES, MAX_TEXT_LEN, SCHEMA_VERSION,
};
use crate::window::UpdateWindow;

/// Не чаще одного «пульса» точки за этот интервал (секунды).
pub const MIN_HEARTBEAT_INTERVAL_SECS: i64 = 5;

/// Последнее принятое состояние точки.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PointState {
    /// Время приёма по часам сервера (не по часам кассы).
    pub received_at: DateTime<Utc>,
    pub heartbeat: FleetHeartbeat,
}

/// Версия формата файла состояния. Формат 1 (до истории) — просто объект «точка → состояние».
pub const STATE_FORMAT: u64 = 3;
mod manage;
use manage::Registry;

/// События точки в сводке парка.
pub const RECENT_PER_POINT: usize = 3;
/// События парка в блоке «Последние события».
pub const RECENT_FLEET: usize = 20;
/// Наибольшее число событий в ответе `/api/v1/events`.
pub const MAX_EVENTS_RESPONSE: usize = 1000;

#[derive(Debug, Default)]
struct Store {
    registry: Registry,
    managed: bool,
    points: HashMap<String, PointState>,
    history: HashMap<String, VecDeque<FleetEvent>>,
    /// Набор проблем на последнем пересчёте (нет записи — точка ещё не пересчитывалась:
    /// первый пересчёт задаёт исходный набор без событий).
    known: HashMap<String, KnownSet>,
    /// О каких проблемах уже сообщено: событие доставлено или лежит в очереди каждого
    /// канала (`outbox`, сохраняется в том же файле и меняется в той же блокировке).
    /// `None` — неизвестно: уведомления выключены или файл состояния записан до появления
    /// этого поля; тогда после перезапуска исходным состоянием служит `known`.
    notified: Option<HashMap<String, KnownSet>>,
    /// Недоставленные события по каналам уведомлений (`telegram`, `webhook`, `email`).
    outbox: BTreeMap<String, ChannelQueue>,
    /// Наибольшая длина очереди канала (`queue_size`).
    outbox_cap: usize,
    /// Номер следующего события в очередях.
    next_seq: u64,
}

/// Очередь недоставленных событий канала.
#[derive(Debug, Default)]
struct ChannelQueue {
    /// (номер, событие) — по порядку постановки.
    items: VecDeque<(u64, Alert)>,
    /// Сколько событий отброшено при переполнении (сообщается в следующем сообщении).
    dropped: u64,
    /// Последняя попытка отправки не удалась: при переполнении такой очереди отбрасываются
    /// её самые старые события, а не откладываются новые для всех каналов.
    failing: bool,
    wake: Arc<Notify>,
}

#[derive(Serialize)]
struct SavedQueueRef<'a> {
    events: Vec<&'a Alert>,
    #[serde(skip_serializing_if = "is_zero")]
    dropped: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Deserialize)]
struct SavedQueue {
    #[serde(default)]
    events: Vec<Alert>,
    #[serde(default)]
    dropped: u64,
}

#[derive(Serialize)]
struct SavedRef<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime: Option<&'a Registry>,
    format: u64,
    points: &'a HashMap<String, PointState>,
    history: &'a HashMap<String, VecDeque<FleetEvent>>,
    known: &'a HashMap<String, KnownSet>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notified: Option<&'a HashMap<String, KnownSet>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    outbox: BTreeMap<&'a str, SavedQueueRef<'a>>,
}

#[derive(Deserialize)]
struct Saved {
    runtime: Option<Registry>,
    format: u64,
    #[serde(default)]
    points: HashMap<String, PointState>,
    #[serde(default)]
    history: HashMap<String, VecDeque<FleetEvent>>,
    #[serde(default)]
    known: HashMap<String, KnownSet>,
    /// Нет поля — файл записан до его появления (или уведомления были выключены).
    #[serde(default)]
    notified: Option<HashMap<String, KnownSet>>,
    /// Нет поля — файл записан до его появления или очереди были пусты.
    #[serde(default)]
    outbox: HashMap<String, SavedQueue>,
}

pub struct FleetState {
    cfg: FleetServerConfig,

    store: Mutex<Store>,
    dirty: AtomicBool,
    /// Сохранение целиком (проверка изменений, временный файл, переименование) — по одному.
    save: Mutex<()>,
    /// Внешний адрес страницы парка для ссылок в уведомлениях.
    public_url: Option<reqwest::Url>,
}

impl FleetState {
    pub fn new(cfg: FleetServerConfig) -> Arc<Self> {
        let registry = Registry::new(&cfg);
        let public_url = cfg
            .notify
            .as_ref()
            .and_then(|n| n.public_url.as_deref())
            .and_then(|u| parse_public_url(u).ok());
        Arc::new(Self {
            cfg,
            store: Mutex::new(Store {
                registry,
                ..Store::default()
            }),
            dirty: AtomicBool::new(false),
            save: Mutex::new(()),
            public_url,
        })
    }

    /// Исходный файл конфигурации. Рабочий состав парка хранится в Store.
    pub fn config(&self) -> &FleetServerConfig {
        &self.cfg
    }

    pub(crate) fn managed_ids(&self) -> Option<std::collections::HashSet<String>> {
        let store = self.lock();
        store
            .managed
            .then(|| store.registry.points.keys().cloned().collect())
    }

    pub fn point_count(&self) -> usize {
        self.lock().registry.points.len()
    }
    fn point(&self, id: &str) -> Option<PointConfig> {
        self.lock().registry.points.get(id).cloned()
    }
    pub(crate) fn muted(&self, id: &str, now: DateTime<Utc>) -> bool {
        self.lock().registry.muted(id, now)
    }

    /// Название точки для страниц и уведомлений (пустое — идентификатор).
    pub fn point_name(&self, id: &str) -> String {
        self.point(id)
            .map(|p| p.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| id.to_string())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        // Отравленный мьютекс: данные — только состояние и история точек, продолжаем.
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Загрузить сохранённое состояние; точки, которых больше нет в конфигурации, отбрасываются.
    /// Читается и прежний формат файла (без истории).
    pub fn load(&self, path: &Path) -> Result<usize, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(format!("не удалось прочитать {}: {e}", path.display())),
        };
        let broken =
            |e: serde_json::Error| format!("файл состояния {} повреждён: {e}", path.display());
        let raw: serde_json::Value = serde_json::from_str(&text).map_err(broken)?;
        let saved = if raw.get("format").is_some_and(serde_json::Value::is_u64) {
            let saved: Saved = serde_json::from_value(raw).map_err(broken)?;
            if saved.format > STATE_FORMAT {
                return Err(format!(
                    "файл состояния {} записан более новой версией сервера парка (формат {})",
                    path.display(),
                    saved.format
                ));
            }
            saved
        } else {
            Saved {
                format: 1,
                runtime: None,
                points: serde_json::from_value(raw).map_err(broken)?,
                history: HashMap::new(),
                known: HashMap::new(),
                notified: None,
                outbox: HashMap::new(),
            }
        };
        let now = Utc::now();
        let mut store = self.lock();
        if let Some(registry) = saved.runtime {
            registry.validate(&self.cfg)?;
            store.registry = registry;
            store.managed = true;
        }
        for (id, st) in saved.points {
            if store.registry.points.contains_key(&id) {
                store.points.insert(id, st);
            }
        }
        for (id, mut events) in saved.history {
            if store.registry.points.contains_key(&id) {
                events.make_contiguous().sort_by_key(|e| e.at);
                prune(&mut events, &self.cfg.history, now);
                store.history.insert(id, events);
            }
        }
        // Ключи пересобираются: в прежних версиях у ступеней одной проблемы (срок ФН
        // истекает/истёк) ключи были разные.
        for (id, known) in saved.known {
            if store.registry.points.contains_key(&id) {
                store.known.insert(id, rekey(known));
            }
        }
        store.notified = saved.notified.map(|n| {
            n.into_iter()
                .filter(|(id, _)| store.registry.points.contains_key(id))
                .map(|(id, set)| (id, rekey(set)))
                .collect()
        });
        // Очереди каналов: длина ограничивается при регистрации каналов (`queue_size`).
        let Store {
            outbox,
            next_seq,
            registry,
            ..
        } = &mut *store;
        outbox.clear();
        for (name, q) in saved.outbox {
            let mut items = VecDeque::new();
            for a in q.events {
                if registry.points.contains_key(&a.point_id) {
                    *next_seq = next_seq.saturating_add(1);
                    items.push_back((*next_seq, a));
                }
            }
            outbox.insert(
                name,
                ChannelQueue {
                    items,
                    dropped: q.dropped,
                    ..ChannelQueue::default()
                },
            );
        }
        Ok(store.points.len())
    }

    /// Пересчитать проблемы всех точек и записать изменения в историю. Вызывается
    /// периодически, поэтому «нет связи» фиксируется и без входящих «пульсов».
    /// Возвращает текущие проблемы каждой точки (для уведомлений).
    pub fn evaluate(&self, now: DateTime<Utc>) -> Vec<(String, Vec<Problem>)> {
        let mut out = Vec::new();
        let mut changed = false;
        {
            let mut guard = self.lock();
            let Store {
                registry,
                points,
                history,
                known,
                ..
            } = &mut *guard;
            for p in registry.points.values() {
                let problems = detect(
                    points.get(&p.id).map(|s| (&s.heartbeat, s.received_at)),
                    &self.cfg.thresholds,
                    now,
                );
                let current = known_set(&problems);
                match known.get_mut(&p.id) {
                    None => {
                        known.insert(p.id.clone(), current);
                        changed = true;
                    }
                    Some(prev) => {
                        let (events, next) = diff(&p.id, prev, current, now);
                        if next != *prev {
                            *prev = next;
                            changed = true;
                        }
                        if !events.is_empty() {
                            history.entry(p.id.clone()).or_default().extend(events);
                            changed = true;
                        }
                    }
                }
                if let Some(q) = history.get_mut(&p.id) {
                    changed |= prune(q, &self.cfg.history, now);
                }
                out.push((p.id.clone(), problems));
            }
        }
        if changed {
            self.dirty.store(true, Ordering::Release);
        }
        out
    }

    /// Последний известный набор проблем каждой точки (исходное состояние уведомлений
    /// после перезапуска: уже известные проблемы повторно не отправляются).
    pub fn known_snapshot(&self) -> HashMap<String, KnownSet> {
        self.lock().known.clone()
    }

    /// Сохранённое состояние уведомлений: о чём уже сообщено (`None` — неизвестно).
    pub fn notified_snapshot(&self) -> Option<HashMap<String, KnownSet>> {
        self.lock().notified.clone()
    }

    /// Поставить события в очередь каждого зарегистрированного канала и в той же блокировке
    /// запомнить, о каких проблемах точек сообщено (`sets`): так в файле состояния отметка
    /// «сообщено» и недоставленные события всегда согласованы. Ссылки на страницы точек
    /// добавляются здесь. Файл состояния помечается к записи при новых событиях или при
    /// изменении состава проблем, их важности или ступени (не текста). `lost` — сколько
    /// подтверждённых событий не попало ни в одну очередь (отложены из-за заполненной
    /// очереди и устарели): прибавляется к счётчику пропущенных каждого канала.
    pub fn commit_alerts(&self, sets: HashMap<String, KnownSet>, alerts: &mut [Alert], lost: u64) {
        if let Some(base) = &self.public_url {
            for a in alerts.iter_mut() {
                a.url = notify::point_link(base, &a.point_id);
            }
        }
        let same = |a: &KnownSet, b: &KnownSet| {
            a.len() == b.len()
                && a.iter().zip(b).all(|((ka, va), (kb, vb))| {
                    ka == kb && va.severity == vb.severity && va.problem == vb.problem
                })
        };
        let mut store = self.lock();
        let managed = store.managed;
        let mut sets = sets;
        if managed {
            sets.retain(|id, _| store.registry.points.contains_key(id));
        }
        let mut changed = store.notified.as_ref().is_none_or(|old| {
            old.len() != sets.len()
                || sets
                    .iter()
                    .any(|(id, s)| old.get(id).is_none_or(|o| !same(o, s)))
        });
        if changed {
            store.notified = Some(sets);
        }
        if !alerts.is_empty() {
            let cap = store.outbox_cap.max(1);
            let Store {
                outbox,
                next_seq,
                registry,
                ..
            } = &mut *store;
            for (name, q) in outbox.iter_mut() {
                for a in alerts.iter().filter(|a| {
                    (!managed || registry.points.contains_key(&a.point_id))
                        && !registry.muted(&a.point_id, a.at)
                }) {
                    if q.items.len() >= cap {
                        q.items.pop_front();
                        if q.dropped == 0 {
                            tracing::warn!(
                                channel = name.as_str(),
                                "Очередь канала уведомлений переполнена, самые старые события отбрасываются"
                            );
                        }
                        q.dropped = q.dropped.saturating_add(1);
                    }
                    *next_seq = next_seq.saturating_add(1);
                    q.items.push_back((*next_seq, a.clone()));
                }
                q.wake.notify_one();
                changed = true;
            }
        }
        if lost > 0 {
            for q in store.outbox.values_mut() {
                q.dropped = q.dropped.saturating_add(lost);
                changed = true;
            }
        }
        drop(store);
        if changed {
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Уведомления выключены: состояние уведомлений неизвестно (при включении исходным
    /// состоянием станет текущий набор проблем, без потока сообщений); недоставленные
    /// события отбрасываются.
    pub fn forget_notified(&self) {
        let had = {
            let mut store = self.lock();
            let had = store.notified.take().is_some() || !store.outbox.is_empty();
            store.outbox.clear();
            had
        };
        if had {
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Зарегистрировать очереди каналов `names` длиной не больше `cap`: очереди из файла
    /// состояния сохраняются (сверх `cap` отбрасываются самые старые события), очереди
    /// каналов, которых больше нет в конфигурации, удаляются. Возвращает сигналы о новых
    /// событиях — по одному на канал, в порядке `names`.
    pub fn register_outbox(&self, names: &[&str], cap: usize) -> Vec<Arc<Notify>> {
        let cap = cap.max(1);
        let mut store = self.lock();
        store.outbox_cap = cap;
        let before = store.outbox.len();
        store.outbox.retain(|k, _| names.contains(&k.as_str()));
        let mut changed = store.outbox.len() != before;
        let mut wakes = Vec::with_capacity(names.len());
        for name in names {
            let q = store.outbox.entry((*name).to_string()).or_default();
            while q.items.len() > cap {
                q.items.pop_front();
                q.dropped = q.dropped.saturating_add(1);
                changed = true;
            }
            if !q.items.is_empty() {
                q.wake.notify_one();
            }
            wakes.push(Arc::clone(&q.wake));
        }
        drop(store);
        if changed {
            self.dirty.store(true, Ordering::Release);
        }
        wakes
    }

    /// Сколько ещё событий можно поставить в очереди, не отбрасывая ничего: свободные
    /// места в самой заполненной очереди исправного канала. Очереди каналов, последняя
    /// отправка в которые не удалась, не ограничивают (при переполнении в них
    /// отбрасываются самые старые события) — иначе один сломанный канал остановил бы все.
    pub fn outbox_room(&self) -> usize {
        let store = self.lock();
        store
            .outbox
            .values()
            .filter(|q| !q.failing)
            .map(|q| store.outbox_cap.max(1).saturating_sub(q.items.len()))
            .min()
            .unwrap_or(usize::MAX)
    }

    /// Число недоставленных событий канала.
    pub fn outbox_len(&self, channel: &str) -> usize {
        self.lock().outbox.get(channel).map_or(0, |q| q.items.len())
    }

    /// Первые `max` недоставленных событий канала (копия: из очереди не удаляются), номер
    /// последнего из них и число отброшенных при переполнении.
    pub fn outbox_peek(&self, channel: &str, max: usize) -> Option<(Vec<Alert>, u64, u64)> {
        let store = self.lock();
        let q = store.outbox.get(channel)?;
        let items: Vec<&(u64, Alert)> = q.items.iter().take(max).collect();
        let last = items.last()?.0;
        Some((
            items.into_iter().map(|(_, a)| a.clone()).collect(),
            last,
            q.dropped,
        ))
    }

    /// События канала до номера `last` включительно доставлены (и сообщено о `dropped`
    /// отброшенных): удалить их из очереди.
    pub fn outbox_ack(&self, channel: &str, last: u64, dropped: u64) {
        let mut store = self.lock();
        if let Some(q) = store.outbox.get_mut(channel) {
            while q.items.front().is_some_and(|(seq, _)| *seq <= last) {
                q.items.pop_front();
            }
            q.dropped = q.dropped.saturating_sub(dropped);
            q.failing = false;
        }
        drop(store);
        self.dirty.store(true, Ordering::Release);
    }

    /// Отправка в канал не удалась (события остаются в очереди).
    pub fn outbox_failed(&self, channel: &str) {
        if let Some(q) = self.lock().outbox.get_mut(channel) {
            q.failing = true;
        }
    }

    /// История точки, новые события первыми; `None` — точки нет в конфигурации.
    pub fn point_history(&self, id: &str) -> Option<Vec<FleetEvent>> {
        let store = self.lock();
        store.registry.points.get(id)?;
        Some(
            store
                .history
                .get(id)
                .map(|q| q.iter().rev().cloned().collect())
                .unwrap_or_default(),
        )
    }

    /// Последние события парка (новые первыми), строго позже `since`.
    ///
    /// История каждой точки упорядочена по времени, поэтому очереди сливаются с конца
    /// через кучу: под блокировкой копируется не больше `limit` событий.
    pub fn recent_events(&self, since: Option<DateTime<Utc>>, limit: usize) -> Vec<FleetEvent> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        if limit == 0 {
            return Vec::new();
        }
        let store = self.lock();
        let fresh = |e: &FleetEvent| since.is_none_or(|s| e.at > s);
        let queues: Vec<(&str, &VecDeque<FleetEvent>)> = store
            .history
            .iter()
            .map(|(id, q)| (id.as_str(), q))
            .collect();
        // Голова очереди: (время, точка — по возрастанию при равном времени, очередь, позиция).
        let mut heap = BinaryHeap::with_capacity(queues.len());
        for (qi, (id, q)) in queues.iter().enumerate() {
            if let Some(pos) = q.len().checked_sub(1) {
                if let Some(e) = q.get(pos).filter(|e| fresh(e)) {
                    heap.push((e.at, Reverse(*id), qi, pos));
                }
            }
        }
        let mut out = Vec::with_capacity(limit.min(MAX_EVENTS_RESPONSE));
        while out.len() < limit {
            let Some((_, Reverse(id), qi, pos)) = heap.pop() else {
                break;
            };
            let Some((_, q)) = queues.get(qi) else {
                break;
            };
            if let Some(e) = q.get(pos) {
                out.push(e.clone());
            }
            if let Some(prev) = pos.checked_sub(1) {
                if let Some(e) = q.get(prev).filter(|e| fresh(e)) {
                    heap.push((e.at, Reverse(id), qi, prev));
                }
            }
        }
        out
    }

    /// Сохранить состояние, если оно менялось (временный файл + переименование). Вызовы из
    /// разных задач (периодическое сохранение, сохранение при остановке) выполняются по
    /// одному: общий временный файл не пишется одновременно.
    pub fn persist_if_dirty(&self, path: &Path) -> Result<bool, String> {
        // Отравленный мьютекс: защищает только порядок записи, продолжаем.
        let _save = self.save.lock().unwrap_or_else(|e| e.into_inner());
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        let text = {
            let store = self.lock();
            let outbox = store
                .outbox
                .iter()
                .filter(|(_, q)| !q.items.is_empty() || q.dropped > 0)
                .map(|(name, q)| {
                    (
                        name.as_str(),
                        SavedQueueRef {
                            events: q.items.iter().map(|(_, a)| a).collect(),
                            dropped: q.dropped,
                        },
                    )
                })
                .collect();
            serde_json::to_string(&SavedRef {
                format: STATE_FORMAT,
                runtime: store.managed.then_some(&store.registry),
                points: &store.points,
                history: &store.history,
                known: &store.known,
                notified: store.notified.as_ref(),
                outbox,
            })
            .map_err(|e| e.to_string())
        };
        let result = text.and_then(|text| {
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, text)
                .and_then(|()| std::fs::rename(&tmp, path))
                .map_err(|e| format!("не удалось записать {}: {e}", path.display()))
        });
        if result.is_err() {
            self.dirty.store(true, Ordering::Release);
        }
        result.map(|()| true)
    }

    fn snapshot(&self) -> HashMap<String, PointState> {
        self.lock().points.clone()
    }

    fn recent_per_point(&self, n: usize) -> HashMap<String, Vec<FleetEvent>> {
        self.lock()
            .history
            .iter()
            .map(|(id, q)| (id.clone(), q.iter().rev().take(n).cloned().collect()))
            .collect()
    }
}

/// Остановка сервера: фоновые задачи (пересчёт, отправка уведомлений, периодическое
/// сохранение) прерываются, и их завершение дожидается, затем состояние сохраняется
/// последний раз. Начатое сохранение не прерывается (в нём нет точек ожидания), а
/// прерванная отправка оставляет пакет в очереди канала — он уйдёт после запуска.
pub async fn stop_and_persist(
    st: &FleetState,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    path: &Path,
) -> Result<bool, String> {
    for t in &tasks {
        t.abort();
    }
    for t in tasks {
        let _ = t.await;
    }
    st.persist_if_dirty(path)
}

pub fn router(state: Arc<FleetState>) -> Router {
    Router::new()
        .merge(manage::routes(state.clone()))
        .route("/health", get(|| async { Json(json!({ "status": "ok" })) }))
        .route(HEARTBEAT_PATH, post(heartbeat))
        .route("/api/v1/points", get(points_json))
        .route("/api/v1/points/{id}/history", get(point_history_json))
        .route("/api/v1/events", get(events_json))
        .route("/points/{id}", get(point_page))
        .route("/", get(points_page))
        .layer(DefaultBodyLimit::max(MAX_HEARTBEAT_BYTES))
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state)
}

async fn security_headers(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; script-src 'self'; connect-src 'self'; form-action 'self'"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    res
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "accepted": false, "error": message }))).into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Токен администратора: `Authorization: Bearer <токен>` или Basic (пароль — токен,
/// имя пользователя любое) — так страницу можно открыть в браузере.
fn admin_token(headers: &HeaderMap) -> Option<String> {
    if let Some(t) = bearer(headers) {
        return Some(t.to_string());
    }
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, data) = v.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .ok()?;
    let text = String::from_utf8(raw).ok()?;
    text.split_once(':').map(|(_, p)| p.to_string())
}

fn authorize_admin(st: &FleetState, headers: &HeaderMap) -> Result<(), Response> {
    let ok = admin_token(headers).is_some_and(|t| token_matches(&t, &st.cfg.admin_token_sha256));
    if ok {
        return Ok(());
    }
    Err((
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            "Basic realm=\"OpenKKM Fleet\", charset=\"UTF-8\"",
        )],
        "Требуется токен администратора сервера парка",
    )
        .into_response())
}

/// Хэш-заглушка для неизвестной точки: время проверки токена не выдаёт, существует ли точка.
fn dummy_hash() -> String {
    sha256_hex("openkkm-fleet-unknown-point")
}

const AUTH_FAILED: &str = "Неверный идентификатор точки или токен";

/// Ограничить длину строк и число устройств; заводской номер — только допустимые символы.
fn normalize(mut hb: FleetHeartbeat) -> FleetHeartbeat {
    hb.openkkm_version = clip(&hb.openkkm_version, 32);
    hb.os = clip(&hb.os, 32);
    hb.arch = clip(&hb.arch, 32);
    hb.devices.truncate(MAX_DEVICES);
    for d in &mut hb.devices {
        d.kind = clip(&d.kind, 32);
        d.model = clip(&d.model, MAX_TEXT_LEN);
        d.firmware = clip(&d.firmware, 64);
        d.ffd_version = clip(&d.ffd_version, 16);
        d.serial = d
            .serial
            .take()
            .map(|s| clip(&s, 32))
            .filter(|s| s.bytes().all(|b| b.is_ascii_alphanumeric()));
        d.serial_hash = d
            .serial_hash
            .take()
            .filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        d.ofd_error = d.ofd_error.take().map(|s| clip(&s, MAX_TEXT_LEN));
        d.last_error = d.last_error.take().map(|s| clip(&s, MAX_TEXT_LEN));
    }
    hb
}

async fn heartbeat(State(st): State<Arc<FleetState>>, headers: HeaderMap, body: Bytes) -> Response {
    if body.len() > MAX_HEARTBEAT_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "Слишком большое сообщение");
    }
    let Ok(hb) = serde_json::from_slice::<FleetHeartbeat>(&body) else {
        return error(StatusCode::BAD_REQUEST, "Некорректное сообщение");
    };
    if hb.schema != SCHEMA_VERSION {
        return error(
            StatusCode::BAD_REQUEST,
            "Неподдерживаемая версия схемы сообщения",
        );
    }
    if hb.devices.len() > MAX_DEVICES {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Слишком много устройств в сообщении",
        );
    }
    let token = bearer(&headers).unwrap_or_default();
    let mut store = st.lock();
    let point = is_valid_point_id(&hb.point_id)
        .then(|| store.registry.points.get(&hb.point_id).cloned())
        .flatten();
    let expected = point
        .as_ref()
        .map_or_else(dummy_hash, |p| p.token_sha256.clone());
    let token_ok = token_matches(token, &expected);
    let Some(point) = point.filter(|_| token_ok) else {
        // В журнал — только корректный идентификатор, никогда не токен.
        let id = if is_valid_point_id(&hb.point_id) {
            hb.point_id.as_str()
        } else {
            "<некорректный>"
        };
        tracing::warn!(point_id = id, "Отклонён «пульс»: неверная точка или токен");
        return error(StatusCode::UNAUTHORIZED, AUTH_FAILED);
    };
    let now = Utc::now();
    {
        if let Some(prev) = store.points.get(&point.id) {
            if now - prev.received_at < Duration::seconds(MIN_HEARTBEAT_INTERVAL_SECS) {
                return error(StatusCode::TOO_MANY_REQUESTS, "Слишком частые сообщения");
            }
        }
        store.points.insert(
            point.id.clone(),
            PointState {
                received_at: now,
                heartbeat: normalize(hb),
            },
        );
    }
    st.dirty.store(true, Ordering::Release);
    tracing::debug!(point_id = %point.id, "Принят «пульс» точки");
    Json(HeartbeatResponse {
        accepted: true,
        server_time: now,
        update_window: store.registry.window(&point),
    })
    .into_response()
}

#[derive(Debug, Serialize)]
pub struct PointView {
    pub id: String,
    pub name: String,
    pub group: Option<String>,
    pub received_at: Option<DateTime<Utc>>,
    pub online: bool,
    pub openkkm_version: Option<String>,
    pub os: Option<String>,
    pub devices: Vec<crate::protocol::FleetDevice>,
    pub problems: Vec<Problem>,
    pub update_window: Option<UpdateWindow>,
    pub update_window_open_now: Option<bool>,
    /// Последние события точки (новые первыми).
    pub recent_events: Vec<FleetEvent>,
}

#[derive(Debug, Serialize)]
pub struct FleetView {
    pub generated_at: DateTime<Utc>,
    pub total: usize,
    pub with_problems: usize,
    pub offline: usize,
    pub points: Vec<PointView>,
    /// Последние события по всему парку (новые первыми).
    pub recent_events: Vec<FleetEvent>,
}

fn build_point_view(
    st: &FleetState,
    p: &PointConfig,
    window: Option<UpdateWindow>,
    state: Option<&PointState>,
    recent_events: Vec<FleetEvent>,
    now: DateTime<Utc>,
) -> PointView {
    let problems = detect(
        state.map(|s| (&s.heartbeat, s.received_at)),
        &st.cfg.thresholds,
        now,
    );

    PointView {
        id: p.id.clone(),
        name: p.name.clone(),
        group: p.group.clone(),
        received_at: state.map(|s| s.received_at),
        online: state.is_some() && !problems.iter().any(|x| x.kind == "offline"),
        openkkm_version: state.map(|s| s.heartbeat.openkkm_version.clone()),
        os: state.map(|s| s.heartbeat.os.clone()),
        devices: state
            .map(|s| s.heartbeat.devices.clone())
            .unwrap_or_default(),
        update_window_open_now: window.as_ref().map(|w| w.allows(now)),
        update_window: window,
        problems,
        recent_events,
    }
}

/// Состояние одной точки и её полная история; `None` — точки нет в конфигурации.
pub fn point_detail(
    st: &FleetState,
    id: &str,
    now: DateTime<Utc>,
) -> Option<(PointView, Vec<FleetEvent>)> {
    let (p, window, state, history) = {
        let s = st.lock();
        let p = s.registry.points.get(id)?;
        let history: Vec<_> = s
            .history
            .get(id)
            .into_iter()
            .flatten()
            .rev()
            .cloned()
            .collect();
        (
            p.clone(),
            s.registry.window(p),
            s.points.get(id).cloned(),
            history,
        )
    };
    let recent = history.iter().take(RECENT_PER_POINT).cloned().collect();
    Some((
        build_point_view(st, &p, window, state.as_ref(), recent, now),
        history,
    ))
}

/// Сводка парка: точки с проблемами — первыми (сначала с ошибками), затем по id.
pub fn fleet_view(st: &FleetState, now: DateTime<Utc>) -> FleetView {
    let snapshot = st.snapshot();
    let mut recent = st.recent_per_point(RECENT_PER_POINT);
    let configured = st.lock().registry.clone();
    let mut points: Vec<PointView> = configured
        .points
        .values()
        .map(|p| {
            let events = recent.remove(&p.id).unwrap_or_default();
            build_point_view(
                st,
                p,
                configured.window(p),
                snapshot.get(&p.id),
                events,
                now,
            )
        })
        .collect();
    let rank = |p: &PointView| match p.problems.first().map(|x| x.severity) {
        Some(Severity::Error) => 0,
        Some(Severity::Warn) => 1,
        None => 2,
    };
    points.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.id.cmp(&b.id)));
    FleetView {
        generated_at: now,
        total: points.len(),
        with_problems: points.iter().filter(|p| !p.problems.is_empty()).count(),
        offline: points.iter().filter(|p| !p.online).count(),
        points,
        recent_events: st.recent_events(None, RECENT_FLEET),
    }
}

async fn points_json(State(st): State<Arc<FleetState>>, headers: HeaderMap) -> Response {
    if let Err(r) = authorize_admin(&st, &headers) {
        return r;
    }
    Json(fleet_view(&st, Utc::now())).into_response()
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "Точка не найдена" })),
    )
        .into_response()
}

async fn point_history_json(
    State(st): State<Arc<FleetState>>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authorize_admin(&st, &headers) {
        return r;
    }
    match st.point_history(&id) {
        Some(events) => Json(json!({
            "point_id": id,
            "name": st.point_name(&id),
            "events": events,
        }))
        .into_response(),
        None => not_found(),
    }
}

async fn events_json(
    State(st): State<Arc<FleetState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authorize_admin(&st, &headers) {
        return r;
    }
    let since = match q.get("since").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => match DateTime::parse_from_rfc3339(s) {
            Ok(t) => Some(t.with_timezone(&Utc)),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "since: время в формате RFC 3339, например 2026-12-01T00:00:00Z" })),
                )
                    .into_response()
            }
        },
    };
    let limit = match q.get("limit").map(|s| s.trim().parse::<usize>()) {
        None => 100,
        Some(Ok(n)) => n.clamp(1, MAX_EVENTS_RESPONSE),
        Some(Err(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "limit: число от 1 до 1000" })),
            )
                .into_response()
        }
    };
    Json(json!({
        "generated_at": Utc::now(),
        "events": st.recent_events(since, limit),
    }))
    .into_response()
}

/// Экранирование для HTML.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

const PAGE_STYLE: &str = "#manage{background:white;border:1px solid #d6dde5;border-radius:10px;padding:14px;margin:12px 0}#manage summary{cursor:pointer;font-weight:600}.editors{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,290px),1fr));gap:18px}#manage label:not([hidden]){display:block;margin:8px 0}#manage input,#manage select,#manage button{font:inherit;padding:5px;border:1px solid #95a7bb;border-radius:5px;max-width:100%;box-sizing:border-box}#manage button{cursor:pointer;margin:6px 0;background:#edf5ff}#manage fieldset{border:1px solid #d6dde5;min-width:0}#secret{background:#fff3ca;padding:10px}#secret input{width:100%}body{font-family:system-ui,sans-serif;margin:16px;color:#1b1f24;background:#f6f7f9}\
h1{font-size:22px;margin:0 0 4px}.muted{color:#5b6470;font-size:13px}\
.sum{display:flex;gap:12px;flex-wrap:wrap;margin:12px 0}.sum div{background:#fff;border:1px solid #d9dde3;border-radius:8px;padding:8px 12px}\
table{border-collapse:collapse;width:100%;background:#fff;font-size:14px}th,td{border-bottom:1px solid #e3e6ea;padding:6px 8px;text-align:left;vertical-align:top}\
th{background:#eef0f3}tr.error td:first-child{border-left:4px solid #c62828}tr.warn td:first-child{border-left:4px solid #e0a100}tr.ok td:first-child{border-left:4px solid #2e7d32}\
.p-error{color:#b71c1c}.p-warn{color:#8a6200}.p-ok{color:#2e7d32}ul{margin:0;padding-left:18px}h2{font-size:17px;margin:18px 0 6px}\
a{color:inherit}.ev{font-size:13px}\
@media (prefers-color-scheme:dark){body{background:#15181c;color:#e3e6ea}table,.sum div{background:#1d2126;border-color:#343a42}th{background:#262b31}td,th{border-color:#343a42}.muted{color:#9aa4b0}.p-error{color:#ff8a80}.p-warn{color:#ffd54f}.p-ok{color:#81c784}}";

fn event_class(e: &FleetEvent) -> &'static str {
    if e.kind.is_recovery() {
        "p-ok"
    } else {
        match e.severity {
            Severity::Error => "p-error",
            Severity::Warn => "p-warn",
        }
    }
}

fn event_time(e: &FleetEvent) -> String {
    e.at.format("%d.%m.%Y %H:%M UTC").to_string()
}

/// Ссылка на страницу точки (идентификатор проверен при разборе конфигурации, но всё
/// равно экранируется).
fn point_link(id: &str, text: &str) -> String {
    format!("<a href=\"/points/{}\">{}</a>", esc(id), esc(text))
}

/// Краткий список событий для ячейки таблицы.
fn render_events_compact(events: &[FleetEvent]) -> String {
    if events.is_empty() {
        return "—".to_string();
    }
    let items: String = events
        .iter()
        .map(|e| {
            format!(
                "<li class=\"{}\"><span class=\"muted\">{}</span> {}</li>",
                event_class(e),
                event_time(e),
                esc(&e.message)
            )
        })
        .collect();
    format!("<ul class=\"ev\">{items}</ul>")
}

/// Таблица событий; `names` — названия точек для колонки «Точка» (нет — колонки нет).
fn render_events_table(events: &[FleetEvent], names: Option<&HashMap<&str, &str>>) -> String {
    if events.is_empty() {
        return "<div class=\"muted\">Событий пока нет</div>".to_string();
    }
    let mut rows = String::new();
    for e in events {
        let point = names.map_or_else(String::new, |n| {
            let name = n.get(e.point_id.as_str()).copied().unwrap_or("");
            format!(
                "<td>{}<div class=\"muted\">{}</div></td>",
                point_link(&e.point_id, &e.point_id),
                esc(name)
            )
        });
        rows.push_str(&format!(
            "<tr><td>{}</td>{point}<td class=\"{}\">{}</td><td class=\"{}\">{}</td></tr>",
            event_time(e),
            event_class(e),
            esc(e.kind.label()),
            event_class(e),
            esc(&e.message),
        ));
    }
    let point_head = if names.is_some() {
        "<th>Точка</th>"
    } else {
        ""
    };
    format!(
        "<div style=\"overflow-x:auto\"><table><thead><tr><th>Время</th>{point_head}<th>Событие</th><th>Описание</th></tr></thead><tbody>{rows}</tbody></table></div>"
    )
}

fn page(title: &str, body: &str) -> String {
    let refresh = if title == "Парк касс OpenKKM" {
        ""
    } else {
        r#"<meta http-equiv="refresh" content="60">"#
    };
    format!(
        "<!doctype html><html lang=\"ru\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">{refresh}<title>{}</title><style>{PAGE_STYLE}</style></head><body>{body}</body></html>",
        esc(title)
    )
}

fn render_problems(problems: &[Problem]) -> String {
    if problems.is_empty() {
        return "—".to_string();
    }
    let items: String = problems
        .iter()
        .map(|x| {
            let c = match x.severity {
                Severity::Error => "p-error",
                Severity::Warn => "p-warn",
            };
            format!("<li class=\"{c}\">{}</li>", esc(&x.message))
        })
        .collect();
    format!("<ul>{items}</ul>")
}

/// Страница точки: текущее состояние и полная история.
pub fn render_point_page(p: &PointView, history: &[FleetEvent], now: DateTime<Utc>) -> String {
    let seen = p.received_at.map_or_else(
        || "никогда".to_string(),
        |t| t.format("%d.%m.%Y %H:%M UTC").to_string(),
    );
    let title = if p.name.is_empty() {
        p.id.clone()
    } else {
        format!("{} — {}", p.id, p.name)
    };
    let body = format!(
        "<div class=\"muted\"><a href=\"/\">← Парк касс</a> · Обновлено {} UTC · JSON: /api/v1/points/{}/history</div>\
<h1>{}</h1><div class=\"muted\">Группа: {} · последний «пульс»: {seen} · OpenKKM {}</div>\
<h2>Текущие проблемы</h2>{}<h2>История ({})</h2>{}",
        now.format("%d.%m.%Y %H:%M"),
        esc(&p.id),
        esc(&title),
        esc(p.group.as_deref().unwrap_or("—")),
        esc(p.openkkm_version.as_deref().unwrap_or("—")),
        render_problems(&p.problems),
        history.len(),
        render_events_table(history, None),
    );
    page(&format!("{title} · Парк касс OpenKKM"), &body)
}

/// Страница парка (серверная отрисовка, без скриптов).
pub fn render_page(view: &FleetView) -> String {
    let mut rows = String::new();
    for p in &view.points {
        let class = match p.problems.first().map(|x| x.severity) {
            Some(Severity::Error) => "error",
            Some(Severity::Warn) => "warn",
            None => "ok",
        };
        let problems = render_problems(&p.problems);
        let events = render_events_compact(&p.recent_events);
        let devices: String = p
            .devices
            .iter()
            .map(|d| {
                let mut parts = vec![format!("№{} {}", d.num_device, esc(&d.kind))];
                if !d.model.is_empty() {
                    parts.push(esc(&d.model));
                }
                parts.push(d.link.label().to_string());
                if !d.firmware.is_empty() {
                    parts.push(format!("прошивка {}", esc(&d.firmware)));
                }
                if d.fiscal {
                    if !d.ffd_version.is_empty() {
                        parts.push(format!("ФФД {}", esc(&d.ffd_version)));
                    }
                    if let Some(end) = d.fn_expires_on {
                        parts.push(format!("ФН до {}", end.format("%d.%m.%Y")));
                    }
                    parts.push(format!("в ОФД не передано: {}", d.ofd_unsent_count));
                }
                format!("<div>{}</div>", parts.join(" · "))
            })
            .collect();
        let seen = p.received_at.map_or_else(
            || "никогда".to_string(),
            |t| t.format("%d.%m.%Y %H:%M UTC").to_string(),
        );
        let window = p.update_window.as_ref().map_or_else(
            || "без ограничений".to_string(),
            |w| {
                let now = if p.update_window_open_now == Some(true) {
                    "открыто"
                } else {
                    "закрыто"
                };
                format!("{} ({now})", esc(&w.describe()))
            },
        );
        rows.push_str(&format!(
            "<tr class=\"{class}\"><td><b>{}</b><div class=\"muted\">{}</div></td><td>{}</td><td>{seen}<div class=\"muted\">OpenKKM {}</div></td><td>{devices}</td><td>{problems}</td><td>{events}</td><td>{window}</td></tr>",
            point_link(&p.id, &p.id),
            esc(&p.name),
            esc(p.group.as_deref().unwrap_or("—")),
            esc(p.openkkm_version.as_deref().unwrap_or("—")),
        ));
    }
    let names: HashMap<&str, &str> = view
        .points
        .iter()
        .map(|p| (p.id.as_str(), p.name.as_str()))
        .collect();
    let body = format!(
        "<h1>Парк касс OpenKKM</h1><div class=\"muted\">Обновлено {} UTC · страница обновляется раз в минуту · JSON: /api/v1/points, /api/v1/events</div>\
<div class=\"sum\"><div>Точек: <b>{}</b></div><div>С проблемами: <b>{}</b></div><div>Нет связи: <b>{}</b></div></div>\
<div style=\"overflow-x:auto\"><table><thead><tr><th>Точка</th><th>Группа</th><th>Последний «пульс»</th><th>Устройства</th><th>Проблемы</th><th>События</th><th>Окно обновлений</th></tr></thead><tbody>{rows}</tbody></table></div>\
<h2>Последние события</h2>{}",
        view.generated_at.format("%d.%m.%Y %H:%M"),
        view.total,
        view.with_problems,
        view.offline,
        render_events_table(&view.recent_events, Some(&names)),
    );
    page(
        "Парк касс OpenKKM",
        &format!("{}{}", include_str!("server/manage.html"), body),
    )
}

async fn points_page(State(st): State<Arc<FleetState>>, headers: HeaderMap) -> Response {
    if let Err(r) = authorize_admin(&st, &headers) {
        return r;
    }
    Html(render_page(&fleet_view(&st, Utc::now()))).into_response()
}

async fn point_page(
    State(st): State<Arc<FleetState>>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authorize_admin(&st, &headers) {
        return r;
    }
    let now = Utc::now();
    match point_detail(&st, &id, now) {
        Some((view, history)) => Html(render_point_page(&view, &history, now)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Html(page(
                "Точка не найдена · Парк касс OpenKKM",
                "<h1>Точка не найдена</h1><div class=\"muted\"><a href=\"/\">← Парк касс</a></div>",
            )),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::EventKind;
    use crate::protocol::{DeviceLink, FleetDevice};
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const ADMIN: &str = "admin-token-0123456789abcdef";
    const TOKEN_A: &str = "point-token-aaaaaaaaaaaaaaaa";
    const TOKEN_B: &str = "point-token-bbbbbbbbbbbbbbbb";

    fn state() -> Result<Arc<FleetState>, String> {
        let cfg = FleetServerConfig::from_toml(&format!(
            r#"
admin_token_sha256 = "{}"

[groups.msk]
update_window = {{ start = "02:00", end = "05:00" }}

[[points]]
id = "msk-001"
name = "Москва <Тверская>"
token_sha256 = "{}"
group = "msk"

[[points]]
id = "spb-001"
token_sha256 = "{}"
"#,
            sha256_hex(ADMIN),
            sha256_hex(TOKEN_A),
            sha256_hex(TOKEN_B)
        ))?;
        Ok(FleetState::new(cfg))
    }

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
            fn_expires_on: chrono::NaiveDate::from_ymd_opt(2099, 1, 1),
            fn_memory_almost_full: false,
            ofd_unsent_count: 0,
            ofd_oldest_unsent_age_secs: None,
            ofd_error: None,
            last_error: None,
            paper_out: false,
        }
    }

    fn hb(point: &str, devices: Vec<FleetDevice>) -> FleetHeartbeat {
        FleetHeartbeat {
            schema: SCHEMA_VERSION,
            point_id: point.into(),
            openkkm_version: "0.8.0".into(),
            os: "windows".into(),
            arch: "x86_64".into(),
            sent_at: Utc::now(),
            devices,
        }
    }

    fn post(token: Option<&str>, body: Vec<u8>) -> Result<Request<Body>, axum::http::Error> {
        let mut b = Request::post(HEARTBEAT_PATH).header(header::CONTENT_TYPE, "application/json");
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        b.body(Body::from(body))
    }

    async fn call(
        app: &Router,
        req: Request<Body>,
    ) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
        let res = app.clone().oneshot(req).await?;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await?;
        Ok((status, String::from_utf8(bytes.to_vec())?))
    }

    #[tokio::test]
    async fn heartbeat_requires_matching_point_token() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let body = serde_json::to_vec(&hb("msk-001", vec![device()]))?;
        // Без токена, с чужим токеном, неизвестная точка — одинаковый отказ.
        for (token, b) in [
            (None, body.clone()),
            (Some(TOKEN_B), body.clone()),
            (Some(TOKEN_A), serde_json::to_vec(&hb("unknown-1", vec![]))?),
            (Some(TOKEN_A), serde_json::to_vec(&hb("плохой id", vec![]))?),
        ] {
            let (status, text) = call(&app, post(token, b)?).await?;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(text.contains(AUTH_FAILED));
            assert!(!text.contains(TOKEN_A) && !text.contains(TOKEN_B));
        }
        assert!(st.snapshot().is_empty());
        let (status, text) = call(&app, post(Some(TOKEN_A), body)?).await?;
        assert_eq!(status, StatusCode::OK, "{text}");
        let resp: HeartbeatResponse = serde_json::from_str(&text)?;
        assert!(resp.accepted);
        assert_eq!(resp.update_window.map(|w| w.start), Some("02:00".into()));
        assert!(st.snapshot().contains_key("msk-001"));
        Ok(())
    }

    #[tokio::test]
    async fn point_without_window_gets_none() -> TestResult {
        let app = router(state()?);
        let body = serde_json::to_vec(&hb("spb-001", vec![]))?;
        let (status, text) = call(&app, post(Some(TOKEN_B), body)?).await?;
        assert_eq!(status, StatusCode::OK);
        let resp: HeartbeatResponse = serde_json::from_str(&text)?;
        assert_eq!(resp.update_window, None);
        Ok(())
    }

    #[tokio::test]
    async fn size_and_shape_limits() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let big = vec![b' '; MAX_HEARTBEAT_BYTES + 1];
        let (status, _) = call(&app, post(Some(TOKEN_A), big)?).await?;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let (status, _) = call(&app, post(Some(TOKEN_A), b"{not json".to_vec())?).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let mut wrong = hb("msk-001", vec![]);
        wrong.schema = 99;
        let (status, _) = call(&app, post(Some(TOKEN_A), serde_json::to_vec(&wrong)?)?).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let many = hb("msk-001", vec![device(); MAX_DEVICES + 1]);
        let (status, _) = call(&app, post(Some(TOKEN_A), serde_json::to_vec(&many)?)?).await?;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(st.snapshot().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn too_frequent_heartbeats_are_throttled() -> TestResult {
        let app = router(state()?);
        let body = serde_json::to_vec(&hb("msk-001", vec![]))?;
        let (first, _) = call(&app, post(Some(TOKEN_A), body.clone())?).await?;
        let (second, _) = call(&app, post(Some(TOKEN_A), body)?).await?;
        assert_eq!(first, StatusCode::OK);
        assert_eq!(second, StatusCode::TOO_MANY_REQUESTS);
        Ok(())
    }

    #[tokio::test]
    async fn long_fields_are_clipped_and_bad_serials_dropped() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let mut d = device();
        d.model = "М".repeat(5_000);
        d.serial = Some("<script>".into());
        d.serial_hash = Some("not-hex".into());
        let body = serde_json::to_vec(&hb("msk-001", vec![d]))?;
        assert!(body.len() < MAX_HEARTBEAT_BYTES);
        let (status, _) = call(&app, post(Some(TOKEN_A), body)?).await?;
        assert_eq!(status, StatusCode::OK);
        let snap = st.snapshot();
        let saved = snap
            .get("msk-001")
            .and_then(|s| s.heartbeat.devices.first())
            .ok_or("нет устройства")?;
        assert_eq!(saved.model.chars().count(), MAX_TEXT_LEN);
        assert_eq!(saved.serial, None);
        assert_eq!(saved.serial_hash, None);
        Ok(())
    }

    #[tokio::test]
    async fn admin_endpoints_require_admin_token() -> TestResult {
        let app = router(state()?);
        for auth in [
            None,
            Some(format!("Bearer {TOKEN_A}")),
            Some("Basic !!!".to_string()),
        ] {
            let mut b = Request::get("/api/v1/points");
            if let Some(a) = &auth {
                b = b.header(header::AUTHORIZATION, a);
            }
            let (status, _) = call(&app, b.body(Body::empty())?).await?;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{auth:?}");
        }
        let res = app
            .clone()
            .oneshot(Request::get("/").body(Body::empty())?)
            .await?;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(res.headers().contains_key(header::WWW_AUTHENTICATE));

        let req = Request::get("/api/v1/points")
            .header(header::AUTHORIZATION, format!("Bearer {ADMIN}"))
            .body(Body::empty())?;
        let (status, text) = call(&app, req).await?;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(v["total"], 2);
        assert_eq!(v["with_problems"], 2); // обе точки ещё не выходили на связь

        let basic = base64::engine::general_purpose::STANDARD.encode(format!("любой:{ADMIN}"));
        let req = Request::get("/")
            .header(header::AUTHORIZATION, format!("Basic {basic}"))
            .body(Body::empty())?;
        let (status, html) = call(&app, req).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Парк касс OpenKKM"));
        assert!(
            html.contains("Москва &lt;Тверская&gt;"),
            "имя точки экранировано"
        );
        assert!(!html.contains("<Тверская>"));
        Ok(())
    }

    #[tokio::test]
    async fn view_highlights_problems_first() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let mut d = device();
        d.ofd_unsent_count = 7;
        d.ofd_oldest_unsent_age_secs = Some(30 * 3600);
        let body = serde_json::to_vec(&hb("spb-001", vec![d]))?;
        call(&app, post(Some(TOKEN_B), body)?).await?;
        let body = serde_json::to_vec(&hb("msk-001", vec![device()]))?;
        call(&app, post(Some(TOKEN_A), body)?).await?;
        let view = fleet_view(&st, Utc::now());
        assert_eq!(view.with_problems, 1);
        assert_eq!(view.offline, 0);
        let first = view.points.first().ok_or("пусто")?;
        assert_eq!(first.id, "spb-001");
        assert!(first.problems.iter().any(|p| p.kind == "ofd_unsent"));
        let html = render_page(&view);
        assert!(html.contains("class=\"error\""));
        assert!(html.contains("не переданы в ОФД"));
        // Через 31 минуту без «пульса» обе точки — «нет связи».
        let later = fleet_view(&st, Utc::now() + Duration::minutes(31));
        assert_eq!(later.offline, 2);
        Ok(())
    }

    #[tokio::test]
    async fn state_survives_restart_and_drops_removed_points() -> TestResult {
        let dir = std::env::temp_dir().join(format!(
            "openkkm-fleet-state-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("state.json");
        let st = state()?;
        let app = router(Arc::clone(&st));
        let body = serde_json::to_vec(&hb("msk-001", vec![device()]))?;
        call(&app, post(Some(TOKEN_A), body)?).await?;
        assert!(st.persist_if_dirty(&path)?);
        assert!(
            !st.persist_if_dirty(&path)?,
            "без изменений файл не переписывается"
        );
        let text = std::fs::read_to_string(&path)?;
        assert!(!text.contains(TOKEN_A), "токен не сохраняется");
        // Добавим в файл точку, которой нет в конфигурации.
        let mut raw: serde_json::Value = serde_json::from_str(&text)?;
        let copy = raw["msk-001"].clone();
        raw["removed-1"] = copy;
        std::fs::write(&path, raw.to_string())?;
        let fresh = state()?;
        assert_eq!(fresh.load(&path)?, 1);
        assert!(fresh.snapshot().contains_key("msk-001"));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    fn temp_dir(tag: &str) -> Result<std::path::PathBuf, std::io::Error> {
        let dir = std::env::temp_dir().join(format!(
            "openkkm-fleet-{tag}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn admin_get(uri: &str) -> Result<Request<Body>, axum::http::Error> {
        Request::get(uri)
            .header(header::AUTHORIZATION, format!("Bearer {ADMIN}"))
            .body(Body::empty())
    }

    #[tokio::test]
    async fn offline_is_recorded_without_heartbeats() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let t0 = Utc::now();
        // Первый пересчёт — исходный набор, событий нет (обе точки «ещё не выходили»).
        st.evaluate(t0);
        assert!(st.recent_events(None, 100).is_empty());
        call(
            &app,
            post(
                Some(TOKEN_A),
                serde_json::to_vec(&hb("msk-001", vec![device()]))?,
            )?,
        )
        .await?;
        st.evaluate(t0 + Duration::seconds(10));
        let ev = st.point_history("msk-001").ok_or("нет точки")?;
        assert_eq!(
            ev.iter().map(|e| e.kind).collect::<Vec<_>>(),
            [EventKind::FirstSeen]
        );
        // Новых «пульсов» нет: через 31 минуту пересчёт сам фиксирует «нет связи».
        st.evaluate(t0 + Duration::minutes(31));
        st.evaluate(t0 + Duration::minutes(40));
        let ev = st.point_history("msk-001").ok_or("нет точки")?;
        let kinds: Vec<EventKind> = ev.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [EventKind::Offline, EventKind::FirstSeen],
            "новые первыми, без повторов"
        );
        assert_eq!(ev.first().map(|e| e.severity), Some(Severity::Error));
        // Связь вернулась.
        call(
            &app,
            post(
                Some(TOKEN_A),
                serde_json::to_vec(&hb("msk-001", vec![device()]))?,
            )?,
        )
        .await?;
        st.evaluate(Utc::now());
        let ev = st.point_history("msk-001").ok_or("нет точки")?;
        assert_eq!(ev.first().map(|e| e.kind), Some(EventKind::Online));
        assert!(st.point_history("unknown").is_none());
        Ok(())
    }

    #[test]
    fn history_is_bounded_per_point() -> TestResult {
        let cfg = FleetServerConfig::from_toml(&format!(
            "admin_token_sha256 = \"{}\"\n[history]\nmax_events_per_point = 4\nmax_age_days = 1\n[[points]]\nid = \"a\"\ntoken_sha256 = \"{}\"\n",
            sha256_hex(ADMIN),
            sha256_hex(TOKEN_A)
        ))?;
        let st = FleetState::new(cfg);
        let t0 = Utc::now();
        st.lock().points.insert(
            "a".into(),
            PointState {
                received_at: t0,
                heartbeat: hb("a", vec![device()]),
            },
        );
        st.evaluate(t0);
        // Связь пропадает и возвращается: по два события на цикл «нет связи / восстановлена».
        for i in 0..10 {
            let at = t0 + Duration::hours(i);
            st.lock()
                .points
                .entry("a".into())
                .and_modify(|s| s.received_at = at);
            st.evaluate(at);
            st.evaluate(at + Duration::minutes(45));
        }
        let ev = st.point_history("a").ok_or("нет точки")?;
        assert_eq!(ev.len(), 4);
        // Через сутки после последнего события история пуста.
        st.evaluate(t0 + Duration::hours(40));
        assert!(st
            .point_history("a")
            .ok_or("нет точки")?
            .iter()
            .all(|e| e.at > t0 + Duration::hours(15)));
        Ok(())
    }

    #[tokio::test]
    async fn history_survives_restart_and_old_format_loads() -> TestResult {
        let dir = temp_dir("hist")?;
        let path = dir.join("state.json");
        let st = state()?;
        let app = router(Arc::clone(&st));
        let t0 = Utc::now();
        st.evaluate(t0);
        call(
            &app,
            post(
                Some(TOKEN_A),
                serde_json::to_vec(&hb("msk-001", vec![device()]))?,
            )?,
        )
        .await?;
        st.evaluate(t0 + Duration::seconds(1));
        st.evaluate(t0 + Duration::minutes(31));
        assert!(st.persist_if_dirty(&path)?);
        let text = std::fs::read_to_string(&path)?;
        let raw: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(raw["format"], STATE_FORMAT);

        let fresh = state()?;
        assert_eq!(fresh.load(&path)?, 1);
        assert_eq!(fresh.point_history("msk-001"), st.point_history("msk-001"));
        assert_eq!(fresh.known_snapshot(), st.known_snapshot());
        // После перезапуска известные проблемы не дают повторных событий.
        fresh.evaluate(t0 + Duration::minutes(32));
        assert_eq!(fresh.point_history("msk-001"), st.point_history("msk-001"));

        // Прежний формат: объект «точка → состояние», без истории.
        let old = json!({ "msk-001": raw["points"]["msk-001"].clone(), "removed-1": raw["points"]["msk-001"].clone() });
        std::fs::write(&path, old.to_string())?;
        let legacy = state()?;
        assert_eq!(legacy.load(&path)?, 1);
        assert!(legacy.point_history("msk-001").ok_or("нет")?.is_empty());
        // Первый пересчёт после обновления — исходный набор, без потока событий.
        legacy.evaluate(t0 + Duration::minutes(33));
        assert!(legacy.recent_events(None, 100).is_empty());

        // Файл более новой версии не читается молча.
        std::fs::write(&path, json!({ "format": 99 }).to_string())?;
        assert!(state()?.load(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn unsent_notifications_survive_restart() -> TestResult {
        use crate::notify::{AlertKind, DebounceSettings, Debouncer};
        let debouncer = || {
            Debouncer::new(DebounceSettings {
                min_severity: Severity::Error,
                confirm_cycles: 2,
                confirm_delay: Duration::zero(),
            })
        };
        let dir = temp_dir("notified")?;
        let path = dir.join("state.json");
        let t0 = Utc::now() - Duration::hours(1);
        let st = state()?;
        st.lock().points.insert(
            "msk-001".into(),
            PointState {
                received_at: t0,
                heartbeat: hb("msk-001", vec![device()]),
            },
        );
        let mut d = debouncer();
        let first = d.start(&st, t0);
        assert!(d.observe_fleet(&st, &first, t0).is_empty());
        // «Нет связи» замечено один раз (нужно два цикла), и сервер остановлен.
        let at = t0 + Duration::minutes(31);
        assert!(d.observe_fleet(&st, &st.evaluate(at), at).is_empty());
        assert!(st.persist_if_dirty(&path)?);

        // После перезапуска проблема подтверждается заново и уведомление приходит.
        let restarted = state()?;
        restarted.load(&path)?;
        let mut d = debouncer();
        let at = t0 + Duration::minutes(32);
        let first = d.start(&restarted, at);
        assert!(d.observe_fleet(&restarted, &first, at).is_empty());
        let at = t0 + Duration::minutes(33);
        let alerts = d.observe_fleet(&restarted, &restarted.evaluate(at), at);
        assert_eq!(
            alerts
                .iter()
                .map(|a| (a.point_id.as_str(), a.kind, a.problem.as_str()))
                .collect::<Vec<_>>(),
            [("msk-001", AlertKind::Problem, "offline")]
        );
        restarted.persist_if_dirty(&path)?;

        // Уже отправленное после следующего перезапуска повторно не приходит.
        let again = state()?;
        again.load(&path)?;
        let mut d = debouncer();
        let at = t0 + Duration::minutes(34);
        let first = d.start(&again, at);
        assert!(d.observe_fleet(&again, &first, at).is_empty());
        for i in 35..38 {
            let at = t0 + Duration::minutes(i);
            assert!(d.observe_fleet(&again, &again.evaluate(at), at).is_empty());
        }
        // …а его устранение приходит.
        again.lock().points.insert(
            "msk-001".into(),
            PointState {
                received_at: t0 + Duration::minutes(38),
                heartbeat: hb("msk-001", vec![device()]),
            },
        );
        let mut kinds = Vec::new();
        for i in 38..40 {
            let at = t0 + Duration::minutes(i);
            kinds.extend(
                d.observe_fleet(&again, &again.evaluate(at), at)
                    .into_iter()
                    .map(|a| a.kind),
            );
        }
        assert_eq!(kinds, [AlertKind::Resolved]);

        // Файл без поля «notified» (записан до исправления): исходное состояние — набор
        // проблем, без повторной отправки.
        let mut raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert!(raw.get("notified").is_some());
        if let Some(o) = raw.as_object_mut() {
            o.remove("notified");
        }
        std::fs::write(&path, raw.to_string())?;
        let legacy = state()?;
        legacy.load(&path)?;
        assert!(legacy.notified_snapshot().is_none());
        let mut d = debouncer();
        let at = t0 + Duration::minutes(34);
        let first = d.start(&legacy, at);
        assert!(d.observe_fleet(&legacy, &first, at).is_empty());
        let at = t0 + Duration::minutes(35);
        assert!(d
            .observe_fleet(&legacy, &legacy.evaluate(at), at)
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn concurrent_persist_calls_are_serialized() -> TestResult {
        let dir = temp_dir("concurrent")?;
        let path = dir.join("state.json");
        let st = state()?;
        st.evaluate(Utc::now());
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let st = Arc::clone(&st);
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut errors = Vec::new();
                    for _ in 0..40 {
                        st.dirty.store(true, Ordering::Release);
                        if let Err(e) = st.persist_if_dirty(&path) {
                            errors.push(e);
                        }
                    }
                    errors
                })
            })
            .collect();
        for w in workers {
            let errors = w
                .join()
                .map_err(|_| "поток сохранения завершился аварийно")?;
            assert!(errors.is_empty(), "{errors:?}");
        }
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert_eq!(raw["format"], STATE_FORMAT);
        assert!(!path.with_extension("tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_stops_background_saves_before_final_save() -> TestResult {
        let dir = temp_dir("shutdown")?;
        let path = dir.join("state.json");
        let st = state()?;
        st.evaluate(Utc::now());
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let st = Arc::clone(&st);
                let path = path.clone();
                tokio::spawn(async move {
                    loop {
                        st.dirty.store(true, Ordering::Release);
                        if let Err(e) = st.persist_if_dirty(&path) {
                            tracing::warn!("{e}");
                        }
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        st.dirty.store(true, Ordering::Release);
        stop_and_persist(&st, tasks, &path).await?;
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert_eq!(raw["format"], STATE_FORMAT);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn recent_events_merge_points_in_time_order() -> TestResult {
        let st = state()?;
        let t0 = Utc::now();
        let ev = |point: &str, min: i64| FleetEvent {
            at: t0 + Duration::minutes(min),
            point_id: point.into(),
            kind: EventKind::Problem,
            problem: "paper".into(),
            num_device: None,
            severity: Severity::Warn,
            message: format!("{point}@{min}"),
        };
        {
            let mut s = st.lock();
            s.history.insert(
                "msk-001".into(),
                [1, 4, 5, 9].iter().map(|m| ev("msk-001", *m)).collect(),
            );
            s.history.insert(
                "spb-001".into(),
                [2, 3, 5, 7, 8].iter().map(|m| ev("spb-001", *m)).collect(),
            );
            s.history.insert("empty".into(), VecDeque::new());
        }
        let msgs = |v: Vec<FleetEvent>| v.into_iter().map(|e| e.message).collect::<Vec<_>>();
        assert_eq!(
            msgs(st.recent_events(None, 5)),
            [
                "msk-001@9",
                "spb-001@8",
                "spb-001@7",
                "msk-001@5",
                "spb-001@5"
            ]
        );
        assert_eq!(msgs(st.recent_events(None, 100)).len(), 9);
        assert_eq!(
            msgs(st.recent_events(Some(t0 + Duration::minutes(5)), 100)),
            ["msk-001@9", "spb-001@8", "spb-001@7"]
        );
        assert!(st.recent_events(None, 0).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn new_endpoints_require_admin_and_work() -> TestResult {
        let st = state()?;
        let app = router(Arc::clone(&st));
        let t0 = Utc::now() - Duration::hours(2);
        st.evaluate(t0);
        call(
            &app,
            post(
                Some(TOKEN_A),
                serde_json::to_vec(&hb("msk-001", vec![device()]))?,
            )?,
        )
        .await?;
        st.evaluate(Utc::now());
        for uri in [
            "/api/v1/points/msk-001/history",
            "/api/v1/events",
            "/points/msk-001",
            "/api/v1/points/unknown-1/history",
        ] {
            for auth in [None, Some(format!("Bearer {TOKEN_A}"))] {
                let mut b = Request::get(uri);
                if let Some(a) = &auth {
                    b = b.header(header::AUTHORIZATION, a);
                }
                let (status, text) = call(&app, b.body(Body::empty())?).await?;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} {auth:?}");
                assert!(!text.contains("msk-001"), "без токена данных нет: {uri}");
            }
        }
        let (status, text) = call(&app, admin_get("/api/v1/points/msk-001/history")?).await?;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(v["events"][0]["kind"], "first_seen");
        assert_eq!(v["name"], "Москва <Тверская>");
        let (status, _) = call(&app, admin_get("/api/v1/points/unknown-1/history")?).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, admin_get("/points/unknown-1")?).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, text) = call(&app, admin_get("/api/v1/events")?).await?;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(v["events"].as_array().map(Vec::len), Some(1));
        let future = (Utc::now() + Duration::minutes(1)).format("%Y-%m-%dT%H:%M:%SZ");
        let (_, text) = call(&app, admin_get(&format!("/api/v1/events?since={future}"))?).await?;
        let v: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(v["events"].as_array().map(Vec::len), Some(0));
        for bad in ["/api/v1/events?since=yesterday", "/api/v1/events?limit=abc"] {
            let (status, _) = call(&app, admin_get(bad)?).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (_, text) = call(&app, admin_get("/api/v1/points")?).await?;
        let v: serde_json::Value = serde_json::from_str(&text)?;
        assert!(v["recent_events"].is_array());
        Ok(())
    }

    #[test]
    fn event_blocks_are_escaped() -> TestResult {
        let st = state()?;
        let now = Utc::now();
        let evil = FleetEvent {
            at: now,
            point_id: "msk-001".into(),
            kind: EventKind::Problem,
            problem: "ofd_error".into(),
            num_device: Some(1),
            severity: Severity::Warn,
            message: "Устройство №1: ошибка обмена с ОФД: <script>alert('x')</script>".into(),
        };
        st.lock()
            .history
            .insert("msk-001".into(), VecDeque::from([evil]));
        let html = render_page(&fleet_view(&st, now));
        assert!(html.contains("Последние события"));
        assert!(html.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("<a href=\"/points/msk-001\">"));
        let (view, history) = point_detail(&st, "msk-001", now).ok_or("нет точки")?;
        let page = render_point_page(&view, &history, now);
        assert!(page.contains("История (1)"));
        assert!(page.contains("Москва &lt;Тверская&gt;"));
        assert!(!page.contains("<script>") && !page.contains("<Тверская>"));
        Ok(())
    }

    #[test]
    fn escaping() {
        assert_eq!(
            esc("<a href=\"x\">'&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
    }

    async fn manage_call(
        app: &Router,
        method: &str,
        path: &str,
        data: serde_json::Value,
        status: StatusCode,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let req = Request::builder()
            .method(method)
            .uri(format!("/api/v1/manage/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {ADMIN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(data.to_string()))?;
        let (actual, text) = call(app, req).await?;
        assert_eq!(actual, status, "{path}: {text}");
        Ok(serde_json::from_str(&text)?)
    }

    #[tokio::test]
    async fn management_authorization_and_origin() -> TestResult {
        let app = router(state()?);
        for (auth, origin, status) in [
            (None, None, StatusCode::UNAUTHORIZED),
            (
                Some(ADMIN),
                Some("https://evil.example"),
                StatusCode::FORBIDDEN,
            ),
            (Some(ADMIN), Some("null"), StatusCode::FORBIDDEN),
            (Some(ADMIN), None, StatusCode::FORBIDDEN),
            (
                Some(ADMIN),
                Some("https://fleet.example"),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let mut req =
                Request::put("/api/v1/manage/groups/test").header(header::HOST, "fleet.example");
            if let Some(t) = auth {
                req = req.header(
                    header::AUTHORIZATION,
                    format!(
                        "Basic {}",
                        base64::engine::general_purpose::STANDARD.encode(format!("admin:{t}"))
                    ),
                );
            }
            if let Some(o) = origin {
                req = req.header(header::ORIGIN, o);
            }
            assert_eq!(call(&app, req.body(Body::empty())?).await?.0, status);
        }
        Ok(())
    }

    #[tokio::test]
    async fn manage_persist_rotate_bulk_and_delete() -> TestResult {
        use StatusCode as S;
        let dir = temp_dir("manage")?;
        let path = dir.join("state.json");
        let mut cfg = state()?.config().clone();
        cfg.state_file = path.clone();
        let st = FleetState::new(cfg.clone());
        std::fs::write(&path, r#"{"format":2,"points":{}}"#)?;
        st.load(&path)?;
        let app = router(st.clone());
        let window = json!({"start":"01:00","end":"03:00","days":[1,2]});
        manage_call(
            &app,
            "PUT",
            "groups/north",
            json!({"update_window":window}),
            S::OK,
        )
        .await?;
        manage_call(
            &app,
            "PUT",
            "groups/bad",
            json!({"update_window":{"start":"25:00","end":"03:00"}}),
            S::BAD_REQUEST,
        )
        .await?;
        manage_call(
            &app,
            "PUT",
            "points/new",
            json!({"group":"unknown","generate_token":true}),
            S::NOT_FOUND,
        )
        .await?;
        let reply = manage_call(
            &app,
            "PUT",
            "points/new",
            json!({"name":"<Север>","group":"north","generate_token":true}),
            S::OK,
        )
        .await?;
        let first = reply["token"].as_str().ok_or("нет токена")?;
        let reply = manage_call(&app, "POST", "points/new/rotate-token", json!({}), S::OK).await?;
        let second = reply["token"].as_str().ok_or("нет токена")?;
        assert_ne!(first, second);
        let body = serde_json::to_vec(&hb("new", vec![]))?;
        assert_eq!(
            call(&app, post(Some(first), body.clone())?).await?.0,
            S::UNAUTHORIZED
        );
        let (status, response) = call(&app, post(Some(second), body)?).await?;
        assert_eq!(status, S::OK);
        assert!(response.contains("01:00"));
        manage_call(&app, "DELETE", "groups/north", json!({}), S::CONFLICT).await?;
        manage_call(
            &app,
            "POST",
            "bulk",
            json!({"action":"move_group","point_ids":["new","missing"],"target_group":"msk"}),
            S::NOT_FOUND,
        )
        .await?;
        let reply = manage_call(
            &app,
            "POST",
            "groups/north/bulk",
            json!({"action":"mute","minutes":30}),
            S::OK,
        )
        .await?;
        assert_eq!(reply, json!({"ok":true,"affected":1,"point_ids":["new"]}));
        let reply = manage_call(&app, "GET", "config", json!({}), S::OK)
            .await?
            .to_string();
        assert!(!reply.contains("token") && !reply.contains(second));
        let raw = std::fs::read_to_string(&path)?;
        assert!(!raw.contains(second) && !raw.contains(first) && raw.contains(&sha256_hex(second)));
        let restored = FleetState::new(cfg.clone());
        assert_eq!(restored.load(&path)?, 1);
        assert!(restored.muted("new", Utc::now()));
        restored.register_outbox(&[notify::CHANNEL_EMAIL, notify::CHANNEL_TELEGRAM], 10);
        let mut debouncer = notify::Debouncer::new(notify::DebounceSettings {
            min_severity: Severity::Error,
            confirm_cycles: 1,
            confirm_delay: Duration::zero(),
        });
        let now = Utc::now();
        let problem = Problem {
            kind: "offline",
            severity: Severity::Error,
            num_device: None,
            message: "Нет связи".into(),
        };
        let results = vec![
            ("new".to_string(), vec![problem.clone()]),
            ("spb-001".to_string(), vec![problem]),
        ];
        let alerts = debouncer.observe_fleet(&restored, &results, now);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].point_id, "spb-001");
        for channel in [notify::CHANNEL_EMAIL, notify::CHANNEL_TELEGRAM] {
            assert_eq!(restored.outbox_len(channel), 1);
        }
        let app = router(restored.clone());
        manage_call(
            &app,
            "POST",
            "bulk",
            json!({"action":"mute","group":"north","minutes":0}),
            S::OK,
        )
        .await?;
        assert!(!restored.muted("new", Utc::now()));
        assert!(debouncer
            .observe_fleet(&restored, &results, Utc::now())
            .is_empty());
        for value in [window, json!(null)] {
            manage_call(
                &app,
                "POST",
                "bulk",
                json!({"action":"set_window","point_ids":["new","new"],"update_window":value}),
                S::OK,
            )
            .await?;
            assert_eq!(
                restored
                    .point("new")
                    .and_then(|p| p.update_window)
                    .is_none(),
                value.is_null()
            );
        }
        manage_call(
            &app,
            "POST",
            "bulk",
            json!({"action":"move_group","point_ids":["new"],"target_group":"msk"}),
            S::OK,
        )
        .await?;
        restored.evaluate(Utc::now());
        restored.evaluate(Utc::now() + Duration::days(1));
        assert!(restored.point_history("new").is_some_and(|h| !h.is_empty()));
        manage_call(
            &app,
            "POST",
            "groups/msk/bulk",
            json!({"action":"clear_history"}),
            S::OK,
        )
        .await?;
        assert_eq!(restored.point_history("new").map(|v| v.len()), Some(0));
        manage_call(
            &app,
            "DELETE",
            "groups/msk",
            json!({"detach_points":true}),
            S::OK,
        )
        .await?;
        assert_eq!(restored.point("new").and_then(|p| p.group), None);
        for id in ["new", "msk-001"] {
            manage_call(&app, "DELETE", &format!("points/{id}"), json!({}), S::OK).await?;
        }
        let last = FleetState::new(cfg);
        assert_eq!(last.load(&path)?, 0);
        assert_eq!(last.point_count(), 1);
        assert!(last.point_history("new").is_none());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
