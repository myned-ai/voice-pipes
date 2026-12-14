use super::*;

#[tokio::test]
async fn stt_conformance_accepts_valid_provider() {
    let run = |mut audio_rx: mpsc::Receiver<AudioChunk>,
               result_tx: mpsc::Sender<TranscriptionResult>,
               _cancel: CancellationToken| async move {
        let chunk = audio_rx.recv().await.unwrap();
        let delay = Duration::from_millis(50);
        tokio::time::sleep(delay).await;

        let audio_secs = chunk.samples.len() as f64 / 16_000.0;
        let metrics = InferenceMetrics::measured(audio_secs, delay, 1).with_delay_floor_ms(50);
        result_tx
            .send(TranscriptionResult {
                text: "hello world".into(),
                is_final: true,
                segment_index: 0,
                inference_metrics: Some(metrics),
                ..TranscriptionResult::default()
            })
            .await
            .unwrap();
        Ok(())
    };

    let res =
        assert_stt_metrics_conformance(run, vec![0; 16_000], 16_000, Duration::from_millis(50))
            .await;

    assert!(res.is_ok(), "{res:?}");
}

#[tokio::test]
async fn stt_conformance_rejects_missing_metrics() {
    let run = |mut audio_rx: mpsc::Receiver<AudioChunk>,
               result_tx: mpsc::Sender<TranscriptionResult>,
               _cancel: CancellationToken| async move {
        let _ = audio_rx.recv().await;
        result_tx
            .send(TranscriptionResult {
                text: "hello".into(),
                is_final: true,
                segment_index: 0,
                inference_metrics: None, // Missing!
                ..TranscriptionResult::default()
            })
            .await
            .unwrap();
        Ok(())
    };

    let res =
        assert_stt_metrics_conformance(run, vec![0; 1600], 16_000, Duration::from_millis(10)).await;

    assert_eq!(res, Err(MetricConformanceError::MissingMetrics));
}

#[tokio::test]
async fn stt_conformance_rejects_zero_latency_with_work() {
    let run = |mut audio_rx: mpsc::Receiver<AudioChunk>,
               result_tx: mpsc::Sender<TranscriptionResult>,
               _cancel: CancellationToken| async move {
        let chunk = audio_rx.recv().await.unwrap();
        let audio_secs = chunk.samples.len() as f64 / 16_000.0;
        let mut metrics = InferenceMetrics::measured(audio_secs, Duration::from_millis(50), 1);
        metrics.effective_latency_ms = Some(0); // Hardcoded 0!
        result_tx
            .send(TranscriptionResult {
                text: "hello".into(),
                is_final: true,
                segment_index: 0,
                inference_metrics: Some(metrics),
                ..TranscriptionResult::default()
            })
            .await
            .unwrap();
        Ok(())
    };

    let res =
        assert_stt_metrics_conformance(run, vec![0; 1600], 16_000, Duration::from_millis(10)).await;

    assert_eq!(
        res,
        Err(MetricConformanceError::ZeroWithWork {
            name: "effective_latency_ms".into()
        })
    );
}

#[tokio::test]
async fn tts_conformance_accepts_valid_streaming_provider() {
    let run = |tx: mpsc::Sender<AudioFrame>, _cancel: CancellationToken| async move {
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
            tx.send(AudioFrame {
                samples: vec![0; 320],
                sample_rate: 16_000,
                channels: 1,
            })
            .await
            .unwrap();
        }
        Ok(())
    };

    let res = assert_tts_first_frame_conformance(
        run,
        Duration::from_millis(20),
        Duration::from_millis(5),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
}

/// A run whose first frame comes sooner than the delay the mock was given
/// did not measure the mock: the delay was not reflected.
#[tokio::test]
async fn tts_conformance_rejects_a_first_frame_sooner_than_the_injected_delay() {
    let run = |tx: mpsc::Sender<AudioFrame>, _cancel: CancellationToken| async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        tx.send(AudioFrame {
            samples: vec![0; 320],
            sample_rate: 16_000,
            channels: 1,
        })
        .await
        .unwrap();
        Ok(())
    };
    let res =
        assert_tts_first_frame_conformance(run, Duration::ZERO, Duration::from_millis(200)).await;
    assert!(
        matches!(
            res,
            Err(MetricConformanceError::DelayNotReflected { ref metric, .. }) if metric == "time_to_first_frame"
        ),
        "{res:?}"
    );
}

#[tokio::test]
async fn tts_conformance_rejects_empty_audio() {
    let run = |_tx: mpsc::Sender<AudioFrame>, _cancel: CancellationToken| async move { Ok(()) };

    let res =
        assert_tts_first_frame_conformance(run, Duration::from_millis(10), Duration::ZERO).await;
    assert_eq!(
        res,
        Err(MetricConformanceError::ZeroWithWork {
            name: "audio_frames".into()
        })
    );
}

/// A VAD backend over a slow model is seen doing its work; one answering
/// at once when 50 ms were injected is not, and a probability over one is
/// refused.
struct SlowVad {
    delay: Duration,
    prob: f32,
}

impl VadBackend for SlowVad {
    fn process_chunk(
        &mut self,
        _samples: &[i16],
        _rate: u32,
    ) -> Result<VadResult, crate::vad::VadError> {
        std::thread::sleep(self.delay);
        Ok(VadResult {
            speech_prob: self.prob,
            is_speech: self.prob >= 0.5,
        })
    }
    fn reset(&mut self) {}
    fn name(&self) -> &'static str {
        "slow-vad"
    }
}

#[test]
fn vad_conformance_sees_the_backends_work_and_refuses_a_bad_probability() {
    let mut slow = SlowVad {
        delay: Duration::from_millis(30),
        prob: 0.8,
    };
    let res =
        assert_vad_backend_conformance(&mut slow, &[0; 512], 16_000, Duration::from_millis(30));
    assert!(res.is_ok(), "{res:?}");

    let mut instant = SlowVad {
        delay: Duration::ZERO,
        prob: 0.8,
    };
    let res =
        assert_vad_backend_conformance(&mut instant, &[0; 512], 16_000, Duration::from_millis(50));
    assert!(
        matches!(res, Err(MetricConformanceError::DelayNotReflected { .. })),
        "{res:?}"
    );

    let mut bad = SlowVad {
        delay: Duration::ZERO,
        prob: 1.5,
    };
    let res = assert_vad_backend_conformance(&mut bad, &[0; 512], 16_000, Duration::ZERO);
    assert!(
        matches!(res, Err(MetricConformanceError::InvalidNumeric { ref name, .. }) if name == "speech_prob"),
        "{res:?}"
    );
}

/// A turn detector over a slow model is seen running it; a NaN confidence
/// is refused.
struct SlowDetector {
    delay: Duration,
    confidence: Option<f32>,
}

#[async_trait::async_trait]
impl TurnDetector for SlowDetector {
    async fn evaluate(&self, _result: &TranscriptionResult, _silence: Duration) -> TurnSignal {
        tokio::time::sleep(self.delay).await;
        let mut signal = TurnSignal::new(crate::turn::TurnDecision::LikelyComplete);
        signal.confidence = self.confidence;
        signal
    }
    fn name(&self) -> &'static str {
        "slow-detector"
    }
}

#[tokio::test]
async fn turn_detector_conformance_sees_the_models_run_and_refuses_a_bad_confidence() {
    let transcript = TranscriptionResult::new("hello", false);
    let slow = SlowDetector {
        delay: Duration::from_millis(30),
        confidence: Some(0.7),
    };
    let res = assert_turn_detector_metrics_conformance(
        &slow,
        &[0; 1_600],
        16_000,
        &transcript,
        Duration::from_millis(300),
        Duration::from_millis(30),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");

    let instant = SlowDetector {
        delay: Duration::ZERO,
        confidence: Some(0.7),
    };
    let res = assert_turn_detector_metrics_conformance(
        &instant,
        &[0; 1_600],
        16_000,
        &transcript,
        Duration::from_millis(300),
        Duration::from_millis(50),
    )
    .await;
    assert!(
        matches!(res, Err(MetricConformanceError::DelayNotReflected { .. })),
        "{res:?}"
    );

    let bad = SlowDetector {
        delay: Duration::ZERO,
        confidence: Some(f32::NAN),
    };
    let res = assert_turn_detector_metrics_conformance(
        &bad,
        &[0; 1_600],
        16_000,
        &transcript,
        Duration::from_millis(300),
        Duration::ZERO,
    )
    .await;
    assert!(
        matches!(res, Err(MetricConformanceError::InvalidNumeric { ref name, .. }) if name == "confidence"),
        "{res:?}"
    );
}

/// A codec that gives back as many samples as it took passes; one that
/// drops samples is refused.
struct Pass;
impl AudioEncoder for Pass {
    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, crate::codec::CodecError> {
        Ok(vec![pcm.iter().flat_map(|s| s.to_le_bytes()).collect()])
    }
    fn flush(&mut self) -> Result<Vec<Vec<u8>>, crate::codec::CodecError> {
        Ok(Vec::new())
    }
    fn reset(&mut self) {}
    fn set_bitrate(&mut self, _bitrate_bps: u32) -> Result<(), crate::codec::CodecError> {
        Ok(())
    }
    fn sample_rate(&self) -> u32 {
        16_000
    }
}
struct Lossy(usize);
impl AudioDecoder for Lossy {
    fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, crate::codec::CodecError> {
        let mut out: Vec<i16> = packet
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| i16::from_le_bytes(*p))
            .collect();
        out.truncate(out.len().saturating_sub(self.0));
        Ok(out)
    }
    fn conceal(&mut self, frame_samples: usize) -> Result<Vec<i16>, crate::codec::CodecError> {
        Ok(vec![0; frame_samples])
    }
    fn reset(&mut self) {}
    fn sample_rate(&self) -> u32 {
        16_000
    }
}

#[test]
fn codec_conformance_checks_the_round_trip_keeps_every_sample() {
    let pcm = vec![7i16; 320];
    let res = assert_codec_roundtrip_conformance(&mut Pass, &mut Lossy(0), &pcm);
    assert!(res.is_ok(), "{res:?}");
    let res = assert_codec_roundtrip_conformance(&mut Pass, &mut Lossy(1), &pcm);
    assert!(
        matches!(res, Err(MetricConformanceError::InvalidNumeric { ref name, .. }) if name == "decoded_samples"),
        "{res:?}"
    );
}

/// A dialect whose mark echo decodes as the ack of the same name passes;
/// one that cannot send marks is refused.
struct Marks(bool);
impl MediaStreamDialect for Marks {
    fn name(&self) -> &'static str {
        "marks"
    }
    fn decode_frame(
        &mut self,
        frame: MediaStreamFrame,
    ) -> Result<DialectInbound, crate::media_stream::DialectError> {
        Ok(match frame {
            MediaStreamFrame::Text(t) => DialectInbound::MarkAck(t),
            MediaStreamFrame::Binary(_) => DialectInbound::Ignore,
        })
    }
    fn encode_audio(
        &self,
        payload: &[u8],
    ) -> Result<Option<MediaStreamFrame>, crate::media_stream::DialectError> {
        Ok(Some(MediaStreamFrame::Binary(payload.to_vec())))
    }
    fn encode_clear(&self) -> Result<Option<MediaStreamFrame>, crate::media_stream::DialectError> {
        Ok(None)
    }
    fn encode_mark(
        &self,
        name: &str,
    ) -> Result<Option<MediaStreamFrame>, crate::media_stream::DialectError> {
        Ok(self.0.then(|| MediaStreamFrame::Text(name.to_string())))
    }
}

#[test]
fn dialect_conformance_measures_the_mark_echo() {
    let delay = Duration::from_millis(20);
    let res = assert_dialect_mark_conformance(
        &mut Marks(true),
        |name| MediaStreamFrame::Text(name.to_string()),
        delay,
    );
    assert!(
        matches!(res, Ok(e) if e >= delay.saturating_sub(Duration::from_millis(15))),
        "{res:?}"
    );
    let res = assert_dialect_mark_conformance(
        &mut Marks(false),
        |name| MediaStreamFrame::Text(name.to_string()),
        delay,
    );
    assert!(
        matches!(res, Err(MetricConformanceError::ZeroWithWork { ref name }) if name == "mark_frame"),
        "{res:?}"
    );
}

#[tokio::test]
async fn llm_conformance_accepts_valid_provider() {
    let run = |tx: mpsc::Sender<TextFragment>, _cancel: CancellationToken| async move {
        tx.send(TextFragment {
            text: String::new(),
            ..TextFragment::default()
        })
        .await
        .unwrap();

        tokio::time::sleep(Duration::from_millis(40)).await;

        tx.send(TextFragment {
            text: "Hello".into(),
            first_token_ms: Some(40.0),
            ..TextFragment::default()
        })
        .await
        .unwrap();

        tx.send(TextFragment {
            text: " world".into(),
            is_end_of_response: true,
            token_count: Some(2),
            ..TextFragment::default()
        })
        .await
        .unwrap();
        Ok(())
    };

    let res = assert_llm_metrics_conformance(run, Duration::from_millis(40)).await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(res.unwrap(), 40.0);
}

#[tokio::test]
async fn llm_conformance_rejects_ttft_on_empty_token() {
    let run = |tx: mpsc::Sender<TextFragment>, _cancel: CancellationToken| async move {
        tx.send(TextFragment {
            text: String::new(),
            first_token_ms: Some(0.1),
            ..TextFragment::default()
        })
        .await
        .unwrap();
        Ok(())
    };

    let res = assert_llm_metrics_conformance(run, Duration::from_millis(10)).await;
    assert_eq!(res, Err(MetricConformanceError::TtftOnEmptyToken));
}

#[tokio::test]
async fn llm_conformance_rejects_unreflected_delay() {
    let run = |tx: mpsc::Sender<TextFragment>, _cancel: CancellationToken| async move {
        tx.send(TextFragment {
            text: "Hello".into(),
            is_end_of_response: true,
            first_token_ms: Some(2.0),
            token_count: Some(1),
            ..TextFragment::default()
        })
        .await
        .unwrap();
        Ok(())
    };

    let res = assert_llm_metrics_conformance(run, Duration::from_millis(100)).await;
    assert_eq!(
        res,
        Err(MetricConformanceError::DelayNotReflected {
            metric: "first_token_ms".into(),
            expected: Duration::from_millis(100),
            actual: Duration::from_millis(2),
        })
    );
}

#[test]
fn s2s_conformance_accepts_valid_metrics() {
    let res = assert_s2s_metrics_conformance(24_000, 24_000, Duration::from_millis(150));
    assert_eq!(res, Ok(Duration::from_secs(1)));
}

#[test]
fn filter_metrics_conformance_checks_duration_and_floor() {
    assert!(assert_filter_metrics_conformance(Duration::ZERO, Duration::ZERO).is_err());
    assert!(
        assert_filter_metrics_conformance(Duration::from_millis(50), Duration::from_millis(50))
            .is_ok()
    );
    assert!(
        assert_filter_metrics_conformance(Duration::from_millis(10), Duration::from_millis(100))
            .is_err()
    );
}

#[test]
fn s2s_conformance_rejects_zero_latency() {
    let res = assert_s2s_metrics_conformance(24_000, 24_000, Duration::ZERO);
    assert_eq!(
        res,
        Err(MetricConformanceError::ZeroWithWork {
            name: "time_to_first_audio".into(),
        })
    );
}

/// The 1.0 helpers keep their signatures and results until 2.0.
#[tokio::test]
async fn the_1_0_helpers_still_answer_as_they_did() {
    let run = |tx: mpsc::Sender<AudioFrame>, _cancel| async move {
        for _ in 0..2 {
            let frame = AudioFrame {
                samples: vec![1; 160],
                sample_rate: 16_000,
                channels: 1,
            };
            let _ = tx.send(frame).await;
        }
        Ok(())
    };
    let wait = Duration::from_millis(5);
    let (_compute, delivery_wait) = super::assert_tts_metrics_conformance(run, wait)
        .await
        .expect("conformant");
    assert_eq!(delivery_wait, wait * 2);

    let second = Duration::from_secs(1);
    assert!(super::assert_vad_metrics_conformance(second, second, Duration::ZERO).is_ok());
    assert!(super::assert_vad_metrics_conformance(second * 2, second, Duration::ZERO).is_err());
}
