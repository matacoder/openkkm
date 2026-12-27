use crate::acquiring::{classify_financial_codes, host_code_is_decline, FinancialOutcome};
use crate::api::{CommandResponse, ExecuteStatus, ProcessingResult};
use crate::error::{OpenKkmError, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// Минимальное число записей, по которым гарантируется дедупликация IdCommand,
/// даже если `max_command_history` (размер истории для UI) задан меньше.
pub const MIN_DEDUP_RETENTION: usize = 10_000;

/// Жёсткий предел числа незавершённых и требующих сверки команд в журнале. Такие записи
/// не вытесняются никогда; при достижении предела новые команды не принимаются (с ошибкой
/// в журнале сервера), а не вытесняются молча.
pub const MAX_PROTECTED_ENTRIES: usize = 50_000;

/// Наибольшее число псевдонимов одной исходной команды. Псевдонимы не вытесняются (только
/// вместе с исходной командой): сверх предела новый псевдоним отклоняется.
pub const MAX_ALIASES_PER_COMMAND: usize = 32;

/// Всего псевдонимов в журнале — не больше этого множителя от числа хранимых команд;
/// сверх предела новый псевдоним отклоняется.
pub const ALIAS_RETENTION_FACTOR: usize = 10;

/// Текст для команды, прерванной перезапуском после одобрения оплаты банком.
pub const APPROVED_NOT_FISCALIZED: &str =
    "оплата одобрена банком, чек не пробит (пробитие не подтверждено) — \
требуется сверка с ККТ и терминалом, при отсутствии чека — аварийная отмена оплаты";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandRecord {
    pub id_command: String,
    pub status: ExecuteStatus,
    pub updated_at: DateTime<Utc>,
    pub response: CommandResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CommandStage {
    AcquiringApproved(serde_json::Value),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdempotencyEntry {
    #[serde(flatten)]
    pub record: CommandRecord,
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// Версия алгоритма отпечатка ([`FINGERPRINT_VERSION`]). У записей прежних версий поля
    /// нет — для них действует 1 (хешировался весь запрос целиком).
    #[serde(default = "legacy_fingerprint_version")]
    pub fingerprint_version: u32,
    #[serde(default)]
    pub stage: Option<CommandStage>,
    #[serde(default)]
    target: Option<(String, u32)>,
    /// IdCommand сгенерирован сервером (запрос пришёл без IdCommand). По такой записи
    /// после перезапуска восстанавливается связь «отпечаток → IdCommand».
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_id: bool,
    /// Псевдоним: IdCommand повтора, распознанного как повтор этой команды (запрос без
    /// IdCommand, которому расширение или сервер присвоили новый идентификатор). Запись
    /// псевдонима хранит лишь ссылку (без снимка ответа); по IdCommand псевдонима возвращается
    /// актуальная запись исходной команды. Псевдоним не занимает место в лимите журнала
    /// и удаляется вместе с исходной записью.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_of: Option<String>,
    /// Время регистрации команды (у записей прежних версий отсутствует).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    /// Для псевдонима — время регистрации исходной команды (`created_at`); отпечаток
    /// исходной команды хранится в `fingerprint`. По ним псевдоним сверяется с записью,
    /// на которую ссылается: запись с тем же IdCommand, но другой операции, по псевдониму
    /// не возвращается.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_created_at: Option<DateTime<Utc>>,
    /// Порядковый номер записи в журнале: растёт при каждой записи и задаёт порядок
    /// истории и вытеснения. Системные часы порядок не определяют — после перевода часов
    /// назад новая команда не становится «самой старой». У строк прежних версий поля нет:
    /// номер присваивается при чтении журнала в порядке строк.
    #[serde(default)]
    seq: u64,
}

impl IdempotencyEntry {
    /// Записи, которые нельзя вытеснять: незавершённые и требующие сверки.
    fn protected(&self) -> bool {
        let r = &self.record;
        matches!(r.status, ExecuteStatus::Run | ExecuteStatus::NotRun)
            || r.response.indeterminate
            || r.response.requires_reconciliation
    }

    /// Псевдоним ссылается именно на эту запись исходной команды: тот же отпечаток и то же
    /// время регистрации (запись с тем же IdCommand, созданная позже, — другая операция).
    fn alias_matches(&self, original: &IdempotencyEntry) -> bool {
        original.alias_of.is_none()
            && self.alias_of.as_deref() == Some(original.record.id_command.as_str())
            && self.fingerprint == original.fingerprint
            && self.original_created_at == original.created_at
    }
}

/// Текущая версия алгоритма [`command_fingerprint`]:
/// 1 — хешировался весь запрос (выпущенные версии сервера); 3 — без транспортных полей и
/// `null` верхнего уровня, с адресом устройства так, как его передал клиент
/// (`NumDevice`/`IdDevice`/`InnKkm`/`KktNumber`), а не с разрешённым слотом: перенос
/// устройства в другой слот не меняет отпечаток идентичного повтора. Версия 2 не выпускалась.
pub const FINGERPRINT_VERSION: u32 = 3;

fn legacy_fingerprint_version() -> u32 {
    1
}

/// Поля запроса, не влияющие на фискальный документ или оплату: идентификатор команды,
/// параметры ожидания/тайм-аута и способ вызова. Адрес устройства в запросе
/// (`NumDevice`, `IdDevice`, `InnKkm`, `KktNumber`) входит в отпечаток как есть.
pub const FINGERPRINT_IGNORED_FIELDS: &[&str] = &[
    "IdCommand",
    "Timeout",
    "WaitTimeout",
    "RunAsAddIn",
    "UnitPassword",
];

/// Отпечаток запроса текущей версии ([`FINGERPRINT_VERSION`]). Сервер передаёт SHA-256
/// из ring. Сортируются также вложенные объекты JSON. Транспортные поля
/// ([`FINGERPRINT_IGNORED_FIELDS`]) и `null` верхнего уровня исключаются, чтобы повтор
/// того же чека с другим ожиданием не считался конфликтом. Адрес устройства берётся из
/// запроса, а не из разрешённого слота.
pub fn command_fingerprint(
    body: &serde_json::Value,
    sha256: impl FnOnce(&[u8]) -> [u8; 32],
) -> Result<String> {
    use base64::Engine;
    let mut canonical = body.clone();
    if let Some(obj) = canonical.as_object_mut() {
        obj.retain(|k, v| !v.is_null() && !FINGERPRINT_IGNORED_FIELDS.contains(&k.as_str()));
    }
    canonical.sort_all_objects();
    let bytes = serde_json::to_vec(&canonical)
        .map_err(|e| OpenKkmError::InvalidRequest(format!("Ошибка сериализации команды: {e}")))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(sha256(&bytes)))
}

/// Отпечаток по алгоритму версии 1 (весь запрос целиком, включая транспортные поля) —
/// для сверки повтора с записями журнала, сделанными прежней версией сервера.
pub fn command_fingerprint_v1(
    body: &serde_json::Value,
    device: u32,
    sha256: impl FnOnce(&[u8]) -> [u8; 32],
) -> Result<String> {
    use base64::Engine;
    let mut canonical = body.clone();
    canonical.sort_all_objects();
    let bytes = serde_json::to_vec(&(device, canonical))
        .map_err(|e| OpenKkmError::InvalidRequest(format!("Ошибка сериализации команды: {e}")))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(sha256(&bytes)))
}

/// Сколько запись прежней версии отпечатка без сравнимых реквизитов принимается как
/// повтор (по времени её последнего изменения). Повтор после обновления сервера приходит
/// сразу; старый IdCommand, использованный позже для новой операции, — конфликт.
pub const LEGACY_REPLAY_WINDOW: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// Ключевые реквизиты запроса (в копейках) для сверки с записью прежней версии отпечатка,
/// где хранились только команда, устройство и ответ.
#[derive(Debug, Clone, Default)]
pub struct LegacyKey {
    /// Отпечаток запроса по алгоритму версии 1 ([`command_fingerprint_v1`]).
    pub fingerprint_v1: Option<String>,

    /// Итог безналичной оплаты чека (ElectronicPayment + CashLessType1..3 + DigitalRuble), сравнивается
    /// с `ElectronicPayment` сохранённого ответа.
    pub electronic_total: Option<i64>,
    /// Оплата картой в составе чека (ElectronicPayment), сравнивается с суммой
    /// `RezultProcessing.Amount` сохранённого ответа.
    pub card_amount: Option<i64>,
    /// Сумма операции эквайринга (`Amount`), сравнивается с `Amount` сохранённого ответа.
    pub amount: Option<i64>,
    /// Наличные (`Cash`).
    pub cash: Option<i64>,
    /// Предоплата/аванс (`AdvancePayment`).
    pub advance_payment: Option<i64>,
    /// Постоплата/кредит (`Credit`).
    pub credit: Option<i64>,
    /// Встречное предоставление (`CashProvision`).
    pub cash_provision: Option<i64>,
    /// Итог чека — сумма всех видов оплаты; сравнивается с суммой сохранённого чека.
    pub receipt_total: Option<i64>,
    /// Тип чека (`TypeCheck`), сравнивается с типом сохранённого чека.
    pub type_check: Option<i32>,
}

/// Признак: сохранённая сумма не переводится в копейки (повреждена) — сверка невозможна.
const BAD_STORED_AMOUNT: i64 = i64::MIN;

impl LegacyKey {
    /// Реквизиты для сверки, извлечённые из запроса. Сумма, которую нельзя перевести в
    /// копейки (отрицательная, NaN), остаётся пустой и при сверке чека даёт конфликт.
    pub fn from_request(req: &crate::api::CommandRequest, fingerprint_v1: Option<String>) -> Self {
        let to_k = |v: Option<f64>| v.and_then(crate::money::to_kopecks);
        let sum = |values: &[Option<f64>]| -> Option<i64> {
            values.iter().flatten().try_fold(0i64, |acc, &v| {
                acc.checked_add(crate::money::to_kopecks(v)?)
            })
        };
        let check = req.command == "RegisterCheck";
        let only_check = |v: Option<i64>| v.filter(|_| check);
        Self {
            fingerprint_v1,

            electronic_total: only_check(sum(&[
                req.electronic_payment,
                req.cash_less_type1,
                req.cash_less_type2,
                req.cash_less_type3,
                req.digital_ruble,
            ])),
            card_amount: only_check(
                to_k(req.electronic_payment).filter(|_| req.pay_by_processing.unwrap_or(false)),
            ),
            amount: to_k(req.amount),
            cash: only_check(to_k(req.cash)),
            advance_payment: only_check(to_k(req.advance_payment)),
            credit: only_check(to_k(req.credit)),
            cash_provision: only_check(to_k(req.cash_provision)),
            receipt_total: only_check(sum(&[
                req.cash,
                req.electronic_payment,
                req.advance_payment,
                req.credit,
                req.cash_provision,
                req.cash_less_type1,
                req.cash_less_type2,
                req.cash_less_type3,
                req.digital_ruble,
            ])),
            type_check: req.type_check.filter(|_| check),
        }
    }

    /// Реквизиты сохранённого ответа, отличающиеся от запроса.
    ///
    /// Для чека (`receipt`) сверяются все суммы и тип чека, а отсутствие суммы с любой
    /// стороны считается нулём: сумма запроса, которую сохранённый ответ не подтверждает, —
    /// конфликт. Чек без единой сохранённой суммы сверить нельзя — тоже конфликт.
    /// Для прочих команд реквизит запроса (сумма), которого нет в сохранённом ответе, сверить
    /// нельзя — конфликт (выпущенная версия не сохраняла `Amount` внесения/выплаты наличных).
    fn mismatch(&self, response: &CommandResponse, receipt: bool) -> Option<&'static str> {
        let differs = |stored: Option<i64>, requested: Option<i64>| match stored {
            Some(BAD_STORED_AMOUNT) => true,
            Some(s) => requested.unwrap_or(0) != s,
            None if receipt => requested.unwrap_or(0) != 0,
            None => requested.is_some(),
        };
        let k = |v: f64| crate::money::to_kopecks(v).unwrap_or(BAD_STORED_AMOUNT);
        let check = response.check.as_ref();
        let pick = |top: Option<f64>, from_check: fn(&crate::api::StoredCheck) -> f64| {
            top.or_else(|| check.map(from_check)).map(k)
        };
        let card = response
            .rezult_processing
            .as_ref()
            .map(|p| p.amount)
            .filter(|a| *a > 0.0)
            .map(k);
        let electronic = pick(response.electronic_payment, |c| c.electronic_payment);
        let cash = pick(response.cash, |c| c.cash);
        let advance = pick(response.advance_payment, |c| c.advance_payment);
        let credit = pick(response.credit, |c| c.credit);
        let provision = pick(response.cash_provision, |c| c.cash_provision);
        let total = check.map(|c| k(c.amount));
        if receipt
            && [electronic, cash, advance, credit, provision, card, total]
                .iter()
                .all(Option::is_none)
        {
            return Some("в сохранённом ответе чека нет ни одной суммы");
        }
        let mut fields = vec![
            ("ElectronicPayment", electronic, self.electronic_total),
            ("сумма оплаты картой", card, self.card_amount),
            ("Amount", response.amount.map(k), self.amount),
        ];
        if receipt {
            fields.extend([
                ("Cash", cash, self.cash),
                ("AdvancePayment", advance, self.advance_payment),
                ("Credit", credit, self.credit),
                ("CashProvision", provision, self.cash_provision),
            ]);
            // Итог сверяется, только если чек сохранён: каждый вид оплаты сверен выше.
            if total.is_some() {
                fields.push(("итог чека", total, self.receipt_total));
            }
        }
        if let Some((field, ..)) = fields.into_iter().find(|(_, s, r)| differs(*s, *r)) {
            return Some(field);
        }
        if !receipt {
            return None;
        }
        let requested = self.type_check.unwrap_or(0);
        match check {
            Some(c) => (requested != c.type_check).then_some("TypeCheck"),
            // Чека в ответе нет (обычный ответ ККТ): тип чека не подтверждается. Признак
            // расчёта из QR-кода (тег 1054) не отличает обычный приход от чека коррекции
            // прихода (TypeCheck 2) — по нему старый IdCommand чека коррекции получил бы
            // результат обычной продажи. Такая запись принимается только при точном
            // совпадении отпечатка версии 1 (проверяется до сверки реквизитов).
            None => Some("TypeCheck (чек в сохранённом ответе отсутствует)"),
        }
    }
}

/// Параметры регистрации команды в журнале.
#[derive(Debug, Clone, Default)]
pub struct BeginOptions {
    /// Отпечаток запроса текущей версии ([`command_fingerprint`]).
    pub fingerprint: Option<String>,
    /// IdCommand сгенерирован сервером (запрос без IdCommand).
    pub auto_id: bool,
    /// Реквизиты для сверки с записями прежней версии отпечатка.
    pub legacy: LegacyKey,
}

/// Запись команды без IdCommand для восстановления защиты от повтора после перезапуска.
#[derive(Debug, Clone)]
pub struct AutoIdRecord {
    pub fingerprint: String,
    pub record: CommandRecord,
}

struct Slot {
    /// Порядковый номер последнего изменения записи (порядок истории команд).
    at: u64,
    /// Порядковый номер последнего обращения: изменение записи или регистрация её
    /// псевдонима (порядок вытеснения).
    used_at: u64,
    bytes: Vec<u8>,
    alias_of: Option<String>,
}

#[derive(Default)]
struct Index {
    // Только последняя строка на команду (исходные команды и псевдонимы).
    entries: HashMap<String, Slot>,
    /// Исходные команды в порядке обращения; псевдонимы место в лимите не занимают.
    order: BTreeSet<(u64, String)>,
    /// Завершённые (не защищённые) исходные команды в порядке вытеснения: только они
    /// учитываются в лимите `retention`. Незавершённые и требующие сверки записи в лимите
    /// не учитываются и не вытесняют завершённые внутри окна дедупликации.
    evictable: BTreeSet<(u64, String)>,
    /// История команд для UI — только исходные команды.
    recent: BTreeSet<(u64, String)>,
    /// Псевдонимы каждой исходной команды: удаляются вместе с ней.
    aliases: HashMap<String, BTreeSet<String>>,
    /// Все псевдонимы в порядке регистрации (для общего лимита псевдонимов).
    alias_order: BTreeSet<(u64, String)>,
    lines: usize,
    /// Наибольший порядковый номер записи в журнале ([`IdempotencyEntry::seq`]).
    last_seq: u64,
}

fn storage(err: impl std::fmt::Display) -> OpenKkmError {
    OpenKkmError::Storage(format!("Ошибка журнала команд: {err}"))
}

impl Index {
    fn insert(
        &mut self,
        entry: &IdempotencyEntry,
        bytes: Vec<u8>,
        recent_limit: usize,
        retention: usize,
    ) {
        let id = entry.record.id_command.clone();
        let seq = entry.seq;
        self.last_seq = self.last_seq.max(seq);
        if let Some(target) = &entry.alias_of {
            self.insert_alias(&id, target, seq, bytes);
            return;
        }
        let old = self.detach(&id);
        let used_at = old.as_ref().map_or(seq, |o| o.used_at.max(seq));
        let protected = entry.protected();
        self.entries.insert(
            id.clone(),
            Slot {
                at: seq,
                used_at,
                bytes,
                alias_of: None,
            },
        );
        self.recent.insert((seq, id.clone()));
        self.order.insert((used_at, id.clone()));
        if !protected {
            self.evictable.insert((used_at, id.clone()));
        }
        while self.recent.len() > recent_limit {
            self.recent.pop_first();
        }
        self.lines += 1;
        self.evict(retention, &id);
    }

    /// Псевдоним регистрируется, только пока в журнале есть исходная команда (и не
    /// заменяет её запись); регистрация продлевает срок хранения исходной команды.
    /// Псевдоним удаляется только вместе с исходной командой — пока она в журнале, повтор
    /// с IdCommand псевдонима не может стать новой операцией. Лимиты числа псевдонимов
    /// проверяются при регистрации ([`Index::alias_limit_error`]).
    fn insert_alias(&mut self, id: &str, target: &str, at: u64, bytes: Vec<u8>) {
        let target_alive = self
            .entries
            .get(target)
            .is_some_and(|s| s.alias_of.is_none());
        let id_is_original = self.entries.get(id).is_some_and(|s| s.alias_of.is_none());
        if !target_alive || id_is_original || id == target {
            tracing::debug!(
                id_command = id,
                target,
                "Псевдоним без исходной команды в журнале не регистрируется"
            );
            return;
        }
        self.detach(id);
        self.touch(target, at);
        self.aliases
            .entry(target.to_owned())
            .or_default()
            .insert(id.to_owned());
        self.entries.insert(
            id.to_owned(),
            Slot {
                at,
                used_at: at,
                bytes,
                alias_of: Some(target.to_owned()),
            },
        );
        self.alias_order.insert((at, id.to_owned()));
        self.lines += 1;
    }

    /// Можно ли зарегистрировать ещё один псевдоним команды `target`: псевдонимы не
    /// вытесняются никогда (вытесненный псевдоним, уже выданный клиенту, стал бы при повторе
    /// новой командой — повторной оплатой), поэтому сверх лимитов новый псевдоним отклоняется.
    fn alias_limit_error(&self, alias: &str, target: &str, retention: usize) -> Option<String> {
        let per_command = self.aliases.get(target).map_or(0, BTreeSet::len);
        if per_command >= MAX_ALIASES_PER_COMMAND {
            return Some(format!(
                "у команды IdCommand={target} уже {per_command} псевдонимов (предел \
                 {MAX_ALIASES_PER_COMMAND}): IdCommand повтора {alias} не зарегистрирован. \
                 Повтор не выполнялся; запрашивайте результат по IdCommand={target}"
            ));
        }
        let total_limit = retention.saturating_mul(ALIAS_RETENTION_FACTOR);
        if self.alias_order.len() >= total_limit {
            return Some(format!(
                "в журнале команд уже {} псевдонимов (предел {total_limit}): IdCommand повтора \
                 {alias} не зарегистрирован. Повтор не выполнялся; запрашивайте результат по \
                 IdCommand={target}",
                self.alias_order.len()
            ));
        }
        None
    }

    /// Отмечает обращение к исходной команде: она вытесняется не раньше, чем через
    /// `retention` более поздних команд после этого обращения.
    fn touch(&mut self, id: &str, at: u64) {
        let Some(slot) = self.entries.get_mut(id) else {
            return;
        };
        if slot.alias_of.is_some() || slot.used_at >= at {
            return;
        }
        self.order.remove(&(slot.used_at, id.to_owned()));
        if self.evictable.remove(&(slot.used_at, id.to_owned())) {
            self.evictable.insert((at, id.to_owned()));
        }
        slot.used_at = at;
        self.order.insert((at, id.to_owned()));
    }

    /// Порядковый номер для следующей записи журнала.
    fn next_seq(&self) -> u64 {
        self.last_seq.saturating_add(1)
    }

    /// Число защищённых от вытеснения исходных команд (незавершённых и требующих сверки).
    fn protected_count(&self) -> usize {
        self.order.len().saturating_sub(self.evictable.len())
    }

    /// Убирает запись из индекса, не трогая её псевдонимы (запись будет заменена).
    fn detach(&mut self, id: &str) -> Option<Slot> {
        let slot = self.entries.remove(id)?;
        match &slot.alias_of {
            Some(target) => {
                self.alias_order.remove(&(slot.at, id.to_owned()));
                if let Some(set) = self.aliases.get_mut(target) {
                    set.remove(id);
                    if set.is_empty() {
                        self.aliases.remove(target);
                    }
                }
            }
            None => {
                self.order.remove(&(slot.used_at, id.to_owned()));
                self.evictable.remove(&(slot.used_at, id.to_owned()));
                self.recent.remove(&(slot.at, id.to_owned()));
            }
        }
        Some(slot)
    }

    /// Удаляет исходную команду вместе со всеми её псевдонимами.
    fn remove(&mut self, id: &str) {
        self.detach(id);
        for alias in self.aliases.remove(id).unwrap_or_default() {
            if let Some(slot) = self.entries.remove(&alias) {
                self.alias_order.remove(&(slot.at, alias));
            }
        }
    }

    /// Вытесняет самые старые (по последнему обращению) завершённые команды сверх
    /// `retention` завершённых вместе с их псевдонимами: последние `retention` завершённых
    /// команд хранятся всегда, сколько бы ни было незавершённых. Незавершённые и требующие
    /// сверки записи не удаляются никогда и в лимите не учитываются.
    fn evict(&mut self, retention: usize, keep: &str) {
        while self.evictable.len() > retention {
            let victim = self
                .evictable
                .iter()
                .find(|(_, id)| id != keep)
                .map(|(_, id)| id.clone());
            let Some(id) = victim else { break };
            self.remove(&id);
        }
    }

    /// Строки для сжатого журнала: исходные команды в порядке обращения, затем
    /// псевдонимы — при чтении журнала исходная команда всегда раньше своих псевдонимов.
    fn snapshot(&self) -> Vec<Vec<u8>> {
        let originals = self.order.iter().filter_map(|(_, id)| self.entries.get(id));
        let aliases = self.entries.values().filter(|s| s.alias_of.is_some());
        originals.chain(aliases).map(|s| s.bytes.clone()).collect()
    }

    fn lookup(&self, id: &str) -> Result<Option<IdempotencyEntry>> {
        self.entries
            .get(id)
            .map(|slot| serde_json::from_slice(&slot.bytes).map_err(storage))
            .transpose()
    }
}

/// Повтор IdCommand, записанного прежней версией отпечатка (версия 1: хешировался весь
/// запрос вместе с тайм-аутами, поэтому отпечатки несравнимы). Принимается, если:
/// совпал отпечаток версии 1 (тот же запрос байт в байт), либо сохранённые в ответе
/// реквизиты (суммы) совпадают с запросом и запись моложе [`LEGACY_REPLAY_WINDOW`].
/// Чек без сохранённого `Check` (тип чека не подтверждается) принимается только по
/// совпадению отпечатка версии 1. Иначе — конфликт: старый IdCommand, повторно использованный для новой операции,
/// не должен получить чужой успешный результат (продажа осталась бы без чека).
fn legacy_replay_accepted(old: &IdempotencyEntry, legacy: &LegacyKey, command: &str) -> bool {
    let id = &old.record.id_command;
    if legacy.fingerprint_v1.is_some() && old.fingerprint == legacy.fingerprint_v1 {
        return true;
    }
    // Упрощённая сверка (по сохранённым суммам) — только для команд, у которых суммы
    // запроса надёжно сохранены в ответе. У служебных команд (OnOffUnut, смена, ящик,
    // печать) сверять нечего: разные запросы с одним IdCommand неотличимы.
    if !legacy_amount_replay_command(command) {
        tracing::warn!(id_command = %id, command, "Повтор IdCommand прежней версии журнала без совпадения отпечатка для команды без сверяемых реквизитов — конфликт");
        return false;
    }
    // Возврат, отмена, подтверждение и чек не прихода ссылаются на исходную операцию
    // (RRNCode/UniversalID, исходный чек), которая по сохранённым суммам не сверяется:
    // второй возврат на ту же сумму по другому платежу получил бы результат первого.
    if references_original_operation(command)
        || (command == "RegisterCheck" && legacy.type_check.unwrap_or(0) != 0)
    {
        tracing::warn!(id_command = %id, command, "Повтор IdCommand прежней версии журнала для операции по исходной операции без совпадения отпечатка — конфликт");
        return false;
    }
    if let Some(field) = legacy.mismatch(&old.record.response, command == "RegisterCheck") {
        tracing::warn!(id_command = %id, field, "Повтор IdCommand прежней версии журнала с другими реквизитами — конфликт");
        return false;
    }
    let age = Utc::now().signed_duration_since(old.record.updated_at);
    let fresh = age <= LEGACY_REPLAY_WINDOW;
    if !fresh {
        tracing::warn!(id_command = %id, "Повтор IdCommand прежней версии журнала старше окна сверки — конфликт");
    }
    fresh
}

/// Белый список упрощённой сверки записей прежней версии журнала: суммы запроса этих
/// команд сохранялись в ответе (`Amount` оплаты по карте, суммы и тип чека прихода) и
/// сверяются [`LegacyKey::mismatch`]. Остальные команды — только точный отпечаток v1.
fn legacy_amount_replay_command(command: &str) -> bool {
    matches!(
        command,
        "RegisterCheck" | "PayByPaymentCard" | "AuthorisationByPaymentCard"
    )
}

/// Команды, выполняемые по ранее проведённой операции (возврат, отмена, подтверждение):
/// их реквизиты (RRNCode, UniversalID) в записях прежней версии журнала не сверяются.
fn references_original_operation(command: &str) -> bool {
    matches!(
        command,
        "ReturnPaymentByPaymentCard"
            | "CancelPaymentByPaymentCard"
            | "AuthConfirmationByPaymentCard"
            | "CancelAuthorisationByPaymentCard"
            | "EmergencyReversal"
    ) || command.starts_with("Return")
        || command.starts_with("Cancel")
        || command.starts_with("AuthConfirmation")
}

/// Данные одобренной оплаты переносятся в ответ, чтобы GetRezult вернул RRN/UniversalID.
fn attach_processing(response: &mut CommandResponse, stage: &CommandStage) {
    let CommandStage::AcquiringApproved(value) = stage;
    let Ok(proc_res) = serde_json::from_value::<ProcessingResult>(value.clone()) else {
        return;
    };
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_owned());
    response.universal_id = non_empty(&proc_res.universal_id);
    response.rrn_code = non_empty(&proc_res.rrn_code);
    response.authorization_code = non_empty(&proc_res.authorization_code);
    response.card_number = non_empty(&proc_res.card_number);
    response.terminal_id = non_empty(&proc_res.terminal_id);
    response.rezult_processing = Some(Box::new(proc_res));
}

/// Ответ в записи псевдонима: снимок ответа исходной команды не хранится (по псевдониму
/// всегда возвращается запись исходной команды), только IdCommand псевдонима.
fn alias_response(alias: &str) -> CommandResponse {
    CommandResponse {
        id_command: alias.into(),
        ..Default::default()
    }
}

/// Восстановление незавершённой после перезапуска команды: исход неизвестен. У псевдонима
/// прежней версии журнала отбрасывается сохранённый снимок ответа.
fn recover_interrupted(entry: &mut IdempotencyEntry) {
    if entry.alias_of.is_some() {
        entry.record.response = alias_response(&entry.record.id_command);
        return;
    }
    if money_charged_without_success(entry) {
        recover_charged_without_check(entry);
        return;
    }
    if legacy_unknown_outcome(entry) {
        recover_legacy_unknown(entry);
        return;
    }
    let rec = &mut entry.record;
    if !matches!(rec.status, ExecuteStatus::Run | ExecuteStatus::NotRun) {
        return;
    }
    // Уже сохранённый «исход неизвестен» — не прерванная команда: его причина и поля
    // (номер ФД для сверки, реквизиты оплаты) сохраняются как есть.
    if rec.response.is_indeterminate() {
        return;
    }
    let reason = match &entry.stage {
        Some(stage) => {
            attach_processing(&mut rec.response, stage);
            APPROVED_NOT_FISCALIZED
        }
        None => "выполнение прервано перезапуском сервера",
    };
    rec.response
        .mark_indeterminate(OpenKkmError::Indeterminate(reason.into()).to_string());
    rec.status = rec.response.status;
}

/// Завершённая без успеха запись, по которой деньги, возможно, списаны: этап «оплата
/// одобрена» (выпущенные версии сохраняли одобренную оплату с неудачной фискализацией как
/// `Status=Error` с этим этапом) либо — у записи прежней версии журнала — данные одобрения
/// (RRN, код авторизации) в сохранённом ответе. Такую запись нельзя отдавать как «ошибка»:
/// учётная система повторила бы оплату с новым IdCommand (второе списание).
fn money_charged_without_success(entry: &IdempotencyEntry) -> bool {
    let rec = &entry.record;
    let r = &rec.response;
    if matches!(
        rec.status,
        ExecuteStatus::Ok | ExecuteStatus::AlreadyDone | ExecuteStatus::Run | ExecuteStatus::NotRun
    ) || r.is_indeterminate()
    {
        return false;
    }
    if entry.stage.is_some() {
        return true;
    }
    if entry.fingerprint_version == FINGERPRINT_VERSION {
        return false;
    }
    let filled = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    filled(&r.rrn_code)
        || filled(&r.authorization_code)
        || r.rezult_processing.as_ref().is_some_and(|p| {
            p.status == ExecuteStatus::Ok
                || !p.rrn_code.trim().is_empty()
                || !p.authorization_code.trim().is_empty()
        })
}

/// Команды, не меняющие состояние ККТ/терминала: их ошибка в записи прежней версии
/// журнала остаётся ошибкой.
fn legacy_read_only_command(command: &str) -> bool {
    matches!(
        command,
        "DeviceTest"
            | "GetDataKKT"
            | "GetLineLength"
            | "GetCounters"
            | "GetDataCheck"
            | "TransactionDetails"
            | "GetWeight"
            | "GetDataWeight"
            | "ReadBarcode"
            | "GetBarcode"
            | "GetRezult"
            | "List"
    )
}

/// Фискальные и денежные команды ККТ выпущенных версий, включая составные, ответ которых
/// сервер сохранял под именем составной команды: повтор после неизвестного исхода даёт
/// второй фискальный документ (чек, внесение, выплату, открытие/закрытие смены,
/// регистрацию). `CloseShiftWithSettlement` — закрытие смены на ККТ и сверка итогов на
/// терминале, в журнале — ответ закрытия смены.
const LEGACY_FISCAL_COMMANDS: &[&str] = &[
    "RegisterCheck",
    "DepositingCash",
    "PaymentCash",
    "OpenShift",
    "CloseShift",
    "CloseShiftWithSettlement",
    "KkmRegOfd",
];

fn legacy_fiscal_command(command: &str) -> bool {
    LEGACY_FISCAL_COMMANDS.contains(&command)
}

/// Хвост, который `CloseShiftWithSettlement` выпущенных версий добавлял к ошибке закрытия
/// смены при неудачной сверке итогов на терминале. Сбой обмена в сверке не делает исход
/// закрытия смены неизвестным (повтор сверки безопасен), поэтому хвост не учитывается.
const LEGACY_SETTLEMENT_ERROR_SUFFIX: &str = " | Ошибка сверки итогов на терминале:";

/// Текст ошибки, по которому определяется исход фискальной части команды.
fn legacy_fiscal_part<'a>(command: &str, text: &'a str) -> &'a str {
    if command == "CloseShiftWithSettlement" {
        text.split_once(LEGACY_SETTLEMENT_ERROR_SUFFIX)
            .map_or(text, |(kkt, _)| kkt)
    } else {
        text
    }
}

/// Ошибки выпущенных версий, после которых исход отправленной устройству команды не
/// известен: `Transport` (в том числе ввод-вывод порта и разрыв соединения), `Protocol`
/// (ошибка LRC/CRC, неожиданный кадр), `Timeout`, `Internal` (сбой задачи драйвера),
/// `Storage`. Ищутся в любом месте текста: ошибка могла быть обёрнута префиксом.
const LEGACY_EXCHANGE_FAILURE_MARKERS: &[&str] = &[
    "Ошибка транспорта (",
    "Ошибка протокола (",
    "Тайм-аут операции (",
    "Внутренняя ошибка:",
    "Ошибка хранения данных:",
];

fn legacy_exchange_failure(text: &str) -> bool {
    LEGACY_EXCHANGE_FAILURE_MARKERS
        .iter()
        .any(|m| text.contains(m))
}

/// Денежные операции на банковском терминале.
const LEGACY_CARD_MONEY_COMMANDS: &[&str] = &[
    "PayByPaymentCard",
    "ReturnPaymentByPaymentCard",
    "CancelPaymentByPaymentCard",
    "AuthorisationByPaymentCard",
    "AuthConfirmationByPaymentCard",
    "CancelAuthorisationByPaymentCard",
    "EmergencyReversal",
];

fn legacy_card_money_command(command: &str) -> bool {
    LEGACY_CARD_MONEY_COMMANDS.contains(&command)
}

/// Признаки неизвестного исхода в текстах выпущенных версий (до 0.6.12 включительно), где
/// он сохранялся как `Status=2` без отдельного признака: ошибка `Indeterminate`
/// («Исход операции неизвестен, проверьте состояние устройства: …», в том числе обёрнутые
/// тайм-аут и сбой транспорта), «Исход операции неизвестен, требуется сверка: устройство
/// не вернуло ответ», «…требуется сверка…» (сбой записи журнала, расхождение суммы
/// одобрения, тайм-аут подтверждения INPAS), «Не повторяйте операцию/оплату до сверки».
const LEGACY_UNKNOWN_MARKERS: &[&str] = &[
    "исход операции неизвестен",
    "неизвестен",
    "требуется сверка",
    "до сверки",
    "не повторяйте",
    "фискализация не подтверждена",
];

/// Ошибки, при которых операция заведомо не начиналась (отклонены до обращения к
/// устройству).
const LEGACY_NOT_STARTED_PREFIXES: &[&str] = &[
    "Некорректные параметры команды:",
    "Команда не поддерживается устройством:",
    "Конфликт IdCommand:",
    "Устройство не найдено:",
];

fn has_legacy_unknown_marker(text: &str) -> bool {
    let lower = text.to_lowercase();
    LEGACY_UNKNOWN_MARKERS.iter().any(|m| lower.contains(m))
}

fn legacy_not_started(text: &str) -> bool {
    let text = text
        .trim()
        .trim_start_matches("Эквайринг перед печатью чека:")
        .trim_start();
    LEGACY_NOT_STARTED_PREFIXES
        .iter()
        .any(|p| text.starts_with(p))
}

/// Статус и код хоста из текста ошибки драйвера INPAS выпущенных версий:
/// «INPAS отказ (код H/S)», «Ошибка проведения транзакции: S - … (host=H)»,
/// «INPAS операция отклонена (status=S, host=H)». Формат не распознан — `None`.
fn legacy_inpas_codes(text: &str) -> Vec<Option<(String, String)>> {
    let tails = |marker: &str| -> Vec<&str> {
        text.match_indices(marker)
            .map(|(i, m)| &text[i + m.len()..])
            .collect()
    };
    let pair = |s: &str, h: &str| Some((s.trim().to_owned(), h.trim().to_owned()));
    let mut found = Vec::new();
    for rest in tails("INPAS отказ (код ") {
        found.push(
            rest.split_once(')')
                .and_then(|(codes, _)| codes.split_once('/'))
                .and_then(|(h, s)| pair(s, h)),
        );
    }
    for rest in tails("Ошибка проведения транзакции: ") {
        found.push(rest.split_once(" - ").and_then(|(s, tail)| {
            tail.split_once("(host=")
                .and_then(|(_, h)| h.split_once(')'))
                .and_then(|(h, _)| pair(s, h))
        }));
    }
    for rest in tails("INPAS операция отклонена (status=") {
        found.push(
            rest.split_once(')')
                .and_then(|(codes, _)| codes.split_once(", host="))
                .and_then(|(s, h)| pair(s, h)),
        );
    }
    found
}

/// Однозначный отказ банка в тексте ошибки драйвера INPAS выпущенных версий: каждая
/// найденная пара «статус (39) / код хоста (15)» — согласованный отказ по правилам
/// драйвера ([`classify_financial_codes`]), и код хоста отказа присутствует. Противоречивая
/// пара (39=1 и 15=51, 39=16 и 15=00), неизвестный или пустой статус, отсутствие кода хоста
/// или нераспознанный формат — исход не подтверждён.
fn legacy_bank_declined(text: &str) -> bool {
    let found = legacy_inpas_codes(text);
    !found.is_empty()
        && found.iter().all(|codes| {
            codes.as_ref().is_some_and(|(status, host)| {
                host_code_is_decline(host)
                    && classify_financial_codes(Some(status), Some(host), None)
                        == FinancialOutcome::Declined
            })
        })
}

/// Запись прежней версии журнала (`fingerprint_version` 1) с `Status=2` по денежной или
/// фискальной команде, исход которой не определён: текст содержит признак неизвестного
/// исхода либо это операция по карте без однозначного отказа банка. Выпущенные версии
/// сохраняли такой исход как обычную ошибку — учётная система повторила бы операцию
/// с новым IdCommand (второе списание или второй чек).
fn legacy_unknown_outcome(entry: &IdempotencyEntry) -> bool {
    let rec = &entry.record;
    let r = &rec.response;
    if entry.fingerprint_version != 1
        || entry.alias_of.is_some()
        || rec.status != ExecuteStatus::Error
        || r.is_indeterminate()
    {
        return false;
    }
    let command = if r.command.is_empty() {
        entry.target.as_ref().map_or("", |(c, _)| c.as_str())
    } else {
        r.command.as_str()
    };
    if legacy_read_only_command(command) {
        return false;
    }
    let processing_error = r
        .rezult_processing
        .as_ref()
        .map_or("", |p| p.error.as_str());
    let texts = [
        r.error.as_str(),
        r.warning.as_str(),
        r.message.as_str(),
        processing_error,
    ]
    .map(|t| legacy_fiscal_part(command, t));
    if texts.iter().any(|t| has_legacy_unknown_marker(t)) {
        return true;
    }
    // Сбой обмена с устройством (транспорт, протокол, тайм-аут, сбой задачи драйвера) мог
    // произойти после отправки команды: чек, внесение или смена могли быть проведены.
    let money = legacy_fiscal_command(command) || legacy_card_money_command(command);
    if money && texts.iter().any(|t| legacy_exchange_failure(t)) {
        return true;
    }
    // Операция по карте (или чек с оплатой картой, где не прошла оплата): ошибкой остаётся
    // только явный отказ банка либо отклонение до обращения к терминалу.
    let card = legacy_card_money_command(command)
        || r.rezult_processing
            .as_ref()
            .is_some_and(|p| p.status != ExecuteStatus::Ok);
    if !card {
        return false;
    }
    let declined = [r.error.as_str(), processing_error]
        .iter()
        .any(|t| legacy_bank_declined(t) || legacy_not_started(t));
    !declined
}

/// Перевод записи прежней версии журнала с неизвестным исходом в «исход неизвестен,
/// требуется сверка»; исходная ошибка и поля ответа сохраняются.
fn recover_legacy_unknown(entry: &mut IdempotencyEntry) {
    let rec = &mut entry.record;
    let original = rec.response.error.trim().to_owned();
    let reason = if original.starts_with("Исход операции неизвестен") {
        original
    } else {
        let base = "исход операции, записанной прежней версией сервера, не подтверждён — \
                    требуется сверка с ККТ/терминалом";
        let full = if original.is_empty() {
            base.to_owned()
        } else {
            format!("{base}. Исходная ошибка: {original}")
        };
        OpenKkmError::Indeterminate(full).to_string()
    };
    tracing::warn!(
        id_command = %rec.id_command,
        command = %rec.response.command,
        "Запись прежней версии журнала: ошибка без подтверждённого исхода — исход неизвестен, требуется сверка"
    );
    rec.response.mark_indeterminate(reason);
    rec.status = rec.response.status;
}

/// Перевод записи «деньги, возможно, списаны, успеха нет» в «исход неизвестен, требуется
/// сверка». Данные оплаты и исходная ошибка сохраняются в ответе.
fn recover_charged_without_check(entry: &mut IdempotencyEntry) {
    let rec = &mut entry.record;
    if let (Some(stage), None) = (&entry.stage, &rec.response.rezult_processing) {
        attach_processing(&mut rec.response, stage);
    }
    let base = if entry.stage.is_some() || rec.response.command == "RegisterCheck" {
        APPROVED_NOT_FISCALIZED
    } else {
        "операция по карте, возможно, проведена банком (в ответе есть RRN или код \
         авторизации), успех не подтверждён — требуется сверка с терминалом"
    };
    let original = rec.response.error.trim().to_owned();
    let reason = if original.is_empty() {
        base.to_owned()
    } else {
        format!("{base}. Исходная ошибка: {original}")
    };
    tracing::warn!(
        id_command = %rec.id_command,
        "Запись журнала: оплата одобрена, успех не подтверждён — исход неизвестен, требуется сверка"
    );
    rec.response
        .mark_indeterminate(OpenKkmError::Indeterminate(reason).to_string());
    rec.status = rec.response.status;
}

struct Shared {
    index: RwLock<Index>,
    /// Сериализует все изменения журнала (диск + индекс). Берётся только в blocking-потоке.
    writer: Mutex<()>,
    wal_path: Option<PathBuf>,
    recent_limit: usize,
    retention: usize,
    /// Жёсткий предел защищённых записей ([`MAX_PROTECTED_ENTRIES`]): сверх него новые
    /// команды не принимаются.
    protected_limit: usize,
    /// Журнал повреждён в середине (текст ошибки для клиента): новые команды, меняющие
    /// состояние, не принимаются, уплотнение не выполняется — до проверки журнала.
    corruption: Option<String>,
    /// Эксклюзивная межпроцессная блокировка каталога данных; держится до закрытия журнала.
    _process_lock: Option<File>,
}

/// Метка времени для имени копии журнала.
fn file_stamp() -> String {
    Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string()
}

/// Повреждение в середине журнала: сохранить копию файла рядом и вернуть текст ошибки
/// для новых команд. Строка могла быть записью уже проведённой команды — без неё повтор
/// IdCommand исполнился бы второй раз, поэтому продолжать работу молча нельзя.
fn mark_corrupted(path: &Path, line_no: usize) -> Result<String> {
    let copy = path.with_added_extension(format!("corrupt-{}", file_stamp()));
    std::fs::copy(path, &copy)
        .and_then(|_| OpenOptions::new().write(true).open(&copy)?.sync_all())
        .map_err(|e| {
            storage(format!(
                "журнал {} повреждён (строка {line_no}), и не удалось сохранить его копию {}: {e}",
                path.display(),
                copy.display()
            ))
        })?;
    tracing::error!(
        wal = %path.display(),
        line = line_no,
        copy = %copy.display(),
        "Журнал команд повреждён: новые команды не принимаются до проверки"
    );
    Ok(format!(
        "Журнал команд повреждён, требуется проверка: строка {line_no} файла {} не читается \
         (копия сохранена в {}). Новые команды не принимаются, чтобы не повторить уже \
         проведённую операцию; повторы известных IdCommand и чтение работают. Проверьте \
         журнал, исправьте или удалите повреждённую строку и перезапустите сервер",
        path.display(),
        copy.display()
    ))
}

/// Последняя строка журнала недописана (сбой питания при записи): её сырое содержимое
/// сохраняется рядом, затем строка отрезается — иначе следующая запись оказалась бы после
/// неё, и повреждение стало бы «в середине».
fn drop_torn_tail(path: &Path, line_no: usize, start: u64) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let copy = path.with_added_extension(format!("torn-{}", file_stamp()));
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        file.seek(SeekFrom::Start(start))?;
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        let mut out = private_options().create_new(true).write(true).open(&copy)?;
        out.write_all(&raw)?;
        out.sync_all()?;
        file.set_len(start)?;
        file.sync_all()
    })();
    result.map_err(|e| {
        storage(format!(
            "не удалось отбросить недописанную строку {line_no} журнала {}: {e}",
            path.display()
        ))
    })?;
    tracing::warn!(
        wal = %path.display(),
        line = line_no,
        copy = %copy.display(),
        "Отброшена недописанная последняя строка журнала команд (сбой при записи); \
         её содержимое сохранено"
    );
    Ok(())
}

pub struct CommandStore {
    shared: Arc<Shared>,
    pub corrupted_lines: usize,
}

/// Имя файла журнала команд (WAL) в каталоге данных.
pub const WAL_FILE_NAME: &str = "commands_wal.jsonl";

/// Дождаться, пока прежний экземпляр сервера освободит блокировку каталога данных.
///
/// Используется при запуске перед открытием журнала: штатная остановка устройств
/// прежнего экземпляра может длиться до минуты, и новый экземпляр не должен ни падать,
/// ни начинать обслуживание без WAL. Блокировка проверяется каждые `poll` до `limit`;
/// возвращает время ожидания. Сама блокировка после проверки отпускается — её берёт
/// [`CommandStore::open`].
pub fn wait_for_process_lock(
    wal: &Path,
    limit: std::time::Duration,
    poll: std::time::Duration,
) -> Result<std::time::Duration> {
    if let Some(parent) = wal.parent() {
        std::fs::create_dir_all(parent).map_err(storage)?;
    }
    let started = std::time::Instant::now();
    let mut logged = false;
    loop {
        match acquire_process_lock(wal) {
            Ok(file) => {
                drop(file);
                return Ok(started.elapsed());
            }
            Err(err) if is_lock_busy(&err) && started.elapsed() < limit => {
                if !logged {
                    tracing::warn!(
                        wal = %wal.display(),
                        limit_secs = limit.as_secs(),
                        "Каталог данных ещё занят прежним экземпляром OpenKKM — ждём завершения его остановки"
                    );
                    logged = true;
                }
                std::thread::sleep(poll);
            }
            Err(err) => return Err(err),
        }
    }
}

fn is_lock_busy(err: &OpenKkmError) -> bool {
    matches!(err, OpenKkmError::Storage(m) if m.starts_with(LOCK_BUSY_PREFIX))
}

const LOCK_BUSY_PREFIX: &str = "Каталог данных уже используется другим процессом OpenKKM";

fn acquire_process_lock(wal: &Path) -> Result<File> {
    let lock_path = wal.with_extension("lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(storage)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(OpenKkmError::Storage(format!(
            "{LOCK_BUSY_PREFIX} (заблокирован {}). \
             Остановите второй экземпляр сервера или укажите другой data_dir",
            lock_path.display()
        ))),
        Err(std::fs::TryLockError::Error(err)) => Err(storage(err)),
    }
}

impl CommandStore {
    /// `max_entries` — размер истории команд для UI; дедупликация хранится не менее
    /// [`MIN_DEDUP_RETENTION`] записей.
    pub fn open(wal_path: Option<PathBuf>, max_entries: usize) -> Result<Self> {
        Self::open_with_retention(wal_path, max_entries, max_entries.max(MIN_DEDUP_RETENTION))
    }

    /// `retention` — сколько последних завершённых команд хранится для дедупликации;
    /// незавершённые и требующие сверки команды хранятся сверх него (до
    /// [`MAX_PROTECTED_ENTRIES`]).
    pub fn open_with_retention(
        wal_path: Option<PathBuf>,
        recent_limit: usize,
        retention: usize,
    ) -> Result<Self> {
        Self::open_with_limits(wal_path, recent_limit, retention, MAX_PROTECTED_ENTRIES)
    }

    fn open_with_limits(
        wal_path: Option<PathBuf>,
        recent_limit: usize,
        retention: usize,
        protected_limit: usize,
    ) -> Result<Self> {
        let retention = retention.max(1);
        let mut index = Index::default();
        let mut corrupted_lines = 0;
        let mut corruption = None;
        let mut process_lock = None;
        if let Some(path) = &wal_path {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(storage)?;
            }
            process_lock = Some(acquire_process_lock(path)?);
            if path.try_exists().map_err(storage)? {
                let file = File::open(path).map_err(storage)?;
                let file_len = file.metadata().map_err(storage)?.len();
                let reader = BufReader::new(file);
                // Недописанной (сбой питания при записи) считается только последняя строка
                // без завершающего перевода строки. Строка с переводом строки записана
                // целиком: если она не читается — это повреждение, где бы она ни стояла.
                let mut pending: Option<(usize, u64)> = None;
                let mut middle_line: Option<usize> = None;
                let mut offset: u64 = 0;
                for (n, line) in reader.split(b'\n').enumerate() {
                    let bytes = line.map_err(storage)?;
                    let start = offset;
                    offset += bytes.len() as u64 + 1;
                    let terminated = offset <= file_len;
                    if bytes.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    let mut entry = match serde_json::from_slice::<IdempotencyEntry>(&bytes) {
                        Ok(entry) => entry,
                        Err(err) => {
                            corrupted_lines += 1;
                            tracing::warn!(line=n+1, corrupted_lines, %err, "Повреждена строка журнала команд");
                            if terminated {
                                middle_line.get_or_insert(n + 1);
                            } else {
                                pending = Some((n + 1, start));
                            }
                            continue;
                        }
                    };
                    recover_interrupted(&mut entry);
                    if entry.seq == 0 {
                        entry.seq = index.next_seq();
                    }
                    let bytes = serde_json::to_vec(&entry).map_err(storage)?;
                    index.insert(&entry, bytes, recent_limit, retention);
                }
                if let Some(line_no) = middle_line {
                    corruption = Some(mark_corrupted(path, line_no)?);
                } else if let Some((line_no, start)) = pending {
                    drop_torn_tail(path, line_no, start)?;
                }
            }
        }
        Ok(Self {
            shared: Arc::new(Shared {
                index: RwLock::new(index),
                writer: Mutex::new(()),
                wal_path,
                recent_limit,
                retention,
                protected_limit,
                corruption,
                _process_lock: process_lock,
            }),
            corrupted_lines,
        })
    }

    pub fn get_entry(&self, id: &str) -> Result<Option<IdempotencyEntry>> {
        self.shared.get_entry(id)
    }

    pub fn get(&self, id: &str) -> Option<CommandRecord> {
        self.get_entry(id).ok().flatten().map(|e| e.record)
    }

    /// Выполняет изменение журнала в blocking-пуле. Задача доводится до конца, даже если
    /// вызывающий future отменён (обрыв HTTP), поэтому диск и индекс не расходятся.
    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Shared) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let shared = Arc::clone(&self.shared);
        tokio::task::spawn_blocking(move || f(&shared))
            .await
            .map_err(storage)?
    }

    pub async fn try_begin(
        &self,
        id: &str,
        command: &str,
        device: u32,
    ) -> Result<Option<CommandRecord>> {
        self.try_begin_with_fingerprint(id, command, device, None)
            .await
    }

    /// Регистрирует команду сразу в статусе `Run` (1): одновременный дубль с тем же
    /// IdCommand получает «выполняется», а не «не выполнялась».
    pub async fn try_begin_with_fingerprint(
        &self,
        id: &str,
        command: &str,
        device: u32,
        fingerprint: Option<String>,
    ) -> Result<Option<CommandRecord>> {
        let opts = BeginOptions {
            fingerprint,
            ..Default::default()
        };
        self.try_begin_with(id, command, device, opts).await
    }

    /// Регистрация команды с признаком автоматического IdCommand и реквизитами для сверки
    /// с записями прежней версии отпечатка.
    pub async fn try_begin_with(
        &self,
        id: &str,
        command: &str,
        device: u32,
        opts: BeginOptions,
    ) -> Result<Option<CommandRecord>> {
        if id.is_empty() {
            return Ok(None);
        }
        let (id, command) = (id.to_owned(), command.to_owned());
        self.blocking(move |s| s.begin(&id, command, device, opts))
            .await
    }

    /// Записи команд, пришедших без IdCommand (с отпечатком текущей версии), — для
    /// восстановления защиты от повтора после перезапуска сервера.
    pub fn auto_id_records(&self) -> Vec<AutoIdRecord> {
        let index = self.shared.index.read().unwrap_or_else(|e| e.into_inner());
        index
            .entries
            .keys()
            .filter_map(|id| index.lookup(id).ok().flatten())
            .filter(|e| e.auto_id && e.fingerprint_version == FINGERPRINT_VERSION)
            .filter_map(|e| {
                Some(AutoIdRecord {
                    fingerprint: e.fingerprint?,
                    record: e.record,
                })
            })
            .collect()
    }

    pub async fn update(&self, id: &str, response: CommandResponse) -> Result<()> {
        if id.is_empty() {
            return Ok(());
        }
        let id = id.to_owned();
        self.blocking(move |s| s.update(&id, response)).await
    }

    /// Публикует результат только в памяти, когда запись на диск не удалась:
    /// запись не остаётся навсегда «выполняется», повтор вернёт этот ответ.
    pub async fn publish_unpersisted(&self, id: &str, response: CommandResponse) -> Result<()> {
        if id.is_empty() {
            return Ok(());
        }
        let id = id.to_owned();
        self.blocking(move |s| {
            let _w = s.writer.lock().map_err(storage)?;
            let entry = s.stamped(s.merged(&id, response)?)?;
            let bytes = serde_json::to_vec(&entry).map_err(storage)?;
            s.index
                .write()
                .map_err(storage)?
                .insert(&entry, bytes, s.recent_limit, s.retention);
            Ok(())
        })
        .await
    }

    pub async fn record_stage(&self, id: &str, stage: CommandStage) -> Result<()> {
        let id = id.to_owned();
        self.blocking(move |s| s.record_stage(&id, stage)).await
    }

    pub fn recent(&self, limit: usize) -> Vec<CommandRecord> {
        let index = self.shared.index.read().unwrap_or_else(|e| e.into_inner());
        index
            .recent
            .iter()
            .rev()
            .take(limit)
            .filter_map(|(_, id)| index.lookup(id).ok().flatten())
            .filter(|e| e.alias_of.is_none())
            .map(|e| e.record)
            .collect()
    }

    /// Регистрирует `alias` как псевдоним команды `target`: GetRezult и повтор с IdCommand
    /// псевдонима получают актуальную запись исходной команды. Запись псевдонима хранит только
    /// ссылку на исходную команду, без снимка ответа. Псевдоним живёт, пока в журнале есть исходная команда; уже существующая
    /// запись с IdCommand псевдонима не заменяется: если это не псевдоним той же исходной
    /// команды (или не она сама) — ошибка `Conflict`.
    pub async fn register_alias(&self, alias: &str, target: &str) -> Result<()> {
        if alias.is_empty() || target.is_empty() || alias == target {
            return Ok(());
        }
        let (alias, target) = (alias.to_owned(), target.to_owned());
        self.blocking(move |s| s.register_alias(&alias, &target))
            .await
    }

    /// Текст ошибки, если журнал повреждён в середине и новые команды не принимаются.
    pub fn corruption(&self) -> Option<&str> {
        self.shared.corruption.as_deref()
    }

    /// Число команд в индексе дедупликации (псевдонимы не учитываются).
    pub fn len(&self) -> usize {
        self.shared
            .index
            .read()
            .map(|i| i.order.len())
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Shared {
    /// Запись команды; для псевдонима — запись исходной команды. Если записи исходной
    /// команды нет или под её IdCommand записана другая операция — `None`: по псевдониму
    /// никогда не возвращается чужой результат.
    fn get_entry(&self, id: &str) -> Result<Option<IdempotencyEntry>> {
        let index = self.index.read().map_err(storage)?;
        let entry = index.lookup(id)?;
        let Some(alias) = entry else {
            return Ok(None);
        };
        let Some(target) = alias.alias_of.clone() else {
            return Ok(Some(alias));
        };
        let original = index.lookup(&target)?.filter(|o| alias.alias_matches(o));
        if original.is_none() {
            tracing::warn!(id_command = id, target, "Псевдоним IdCommand не совпадает с записью исходной команды — результат не возвращается");
        }
        Ok(original)
    }

    /// Запись с этим IdCommand без разрешения псевдонима.
    fn get_own_entry(&self, id: &str) -> Result<Option<IdempotencyEntry>> {
        self.index.read().map_err(storage)?.lookup(id)
    }

    fn register_alias(&self, alias: &str, target: &str) -> Result<()> {
        let _w = self.writer.lock().map_err(storage)?;
        // Ссылка всегда на исходную команду, а не на другой псевдоним.
        let not_found = || {
            OpenKkmError::Storage(format!(
                "исходная команда IdCommand={target} не найдена в журнале команд"
            ))
        };
        let original = match self.get_own_entry(target)? {
            Some(e) if e.alias_of.is_some() => self.get_entry(target)?.ok_or_else(not_found)?,
            Some(e) => e,
            None => return Err(not_found()),
        };
        if original.record.id_command == alias {
            return Ok(());
        }
        // Занятый IdCommand: успех, только если это уже псевдоним той же исходной команды.
        if let Some(existing) = self.get_own_entry(alias)? {
            if existing.alias_matches(&original) {
                return Ok(());
            }
            return Err(OpenKkmError::Conflict(format!(
                "IdCommand={alias} уже использован для другой команды и не может быть связан \
                 с командой IdCommand={}",
                original.record.id_command
            )));
        }
        let limit = self.index.read().map_err(storage)?.alias_limit_error(
            alias,
            &original.record.id_command,
            self.retention,
        );
        if let Some(reason) = limit {
            tracing::error!(alias, target = %original.record.id_command, "{reason}");
            return Err(OpenKkmError::Conflict(reason));
        }
        self.persist(&IdempotencyEntry {
            record: CommandRecord {
                id_command: alias.into(),
                status: ExecuteStatus::Ok,
                updated_at: Utc::now(),
                response: alias_response(alias),
            },
            fingerprint: original.fingerprint,
            fingerprint_version: FINGERPRINT_VERSION,
            stage: None,
            target: None,
            auto_id: false,
            alias_of: Some(original.record.id_command),
            created_at: None,
            original_created_at: original.created_at,
            seq: 0,
        })
    }

    fn begin(
        &self,
        id: &str,
        command: String,
        device: u32,
        opts: BeginOptions,
    ) -> Result<Option<CommandRecord>> {
        let BeginOptions {
            fingerprint,
            auto_id,
            legacy,
        } = opts;
        let _w = self.writer.lock().map_err(storage)?;
        let target = (command, device);
        if self
            .get_own_entry(id)?
            .is_some_and(|e| e.alias_of.is_some())
            && self.get_entry(id)?.is_none()
        {
            return Err(OpenKkmError::Conflict(format!(
                "IdCommand={id} связан с повтором команды, запись которой больше не доступна. \
                 Новая операция с этим IdCommand не выполняется — выполните сверку и передайте новый IdCommand"
            )));
        }
        if let Some(old) = self.get_entry(id)? {
            let response = &old.record.response;
            let previous = old
                .target
                .clone()
                .unwrap_or_else(|| (response.command.clone(), response.num_device));
            let conflict = || {
                OpenKkmError::Conflict(format!(
                    "IdCommand={id} уже использован для другой команды, устройства или тела запроса. \
                     Результат исходной команды не изменён — запросите GetRezult"
                ))
            };
            // Отпечаток текущей версии содержит адрес устройства из запроса: идентичный
            // повтор после переноса устройства в другой слот (запрос с NumDevice=0 разрешён
            // на другой номер) — тот же запрос, возвращается сохранённый результат.
            let same_request = old.fingerprint_version == FINGERPRINT_VERSION
                && fingerprint.is_some()
                && old.fingerprint == fingerprint;
            if previous.0 != target.0 || (previous.1 != target.1 && !same_request) {
                return Err(conflict());
            }
            let accepted = match old.fingerprint_version {
                FINGERPRINT_VERSION => old.fingerprint == fingerprint,
                _ => legacy_replay_accepted(&old, &legacy, &target.0),
            };
            if !accepted {
                return Err(conflict());
            }
            return Ok(Some(old.record));
        }
        if let Some(reason) = &self.corruption {
            if !legacy_read_only_command(&target.0) {
                tracing::error!(id_command = id, command = %target.0, "Журнал команд повреждён — новая команда отклонена");
                return Err(OpenKkmError::Storage(reason.clone()));
            }
        }
        let protected = self.index.read().map_err(storage)?.protected_count();
        if protected >= self.protected_limit {
            tracing::error!(
                protected,
                limit = self.protected_limit,
                id_command = id,
                "Журнал команд переполнен незавершёнными и требующими сверки командами — новая команда отклонена"
            );
            return Err(OpenKkmError::Storage(format!(
                "Журнал команд переполнен: {protected} незавершённых и требующих сверки команд \
                 (предел {}). Новые команды не принимаются, чтобы не потерять защиту от \
                 повтора — выполните сверку с ККТ и терминалом и обратитесь в поддержку",
                self.protected_limit
            )));
        }
        let mut response = CommandResponse::ok(&target.0, id, device);
        response.status = ExecuteStatus::Run;
        response.message = "Команда выполняется; запросите результат через GetRezult".into();
        self.persist(&IdempotencyEntry {
            record: CommandRecord {
                id_command: id.into(),
                status: response.status,
                updated_at: Utc::now(),
                response,
            },
            target: Some(target),
            fingerprint,
            fingerprint_version: FINGERPRINT_VERSION,
            stage: None,
            auto_id,
            alias_of: None,
            created_at: Some(Utc::now()),
            original_created_at: None,
            seq: 0,
        })?;
        Ok(None)
    }

    fn merged(&self, id: &str, response: CommandResponse) -> Result<IdempotencyEntry> {
        let record = CommandRecord {
            id_command: id.into(),
            status: response.status,
            updated_at: Utc::now(),
            response,
        };
        Ok(match self.get_own_entry(id)? {
            Some(e) => IdempotencyEntry { record, ..e },
            None => IdempotencyEntry {
                record,
                fingerprint: None,
                fingerprint_version: FINGERPRINT_VERSION,
                stage: None,
                target: None,
                auto_id: false,
                alias_of: None,
                created_at: Some(Utc::now()),
                original_created_at: None,
                seq: 0,
            },
        })
    }

    fn update(&self, id: &str, response: CommandResponse) -> Result<()> {
        let _w = self.writer.lock().map_err(storage)?;
        let entry = self.merged(id, response)?;
        self.persist(&entry)
    }

    fn record_stage(&self, id: &str, stage: CommandStage) -> Result<()> {
        let _w = self.writer.lock().map_err(storage)?;
        let mut entry = self
            .get_entry(id)?
            .ok_or_else(|| OpenKkmError::InvalidRequest("Команда не зарегистрирована".into()))?;
        if !matches!(
            entry.record.status,
            ExecuteStatus::NotRun | ExecuteStatus::Run
        ) {
            return Err(OpenKkmError::Conflict("Команда уже завершена".into()));
        }
        entry.record.updated_at = Utc::now();
        entry.record.status = ExecuteStatus::Run;
        entry.record.response.status = ExecuteStatus::Run;
        attach_processing(&mut entry.record.response, &stage);
        entry.record.response.message =
            "Оплата одобрена банком, выполняется печать чека; запросите результат через GetRezult"
                .into();
        entry.stage = Some(stage);
        self.persist(&entry)
    }

    /// Присваивает записи следующий порядковый номер. Вызывается под writer: номер
    /// занимается только вставкой в индекс, неудачная запись на диск его не тратит.
    fn stamped(&self, mut entry: IdempotencyEntry) -> Result<IdempotencyEntry> {
        entry.seq = self.index.read().map_err(storage)?.next_seq();
        Ok(entry)
    }

    // Вызывается под writer. Сначала синхронизация на диск, затем публикация в памяти.
    // Блокировка индекса на время fsync не удерживается.
    fn persist(&self, entry: &IdempotencyEntry) -> Result<()> {
        let entry = &self.stamped(entry.clone())?;
        let bytes = serde_json::to_vec(entry).map_err(storage)?;
        if let Some(path) = &self.wal_path {
            append_line(path, &bytes).map_err(|err| {
                tracing::error!(%err, "Не удалось записать журнал команд");
                storage(err)
            })?;
        }
        let snapshot = {
            let mut index = self.index.write().map_err(storage)?;
            index.insert(entry, bytes, self.recent_limit, self.retention);
            // Повреждённый журнал не уплотняется: уплотнение уничтожило бы остатки
            // нечитаемых строк, по которым ещё можно восстановить проведённые команды.
            let needs_compaction = self.wal_path.is_some()
                && self.corruption.is_none()
                && (index.lines > index.entries.len() * 2 + 1024);
            needs_compaction.then(|| index.snapshot())
        };
        if let (Some(lines), Some(path)) = (snapshot, &self.wal_path) {
            let count = lines.len();
            match compact(path, &lines) {
                Ok(()) => {
                    if let Ok(mut index) = self.index.write() {
                        index.lines = count;
                    }
                }
                Err(err) => tracing::warn!(%err, "Не удалось сжать журнал команд"),
            }
        }
        Ok(())
    }
}

/// Журнал команд содержит слипы и реквизиты покупателя: на Unix файлы создаются с правами 0600.
fn private_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

fn append_line(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = private_options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::End(0))?;
    if len > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            file.write_all(b"\n")?;
        }
    }
    let result = file
        .write_all(bytes)
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.sync_data());
    if result.is_err() {
        if let Err(err) = file.set_len(len).and_then(|_| file.sync_data()) {
            tracing::error!(%err, "Не удалось откатить запись журнала");
        }
    }
    result
}

/// Переписывает журнал только актуальными записями (вытесненные удаляются из файла).
fn compact(path: &Path, lines: &[Vec<u8>]) -> std::io::Result<()> {
    let tmp = path.with_added_extension("compact");
    let mut file = std::io::BufWriter::new(
        private_options()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?,
    );
    for line in lines {
        file.write_all(line)?;
        file.write_all(b"\n")?;
    }
    file.flush()?;
    file.get_ref().sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    sync_parent_dir(path)
}

/// Синхронизировать каталог после переименования (Unix): иначе при сбое питания
/// переименование может не сохраниться. На Windows `rename` уже фиксирует запись каталога.
fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            File::open(dir)?.sync_all()?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn path() -> PathBuf {
        std::env::temp_dir()
            .join(format!("openkkm-{}", uuid::Uuid::new_v4()))
            .join("commands_wal.jsonl")
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wal_file_is_private_0600() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let path = path();
        let store = CommandStore::open(Some(path.clone()), 10)?;
        store.try_begin("perm-1", "RegisterCheck", 1).await?;
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        drop(store);
        cleanup(&path);
        assert_eq!(mode, 0o600);
        Ok(())
    }

    #[tokio::test]
    async fn dedup_survives_eviction_and_restart() -> TestResult {
        let path = path();
        let store = CommandStore::open(Some(path.clone()), 1)?;
        let fp = Some("a".to_string());
        assert!(store
            .try_begin_with_fingerprint("1", "RegisterCheck", 1, fp.clone())
            .await?
            .is_none());
        let mut response = CommandResponse::ok("RegisterCheck", "1", 1);
        response.check_number = Some(42);
        store.update("1", response).await?;
        store.try_begin("2", "RegisterCheck", 1).await?;
        store
            .record_stage(
                "2",
                CommandStage::AcquiringApproved(serde_json::json!({"rrn":"123"})),
            )
            .await?;
        drop(store);
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"{\"record\":")?;
        let reopened = CommandStore::open(Some(path.clone()), 1)?;
        assert_eq!(reopened.corrupted_lines, 1);
        assert_eq!(reopened.recent(10).len(), 1);
        assert_eq!(
            reopened
                .try_begin_with_fingerprint("1", "RegisterCheck", 1, fp.clone())
                .await?
                .and_then(|r| r.response.check_number),
            Some(42)
        );
        // Тот же отпечаток на другом слоте — идентичный повтор после переноса устройства
        // (отпечаток содержит адрес из запроса), а не конфликт.
        assert!(reopened
            .try_begin_with_fingerprint("1", "RegisterCheck", 2, fp.clone())
            .await?
            .is_some());
        for (device, hash) in [(1, Some("b".into())), (2, Some("b".into())), (1, None)] {
            assert!(matches!(
                reopened
                    .try_begin_with_fingerprint("1", "RegisterCheck", device, hash)
                    .await,
                Err(OpenKkmError::Conflict(_))
            ));
        }
        // Прерванная команда — «исход неизвестен» (Run + Indeterminate), а не «ошибка».
        let interrupted = reopened.get("2").ok_or("нет записи")?;
        assert_eq!(interrupted.status, ExecuteStatus::Run);
        assert!(interrupted.response.indeterminate);
        assert!(
            matches!(reopened.get_entry("2")?.and_then(|e|e.stage),Some(CommandStage::AcquiringApproved(v)) if v["rrn"]=="123")
        );
        reopened.try_begin("3", "RegisterCheck", 1).await?;
        drop(reopened);
        assert!(CommandStore::open(Some(path.clone()), 1)?
            .get("3")
            .is_some());
        cleanup(&path);
        Ok(())
    }

    #[tokio::test]
    async fn compact_legacy_wal_keeps_last_response() -> TestResult {
        let path = path();
        let legacy = CommandRecord {
            id_command: "old".into(),
            status: ExecuteStatus::Ok,
            updated_at: Utc::now(),
            response: CommandResponse::ok("PayByPaymentCard", "old", 1),
        };
        let line = serde_json::to_string(&legacy)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, format!("{line}\n").repeat(1030))?;
        let store = CommandStore::open(Some(path.clone()), 1)?;
        let mut response = legacy.response;
        response.check_number = Some(77);
        store.update("old", response).await?;
        assert_eq!(std::fs::read_to_string(&path)?.lines().count(), 1);
        drop(store);
        let reopened = CommandStore::open(Some(path.clone()), 1)?;
        assert_eq!(
            reopened
                .try_begin("old", "PayByPaymentCard", 1)
                .await?
                .and_then(|r| r.response.check_number),
            Some(77)
        );
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    #[tokio::test]
    async fn only_one_concurrent_claim_and_no_eviction_at_ten_thousand() -> TestResult {
        let store = CommandStore::open(None, 10_000)?;
        let (a, b) = tokio::join!(
            store.try_begin("first", "Pay", 1),
            store.try_begin("first", "Pay", 1)
        );
        assert_ne!(a?.is_none(), b?.is_none());
        for i in 0..10_001 {
            store.try_begin(&i.to_string(), "Pay", 1).await?;
        }
        assert_eq!(store.recent(usize::MAX).len(), 10_000);
        assert!(store.try_begin("first", "Pay", 1).await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn failed_append_does_not_publish() -> TestResult {
        let path = path();
        let store = CommandStore::open(Some(path.clone()), 1)?;
        std::fs::create_dir(&path)?;
        assert!(store.try_begin("x", "Pay", 1).await.is_err());
        assert!(store.get("x").is_none());
        std::fs::remove_dir(&path)?;
        assert!(store.try_begin("x", "Pay", 1).await?.is_none());
        std::fs::remove_file(&path)?;
        std::fs::create_dir(&path)?;
        assert!(store
            .update("x", CommandResponse::ok("Pay", "x", 1))
            .await
            .is_err());
        assert_eq!(store.get("x").map(|r| r.status), Some(ExecuteStatus::Run));
        // Результат, который не удалось записать, всё равно публикуется в памяти.
        let mut lost = CommandResponse::ok("Pay", "x", 1);
        lost.mark_indeterminate("журнал недоступен");
        store.publish_unpersisted("x", lost).await?;
        assert!(store.get("x").is_some_and(|r| r.response.indeterminate));
        std::fs::remove_dir(&path)?;
        drop(store);
        cleanup(&path);
        Ok(())
    }

    // П.3: запись сразу создаётся со статусом Run — одновременный дубль видит «выполняется».
    #[tokio::test]
    async fn new_command_is_registered_as_running() -> TestResult {
        let store = CommandStore::open(None, 10)?;
        assert!(store.try_begin("a", "RegisterCheck", 1).await?.is_none());
        let dup = store
            .try_begin("a", "RegisterCheck", 1)
            .await?
            .ok_or("дубль не найден")?;
        assert_eq!(dup.status, ExecuteStatus::Run);
        assert_eq!(dup.response.status, ExecuteStatus::Run);
        Ok(())
    }

    // П.2: поля ожидания/тайм-аута и IdCommand не входят в отпечаток.
    fn toy_sha(b: &[u8]) -> [u8; 32] {
        let mut h = [0u8; 32];
        for (i, x) in b.iter().enumerate() {
            h[i % 32] = h[i % 32].wrapping_mul(31).wrapping_add(*x);
        }
        h
    }

    #[test]
    fn fingerprint_ignores_transport_fields() -> TestResult {
        let hash = |v: serde_json::Value| command_fingerprint(&v, toy_sha);
        let a = hash(
            serde_json::json!({"Command":"RegisterCheck","NumDevice":0,"Cash":100.0,"Timeout":30,"WaitTimeout":0,"IdCommand":"x"}),
        )?;
        let b = hash(
            serde_json::json!({"Command":"RegisterCheck","Cash":100.0,"Timeout":60,"WaitTimeout":null,"NumDevice":0,"IdDevice":null}),
        )?;
        let c = hash(serde_json::json!({"Command":"RegisterCheck","NumDevice":0,"Cash":101.0}))?;
        assert_eq!(a, b);
        assert_ne!(a, c);
        Ok(())
    }

    // Ревью: отпечаток включал номер слота, разрешённый из NumDevice=0, — после переноса
    // устройства в другой слот идентичный повтор получал другой отпечаток. Теперь в отпечаток
    // входит адрес устройства так, как его передал клиент.
    #[test]
    fn fingerprint_uses_requested_device_address() -> TestResult {
        let hash = |v: serde_json::Value| command_fingerprint(&v, toy_sha);
        let auto = serde_json::json!({"Command":"PayByPaymentCard","NumDevice":0,"Amount":10.0});
        // Отпечаток не зависит от слота: он вычисляется только по запросу.
        assert_eq!(hash(auto.clone())?, hash(auto.clone())?);
        // Другой запрошенный адрес — другой отпечаток.
        assert_ne!(
            hash(auto.clone())?,
            hash(serde_json::json!({"Command":"PayByPaymentCard","NumDevice":2,"Amount":10.0}))?
        );
        assert_ne!(
            hash(auto.clone())?,
            hash(
                serde_json::json!({"Command":"PayByPaymentCard","NumDevice":0,"IdDevice":"t-1","Amount":10.0})
            )?
        );
        Ok(())
    }

    // Запрос с NumDevice=0 зарегистрирован на слоте 1, затем устройство перенесено в слот 2:
    // идентичный повтор с тем же IdCommand получает сохранённый результат, а не конфликт.
    // Другой запрос с тем же IdCommand — по-прежнему конфликт.
    #[tokio::test]
    async fn identical_replay_after_slot_move_returns_saved_result() -> TestResult {
        let store = CommandStore::open(None, 10)?;
        let fp = |v: serde_json::Value| command_fingerprint(&v, toy_sha);
        let body = serde_json::json!({"Command":"PayByPaymentCard","NumDevice":0,"Amount":10.0});
        let opts = |f: String| BeginOptions {
            fingerprint: Some(f),
            ..Default::default()
        };
        assert!(store
            .try_begin_with("mv-1", "PayByPaymentCard", 1, opts(fp(body.clone())?))
            .await?
            .is_none());
        let replay = store
            .try_begin_with("mv-1", "PayByPaymentCard", 2, opts(fp(body)?))
            .await?;
        assert!(replay.is_some());
        let other = serde_json::json!({"Command":"PayByPaymentCard","NumDevice":0,"Amount":20.0});
        assert!(matches!(
            store
                .try_begin_with("mv-1", "PayByPaymentCard", 2, opts(fp(other)?))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        Ok(())
    }

    fn legacy_line(id: &str, response: &CommandResponse, at: DateTime<Utc>, fp: &str) -> String {
        // Формат строки журнала прежней версии: запись + fingerprint + target, без версии.
        serde_json::json!({
            "id_command": id,
            "status": ExecuteStatus::Ok,
            "updated_at": at,
            "response": response,
            "fingerprint": fp,
            "target": [response.command, response.num_device],
        })
        .to_string()
    }

    fn legacy_key(electronic: Option<i64>) -> BeginOptions {
        BeginOptions {
            fingerprint: Some("novyi".into()),
            auto_id: false,
            legacy: LegacyKey {
                electronic_total: electronic,
                ..Default::default()
            },
        }
    }

    // Запись WAL прежней версии (отпечаток всего запроса, без поля версии) после обновления
    // сервера: повтор того же IdCommand с теми же реквизитами получает сохранённый результат,
    // а старый IdCommand, использованный для продажи на другую сумму, — конфликт.
    #[tokio::test]
    async fn legacy_fingerprint_entry_checks_stored_amounts() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut response = CommandResponse::ok("RegisterCheck", "legacy-1", 1);
        response.check_number = Some(17);
        response.electronic_payment = Some(100.0);
        let mut acq = CommandResponse::ok("PayByPaymentCard", "legacy-acq", 2);
        acq.amount = Some(50.0);
        let old = Utc::now() - chrono::TimeDelta::hours(48);
        let mut bare = CommandResponse::ok("RegisterCheck", "legacy-old", 1);
        bare.check_number = Some(5);
        let lines = [
            legacy_line("legacy-1", &response, Utc::now(), "c3RhcmF5YS12ZXJzaXlh"),
            legacy_line("legacy-acq", &acq, Utc::now(), "YWNx"),
            legacy_line("legacy-old", &bare, old, "djEtdG9jaG5v"),
            legacy_line("legacy-new", &bare, Utc::now(), "c3ZlemhpeQ=="),
            legacy_line(
                "legacy-shift",
                &CommandResponse::ok("OpenShift", "legacy-shift", 1),
                Utc::now(),
                "c21lbmE=",
            ),
        ];
        std::fs::write(&path, lines.join("\n") + "\n")?;
        let store = CommandStore::open(Some(path.clone()), 10)?;
        assert_eq!(
            store.get_entry("legacy-1")?.map(|e| e.fingerprint_version),
            Some(1)
        );
        // Сумма запроса отличается от сохранённой в ответе — конфликт, а не старый успех.
        assert!(matches!(
            store
                .try_begin_with("legacy-1", "RegisterCheck", 1, legacy_key(Some(100_000)))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        assert!(matches!(
            store
                .try_begin_with("legacy-1", "RegisterCheck", 1, legacy_key(None))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        // Совпали суммы, но чек (тип чека) в ответе не сохранён — без точного совпадения
        // отпечатка версии 1 это конфликт.
        assert!(matches!(
            store
                .try_begin_with("legacy-1", "RegisterCheck", 1, legacy_key(Some(10_000)))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        let mut same = legacy_key(Some(10_000));
        same.legacy.fingerprint_v1 = Some("c3RhcmF5YS12ZXJzaXlh".into());
        let replay = store
            .try_begin_with("legacy-1", "RegisterCheck", 1, same)
            .await?
            .ok_or("повтор не распознан")?;
        assert_eq!(replay.status, ExecuteStatus::Ok);
        assert_eq!(replay.response.check_number, Some(17));
        // Сумма операции эквайринга сверяется с Amount ответа.
        let acq_key = |amount| BeginOptions {
            legacy: LegacyKey {
                amount: Some(amount),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            store
                .try_begin_with("legacy-acq", "PayByPaymentCard", 2, acq_key(50_000))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        assert!(store
            .try_begin_with("legacy-acq", "PayByPaymentCard", 2, acq_key(5_000))
            .await?
            .is_some());
        // Чек без единой сохранённой суммы сверить нельзя — конфликт даже в окне сверки.
        assert!(matches!(
            store
                .try_begin_with("legacy-new", "RegisterCheck", 1, legacy_key(Some(0)))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        // Команда вне белого списка упрощённой сверки (нет сверяемых реквизитов) — только
        // по точному отпечатку версии 1, иначе конфликт даже в окне сверки.
        assert!(matches!(
            store
                .try_begin_with("legacy-shift", "OpenShift", 1, BeginOptions::default())
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        let shift_exact = BeginOptions {
            legacy: LegacyKey {
                fingerprint_v1: Some("c21lbmE=".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(store
            .try_begin_with("legacy-shift", "OpenShift", 1, shift_exact)
            .await?
            .is_some());
        // Запись старше окна — конфликт.
        assert!(matches!(
            store
                .try_begin_with("legacy-old", "RegisterCheck", 1, legacy_key(Some(0)))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        // Тот же запрос байт в байт (совпал отпечаток версии 1) принимается и после окна.
        let mut exact = legacy_key(Some(0));
        exact.legacy.fingerprint_v1 = Some("djEtdG9jaG5v".into());
        assert_eq!(
            store
                .try_begin_with("legacy-old", "RegisterCheck", 1, exact)
                .await?
                .and_then(|r| r.response.check_number),
            Some(5)
        );
        // Другая команда или устройство — по-прежнему конфликт.
        assert!(matches!(
            store
                .try_begin_with("legacy-1", "RegisterCheck", 2, legacy_key(Some(10_000)))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        // Новые записи пишутся с текущей версией и сравниваются строго.
        store
            .try_begin_with_fingerprint("fresh", "RegisterCheck", 1, Some("a".into()))
            .await?;
        assert_eq!(
            store.get_entry("fresh")?.map(|e| e.fingerprint_version),
            Some(FINGERPRINT_VERSION)
        );
        assert!(matches!(
            store
                .try_begin_with_fingerprint("fresh", "RegisterCheck", 1, Some("b".into()))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        drop(store);
        cleanup(&path);
        Ok(())
    }

    /// Ревью: упрощённая сверка записи v1 (без точного отпечатка) принимала разные
    /// служебные команды с одним IdCommand в течение 24 ч: OnOffUnut, включивший режим,
    /// и OnOffUnut, выключающий его, получали один сохранённый результат. Упрощённая сверка
    /// допустима только для команд белого списка с надёжно сохранёнными реквизитами.
    #[tokio::test]
    async fn legacy_service_command_needs_exact_v1_fingerprint() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lines: Vec<String> = [
            "OnOffUnut",
            "OpenShift",
            "CloseShift",
            "OpenCashDrawer",
            "PrintDocument",
        ]
        .iter()
        .map(|c| {
            legacy_line(
                &format!("svc-{c}"),
                &CommandResponse::ok(*c, format!("svc-{c}"), 1),
                Utc::now(),
                &format!("v1-{c}"),
            )
        })
        .collect();
        std::fs::write(&path, lines.join("\n") + "\n")?;
        for _ in 0..2 {
            let store = CommandStore::open(Some(path.clone()), 10)?;
            for c in [
                "OnOffUnut",
                "OpenShift",
                "CloseShift",
                "OpenCashDrawer",
                "PrintDocument",
            ] {
                let id = format!("svc-{c}");
                let key = |v1: &str| BeginOptions {
                    fingerprint: Some("novyi".into()),
                    legacy: LegacyKey {
                        fingerprint_v1: Some(v1.into()),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert!(
                    matches!(
                        store.try_begin_with(&id, c, 1, key("drugoi")).await,
                        Err(OpenKkmError::Conflict(_))
                    ),
                    "{c}"
                );
                assert!(
                    matches!(
                        store
                            .try_begin_with(&id, c, 1, BeginOptions::default())
                            .await,
                        Err(OpenKkmError::Conflict(_))
                    ),
                    "{c}"
                );
                let replay = store
                    .try_begin_with(&id, c, 1, key(&format!("v1-{c}")))
                    .await?
                    .ok_or("точный повтор не распознан")?;
                assert_eq!(replay.status, ExecuteStatus::Ok, "{c}");
            }
            drop(store);
        }
        cleanup(&path);
        Ok(())
    }

    fn check_key(cash: f64, type_check: i32) -> BeginOptions {
        let req = crate::api::CommandRequest {
            command: "RegisterCheck".into(),
            cash: Some(cash),
            electronic_payment: Some(0.0),
            type_check: Some(type_check),
            ..Default::default()
        };
        BeginOptions {
            fingerprint: Some("novyi".into()),
            auto_id: false,
            legacy: LegacyKey::from_request(&req, Some("drugoi-v1".into())),
        }
    }

    // Ревью: сверка записи прежней версии сравнивала только безналичные суммы — старый
    // наличный чек на 100 ₽ и новый на 500 ₽ с тем же IdCommand считались повтором.
    #[tokio::test]
    async fn legacy_replay_compares_all_receipt_sums() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Ответ с наличными (как у эмулятора).
        let mut with_cash = CommandResponse::ok("RegisterCheck", "cash", 1);
        with_cash.cash = Some(100.0);
        with_cash.electronic_payment = Some(0.0);
        // Ответ, где сохранена только безналичная часть (ElectronicPayment = 0).
        let mut only_electronic = CommandResponse::ok("RegisterCheck", "e0", 1);
        only_electronic.electronic_payment = Some(0.0);
        // Ответ с сохранённым чеком: тип и итог.
        let mut with_check = CommandResponse::ok("RegisterCheck", "chk", 1);
        with_check.check = Some(crate::api::StoredCheck {
            type_check: 0,
            amount: 100.0,
            cash: 100.0,
            ..Default::default()
        });
        let lines = [
            legacy_line("cash", &with_cash, Utc::now(), "djE="),
            legacy_line("e0", &only_electronic, Utc::now(), "djI="),
            legacy_line("chk", &with_check, Utc::now(), "djM="),
        ];
        std::fs::write(&path, lines.join("\n") + "\n")?;
        let store = CommandStore::open(Some(path.clone()), 10)?;
        let conflict =
            |r: Result<Option<CommandRecord>>| matches!(r, Err(OpenKkmError::Conflict(_)));
        // Наличные 100 ₽ против 500 ₽ — конфликт.
        assert!(conflict(
            store
                .try_begin_with("cash", "RegisterCheck", 1, check_key(500.0, 0))
                .await
        ));
        // Те же наличные, но тип чека не сохранён — конфликт; тот же запрос байт в байт
        // (отпечаток версии 1) — повтор.
        assert!(conflict(
            store
                .try_begin_with("cash", "RegisterCheck", 1, check_key(100.0, 0))
                .await
        ));
        let mut exact = check_key(100.0, 0);
        exact.legacy.fingerprint_v1 = Some("djE=".into());
        assert!(store
            .try_begin_with("cash", "RegisterCheck", 1, exact)
            .await?
            .is_some());
        // Наличные, которых сохранённый ответ не подтверждает, — конфликт.
        assert!(conflict(
            store
                .try_begin_with("e0", "RegisterCheck", 1, check_key(500.0, 0))
                .await
        ));
        // Сохранённый чек: другой тип чека или итог — конфликт, совпадение — повтор.
        assert!(conflict(
            store
                .try_begin_with("chk", "RegisterCheck", 1, check_key(100.0, 2))
                .await
        ));
        assert!(conflict(
            store
                .try_begin_with("chk", "RegisterCheck", 1, check_key(500.0, 0))
                .await
        ));
        assert!(store
            .try_begin_with("chk", "RegisterCheck", 1, check_key(100.0, 0))
            .await?
            .is_some());
        drop(store);
        cleanup(&path);
        Ok(())
    }

    // Ревью: обычный ответ АТОЛ не содержит сохранённого чека (`Check`), и TypeCheck не
    // сверялся — возврат на ту же сумму с IdCommand прежней продажи принимался за повтор.
    #[tokio::test]
    async fn legacy_replay_without_stored_check_confirms_type_check() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let atol_reply = |id: &str, qr: Option<&str>| {
            let mut r = CommandResponse::ok("RegisterCheck", id, 1);
            r.cash = Some(100.0);
            r.electronic_payment = Some(0.0);
            r.check_number = Some(7);
            r.qr_code = qr.map(str::to_string);
            r
        };
        let sale_qr = "t=20261223T2200&s=100.00&fn=999&i=7&fp=12345&n=1";
        let return_qr = "t=20261223T2200&s=100.00&fn=999&i=7&fp=12345&n=2";
        let lines = [
            legacy_line(
                "sale",
                &atol_reply("sale", Some(sale_qr)),
                Utc::now(),
                "djE=",
            ),
            legacy_line(
                "sale-noqr",
                &atol_reply("sale-noqr", None),
                Utc::now(),
                "djI=",
            ),
            legacy_line(
                "ret",
                &atol_reply("ret", Some(return_qr)),
                Utc::now(),
                "djM=",
            ),
            // Чек коррекции прихода: признак расчёта в QR тот же, что у прихода (n=1).
            legacy_line(
                "corr",
                &atol_reply("corr", Some(sale_qr)),
                Utc::now(),
                "djQ=",
            ),
        ];
        std::fs::write(&path, lines.join("\n") + "\n")?;
        let store = CommandStore::open(Some(path.clone()), 10)?;
        let conflict =
            |r: Result<Option<CommandRecord>>| matches!(r, Err(OpenKkmError::Conflict(_)));
        // Продажа в журнале версии 1, повтор того же IdCommand как возврат на ту же сумму.
        for id in ["sale", "sale-noqr"] {
            assert!(
                conflict(
                    store
                        .try_begin_with(id, "RegisterCheck", 1, check_key(100.0, 1))
                        .await
                ),
                "{id}"
            );
            assert!(conflict(
                store
                    .try_begin_with(id, "RegisterCheck", 1, check_key(100.0, 11))
                    .await
            ));
        }
        // Сохранён возврат (QR n=2), повтор как продажа — конфликт.
        assert!(conflict(
            store
                .try_begin_with("ret", "RegisterCheck", 1, check_key(100.0, 0))
                .await
        ));
        // Ревью: чек коррекции прихода (TypeCheck 2) и обычный приход (0) дают одинаковый
        // QR n=1 — без сохранённого Check запрос прихода по IdCommand коррекции получил бы
        // её результат. Без точного совпадения отпечатка версии 1 — конфликт.
        assert!(conflict(
            store
                .try_begin_with("corr", "RegisterCheck", 1, check_key(100.0, 0))
                .await
        ));
        for id in ["sale", "sale-noqr"] {
            assert!(
                conflict(
                    store
                        .try_begin_with(id, "RegisterCheck", 1, check_key(100.0, 0))
                        .await
                ),
                "{id}"
            );
        }
        // Тот же запрос байт в байт — повтор.
        for (id, fp) in [("sale", "djE="), ("sale-noqr", "djI="), ("corr", "djQ=")] {
            let mut exact = check_key(100.0, 0);
            exact.legacy.fingerprint_v1 = Some(fp.into());
            assert!(
                store
                    .try_begin_with(id, "RegisterCheck", 1, exact)
                    .await?
                    .is_some(),
                "{id}"
            );
        }
        drop(store);
        cleanup(&path);
        Ok(())
    }

    #[test]
    fn legacy_key_from_request_collects_all_sums() {
        let req = crate::api::CommandRequest {
            command: "RegisterCheck".into(),
            cash: Some(10.0),
            electronic_payment: Some(20.0),
            advance_payment: Some(1.0),
            credit: Some(2.0),
            cash_provision: Some(3.0),
            cash_less_type1: Some(0.5),
            type_check: Some(1),
            pay_by_processing: Some(true),
            ..Default::default()
        };
        let key = LegacyKey::from_request(&req, None);
        assert_eq!(key.cash, Some(1_000));
        assert_eq!(key.electronic_total, Some(2_050));
        assert_eq!(key.card_amount, Some(2_000));
        assert_eq!(key.advance_payment, Some(100));
        assert_eq!(key.credit, Some(200));
        assert_eq!(key.cash_provision, Some(300));
        assert_eq!(key.receipt_total, Some(3_650));
        assert_eq!(key.type_check, Some(1));
        let acq = crate::api::CommandRequest {
            command: "PayByPaymentCard".into(),
            amount: Some(5.0),
            cash: Some(1.0),
            ..Default::default()
        };
        let key = LegacyKey::from_request(&acq, None);
        assert_eq!(
            (key.amount, key.cash, key.receipt_total),
            (Some(500), None, None)
        );
    }

    // П.1: конфликт отпечатка — отдельный вид ошибки с понятным текстом.
    #[tokio::test]
    async fn conflict_is_distinguishable() -> TestResult {
        let store = CommandStore::open(None, 10)?;
        store
            .try_begin_with_fingerprint("c", "RegisterCheck", 1, Some("a".into()))
            .await?;
        let err = store
            .try_begin_with_fingerprint("c", "RegisterCheck", 1, Some("b".into()))
            .await
            .err()
            .ok_or("нет конфликта")?;
        let resp = CommandResponse::from_error("RegisterCheck", "c", 1, &err);
        assert_eq!(
            resp.error_kind.as_deref(),
            Some(crate::api::ERROR_KIND_CONFLICT)
        );
        assert_eq!(resp.status, ExecuteStatus::Error);
        assert!(!resp.indeterminate);
        assert!(resp.error.contains("Конфликт IdCommand"));
        Ok(())
    }

    // П.4: рестарт между одобрением банка и фискализацией.
    #[tokio::test]
    async fn acquiring_approved_survives_restart_as_indeterminate() -> TestResult {
        let path = path();
        let store = CommandStore::open(Some(path.clone()), 10)?;
        store
            .try_begin_with_fingerprint("pay", "RegisterCheck", 1, Some("f".into()))
            .await?;
        let proc_res = ProcessingResult {
            universal_id: "U-1".into(),
            rrn_code: "RRN-777".into(),
            amount: 100.0,
            ..Default::default()
        };
        store
            .record_stage(
                "pay",
                CommandStage::AcquiringApproved(serde_json::to_value(&proc_res)?),
            )
            .await?;
        drop(store);
        let reopened = CommandStore::open(Some(path.clone()), 10)?;
        for rec in [
            reopened.get("pay").ok_or("нет записи")?,
            reopened
                .try_begin_with_fingerprint("pay", "RegisterCheck", 1, Some("f".into()))
                .await?
                .ok_or("повтор не распознан")?,
        ] {
            let r = &rec.response;
            assert_eq!(r.status, ExecuteStatus::Run);
            assert!(r.indeterminate && r.requires_reconciliation);
            assert!(
                r.error.contains("оплата одобрена банком, чек не пробит"),
                "{}",
                r.error
            );
            assert_eq!(r.rrn_code.as_deref(), Some("RRN-777"));
            assert_eq!(r.universal_id.as_deref(), Some("U-1"));
            assert_eq!(
                r.rezult_processing.as_ref().map(|p| p.rrn_code.as_str()),
                Some("RRN-777")
            );
        }
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Ревью: выпущенная версия не сохраняла `Amount` в ответе внесения/выплаты наличных.
    /// Повтор старого IdCommand с другой суммой без совпадения отпечатка версии 1 получал
    /// чужой успех (внесение на другую сумму не выполнялось) — теперь это конфликт.
    #[tokio::test]
    async fn legacy_cash_operation_without_stored_amount_is_conflict() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut wal = String::new();
        for (id, cmd) in [("cash-in", "DepositingCash"), ("cash-out", "PaymentCash")] {
            let mut response = CommandResponse::ok(cmd, id, 1);
            response.check_number = Some(5);
            assert!(response.amount.is_none());
            wal.push_str(&legacy_line(id, &response, Utc::now(), "v1-fp"));
            wal.push('\n');
        }
        std::fs::write(&path, wal)?;
        let store = CommandStore::open(Some(path.clone()), 10)?;
        let key = |fp_v1: &str| BeginOptions {
            fingerprint: Some("novyi".into()),
            auto_id: false,
            legacy: LegacyKey {
                fingerprint_v1: Some(fp_v1.into()),
                amount: Some(50_000),
                ..Default::default()
            },
        };
        for (id, cmd) in [("cash-in", "DepositingCash"), ("cash-out", "PaymentCash")] {
            let replay = store.try_begin_with(id, cmd, 1, key("drugoi")).await;
            assert!(
                matches!(replay, Err(OpenKkmError::Conflict(_))),
                "{id}: {replay:?}"
            );
            // Тот же запрос байт в байт (совпал отпечаток версии 1) — сохранённый результат.
            let same = store.try_begin_with(id, cmd, 1, key("v1-fp")).await?;
            assert_eq!(same.and_then(|r| r.response.check_number), Some(5));
        }
        drop(store);
        cleanup(&path);
        Ok(())
    }

    /// Ревью: v0.6.12 сохраняла неизвестный исход (потеря ответа устройства, тайм-аут,
    /// `Indeterminate` драйвера, прерывание перезапуском) как `Status=2` без признаков, а
    /// неоднозначный сбой оплаты по карте — как обычную ошибку. После обновления такие
    /// записи должны стать «исход неизвестен, требуется сверка», явный отказ банка и
    /// отклонение до обращения к устройству — остаться ошибкой.
    #[tokio::test]
    async fn released_unknown_outcome_errors_become_indeterminate() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let at = Utc::now();
        let processing = |error: &str| {
            serde_json::json!({
                "Command": "PayByPaymentCard", "Status": 2, "Error": error, "UniversalID": "",
                "Amount": 150.0, "CardNumber": "", "ReceiptNumber": "", "RRNCode": "",
                "AuthorizationCode": "", "IdProcessing": "", "Slip": "",
                "PrintSlipOnTerminal": false, "TerminalID": "", "TransDate": ""
            })
        };
        // Строка журнала в формате v0.6.12: без fingerprint_version, ответ CommandResponse::error.
        let line = |id: &str, command: &str, error: &str, proc: Option<serde_json::Value>| {
            let mut response = serde_json::json!({
                "Command": command, "Error": error, "Warning": "", "Message": "",
                "Status": 2, "IdCommand": id, "NumDevice": 1,
            });
            if let (Some(p), Some(o)) = (proc, response.as_object_mut()) {
                o.insert("RezultProcessing".into(), p);
            }
            serde_json::json!({
                "id_command": id, "status": 2, "updated_at": at, "response": response,
                "fingerprint": format!("fp-{id}"), "stage": null, "target": [command, 1],
            })
        };
        let acq_fail = "Эквайринг перед печатью чека: Ошибка эквайрингового терминала (код 2): \
                        INPAS DualConnector вернул ошибку (errorcode=2): нет связи";
        let acq_decline = "Эквайринг перед печатью чека: INPAS отказ (код 05/16): ОТКАЗ \
                           [39=16, 15=05, 25=1]";
        let unknown = [
            // manager: ответ актора потерян.
            line(
                "no-reply",
                "PayByPaymentCard",
                "Исход операции неизвестен, требуется сверка: устройство не вернуло ответ",
                None,
            ),
            // manager: тайм-аут/транспорт обёрнуты в Indeterminate.
            line(
                "timeout",
                "RegisterCheck",
                "Исход операции неизвестен, проверьте состояние устройства: требуется сверка \
                 перед повтором. Тайм-аут операции (30000 мс): ответ ККТ",
                None,
            ),
            // Драйвер INPAS: тайм-аут подтверждения финансовой операции.
            line(
                "inpas-timeout",
                "ReturnPaymentByPaymentCard",
                "Исход операции неизвестен, проверьте состояние устройства: требуется сверка \
                 перед повтором. Исход операции неизвестен, проверьте состояние устройства: \
                 INPAS: истекло время ожидания подтверждения, требуется сверка",
                None,
            ),
            // Восстановление журнала v0.6.12 после перезапуска.
            line(
                "restart",
                "CloseShift",
                "Исход операции неизвестен, проверьте состояние устройства: выполнение \
                 прервано перезапуском сервера",
                None,
            ),
            // Сбой записи результата в журнал.
            line(
                "wal-fail",
                "DepositingCash",
                "Не удалось сохранить результат в журнале. Требуется сверка: диск полон",
                None,
            ),
            // Карта: неоднозначный статус терминала без кода отказа хоста.
            line(
                "card-53",
                "PayByPaymentCard",
                "Ошибка проведения транзакции: 53 - Операция прервана (host=) [39=53, 25=1]",
                None,
            ),
            line(
                "card-0",
                "CancelPaymentByPaymentCard",
                "INPAS операция отклонена (status=0, host=) [39=0, 25=4]",
                None,
            ),
            line(
                "sber",
                "PayByPaymentCard",
                "Сбербанк отклонил операцию (код 4134)",
                None,
            ),
            // Чек с оплатой картой: оплата не прошла без явного отказа банка.
            line(
                "check-acq",
                "RegisterCheck",
                acq_fail,
                Some(processing(acq_fail)),
            ),
        ];
        let still_error = [
            line(
                "declined-host",
                "PayByPaymentCard",
                "INPAS отказ (код 51/16): НЕДОСТАТОЧНО СРЕДСТВ [39=16, 15=51, 25=1]",
                None,
            ),
            line(
                "declined-16",
                "PayByPaymentCard",
                "Ошибка проведения транзакции: 16 - Отказано (host=05) [39=16, 15=05, 25=1]",
                None,
            ),
            line(
                "invalid",
                "PayByPaymentCard",
                "Некорректные параметры команды: сумма оплаты должна быть больше нуля",
                None,
            ),
            line(
                "kkt-error",
                "RegisterCheck",
                "Ошибка ККТ (код 68): нет бумаги",
                None,
            ),
            line(
                "read-only",
                "GetDataKKT",
                "Исход операции неизвестен, требуется сверка: устройство не вернуло ответ",
                None,
            ),
            line(
                "check-declined",
                "RegisterCheck",
                acq_decline,
                Some(processing(acq_decline)),
            ),
        ];
        // Запись текущей версии журнала не переклассифицируется.
        let mut current = line(
            "current",
            "PayByPaymentCard",
            "Сбербанк отклонил операцию (код 4134)",
            None,
        );
        if let Some(o) = current.as_object_mut() {
            o.insert("fingerprint_version".into(), FINGERPRINT_VERSION.into());
        }
        let wal: String = unknown
            .iter()
            .chain(still_error.iter())
            .chain(std::iter::once(&current))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&path, wal)?;
        for _ in 0..2 {
            let store = CommandStore::open(Some(path.clone()), 50)?;
            for id in [
                "no-reply",
                "timeout",
                "inpas-timeout",
                "restart",
                "wal-fail",
                "card-53",
                "card-0",
                "sber",
                "check-acq",
            ] {
                let rec = store.get(id).ok_or("нет записи")?;
                let r = &rec.response;
                assert_eq!(rec.status, ExecuteStatus::Run, "{id}");
                assert!(r.indeterminate && r.requires_reconciliation, "{id}: {r:?}");
                assert!(
                    r.error.starts_with("Исход операции неизвестен"),
                    "{id}: {}",
                    r.error
                );
            }
            assert!(store.get("sber").is_some_and(|r| r
                .response
                .error
                .contains("Исходная ошибка: Сбербанк отклонил")));
            for id in [
                "declined-host",
                "declined-16",
                "invalid",
                "kkt-error",
                "read-only",
                "check-declined",
                "current",
            ] {
                let rec = store.get(id).ok_or("нет записи")?;
                assert_eq!(rec.status, ExecuteStatus::Error, "{id}");
                assert!(!rec.response.indeterminate, "{id}");
            }
            drop(store);
        }
        cleanup(&path);
        Ok(())
    }

    /// Строка журнала v0.6.12 (без fingerprint_version) с ответом `CommandResponse::error`.
    fn released_error_line(id: &str, command: &str, error: &str) -> serde_json::Value {
        serde_json::json!({
            "id_command": id, "status": 2, "updated_at": Utc::now(),
            "response": {
                "Command": command, "Error": error, "Warning": "", "Message": "",
                "Status": 2, "IdCommand": id, "NumDevice": 1,
            },
            "fingerprint": format!("fp-{id}"), "stage": null, "target": [command, 1],
        })
    }

    fn assert_recovered(path: &Path, indeterminate: &[&str], error: &[&str]) -> TestResult {
        for _ in 0..2 {
            let store = CommandStore::open(Some(path.to_path_buf()), 50)?;
            for id in indeterminate {
                let rec = store.get(id).ok_or("нет записи")?;
                let r = &rec.response;
                assert_eq!(rec.status, ExecuteStatus::Run, "{id}: {}", r.error);
                assert!(r.indeterminate && r.requires_reconciliation, "{id}: {r:?}");
                assert!(r.error.contains("Исходная ошибка:"), "{id}: {}", r.error);
            }
            for id in error {
                let rec = store.get(id).ok_or("нет записи")?;
                assert_eq!(rec.status, ExecuteStatus::Error, "{id}");
                assert!(!rec.response.indeterminate, "{id}");
            }
            drop(store);
        }
        Ok(())
    }

    /// Ревью: v0.6.12 записывала противоречивый ответ INPAS (39=1 и 15=51, 39=16 и 15=00)
    /// как «INPAS отказ (код 51/1)». Это не подтверждённый отказ: по правилам драйвера
    /// исход неизвестен. Отказом остаётся только пара, где и статус, и код хоста — отказ.
    #[tokio::test]
    async fn released_contradictory_inpas_reply_is_indeterminate() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lines = [
            released_error_line(
                "c-1-51",
                "PayByPaymentCard",
                "INPAS отказ (код 51/1): НЕДОСТАТОЧНО СРЕДСТВ [39=1, 15=51, 25=1]",
            ),
            released_error_line(
                "c-16-00",
                "PayByPaymentCard",
                "Ошибка проведения транзакции: 16 - Отказано (host=00) [39=16, 15=00, 25=1]",
            ),
            released_error_line(
                "c-17-05",
                "ReturnPaymentByPaymentCard",
                "INPAS отказ (код 05/17): ОТКАЗ [39=17, 15=05, 25=29]",
            ),
            released_error_line(
                "c-unknown-status",
                "PayByPaymentCard",
                "INPAS операция отклонена (status=99, host=51) [39=99, 15=51, 25=1]",
            ),
            released_error_line(
                "c-no-status",
                "PayByPaymentCard",
                "INPAS отказ (код 51/): ОТКАЗ [15=51, 25=1]",
            ),
            released_error_line(
                "c-check",
                "RegisterCheck",
                "Эквайринг перед печатью чека: INPAS отказ (код 51/1): ОТКАЗ [39=1, 15=51, 25=1]",
            ),
            released_error_line(
                "d-16-51",
                "PayByPaymentCard",
                "INPAS отказ (код 51/16): НЕДОСТАТОЧНО СРЕДСТВ [39=16, 15=51, 25=1]",
            ),
            released_error_line(
                "c-53-nohost",
                "PayByPaymentCard",
                "INPAS отказ (код /53): ОПЕРАЦИЯ ПРЕРВАНА [39=53, 25=1]",
            ),
            released_error_line(
                "c-34-nohost",
                "PayByPaymentCard",
                "Ошибка проведения транзакции: 34 - Нет соединения с хостом банка (host=) \
                 [39=34, 25=1]",
            ),
            released_error_line(
                "d-16-05",
                "PayByPaymentCard",
                "Ошибка проведения транзакции: 16 - Отказано (host=05) [39=16, 15=05, 25=1]",
            ),
            released_error_line(
                "d-check",
                "RegisterCheck",
                "Эквайринг перед печатью чека: INPAS отказ (код 05/16): ОТКАЗ [39=16, 15=05, 25=1]",
            ),
        ];
        // У чека с оплатой ошибка эквайринга дублируется в RezultProcessing.
        let mut lines = lines.to_vec();
        for line in &mut lines {
            let Some(r) = line.get_mut("response").and_then(|r| r.as_object_mut()) else {
                continue;
            };
            if r.get("Command").and_then(|c| c.as_str()) == Some("RegisterCheck") {
                let error = r.get("Error").cloned().unwrap_or_default();
                r.insert(
                    "RezultProcessing".into(),
                    serde_json::json!({
                        "Command": "PayByPaymentCard", "Status": 2, "Error": error,
                        "UniversalID": "", "Amount": 150.0, "CardNumber": "",
                        "ReceiptNumber": "", "RRNCode": "", "AuthorizationCode": "",
                        "IdProcessing": "", "Slip": "", "PrintSlipOnTerminal": false,
                        "TerminalID": "", "TransDate": ""
                    }),
                );
            }
        }
        let wal: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&path, wal)?;
        assert_recovered(
            &path,
            &[
                "c-1-51",
                "c-16-00",
                "c-17-05",
                "c-unknown-status",
                "c-no-status",
                "c-check",
                "c-53-nohost",
                "c-34-nohost",
            ],
            &["d-16-51", "d-16-05", "d-check"],
        )?;
        cleanup(&path);
        Ok(())
    }

    /// Ревью: v0.6.12 сохраняла сбой обмена с ККТ после отправки фискальной команды
    /// (ошибка LRC Штрих-М, разрыв соединения, тайм-аут, сбой задачи драйвера) как обычную
    /// ошибку — учётная система повторила бы чек или внесение с новым IdCommand. Для
    /// фискальных и денежных команд такой исход неизвестен; ошибкой остаются отклонение
    /// до отправки и явный код ошибки ККТ, а у команд только для чтения — любая ошибка.
    #[tokio::test]
    async fn released_transport_errors_of_fiscal_commands_are_indeterminate() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lrc = "Ошибка протокола (ShtrihM): Ошибка LRC кадра Штрих-М: получено 0x1A, \
                   ожидалось 0x2B";
        let eof = "Ошибка транспорта (COM3@115200): Соединение разорвано удаленной стороной \
                   (EOF после 0/1 байт)";
        let timeout = "Тайм-аут операции (10000 мс): ответ ККТ";
        let internal = "Внутренняя ошибка: Сбой задачи АТОЛ DTO10: task panicked";
        let lines = [
            released_error_line("lrc-check", "RegisterCheck", lrc),
            released_error_line("eof-deposit", "DepositingCash", eof),
            released_error_line("timeout-payment", "PaymentCash", timeout),
            released_error_line("lrc-open", "OpenShift", lrc),
            released_error_line("eof-close", "CloseShift", eof),
            released_error_line("internal-reg", "KkmRegOfd", internal),
            released_error_line("eof-card", "PayByPaymentCard", eof),
            released_error_line(
                "kkt-code",
                "RegisterCheck",
                "Ошибка ККТ (код 68): нет бумаги",
            ),
            released_error_line(
                "invalid",
                "DepositingCash",
                "Некорректные параметры команды: Amount должен быть больше нуля",
            ),
            released_error_line("read-only", "GetDataKKT", lrc),
            released_error_line("x-report", "XReport", eof),
        ];
        let wal: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&path, wal)?;
        assert_recovered(
            &path,
            &[
                "lrc-check",
                "eof-deposit",
                "timeout-payment",
                "lrc-open",
                "eof-close",
                "internal-reg",
                "eof-card",
            ],
            &["kkt-code", "invalid", "read-only", "x-report"],
        )?;
        cleanup(&path);
        Ok(())
    }

    /// Все команды, которые принимает v0.6.12 (включая составные и переименованные
    /// обработчиком сервера), и признак «может менять фискальное или денежное состояние»:
    /// повтор такой команды после неизвестного исхода даёт второй фискальный документ или
    /// второе движение денег.
    const RELEASED_COMMANDS: &[(&str, bool)] = &[
        ("List", false),
        ("GetServerData", false),
        ("GetRezult", false),
        ("GetGoodCodeData", false),
        ("ValidationMarkingCode", false),
        ("OnOffUnut", false),
        // Составная: CloseShift на ККТ + Settlement на терминале, ответ CloseShift
        // переименован в CloseShiftWithSettlement.
        ("CloseShiftWithSettlement", true),
        // Нефискальная печать (PrintDocument с IsFiscalCheck=false), ответ переименован.
        ("PrintSlip", false),
        ("PrintSbpQr", false),
        ("RegisterCheck", true),
        ("PrintDocument", false),
        ("OpenShift", true),
        ("CloseShift", true),
        ("XReport", false),
        ("ReportX", false),
        ("OfdReport", false),
        ("GetDataKKT", false),
        ("GetCounters", false),
        ("GetDataCheck", false),
        ("OpenCashDrawer", false),
        ("PrintOpenCashDrawer", false),
        ("DepositingCash", true),
        ("PaymentCash", true),
        ("CancelOpenedCheck", false),
        ("ClearCheck", false),
        ("GetLineLength", false),
        ("PrintLineLength", false),
        ("KkmRegOfd", true),
        ("RestartKKT", false),
        ("DeviceTest", false),
        ("GetWeight", false),
        ("GetDataWeight", false),
        ("ReadBarcode", false),
        ("GetBarcode", false),
        ("PrintSlipOnTerminal", false),
        ("PayByPaymentCard", true),
        ("ReturnPaymentByPaymentCard", true),
        ("CancelPaymentByPaymentCard", true),
        ("Settlement", false),
        ("TerminalReport", false),
        ("AuthorisationByPaymentCard", true),
        ("AuthConfirmationByPaymentCard", true),
        ("CancelAuthorisationByPaymentCard", true),
        ("DoAdditionalAction", false),
        ("EmergencyReversal", true),
        ("TransactionDetails", false),
        ("PlugAndPlay", false),
    ];

    /// Ревью: каждая команда выпущенной версии, меняющая фискальное или денежное
    /// состояние, — в списке фискальных или денежных; команды только для чтения — нет.
    #[test]
    fn every_released_state_changing_command_is_classified() {
        for &(command, changes_state) in RELEASED_COMMANDS {
            let fiscal = legacy_fiscal_command(command);
            let card = legacy_card_money_command(command);
            assert_eq!(fiscal || card, changes_state, "{command}");
            assert!(!(fiscal && card), "{command} в обоих списках");
            if changes_state {
                assert!(!legacy_read_only_command(command), "{command}");
            }
        }
        for command in LEGACY_FISCAL_COMMANDS
            .iter()
            .chain(LEGACY_CARD_MONEY_COMMANDS)
        {
            assert!(
                RELEASED_COMMANDS.iter().any(|&(c, s)| c == *command && s),
                "{command} нет в списке команд выпущенной версии"
            );
        }
    }

    /// Ревью: v0.6.12 выполняла CloseShiftWithSettlement как CloseShift на ККТ и
    /// переименовывала ответ. Сбой обмена с ККТ после отправки закрытия смены сохранялся как
    /// `Status=2` — повтор закрыл бы следующую смену. Исход неизвестен. Ошибка ККТ с кодом
    /// остаётся ошибкой, даже если затем не удалась сверка итогов на терминале (её повтор
    /// безопасен).
    #[tokio::test]
    async fn released_close_shift_with_settlement_exchange_failure_is_indeterminate() -> TestResult
    {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lrc = "Ошибка протокола (ShtrihM): Ошибка LRC кадра Штрих-М: получено 0x1A, \
                   ожидалось 0x2B";
        let eof = "Ошибка транспорта (COM3@115200): Соединение разорвано удаленной стороной";
        let settlement_eof = format!("Ошибка сверки итогов на терминале: {eof}");
        let lines = [
            released_error_line("cs-lrc", "CloseShiftWithSettlement", lrc),
            released_error_line(
                "cs-eof-both",
                "CloseShiftWithSettlement",
                &format!("{eof} | {settlement_eof}"),
            ),
            released_error_line(
                "cs-kkt-code",
                "CloseShiftWithSettlement",
                &format!("Ошибка ККТ (код 22): смена не открыта | {settlement_eof}"),
            ),
            released_error_line("settle-eof", "Settlement", eof),
            released_error_line("sbp-lrc", "PrintSbpQr", lrc),
        ];
        let wal: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&path, wal)?;
        assert_recovered(
            &path,
            &["cs-lrc", "cs-eof-both"],
            &["cs-kkt-code", "settle-eof", "sbp-lrc"],
        )?;
        cleanup(&path);
        Ok(())
    }

    /// Ревью: выпущенная версия сохраняла одобренную оплату с неудачной фискализацией как
    /// `Status=2` с этапом `AcquiringApproved` (или, если этап записать не удалось, — с
    /// данными одобрения в ответе). После обновления GetRezult должен вернуть «исход
    /// неизвестен» (Status=1), а не «ошибка», иначе 1С повторит оплату с новым IdCommand.
    #[tokio::test]
    async fn released_error_with_approved_payment_becomes_indeterminate() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let at = Utc::now();
        let processing = serde_json::json!({
            "Command": "PayByPaymentCard", "Status": 0, "UniversalID": "U-612",
            "Amount": 150.0, "CardNumber": "****1234", "ReceiptNumber": "77",
            "RRNCode": "RRN-612", "AuthorizationCode": "AUTH-1", "IdProcessing": "",
            "Slip": "", "PrintSlipOnTerminal": false, "TerminalID": "T-1", "TransDate": ""
        });
        let warning = "ВНИМАНИЕ: Оплата по карте прошла (RRN: RRN-612, UniversalID: U-612), \
                       фискализация не подтверждена. Не повторяйте оплату до сверки с терминалом!";
        let response = |id: &str, error: &str| {
            serde_json::json!({
                "Command": "RegisterCheck", "Error": error, "Warning": warning, "Message": "",
                "Status": 2, "IdCommand": id, "NumDevice": 1, "UniversalID": "U-612",
                "CardNumber": "****1234", "ReceiptNumber": "77", "RRNCode": "RRN-612",
                "AuthorizationCode": "AUTH-1", "TerminalID": "T-1",
                "RezultProcessing": processing,
            })
        };
        // Строки журнала в формате выпущенной версии: без fingerprint_version.
        let lines = [
            serde_json::json!({
                "id_command": "pay-staged", "status": 2, "updated_at": at,
                "response": response("pay-staged", "ККТ: нет бумаги"),
                "fingerprint": "fp-old", "stage": {"AcquiringApproved": processing},
                "target": ["RegisterCheck", 1],
            }),
            serde_json::json!({
                "id_command": "pay-nostage", "status": 2, "updated_at": at,
                "response": response("pay-nostage", "Оплата одобрена, запись в журнал не удалась"),
                "fingerprint": "fp-old2", "stage": null, "target": ["RegisterCheck", 1],
            }),
            serde_json::json!({
                "id_command": "plain-error", "status": 2, "updated_at": at,
                "response": {"Command": "RegisterCheck", "Error": "ККТ: нет бумаги",
                    "Warning": "", "Message": "", "Status": 2, "IdCommand": "plain-error",
                    "NumDevice": 1},
                "fingerprint": "fp-old3", "stage": null, "target": ["RegisterCheck", 1],
            }),
        ];
        let wal: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&path, wal)?;
        for _ in 0..2 {
            let store = CommandStore::open(Some(path.clone()), 10)?;
            for id in ["pay-staged", "pay-nostage"] {
                let rec = store.get(id).ok_or("нет записи")?;
                let r = &rec.response;
                assert_eq!(rec.status, ExecuteStatus::Run, "{id}");
                assert_eq!(r.status, ExecuteStatus::Run, "{id}");
                assert!(r.indeterminate && r.requires_reconciliation, "{id}: {r:?}");
                assert!(
                    r.error.contains("оплата одобрена банком"),
                    "{id}: {}",
                    r.error
                );
                assert_eq!(r.rrn_code.as_deref(), Some("RRN-612"));
                assert_eq!(r.universal_id.as_deref(), Some("U-612"));
                assert_eq!(
                    r.rezult_processing.as_ref().map(|p| p.rrn_code.as_str()),
                    Some("RRN-612")
                );
                assert!(r.warning.contains("Не повторяйте оплату"));
            }
            assert!(store
                .get("pay-staged")
                .is_some_and(|r| r.response.error.contains("нет бумаги")));
            // Ошибка без признаков списания остаётся ошибкой.
            let plain = store.get("plain-error").ok_or("нет записи")?;
            assert_eq!(plain.status, ExecuteStatus::Error);
            assert!(!plain.response.indeterminate);
            drop(store);
        }
        cleanup(&path);
        Ok(())
    }

    /// Ревью: сохранённый «исход неизвестен» после перезапуска не считается прерванной
    /// командой — исходная причина и поля ответа не перетираются.
    #[tokio::test]
    async fn stored_indeterminate_keeps_reason_after_restart() -> TestResult {
        let path = path();
        let store = CommandStore::open(Some(path.clone()), 10)?;
        for (id, stage) in [("ind-plain", false), ("ind-stage", true)] {
            store
                .try_begin_with_fingerprint(id, "RegisterCheck", 1, Some("f".into()))
                .await?;
            if stage {
                let proc_res = ProcessingResult {
                    rrn_code: "RRN-1".into(),
                    amount: 10.0,
                    ..Default::default()
                };
                store
                    .record_stage(
                        id,
                        CommandStage::AcquiringApproved(serde_json::to_value(&proc_res)?),
                    )
                    .await?;
            }
            let mut unknown = CommandResponse::ok("RegisterCheck", id, 1);
            unknown.check_number = Some(42);
            unknown.mark_indeterminate("АТОЛ: сверьте вручную ФД №42");
            store.update(id, unknown).await?;
        }
        drop(store);
        for _ in 0..2 {
            let reopened = CommandStore::open(Some(path.clone()), 10)?;
            for id in ["ind-plain", "ind-stage"] {
                let r = reopened.get(id).ok_or("нет записи")?.response;
                assert_eq!(r.status, ExecuteStatus::Run);
                assert!(r.indeterminate);
                assert_eq!(r.error, "АТОЛ: сверьте вручную ФД №42", "{id}");
                assert_eq!(r.check_number, Some(42));
            }
            drop(reopened);
        }
        cleanup(&path);
        Ok(())
    }

    /// Ревью: для записи прежней версии журнала возврат/отмена/подтверждение и чек
    /// не прихода без совпадения отпечатка версии 1 — всегда конфликт, даже при совпадении
    /// сумм в окне сверки (исходная операция по суммам не сверяется).
    #[tokio::test]
    async fn legacy_refund_without_v1_match_is_conflict() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut lines = Vec::new();
        for cmd in [
            "ReturnPaymentByPaymentCard",
            "CancelPaymentByPaymentCard",
            "AuthConfirmationByPaymentCard",
            "CancelAuthorisationByPaymentCard",
            "EmergencyReversal",
            "PayByPaymentCard",
        ] {
            let mut acq = CommandResponse::ok(cmd, cmd, 2);
            acq.amount = Some(50.0);
            lines.push(legacy_line(cmd, &acq, Utc::now(), "djE="));
        }
        let mut ret = CommandResponse::ok("RegisterCheck", "legacy-ret", 1);
        ret.electronic_payment = Some(100.0);
        ret.check = Some(crate::api::StoredCheck {
            type_check: 1,
            electronic_payment: 100.0,
            amount: 100.0,
            ..Default::default()
        });
        lines.push(legacy_line("legacy-ret", &ret, Utc::now(), "cmV0"));
        std::fs::write(&path, lines.join("\n") + "\n")?;
        let store = CommandStore::open(Some(path.clone()), 10)?;
        let acq_key = |fp: Option<&str>| BeginOptions {
            legacy: LegacyKey {
                amount: Some(5_000),
                fingerprint_v1: fp.map(str::to_string),
                ..Default::default()
            },
            ..Default::default()
        };
        for cmd in [
            "ReturnPaymentByPaymentCard",
            "CancelPaymentByPaymentCard",
            "AuthConfirmationByPaymentCard",
            "CancelAuthorisationByPaymentCard",
            "EmergencyReversal",
        ] {
            assert!(
                matches!(
                    store
                        .try_begin_with(cmd, cmd, 2, acq_key(Some("drugoi")))
                        .await,
                    Err(OpenKkmError::Conflict(_))
                ),
                "{cmd}"
            );
            // Тот же запрос байт в байт (совпал отпечаток версии 1) — сохранённый результат.
            assert!(store
                .try_begin_with(cmd, cmd, 2, acq_key(Some("djE=")))
                .await?
                .is_some());
        }
        // Оплата сверяется по сумме, как прежде.
        assert!(store
            .try_begin_with("PayByPaymentCard", "PayByPaymentCard", 2, acq_key(None))
            .await?
            .is_some());
        // Чек возврата прихода (TypeCheck 1) с теми же суммами — конфликт.
        let ret_key = BeginOptions {
            legacy: LegacyKey {
                electronic_total: Some(10_000),
                receipt_total: Some(10_000),
                type_check: Some(1),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            store
                .try_begin_with("legacy-ret", "RegisterCheck", 1, ret_key)
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        drop(store);
        cleanup(&path);
        Ok(())
    }

    /// Часы переведены назад: записи журнала датированы «будущим» (часы спешили), новые
    /// команды — текущим временем. Порядок вытеснения — по порядку записи в журнал, а не по
    /// времени: новая оплата не становится «самой старой» и не вытесняется раньше прежних,
    /// в том числе после перезапуска (номер восстанавливается из журнала).
    #[tokio::test]
    async fn eviction_order_ignores_clock_set_back() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let ahead = Utc::now() + chrono::TimeDelta::days(1);
        let lines: Vec<String> = ["old-1", "old-2"]
            .into_iter()
            .map(|id| {
                let r = CommandResponse::ok("RegisterCheck", id, 1);
                legacy_line(id, &r, ahead, "djE=")
            })
            .collect();
        std::fs::write(&path, lines.join("\n") + "\n")?;
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, 2)?;
        for id in ["pay-new-1", "pay-new-2"] {
            store.try_begin(id, "PayByPaymentCard", 1).await?;
            store
                .update(id, CommandResponse::ok("PayByPaymentCard", id, 1))
                .await?;
        }
        assert!(store.get("pay-new-1").is_some(), "новая оплата вытеснена");
        assert!(store.get("pay-new-2").is_some());
        assert!(store.get("old-1").is_none());
        assert!(store.get("old-2").is_none());
        drop(store);
        let reopened = CommandStore::open_with_retention(Some(path.clone()), 10, 2)?;
        reopened
            .try_begin("pay-new-3", "PayByPaymentCard", 1)
            .await?;
        reopened
            .update(
                "pay-new-3",
                CommandResponse::ok("PayByPaymentCard", "pay-new-3", 1),
            )
            .await?;
        assert!(reopened.get("pay-new-1").is_none());
        assert!(reopened.get("pay-new-2").is_some(), "после перезапуска");
        assert!(reopened.get("pay-new-3").is_some());
        let recent: Vec<String> = reopened
            .recent(10)
            .into_iter()
            .map(|r| r.id_command)
            .collect();
        assert_eq!(recent.first().map(String::as_str), Some("pay-new-3"));
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    // П.14а: завершённые записи вытесняются из памяти и файла, незавершённые — никогда.
    #[tokio::test]
    async fn completed_entries_are_evicted_but_pending_are_kept() -> TestResult {
        let path = path();
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, 3)?;
        store.try_begin("pending", "RegisterCheck", 1).await?;
        let mut unknown = CommandResponse::ok("RegisterCheck", "unknown", 1);
        unknown.mark_indeterminate("нет ответа");
        store.try_begin("unknown", "RegisterCheck", 1).await?;
        store.update("unknown", unknown).await?;
        for i in 0..50 {
            let id = format!("done-{i}");
            store.try_begin(&id, "RegisterCheck", 1).await?;
            store
                .update(&id, CommandResponse::ok("RegisterCheck", &id, 1))
                .await?;
        }
        // Две защищённые записи сверх лимита и три последние завершённые.
        assert_eq!(store.len(), 5);
        assert!(store.get("pending").is_some());
        assert!(store.get("unknown").is_some());
        for i in 47..50 {
            assert!(store.get(&format!("done-{i}")).is_some(), "done-{i}");
        }
        assert!(store.get("done-46").is_none());
        assert!(store.get("done-0").is_none());
        drop(store);
        let reopened = CommandStore::open_with_retention(Some(path.clone()), 10, 3)?;
        assert_eq!(reopened.len(), 5);
        assert!(reopened.get("done-47").is_some());
        assert!(reopened
            .get("pending")
            .is_some_and(|r| r.response.indeterminate));
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Ревью: защищённые записи учитывались в общем лимите — одна старая незавершённая
    /// команда вытесняла завершённую внутри окна дедупликации (повтор её IdCommand
    /// выполнился бы второй раз). Теперь последние `retention` завершённых хранятся всегда.
    #[tokio::test]
    async fn protected_entries_do_not_shrink_dedup_window() -> TestResult {
        let path = path();
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, 3)?;
        store.try_begin("old-pending", "RegisterCheck", 1).await?;
        for id in ["c1", "c2", "c3"] {
            done(&store, id, id, false).await?;
        }
        for id in ["c1", "c2", "c3"] {
            assert!(store.get(id).is_some(), "{id} вытеснена внутри окна");
            assert!(store
                .try_begin_with_fingerprint(id, "PayByPaymentCard", 1, Some(id.into()))
                .await?
                .is_some_and(|r| r.status == ExecuteStatus::Ok));
        }
        done(&store, "c4", "c4", false).await?;
        assert!(store.get("c1").is_none(), "за пределами окна вытесняется");
        assert!(store.get("old-pending").is_some());
        drop(store);
        let reopened = CommandStore::open_with_retention(Some(path.clone()), 10, 3)?;
        for id in ["c2", "c3", "c4", "old-pending"] {
            assert!(reopened.get(id).is_some(), "{id} после перезапуска");
        }
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Ревью: защищённые записи не вытесняются; при достижении жёсткого предела новая
    /// команда отклоняется с понятной ошибкой, а не вытесняет записи молча.
    #[tokio::test]
    async fn protected_limit_rejects_new_commands() -> TestResult {
        let store = CommandStore::open_with_limits(None, 10, 3, 2)?;
        store.try_begin("p1", "RegisterCheck", 1).await?;
        store.try_begin("p2", "RegisterCheck", 1).await?;
        let err = store.try_begin("p3", "RegisterCheck", 1).await;
        assert!(
            matches!(&err, Err(OpenKkmError::Storage(m)) if m.contains("Журнал команд переполнен")),
            "{err:?}"
        );
        assert!(store.get("p3").is_none());
        // Повтор уже зарегистрированной команды по-прежнему получает её запись.
        assert!(store.try_begin("p1", "RegisterCheck", 1).await?.is_some());
        // После завершения одной из команд новые снова принимаются.
        store
            .update("p1", CommandResponse::ok("RegisterCheck", "p1", 1))
            .await?;
        assert!(store.try_begin("p3", "RegisterCheck", 1).await?.is_none());
        assert!(store.get("p1").is_some() && store.get("p2").is_some());
        Ok(())
    }

    // П.14а: компактизация удаляет вытесненные записи из файла.
    #[tokio::test]
    async fn compaction_drops_evicted_lines_from_file() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut wal = String::new();
        for i in 0..1100 {
            let id = format!("c-{i}");
            let rec = CommandRecord {
                id_command: id.clone(),
                status: ExecuteStatus::Ok,
                updated_at: Utc::now(),
                response: CommandResponse::ok("Pay", &id, 1),
            };
            wal.push_str(&serde_json::to_string(&rec)?);
            wal.push('\n');
        }
        std::fs::write(&path, wal)?;
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, 5)?;
        assert_eq!(store.len(), 5);
        store
            .update("new", CommandResponse::ok("Pay", "new", 1))
            .await?;
        let content = std::fs::read_to_string(&path)?;
        assert_eq!(content.lines().count(), 5, "файл не сжат");
        assert!(!content.contains("\"c-0\""));
        assert!(content.contains("\"new\""));
        drop(store);
        cleanup(&path);
        Ok(())
    }

    // П.14в: второй процесс (второй экземпляр) с тем же data_dir получает понятную ошибку.
    #[tokio::test]
    async fn second_instance_with_same_data_dir_is_rejected() -> TestResult {
        let path = path();
        let first = CommandStore::open(Some(path.clone()), 10)?;
        let second = CommandStore::open(Some(path.clone()), 10);
        assert!(
            matches!(&second, Err(OpenKkmError::Storage(s)) if s.contains("другим процессом")),
            "{:?}",
            second.err()
        );
        drop(first);
        assert!(CommandStore::open(Some(path.clone()), 10).is_ok());
        cleanup(&path);
        Ok(())
    }

    // Медленная остановка прежнего экземпляра: новый ждёт освобождения WAL, а не падает.
    #[test]
    fn new_instance_waits_for_slow_previous_instance() -> TestResult {
        let path = path();
        let first = CommandStore::open(Some(path.clone()), 10)?;
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(700));
            drop(first);
        });
        let waited = wait_for_process_lock(
            &path,
            std::time::Duration::from_secs(10),
            std::time::Duration::from_millis(50),
        )?;
        assert!(
            waited >= std::time::Duration::from_millis(500),
            "{waited:?}"
        );
        assert!(CommandStore::open(Some(path.clone()), 10).is_ok());
        let _ = releaser.join();
        cleanup(&path);
        Ok(())
    }

    #[test]
    fn wait_for_lock_gives_up_after_limit() -> TestResult {
        let path = path();
        let first = CommandStore::open(Some(path.clone()), 10)?;
        let res = wait_for_process_lock(
            &path,
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(20),
        );
        assert!(
            matches!(&res, Err(OpenKkmError::Storage(s)) if s.contains("другим процессом")),
            "{res:?}"
        );
        drop(first);
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(WAL_FILE_NAME)
        );
        cleanup(&path);
        Ok(())
    }

    // Признак автоматического IdCommand хранится в журнале и переживает перезапуск
    // и последующее обновление результата.
    #[tokio::test]
    async fn auto_id_flag_survives_restart() -> TestResult {
        let path = path();
        let store = CommandStore::open(Some(path.clone()), 10)?;
        let auto = BeginOptions {
            fingerprint: Some("fp-auto".into()),
            auto_id: true,
            ..Default::default()
        };
        store.try_begin_with("auto-1", "Pay", 1, auto).await?;
        store
            .update("auto-1", CommandResponse::ok("Pay", "auto-1", 1))
            .await?;
        store
            .try_begin_with_fingerprint("manual", "Pay", 1, Some("fp-manual".into()))
            .await?;
        drop(store);
        let reopened = CommandStore::open(Some(path.clone()), 10)?;
        let records = reopened.auto_id_records();
        assert_eq!(records.len(), 1);
        let rec = records.first().ok_or("нет записи")?;
        assert_eq!(rec.fingerprint, "fp-auto");
        assert_eq!(rec.record.id_command, "auto-1");
        assert_eq!(rec.record.status, ExecuteStatus::Ok);
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    // П.14б: журнал не блокирует async-поток (работает в current_thread-рантайме и параллельно).
    #[tokio::test]
    async fn concurrent_writes_are_serialized() -> TestResult {
        let path = path();
        let store = Arc::new(CommandStore::open(Some(path.clone()), 100)?);
        let mut tasks = Vec::new();
        for i in 0..20 {
            let s = Arc::clone(&store);
            tasks.push(tokio::spawn(async move {
                s.try_begin(&format!("p-{i}"), "Pay", 1).await
            }));
        }
        for t in tasks {
            t.await??;
        }
        drop(store);
        let reopened = CommandStore::open(Some(path.clone()), 100)?;
        assert_eq!(reopened.len(), 20);
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Псевдоним IdCommand повтора: возвращает актуальную запись исходной команды, не
    /// попадает в историю, ссылается только на исходную команду и сохраняется в журнале.
    #[tokio::test]
    async fn alias_resolves_to_original_and_survives_reopen() -> TestResult {
        let path = path();
        {
            let store = CommandStore::open(Some(path.clone()), 100)?;
            store.try_begin("orig", "RegisterCheck", 1).await?;
            store.register_alias("rep-1", "orig").await?;
            // Псевдоним псевдонима ссылается на исходную команду.
            store.register_alias("rep-2", "rep-1").await?;
            let mut done = CommandResponse::ok("RegisterCheck", "orig", 1);
            done.check_number = Some(7);
            store.update("orig", done).await?;
            for id in ["rep-1", "rep-2"] {
                let rec = store.get(id).ok_or("нет псевдонима")?;
                assert_eq!(rec.id_command, "orig");
                assert_eq!(rec.status, ExecuteStatus::Ok);
                assert_eq!(rec.response.check_number, Some(7));
            }
            assert_eq!(
                store.get_entry("rep-2")?.and_then(|e| e.alias_of),
                None,
                "возвращается запись исходной команды"
            );
            assert!(store.recent(10).iter().all(|r| r.id_command == "orig"));
            // Существующая запись не заменяется псевдонимом.
            store.register_alias("orig", "rep-1").await?;
            assert_eq!(store.get("orig").map(|r| r.status), Some(ExecuteStatus::Ok));
        }
        let reopened = CommandStore::open(Some(path.clone()), 100)?;
        let rec = reopened.get("rep-2").ok_or("псевдоним не сохранён")?;
        assert_eq!(rec.id_command, "orig");
        assert_eq!(rec.response.check_number, Some(7));
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    async fn done(store: &CommandStore, id: &str, fp: &str, auto_id: bool) -> TestResult {
        let opts = BeginOptions {
            fingerprint: Some(fp.into()),
            auto_id,
            ..Default::default()
        };
        store
            .try_begin_with(id, "PayByPaymentCard", 1, opts)
            .await?;
        store
            .update(id, CommandResponse::ok("PayByPaymentCard", id, 1))
            .await?;
        Ok(())
    }

    async fn alias(store: &CommandStore, alias: &str, target: &str) -> TestResult {
        store.register_alias(alias, target).await?;
        Ok(())
    }

    /// Ревью: псевдонимы занимали места в лимите журнала и вытесняли исходную оплату —
    /// при max_command_history = 1 два повтора вытесняли оплату A, и следующий повтор
    /// выполнял новую оплату. Псевдоним места не занимает и удаляется вместе с исходной.
    #[tokio::test]
    async fn aliases_do_not_evict_original_and_die_with_it() -> TestResult {
        let path = path();
        let store = CommandStore::open_with_retention(Some(path.clone()), 1, 1)?;
        done(&store, "pay-a", "fp-a", true).await?;
        alias(&store, "rep-b", "pay-a").await?;
        alias(&store, "rep-c", "pay-a").await?;
        assert!(
            store.get("pay-a").is_some(),
            "оплата вытеснена псевдонимами"
        );
        assert_eq!(
            store.get("rep-c").map(|r| r.id_command).as_deref(),
            Some("pay-a")
        );
        assert_eq!(store.len(), 1);
        assert_eq!(store.recent(10).len(), 1);
        // Следующая команда вытесняет оплату — и её псевдонимы вместе с ней.
        done(&store, "pay-x", "fp-x", false).await?;
        assert!(store.get("pay-a").is_none());
        assert!(store.get("rep-b").is_none() && store.get("rep-c").is_none());
        drop(store);
        let reopened = CommandStore::open_with_retention(Some(path.clone()), 1, 1)?;
        assert!(
            reopened.get("rep-b").is_none(),
            "псевдоним пережил исходную команду"
        );
        assert!(reopened.get("pay-x").is_some());
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Ревью: уже занятый IdCommand принимался за успешно зарегистрированный псевдоним, даже
    /// если под ним записана другая операция или псевдоним другой команды. Успех — только
    /// если запись — сама исходная команда или псевдоним той же исходной команды.
    #[tokio::test]
    async fn alias_on_taken_id_must_point_to_same_original() -> TestResult {
        let path = path();
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, 10)?;
        done(&store, "pay-a", "fp-a", false).await?;
        done(&store, "pay-c", "fp-c", false).await?;
        alias(&store, "rep-b", "pay-a").await?;
        alias(&store, "rep-d", "pay-a").await?;
        // Повторная регистрация той же связи и связь через другой псевдоним той же команды.
        alias(&store, "rep-b", "pay-a").await?;
        alias(&store, "rep-b", "rep-d").await?;
        // IdCommand занят псевдонимом другой команды или другой исходной командой.
        assert!(alias(&store, "rep-b", "pay-c").await.is_err());
        assert!(alias(&store, "pay-c", "pay-a").await.is_err());
        assert_eq!(
            store.get("rep-b").map(|r| r.id_command).as_deref(),
            Some("pay-a")
        );
        assert_eq!(
            store.get("pay-c").map(|r| r.id_command).as_deref(),
            Some("pay-c")
        );
        drop(store);
        cleanup(&path);
        Ok(())
    }

    /// Ревью: каждый повтор без IdCommand создавал псевдоним с полным снимком ответа (слип,
    /// реквизиты), псевдонимы сохранялись при сжатии — журнал рос без ограничений.
    /// Псевдоним хранит только ссылку; у команды не больше [`MAX_ALIASES_PER_COMMAND`]
    /// псевдонимов, всего — не больше `ALIAS_RETENTION_FACTOR` × `retention`; сверх предела
    /// новый псевдоним отклоняется, уже зарегистрированные не вытесняются.
    #[tokio::test]
    async fn aliases_are_bounded_and_hold_no_response() -> TestResult {
        let path = path();
        let retention = 4;
        let total = retention * ALIAS_RETENTION_FACTOR;
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, retention)?;
        done(&store, "pay-a", "fp-a", false).await?;
        let mut resp = CommandResponse::ok("PayByPaymentCard", "pay-a", 1);
        resp.slip = Some("СЛИП-ОПЛАТЫ-А".into());
        store.update("pay-a", resp).await?;
        let extra = 8;
        let n = MAX_ALIASES_PER_COMMAND + extra;
        let mut refused = 0;
        for i in 0..n {
            if alias(&store, &format!("rep-a-{i:03}"), "pay-a")
                .await
                .is_err()
            {
                refused += 1;
            }
        }
        assert_eq!(refused, extra, "сверх предела псевдоним не отклонён");
        let alive = |store: &CommandStore, prefix: &str, n: usize| {
            (0..n)
                .filter(|i| store.get(&format!("{prefix}-{i:03}")).is_some())
                .count()
        };
        assert_eq!(alive(&store, "rep-a", n), MAX_ALIASES_PER_COMMAND);
        assert!(
            store.get("rep-a-000").is_some(),
            "старый псевдоним вытеснен"
        );
        assert!(store.get(&format!("rep-a-{:03}", n - 1)).is_none());
        let wal = std::fs::read_to_string(&path)?;
        assert_eq!(
            wal.matches("СЛИП-ОПЛАТЫ-А").count(),
            1,
            "псевдонимы хранят снимок ответа"
        );
        // Общий лимит: псевдонимы второй команды сверх общего предела отклоняются,
        // псевдонимы первой не вытесняются.
        done(&store, "pay-c", "fp-c", false).await?;
        for i in 0..total {
            let _ = alias(&store, &format!("rep-c-{i:03}"), "pay-c").await;
        }
        let count = |store: &CommandStore| alive(store, "rep-a", n) + alive(store, "rep-c", total);
        assert_eq!(count(&store), total);
        assert_eq!(alive(&store, "rep-a", n), MAX_ALIASES_PER_COMMAND);
        drop(store);
        let reopened = CommandStore::open_with_retention(Some(path.clone()), 10, retention)?;
        assert_eq!(
            count(&reopened),
            total,
            "после перезапуска псевдонимы изменились"
        );
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Ревью: 33-й псевдоним незавершённой оплаты вытеснял первый, уже выданный клиенту
    /// (Native Messaging при обрыве), — повтор с ним как с IdCommand регистрировался
    /// заново и выполнял вторую оплату. Сверх предела новый псевдоним отклоняется,
    /// выданные псевдонимы продолжают указывать на исходную команду.
    #[tokio::test]
    async fn alias_over_limit_is_refused_and_never_evicts_issued_alias() -> TestResult {
        let path = path();
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, 100)?;
        let opts = BeginOptions {
            fingerprint: Some("fp-a".into()),
            ..Default::default()
        };
        assert!(store
            .try_begin_with("pay-a", "PayByPaymentCard", 1, opts.clone())
            .await?
            .is_none());
        for i in 0..MAX_ALIASES_PER_COMMAND {
            alias(&store, &format!("rep-{i:03}"), "pay-a").await?;
        }
        let over = store.register_alias("rep-over", "pay-a").await;
        assert!(
            matches!(&over, Err(OpenKkmError::Conflict(m)) if m.contains("псевдоним")),
            "сверх предела псевдоним не отклонён: {over:?}"
        );
        assert!(store.get("rep-over").is_none());
        // Первый выданный псевдоним по-прежнему указывает на незавершённую оплату:
        // повтор с ним как с IdCommand не запускает новую операцию.
        let replay = store
            .try_begin_with("rep-000", "PayByPaymentCard", 1, opts)
            .await?;
        assert_eq!(
            replay.map(|r| r.id_command).as_deref(),
            Some("pay-a"),
            "повтор с выданным псевдонимом стал новой оплатой"
        );
        drop(store);
        cleanup(&path);
        Ok(())
    }

    /// Регистрация псевдонима — обращение к исходной команде: она хранится не меньше
    /// `retention` команд после последнего псевдонима.
    #[tokio::test]
    async fn alias_extends_original_retention() -> TestResult {
        let path = path();
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, 2)?;
        done(&store, "pay-a", "fp-a", false).await?;
        done(&store, "pay-y", "fp-y", false).await?;
        alias(&store, "rep-b", "pay-a").await?;
        done(&store, "pay-x", "fp-x", false).await?;
        assert!(
            store.get("pay-y").is_none(),
            "вытесняется давно не использованная"
        );
        assert_eq!(
            store.get("rep-b").map(|r| r.id_command).as_deref(),
            Some("pay-a")
        );
        drop(store);
        // После перезапуска порядок вытеснения тот же.
        let reopened = CommandStore::open_with_retention(Some(path.clone()), 10, 2)?;
        assert_eq!(reopened.len(), 2);
        assert_eq!(
            reopened.get("rep-b").map(|r| r.id_command).as_deref(),
            Some("pay-a")
        );
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Ревью: оплата A вытеснена, псевдоним B остался — новая команда с IdCommand=A
    /// делала GetRezult(B) результатом чужой операции.
    #[tokio::test]
    async fn alias_never_resolves_to_reused_original_id() -> TestResult {
        let path = path();
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, 2)?;
        done(&store, "pay-a", "fp-a", false).await?;
        done(&store, "pay-y", "fp-y", false).await?;
        alias(&store, "rep-b", "pay-a").await?;
        // IdCommand=A повторно использован для другой операции.
        let reuse = BeginOptions {
            fingerprint: Some("fp-other".into()),
            ..Default::default()
        };
        let _ = store
            .try_begin_with("pay-a", "PayByPaymentCard", 1, reuse)
            .await;
        let via_alias = store.get_entry("rep-b")?;
        assert!(
            via_alias
                .as_ref()
                .is_none_or(|e| e.fingerprint.as_deref() == Some("fp-a")),
            "по псевдониму возвращена чужая операция: {via_alias:?}"
        );
        drop(store);
        cleanup(&path);
        Ok(())
    }

    /// Псевдоним сверяет отпечаток и время регистрации исходной команды: запись другой
    /// операции под тем же IdCommand (например, из повреждённого или старого журнала) по
    /// псевдониму не возвращается, а новая операция с IdCommand псевдонима — конфликт.
    #[tokio::test]
    async fn alias_checks_original_identity() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let created = Utc::now() - chrono::TimeDelta::minutes(10);
        let record = |id: &str| -> std::result::Result<serde_json::Value, serde_json::Error> {
            serde_json::to_value(CommandRecord {
                id_command: id.into(),
                status: ExecuteStatus::Ok,
                updated_at: Utc::now(),
                response: CommandResponse::ok("PayByPaymentCard", id, 1),
            })
        };
        let mut original = record("pay-a")?;
        let mut alias = record("rep-b")?;
        if let (Some(o), Some(a)) = (original.as_object_mut(), alias.as_object_mut()) {
            o.insert("fingerprint".into(), "fp-new".into());
            o.insert("fingerprint_version".into(), FINGERPRINT_VERSION.into());
            o.insert("created_at".into(), serde_json::to_value(Utc::now())?);
            a.insert("fingerprint".into(), "fp-a".into());
            a.insert("fingerprint_version".into(), FINGERPRINT_VERSION.into());
            a.insert("alias_of".into(), "pay-a".into());
            a.insert("original_created_at".into(), serde_json::to_value(created)?);
        }
        let wal = format!("{original}\n{alias}\n");
        std::fs::write(&path, wal)?;
        let store = CommandStore::open(Some(path.clone()), 10)?;
        assert!(store.get("rep-b").is_none(), "{:?}", store.get("rep-b"));
        assert!(matches!(
            store
                .try_begin_with_fingerprint("rep-b", "PayByPaymentCard", 1, Some("fp-a".into()))
                .await,
            Err(OpenKkmError::Conflict(_))
        ));
        drop(store);
        cleanup(&path);
        Ok(())
    }

    /// Псевдоним команды без IdCommand (auto_id) восстанавливается после перезапуска так
    /// же, как исходная команда, и не вытесняет её при чтении журнала.
    #[tokio::test]
    async fn alias_of_auto_id_original_survives_restart() -> TestResult {
        let path = path();
        {
            let store = CommandStore::open_with_retention(Some(path.clone()), 1, 1)?;
            done(&store, "auto-a", "fp-a", true).await?;
            alias(&store, "rep-b", "auto-a").await?;
            alias(&store, "rep-c", "rep-b").await?;
        }
        let reopened = CommandStore::open_with_retention(Some(path.clone()), 1, 1)?;
        let records = reopened.auto_id_records();
        assert_eq!(records.len(), 1);
        assert_eq!(
            records.first().map(|r| r.record.id_command.as_str()),
            Some("auto-a")
        );
        for id in ["rep-b", "rep-c"] {
            assert_eq!(
                reopened.get(id).map(|r| r.id_command).as_deref(),
                Some("auto-a"),
                "{id}"
            );
        }
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Сжатый журнал: исходная команда записывается раньше псевдонимов — псевдоним
    /// восстанавливается при чтении.
    #[tokio::test]
    async fn compaction_keeps_aliases_after_originals() -> TestResult {
        let path = path();
        {
            let store = CommandStore::open_with_retention(Some(path.clone()), 10, 3)?;
            done(&store, "pay-a", "fp-a", false).await?;
            alias(&store, "rep-b", "pay-a").await?;
            for i in 0..1100 {
                let id = format!("pay-{}", i % 2);
                store
                    .update(&id, CommandResponse::ok("PayByPaymentCard", &id, 1))
                    .await?;
            }
            let content = std::fs::read_to_string(&path)?;
            assert!(content.lines().count() < 1100, "журнал не сжат");
        }
        let reopened = CommandStore::open_with_retention(Some(path.clone()), 10, 3)?;
        assert_eq!(
            reopened.get("rep-b").map(|r| r.id_command).as_deref(),
            Some("pay-a")
        );
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Копии журнала рядом с ним: `commands_wal.jsonl.<kind>-<время>`.
    fn wal_copies(path: &Path, kind: &str) -> std::io::Result<Vec<PathBuf>> {
        let prefix = format!("{WAL_FILE_NAME}.{kind}-");
        let mut out = Vec::new();
        if let Some(dir) = path.parent() {
            for e in std::fs::read_dir(dir)? {
                let p = e?.path();
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
                {
                    out.push(p);
                }
            }
        }
        Ok(out)
    }

    fn legacy_done_line(id: &str) -> std::result::Result<String, serde_json::Error> {
        serde_json::to_string(&CommandRecord {
            id_command: id.into(),
            status: ExecuteStatus::Ok,
            updated_at: Utc::now(),
            response: CommandResponse::ok("RegisterCheck", id, 1),
        })
    }

    // Ревью: повреждённая строка в середине журнала пропускалась молча — запись проведённой
    // команды терялась, и повтор её IdCommand исполнялся второй раз.
    #[tokio::test]
    async fn corrupted_middle_line_blocks_new_commands() -> TestResult {
        let path = path();
        let store = CommandStore::open(Some(path.clone()), 10)?;
        store.try_begin("a", "RegisterCheck", 1).await?;
        store
            .update("a", CommandResponse::ok("RegisterCheck", "a", 1))
            .await?;
        drop(store);
        let good = std::fs::read_to_string(&path)?;
        let original = format!("{good}{{\"record\":{{\"id_command\":\"lost\n{good}");
        std::fs::write(&path, &original)?;
        let store = CommandStore::open(Some(path.clone()), 10)?;
        assert_eq!(store.corrupted_lines, 1);
        let reason = store.corruption().ok_or("журнал не помечен повреждённым")?;
        assert!(reason.contains("повреждён, требуется проверка"), "{reason}");
        // Новая денежная/фискальная команда отклоняется.
        for (id, cmd) in [("lost", "RegisterCheck"), ("new", "PayByPaymentCard")] {
            match store.try_begin(id, cmd, 1).await {
                Err(OpenKkmError::Storage(m)) => assert!(m.contains("повреждён"), "{m}"),
                other => return Err(format!("{cmd}: команда принята: {other:?}").into()),
            }
        }
        // Повтор известного IdCommand и чтение работают.
        assert!(store.try_begin("a", "RegisterCheck", 1).await?.is_some());
        assert!(store.try_begin("read", "GetDataKKT", 1).await?.is_none());
        // Копия исходного файла сохранена рядом.
        let copies = wal_copies(&path, "corrupt")?;
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(std::fs::read_to_string(&copies[0])?, original);
        drop(store);
        cleanup(&path);
        Ok(())
    }

    #[tokio::test]
    async fn corrupted_journal_is_not_compacted() -> TestResult {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut wal = String::new();
        for i in 0..1100 {
            wal.push_str(&legacy_done_line(&format!("c-{i}"))?);
            wal.push('\n');
            if i == 3 {
                wal.push_str("{\"record\":broken\n");
            }
        }
        std::fs::write(&path, &wal)?;
        let store = CommandStore::open_with_retention(Some(path.clone()), 10, 5)?;
        assert!(store.corruption().is_some());
        store
            .update("c-1099", CommandResponse::ok("RegisterCheck", "c-1099", 1))
            .await?;
        let content = std::fs::read_to_string(&path)?;
        assert!(
            content.contains("{\"record\":broken"),
            "уплотнение удалило повреждённую строку"
        );
        assert!(content.contains("\"c-0\""), "уплотнение удалило записи");
        let copies = wal_copies(&path, "corrupt")?;
        assert_eq!(copies.len(), 1);
        assert_eq!(std::fs::read_to_string(&copies[0])?, wal);
        drop(store);
        cleanup(&path);
        Ok(())
    }

    #[tokio::test]
    async fn torn_last_line_is_dropped_and_saved() -> TestResult {
        let path = path();
        let store = CommandStore::open(Some(path.clone()), 10)?;
        store.try_begin("a", "RegisterCheck", 1).await?;
        store
            .update("a", CommandResponse::ok("RegisterCheck", "a", 1))
            .await?;
        drop(store);
        let before = std::fs::read(&path)?;
        let torn = b"{\"record\":{\"id_command\":\"b\",\"sta";
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(torn)?;

        let store = CommandStore::open(Some(path.clone()), 10)?;
        assert_eq!(store.corrupted_lines, 1);
        assert!(
            store.corruption().is_none(),
            "недописанная строка заблокировала журнал"
        );
        assert_eq!(
            std::fs::read(&path)?,
            before,
            "недописанная строка не отрезана"
        );
        let copies = wal_copies(&path, "torn")?;
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(std::fs::read(&copies[0])?, torn);
        assert!(store.try_begin("b", "RegisterCheck", 1).await?.is_none());
        assert!(store.try_begin("a", "RegisterCheck", 1).await?.is_some());
        drop(store);
        let reopened = CommandStore::open(Some(path.clone()), 10)?;
        assert_eq!(reopened.corrupted_lines, 0);
        assert!(reopened.corruption().is_none());
        assert!(reopened.get("b").is_some());
        drop(reopened);
        cleanup(&path);
        Ok(())
    }

    /// Последняя строка с переводом строки записана целиком: если она не читается, это
    /// повреждение (могла быть записью проведённой команды), а не недописанная запись.
    #[tokio::test]
    async fn corrupted_terminated_last_line_blocks_journal() -> TestResult {
        let path = path();
        let store = CommandStore::open(Some(path.clone()), 10)?;
        store.try_begin("a", "RegisterCheck", 1).await?;
        store
            .update("a", CommandResponse::ok("RegisterCheck", "a", 1))
            .await?;
        drop(store);
        let broken = b"{\"record\":{\"id_command\":\"b\",\"sta\n";
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(broken)?;
        let with_broken = std::fs::read(&path)?;

        let store = CommandStore::open(Some(path.clone()), 10)?;
        assert_eq!(store.corrupted_lines, 1);
        assert!(
            store.corruption().is_some(),
            "повреждённая завершённая строка отброшена как недописанная"
        );
        assert_eq!(std::fs::read(&path)?, with_broken, "строка отрезана");
        assert!(wal_copies(&path, "torn")?.is_empty());
        assert_eq!(wal_copies(&path, "corrupt")?.len(), 1);
        assert!(store.try_begin("b", "RegisterCheck", 1).await.is_err());
        drop(store);
        cleanup(&path);
        Ok(())
    }
}
