//! Session and turn records in an indexed `SQLite` database.

use rusqlite::{Connection, OptionalExtension, params};

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use super::{SessionFilter, SessionStatus, SessionStore, TurnFilter, page_turns};
use crate::api::types::{SessionRecord, TurnRecord};

/// SQLite-backed session/turn store.
///
/// Each record is stored both as denormalized, indexed columns (for fast
/// filtered/sorted queries) and as its full JSON blob in a `data` column
/// (the lossless source of truth, so new `SessionRecord`/`TurnRecord` fields
/// round-trip without a schema migration). History is retained in full —
/// `max_entries` only bounds the in-memory window returned by [`entries`],
/// never what is persisted.
///
/// [`entries`]: SqliteSessionStore::entries
#[derive(Debug)]
pub struct SqliteSessionStore {
    // Arc so query closures can move a handle into `spawn_blocking`,
    // keeping the synchronous rusqlite work off the async runtime threads.
    conn: Arc<parking_lot::Mutex<Connection>>,
    max_entries: usize,
    session_updates: tokio::sync::Mutex<()>,
}

/// Escape `%`, `_` and `\` so a value can be embedded in a `LIKE`
/// pattern used with `ESCAPE '\'`.
fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Maps [`SessionStatus`] to the same `snake_case` string serde emits, so the
/// indexed `status` column matches the values used in JSON and query filters.
fn status_str(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::InProgress => "in_progress",
        SessionStatus::Completed => "completed",
        SessionStatus::Error => "error",
    }
}

impl SqliteSessionStore {
    /// Open (creating if absent) the database at `path` and ensure the schema.
    pub fn new(path: PathBuf, max_entries: usize) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(&path)?;
        // WAL gives readers/writers concurrency and a durable, crash-safe log;
        // NORMAL sync is the standard WAL pairing (durable across app crashes,
        // fsync only at checkpoint).
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
             id                   TEXT PRIMARY KEY,
             tenant_id            TEXT,
             worker_id            TEXT NOT NULL,
             started_at           TEXT NOT NULL,
             ended_at             TEXT,
             status               TEXT NOT NULL,
             pipeline_name        TEXT,
             pipeline_config_hash TEXT,
             tags                 TEXT NOT NULL DEFAULT '[]',
             turn_count           INTEGER NOT NULL DEFAULT 0,
             data                 TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_sessions_started ON sessions(started_at DESC);
         CREATE INDEX IF NOT EXISTS idx_sessions_status  ON sessions(status);
         CREATE INDEX IF NOT EXISTS idx_sessions_worker  ON sessions(worker_id);

         CREATE TABLE IF NOT EXISTS turns (
             id          TEXT PRIMARY KEY,
             session_id  TEXT NOT NULL,
             worker_id   TEXT NOT NULL,
             started_at  TEXT NOT NULL,
             status      TEXT NOT NULL,
             data        TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_turns_session ON turns(session_id);
         CREATE INDEX IF NOT EXISTS idx_turns_started ON turns(started_at DESC);
         CREATE INDEX IF NOT EXISTS idx_turns_status  ON turns(status);",
        )?;

        // Idempotent column addition and index for existing sqlite databases created before multi-tenancy.
        let _ = conn.execute("ALTER TABLE sessions ADD COLUMN tenant_id TEXT", []);
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_tenant ON sessions(tenant_id)",
            [],
        );

        let (sessions, turns): (i64, i64) = {
            let s = conn
                .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
                .unwrap_or(0);
            let t = conn
                .query_row("SELECT COUNT(*) FROM turns", [], |r| r.get(0))
                .unwrap_or(0);
            (s, t)
        };
        tracing::info!(sessions, turns, path = %path.display(), "SqliteSessionStore opened");

        Ok(Self {
            conn: Arc::new(parking_lot::Mutex::new(conn)),
            max_entries,
            session_updates: tokio::sync::Mutex::new(()),
        })
    }

    /// Run a `COUNT(*)` query. `None` when it fails: the failure is
    /// logged and the caller reports the count as unknown, not as 0.
    async fn count_turns(&self, sql: &'static str) -> Option<u64> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            match conn.query_row(sql, [], |r| r.get::<_, i64>(0)) {
                Ok(count) => u64::try_from(count).ok(),
                Err(e) => {
                    tracing::warn!(error = %e, sql, "sqlite count failed");
                    None
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// Deserialize the `data` JSON column for each row of a query.
    fn query_json<T: serde::de::DeserializeOwned>(
        conn: &Connection,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Vec<T> {
        let mut stmt = match conn.prepare(sql) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "sqlite prepare failed");
                return Vec::new();
            }
        };
        let rows = stmt.query_map(params, |row| row.get::<_, String>(0));
        let rows = match rows {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "sqlite query failed");
                return Vec::new();
            }
        };
        rows.filter_map(std::result::Result::ok)
            .filter_map(|json| serde_json::from_str::<T>(&json).ok())
            .collect()
    }
}

#[async_trait]
impl SessionStore for SqliteSessionStore {
    // ── Session-level ───────────────────────────────────

    fn session_update_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.session_updates
    }

    async fn push_session(&self, record: SessionRecord) {
        let data = match serde_json::to_string(&record) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "serialize SessionRecord failed");
                return;
            }
        };
        let tags = serde_json::to_string(&record.tags).unwrap_or_else(|_| "[]".into());
        let conn = Arc::clone(&self.conn);
        let _ = tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            let res = conn.execute(
                "INSERT INTO sessions
                 (id, tenant_id, worker_id, started_at, ended_at, status, pipeline_name,
                  pipeline_config_hash, tags, turn_count, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET
                 tenant_id = COALESCE(excluded.tenant_id, sessions.tenant_id),
                 worker_id = excluded.worker_id,
                 started_at = excluded.started_at,
                 ended_at = excluded.ended_at,
                 status = excluded.status,
                 pipeline_name = excluded.pipeline_name,
                 pipeline_config_hash = excluded.pipeline_config_hash,
                 tags = excluded.tags,
                 turn_count = excluded.turn_count,
                 data = excluded.data",
                params![
                    record.id,
                    record
                        .tenant_id
                        .as_ref()
                        .map(voice_pipes_sdk::TenantId::as_str),
                    record.worker_id,
                    record.started_at.to_rfc3339(),
                    record.ended_at.map(|t| t.to_rfc3339()),
                    status_str(record.status),
                    record.pipeline_name,
                    record.pipeline_config_hash,
                    tags,
                    record.turn_count,
                    data,
                ],
            );
            if let Err(e) = res {
                tracing::warn!(error = %e, "sqlite push_session failed");
            }
        })
        .await;
    }

    async fn sessions(
        &self,
        status: Option<SessionStatus>,
        limit: usize,
        offset: usize,
    ) -> Vec<SessionRecord> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            match status {
                Some(st) => Self::query_json(
                    &conn,
                    "SELECT data FROM sessions WHERE status = ?1
                 ORDER BY started_at DESC LIMIT ?2 OFFSET ?3",
                    params![status_str(st), limit as i64, offset as i64],
                ),
                None => Self::query_json(
                    &conn,
                    "SELECT data FROM sessions ORDER BY started_at DESC LIMIT ?1 OFFSET ?2",
                    params![limit as i64, offset as i64],
                ),
            }
        })
        .await
        .unwrap_or_default()
    }

    async fn sessions_page(
        &self,
        filter: &SessionFilter,
        limit: usize,
        offset: usize,
    ) -> (Vec<SessionRecord>, usize) {
        let filter = filter.clone();
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut clauses: Vec<&'static str> = Vec::new();
            let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            if let Some(t) = filter.tenant_id {
                clauses.push("tenant_id = ?");
                args.push(Box::new(t.to_string()));
            }
            if let Some(st) = filter.status {
                clauses.push("status = ?");
                args.push(Box::new(status_str(st).to_string()));
            }
            if let Some(w) = filter.worker_id {
                clauses.push("worker_id = ?");
                args.push(Box::new(w));
            }
            if let Some(n) = filter.pipeline_name {
                clauses.push("pipeline_name = ?");
                args.push(Box::new(n));
            }
            if let Some(h) = filter.pipeline_hash_prefix {
                clauses.push("pipeline_config_hash LIKE ? ESCAPE '\\'");
                args.push(Box::new(format!("{}%", escape_like(&h))));
            }
            // `tags` holds the serde-serialized JSON array, so a tag match
            // is a substring match on the quoted element (`"benchmark"`);
            // the closing quote anchors it against prefix collisions.
            if let Some(t) = filter.tag {
                let quoted = serde_json::to_string(&t).unwrap_or_default();
                clauses.push("tags LIKE ? ESCAPE '\\'");
                args.push(Box::new(format!("%{}%", escape_like(&quoted))));
            }
            if let Some(t) = filter.exclude_tag {
                let quoted = serde_json::to_string(&t).unwrap_or_default();
                clauses.push("tags NOT LIKE ? ESCAPE '\\'");
                args.push(Box::new(format!("%{}%", escape_like(&quoted))));
            }
            if let Some(m) = filter.min_turns {
                clauses.push("turn_count >= ?");
                args.push(Box::new(m as i64));
            }
            // `started_at` is stored as RFC3339 with a fixed `+00:00`
            // offset, so string comparison orders chronologically
            // (sub-second edge cases don't matter for range filters).
            if let Some(t) = filter.started_after {
                clauses.push("started_at >= ?");
                args.push(Box::new(t.to_rfc3339()));
            }
            if let Some(t) = filter.started_before {
                clauses.push("started_at <= ?");
                args.push(Box::new(t.to_rfc3339()));
            }
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", clauses.join(" AND "))
            };

            let conn = conn.lock();
            let refs: Vec<&dyn rusqlite::ToSql> =
                args.iter().map(std::convert::AsRef::as_ref).collect();
            let total = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM sessions{where_sql}"),
                    refs.as_slice(),
                    |r| r.get::<_, i64>(0),
                )
                .map_or_else(
                    |e| {
                        tracing::warn!(error = %e, "sqlite sessions_page count failed");
                        0
                    },
                    |n| n as usize,
                );
            let limit_p = limit as i64;
            let offset_p = offset as i64;
            let mut page_refs = refs;
            page_refs.push(&limit_p);
            page_refs.push(&offset_p);
            let items = Self::query_json(
                &conn,
                &format!(
                    "SELECT data FROM sessions{where_sql}
                 ORDER BY started_at DESC LIMIT ? OFFSET ?"
                ),
                page_refs.as_slice(),
            );
            (items, total)
        })
        .await
        .unwrap_or_default()
    }

    async fn find_session(&self, id: &str) -> Option<SessionRecord> {
        let conn = Arc::clone(&self.conn);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            conn.query_row(
                "SELECT data FROM sessions WHERE id = ?1",
                params![id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).ok())
        })
        .await
        .unwrap_or(None)
    }

    // ── Turn-level ──────────────────────────────────────

    async fn push(&self, record: TurnRecord) {
        let data = match serde_json::to_string(&record) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "serialize TurnRecord failed");
                return;
            }
        };
        let conn = Arc::clone(&self.conn);
        let _ = tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            let res = conn.execute(
                "INSERT INTO turns (id, session_id, worker_id, started_at, status, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                 session_id = excluded.session_id,
                 worker_id = excluded.worker_id,
                 started_at = excluded.started_at,
                 status = excluded.status,
                 data = excluded.data",
                params![
                    record.id,
                    record.session_id,
                    record.worker_id,
                    record.started_at.to_rfc3339(),
                    status_str(record.status),
                    data,
                ],
            );
            if let Err(e) = res {
                tracing::warn!(error = %e, "sqlite push turn failed");
            }
        })
        .await;
    }

    async fn entries(&self) -> Vec<TurnRecord> {
        let conn = Arc::clone(&self.conn);
        let max_entries = self.max_entries;
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            Self::query_json(
                &conn,
                "SELECT data FROM turns ORDER BY started_at DESC LIMIT ?1",
                params![max_entries as i64],
            )
        })
        .await
        .unwrap_or_default()
    }

    async fn turns_since(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        worker_id: Option<&str>,
    ) -> Vec<TurnRecord> {
        let conn = Arc::clone(&self.conn);
        let max_entries = self.max_entries;
        let cutoff = cutoff.to_rfc3339();
        let worker_id = worker_id.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            match worker_id {
                Some(w) => Self::query_json(
                    &conn,
                    "SELECT data FROM turns WHERE started_at >= ?1 AND worker_id = ?2
                 ORDER BY started_at DESC LIMIT ?3",
                    params![cutoff, w, max_entries as i64],
                ),
                None => Self::query_json(
                    &conn,
                    "SELECT data FROM turns WHERE started_at >= ?1
                 ORDER BY started_at DESC LIMIT ?2",
                    params![cutoff, max_entries as i64],
                ),
            }
        })
        .await
        .unwrap_or_default()
    }

    async fn turns_page(
        &self,
        filter: &TurnFilter,
        limit: usize,
        offset: usize,
    ) -> (Vec<TurnRecord>, usize) {
        let conn = Arc::clone(&self.conn);
        let max_entries = self.max_entries;
        let filter = filter.clone();
        tokio::task::spawn_blocking(move || {
            // Status and worker are columns; the rest lives in the JSON
            // blob and is matched in Rust over the column-narrowed rows.
            let mut clauses: Vec<&str> = Vec::new();
            let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            if let Some(st) = filter.status {
                clauses.push("status = ?");
                args.push(Box::new(status_str(st).to_string()));
            }
            if let Some(w) = filter.worker_id.clone() {
                clauses.push("worker_id = ?");
                args.push(Box::new(w));
            }
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", clauses.join(" AND "))
            };
            let conn = conn.lock();
            let refs: Vec<&dyn rusqlite::ToSql> =
                args.iter().map(std::convert::AsRef::as_ref).collect();
            if filter.is_sql_only() {
                let total = conn
                    .query_row(
                        &format!("SELECT COUNT(*) FROM turns{where_sql}"),
                        refs.as_slice(),
                        |r| r.get::<_, i64>(0),
                    )
                    .map_or(0, |n| n as usize);
                let limit_p = limit as i64;
                let offset_p = offset as i64;
                let mut page_refs = refs;
                page_refs.push(&limit_p);
                page_refs.push(&offset_p);
                let items = Self::query_json(
                    &conn,
                    &format!(
                        "SELECT data FROM turns{where_sql}
                     ORDER BY started_at DESC LIMIT ? OFFSET ?"
                    ),
                    page_refs.as_slice(),
                );
                (items, total)
            } else {
                let limit_p = max_entries as i64;
                let mut all_refs = refs;
                all_refs.push(&limit_p);
                let rows: Vec<TurnRecord> = Self::query_json(
                    &conn,
                    &format!("SELECT data FROM turns{where_sql} ORDER BY started_at DESC LIMIT ?"),
                    all_refs.as_slice(),
                );
                page_turns(rows.iter(), &filter, limit, offset)
            }
        })
        .await
        .unwrap_or_default()
    }

    async fn turns_for_session(&self, session_id: &str) -> Vec<TurnRecord> {
        let conn = Arc::clone(&self.conn);
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            Self::query_json(
                &conn,
                "SELECT data FROM turns WHERE session_id = ?1 ORDER BY started_at DESC",
                params![session_id],
            )
        })
        .await
        .unwrap_or_default()
    }

    async fn find(&self, id: &str) -> Option<TurnRecord> {
        let conn = Arc::clone(&self.conn);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            conn.query_row("SELECT data FROM turns WHERE id = ?1", params![id], |row| {
                row.get::<_, String>(0)
            })
            .optional()
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).ok())
        })
        .await
        .unwrap_or(None)
    }

    async fn total_processed(&self) -> Option<u64> {
        self.count_turns("SELECT COUNT(*) FROM turns").await
    }

    async fn errors_total(&self) -> Option<u64> {
        self.count_turns("SELECT COUNT(*) FROM turns WHERE status = 'error'")
            .await
    }
}
