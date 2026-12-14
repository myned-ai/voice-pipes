//! What the engine says while a client tool call runs and nobody speaks.
//!
//! `[agent.tool_wait]` is the safety net under an agent that dispatched a
//! slow client tool and went quiet: after `after_ms` of silence the engine
//! says the first phrase itself, after each further `repeat_ms` the next,
//! until the phrases run out or the result arrives. The countdown is pure
//! bookkeeping over the session loop's own clock: the loop tells it each
//! iteration whether a call is in flight and whether the session is idle,
//! and asks what to say when the deadline passes.

use std::time::Duration;

use tokio::time::Instant;

use crate::config::ToolWaitSettings;

/// The wait's countdown and what it has said so far.
pub(super) struct ToolWait {
    /// Silence before the first phrase; `None` turns the feature off.
    after: Option<Duration>,
    /// Silence between phrases; `None` stops after the first.
    repeat: Option<Duration>,
    phrases: Vec<String>,
    /// When the next phrase is due, while one is.
    pub(super) deadline: Option<Instant>,
    phrases_sent: usize,
    /// When the current wait began: the first iteration with a call in
    /// flight. Cleared when none is.
    started: Option<Instant>,
    /// When the silence the running countdown measures began.
    idle_since: Option<Instant>,
}

/// One phrase to say, with the waits it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Phrase {
    pub(super) text: String,
    /// Position in the configured list, from 0.
    pub(super) index: usize,
    /// Since the wait began.
    pub(super) waited: Duration,
    /// Since the agent last stopped speaking (or the wait began).
    pub(super) silence: Duration,
}

impl ToolWait {
    pub(super) fn from_config(settings: Option<&ToolWaitSettings>) -> Self {
        Self {
            after: settings.map(|s| Duration::from_millis(s.after_ms)),
            repeat: settings
                .and_then(|s| s.repeat_ms)
                .map(Duration::from_millis),
            phrases: settings.map(|s| s.phrases.clone()).unwrap_or_default(),
            deadline: None,
            phrases_sent: 0,
            started: None,
            idle_since: None,
        }
    }

    /// Phrases spoken in the current wait.
    pub(super) fn phrases_sent(&self) -> u32 {
        u32::try_from(self.phrases_sent).unwrap_or(u32::MAX)
    }

    /// Arm or disarm the countdown from what the loop sees this iteration:
    /// `waiting` while a client tool call is in flight, `idle` while
    /// nothing is being spoken or generated and the user is silent. A wait
    /// that ends resets the phrases for the next one; a wait that is not
    /// idle holds its countdown until it is.
    pub(super) fn arm(&mut self, now: Instant, waiting: bool, idle: bool) {
        let Some(after) = self.after else {
            return;
        };
        if !waiting {
            self.deadline = None;
            self.idle_since = None;
            self.phrases_sent = 0;
            self.started = None;
            return;
        }
        self.started.get_or_insert(now);
        let gap = if self.phrases_sent == 0 {
            Some(after)
        } else {
            self.repeat
        };
        let more = self.phrases_sent < self.phrases.len();
        match gap {
            Some(gap) if idle && more => {
                if self.deadline.is_none() {
                    self.deadline = Some(now + gap);
                    self.idle_since = Some(now);
                }
            }
            _ => {
                self.deadline = None;
                self.idle_since = None;
            }
        }
    }

    /// The deadline passed: what to say. `None` when the phrases are spent.
    pub(super) fn fire(&mut self, now: Instant) -> Option<Phrase> {
        self.deadline = None;
        let text = self.phrases.get(self.phrases_sent)?.clone();
        let index = self.phrases_sent;
        self.phrases_sent += 1;
        let since =
            |from: Option<Instant>| from.map_or(Duration::ZERO, |at| now.duration_since(at));
        Some(Phrase {
            text,
            index,
            waited: since(self.started),
            silence: since(self.idle_since.take()),
        })
    }
}

#[cfg(test)]
#[path = "tests/tool_wait.rs"]
mod tests;
