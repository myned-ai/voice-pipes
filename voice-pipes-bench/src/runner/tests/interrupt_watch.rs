use super::*;
use voice_pipes::transport::wire::BinaryHeader;

const MS: fn(u64) -> Duration = Duration::from_millis;

fn audio(ms: usize, ends: bool) -> Vec<u8> {
    BinaryHeader::audio_pcm(0, ends, false).encode_with_pcm(&vec![0; ms * 16])
}

fn caption(uid: u32, idx: u32, text: &str) -> String {
    serde_json::json!({"type": "audio_meta", "payload": {
        "utterance_id": uid, "fragment_idx": idx, "text": text,
    }})
    .to_string()
}

fn control(payload: &serde_json::Value) -> String {
    serde_json::json!({"type": "control", "payload": payload}).to_string()
}

fn state(name: &str) -> String {
    control(&serde_json::json!({"action": "state_changed", "state": name}))
}

/// The agent says four seconds of utterance 1 in one burst at `t0`.
fn speaking(t0: Instant) -> InterruptWatch {
    let mut watch = InterruptWatch::default();
    watch.on_text(t0, &caption(1, 0, "January, February, March."));
    watch.on_audio(t0, &audio(4000, false));
    watch
}

fn clear(uid: u32) -> String {
    control(&serde_json::json!({
        "action": "clear_audio", "reason": "server_vad", "utterance_id": uid,
    }))
}

#[test]
fn a_flush_reports_what_was_played_and_then_the_end() {
    let t0 = Instant::now();
    let mut watch = speaking(t0);
    watch.interrupt_fired(t0 + MS(1000));
    watch.on_audio(t0 + MS(1100), &audio(200, false));

    let reports = watch.on_text(t0 + MS(1250), &clear(1));

    assert_eq!(
        reports,
        [playback_report(1, MS(1250)), playback_complete(1)]
    );
    watch.on_text(
        t0 + MS(1300),
        &control(&serde_json::json!({
            "action": "text_truncated", "utterance_id": 1, "final_text": "January,",
        })),
    );
    watch.on_text(t0 + MS(1350), &state("listening"));
    let result = watch.result("server_vad");
    assert!(result.interrupted);
    assert_eq!(result.barge_in_rtt_ms, Some(250));
    assert_eq!(result.heard_ms, Some(1250));
    assert_eq!(result.heard_text.as_deref(), Some("January,"));
    assert_eq!(result.recovery_ms, Some(100));
    assert_eq!(result.fired_while_speaking, Some(true));
    assert_eq!(
        result.tts_overrun_ms,
        Some(200),
        "audio queued before the interrupt is not overrun"
    );
}

#[test]
fn a_reply_played_out_is_acknowledged_once() {
    let t0 = Instant::now();
    let mut watch = speaking(t0);
    watch.on_audio(t0 + MS(10), &audio(0, true));
    assert_eq!(watch.next_playback_end(), Some(t0 + MS(4000)));
    assert!(watch.finished_playing(t0 + MS(3999)).is_empty());
    assert_eq!(
        watch.finished_playing(t0 + MS(4000)),
        [playback_complete(1)]
    );
    assert!(watch.finished_playing(t0 + MS(5000)).is_empty());

    watch.interrupt_fired(t0 + MS(5000));
    let result = watch.result("server_vad");
    assert_eq!(result.fired_while_speaking, Some(false));
    assert!(watch.settled(), "nothing was left to interrupt");
}

/// Typed text is taken up at once. The `listening` after its answer is the end
/// of the answer, not the recovery from the interruption.
#[test]
fn recovery_is_not_measured_when_the_next_turn_starts_at_once() {
    let t0 = Instant::now();
    let mut watch = speaking(t0);
    watch.interrupt_fired(t0 + MS(100));
    watch.on_text(t0 + MS(120), &clear(1));
    watch.on_text(t0 + MS(130), &state("processing"));
    watch.on_text(t0 + MS(6000), &state("listening"));
    assert_eq!(watch.result("early_barge").recovery_ms, None);
}

#[test]
fn the_reply_is_told_from_the_interrupted_one() {
    let asked = Instant::now();
    let t0 = asked + MS(700);
    let mut watch = speaking(t0);
    watch.interrupt_fired(t0 + MS(100));
    watch.on_text(t0 + MS(200), &clear(1));
    // Residue of the old reply, still in flight when it was cancelled.
    watch.on_text(t0 + MS(210), &caption(1, 1, "April, May."));
    watch.on_audio(t0 + MS(210), &audio(100, true));
    watch.on_text(t0 + MS(900), &caption(2, 0, "Paris is"));
    watch.on_audio(t0 + MS(900), &audio(100, false));
    watch.on_text(t0 + MS(950), &caption(2, 0, "Paris is"));
    watch.on_text(t0 + MS(960), &caption(2, 1, "the capital."));
    watch.on_text(
        t0 + MS(1000),
        &control(&serde_json::json!({
            "action": "turn_metrics", "snapshot": {"utterance_id": 2, "interrupted": false},
        })),
    );

    let reply = watch.reply_turn(t0 + MS(400));
    assert_eq!(
        reply.response_text.as_deref(),
        Some("Paris is the capital.")
    );
    assert_eq!(reply.utterance_id, Some(2));
    assert_eq!(reply.e2e_latency_ms, Some(500.0));
    assert!(reply.completed);
    let initial = watch.initial_turn("t1", asked);
    assert_eq!(initial.e2e_latency_ms, Some(700.0));
    assert_eq!(
        initial.response_text.as_deref(),
        Some("January, February, March. April, May.")
    );
    assert!(!watch.spoke_without_text());
}

#[test]
fn a_dropped_provider_is_not_an_interruption() {
    let t0 = Instant::now();
    let mut watch = speaking(t0);
    watch.interrupt_fired(t0 + MS(100));
    let reports = watch.on_text(
        t0 + MS(200),
        &control(&serde_json::json!({"action": "clear_audio", "reason": "provider_closed"})),
    );
    assert!(reports.is_empty());
    assert!(!watch.result("server_vad").interrupted);
    assert!(watch.reply_turn(t0).error.is_some());
}

#[test]
fn caption_deltas_keep_their_own_spacing() {
    let t0 = Instant::now();
    let mut watch = InterruptWatch::default();
    for (idx, delta) in ["Par", "is is", " lovely"].into_iter().enumerate() {
        watch.on_text(t0, &caption(1, idx as u32, delta));
    }
    watch.interrupt_fired(t0);
    let text = watch.initial_turn("t1", t0).response_text;
    assert_eq!(text.as_deref(), Some("Paris is lovely"));
}
