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
