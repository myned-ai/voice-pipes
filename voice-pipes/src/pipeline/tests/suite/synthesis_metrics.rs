//! Conformance of the turn's `synthesis_ms` (and the `rtf` derived from it)
//! at the engine seam, with deliberately slow fakes: a slow provider shows
//! up in the number, a slow consumer does not, overlapping fragments count
//! once, and an empty end marker does not zero it.
//!
//! On the real clock: the engine times synthesis with `std::time::Instant`.

use super::super::*;
use super::common::*;
use crate::audio::AudioFrame;
use crate::text::{TextFragment, TextProcessor, TextProcessorError};
use crate::tts::{SynthesisRequest, TtsError, TtsProvider};
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// An LLM that streams `fragments` at once, the last flagged final.
struct ScriptedLlm(Vec<&'static str>);

#[async_trait]
impl TextProcessor for ScriptedLlm {
    fn name(&self) -> &'static str {
        "scripted-llm"
    }
    async fn process(&self, input: &str) -> Result<String, TextProcessorError> {
        Ok(input.to_string())
    }
    async fn process_stream(
        &self,
        _input: &str,
        tx: mpsc::Sender<TextFragment>,
        _cancel: CancellationToken,
    ) -> Result<(), TextProcessorError> {
        let last = self.0.len().saturating_sub(1);
        for (i, text) in self.0.iter().enumerate() {
            let _ = tx
                .send(TextFragment::new(*text).with_is_end_of_response(i == last))
                .await;
        }
        Ok(())
    }
}

/// A provider that computes for `compute` and then streams `frames` frames
/// of 20 ms as fast as they are taken.
struct ScriptedTts {
    compute: Duration,
    frames: usize,
}

#[async_trait]
impl TtsProvider for ScriptedTts {
    async fn synthesize(&self, _text: &str) -> Result<AudioFrame, TtsError> {
        unreachable!("the engine streams")
    }
    async fn synthesize_stream(
        &self,
        _req: SynthesisRequest<'_>,
        tx: mpsc::Sender<AudioFrame>,
        _cancel: CancellationToken,
    ) -> Result<(), TtsError> {
        tokio::time::sleep(self.compute).await;
        for _ in 0..self.frames {
            let frame = AudioFrame {
                samples: vec![100i16; 320],
                sample_rate: 16_000,
                channels: 1,
            };
            if tx.send(frame).await.is_err() {
                break;
            }
        }
        Ok(())
    }
    fn sample_rate(&self) -> u32 {
        16_000
    }
    fn name(&self) -> &'static str {
        "scripted-tts"
    }
}

struct Turn {
    synthesis_ms: Option<f64>,
    rtf: Option<f64>,
    audio_ms: f64,
    /// The TTS span on the turn's timeline.
    span: (u64, Option<u64>),
    /// Wall time of the whole turn.
    wall_ms: f64,
}

/// Run one turn through `process_utterance`, the consumer taking
/// `consumer_delay` per audio chunk.
async fn run_turn(
    fragments: Vec<&'static str>,
    tts: ScriptedTts,
    consumer_delay: Duration,
) -> Turn {
    run_turn_cancelled_after(fragments, tts, consumer_delay, None).await
}

/// [`run_turn`], interrupted `cancel_after` into the turn when given.
async fn run_turn_cancelled_after(
    fragments: Vec<&'static str>,
    tts: ScriptedTts,
    consumer_delay: Duration,
    cancel_after: Option<Duration>,
) -> Turn {
    let cancel = CancellationToken::new();
    if let Some(after) = cancel_after {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            cancel.cancel();
        });
    }
    let (audio_tx, mut audio_rx) = mpsc::channel(4);
    let (event_tx, _flag) = test_event_channel();
    let processors: Arc<Vec<Box<dyn TextProcessor>>> =
        Arc::new(vec![Box::new(ScriptedLlm(fragments))]);
    let utterance = Utterance {
        text: "hi".into(),
        utterance_id: 1,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::default(),
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let drain = tokio::spawn(async move {
        while audio_rx.recv().await.is_some() {
            if !consumer_delay.is_zero() {
                tokio::time::sleep(consumer_delay).await;
            }
        }
    });
    let started = std::time::Instant::now();
    let snap = process_utterance(
        &utterance,
        audio_tx,
        event_tx,
        cancel,
        crate::pipeline::TurnContext {
            processors,
            post_processors: Arc::new(vec![]),
            tts: Arc::new(tts),
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: None,
            pe_tx: None,
            ledger: Arc::new(parking_lot::Mutex::new(AudioLedger::default())),
            tts_cold_start: Arc::new(AtomicBool::new(false)),
            spec_manager: None,
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    let _ = drain.await;

    let tts_span = snap.component_by_kind("tts").expect("tts span");
    let number = |key: &str| tts_span.extras.get(key).and_then(serde_json::Value::as_f64);
    Turn {
        synthesis_ms: number("synthesis_ms"),
        rtf: number("rtf"),
        audio_ms: number("audio_duration_ms").unwrap_or(0.0),
        span: (tts_span.started_at_ms, tts_span.finished_at_ms),
        wall_ms,
    }
}

/// A provider that takes 200 ms to synthesise shows 200 ms.
#[tokio::test]
async fn a_slow_provider_shows_in_synthesis_ms() {
    let tts = ScriptedTts {
        compute: Duration::from_millis(200),
        frames: 5,
    };
    let turn = run_turn(vec!["Hello there."], tts, Duration::ZERO).await;

    let synthesis_ms = turn.synthesis_ms.expect("synthesis_ms");
    assert!(
        (200.0..350.0).contains(&synthesis_ms),
        "the provider's 200 ms: {synthesis_ms}"
    );
    assert!((turn.audio_ms - 100.0).abs() < 1.0, "{}", turn.audio_ms);
    let rtf = turn.rtf.expect("rtf");
    assert!(
        (rtf - synthesis_ms / turn.audio_ms).abs() < 0.05,
        "rtf is synthesis over audio: {rtf}"
    );
}

/// A consumer that takes its time is not the provider's synthesis time: the
/// provider here computes for 20 ms and then only waits to be read.
#[tokio::test]
async fn a_slow_consumer_does_not_show_in_synthesis_ms() {
    let tts = ScriptedTts {
        compute: Duration::from_millis(20),
        frames: 150,
    };
    // 150 chunks against buffers of a few dozen: most of them wait on the
    // consumer, which takes 150 x 4 ms = 600 ms in all.
    let turn = run_turn(vec!["Hello there."], tts, Duration::from_millis(4)).await;

    assert!(
        turn.wall_ms >= 500.0,
        "the consumer was slow: {}",
        turn.wall_ms
    );
    let synthesis_ms = turn.synthesis_ms.expect("synthesis_ms");
    assert!(
        (20.0..200.0).contains(&synthesis_ms),
        "20 ms of synthesis in a {} ms turn, reported as {synthesis_ms}",
        turn.wall_ms
    );
    // The span on the timeline still ends when the stage's audio was out.
    let (start, end) = turn.span;
    let end = end.expect("tts span end");
    assert!(
        (end - start) as f64 >= 400.0,
        "the span covers the delivery: {start}..{end}"
    );
    assert!(
        end as f64 <= turn.wall_ms + 5.0,
        "{end} past {}",
        turn.wall_ms
    );
}

/// Two fragments synthesised at the same time (the second is prefetched
/// while the first is in flight) took the provider 200 ms of the turn, not
/// 400: the number never exceeds the turn it is part of.
#[tokio::test]
async fn overlapping_fragments_count_once() {
    let tts = ScriptedTts {
        compute: Duration::from_millis(200),
        frames: 5,
    };
    let turn = run_turn(vec!["Hello there. ", "How are you?"], tts, Duration::ZERO).await;

    let synthesis_ms = turn.synthesis_ms.expect("synthesis_ms");
    assert!((turn.audio_ms - 200.0).abs() < 1.0, "{}", turn.audio_ms);
    assert!(
        synthesis_ms <= turn.wall_ms,
        "{synthesis_ms} ms of synthesis in a {} ms turn",
        turn.wall_ms
    );
    assert!(
        (200.0..350.0).contains(&synthesis_ms),
        "two overlapping 200 ms syntheses: {synthesis_ms}"
    );
}

/// A reply that ends with an empty end marker after real speech keeps the
/// synthesis time of that speech; it used to be reported as 0.
#[tokio::test]
async fn an_empty_end_marker_keeps_the_synthesis_time() {
    let tts = ScriptedTts {
        compute: Duration::from_millis(100),
        frames: 5,
    };
    let turn = run_turn(vec!["Hello there. ", ""], tts, Duration::ZERO).await;

    let synthesis_ms = turn.synthesis_ms.expect("synthesis_ms");
    assert!(
        (100.0..250.0).contains(&synthesis_ms),
        "the spoken fragment's 100 ms: {synthesis_ms}"
    );
    assert!(turn.rtf.is_some_and(|rtf| rtf > 0.0), "{:?}", turn.rtf);
}

/// An interrupted turn has no synthesis time and an open TTS span: missing
/// is null, and consumers read the absence as "cut short".
#[tokio::test]
async fn an_interrupted_turn_reports_no_synthesis_time() {
    let tts = ScriptedTts {
        compute: Duration::from_millis(400),
        frames: 5,
    };
    let turn = run_turn_cancelled_after(
        vec!["Hello there."],
        tts,
        Duration::ZERO,
        Some(Duration::from_millis(60)),
    )
    .await;

    assert_eq!(turn.synthesis_ms, None);
    assert_eq!(turn.rtf, None);
    assert_eq!(turn.span.1, None, "the span stays open");
}
