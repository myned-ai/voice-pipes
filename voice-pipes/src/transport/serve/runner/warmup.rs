//! What a session does with the result of warming a provider up.
//!
//! A session warms its recogniser, its synthesiser and each text processor
//! in the background as it starts, so the cold-start cost (TLS handshake,
//! model load) is not paid on the caller's first turn. The three differ in
//! what they call; what follows the call is the same for all of them and
//! lives here.

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc;

use crate::audit::StreamingAuditSink;
use crate::component::{Component, HealthState, HealthStatus};
use crate::transport::{ErrorCode, ErrorComponent, ErrorSeverity, ServerControl, ServerMessage};

/// Which kind of provider was warmed, and how a failure is told to the
/// client.
#[derive(Debug, Clone)]
pub(super) struct Stage {
    /// Component name in logs and the `warmup_completed` trace event.
    component: &'static str,
    /// What the client is told failed.
    code: ErrorCode,
    error_component: ErrorComponent,
    /// How the provider is called in the message to the client.
    noun: &'static str,
}

impl Stage {
    pub(super) const STT: Self = Self {
        component: "stt",
        code: ErrorCode::SttWarmupFailed,
        error_component: ErrorComponent::Stt,
        noun: "STT provider",
    };
    pub(super) const TTS: Self = Self {
        component: "tts",
        code: ErrorCode::TtsWarmupFailed,
        error_component: ErrorComponent::Tts,
        noun: "TTS provider",
    };
    pub(super) const LLM: Self = Self {
        component: "llm",
        code: ErrorCode::LlmWarmupFailed,
        error_component: ErrorComponent::Llm,
        noun: "text processor",
    };
}

/// Where a warm-up's outcome goes: the session's client and its capture.
#[derive(Clone)]
pub(super) struct Reporter {
    pub(super) session_id: String,
    pub(super) out_tx: mpsc::Sender<ServerMessage>,
    pub(super) audit: Option<StreamingAuditSink>,
}

impl Reporter {
    /// A provider that was warmed when the worker started: nothing was done
    /// for this session, and the capture says so.
    pub(super) fn already_warm(&self, stage: &Stage, provider: &str) {
        self.trace(stage, provider, 0, None);
    }

    /// Record a warm-up that began at `started` and ended with `result`.
    ///
    /// A failure means the backend is unreachable or not loaded: the
    /// component is marked unhealthy, so `/health` reports it, and the client
    /// is warned now instead of finding out on its first turn. A success
    /// clears an earlier unhealthy mark, so a backend that came back shows as
    /// recovered; degraded and healthy are the auto-degrader's and are left
    /// alone.
    pub(super) async fn finished<E: std::fmt::Display>(
        &self,
        stage: &Stage,
        provider: &str,
        started: Instant,
        result: Result<(), E>,
        component: Option<Arc<dyn Component>>,
    ) {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let error = result.err().map(|e| e.to_string());
        tracing::debug!(
            session_id = %self.session_id,
            component = stage.component,
            provider,
            elapsed_ms,
            ok = error.is_none(),
            "warm-up done"
        );
        if let Some(reason) = error.as_deref() {
            if let Some(component) = &component {
                component.set_health(HealthStatus::unhealthy(format!("warm-up failed: {reason}")));
            }
            let _ = self
                .out_tx
                .send(ServerMessage::Control(ServerControl::Error {
                    code: stage.code,
                    message: format!("{} '{provider}' is unavailable: {reason}", stage.noun),
                    severity: ErrorSeverity::Warning,
                    turn_id: None,
                    component: Some(stage.error_component.clone()),
                }))
                .await;
        } else if let Some(component) = &component
            && component.health().state == HealthState::Unhealthy
        {
            component.set_health(HealthStatus::healthy());
        }
        self.trace(stage, provider, elapsed_ms, error);
    }

    /// The `warmup_completed` trace event, from which the diagnostic report
    /// shows whether the first utterance overlapped a warm-up still running.
    fn trace(&self, stage: &Stage, provider: &str, elapsed_ms: u64, error: Option<String>) {
        let Some(audit) = &self.audit else {
            return;
        };
        audit.record(crate::audit::AuditEvent::Trace(
            crate::audit::TraceEvent::new(
                stage.component,
                "warmup_completed",
                serde_json::json!({
                    "component": stage.component,
                    "provider": provider,
                    "elapsed_ms": elapsed_ms,
                    "ok": error.is_none(),
                    "error": error,
                }),
            ),
        ));
    }
}

#[cfg(test)]
#[path = "tests/warmup.rs"]
mod tests;
