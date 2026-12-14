//! The listening half of a scripted client: what of the agent's audio a caller
//! would have heard, and the playback reports the engine expects from a client.
//!
//! The engine cuts the conversation history to what a client says it played,
//! and returns to `listening` only when the client says it is done. A client
//! that reports neither leaves the agent believing it said everything.

use super::*;

/// Sample rate the scripted barge-in client negotiates in both directions.
pub(super) const CLIENT_RATE: u32 = 16_000;

/// A speaker that plays audio as it arrives, at real time, without a break in
/// what it has buffered.
#[derive(Debug, Default)]
pub(super) struct PlaybackClock {
    received: Duration,
    buffered_until: Option<Instant>,
}

impl PlaybackClock {
    pub(super) fn push(&mut self, now: Instant, audio: Duration) {
        let start = self.buffered_until.map_or(now, |end| end.max(now));
        self.buffered_until = Some(start + audio);
        self.received += audio;
    }

    /// Audio played by `now`.
    pub(super) fn played(&self, now: Instant) -> Duration {
        let pending = self
            .buffered_until
            .map_or(Duration::ZERO, |end| end.saturating_duration_since(now));
        self.received.saturating_sub(pending)
    }

    pub(super) fn is_playing(&self, now: Instant) -> bool {
        self.buffered_until.is_some_and(|end| end > now)
    }

    pub(super) fn ends_at(&self) -> Option<Instant> {
        self.buffered_until
    }

    /// All the audio received so far.
    pub(super) fn received(&self) -> Duration {
        self.received
    }
}

/// Audio carried by one binary frame and whether it ends the utterance.
/// `None` for a frame that is not 16-bit PCM.
pub(super) fn pcm_frame(bytes: &[u8]) -> Option<(Duration, bool)> {
    use voice_pipes::transport::wire::{BinaryHeader, MSG_TYPE_AUDIO_PCM_I16};
    let (header, payload) = BinaryHeader::decode(bytes).ok()?;
    if header.msg_type != MSG_TYPE_AUDIO_PCM_I16 {
        return None;
    }
    let samples = (payload.len() / 2) as u64;
    Some((
        Duration::from_micros(samples * 1_000_000 / u64::from(CLIENT_RATE)),
        header.is_end_of_utterance() || header.is_end_of_response(),
    ))
}

pub(super) fn playback_report(utterance_id: u32, played: Duration) -> serde_json::Value {
    serde_json::json!({
        "type": "control",
        "payload": {
            "action": "playback_report",
            "utterance_id": utterance_id,
            "last_played_offset_ms": played.as_millis() as u64,
        }
    })
}

pub(super) fn playback_complete(utterance_id: u32) -> serde_json::Value {
    serde_json::json!({
        "type": "control",
        "payload": { "action": "playback_complete", "utterance_id": utterance_id }
    })
}

/// Tell the engine a finished reply was played out. Without it the engine takes
/// the next typed turn for an interruption and marks the reply unheard.
pub(super) async fn acknowledge_playback<Si>(sink: &mut Si, utterance_id: Option<u32>)
where
    Si: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let Some(id) = utterance_id else { return };
    let msg = playback_complete(id).to_string();
    if let Err(e) = sink.send(Message::Text(msg.into())).await {
        warn!(error = %e, "could not report playback as complete");
    }
}

#[cfg(test)]
#[path = "tests/playback.rs"]
mod tests;
