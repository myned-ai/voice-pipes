use std::collections::HashMap;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use voice_pipes_sdk::{
    AudioChunk, AudioFrame, CancellationToken, RecognitionRequest, SttConfig, SttProvider,
};

use crate::mel::{MelExtractor, N_FRAMES, SAMPLE_RATE};
use crate::{WhisperStt, factory};

#[test]
fn mel_extractor_produces_expected_shape_and_finite_values() {
    for n_mels in [80usize, 128usize] {
        let extractor = MelExtractor::new(n_mels);
        assert_eq!(extractor.n_mels(), n_mels);

        // 1 second of 440 Hz sine wave at 16 kHz.
        let samples: Vec<f32> = (0..SAMPLE_RATE)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (SAMPLE_RATE as f32)).sin())
            .collect();

        let mel = extractor.extract_chunk(&samples);
        assert_eq!(mel.len(), n_mels * N_FRAMES);
        assert!(mel.iter().all(|v| v.is_finite()));

        // Whisper affine normalization puts max at (max_log10 + 4) / 4 and floor at max - 2.0.
        let min_v = mel.iter().copied().fold(f32::INFINITY, f32::min);
        let max_v = mel.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        assert!(
            (max_v - min_v - 2.0).abs() < 1e-3,
            "expected 2.0 dynamic range after (x+4)/4 clamp, got min={min_v} max={max_v}"
        );
    }
}

#[test]
fn factory_validates_whisper_options() {
    let f = factory();
    assert_eq!(f.name(), "whisper");
    assert!(f.is_local());

    assert!(f.validate(&SttConfig::new("whisper")).is_empty());

    let mut opts = HashMap::new();
    opts.insert("task".into(), serde_json::json!("summarize"));
    opts.insert("language".into(), serde_json::json!("EN-US"));
    let errs = f.validate(&SttConfig::new("whisper").with_options(opts));
    assert_eq!(errs.len(), 2, "{errs:?}");
}

#[tokio::test]
async fn slow_fake_transcribe_records_latency_and_emits_final_transcript() {
    let delay = Duration::from_millis(60);
    let provider = WhisperStt::fake(delay, "order number 482197", 1);

    // 1. Batch `transcribe()` path (used by TTS round-trip scorer and `voice-pipes stt`).
    let frame = AudioFrame {
        samples: vec![100i16; 8_000],
        sample_rate: 16_000,
        channels: 1,
    };
    let t0 = Instant::now();
    let batch = provider.transcribe(&frame).await.unwrap();
    let wall = t0.elapsed();
    assert!(batch.is_final);
    assert_eq!(batch.text, "order number 482197");
    assert!(wall >= Duration::from_millis(50));
    let metrics = batch.inference_metrics.expect("expected inference metrics");
    assert_eq!(metrics.inference_count, Some(1));
    assert!(metrics.rtfx.unwrap_or(0.0) > 0.0);

    // 2. Streaming `transcribe_stream()` path (utterance-buffered until `is_last`).
    let (audio_tx, audio_rx) = mpsc::channel(8);
    let (res_tx, mut res_rx) = mpsc::channel(8);
    let cancel = CancellationToken::new();

    let handle = tokio::spawn(async move {
        provider
            .transcribe_stream(RecognitionRequest::default(), audio_rx, res_tx, cancel)
            .await
    });

    audio_tx
        .send(AudioChunk {
            samples: vec![100i16; 8_000],
            is_last: true,
        })
        .await
        .unwrap();
    drop(audio_tx);

    let streamed = res_rx.recv().await.expect("expected streamed final result");
    assert!(streamed.is_final);
    assert_eq!(streamed.text, "order number 482197");
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn whisper_metrics_conformance_reports_slow_fake_delay() {
    let delay = Duration::from_millis(30);
    let provider = WhisperStt::fake(delay, "hello world", 1);

    voice_pipes_sdk::testing::assert_stt_metrics_conformance(
        move |audio_rx, result_tx, cancel| async move {
            provider
                .transcribe_stream(RecognitionRequest::default(), audio_rx, result_tx, cancel)
                .await
        },
        vec![0i16; 16_000],
        16_000,
        delay,
    )
    .await
    .unwrap();
}
