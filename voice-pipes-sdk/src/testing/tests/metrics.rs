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

    let res = assert_tts_metrics_conformance(run, Duration::from_millis(20)).await;
    assert!(res.is_ok(), "{res:?}");
}

#[tokio::test]
async fn tts_conformance_rejects_empty_audio() {
    let run = |_tx: mpsc::Sender<AudioFrame>, _cancel: CancellationToken| async move { Ok(()) };

    let res = assert_tts_metrics_conformance(run, Duration::from_millis(10)).await;
    assert_eq!(
        res,
        Err(MetricConformanceError::ZeroWithWork {
            name: "audio_frames".into()
        })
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
