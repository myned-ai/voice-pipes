//! Session and turn records as one JSON file each, with an index in memory.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;

use super::{SessionStore, TurnFilter, page_turns, valid_record_id};
use crate::api::types::{SessionRecord, SessionStatus, TurnRecord};

/// Persists sessions and turn records as JSON files on the local filesystem.
///
/// Layout:
///   `<base_dir>/sessions/<session_id>.json`
///   `<base_dir>/turns/<turn_id>.json`
///
/// An in-memory index (loaded at startup) provides fast lookups.
/// Writes are flushed to disk on every mutation.
#[derive(Debug)]
pub struct FsSessionStore {
    base_dir: PathBuf,
    sessions: parking_lot::RwLock<VecDeque<SessionRecord>>,
    turns: parking_lot::RwLock<VecDeque<TurnRecord>>,
    max_entries: usize,
    total_processed: AtomicU64,
    errors_total: AtomicU64,
    session_updates: tokio::sync::Mutex<()>,
}

impl FsSessionStore {
    /// Create a new store, loading any existing data from disk.
    pub fn new(base_dir: PathBuf, max_entries: usize) -> Self {
        let sessions_dir = base_dir.join("sessions");
        let turns_dir = base_dir.join("turns");
        let _ = std::fs::create_dir_all(&sessions_dir);
        let _ = std::fs::create_dir_all(&turns_dir);

        let mut sessions: Vec<SessionRecord> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&sessions_dir) {
            for entry in rd.flatten() {
                if entry.path().extension().is_some_and(|e| e == "json")
                    && let Ok(data) = std::fs::read(entry.path())
                    && let Ok(rec) = serde_json::from_slice::<SessionRecord>(&data)
                {
                    sessions.push(rec);
                }
            }
        }
        // Sort newest first by started_at, keep the window, and remove
        // the files of records that fall outside it so the directory
        // does not grow across restarts.
        sessions.sort_by_key(|b| std::cmp::Reverse(b.started_at));
        for evicted in sessions.drain(max_entries.min(sessions.len())..) {
            let _ = std::fs::remove_file(sessions_dir.join(format!("{}.json", evicted.id)));
        }

        let mut turns: Vec<TurnRecord> = Vec::new();
        let mut total_processed: u64 = 0;
        let mut errors_total: u64 = 0;
        if let Ok(rd) = std::fs::read_dir(&turns_dir) {
            for entry in rd.flatten() {
                if entry.path().extension().is_some_and(|e| e == "json")
                    && let Ok(data) = std::fs::read(entry.path())
                    && let Ok(rec) = serde_json::from_slice::<TurnRecord>(&data)
                {
                    total_processed += 1;
                    if rec.status == SessionStatus::Error {
                        errors_total += 1;
                    }
                    turns.push(rec);
                }
            }
        }
        // Sort newest first by started_at; trim to max_entries and
        // remove the trimmed records' files.
        turns.sort_by_key(|b| std::cmp::Reverse(b.started_at));
        for evicted in turns.drain(max_entries.min(turns.len())..) {
            let _ = std::fs::remove_file(turns_dir.join(format!("{}.json", evicted.id)));
        }

        tracing::info!(
            sessions = sessions.len(),
            turns = turns.len(),
            dir = %base_dir.display(),
            "FsSessionStore loaded"
        );

        Self {
            base_dir,
            sessions: parking_lot::RwLock::new(VecDeque::from(sessions)),
            turns: parking_lot::RwLock::new(VecDeque::from(turns)),
            max_entries,
            total_processed: AtomicU64::new(total_processed),
            errors_total: AtomicU64::new(errors_total),
            session_updates: tokio::sync::Mutex::new(()),
        }
    }

    async fn write_session(&self, record: &SessionRecord) {
        if !valid_record_id(&record.id) {
            tracing::warn!("session record with an invalid id was not written to disk");
            return;
        }
        let path = self
            .base_dir
            .join("sessions")
            .join(format!("{}.json", record.id));
        if let Ok(data) = serde_json::to_vec_pretty(record) {
            // Atomic temp+rename, offloaded to a blocking thread so the
            // filesystem write doesn't stall the async runtime.
            let _ = tokio::task::spawn_blocking(move || {
                let tmp = path.with_extension("json.tmp");
                if std::fs::write(&tmp, &data).is_ok() {
                    let _ = std::fs::rename(&tmp, &path);
                }
            })
            .await;
        }
    }

    async fn write_turn(&self, record: &TurnRecord) {
        if !valid_record_id(&record.id) {
            tracing::warn!("turn record with an invalid id was not written to disk");
            return;
        }
        let path = self
            .base_dir
            .join("turns")
            .join(format!("{}.json", record.id));
        if let Ok(data) = serde_json::to_vec_pretty(record) {
            let _ = tokio::task::spawn_blocking(move || {
                let tmp = path.with_extension("json.tmp");
                if std::fs::write(&tmp, &data).is_ok() {
                    let _ = std::fs::rename(&tmp, &path);
                }
            })
            .await;
        }
    }

    /// Remove the file of a record evicted from the in-memory window;
    /// the index is the source of truth, so a leftover file would only
    /// come back at the next load and be evicted again.
    fn remove_record_file(&self, subdir: &str, id: &str) {
        if !valid_record_id(id) {
            return;
        }
        let path = self.base_dir.join(subdir).join(format!("{id}.json"));
        tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_file(path);
        });
    }
}

#[async_trait]
impl SessionStore for FsSessionStore {
    // ── Session-level ───────────────────────────────────

    fn session_update_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.session_updates
    }

    async fn push_session(&self, record: SessionRecord) {
        self.write_session(&record).await;
        let evicted = {
            let mut sessions = self.sessions.write();
            if let Some(existing) = sessions.iter_mut().find(|s| s.id == record.id) {
                *existing = record;
                None
            } else {
                let evicted = if sessions.len() >= self.max_entries {
                    sessions.pop_back()
                } else {
                    None
                };
                sessions.push_front(record);
                evicted
            }
        };
        if let Some(old) = evicted {
            self.remove_record_file("sessions", &old.id);
        }
    }

    async fn sessions(
        &self,
        status: Option<SessionStatus>,
        limit: usize,
        offset: usize,
    ) -> Vec<SessionRecord> {
        let sessions = self.sessions.read();
        let iter = sessions
            .iter()
            .filter(|s| status.is_none_or(|st| s.status == st));
        iter.skip(offset).take(limit).cloned().collect()
    }

    async fn find_session(&self, id: &str) -> Option<SessionRecord> {
        self.sessions.read().iter().find(|s| s.id == id).cloned()
    }

    // ── Turn-level ──────────────────────────────────────

    async fn push(&self, record: TurnRecord) {
        let evicted = {
            let mut entries = self.turns.write();
            if let Some(existing) = entries.iter_mut().find(|t| t.id == record.id) {
                if existing.status == SessionStatus::Error && record.status != SessionStatus::Error
                {
                    self.errors_total.fetch_sub(1, Ordering::Relaxed);
                } else if existing.status != SessionStatus::Error
                    && record.status == SessionStatus::Error
                {
                    self.errors_total.fetch_add(1, Ordering::Relaxed);
                }
                *existing = record.clone();
                None
            } else {
                if record.status == SessionStatus::Error {
                    self.errors_total.fetch_add(1, Ordering::Relaxed);
                }
                self.total_processed.fetch_add(1, Ordering::Relaxed);
                let evicted = if entries.len() >= self.max_entries {
                    entries.pop_back()
                } else {
                    None
                };
                entries.push_front(record.clone());
                evicted
            }
        };
        self.write_turn(&record).await;
        if let Some(old) = evicted {
            self.remove_record_file("turns", &old.id);
        }
    }

    async fn entries(&self) -> Vec<TurnRecord> {
        self.turns.read().iter().cloned().collect()
    }

    async fn turns_since(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        worker_id: Option<&str>,
    ) -> Vec<TurnRecord> {
        self.turns
            .read()
            .iter()
            .filter(|t| t.started_at >= cutoff && worker_id.is_none_or(|w| t.worker_id == w))
            .cloned()
            .collect()
    }

    async fn turns_page(
        &self,
        filter: &TurnFilter,
        limit: usize,
        offset: usize,
    ) -> (Vec<TurnRecord>, usize) {
        page_turns(self.turns.read().iter(), filter, limit, offset)
    }

    async fn turns_for_session(&self, session_id: &str) -> Vec<TurnRecord> {
        self.turns
            .read()
            .iter()
            .filter(|t| t.session_id == session_id)
            .cloned()
            .collect()
    }

    async fn find(&self, id: &str) -> Option<TurnRecord> {
        self.turns.read().iter().find(|s| s.id == id).cloned()
    }

    async fn total_processed(&self) -> Option<u64> {
        Some(self.total_processed.load(Ordering::Relaxed))
    }

    async fn errors_total(&self) -> Option<u64> {
        Some(self.errors_total.load(Ordering::Relaxed))
    }
}
