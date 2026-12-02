//! RTP playout timestamp tracking for WebRTC karaoke sync and telephony barge-in.
//!
//! Because the edge gateway paces outbound Opus RTP frames at 1.0x real-time
//! (one 20 ms frame = 960 ticks @ 48 kHz), it is the single source of truth for:
//!
//! 1. **Browser WebRTC clients (`DataChannel` present):** Emits `rtp_sync` JSON
//!    anchors (`phase: "start"` and `phase: "end"`) carrying exact 48 kHz RTP
//!    timestamps so browsers can read `RTCRtpReceiver.getSynchronizationSources()`
//!    for ±20 ms NetEQ-exact karaoke highlighting, barge-in `heard_ms`, and EOU.
//! 2. **Telephony / headless RTP endpoints (no `DataChannel`):** Tracks paced
//!    frame counts per utterance so the gateway itself can synthesize
//!    `playback_report(utt_id, heard_ms)` on `clear_audio` and
//!    `playback_complete(utt_id)` after natural EOU playout tail — keeping the
//!    core Voice Pipes worker 100% transport-agnostic.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Opus RTP clock rate (RFC 7587).
pub const OPUS_RTP_CLOCK_RATE: u32 = 48_000;
/// Duration of one paced Opus RTP frame in milliseconds.
pub const OPUS_FRAME_MS: u64 = 20;
/// Default estimated one-way playout delay (network + jitter buffer) subtracted
/// from paced audio when synthesizing telephony/headless `playback_report`s.
pub const DEFAULT_PLAYOUT_DELAY_MS: u64 = 80;
/// Tail grace after the final EOU RTP frame is paced before synthesizing
/// `playback_complete` for headless/telephony peers with no `DataChannel`.
pub const HEADLESS_PLAYOUT_TAIL: Duration = Duration::from_millis(100);

/// One outbound 20 ms Opus packet queued for RTP pacing, tagged with utterance
/// boundary metadata so `rtp_sync` anchors match the exact transmitted RTP ts.
#[derive(Debug, Clone)]
pub struct OutboundOpusPacket {
    pub payload: Vec<u8>,
    pub utterance_id: Option<u64>,
    pub is_first: bool,
    pub is_eou: bool,
}

#[derive(Debug, Clone)]
struct ActiveRtpUtterance {
    utterance_id: u64,
    last_sent_ts: u32,
    frames_sent: u64,
    eou_emitted: bool,
    eou_paced_at: Option<Instant>,
}

/// Tracks outbound utterance boundaries across the RTP pacer queue.
#[derive(Debug, Default)]
pub struct RtpUtteranceTracker {
    pending_utterance_id: Option<u64>,
    first_frame_queued: bool,
    active: Option<ActiveRtpUtterance>,
}

impl RtpUtteranceTracker {
    /// Record the `utterance_id` from an incoming `audio_meta` WS text frame.
    pub fn note_audio_meta(&mut self, utterance_id: u64) {
        if self.pending_utterance_id != Some(utterance_id) {
            self.pending_utterance_id = Some(utterance_id);
            self.first_frame_queued = false;
        }
    }

    /// Wrap an encoded 20 ms Opus frame with utterance start/EOU tags.
    pub fn tag_packet(&mut self, payload: Vec<u8>, is_eou: bool) -> OutboundOpusPacket {
        let is_first = self.pending_utterance_id.is_some() && !self.first_frame_queued;
        if is_first {
            self.first_frame_queued = true;
        }
        OutboundOpusPacket {
            payload,
            utterance_id: self.pending_utterance_id,
            is_first,
            is_eou,
        }
    }

    /// Record that `pkt` was just written to RTP at `rtp_timestamp` (48 kHz)
    /// and return any `rtp_sync` `DataChannel` JSON envelopes to transmit.
    pub fn on_frame_paced(
        &mut self,
        pkt: &OutboundOpusPacket,
        rtp_timestamp: u32,
        now: Instant,
    ) -> Vec<String> {
        let mut envelopes = Vec::new();
        let Some(utt_id) = pkt.utterance_id else {
            return envelopes;
        };

        if pkt.is_first || self.active.as_ref().map(|a| a.utterance_id) != Some(utt_id) {
            self.active = Some(ActiveRtpUtterance {
                utterance_id: utt_id,
                last_sent_ts: rtp_timestamp,
                frames_sent: 1,
                eou_emitted: false,
                eou_paced_at: None,
            });
            envelopes.push(rtp_sync_start_json(utt_id, rtp_timestamp));
        } else if let Some(active) = self.active.as_mut() {
            active.last_sent_ts = rtp_timestamp;
            active.frames_sent = active.frames_sent.saturating_add(1);
        }

        if pkt.is_eou
            && let Some(active) = self.active.as_mut()
            && !active.eou_emitted
        {
            active.eou_emitted = true;
            active.eou_paced_at = Some(now);
            let duration_ms = active.frames_sent.saturating_mul(OPUS_FRAME_MS);
            envelopes.push(rtp_sync_end_json(utt_id, rtp_timestamp, duration_ms));
        }

        envelopes
    }

    /// Emit an `rtp_sync` end anchor when an empty `FLAG_END_OF_UTTERANCE`
    /// binary frame arrives after all audio packets were already paced out.
    pub fn on_empty_eou(&mut self, now: Instant) -> Option<String> {
        let active = self.active.as_mut()?;
        if active.eou_emitted {
            return None;
        }
        active.eou_emitted = true;
        active.eou_paced_at = Some(now);
        let duration_ms = active.frames_sent.saturating_mul(OPUS_FRAME_MS);
        Some(rtp_sync_end_json(
            active.utterance_id,
            active.last_sent_ts,
            duration_ms,
        ))
    }

    /// Handle barge-in (`clear_audio`): reset pending/active utterance state
    /// and return `(utterance_id, estimated_heard_ms)` for telephony/headless
    /// peers that have no `DataChannel` client to send `playback_report`.
    pub fn on_clear_audio(
        &mut self,
        clear_utterance_id: Option<u64>,
        playout_delay_ms: u64,
    ) -> Option<(u64, u64)> {
        self.pending_utterance_id = None;
        self.first_frame_queued = false;
        let active = self.active.take();
        match active {
            Some(a) => {
                let utt_id = clear_utterance_id.unwrap_or(a.utterance_id);
                let paced_ms = a.frames_sent.saturating_mul(OPUS_FRAME_MS);
                let heard_ms = paced_ms.saturating_sub(playout_delay_ms);
                Some((utt_id, heard_ms))
            }
            None => clear_utterance_id.map(|utt_id| (utt_id, 0)),
        }
    }

    /// For headless/telephony peers (no `DataChannel`), returns `Some(utt_id)`
    /// once the final EOU frame has been paced and `playout_tail` has elapsed.
    pub fn poll_headless_completion(
        &mut self,
        now: Instant,
        playout_tail: Duration,
    ) -> Option<u64> {
        let ready = self
            .active
            .as_ref()
            .and_then(|a| a.eou_paced_at)
            .is_some_and(|t| now.saturating_duration_since(t) >= playout_tail);
        if ready {
            self.active.take().map(|a| a.utterance_id)
        } else {
            None
        }
    }
}

/// Wrap a 64-bit RTP sample counter into a 32-bit RTP header timestamp.
#[must_use]
pub fn rtp_timestamp_u32(counter: u64) -> u32 {
    u32::try_from(counter & u64::from(u32::MAX)).unwrap_or(0)
}

/// Extract `utterance_id` from a server `audio_meta` JSON envelope.
#[must_use]
pub fn audio_meta_utterance_id(text: &str) -> Option<u64> {
    let val = serde_json::from_str::<Value>(text).ok()?;
    if val.get("type").and_then(Value::as_str) != Some("audio_meta") {
        return None;
    }
    val.get("payload")?.get("utterance_id")?.as_u64()
}

/// Extract `utterance_id` (if present) when `text` is a `clear_audio` control frame.
#[must_use]
pub fn clear_audio_utterance_id(text: &str) -> Option<Option<u64>> {
    let val = serde_json::from_str::<Value>(text).ok()?;
    if val.get("type").and_then(Value::as_str) != Some("control") {
        return None;
    }
    let payload = val.get("payload")?;
    if payload.get("action").and_then(Value::as_str) != Some("clear_audio") {
        return None;
    }
    Some(payload.get("utterance_id").and_then(Value::as_u64))
}

#[must_use]
pub fn rtp_sync_start_json(utterance_id: u64, rtp_timestamp: u32) -> String {
    json!({
        "type": "rtp_sync",
        "payload": {
            "utterance_id": utterance_id,
            "phase": "start",
            "rtp_timestamp": rtp_timestamp,
            "clock_rate": OPUS_RTP_CLOCK_RATE,
        }
    })
    .to_string()
}

#[must_use]
pub fn rtp_sync_end_json(utterance_id: u64, rtp_timestamp: u32, duration_ms: u64) -> String {
    json!({
        "type": "rtp_sync",
        "payload": {
            "utterance_id": utterance_id,
            "phase": "end",
            "rtp_timestamp": rtp_timestamp,
            "clock_rate": OPUS_RTP_CLOCK_RATE,
            "duration_ms": duration_ms,
        }
    })
    .to_string()
}

#[must_use]
pub fn playback_report_json(utterance_id: u64, played_ms: u64) -> String {
    json!({
        "type": "control",
        "payload": {
            "action": "playback_report",
            "utterance_id": utterance_id,
            "last_played_offset_ms": played_ms,
        }
    })
    .to_string()
}

#[must_use]
pub fn playback_complete_json(utterance_id: u64) -> String {
    json!({
        "type": "control",
        "payload": {
            "action": "playback_complete",
            "utterance_id": utterance_id,
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_start_and_end_rtp_sync_anchors_with_exact_timestamps() {
        let mut tracker = RtpUtteranceTracker::default();
        tracker.note_audio_meta(10001);

        let p0 = tracker.tag_packet(vec![1], false);
        let p1 = tracker.tag_packet(vec![2], false);
        let p2 = tracker.tag_packet(vec![3], true);
        assert!(p0.is_first);
        assert!(!p1.is_first);
        assert!(p2.is_eou);

        let t0 = Instant::now();
        let e0 = tracker.on_frame_paced(&p0, 960, t0);
        assert_eq!(e0.len(), 1);
        let v0: Value = serde_json::from_str(&e0[0]).unwrap();
        assert_eq!(v0["type"], "rtp_sync");
        assert_eq!(v0["payload"]["utterance_id"], 10001);
        assert_eq!(v0["payload"]["phase"], "start");
        assert_eq!(v0["payload"]["rtp_timestamp"], 960);
        assert_eq!(v0["payload"]["clock_rate"], 48_000);

        assert!(tracker.on_frame_paced(&p1, 1920, t0).is_empty());

        let e2 = tracker.on_frame_paced(&p2, 2880, t0);
        assert_eq!(e2.len(), 1);
        let v2: Value = serde_json::from_str(&e2[0]).unwrap();
        assert_eq!(v2["payload"]["phase"], "end");
        assert_eq!(v2["payload"]["rtp_timestamp"], 2880);
        assert_eq!(v2["payload"]["duration_ms"], 60);
    }

    #[test]
    fn computes_telephony_heard_ms_on_clear_audio_and_headless_eou() {
        let mut tracker = RtpUtteranceTracker::default();
        tracker.note_audio_meta(7);
        let t0 = Instant::now();
        for i in 0..50_u32 {
            let pkt = tracker.tag_packet(vec![0], false);
            let _ = tracker.on_frame_paced(&pkt, i * 960, t0);
        }
        // 50 frames * 20 ms = 1000 ms paced; subtract 80 ms playout delay -> 920 ms heard
        let report = tracker.on_clear_audio(Some(7), DEFAULT_PLAYOUT_DELAY_MS);
        assert_eq!(report, Some((7, 920)));

        // Natural EOU for utterance 8 -> headless completion fires after tail grace
        tracker.note_audio_meta(8);
        let pkt = tracker.tag_packet(vec![0], true);
        let _ = tracker.on_frame_paced(&pkt, 50 * 960, t0);
        assert_eq!(
            tracker.poll_headless_completion(t0, HEADLESS_PLAYOUT_TAIL),
            None
        );
        assert_eq!(
            tracker.poll_headless_completion(t0 + HEADLESS_PLAYOUT_TAIL, HEADLESS_PLAYOUT_TAIL),
            Some(8)
        );
        // Consumed once
        assert_eq!(
            tracker.poll_headless_completion(
                t0 + HEADLESS_PLAYOUT_TAIL + Duration::from_millis(50),
                HEADLESS_PLAYOUT_TAIL
            ),
            None
        );
    }
}
