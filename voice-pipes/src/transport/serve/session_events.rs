//! A session's own pipeline-event channel, and the task that writes what is
//! sent on it into that session's capture.
//!
//! Events carry an utterance id and no session id, so a recorder fed from one
//! broadcast channel shared by the whole worker would fail in two silent ways:
//!
//!  - **Sessions would record each other.** A capture would hold other
//!    sessions' `turn_metrics_ready` rows under its own utterance ids. The
//!    report keeps the richest snapshot per id and breaks ties on the larger
//!    `total_ms`, so a turn's numbers could be replaced by a slower turn from
//!    a different session.
//!  - **The task would never end.** It loops until the channel closes, and a
//!    worker-wide channel closes only when the worker exits. So it would
//!    outlive its session and go on appending every later session's events to
//!    a finished capture -- a stored session's report would change as others
//!    ran.
//!
//! A channel per session removes both at the root: nothing else can arrive on
//! it, and it closes when the session's last sender is dropped, which ends the
//! task.

use tokio::sync::broadcast;

use crate::audit::{AuditEvent, StreamingAuditSink};
use crate::pipeline::events::PipelineEvent;

/// Events buffered for a slow reader before the oldest are dropped. A turn
/// produces a handful, so this is many turns of slack.
const CAPACITY: usize = 256;

/// Create this session's event channel, with the task that records what is
/// sent on it and passes a copy up to the worker's observers.
///
/// The returned sender is the session's only source of pipeline events:
/// everything the session emits goes through it and is recorded exactly once.
/// Do not also record an event by hand where it is sent -- it would then be
/// written twice.
///
/// `observers` is the worker-wide channel. It is written to and never read
/// from here: it exists for something watching the worker as a whole, and
/// because events carry no session id, anything that *recorded* from it would
/// be recording every session at once.
pub(super) fn session_event_channel(
    audit: Option<&StreamingAuditSink>,
    observers: &broadcast::Sender<PipelineEvent>,
) -> broadcast::Sender<PipelineEvent> {
    let (tx, rx) = broadcast::channel(CAPACITY);
    tokio::spawn(record_session_events(rx, audit.cloned(), observers.clone()));
    tx
}

/// Record and relay each event until the session's senders are gone.
async fn record_session_events(
    mut rx: broadcast::Receiver<PipelineEvent>,
    audit: Option<StreamingAuditSink>,
    observers: broadcast::Sender<PipelineEvent>,
) {
    loop {
        match rx.recv().await {
            Ok(event) => {
                // Stamped here, as close to the event as this task gets; the
                // line is written later, by the sink's own task.
                let at = std::time::SystemTime::now();
                // An error here only means nobody is observing.
                let _ = observers.send(event.clone());
                if let Some(audit) = &audit {
                    audit.record(AuditEvent::Pipeline(event, at));
                }
            }
            // Fell behind and lost some. Say so and carry on: stopping here --
            // which a plain `while let Ok(..)` does -- would silently drop
            // every event for the rest of the session over one slow moment.
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(
                    missed,
                    "session event recorder fell behind; events were dropped"
                );
            }
            // Every sender is gone: the session is over.
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

#[cfg(test)]
#[path = "tests/session_events.rs"]
mod tests;
