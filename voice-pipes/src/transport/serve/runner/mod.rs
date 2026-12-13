//! Session runner -- orchestrates a single client through the full voice pipeline.
//!
//! Wires transport sessions into the voice pipeline, providing the
//! full audio round-trip: client audio -> STT -> LLM -> TTS -> client audio.

pub(super) mod context;
mod session;
mod tool_wait;
pub(super) mod utils;
mod warmup;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::transport::session::TransportSession;
use crate::transport::{ClientMessage, ServerControl, ServerMessage};

use super::setup;
use super::state::TransportState;
use super::turn;

#[cfg(feature = "realtime")]
use super::outcome::SessionError;
use super::outcome::SessionOutcome;
use session::ClassicSession;

/// One counted place among the worker's live sessions.
///
/// Taking it increments `TransportState::active_sessions`; dropping it
/// decrements, so the count is corrected even if the runner panics (a manual
/// decrement after the await was skipped on any panic and burned the slot
/// until `/readyz` rejected everything).
#[derive(Debug)]
pub struct SessionSlot {
    state: Arc<TransportState>,
}

impl SessionSlot {
    /// Reserve a slot only while the worker is under `max_sessions`.
    ///
    /// The check and the increment are one atomic step. A handler that read
    /// the count and left the increment to the session let a burst of
    /// upgrades all pass the check and run past the cap.
    pub fn try_reserve(state: &Arc<TransportState>) -> Option<Self> {
        let max = state.max_sessions;
        let mut seen = state.active_sessions.load(Ordering::Acquire);
        // A compare-and-swap loop: it retries only when another upgrade
        // changed the count between the read and the write.
        loop {
            if seen >= max {
                return None;
            }
            match state.active_sessions.compare_exchange_weak(
                seen,
                seen + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self::counted(state)),
                Err(now) => seen = now,
            }
        }
    }

    /// Take a slot whatever the count: for callers that admit sessions by
    /// their own rule (an in-process transport, a test).
    pub fn take(state: &Arc<TransportState>) -> Self {
        state.active_sessions.fetch_add(1, Ordering::AcqRel);
        Self::counted(state)
    }

    fn counted(state: &Arc<TransportState>) -> Self {
        if let Some(notify) = &state.active_sessions_notify {
            notify.notify_one();
        }
        Self {
            state: Arc::clone(state),
        }
    }
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.state.active_sessions.fetch_sub(1, Ordering::AcqRel);
        if let Some(notify) = &self.state.active_sessions_notify {
            notify.notify_one();
        }
    }
}

/// Run a single client session through the full voice pipeline.
///
/// Spawns a session pump (transport <-> channels), STT task, and an
/// orchestrator loop that manages per-utterance processing.
/// Exits when the transport connection closes or an unrecoverable
/// error occurs.
pub async fn run_session(session: Box<dyn TransportSession + Send>, state: Arc<TransportState>) {
    let slot = SessionSlot::take(&state);
    run_session_in(session, state, slot).await;
}

/// [`run_session`] in a slot the caller already holds: a network handler
/// reserves it with [`SessionSlot::try_reserve`] before it accepts the
/// upgrade, so the session cap holds under a burst.
pub async fn run_session_in(
    session: Box<dyn TransportSession + Send>,
    state: Arc<TransportState>,
    slot: SessionSlot,
) {
    // Held to the end of the session, panic unwind included.
    let _slot = slot;
    // Pre-handshake transport-layer id, used only for early diagnostics
    // before we've negotiated the canonical session_id from the session
    // store.  The orchestrator and capture artefacts both key off the
    // post-handshake id (see `handshake.session_id` inside
    // `run_session_inner`), so we *must not* report lifecycle events
    // using this transport id -- they would never link up to the
    // captures dir on disk.
    let transport_id = session.metadata().session_id.clone();
    let tenant_id = session.metadata().tenant_id.clone();

    // ── Dispatch: classic STT/LLM/TTS vs. realtime S2S ──────
    //
    // When the loaded config has `[realtime_provider]`, hand the session
    // off to the realtime runner. We build the provider protocol per
    // session (not at server startup) because the factory shape is cheap
    // and per-session voice / instructions may diverge from the static
    // config in a future revision.
    let SessionOutcome {
        session_id: handshake_session_id,
        result,
    } = {
        #[cfg(feature = "realtime")]
        {
            if state.config.realtime_provider.is_some() {
                let store_arc = state.param_registry.store("realtime");
                let store_ref = store_arc.as_ref().and_then(|s| {
                    s.as_any()
                        .downcast_ref::<crate::api::param_store::AtomicParamStore>()
                });
                match crate::config::build_realtime_protocol(&state.config, store_ref) {
                    Ok(Some(proto)) => {
                        // Boxed: the realtime and classic runner futures are
                        // sibling arms of one state machine, so their sizes
                        // add up; keeping the (larger) realtime one on the
                        // heap keeps `run_session` under clippy's
                        // `large_futures` threshold at one allocation per
                        // session.
                        Box::pin(super::realtime_runner::run_realtime_session_inner(
                            session, &state, proto,
                        ))
                        .await
                    }
                    Ok(None) => {
                        // realtime_provider was Some at the check above but
                        // factory returned None -- treat as an internal
                        // mismatch and fall back to the classic path so the
                        // client at least gets a SESSION_CREATE_FAILED.
                        warn!(
                            transport_id = %transport_id,
                            "build_realtime_protocol returned None despite realtime_provider config; falling back to classic"
                        );
                        run_session_inner(session, &state).await
                    }
                    Err(e) => {
                        warn!(
                            transport_id = %transport_id,
                            error = %e,
                            "build_realtime_protocol failed; closing session"
                        );
                        SessionOutcome {
                            session_id: None,
                            result: Err(SessionError::ProtocolBuild(e)),
                        }
                    }
                }
            } else {
                run_session_inner(session, &state).await
            }
        }
        #[cfg(not(feature = "realtime"))]
        {
            run_session_inner(session, &state).await
        }
    };

    // `_active_guard` decrements `active_sessions` when it drops at the end of
    // this function (or on a panic unwind).

    // Mark the session disconnected so it enters the reconnect grace window and
    // is later reclaimed by the reaper (or evicted under capacity pressure).
    // Without this the store slot leaks forever and the worker stops accepting
    // new connections after `max_sessions` handshakes. A no-op if the handshake
    // never created a store session. This is also what makes Resume reachable:
    // the token stays valid for the grace period after the transport drops.
    if let Some(sid) = handshake_session_id.as_ref() {
        state.session_store.disconnect(sid);
    }

    // Push session-ended event to the orchestrator using the same id
    // that the captures sink + client `session_ready` used.  Skip when
    // the handshake never completed (no session was ever created in
    // the session store).
    if let (Some(sid), Some(tx)) = (
        handshake_session_id.as_ref(),
        state.session_event_tx.as_ref(),
    ) {
        let (final_status, tags) = match &result {
            Ok(done) => (
                crate::api::types::SessionStatus::Completed,
                done.tags.clone(),
            ),
            Err(_) => (crate::api::types::SessionStatus::Error, Vec::new()),
        };
        let rec = turn::make_session_record(
            sid,
            tenant_id,
            final_status,
            Some(chrono::Utc::now()),
            tags,
            None,
            &state,
            None,
        );
        turn::emit_record(tx, rec, "session");
    }

    let log_id = handshake_session_id
        .as_deref()
        .unwrap_or(transport_id.as_str());
    match result {
        Ok(done) => info!(
            session_id = %log_id,
            ended = done.end.as_str(),
            "session ended normally"
        ),
        Err(e) => warn!(
            session_id = %log_id,
            kind = e.kind(),
            error = %e,
            "session ended with error"
        ),
    }
}

// ── Orchestrator ────────────────────────────────────────────

// The replay helper lives in `setup.rs` with the shared `SetupDrain`; its
// unit tests are among this module's.
#[cfg(test)]
use super::setup::replay_held_frames;

/// Why a session is closing, as its `Closing` frame says it.
pub(crate) fn closing_reason(state: &TransportState) -> &'static str {
    if state.shutdown.is_cancelled() {
        "worker_shutdown"
    } else {
        "session_ended"
    }
}

/// Run one classic session from handshake to teardown.
///
/// The pump token is cancelled on every way out of this function. The
/// duration watchdog and the pump wait on it, and the watchdog holds an
/// `out_tx` clone that keeps the pacer alive: without this, a session that
/// ended by itself left them running until the session duration limit.
pub(in crate::transport::serve) async fn run_session_inner(
    session: Box<dyn TransportSession + Send>,
    state: &TransportState,
) -> SessionOutcome {
    let Some(boot) = setup::bootstrap_session(session, state).await else {
        return SessionOutcome::no_handshake();
    };
    let _pump_cancel_on_exit = boot.pump_cancel.clone().drop_guard();

    let mut session = match ClassicSession::open(boot, state).await {
        Ok(session) => session,
        Err(outcome) => return outcome,
    };
    let end = session.run().await;
    session.close(end).await
}

// ── Session pump ────────────────────────────────────────────

/// The longest the idle offer waits for a bound agent to take the prompt
/// before the configured message is spoken instead.
const IDLE_OFFER_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Smoothing for the send-latency EMA. Deliberately slow: this signal is
/// sampled on every outbound frame, so a single slow write must not be able
/// to move the tier by itself.
const SEND_LATENCY_ALPHA: f64 = 0.1;

/// How often the smoothed send latency is reported to the adaptive
/// controller. The EMA updates on every frame; reporting it that often
/// would make the controller's streak for this signal count frames rather
/// than seconds.
const SEND_LATENCY_REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Pump task that exclusively owns the transport session.
///
/// Reads inbound messages via `session.recv()` and forwards them to
/// `in_tx`.  Reads outbound messages from `out_rx` and sends them
/// via `session.send()`.  Exits when the session closes, the cancel
/// token fires, or either channel is dropped. The `realtime_runner`
/// sibling reuses it, so both paths share the same pump semantics
/// (including barge-in audio suppression).
pub(super) async fn session_pump(
    mut session: Box<dyn TransportSession + Send>,
    in_tx: mpsc::Sender<ClientMessage>,
    mut out_rx: mpsc::Receiver<ServerMessage>,
    cancel: CancellationToken,
    suppress_audio: Arc<AtomicBool>,
    observations: crate::transport::adaptive::ObservationSink,
) {
    let mut suppressed_count: u64 = 0;
    // S4: how long the socket write itself takes, smoothed. Axum's sink
    // exposes no buffered-byte count, so this stands in for kernel
    // send-buffer pressure -- when the buffer is full, `send` blocks. It is a
    // proxy, but a sub-second one that needs nothing from the client.
    let mut send_latency_ema: Option<f64> = None;
    let mut send_latency_reported_at: Option<std::time::Instant> = None;
    loop {
        tokio::select! {
            biased;

            () = cancel.cancelled() => break,

            msg = out_rx.recv() => {
                match msg {
                    Some(m) => {
                        // Drop stale audio messages when barge-in is in progress.
                        if matches!(m, ServerMessage::Audio(_))
                            && suppress_audio.load(Ordering::Acquire)
                        {
                            suppressed_count += 1;
                            if suppressed_count == 1 || suppressed_count.is_multiple_of(10) {
                                debug!(
                                    suppressed_count,
                                    "session_pump: suppressing audio frame (barge-in)"
                                );
                            }
                            continue;
                        }
                        if suppressed_count > 0 && !matches!(m, ServerMessage::Audio(_)) {
                            debug!(
                                total_suppressed = suppressed_count,
                                "session_pump: finished suppressing audio"
                            );
                            suppressed_count = 0;
                        }
                        let started = std::time::Instant::now();
                        // `Closing` is by contract the last frame of
                        // a session. Exiting right after it is written lets
                        // the runner *await* this pump (bounded) instead of
                        // cancelling it, so `SessionSummary` and `Closing`
                        // reach the client on server-initiated endings too.
                        let is_closing =
                            matches!(m, ServerMessage::Control(ServerControl::Closing { .. }));
                        if let Err(e) = session.send(m).await {
                            debug!(error = %e, "session send failed");
                            break;
                        }
                        if is_closing {
                            break;
                        }
                        // Smoothed so one slow write (a GC pause, a scheduler
                        // hiccup) cannot move the tier on its own.
                        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                        let ema = send_latency_ema
                            .map_or(elapsed, |prev| SEND_LATENCY_ALPHA * elapsed
                                + (1.0 - SEND_LATENCY_ALPHA) * prev);
                        send_latency_ema = Some(ema);
                        let due = send_latency_reported_at
                            .is_none_or(|at| at.elapsed() >= SEND_LATENCY_REPORT_INTERVAL);
                        if due {
                            send_latency_reported_at = Some(std::time::Instant::now());
                            observations.observe(crate::transport::adaptive::Observation {
                                send_latency_ms: Some(ema as u64),
                                ..Default::default()
                            });
                        }
                    }
                    None => break,
                }
            }

            result = session.recv() => {
                match result {
                    Ok(Some(m)) => {
                        if in_tx.send(m).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        debug!(error = %e, "session recv failed");
                        break;
                    }
                }
            }
        }
    }

    let _ = session.close("session ending").await;
}

#[cfg(test)]
#[path = "tests/runner.rs"]
mod tests;
