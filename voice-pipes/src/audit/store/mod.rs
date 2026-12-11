//! Pluggable storage backends for audit blobs and session history.
//!
//! # Audit store
//!
//! [`AuditStore`] abstracts how audit artifacts (WAV files, JSON summaries,
//! text logs) are persisted.  The default implementation is
//! [`LocalFsAuditStore`] which writes to the local filesystem, but the
//! trait can be implemented for cloud object stores, databases, etc.
//!
//! # Session store
//!
//! [`SessionStore`] abstracts how session turn records are stored and
//! queried.  The default implementation is [`InMemorySessionStore`] which
//! keeps entries in a bounded `VecDeque`.

mod blob_fs;
mod reconcile;
mod session_fs;
mod session_memory;
#[cfg(feature = "session-sqlite")]
mod session_sqlite;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use voice_pipes_sdk::TenantId;

use crate::api::types::{SessionRecord, SessionStatus, TurnRecord};

pub use blob_fs::{LocalFsAuditStore, validate_blob_key};
pub use reconcile::reconcile_sessions_from_captures;
#[cfg(test)]
use reconcile::session_record_from_capture_meta;
pub use session_fs::FsSessionStore;
pub use session_memory::InMemorySessionStore;
#[cfg(feature = "session-sqlite")]
pub use session_sqlite::SqliteSessionStore;

// ── Blob metadata ───────────────────────────────────────────

/// Metadata for a stored blob returned by [`AuditStore::list`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct StoredBlob {
    /// Key (logical path) of the blob -- e.g. `"session-1/001_mic_raw.wav"`.
    pub key: String,
    pub size_bytes: u64,
    pub created_at: Option<DateTime<Utc>>,
}

// ── AuditStore trait ────────────────────────────────────────

/// Why an [`AuditStore`] call failed.
///
/// Typed so a caller can tell its own mistake from the store's trouble
/// without reading the message: an [`InvalidKey`](Self::InvalidKey) is a bad
/// request, the rest are the store's.
#[derive(Debug, thiserror::Error)]
pub enum AuditStoreError {
    /// The key is not one a store accepts.
    #[error("invalid blob key {key:?}: {reason}")]
    InvalidKey {
        /// The key as given.
        key: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// The filesystem under the store refused.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A failure of a store that is not a filesystem, in its own words.
    #[error("{0}")]
    Backend(String),
}

/// What every [`AuditStore`] call returns.
pub type StoreResult<T> = Result<T, AuditStoreError>;

/// Pluggable storage backend for audit artifacts (WAV files, JSON, text
/// records).  Keys use `'/'` as a logical separator; implementations
/// translate keys to whatever addressing scheme they need.
#[async_trait]
pub trait AuditStore: Send + Sync + std::fmt::Debug + 'static {
    /// Store bytes under the given key.
    async fn put(&self, key: &str, data: &[u8]) -> StoreResult<()>;

    /// Retrieve bytes for a key.  Returns `None` if the key does not exist.
    async fn get(&self, key: &str) -> StoreResult<Option<Vec<u8>>>;

    /// List blobs whose key starts with `prefix`.  Pass `""` to list the
    /// root level.  Only direct children are returned (no recursive descent).
    async fn list(&self, prefix: &str) -> StoreResult<Vec<StoredBlob>>;

    /// Check whether a key exists.
    async fn exists(&self, key: &str) -> StoreResult<bool>;

    /// Append bytes to the given key. Creates the file if it does not exist.
    async fn append(&self, key: &str, data: &[u8]) -> StoreResult<()>;

    /// Remove a blob; `true` when it existed. The default removes nothing,
    /// for a store that cannot delete.
    async fn delete(&self, key: &str) -> StoreResult<bool> {
        let _ = key;
        Ok(false)
    }

    /// Open a blob for streaming reads. Returns `None` if the key does
    /// not exist. The default loads the blob with [`get`](Self::get);
    /// file-backed stores stream from disk instead.
    async fn open(&self, key: &str) -> StoreResult<Option<BlobReader>> {
        Ok(self
            .get(key)
            .await?
            .map(|bytes| Box::new(std::io::Cursor::new(bytes)) as BlobReader))
    }
}

/// A streaming handle on one blob.
pub type BlobReader = Box<dyn tokio::io::AsyncRead + Send + Unpin>;

// ── SessionStore trait ──────────────────────────────────────

/// AND-combined filter set for paged session listings
/// ([`SessionStore::sessions_page`]).
#[derive(Debug, Default, Clone)]
pub struct SessionFilter {
    pub tenant_id: Option<TenantId>,
    pub status: Option<SessionStatus>,
    pub worker_id: Option<String>,
    pub pipeline_name: Option<String>,
    /// Exact-or-prefix match on `pipeline_config_hash`.
    pub pipeline_hash_prefix: Option<String>,
    /// Only sessions carrying this tag.
    pub tag: Option<String>,
    /// Only sessions NOT carrying this tag.
    pub exclude_tag: Option<String>,
    /// Only sessions with at least this many turns.
    pub min_turns: Option<u32>,
    /// Only sessions started at or after this instant.
    pub started_after: Option<chrono::DateTime<chrono::Utc>>,
    /// Only sessions started at or before this instant.
    pub started_before: Option<chrono::DateTime<chrono::Utc>>,
}

impl SessionFilter {
    /// In-memory equivalent of the SQL pushdown in
    /// `SqliteSessionStore::sessions_page`; used by the default trait
    /// implementation. Keep the two in sync.
    fn matches(&self, s: &SessionRecord) -> bool {
        self.tenant_id
            .as_ref()
            .is_none_or(|t| s.tenant_id.as_ref() == Some(t))
            && self.status.is_none_or(|st| s.status == st)
            && self.worker_id.as_deref().is_none_or(|w| s.worker_id == w)
            && self
                .pipeline_name
                .as_deref()
                .is_none_or(|n| s.pipeline_name.as_deref() == Some(n))
            && self.pipeline_hash_prefix.as_deref().is_none_or(|h| {
                s.pipeline_config_hash
                    .as_deref()
                    .is_some_and(|v| v.starts_with(h))
            })
            && self
                .tag
                .as_deref()
                .is_none_or(|t| s.tags.iter().any(|x| x == t))
            && self
                .exclude_tag
                .as_deref()
                .is_none_or(|t| !s.tags.iter().any(|x| x == t))
            && self.min_turns.is_none_or(|m| s.turn_count >= m)
            && self.started_after.is_none_or(|t| s.started_at >= t)
            && self.started_before.is_none_or(|t| s.started_at <= t)
    }
}

/// AND-combined filter set for paged turn listings
/// ([`SessionStore::turns_page`]).
#[derive(Debug, Default, Clone)]
pub struct TurnFilter {
    pub status: Option<SessionStatus>,
    pub worker_id: Option<String>,
    /// Case-insensitive substring of `text_preview`.
    pub search: Option<String>,
    pub pipeline_name: Option<String>,
    /// Exact-or-prefix match on `pipeline_config_hash`.
    pub pipeline_hash_prefix: Option<String>,
    pub tag: Option<String>,
    pub exclude_tag: Option<String>,
}

impl TurnFilter {
    /// In-memory equivalent of the SQL pushdown in
    /// `SqliteSessionStore::turns_page`. Keep the two in sync.
    fn matches(&self, t: &TurnRecord) -> bool {
        self.status.is_none_or(|st| t.status == st)
            && self.worker_id.as_deref().is_none_or(|w| t.worker_id == w)
            && self.search.as_deref().is_none_or(|q| {
                let q = q.to_lowercase();
                t.text_preview
                    .as_deref()
                    .is_some_and(|p| p.to_lowercase().contains(&q))
            })
            && self
                .pipeline_name
                .as_deref()
                .is_none_or(|n| t.pipeline_name.as_deref() == Some(n))
            && self.pipeline_hash_prefix.as_deref().is_none_or(|h| {
                t.pipeline_config_hash
                    .as_deref()
                    .is_some_and(|v| v.starts_with(h))
            })
            && self
                .tag
                .as_deref()
                .is_none_or(|x| t.tags.iter().any(|y| y == x))
            && self
                .exclude_tag
                .as_deref()
                .is_none_or(|x| !t.tags.iter().any(|y| y == x))
    }

    /// True when every set criterion has a column in the sqlite `turns`
    /// table, so the whole listing can be a single indexed query.
    #[cfg(feature = "session-sqlite")]
    fn is_sql_only(&self) -> bool {
        self.search.is_none()
            && self.pipeline_name.is_none()
            && self.pipeline_hash_prefix.is_none()
            && self.tag.is_none()
            && self.exclude_tag.is_none()
    }
}

/// Filter and page a locked in-memory turn deque without cloning the
/// records that fall outside the page.
fn page_turns<'a>(
    turns: impl Iterator<Item = &'a TurnRecord>,
    filter: &TurnFilter,
    limit: usize,
    offset: usize,
) -> (Vec<TurnRecord>, usize) {
    let mut total = 0;
    let mut items = Vec::new();
    for t in turns.filter(|t| filter.matches(t)) {
        if total >= offset && items.len() < limit {
            items.push(t.clone());
        }
        total += 1;
    }
    (items, total)
}

/// Pluggable storage backend for sessions and turn records.
/// A change applied to a stored session by [`SessionStore::update_session`].
pub type SessionUpdate = Box<dyn FnOnce(&mut SessionRecord) + Send>;

#[async_trait]
pub trait SessionStore: Send + Sync + std::fmt::Debug + 'static {
    // ── Session-level ───────────────────────────────────

    /// Record or update a session (upsert by id).
    async fn push_session(&self, record: SessionRecord);

    /// Return sessions, newest first. Optional filter by status.
    async fn sessions(
        &self,
        status: Option<SessionStatus>,
        limit: usize,
        offset: usize,
    ) -> Vec<SessionRecord>;

    /// Paged, filtered listing, newest first: one page of sessions plus
    /// the total match count (for pagination UIs). The default
    /// implementation filters a full `sessions()` sweep in memory,
    /// which is fine for the bounded Fs/InMemory stores;
    /// `SqliteSessionStore` overrides it with SQL pushdown so listings
    /// never load the whole table.
    async fn sessions_page(
        &self,
        filter: &SessionFilter,
        limit: usize,
        offset: usize,
    ) -> (Vec<SessionRecord>, usize) {
        let all = self.sessions(filter.status, usize::MAX, 0).await;
        let matched: Vec<SessionRecord> = all.into_iter().filter(|s| filter.matches(s)).collect();
        let total = matched.len();
        let items = matched.into_iter().skip(offset).take(limit).collect();
        (items, total)
    }

    /// Look up a single session by ID.
    async fn find_session(&self, id: &str) -> Option<SessionRecord>;

    /// The lock that orders read-modify-write updates of session records.
    fn session_update_lock(&self) -> &tokio::sync::Mutex<()>;

    /// Change one stored session in place; `false` when there is none.
    /// Updates of the same store run one at a time, so two events that land
    /// together (two turns, or a turn and the session end) cannot each read
    /// the old record and overwrite the other's change.
    async fn update_session(&self, id: &str, apply: SessionUpdate) -> bool {
        let _ordered = self.session_update_lock().lock().await;
        let Some(mut session) = self.find_session(id).await else {
            return false;
        };
        apply(&mut session);
        self.push_session(session).await;
        true
    }

    /// Count one more turn on a session; `false` when there is none.
    async fn increment_turn_count(&self, id: &str) -> bool {
        self.update_session(
            id,
            Box::new(|session| session.turn_count = session.turn_count.saturating_add(1)),
        )
        .await
    }

    // ── Turn-level ──────────────────────────────────────

    /// Record a completed turn, evicting the oldest entry when at capacity.
    async fn push(&self, record: TurnRecord);

    /// Return **all** turn entries (newest first).
    async fn entries(&self) -> Vec<TurnRecord>;

    /// Turns that started at or after `cutoff`, optionally for one worker,
    /// newest first. The rolling-window metrics call this on every poll,
    /// so stores keep the work proportional to the window, not the table:
    /// the default filters a full sweep and is only for stores without a
    /// cheaper path.
    async fn turns_since(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        worker_id: Option<&str>,
    ) -> Vec<TurnRecord> {
        self.entries()
            .await
            .into_iter()
            .filter(|t| t.started_at >= cutoff && worker_id.is_none_or(|w| t.worker_id == w))
            .collect()
    }

    /// Paged, filtered turn listing, newest first, plus the total match
    /// count. As with [`sessions_page`](Self::sessions_page), the default
    /// filters a full sweep; stores override it so a page never clones the
    /// whole table.
    async fn turns_page(
        &self,
        filter: &TurnFilter,
        limit: usize,
        offset: usize,
    ) -> (Vec<TurnRecord>, usize) {
        let matched: Vec<TurnRecord> = self
            .entries()
            .await
            .into_iter()
            .filter(|t| filter.matches(t))
            .collect();
        let total = matched.len();
        let items = matched.into_iter().skip(offset).take(limit).collect();
        (items, total)
    }

    /// Return turns for a specific session, ordered by `started_at`.
    async fn turns_for_session(&self, session_id: &str) -> Vec<TurnRecord>;

    /// Look up a single turn by ID.
    async fn find(&self, id: &str) -> Option<TurnRecord>;

    /// Total number of turns recorded since startup.
    /// `None` when the store could not be read: an unknown count is not 0.
    async fn total_processed(&self) -> Option<u64>;

    /// Total number of turns that ended in error. `None` when the store
    /// could not be read.
    async fn errors_total(&self) -> Option<u64>;
}

/// Longest session or turn id a store accepts.
pub const MAX_RECORD_ID_LEN: usize = 128;

/// Whether `id` is safe to use as a session or turn record id.
///
/// Record ids arrive over the internal API and the file-backed store uses
/// them as file names, so an id is one plain path component: ASCII letters,
/// digits, `-`, `_` and `.`, not starting with a dot, at most
/// [`MAX_RECORD_ID_LEN`] bytes. The engine's own ids (a UUID, or
/// `<uuid>-<utterance>`) all fit.
pub fn valid_record_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_RECORD_ID_LEN
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
#[path = "tests/store.rs"]
mod tests;
