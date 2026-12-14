//! What the scripted barge-in client sees and plays, from the first turn to
//! the end of the agent's reaction. Holds no socket: it is fed frames with the
//! time they arrived and says which playback reports to send.

use super::*;

/// One utterance of the agent, as it reached the client.
pub(super) struct AgentTurn {
    pub(super) id: u32,
    pub(super) captions: Vec<String>,
    pub(super) captions_seen: CaptionsSeen,
    pub(super) full_text: Option<String>,
    pub(super) clock: PlaybackClock,
    pub(super) first_audio_at: Option<Instant>,
    /// The last audio frame arrived.
    pub(super) ended: bool,
    /// Flushed, or reported as played out: nothing more to report.
    pub(super) settled: bool,
}

impl AgentTurn {
    pub(super) fn new(id: u32) -> Self {
        Self {
            id,
            captions: Vec::new(),
            captions_seen: CaptionsSeen::default(),
            full_text: None,
            clock: PlaybackClock::default(),
            first_audio_at: None,
            ended: false,
            settled: false,
        }
    }

    pub(super) fn text(&self) -> String {
        if let Some(full) = &self.full_text {
            return full.clone();
        }
        join_reply(&self.captions)
    }
}

/// When the interrupt fired and what it cut into.
struct Fired {
    at: Instant,
    /// The agent's utterance at that moment.
    target: Option<u32>,
    speaking: bool,
}

#[derive(Default)]
pub(super) struct InterruptWatch {
    /// In the order they were last captioned: audio belongs to the last one.
    turns: Vec<AgentTurn>,
    /// Text the agent sent outside captions after the interruption.
    messages: Vec<String>,
    fired: Option<Fired>,
    interrupted_at: Option<Instant>,
    recovered_at: Option<Instant>,
    /// The pipeline took the next turn without listening first, as it does
    /// for typed text, so a later `listening` is not its recovery.
    next_turn_begun: bool,
    heard: Option<Duration>,
    heard_text: Option<String>,
    overrun: Duration,
    last_content: Option<Instant>,
    reply_completed: bool,
    /// Provider transcription of the interrupting utterance, when echoed.
    stt_text: Option<String>,
    /// The provider connection dropped (`clear_audio` with reason
    /// `provider_closed`): an infrastructure failure, not a barge-in.
    provider_error: Option<String>,
    /// An `error` control message, taken by the caller.
    pub(super) server_error: Option<String>,
    pub(super) closing: bool,
}

// ── What the client asks ────────────────────────────────────

impl InterruptWatch {
    fn find(&self, id: Option<u32>) -> Option<&AgentTurn> {
        self.turns.iter().find(|t| Some(t.id) == id)
    }

    fn target(&self) -> Option<u32> {
        self.fired.as_ref().and_then(|f| f.target)
    }

    /// When the agent's first audio arrived.
    pub(super) fn first_audio_at(&self) -> Option<Instant> {
        self.turns.iter().filter_map(|t| t.first_audio_at).min()
    }

    pub(super) fn interrupted(&self) -> bool {
        self.interrupted_at.is_some()
    }

    /// Whether the interrupt has run its course: the pipeline listens again,
    /// or it was not interrupted and has played everything.
    pub(super) fn settled(&self) -> bool {
        self.recovered_at.is_some() || (!self.interrupted() && self.turns.iter().all(|t| t.settled))
    }

    /// Whether the agent has taken its turn after the interruption and
    /// everything it said has played. Its audio trails the turn's metrics, so
    /// this holds only once nothing has arrived for a moment.
    pub(super) fn answered(&self, now: Instant) -> bool {
        const QUIET: Duration = Duration::from_millis(500);
        self.reply_completed
            && self.turns.iter().all(|t| t.settled)
            && self.last_content.is_some_and(|at| now >= at + QUIET)
    }

    /// The last time something of substance arrived, or will stop playing.
    pub(super) fn busy_until(&self) -> Option<Instant> {
        self.turns
            .iter()
            .filter(|t| !t.settled)
            .filter_map(|t| t.clock.ends_at())
            .chain(self.last_content)
            .max()
    }

    /// When the next complete utterance will have played out.
    pub(super) fn next_playback_end(&self) -> Option<Instant> {
        self.turns
            .iter()
            .filter(|t| t.ended && !t.settled)
            .filter_map(|t| t.clock.ends_at())
            .min()
    }

    /// `playback_complete` for every utterance that has played out by `now`.
    pub(super) fn finished_playing(&mut self, now: Instant) -> Vec<serde_json::Value> {
        self.turns
            .iter_mut()
            .filter(|t| t.ended && !t.settled && !t.clock.is_playing(now))
            .map(|t| {
                t.settled = true;
                playback_complete(t.id)
            })
            .collect()
    }
}

// ── What arrives ────────────────────────────────────────────

impl InterruptWatch {
    /// The interrupt is on its way.
    pub(super) fn interrupt_fired(&mut self, now: Instant) {
        let current = self.turns.last();
        self.fired = Some(Fired {
            at: now,
            target: current.map(|t| t.id),
            speaking: current.is_some_and(|t| !t.settled && (t.clock.is_playing(now) || !t.ended)),
        });
        self.last_content = Some(now);
    }

    pub(super) fn on_audio(&mut self, now: Instant, bytes: &[u8]) {
        let Some((audio, ends)) = pcm_frame(bytes) else {
            return;
        };
        self.last_content = Some(now);
        if self.fired.is_some() && !self.interrupted() {
            self.overrun += audio;
        }
        let Some(turn) = self.turns.last_mut() else {
            return;
        };
        turn.ended |= ends;
        // Audio that was under way when the client flushed is not played.
        if !turn.settled && !audio.is_zero() {
            turn.first_audio_at.get_or_insert(now);
            turn.clock.push(now, audio);
        }
    }

    /// Take in one JSON frame; returns the reports to send back.
    pub(super) fn on_text(&mut self, now: Instant, text: &str) -> Vec<serde_json::Value> {
        let Ok(env) = serde_json::from_str::<JsonEnvelope>(text) else {
            return Vec::new();
        };
        self.last_content = Some(now);
        match env.msg_type.as_str() {
            "message" | "text" => self.on_message(&env.payload),
            "audio_meta" => self.on_caption(&env.payload),
            "control" => return self.on_control(now, &env.payload),
            _ => {}
        }
        Vec::new()
    }

    fn on_message(&mut self, payload: &serde_json::Value) {
        if self.fired.is_none() {
            return;
        }
        let Some(text) = str_at(payload, "text") else {
            return;
        };
        let from_user = str_at(payload, "role") == Some("user")
            || str_at(payload, "message_id").is_some_and(|id| {
                ["stt-", "utterance-", "bench-"]
                    .iter()
                    .any(|p| id.starts_with(p))
            });
        if from_user {
            self.stt_text = Some(text.to_string());
        } else if self.interrupted() {
            self.messages.push(text.to_string());
        }
    }

    fn on_caption(&mut self, payload: &serde_json::Value) {
        let Some(id) = utterance_id(payload) else {
            return;
        };
        let mut turn = match self.turns.iter().position(|t| t.id == id) {
            Some(at) => self.turns.remove(at),
            None => AgentTurn::new(id),
        };
        if let Some(full) = str_at(payload, "full_text") {
            turn.full_text = Some(full.to_string());
        }
        if let Some(text) = str_at(payload, "text")
            && !turn.captions_seen.is_repeat(payload)
        {
            turn.captions.push(text.to_string());
        }
        self.turns.push(turn);
    }

    fn on_control(&mut self, now: Instant, payload: &serde_json::Value) -> Vec<serde_json::Value> {
        match str_at(payload, "action").unwrap_or("") {
            "clear_audio" => return self.on_clear_audio(now, payload),
            "text_truncated" => {
                let of_target = utterance_id(payload).is_none_or(|id| self.target() == Some(id));
                if self.fired.is_some() && of_target {
                    self.interrupted_at.get_or_insert(now);
                    if self.heard_text.is_none() {
                        self.heard_text = str_at(payload, "final_text").map(String::from);
                    }
                }
            }
            "turn_metrics" => self.on_turn_metrics(now, payload),
            "state_changed" if self.interrupted() => match str_at(payload, "state") {
                Some("listening") if !self.next_turn_begun => {
                    self.recovered_at.get_or_insert(now);
                }
                Some("processing" | "speaking") => self.next_turn_begun = true,
                _ => {}
            },
            "error" => {
                self.server_error =
                    Some(str_at(payload, "message").unwrap_or("unknown").to_string());
            }
            "closing" => self.closing = true,
            _ => {}
        }
        Vec::new()
    }

    /// Flush like a browser does: drop what is buffered, then tell the engine
    /// how much was played and that playback is over.
    fn on_clear_audio(
        &mut self,
        now: Instant,
        payload: &serde_json::Value,
    ) -> Vec<serde_json::Value> {
        if str_at(payload, "reason") == Some("provider_closed") {
            self.provider_error = Some("provider connection closed mid-scenario".to_string());
            return Vec::new();
        }
        let id = utterance_id(payload).or_else(|| self.turns.last().map(|t| t.id));
        let played = self.find(id).map(|t| t.clock.played(now));
        if self.fired.is_some() && !self.interrupted() {
            self.interrupted_at = Some(now);
            self.heard = played;
        }
        let Some(id) = id else { return Vec::new() };
        if let Some(turn) = self.turns.iter_mut().find(|t| t.id == id) {
            turn.settled = true;
        }
        vec![
            playback_report(id, played.unwrap_or_default()),
            playback_complete(id),
        ]
    }

    fn on_turn_metrics(&mut self, now: Instant, payload: &serde_json::Value) {
        let snapshot = payload.get("snapshot").unwrap_or(&serde_json::Value::Null);
        let id = utterance_id(snapshot);
        if let Some(text) = str_at(snapshot, "llm_response_text")
            && let Some(turn) = self.turns.iter_mut().find(|t| Some(t.id) == id)
            && text.len() > turn.text().len()
        {
            turn.full_text = Some(text.to_string());
        }
        if self.fired.is_none() {
            return;
        }
        let interrupted = [payload, snapshot]
            .iter()
            .any(|v| v.get("interrupted").and_then(serde_json::Value::as_bool) == Some(true));
        if interrupted {
            if self.provider_error.is_none() && (id.is_none() || id == self.target()) {
                self.interrupted_at.get_or_insert(now);
            }
        } else if self.interrupted() || (id.is_some() && id != self.target()) {
            self.reply_completed = true;
        }
    }
}

// ── What it amounts to ──────────────────────────────────────

impl InterruptWatch {
    /// The agent's utterances other than the one interrupted.
    fn replies(&self) -> impl Iterator<Item = &AgentTurn> {
        let target = self.target();
        self.turns.iter().filter(move |t| Some(t.id) != target)
    }

    fn reply_text(&self) -> Option<String> {
        let captioned: Vec<String> = self
            .replies()
            .map(AgentTurn::text)
            .filter(|t| !t.trim().is_empty())
            .collect();
        if captioned.is_empty() {
            (!self.messages.is_empty()).then(|| self.messages.concat())
        } else {
            Some(captioned.join(" "))
        }
    }

    /// Whether the agent spoke after the interruption without any text of it
    /// reaching the client, so what it said is unknown.
    pub(super) fn spoke_without_text(&self) -> bool {
        self.reply_text().is_none() && self.replies().any(|t| t.first_audio_at.is_some())
    }

    /// The reply to the interruption as a turn. `asked_at` is when the caller
    /// finished speaking; its latency runs from there to the reply's first
    /// audio.
    pub(super) fn reply_turn(&self, asked_at: Instant) -> TurnResult {
        let first_audio = self.replies().filter_map(|t| t.first_audio_at).min();
        TurnResult {
            turn_id: "interrupt-reply".to_string(),
            utterance_id: self.replies().next().map(|t| t.id),
            stt_text: self.stt_text.clone(),
            response_text: self.reply_text(),
            e2e_latency_ms: first_audio
                .and_then(|at| at.checked_duration_since(asked_at))
                .map(|d| d.as_secs_f64() * 1000.0),
            completed: self.reply_completed,
            agent_turns_seen: 0,
            expectation_failures: Vec::new(),
            error: self.provider_error.clone(),
        }
    }

    /// The interrupted turn; its latency runs from `sent_at`, when its prompt
    /// was sent, to its first audio.
    pub(super) fn initial_turn(&self, turn_id: &str, sent_at: Instant) -> TurnResult {
        let turn = self.find(self.target());
        TurnResult {
            turn_id: turn_id.to_string(),
            utterance_id: turn.map(|t| t.id),
            stt_text: None,
            response_text: turn.map(AgentTurn::text).filter(|t| !t.is_empty()),
            e2e_latency_ms: turn
                .and_then(|t| t.first_audio_at)
                .map(|at| at.duration_since(sent_at).as_secs_f64() * 1000.0),
            completed: false,
            agent_turns_seen: 0,
            expectation_failures: Vec::new(),
            error: None,
        }
    }

    pub(super) fn result(&self, trigger: &str) -> BargeInResult {
        let since = |from: Option<Instant>, to: Option<Instant>| {
            Some(to?.duration_since(from?).as_millis() as u64)
        };
        let fired_at = self.fired.as_ref().map(|f| f.at);
        BargeInResult {
            interrupted: self.interrupted(),
            trigger: self.interrupted().then(|| trigger.to_string()),
            barge_in_rtt_ms: since(fired_at, self.interrupted_at),
            tts_overrun_ms: self
                .interrupted()
                .then_some(self.overrun.as_millis() as u64),
            recovery_ms: since(self.interrupted_at, self.recovered_at),
            fired_while_speaking: self.fired.as_ref().map(|f| f.speaking),
            heard_ms: self.heard.map(|d| d.as_millis() as u64),
            heard_text: self.heard_text.clone(),
            ..Default::default()
        }
    }
}

fn str_at<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(serde_json::Value::as_str)
}

/// The `utterance_id` a payload carries.
pub(super) fn utterance_id(payload: &serde_json::Value) -> Option<u32> {
    payload
        .get("utterance_id")
        .and_then(serde_json::Value::as_u64)
        .and_then(|id| u32::try_from(id).ok())
}

#[cfg(test)]
#[path = "tests/interrupt_watch.rs"]
mod tests;
