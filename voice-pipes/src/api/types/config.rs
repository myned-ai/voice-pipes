//! The orchestrator's and the worker's own configuration files.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

// ── Orchestrator config ─────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrchestratorConfig {
    pub port: u16,
    pub bind: String,
    pub cors_origins: Vec<String>,
    pub workers: OrchestratorWorkersConfig,
    pub sessions: OrchestratorSessionsConfig,
    pub dispatch: DispatchConfig,
    pub audit: OrchestratorAuditConfig,
    pub benchmarks_dir: PathBuf,
    /// Canonical path to the captures directory written by workers.
    /// The admin BFF discovers this via `GET /api/v1/config` so it
    /// doesn't need its own copy of the path.
    pub captures_dir: PathBuf,
    /// Runtime auth: admin + internal tokens resolve from the
    /// env vars named here; unset env vars leave the surface open.
    pub auth: crate::api::auth::AuthSettings,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            port: 9090,
            bind: "127.0.0.1".to_string(),
            cors_origins: vec!["http://localhost:3000".to_string()],
            workers: OrchestratorWorkersConfig::default(),
            sessions: OrchestratorSessionsConfig::default(),
            dispatch: DispatchConfig::default(),
            audit: OrchestratorAuditConfig::default(),
            benchmarks_dir: PathBuf::from("benchmarks/"),
            captures_dir: PathBuf::from("captures/"),
            auth: crate::api::auth::AuthSettings::default(),
        }
    }
}

impl OrchestratorConfig {
    /// Refuse values the orchestrator cannot run with, at load.
    ///
    /// A zero interval panics `tokio::time::interval` inside the background
    /// task that uses it, which then dies without stopping the process: the
    /// orchestrator would keep serving with no reaper.
    pub fn validate(&self) -> anyhow::Result<()> {
        require_nonzero("[workers] reap_interval_s", self.workers.reap_interval_s)?;
        require_nonzero(
            "[workers] heartbeat_timeout_s",
            self.workers.heartbeat_timeout_s,
        )?;
        require_nonzero("[workers] proxy_timeout_s", self.workers.proxy_timeout_s)?;
        if self.auth.required && self.workers.allowed_hosts.is_empty() {
            tracing::warn!(
                "[auth] required = true with an empty [workers] allowed_hosts: the orchestrator \
                 sends its internal credential to whatever address a worker registers; list the \
                 worker hosts to pin it"
            );
        }
        crate::api::orchestrator::build_cors(&self.cors_origins).map(drop)
    }
}

fn require_nonzero(key: &str, value: u64) -> anyhow::Result<()> {
    anyhow::ensure!(value > 0, "{key} must be at least 1 second, got 0");
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrchestratorWorkersConfig {
    pub heartbeat_timeout_s: u64,
    pub reap_interval_s: u64,
    /// How long a worker marked dead stays in the registry before the
    /// reaper removes it. Long enough for a restarting worker to be seen
    /// coming back under the same id; short enough that a fleet of
    /// workers without fixed ids does not fill the registry with ghosts.
    pub dead_grace_s: u64,
    /// Registry cap: registrations beyond this many *live* worker ids
    /// are rejected, bounding memory against spoofed registrations.
    /// Re-registration of a known id always succeeds.
    pub max_registered: usize,
    /// Optional allowlist of hosts workers may advertise.
    /// Empty = any syntactically valid `host:port`. Entries match the
    /// host part of both `address` and `transport_address`.
    pub allowed_hosts: Vec<String>,
    /// Bound on one proxied request to a worker's debug API.
    pub proxy_timeout_s: u64,
}

impl Default for OrchestratorWorkersConfig {
    fn default() -> Self {
        Self {
            heartbeat_timeout_s: 30,
            reap_interval_s: 10,
            dead_grace_s: 600,
            max_registered: 1_000,
            allowed_hosts: Vec::new(),
            proxy_timeout_s: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrchestratorSessionsConfig {
    pub max_entries: usize,
    #[serde(default)]
    pub store: SessionPersistenceConfig,
}

impl Default for OrchestratorSessionsConfig {
    fn default() -> Self {
        Self {
            max_entries: 50_000,
            store: SessionPersistenceConfig::default(),
        }
    }
}

/// Where the session/turn index is kept (`sessions.store.provider`).
///
/// A closed set: a name outside it fails when the config is read, so a
/// misspelling cannot quietly become an in-memory store that loses its
/// history on the next restart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStoreProvider {
    /// Bounded in-RAM ring buffer, lost on restart.
    #[default]
    Memory,
    /// One JSON file per session/turn under `path`.
    Fs,
    /// Indexed `SQLite` database at `path`. Recommended for production:
    /// durable, fast filtered queries, unbounded history.
    Sqlite,
}

/// Configuration for the session/turn store backend.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionPersistenceConfig {
    /// Backend for the session/turn index: `"memory"` (default), `"fs"` or
    /// `"sqlite"`.
    pub provider: SessionStoreProvider,
    /// For `"fs"`: directory holding `sessions/` and `turns/` subdirs.
    /// For `"sqlite"`: path to the database file (e.g. `sessions/sessions.db`).
    pub path: Option<String>,
}

/// How a worker is chosen among those that match a dispatch request
/// (`dispatch.policy`, or `policy` on one request).
///
/// A closed set: a name outside it is refused when the config or the request
/// is read, where it used to mean least-connections without saying so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DispatchPolicy {
    /// The worker with the fewest active sessions; the first of them on a tie.
    #[default]
    LeastConnections,
    /// Each worker in turn.
    RoundRobin,
    /// Any worker, each as likely as the next.
    Random,
}

impl DispatchPolicy {
    /// Index of the worker to use, given every candidate's load in order.
    /// `0` when there are none: the caller's lookup then finds nothing.
    ///
    /// `next_turn` hands out the caller's rotation counter; it is called at
    /// most once, and not at all for least-connections, so that policy never
    /// disturbs another's rotation.
    #[must_use]
    pub fn pick(self, loads: &[u32], next_turn: impl FnOnce() -> usize) -> usize {
        if loads.is_empty() {
            return 0;
        }
        match self {
            Self::LeastConnections => loads
                .iter()
                .enumerate()
                .min_by_key(|(_, load)| **load)
                .map_or(0, |(i, _)| i),
            Self::RoundRobin => next_turn() % loads.len(),
            Self::Random => {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos() as usize;
                nanos.wrapping_add(next_turn().wrapping_mul(0x9E37_79B9)) % loads.len()
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DispatchConfig {
    /// Routing policy: "least-connections" (default), "round-robin", "random".
    pub policy: DispatchPolicy,
    /// When true, reject dispatch requests that don't specify a pipeline filter.
    pub require_pipeline_match: bool,
    /// Admission control, per-tenant concurrency quota, and FIFO waiting queue.
    pub admission: AdmissionConfig,
}

/// Admission control, per-tenant quota, and FIFO queue settings (`[dispatch.admission]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdmissionConfig {
    /// Enable admission quotas and queueing. Default `false` (unbounded local dev).
    pub enabled: bool,
    /// Global active session ceiling across the fleet (`0` = sum of healthy worker `max_concurrent`).
    pub max_active_sessions: u32,
    /// Maximum concurrent (`active + leased + queued`) sessions per `tenant_id` (`0` = unlimited).
    pub max_per_tenant: u32,
    /// Maximum waiting callers in the FIFO queue (`0` = fast-reject with 429 when full).
    pub max_queue_size: usize,
    /// Maximum seconds a caller may wait in the queue before expiring.
    pub queue_timeout_s: u64,
    /// Seconds a granted lease holds a reserved slot before expiring if unclaimed.
    pub lease_ttl_s: u64,
    /// Initial session duration estimate (seconds) used for queue ETA calculation.
    pub avg_session_duration_hint_s: u64,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_active_sessions: 0,
            max_per_tenant: 0,
            max_queue_size: 0,
            queue_timeout_s: 120,
            lease_ttl_s: 15,
            avg_session_duration_hint_s: 90,
        }
    }
}

impl AdmissionConfig {
    /// Apply `VP_ADMISSION_*` environment variable overrides so container and
    /// Hugging Face Space deployments can tune quotas without editing TOML files.
    pub fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("VP_ADMISSION_ENABLED") {
            let s = v.trim();
            if !s.is_empty() {
                self.enabled =
                    matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
            }
        }
        if let Ok(v) = std::env::var("VP_ADMISSION_MAX_ACTIVE")
            && let Ok(n) = v.trim().parse::<u32>()
        {
            self.max_active_sessions = n;
        }
        if let Ok(v) = std::env::var("VP_ADMISSION_MAX_PER_TENANT")
            && let Ok(n) = v.trim().parse::<u32>()
        {
            self.max_per_tenant = n;
        }
        if let Ok(v) = std::env::var("VP_ADMISSION_MAX_QUEUE")
            && let Ok(n) = v.trim().parse::<usize>()
        {
            self.max_queue_size = n;
        }
        if let Ok(v) = std::env::var("VP_ADMISSION_QUEUE_TIMEOUT_S")
            && let Ok(n) = v.trim().parse::<u64>()
        {
            self.queue_timeout_s = n.max(5);
        }
        if let Ok(v) = std::env::var("VP_ADMISSION_LEASE_TTL_S")
            && let Ok(n) = v.trim().parse::<u64>()
        {
            self.lease_ttl_s = n.max(3);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrchestratorAuditConfig {
    pub shared_dir: PathBuf,
}

impl Default for OrchestratorAuditConfig {
    fn default() -> Self {
        Self {
            shared_dir: PathBuf::from("audit/"),
        }
    }
}

// ── Worker config ───────────────────────────────────────────

/// Unknown keys are an error: a table this struct does not read (a
/// pipeline setting placed in the wrong file) must fail at load rather
/// than be silently ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerConfig {
    pub id: Option<String>,
    pub max_concurrent: u32,
    pub debug_port: u16,
    pub debug_bind: String,
    /// Address the worker *advertises* to the orchestrator for its debug
    /// API, when the bind address is not reachable from the orchestrator —
    /// e.g. separate Docker containers, where a registered `0.0.0.0` falls
    /// back to the orchestrator's own loopback and every proxied live edit
    /// fails with 502. Use the compose service name (`"worker-custom:8085"`);
    /// a bare host defaults to the actual debug port. Unset: registers
    /// `{debug_bind}:{debug_port}` as before.
    pub advertise_address: Option<String>,
    /// *Browser-reachable* address of the client transport — what the
    /// orchestrator's `GET /api/v1/dispatch` hands out as `ws_url`. Unset:
    /// dispatch derives it from the bind address, which the orchestrator
    /// rewrites from `0.0.0.0` to `127.0.0.1` — right for one worker on the
    /// host, wrong as soon as two containerised workers publish different
    /// host ports (every dispatch then points at `127.0.0.1:8800`). Set it
    /// to what the browser can reach, e.g. `"localhost:8801"`; a bare host
    /// defaults to the actual transport port. The orchestrator itself (the
    /// benchmark runner) keeps using the internal `{bind}:{port}` address,
    /// so this never has to be reachable from inside the fleet.
    pub transport_advertise_address: Option<String>,
    pub orchestrator: WorkerOrchestratorConfig,
    /// Arbitrary tags for dispatch filtering (e.g. "gpu:a100", "region:eu-west").
    #[serde(default)]
    pub tags: Vec<String>,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            id: None,
            max_concurrent: 10,
            debug_port: 8081,
            debug_bind: "127.0.0.1".to_string(),
            advertise_address: None,
            transport_advertise_address: None,
            orchestrator: WorkerOrchestratorConfig::default(),
            tags: Vec::new(),
        }
    }
}

impl WorkerConfig {
    /// Refuse values the worker cannot run with, at load. A zero heartbeat
    /// interval panics the heartbeat task, and the worker would then drop
    /// out of the fleet while still serving.
    pub fn validate(&self) -> anyhow::Result<()> {
        require_nonzero(
            "[orchestrator] heartbeat_interval_s",
            self.orchestrator.heartbeat_interval_s,
        )?;
        require_nonzero(
            "[orchestrator] register_timeout_s",
            self.orchestrator.register_timeout_s,
        )?;
        Ok(())
    }
}

/// A misspelt key here (`endpont`) would otherwise parse and leave the
/// worker silently unregistered.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerOrchestratorConfig {
    pub endpoint: Option<String>,
    pub heartbeat_interval_s: u64,
    pub register_timeout_s: u64,
}

impl Default for WorkerOrchestratorConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            heartbeat_interval_s: 5,
            register_timeout_s: 10,
        }
    }
}
