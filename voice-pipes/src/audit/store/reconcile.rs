//! Rebuilding the session index from the capture directories on disk.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use super::SessionStore;
use crate::api::types::{SessionRecord, SessionStatus};

/// Backfill the session index from capture directories on disk.
///
/// Scans `captures_dir` for per-session subdirectories and, for any session
/// not already present in `store`, reconstructs a minimal [`SessionRecord`]
/// from that session's `metadata.json`. This recovers sessions whose
/// lifecycle events never reached (or were lost by) the orchestrator — e.g.
/// an in-memory index wiped on restart, or events dropped while the
/// orchestrator was down — so their captured audio/transcripts stay
/// discoverable in the admin UI instead of becoming orphaned on disk.
///
/// Recovered sessions are tagged `recovered` and carry an empty `worker_id`
/// (unknown) and `Completed` status (they are no longer active). Best-effort:
/// unreadable or malformed entries are skipped. Returns the number recovered.
pub async fn reconcile_sessions_from_captures(
    store: &dyn SessionStore,
    captures_dir: &Path,
) -> usize {
    // Walking the tree and reading each `metadata.json` are disk work; the
    // store calls between them are async. So: list on the blocking pool,
    // ask the store, and read only the sessions it does not have.
    let root = captures_dir.to_path_buf();
    let Ok(found) = tokio::task::spawn_blocking(move || capture_session_dirs(&root)).await else {
        return 0;
    };

    let mut recovered = 0usize;
    for (session_id, dir) in found {
        if store.find_session(&session_id).await.is_some() {
            continue; // already indexed
        }
        let Ok(bytes) = tokio::fs::read(dir.join("metadata.json")).await else {
            continue;
        };
        let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        store
            .push_session(session_record_from_capture_meta(&session_id, &meta, &dir))
            .await;
        recovered += 1;
    }

    if recovered > 0 {
        tracing::info!(
            recovered,
            dir = %captures_dir.display(),
            "reconciled orphaned sessions from captures"
        );
    }
    recovered
}

/// Every capture directory under `captures_dir`, with its session id: a
/// directory holding a `metadata.json`, either directly under the root or
/// one level down in a tenant's directory (`captures/<tenant>/<session>/`).
/// Blocking. A missing or unreadable root has none.
fn capture_session_dirs(captures_dir: &Path) -> Vec<(String, PathBuf)> {
    fn subdirs(dir: &Path) -> Vec<(String, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .filter_map(|path| {
                let name = path.file_name()?.to_str()?.to_string();
                Some((name, path))
            })
            .collect()
    }
    let is_capture = |dir: &Path| dir.join("metadata.json").is_file();

    let mut found = Vec::new();
    for (name, dir) in subdirs(captures_dir) {
        if is_capture(&dir) {
            found.push((name, dir));
        } else {
            found.extend(subdirs(&dir).into_iter().filter(|(_, sub)| is_capture(sub)));
        }
    }
    found
}

/// Reconstruct a [`SessionRecord`] from a capture `metadata.json` value.
pub(super) fn session_record_from_capture_meta(
    session_id: &str,
    meta: &serde_json::Value,
    dir: &Path,
) -> SessionRecord {
    let str_field = |key: &str| meta.get(key).and_then(|v| v.as_str()).map(String::from);
    let u32_field = |key: &str| {
        meta.get(key)
            .and_then(serde_json::Value::as_u64)
            .map(|n| n as u32)
    };

    let started_at = meta
        .get("start_time")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map_or_else(Utc::now, |dt| dt.with_timezone(&Utc));

    let mut tags: Vec<String> = meta
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if !tags.iter().any(|t| t == "recovered") {
        tags.push("recovered".to_string());
    }

    let tenant_id = str_field("tenant_id").and_then(|t| voice_pipes_sdk::TenantId::new(t).ok());

    SessionRecord {
        id: session_id.to_string(),
        tenant_id,
        worker_id: String::new(),
        started_at,
        ended_at: None,
        status: SessionStatus::Completed,
        pipeline_name: str_field("pipeline_name"),
        pipeline_config_hash: str_field("pipeline_config_hash"),
        stt_provider: str_field("stt_provider"),
        tts_provider: str_field("tts_provider"),
        input_sample_rate: u32_field("input_sample_rate"),
        output_sample_rate: u32_field("output_sample_rate"),
        tags,
        turn_count: count_resolved_turns(dir),
        peak_rss_bytes: None,
        container_peak_memory_bytes: None,
        avg_turn_cpu_ms: None,
    }
}

/// Count completed turns in a capture dir by its `*_turn_resolved.json` files.
fn count_resolved_turns(dir: &Path) -> u32 {
    std::fs::read_dir(dir).map_or(0, |rd| {
        rd.flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.ends_with("_turn_resolved.json"))
            })
            .count() as u32
    })
}
