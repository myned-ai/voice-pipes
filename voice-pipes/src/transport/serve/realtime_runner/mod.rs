//! Realtime S2S session runner, split across submodules by concern.
//!
//! When a pipeline config contains a `[realtime_provider]` block, the
//! transport dispatcher routes the session here instead of the classic
//! STT -> LLM -> TTS runner in [`super::runner`]. The realtime backend
//! (`OpenAI` Realtime, Gemini Live, …) owns the full speech-to-speech
//! round-trip; this runner is essentially a bidirectional bridge
//! between the transport session and the [`RealtimeClient`].

pub(super) mod context;
pub(super) mod endpoint_observer;
mod session;
pub(super) mod turn;

#[cfg(test)]
#[path = "tests/suite/mod.rs"]
mod tests;

use crate::realtime::RealtimeProtocol;
use crate::transport::session::TransportSession;

use super::setup;
use super::state::TransportState;

use super::outcome::SessionOutcome;
use session::RealtimeSession;

/// Run a single client session backed by a Realtime S2S provider.
///
/// Returns `(handshake_session_id, result)` mirroring
/// [`super::runner::run_session`]'s inner contract so the outer
/// `run_session` accounting (`active_sessions` counter, lifecycle event,
/// final log line) works uniformly across classic and realtime modes.
///
/// The pump token is cancelled on every way out of this function. The
/// duration watchdog and the pump wait on it, and the watchdog holds an
/// `out_tx` clone that keeps the pacer alive: without this, a session that
/// ended by itself left them running until the session duration limit.
pub(super) async fn run_realtime_session_inner(
    session: Box<dyn TransportSession + Send>,
    state: &TransportState,
    proto: Box<dyn RealtimeProtocol>,
) -> SessionOutcome {
    let Some(boot) = setup::bootstrap_session(session, state).await else {
        return SessionOutcome::no_handshake();
    };
    let _pump_cancel_on_exit = boot.pump_cancel.clone().drop_guard();

    // Boxed: the open future carries the connect span and the provider
    // handshake state, too large to hold inline on the task's stack.
    let mut session = match Box::pin(RealtimeSession::open(boot, state, proto)).await {
        Ok(session) => session,
        Err(outcome) => return outcome,
    };
    let end = session.run().await;
    session.close(end).await
}
