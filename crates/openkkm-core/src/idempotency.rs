use crate::api::{CommandResponse, ExecuteStatus};
use crate::error::{OpenKkmError, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::RwLock;
use tokio::sync::Mutex;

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
    #[serde(default)]
    pub stage: Option<CommandStage>,
    #[serde(default)]
    target: Option<(String, u32)>,
}

/// Сервер передаёт SHA-256 из ring. Сортируем также вложенные объекты JSON.
pub fn command_fingerprint(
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

#[derive(Default)]
struct Index {
    // Только последняя строка на команду, без пустых полей большого CommandResponse.
    entries: HashMap<String, (DateTime<Utc>, Vec<u8>)>,
    recent: BTreeSet<(DateTime<Utc>, String)>,
    lines: usize,
}

fn storage(err: impl std::fmt::Display) -> OpenKkmError {
    OpenKkmError::Storage(format!("Ошибка журнала команд: {err}"))
}

impl Index {
    fn insert(&mut self, rec: &CommandRecord, bytes: Vec<u8>, limit: usize) {
        let id = rec.id_command.clone();
        if let Some((old, _)) = self.entries.insert(id.clone(), (rec.updated_at, bytes)) {
            self.recent.remove(&(old, id.clone()));
        }
        self.recent.insert((rec.updated_at, id));
        if self.recent.len() > limit {
            self.recent.pop_first();
        }
        self.lines += 1;
    }

    fn lookup(&self, id: &str) -> Result<Option<IdempotencyEntry>> {
        self.entries
            .get(id)
            .map(|(_, bytes)| serde_json::from_slice(bytes).map_err(storage))
            .transpose()
    }
}

pub struct CommandStore {
    index: RwLock<Index>,
    wal_path: Option<PathBuf>,
    wal_lock: Mutex<()>,
    max_entries: usize,
    pub corrupted_lines: usize,
}

impl CommandStore {
    pub fn open(wal_path: Option<PathBuf>, max_entries: usize) -> Result<Self> {
        let mut index = Index::default();
        let mut corrupted_lines = 0;
        if let Some(path) = &wal_path {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(storage)?;
            }
            if path.try_exists().map_err(storage)? {
                let reader = BufReader::new(File::open(path).map_err(storage)?);
                for (n, line) in reader.split(b'\n').enumerate() {
                    let bytes = line.map_err(storage)?;
                    if bytes.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    let mut entry = match serde_json::from_slice::<IdempotencyEntry>(&bytes) {
                        Ok(entry) => entry,
                        Err(err) => {
                            corrupted_lines += 1;
                            tracing::warn!(line=n+1, corrupted_lines, %err, "Повреждена строка журнала команд");
                            continue;
                        }
                    };
                    let rec = &mut entry.record;
                    if matches!(rec.status, ExecuteStatus::Run | ExecuteStatus::NotRun) {
                        rec.status = ExecuteStatus::Error;
                        rec.response.status = ExecuteStatus::Error;
                        rec.response.error = OpenKkmError::Indeterminate(
                            "выполнение прервано перезапуском сервера".into(),
                        )
                        .to_string();
                    }
                    index.insert(
                        &entry.record,
                        serde_json::to_vec(&entry).map_err(storage)?,
                        max_entries,
                    );
                }
            }
        }
        Ok(Self {
            index: RwLock::new(index),
            wal_path,
            wal_lock: Mutex::new(()),
            max_entries,
            corrupted_lines,
        })
    }

    pub fn get_entry(&self, id: &str) -> Result<Option<IdempotencyEntry>> {
        self.index.read().map_err(storage)?.lookup(id)
    }

    pub fn get(&self, id: &str) -> Option<CommandRecord> {
        self.get_entry(id).ok().flatten().map(|e| e.record)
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

    pub async fn try_begin_with_fingerprint(
        &self,
        id: &str,
        command: &str,
        device: u32,
        fingerprint: Option<String>,
    ) -> Result<Option<CommandRecord>> {
        if id.is_empty() {
            return Ok(None);
        }
        let _guard = self.wal_lock.lock().await;
        let target = (command.to_owned(), device);
        if let Some(old) = self.get_entry(id)? {
            let response = &old.record.response;
            let previous = old
                .target
                .unwrap_or_else(|| (response.command.clone(), response.num_device));
            if previous != target || old.fingerprint != fingerprint {
                return Err(OpenKkmError::Conflict(
                    "изменились команда, устройство или тело запроса".into(),
                ));
            }
            return Ok(Some(old.record));
        }
        let mut response = CommandResponse::ok(command, id, device);
        response.status = ExecuteStatus::NotRun;
        self.persist(&IdempotencyEntry {
            record: CommandRecord {
                id_command: id.into(),
                status: response.status,
                updated_at: Utc::now(),
                response,
            },
            target: Some(target),
            fingerprint,
            stage: None,
        })?;
        Ok(None)
    }

    pub async fn update(&self, id: &str, response: CommandResponse) -> Result<()> {
        if id.is_empty() {
            return Ok(());
        }
        let _guard = self.wal_lock.lock().await;
        let old = self.get_entry(id)?;
        let record = CommandRecord {
            id_command: id.into(),
            status: response.status,
            updated_at: Utc::now(),
            response,
        };
        let entry = match old {
            Some(e) => IdempotencyEntry { record, ..e },
            None => IdempotencyEntry {
                record,
                fingerprint: None,
                stage: None,
                target: None,
            },
        };
        self.persist(&entry)
    }

    pub async fn record_stage(&self, id: &str, stage: CommandStage) -> Result<()> {
        let _guard = self.wal_lock.lock().await;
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
        entry.stage = Some(stage);
        self.persist(&entry)
    }

    // Вызывается под wal_lock. Сначала синхронизация, затем публикация в памяти.
    fn persist(&self, entry: &IdempotencyEntry) -> Result<()> {
        let bytes = serde_json::to_vec(entry).map_err(storage)?;
        if let Some(path) = &self.wal_path {
            let append = || -> std::io::Result<()> {
                use std::io::{Read, Seek, SeekFrom};
                let mut file = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(path)?;
                let len = file.metadata()?.len();
                if len > 0 {
                    file.seek(SeekFrom::End(-1))?;
                    let mut last = [0];
                    file.read_exact(&mut last)?;
                    if last != *b"\n" {
                        file.write_all(b"\n")?;
                    }
                }
                let result = file
                    .write_all(&bytes)
                    .and_then(|_| file.write_all(b"\n"))
                    .and_then(|_| file.sync_data());
                if result.is_err() {
                    if let Err(err) = file.set_len(len).and_then(|_| file.sync_data()) {
                        tracing::error!(%err, "Не удалось откатить запись журнала");
                    }
                }
                result
            };
            append().map_err(|err| {
                tracing::error!(%err, "Не удалось записать журнал команд");
                storage(err)
            })?;
        }
        let mut index = self.index.write().map_err(storage)?;
        index.insert(&entry.record, bytes, self.max_entries);
        if let Some(path) = &self.wal_path {
            if index.lines > index.entries.len() * 2 + 1024 {
                let compact = || -> std::io::Result<()> {
                    let tmp = path.with_added_extension("compact");
                    let mut file = std::io::BufWriter::new(File::create(&tmp)?);
                    for (_, line) in index.entries.values() {
                        file.write_all(line)?;
                        file.write_all(b"\n")?;
                    }
                    file.flush()?;
                    file.get_ref().sync_all()?;
                    drop(file);
                    std::fs::rename(tmp, path)
                };
                match compact() {
                    Ok(()) => index.lines = index.entries.len(),
                    Err(err) => tracing::warn!(%err, "Не удалось сжать журнал команд"),
                }
            }
        }
        Ok(())
    }

    pub fn recent(&self, limit: usize) -> Vec<CommandRecord> {
        let index = self.index.read().unwrap_or_else(|e| e.into_inner());
        index
            .recent
            .iter()
            .rev()
            .take(limit)
            .filter_map(|(_, id)| index.lookup(id).ok().flatten().map(|e| e.record))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn path() -> PathBuf {
        std::env::temp_dir().join(format!("openkkm-{}.jsonl", uuid::Uuid::new_v4()))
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
            .write_all(b"\xff\n{")?;
        let reopened = CommandStore::open(Some(path.clone()), 1)?;
        assert_eq!(reopened.corrupted_lines, 2);
        assert_eq!(reopened.recent(10).len(), 1);
        assert_eq!(
            reopened
                .try_begin_with_fingerprint("1", "RegisterCheck", 1, fp.clone())
                .await?
                .and_then(|r| r.response.check_number),
            Some(42)
        );
        for (device, hash) in [(1, Some("b".into())), (2, fp), (1, None)] {
            assert!(matches!(
                reopened
                    .try_begin_with_fingerprint("1", "RegisterCheck", device, hash)
                    .await,
                Err(OpenKkmError::Conflict(_))
            ));
        }
        assert_eq!(
            reopened.get("2").map(|r| r.status),
            Some(ExecuteStatus::Error)
        );
        assert!(
            matches!(reopened.get_entry("2")?.and_then(|e|e.stage),Some(CommandStage::AcquiringApproved(v)) if v["rrn"]=="123")
        );
        reopened.try_begin("3", "RegisterCheck", 1).await?;
        assert!(CommandStore::open(Some(path.clone()), 1)?
            .get("3")
            .is_some());
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn compact_legacy_wal_keeps_last_response() -> TestResult {
        let path = path();
        let legacy = CommandRecord {
            id_command: "old".into(),
            status: ExecuteStatus::Ok,
            updated_at: Utc::now(),
            response: CommandResponse::ok("Pay", "old", 1),
        };
        let line = serde_json::to_string(&legacy)?;
        std::fs::write(&path, format!("{line}\n").repeat(1030))?;
        let store = CommandStore::open(Some(path.clone()), 1)?;
        let mut response = legacy.response;
        response.check_number = Some(77);
        store.update("old", response).await?;
        assert_eq!(std::fs::read_to_string(&path)?.lines().count(), 1);
        let reopened = CommandStore::open(Some(path.clone()), 1)?;
        assert_eq!(
            reopened
                .try_begin("old", "Pay", 1)
                .await?
                .and_then(|r| r.response.check_number),
            Some(77)
        );
        std::fs::remove_file(path)?;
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
        assert_eq!(
            store.get("x").map(|r| r.status),
            Some(ExecuteStatus::NotRun)
        );
        std::fs::remove_dir(path)?;
        Ok(())
    }
}
