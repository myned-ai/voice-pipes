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
    let t0 = Instant::now();
    let mut tracker = MarkTracker::default();
    let m1 = tracker
        .on_audio_sent(1, 200, false, t0)
        .expect("a mark is due");
    let m2 = tracker
        .on_audio_sent(1, 200, true, t0)
        .expect("a mark is due");
    assert_eq!(tracker.played_offset_ms(), 0);

    assert_eq!(
        tracker.on_mark_ack(&m1, t0 + Duration::from_millis(200)),
        Some(MarkAcked {
            utterance_id: 1,
            offset_ms: 200,
            is_final: false,
        })
    );
    assert_eq!(tracker.played_offset_ms(), 200);

    // Barge-in clears pending mark m2; late echo of m2 is ignored.
    tracker.clear_at(1, t0 + Duration::from_millis(250));
    assert_eq!(
        tracker.on_mark_ack(&m2, t0 + Duration::from_millis(400)),
        None
    );
    assert_eq!(tracker.played_offset_ms(), 200);
}

/// The echo of the mark behind an utterance's last frame says the caller
/// heard all of it.
#[test]
fn mark_tracker_flags_the_final_mark() {
    let t0 = Instant::now();
    let mut tracker = MarkTracker::default();
    let last = tracker
        .on_audio_sent(7, 120, true, t0)
        .expect("a mark is due");
    assert_eq!(
        tracker.on_mark_ack(&last, t0 + Duration::from_millis(120)),
        Some(MarkAcked {
            utterance_id: 7,
            offset_ms: 120,
            is_final: true,
        })
    );
}

/// At barge-in the caller has heard the last echoed mark's audio plus the
/// time since the echo, never more than was sent.
#[test]
fn clear_at_estimates_the_heard_audio_from_the_last_echo() {
    let t0 = Instant::now();
    let mut tracker = MarkTracker::default();
    let m1 = tracker
        .on_audio_sent(3, 200, false, t0)
        .expect("a mark is due");
    tracker.on_audio_sent(3, 200, false, t0);
    tracker.on_audio_sent(3, 200, true, t0);
    tracker.on_mark_ack(&m1, t0 + Duration::from_millis(200));

    // 200 ms confirmed, then 130 ms of wall clock: 330 ms heard.
    let report = tracker.clear_at(3, t0 + Duration::from_millis(330));
    assert_eq!(
        report,
        Some(PlayedAtClear {
            utterance_id: 3,
            played_ms: 330,
        })
    );
}

/// Before any echo the estimate runs from the first frame sent; it is
/// capped at the audio sent, so a stalled carrier cannot be credited with
/// playing audio it never received.
#[test]
fn clear_at_is_capped_at_the_audio_sent() {
    let t0 = Instant::now();
    let mut tracker = MarkTracker::default();
    tracker.on_audio_sent(4, 200, false, t0);
    tracker.on_audio_sent(4, 100, true, t0);

    let report = tracker.clear_at(4, t0 + Duration::from_secs(5));
    assert_eq!(report.map(|r| r.played_ms), Some(300));

    let early = {
        let mut tracker = MarkTracker::default();
        tracker.on_audio_sent(4, 200, false, t0);
        tracker.clear_at(4, t0 + Duration::from_millis(50))
    };
    assert_eq!(early.map(|r| r.played_ms), Some(50));
}

/// A clear for an utterance that sent no audio, or for another utterance
/// than the one playing, reports nothing: there is nothing the caller heard.
#[test]
fn clear_at_reports_nothing_when_no_audio_of_that_utterance_was_sent() {
    let t0 = Instant::now();
    let mut tracker = MarkTracker::default();
    assert_eq!(tracker.clear_at(1, t0), None);

    tracker.on_audio_sent(2, 200, false, t0);
    assert_eq!(tracker.clear_at(9, t0 + Duration::from_millis(10)), None);
    // The clear for the wrong utterance still dropped the marks, so a
    // second clear has nothing left to report either.
    assert_eq!(tracker.clear_at(2, t0 + Duration::from_millis(20)), None);
}

/// Frames shorter than the mark interval are counted as they go out, one
/// mark covers each interval, and the empty end marker gets the final one.
#[test]
fn short_frames_add_up_to_marks_and_the_empty_end_marker_is_final() {
    let t0 = Instant::now();
    let mut tracker = MarkTracker::default();
    let marks: Vec<_> = (0..6)
        .map(|_| tracker.on_audio_sent(1, 40, false, t0).is_some())
        .collect();
    assert_eq!(marks, [false, false, false, false, true, false]);

    let last = tracker
        .on_audio_sent(1, 0, true, t0)
        .expect("the end marker is marked");
    let ack = tracker.on_mark_ack(&last, t0).expect("known mark");
    assert_eq!((ack.offset_ms, ack.is_final), (240, true));
    // A reply that sent no audio has nothing to mark.
    assert_eq!(tracker.on_audio_sent(2, 0, true, t0), None);
}

/// The echo of the previous reply's mark arriving after the next one has
/// been queued does not count as having heard the next one.
#[test]
fn an_echo_of_the_previous_utterance_does_not_advance_the_current_one() {
    let t0 = Instant::now();
    let mut tracker = MarkTracker::default();
    let old = tracker
        .on_audio_sent(1, 400, true, t0)
        .expect("a mark is due");
    tracker.on_audio_sent(2, 1_000, false, t0);

    let t1 = t0 + Duration::from_millis(400);
    tracker.on_mark_ack(&old, t1);
    let report = tracker.clear_at(2, t1 + Duration::from_millis(50));
    assert_eq!(report.map(|r| r.played_ms), Some(50));
}

/// A new utterance starts its own count: the previous one's played offset
/// is not carried into its estimate.
#[test]
fn a_new_utterance_resets_the_played_position() {
    let t0 = Instant::now();
    let mut tracker = MarkTracker::default();
    let m1 = tracker
        .on_audio_sent(1, 400, true, t0)
        .expect("a mark is due");
    tracker.on_mark_ack(&m1, t0 + Duration::from_millis(400));

    let t1 = t0 + Duration::from_secs(3);
    tracker.on_audio_sent(2, 200, false, t1);
    assert_eq!(tracker.played_offset_ms(), 0);
    let report = tracker.clear_at(2, t1 + Duration::from_millis(80));
    assert_eq!(report.map(|r| r.played_ms), Some(80));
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
    shared: Arc<SyncMutex<SharedStreamState>>,
}

/// Raw PCM that also understands a carrier's mark echo: a text frame
/// `mark:<name>`. Raw PCM itself has no marks, and the carrier dialects
/// live in plugins, so the read loop's handling of an echo is tested here.
struct MarkEchoDialect(RawPcmDialect);

impl MediaStreamDialect for MarkEchoDialect {
    fn name(&self) -> &'static str {
        "raw-with-marks"
    }

    fn expects_start_frame(&self) -> bool {
        false
    }

    fn initial_start(&self) -> Option<DialectStart> {
        self.0.initial_start()
    }

    fn decode_frame(
        &mut self,
        frame: MediaStreamFrame,
    ) -> Result<DialectInbound, voice_pipes_sdk::media_stream::DialectError> {
        match frame {
            MediaStreamFrame::Text(text) => Ok(text
                .strip_prefix("mark:")
                .map_or(DialectInbound::Ignore, |name| {
                    DialectInbound::MarkAck(name.to_string())
                })),
            other => self.0.decode_frame(other),
        }
    }

    fn encode_audio(
        &self,
        payload: &[u8],
    ) -> Result<Option<MediaStreamFrame>, voice_pipes_sdk::media_stream::DialectError> {
        self.0.encode_audio(payload)
    }

    fn encode_clear(
        &self,
    ) -> Result<Option<MediaStreamFrame>, voice_pipes_sdk::media_stream::DialectError> {
        Ok(None)
    }

    fn encode_mark(
        &self,
        name: &str,
    ) -> Result<Option<MediaStreamFrame>, voice_pipes_sdk::media_stream::DialectError> {
        Ok(Some(MediaStreamFrame::Text(format!("mark:{name}"))))
    }
}

/// A started raw-PCM read loop over a fake socket.
fn started_read_loop() -> FakePeer {
    let dialect: Box<dyn MediaStreamDialect> = Box::new(MarkEchoDialect(RawPcmDialect::new(
        "s1",
        TARGET_SAMPLE_RATE,
        MediaStreamEncoding::Pcm16Le,
    )));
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
        Arc::clone(&shared),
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
        shared,
    }
}

/// The carrier echoing the mark behind an utterance's last frame is the
/// phone saying it finished playing: the read loop reports the mark's
/// timing and then says `PlaybackComplete` for the caller, who has no
/// client code to say it.
#[tokio::test]
async fn the_final_mark_echo_completes_playback_for_the_caller() {
    let FakePeer {
        frames,
        pings: _pings,
        mut decoded,
        shared,
    } = started_read_loop();
    // The loop first announces the start of the stream.
    assert!(decoded.recv().await.is_some());
    let (first, last) = {
        let mut st = shared.lock();
        let now = Instant::now();
        (
            st.marks
                .on_audio_sent(5, 200, false, now)
                .expect("a mark is due"),
            st.marks
                .on_audio_sent(5, 120, true, now)
                .expect("a mark is due"),
        )
    };

    frames
        .send(Ok(Message::Text(format!("mark:{first}").into())))
        .await
        .expect("send first echo");
    let timing = decoded.recv().await.expect("a message").expect("ok");
    assert!(matches!(
        timing,
        ClientMessage::Control(ClientControl::TimingReport {
            utterance_id: 5,
            ..
        })
    ));
    // A mark in the middle of the reply completes nothing.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), decoded.recv())
            .await
            .is_err()
    );

    frames
        .send(Ok(Message::Text(format!("mark:{last}").into())))
        .await
        .expect("send last echo");
    let timing = decoded.recv().await.expect("a message").expect("ok");
    assert!(matches!(
        timing,
        ClientMessage::Control(ClientControl::TimingReport {
            utterance_id: 5,
            ..
        })
    ));
    let complete = decoded.recv().await.expect("a message").expect("ok");
    assert!(matches!(
        complete,
        ClientMessage::Control(ClientControl::PlaybackComplete { utterance_id: 5 })
    ));
}

/// An echo of a mark the barge-in cleared is a late echo of audio the
/// caller never heard: it is ignored.
#[tokio::test]
async fn a_cleared_mark_echo_is_ignored() {
    let FakePeer {
        frames,
        pings: _pings,
        mut decoded,
        shared,
    } = started_read_loop();
    assert!(decoded.recv().await.is_some(), "the start announcement");
    let last = {
        let mut st = shared.lock();
        let now = Instant::now();
        let name = st
            .marks
            .on_audio_sent(6, 200, true, now)
            .expect("a mark is due");
        st.marks.clear_at(6, now + Duration::from_millis(40));
        name
    };
    frames
        .send(Ok(Message::Text(format!("mark:{last}").into())))
        .await
        .expect("send echo");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), decoded.recv())
            .await
            .is_err()
    );
}

/// A session on a real WebSocket, and the carrier's end of it.
async fn connected_session() -> (MediaStreamSession, voice_pipes_net::WebSocket) {
    let (session_tx, mut session_rx) = mpsc::channel(1);
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(move |ws: axum::extract::ws::WebSocketUpgrade| async move {
            ws.on_upgrade(move |socket| async move {
                let session = MediaStreamSession::new(
                    socket,
                    Box::new(MarkEchoDialect(RawPcmDialect::new(
                        "s1",
                        TARGET_SAMPLE_RATE,
                        MediaStreamEncoding::Pcm16Le,
                    ))),
                    "s1".to_string(),
                    None,
                    Arc::new(ConnectionHealthMonitor::new(
                        crate::transport::health::HealthConfig::default(),
                    )),
                    Duration::from_secs(1),
                );
                let _ = session_tx.send(session).await;
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (carrier, _) = voice_pipes_net::connect_websocket(url, 1 << 20, Duration::from_secs(5))
        .await
        .unwrap();
    (session_rx.recv().await.expect("upgraded"), carrier)
}

/// `ms` of agent audio for `utterance_id`; 0 is the pipeline's empty
/// end-of-utterance marker.
fn agent_audio(utterance_id: u32, ms: usize) -> ServerMessage {
    ServerMessage::Audio(AudioChunk {
        is_end_of_utterance: ms == 0,
        utterance_id,
        ..AudioChunk::audio(vec![1; ms * 16], TARGET_SAMPLE_RATE)
    })
}

async fn within<T>(what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), work)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// The task that sends is the only one that receives, so a barge-in while
/// the caller's audio has filled the inbound queue must not wait on it. The
/// reply goes out in 40 ms frames, each shorter than a mark interval.
#[tokio::test]
async fn barge_in_reports_the_heard_audio_even_when_the_inbound_queue_is_full() {
    let (mut session, mut carrier) = connected_session().await;
    for _ in 0..200 {
        carrier
            .send(voice_pipes_net::tokio_tungstenite::tungstenite::Message::binary(vec![0; 4]))
            .await
            .unwrap();
    }
    within("the inbound queue fills", async {
        loop {
            let rx = session.decoded_rx.lock().await;
            if rx.len() == rx.max_capacity() {
                break;
            }
            drop(rx);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    for _ in 0..3 {
        session.send(agent_audio(5, 40)).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    within(
        "ClearAudio with a full inbound queue",
        session.send(ServerMessage::Control(ServerControl::ClearAudio {
            utterance_id: 5,
            reason: "barge_in".into(),
        })),
    )
    .await
    .unwrap();

    let first = within("the report", session.recv()).await.unwrap();
    assert!(
        matches!(
            first,
            Some(ClientMessage::Control(ClientControl::PlaybackReport {
                utterance_id: 5,
                last_played_offset_ms: 120,
                last_played_text: None,
            }))
        ),
        "the report comes ahead of the queued audio, got {first:?}"
    );
}

/// A reply of short frames closed by the empty end marker gets a final
/// mark, whose echo completes playback.
#[tokio::test]
async fn a_reply_of_short_frames_completes_when_its_final_mark_is_echoed() {
    let (mut session, mut carrier) = connected_session().await;
    for ms in [40, 40, 40, 0] {
        session.send(agent_audio(5, ms)).await.unwrap();
    }
    tokio::spawn(async move {
        while let Some(Ok(msg)) = carrier.next().await {
            if msg.is_text() {
                carrier.send(msg).await.unwrap();
            }
        }
    });
    within("PlaybackComplete", async {
        while !matches!(
            session.recv().await.unwrap(),
            Some(ClientMessage::Control(ClientControl::PlaybackComplete {
                utterance_id: 5
            }))
        ) {}
    })
    .await;
}

/// The caller hanging up ends the session: `recv` drains and says so, and
/// the session slot is given back.
#[tokio::test]
async fn a_hang_up_ends_the_session() {
    let (mut session, mut carrier) = connected_session().await;
    carrier.close(None).await.unwrap();
    within("recv returns None after a hang-up", async {
        while session.recv().await.unwrap().is_some() {}
    })
    .await;
}

/// A call leg that vanished without a TCP close sends nothing and
/// answers nothing: it is pinged, then closed.
#[tokio::test(start_paused = true)]
async fn a_half_open_stream_is_pinged_then_closed() {
    let FakePeer {
        frames: _frames,
        mut pings,
        mut decoded,
        ..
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
        ..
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

// ── Property tests: inbound audio is whatever the carrier sends ──────

mod properties {
    use super::*;
    use proptest::prelude::*;

    fn encodings() -> impl Strategy<Value = MediaStreamEncoding> {
        prop_oneof![
            Just(MediaStreamEncoding::Pcm16Le),
            Just(MediaStreamEncoding::Mulaw),
            Just(MediaStreamEncoding::Alaw),
        ]
    }

    fn wire_rates() -> impl Strategy<Value = u32> {
        prop_oneof![Just(8_000u32), Just(16_000), Just(24_000), Just(48_000)]
    }

    proptest! {
        /// Any payload in any supported encoding and rate decodes: there
        /// is no byte string that panics or fails the decoder.
        #[test]
        fn any_payload_decodes(
            bytes in proptest::collection::vec(any::<u8>(), 0..2048),
            encoding in encodings(),
            rate in wire_rates(),
        ) {
            prop_assert!(decode_wire_audio(&bytes, encoding, rate).is_ok());
        }

        /// At the pipeline's own rate nothing is resampled: the sample
        /// count is the payload's, and a trailing odd PCM byte is dropped.
        #[test]
        fn the_pipeline_rate_keeps_the_sample_count(
            bytes in proptest::collection::vec(any::<u8>(), 0..2048),
            encoding in encodings(),
        ) {
            let samples = decode_wire_audio(&bytes, encoding, TARGET_SAMPLE_RATE).unwrap();
            prop_assert_eq!(samples.len(), bytes.len() / encoding.bytes_per_sample());
        }

        /// 16-bit PCM at the pipeline rate goes out and comes back
        /// unchanged.
        #[test]
        fn pcm_round_trips_at_the_pipeline_rate(samples in proptest::collection::vec(any::<i16>(), 0..1024)) {
            let wire = encode_wire_audio(
                &samples,
                TARGET_SAMPLE_RATE,
                TARGET_SAMPLE_RATE,
                MediaStreamEncoding::Pcm16Le,
            )
            .unwrap();
            let back = decode_wire_audio(&wire, MediaStreamEncoding::Pcm16Le, TARGET_SAMPLE_RATE).unwrap();
            prop_assert_eq!(back, samples);
        }

        /// Resampling keeps the duration: the decoded length matches the
        /// payload's duration at 16 kHz to within a few samples.
        #[test]
        fn resampling_keeps_the_duration(
            bytes in proptest::collection::vec(any::<u8>(), 160..2048),
            rate in wire_rates(),
        ) {
            let samples = decode_wire_audio(&bytes, MediaStreamEncoding::Mulaw, rate).unwrap();
            let expected = bytes.len() as u64 * u64::from(TARGET_SAMPLE_RATE) / u64::from(rate);
            let got = samples.len() as u64;
            prop_assert!(got.abs_diff(expected) <= 64, "{} bytes at {rate} Hz -> {got} samples, expected about {expected}", bytes.len());
        }
    }
}
