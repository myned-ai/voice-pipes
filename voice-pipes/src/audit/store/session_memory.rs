//! Session and turn records in bounded in-memory ring buffers.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;

use super::{SessionStore, TurnFilter, page_turns};
use crate::api::types::{SessionRecord, SessionStatus, TurnRecord};

/// Keeps sessions and turn records in bounded in-memory ring buffers.
#[derive(Debug)]
pub struct InMemorySessionStore {
    sessions: parking_lot::RwLock<VecDeque<SessionRecord>>,
    entries: parking_lot::RwLock<VecDeque<TurnRecord>>,
    max_entries: usize,
    total_processed: AtomicU64,
    errors_total: AtomicU64,
    session_updates: tokio::sync::Mutex<()>,
}

impl InMemorySessionStore {
    pub fn new(max_entries: usize) -> Self {
        Self {
            sessions: parking_lot::RwLock::new(VecDeque::new()),
            entries: parking_lot::RwLock::new(VecDeque::new()),
            max_entries,
            total_processed: AtomicU64::new(0),
            errors_total: AtomicU64::new(0),
            session_updates: tokio::sync::Mutex::new(()),
        }
    }
}

#[async_trait]
impl SessionStore for InMemorySessionStore {
    // ── Session-level ───────────────────────────────────

    fn session_update_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.session_updates
    }

    async fn push_session(&self, record: SessionRecord) {
        let mut sessions = self.sessions.write();
        // Upsert: if a session with this ID exists, update it in place.
        if let Some(existing) = sessions.iter_mut().find(|s| s.id == record.id) {
            *existing = record;
        } else {
            if sessions.len() >= self.max_entries {
                sessions.pop_back();
            }
            sessions.push_front(record);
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
        let mut entries = self.entries.write();
        if let Some(existing) = entries.iter_mut().find(|t| t.id == record.id) {
            if existing.status == SessionStatus::Error && record.status != SessionStatus::Error {
                self.errors_total.fetch_sub(1, Ordering::Relaxed);
            } else if existing.status != SessionStatus::Error
                && record.status == SessionStatus::Error
            {
                self.errors_total.fetch_add(1, Ordering::Relaxed);
            }
            *existing = record;
        } else {
            if record.status == SessionStatus::Error {
                self.errors_total.fetch_add(1, Ordering::Relaxed);
            }
            self.total_processed.fetch_add(1, Ordering::Relaxed);
            if entries.len() >= self.max_entries {
                entries.pop_back();
            }
            entries.push_front(record);
        }
    }

    async fn entries(&self) -> Vec<TurnRecord> {
        self.entries.read().iter().cloned().collect()
    }

    async fn turns_since(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        worker_id: Option<&str>,
    ) -> Vec<TurnRecord> {
        self.entries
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
        page_turns(self.entries.read().iter(), filter, limit, offset)
    }

    async fn turns_for_session(&self, session_id: &str) -> Vec<TurnRecord> {
        self.entries
            .read()
            .iter()
            .filter(|t| t.session_id == session_id)
            .cloned()
            .collect()
    }

    async fn find(&self, id: &str) -> Option<TurnRecord> {
        self.entries.read().iter().find(|s| s.id == id).cloned()
    }

    async fn total_processed(&self) -> Option<u64> {
        Some(self.total_processed.load(Ordering::Relaxed))
    }

    async fn errors_total(&self) -> Option<u64> {
        Some(self.errors_total.load(Ordering::Relaxed))
    }
}
