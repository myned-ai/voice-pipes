use super::*;
use axum::http::{HeaderName, HeaderValue};

#[test]
fn sanitize_correlation_id_accepts_valid_and_rejects_injection() {
    assert_eq!(
        sanitize_correlation_id("sim_2026-11-24.abc123"),
        Some("sim_2026-11-24.abc123".to_string())
    );
    // Reject newlines, spaces, quotes, control chars, empty, or >128 chars.
    assert_eq!(sanitize_correlation_id(""), None);
    assert_eq!(sanitize_correlation_id("   "), None);
    assert_eq!(sanitize_correlation_id("sim\nid"), None);
    assert_eq!(sanitize_correlation_id("sim id"), None);
    assert_eq!(sanitize_correlation_id("sim\"id"), None);
    assert_eq!(sanitize_correlation_id(&"a".repeat(129)), None);
    assert_eq!(
        sanitize_correlation_id(&"a".repeat(128)),
        Some("a".repeat(128))
    );
}

#[test]
fn extract_correlation_id_uses_allowlist_and_traceparent_fallback() {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-correlation-id"),
        HeaderValue::from_static("sim-42"),
    );
    headers.insert(
        HeaderName::from_static("traceparent"),
        HeaderValue::from_static("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
    );

    let allowlist = vec!["x-correlation-id".to_string()];
    assert_eq!(
        extract_correlation_id(&headers, &allowlist),
        Some("sim-42".to_string())
    );

    // Without allowlist, falls back to standard W3C traceparent.
    assert_eq!(
        extract_correlation_id(&headers, &[]),
        Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_string())
    );
}

#[test]
fn outbound_chunker_emits_exact_20ms_mulaw_frames_and_clears_on_barge_in() {
    let mut chunker = OutboundChunker::new(8_000, MediaStreamEncoding::Mulaw, 20);
    assert_eq!(chunker.frame_bytes(), 160);

    let frames = chunker.push(&[0xFF; 350]);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].len(), 160);
    assert_eq!(frames[1].len(), 160);

    // 30 bytes remain; barge-in clear must drop them.
    chunker.clear();
    let next = chunker.push(&[0x7F; 160]);
    assert_eq!(next.len(), 1);
    assert!(next[0].iter().all(|&b| b == 0x7F));
}

#[test]
fn mark_tracker_advances_played_offset_and_resets_on_clear() {
    let mut tracker = MarkTracker::default();
    let m1 = tracker.on_audio_sent(1, 200);
    let m2 = tracker.on_audio_sent(1, 200);
    assert_eq!(tracker.played_offset_ms(), 0);

    assert_eq!(tracker.on_mark_ack(&m1), Some((1, 200)));
    assert_eq!(tracker.played_offset_ms(), 200);

    // Barge-in clears pending mark m2; late echo of m2 is ignored.
    tracker.clear();
    assert_eq!(tracker.on_mark_ack(&m2), None);
    assert_eq!(tracker.played_offset_ms(), 200);
}

#[test]
fn raw_pcm_dialect_is_handshake_free_and_roundtrips_binary() {
    let mut dialect = RawPcmDialect::new("stream-1", 16_000, MediaStreamEncoding::Pcm16Le)
        .with_external_id(Some("sim-1".to_string()));
    assert!(!dialect.expects_start_frame());
    let start = dialect.initial_start().expect("initial start");
    assert_eq!(start.sample_rate, 16_000);
    assert_eq!(start.external_id.as_deref(), Some("sim-1"));

    let inbound = dialect
        .decode_frame(MediaStreamFrame::Binary(vec![1, 2, 3, 4]))
        .expect("decode");
    assert_eq!(inbound, DialectInbound::Audio(vec![1, 2, 3, 4]));

    let out = dialect
        .encode_audio(&[5, 6, 7, 8])
        .expect("encode")
        .expect("frame");
    assert_eq!(out, MediaStreamFrame::Binary(vec![5, 6, 7, 8]));
}

/// The far end of a fake socket: frames go in, pings and decoded
/// messages come out.
struct FakePeer {
    frames: mpsc::Sender<Result<Message, axum::Error>>,
    pings: mpsc::Receiver<Message>,
    decoded: mpsc::Receiver<Result<ClientMessage, TransportError>>,
}

/// A started raw-PCM read loop over a fake socket.
fn started_read_loop() -> FakePeer {
    let dialect: Box<dyn MediaStreamDialect> = Box::new(RawPcmDialect::new(
        "s1",
        TARGET_SAMPLE_RATE,
        MediaStreamEncoding::Pcm16Le,
    ));
    let initial_start = dialect.initial_start();
    let shared = Arc::new(SyncMutex::new(SharedStreamState {
        chunker: OutboundChunker::new(TARGET_SAMPLE_RATE, MediaStreamEncoding::Pcm16Le, 20),
        dialect,
        wire_rate: TARGET_SAMPLE_RATE,
        encoding: MediaStreamEncoding::Pcm16Le,
        marks: MarkTracker::default(),
        started: true,
        last_utterance_id: 0,
    }));
    let (frame_tx, frame_rx) = mpsc::channel(16);
    let (ping_tx, ping_rx) = mpsc::channel(16);
    let (decoded_tx, decoded_rx) = mpsc::channel(16);
    tokio::spawn(run_media_stream_read_loop(
        tokio_stream::wrappers::ReceiverStream::new(frame_rx),
        PingLink {
            ws_tx: Arc::new(Mutex::new(tokio_util::sync::PollSender::new(ping_tx))),
            write_timeout: Duration::from_secs(1),
        },
        decoded_tx,
        shared,
        Arc::new(AtomicU32::new(TARGET_SAMPLE_RATE)),
        "s1".to_string(),
        "raw".to_string(),
        initial_start,
        false,
    ));
    FakePeer {
        frames: frame_tx,
        pings: ping_rx,
        decoded: decoded_rx,
    }
}

/// A call leg that vanished without a TCP close sends nothing and
/// answers nothing: it is pinged, then closed.
#[tokio::test(start_paused = true)]
async fn a_half_open_stream_is_pinged_then_closed() {
    let FakePeer {
        frames: _frames,
        mut pings,
        mut decoded,
    } = started_read_loop();
    assert!(matches!(
        decoded.recv().await,
        Some(Ok(ClientMessage::Control(ClientControl::Configure(_))))
    ));
    let started = tokio::time::Instant::now();

    assert!(matches!(pings.recv().await, Some(Message::Ping(_))));
    let outcome = decoded.recv().await;
    assert!(
        matches!(&outcome, Some(Err(TransportError::ConnectionLost(reason))) if reason.contains("no frame")),
        "{outcome:?}"
    );
    let waited = started.elapsed();
    assert!(
        waited >= INBOUND_IDLE_TIMEOUT && waited < INBOUND_IDLE_TIMEOUT * 2,
        "{waited:?}"
    );
}

/// A peer that sends no audio but answers pings is alive.
#[tokio::test(start_paused = true)]
async fn a_quiet_stream_that_answers_pings_stays_open() {
    let FakePeer {
        frames,
        mut pings,
        mut decoded,
    } = started_read_loop();
    assert!(decoded.recv().await.is_some());

    for _ in 0..12 {
        assert!(matches!(pings.recv().await, Some(Message::Ping(_))));
        frames
            .send(Ok(Message::Pong(Vec::new().into())))
            .await
            .expect("loop is running");
    }
    assert!(decoded.try_recv().is_err(), "nothing was reported");
    assert!(!frames.is_closed());
}

/// Audio faster than the budget is dropped and counted, not queued.
#[test]
fn audio_beyond_the_inbound_budget_is_dropped() {
    let mut limit = InboundAudioLimit::new();
    let second = TARGET_SAMPLE_RATE as usize;
    let admitted = (0..30).filter(|_| limit.admit(second)).count();
    // The bucket holds ten seconds of burst; the loop runs in no time.
    assert_eq!(admitted, 10);
    assert_eq!(limit.dropped_chunks, 20);
}
