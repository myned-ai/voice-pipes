//! In-memory live progress bus & cancellation registry for active benchmark runs.
//!
//! Each running experiment registers an [`ActiveRunHandle`] in [`ActiveRuns`].
//! The runner emits [`RunProgressEvent`] frames as variants, repetitions, and
//! TTS corpus entries complete; `GET /api/v1/benchmark/experiments/{id}/events`
//! streams those frames over Server-Sent Events, and
//! `POST /api/v1/benchmark/experiments/{id}/cancel` flips the run's cancel flag.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// Broadcast channel capacity per active experiment run.
const CHANNEL_CAPACITY: usize = 256;

/// Lifecycle phase reported by a [`RunProgressEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Started,
    VariantStarted,
    EntryDone,
    RepDone,
    Completed,
    Cancelled,
    Failed,
}

/// Structured SSE progress payload for a running experiment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunProgressEvent {
    pub experiment_id: String,
    pub phase: RunPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant_name: Option<String>,
    pub variant_index: usize,
    pub variants_total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario_id: Option<String>,
    pub rep: u32,
    pub reps_total: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    pub completed_steps: u32,
    pub total_steps: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttfb_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtf: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl RunProgressEvent {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.phase,
            RunPhase::Completed | RunPhase::Cancelled | RunPhase::Failed
        )
    }
}

/// Per-run broadcast channel + cancellation flag + latest snapshot.
#[derive(Debug)]
pub struct ActiveRunHandle {
    tx: broadcast::Sender<RunProgressEvent>,
    cancelled: AtomicBool,
    latest: Mutex<Option<RunProgressEvent>>,
}

impl ActiveRunHandle {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self {
            tx,
            cancelled: AtomicBool::new(false),
            latest: Mutex::new(None),
        }
    }

    /// Record `event` as the latest snapshot and broadcast it to all listeners.
    pub fn emit(&self, event: RunProgressEvent) {
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some(event.clone());
        }
        let _ = self.tx.send(event);
    }

    /// Request cooperative cancellation of this run.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Returns `true` once cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Subscribe to live events and return the latest snapshot (if any) so
    /// late-joining UI tabs immediately see current progress.
    pub fn subscribe(
        &self,
    ) -> (
        Option<RunProgressEvent>,
        broadcast::Receiver<RunProgressEvent>,
    ) {
        let rx = self.tx.subscribe();
        let snap = self.latest.lock().ok().and_then(|g| g.clone());
        (snap, rx)
    }
}

impl Default for ActiveRunHandle {
    fn default() -> Self {
        Self::new()
    }
}

/// Registry of currently running experiments, shared across HTTP handlers.
#[derive(Debug, Default)]
pub struct ActiveRuns {
    runs: Arc<DashMap<String, Arc<ActiveRunHandle>>>,
}

impl Clone for ActiveRuns {
    fn clone(&self) -> Self {
        Self {
            runs: Arc::clone(&self.runs),
        }
    }
}

impl ActiveRuns {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new active run handle for `experiment_id`.
    pub fn register(&self, experiment_id: &str) -> Arc<ActiveRunHandle> {
        let handle = Arc::new(ActiveRunHandle::new());
        self.runs
            .insert(experiment_id.to_string(), Arc::clone(&handle));
        handle
    }

    /// Remove `experiment_id` once its background task finishes.
    pub fn remove(&self, experiment_id: &str) {
        self.runs.remove(experiment_id);
    }

    /// Subscribe to an active run's progress stream.
    pub fn subscribe(
        &self,
        experiment_id: &str,
    ) -> Option<(
        Option<RunProgressEvent>,
        broadcast::Receiver<RunProgressEvent>,
    )> {
        self.runs
            .get(experiment_id)
            .map(|entry| entry.value().subscribe())
    }

    /// Signal cancellation for `experiment_id`. Returns `true` if a live run
    /// was found and signalled.
    pub fn cancel(&self, experiment_id: &str) -> bool {
        if let Some(entry) = self.runs.get(experiment_id) {
            entry.value().cancel();
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_runs_emits_snapshot_and_cancels() {
        let runs = ActiveRuns::new();
        let handle = runs.register("exp-1");
        assert!(!handle.is_cancelled());

        let ev = RunProgressEvent {
            experiment_id: "exp-1".into(),
            phase: RunPhase::EntryDone,
            variant_id: Some("v1".into()),
            variant_name: Some("Base".into()),
            variant_index: 1,
            variants_total: 2,
            scenario_id: Some("s1".into()),
            rep: 1,
            reps_total: 3,
            entry_id: Some("e1".into()),
            completed_steps: 1,
            total_steps: 6,
            ttfb_ms: Some(120),
            rtf: Some(0.45),
            message: None,
        };
        handle.emit(ev);

        let (snap, mut rx) = runs.subscribe("exp-1").expect("subscribed");
        assert_eq!(
            snap.as_ref().and_then(|s| s.entry_id.as_deref()),
            Some("e1")
        );
        assert_eq!(snap.as_ref().map(|s| s.completed_steps), Some(1));

        let ev2 = RunProgressEvent {
            experiment_id: "exp-1".into(),
            phase: RunPhase::Completed,
            variant_id: None,
            variant_name: None,
            variant_index: 2,
            variants_total: 2,
            scenario_id: None,
            rep: 3,
            reps_total: 3,
            entry_id: None,
            completed_steps: 6,
            total_steps: 6,
            ttfb_ms: None,
            rtf: None,
            message: None,
        };
        handle.emit(ev2);
        let received = rx.try_recv().expect("received live event");
        assert!(received.is_terminal());

        assert!(runs.cancel("exp-1"));
        assert!(handle.is_cancelled());
        runs.remove("exp-1");
        assert!(!runs.cancel("exp-1"));
    }
}
