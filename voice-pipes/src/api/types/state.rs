//! What the orchestrator and a worker hold while they run, shared by their
//! handlers.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use dashmap::DashMap;
use parking_lot::RwLock;

use super::{OrchestratorConfig, TurnRecord, VadInfo, WorkerConfig, WorkerRecord};
use crate::audit::store::{AuditStore, SessionStore};
use crate::config::PipelineConfig;

// ── Orchestrator state ──────────────────────────────────────

#[derive(Debug, Clone)]
pub struct OrchestratorState {
    pub config: OrchestratorConfig,
    pub workers: Arc<DashMap<String, WorkerRecord>>,
    pub sessions: Arc<dyn SessionStore>,
    pub audit_store: Arc<dyn AuditStore>,
    pub tap_store: Option<Arc<dyn AuditStore>>,
    pub start_time: Instant,
    pub admission: Arc<crate::api::orchestrator::admission::AdmissionController>,
    /// Shared client for requests proxied to workers.
    pub worker_client: crate::api::orchestrator::WorkerClient,
}

impl OrchestratorState {
    /// Bound on one ordinary proxied request to a worker.
    pub(crate) fn proxy_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.config.workers.proxy_timeout_s)
    }
}

// ── Worker application state ────────────────────────────────

/// What the served STT and TTS providers report about themselves.
#[derive(Debug, Clone, Default)]
pub struct ProviderFacts {
    /// STT provider capabilities.
    pub stt_capabilities: Vec<String>,
    /// STT provider's expected sample rate.
    pub stt_sample_rate: Option<u32>,
    /// TTS provider's native sample rate.
    pub tts_sample_rate: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct WorkerState {
    pub worker_id: String,
    pub config: PipelineConfig,
    pub worker_config: WorkerConfig,
    pub audit_store: Option<Arc<dyn AuditStore>>,
    pub tap_store: Arc<dyn AuditStore>,
    pub start_time: Instant,
    /// Completed-turn history, served by `GET /debug/sessions`. History only --
    /// never a capacity gauge; see `live_sessions`.
    pub local_sessions: Arc<RwLock<VecDeque<TurnRecord>>>,
    /// Live session count, shared with
    /// [`TransportState`](crate::transport::serve::TransportState) so the
    /// heartbeat and `/health` cannot disagree. Zero when transport is
    /// disabled (nothing can open a session).
    pub live_sessions: Arc<std::sync::atomic::AtomicUsize>,
    /// Resolved VAD backend name (e.g. "silero", "energy").
    pub vad_backend: String,
    /// Resolved VAD config values.
    pub vad_info: VadInfo,
    /// What the served providers reported about themselves, filled once
    /// when they are built.
    ///
    /// They are taken from the served providers rather than from providers
    /// built just to be asked, which would be a second full load of every
    /// model (a gigabyte for a Parakeet pool of four) for two numbers and a
    /// list. The served providers are built after this state exists, so the
    /// values arrive late; until they do, `/debug/providers` falls back to
    /// the config.
    pub provider_facts: std::sync::OnceLock<ProviderFacts>,
    /// Generic registry of mutable runtime parameters keyed by `PipelineNode.id`.
    /// Layer 2 components register here at construction; the
    /// `PATCH /debug/params` handler dispatches through this single map.
    pub param_registry: Arc<crate::api::param_store::ParamRegistry>,
    /// Process-wide registry of every live [`crate::component::Component`].
    /// Populated at worker startup; powers `/debug/components` and the
    /// aggregate health on `/debug/health`.
    pub component_registry: Arc<crate::component::ComponentRegistry>,
}
