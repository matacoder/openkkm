use crate::api::{CommandResponse, ExecuteStatus};
use crate::error::{OpenKkmError, Result};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandRecord {
    pub id_command: String,
    pub status: ExecuteStatus,
    pub updated_at: DateTime<Utc>,
    pub response: CommandResponse,
}

/// Crash-safe persistent command store providing:
/// 1. Exact `GetRezult(IdCommand)` async polling support.
/// 2. Strict idempotency so retried `RegisterCheck` / `PayByPaymentCard` requests
///    NEVER double-fiscalize or double-charge a customer.
pub struct CommandStore {
    entries: DashMap<String, CommandRecord>,
    wal_path: Option<PathBuf>,
    wal_lock: Mutex<()>,
    max_entries: usize,
}

impl CommandStore {
    /// Open or create a persistent WAL-backed command store.
    pub fn open(wal_path: Option<PathBuf>, max_entries: usize) -> Result<Self> {
        let entries = DashMap::new();
        if let Some(ref path) = wal_path {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    OpenKkmError::Storage(format!("Failed to create WAL directory: {e}"))
                })?;
            }
            if path.exists() {
                Self::load_wal(path, &entries)?;
            }
        }
        Ok(Self {
            entries,
            wal_path,
            wal_lock: Mutex::new(()),
            max_entries: max_entries.max(100),
        })
    }

    fn load_wal(path: &Path, entries: &DashMap<String, CommandRecord>) -> Result<()> {
        let file = File::open(path)
            .map_err(|e| OpenKkmError::Storage(format!("Failed to open WAL: {e}")))?;
        let reader = BufReader::new(file);
        for line in reader.lines() {
            let Ok(line) = line else {
                continue;
            };
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(mut rec) = serde_json::from_str::<CommandRecord>(&line) {
                // Any command that was mid-flight when process crashed becomes Error on recovery
                if matches!(rec.status, ExecuteStatus::Run | ExecuteStatus::NotRun) {
                    rec.status = ExecuteStatus::Error;
                    rec.response.status = ExecuteStatus::Error;
                    if rec.response.error.is_empty() {
                        rec.response.error =
                            "Выполнение прервано перезапуском сервера; проверьте статус на устройстве"
                                .to_string();
                    }
                }
                entries.insert(rec.id_command.clone(), rec);
            }
        }
        Ok(())
    }

    /// Look up a previously recorded command by `IdCommand`.
    pub fn get(&self, id_command: &str) -> Option<CommandRecord> {
        self.entries.get(id_command).map(|r| r.clone())
    }

    /// Atomically claim an `IdCommand` before execution.
    /// Returns `Some(existing)` if this `IdCommand` was already submitted or completed.
    pub async fn try_begin(
        &self,
        id_command: &str,
        command: &str,
        num_device: u32,
    ) -> Result<Option<CommandRecord>> {
        if id_command.is_empty() {
            return Ok(None);
        }
        if let Some(existing) = self.entries.get(id_command) {
            return Ok(Some(existing.clone()));
        }
        let mut placeholder = CommandResponse::ok(command, id_command, num_device);
        placeholder.status = ExecuteStatus::NotRun;
        let rec = CommandRecord {
            id_command: id_command.to_string(),
            status: ExecuteStatus::NotRun,
            updated_at: Utc::now(),
            response: placeholder,
        };
        if let Some(prev) = self.entries.insert(id_command.to_string(), rec.clone()) {
            // Race: another task beat us; restore and return existing
            self.entries.insert(id_command.to_string(), prev.clone());
            return Ok(Some(prev));
        }
        self.append_wal(&rec).await?;
        Ok(None)
    }

    /// Update command state (e.g., `NotRun -> Run` or `Run -> Ok/Error`).
    pub async fn update(&self, id_command: &str, response: CommandResponse) -> Result<()> {
        if id_command.is_empty() {
            return Ok(());
        }
        let rec = CommandRecord {
            id_command: id_command.to_string(),
            status: response.status,
            updated_at: Utc::now(),
            response,
        };
        self.entries.insert(id_command.to_string(), rec.clone());
        self.append_wal(&rec).await?;
        if self.entries.len() > self.max_entries {
            self.prune_oldest();
        }
        Ok(())
    }

    fn prune_oldest(&self) {
        let mut items: Vec<(String, DateTime<Utc>)> = self
            .entries
            .iter()
            .filter(|e| !matches!(e.status, ExecuteStatus::Run | ExecuteStatus::NotRun))
            .map(|e| (e.key().clone(), e.updated_at))
            .collect();
        items.sort_by_key(|(_, ts)| *ts);
        let remove_count = self.entries.len().saturating_sub(self.max_entries);
        for (k, _) in items.into_iter().take(remove_count) {
            self.entries.remove(&k);
        }
    }

    async fn append_wal(&self, rec: &CommandRecord) -> Result<()> {
        let Some(ref path) = self.wal_path else {
            return Ok(());
        };
        let _guard = self.wal_lock.lock().await;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| OpenKkmError::Storage(format!("Failed to open WAL for append: {e}")))?;
        let line = serde_json::to_string(rec)
            .map_err(|e| OpenKkmError::Storage(format!("Failed to serialize WAL record: {e}")))?;
        writeln!(file, "{line}")
            .map_err(|e| OpenKkmError::Storage(format!("Failed to write WAL record: {e}")))?;
        file.flush()
            .map_err(|e| OpenKkmError::Storage(format!("Failed to flush WAL: {e}")))?;
        Ok(())
    }

    pub fn recent(&self, limit: usize) -> Vec<CommandRecord> {
        let mut list: Vec<CommandRecord> = self.entries.iter().map(|e| e.value().clone()).collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        list.truncate(limit);
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deduplicates_id_command_and_persists_wal() {
        let tmp = std::env::temp_dir().join(format!("openkkm_wal_{}.jsonl", uuid::Uuid::new_v4()));
        {
            let store = CommandStore::open(Some(tmp.clone()), 100).unwrap_or_else(|_| unreachable!());
            let first = store.try_begin("cmd-1", "RegisterCheck", 1).await.unwrap_or_default();
            assert!(first.is_none());

            let dup = store.try_begin("cmd-1", "RegisterCheck", 1).await.unwrap_or_default();
            assert!(dup.is_some());

            let mut resp = CommandResponse::ok("RegisterCheck", "cmd-1", 1);
            resp.check_number = Some(42);
            let _ = store.update("cmd-1", resp).await;
        }
        // Reopen from WAL and verify check_number survived restart
        let reopened = CommandStore::open(Some(tmp.clone()), 100).unwrap_or_else(|_| unreachable!());
        let rec = reopened.get("cmd-1");
        assert!(rec.is_some());
        assert_eq!(rec.as_ref().and_then(|r| r.response.check_number), Some(42));
        let _ = std::fs::remove_file(&tmp);
    }
}
