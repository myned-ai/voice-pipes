//! Conformance checks for provider metrics (§4.7).
//!
//! Each helper drives a piece of provider code from the seam the engine
//! measures at and checks that a deliberately injected delay shows up in
//! what is measured, that no figure is negative, NaN or zero when work was
//! done, and (for text generation) that empty tokens do not stamp
//! `first_token_ms`. A helper proves exactly as much as the code it is
//! handed: given the real provider against a slow mock server or a slow
//! stub model, it proves the provider's measurement; given a closure that
//! sleeps and sends, it proves only the closure's.

use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AudioFrame;
use crate::codec::{AudioDecoder, AudioEncoder};
use crate::media_stream::{DialectInbound, MediaStreamDialect, MediaStreamFrame};
use crate::stt::{AudioChunk, InferenceMetrics, SttError, TranscriptionResult};
use crate::text::{TextFragment, TextProcessorError};
use crate::tts::TtsError;
use crate::turn::{TurnDetector, TurnSignal};
use crate::vad::{VadBackend, VadResult};

/// How much sooner than an injected delay a measurement may read: timer
/// granularity and scheduling on a loaded test host, not a missing delay.
const TIMER_SLACK: Duration = Duration::from_millis(15);

/// Problems detected during provider metric conformance verification.
#[derive(Debug, thiserror::Error, PartialEq)]
#[non_exhaustive]
pub enum MetricConformanceError {
    /// The provider failed to emit a required metric breakdown.
    #[error("metrics payload missing on final transcription result")]
    MissingMetrics,
    /// A latency was reported as 0 when work was performed.
    #[error("metric '{name}' reported as 0 when work was performed")]
    ZeroWithWork {
        /// Name of the metric.
        name: String,
    },
    /// A numeric metric value is negative, infinite, or NaN.
    #[error("metric '{name}' is invalid ({value}): must be finite and positive")]
    InvalidNumeric {
        /// Name of the metric.
        name: String,
        /// The invalid numeric value.
        value: f64,
    },
    /// A deliberately injected delay did not appear in the measured breakdown.
    #[error(
        "injected delay was not reflected in '{metric}': expected at least {expected:?}, got {actual:?}"
    )]
    DelayNotReflected {
        /// Name of the breakdown metric.
        metric: String,
        /// Expected minimum delay.
        expected: Duration,
        /// Actual measured duration.
        actual: Duration,
    },
    /// Delivery backpressure wait was erroneously counted as active synthesis compute time.
    #[error(
        "consumer backpressure ({delivery_wait:?}) contaminated active compute time ({compute:?}): compute must exclude backpressure"
    )]
    BackpressureContamination {
        /// Active compute time.
        compute: Duration,
        /// Consumer delivery wait.
        delivery_wait: Duration,
    },
    /// An empty role/metadata delta stamped `first_token_ms`.
    #[error("first_token_ms stamped on an empty token")]
    TtftOnEmptyToken,
    /// `first_token_ms` was omitted when non-empty tokens were generated.
    #[error("first_token_ms missing on non-empty completion")]
    MissingTtft,
    /// Token count discrepancy between emitted tokens and provider telemetry.
    #[error(
        "token_count mismatch: counted {actual} non-empty tokens, provider reported {reported:?}"
    )]
    TokenCountMismatch {
        /// Reported count.
        reported: Option<u32>,
        /// Actual count.
        actual: u32,
    },
    /// The provider failed during execution.
    #[error("provider error: {0}")]
    ProviderError(String),
}

/// Drive an STT streaming runner with simulated audio and an injected inference delay.
/// Asserts that `metrics` is populated on the final result, `effective_latency_ms`
/// reflects the injected delay, and `rtfx` is finite and valid.
pub async fn assert_stt_metrics_conformance<F, Fut>(
    run: F,
    audio_samples: Vec<i16>,
    _sample_rate: u32,
    injected_delay: Duration,
) -> Result<InferenceMetrics, MetricConformanceError>
where
    F: FnOnce(
        mpsc::Receiver<AudioChunk>,
        mpsc::Sender<TranscriptionResult>,
        CancellationToken,
    ) -> Fut,
    Fut: Future<Output = Result<(), SttError>> + Send + 'static,
{
    let (audio_tx, audio_rx) = mpsc::channel::<AudioChunk>(16);
    let (result_tx, mut result_rx) = mpsc::channel::<TranscriptionResult>(32);
    let cancel = CancellationToken::new();

    let task = tokio::spawn(run(audio_rx, result_tx, cancel));

    audio_tx
        .send(AudioChunk {
            samples: audio_samples,
            is_last: true,
        })
        .await
        .map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?;

    let timeout = Duration::from_secs(5) + injected_delay;
    let final_res = tokio::time::timeout(timeout, async {
        while let Some(r) = result_rx.recv().await {
            if r.is_final {
                return Ok(r);
            }
        }
        Err(MetricConformanceError::ProviderError(
            "stream ended without final result".into(),
        ))
    })
    .await
    .map_err(|_err| {
        MetricConformanceError::ProviderError("timeout waiting for STT final".into())
    })??;

    drop(audio_tx);
    let _ = task.await;

    let metrics = final_res
        .inference_metrics
        .ok_or(MetricConformanceError::MissingMetrics)?;

    let eff = metrics
        .effective_latency_ms
        .ok_or(MetricConformanceError::MissingMetrics)?;
    if eff == 0 {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "effective_latency_ms".into(),
        });
    }

    let min_expected = (injected_delay.as_secs_f64() * 1000.0 - 15.0).max(0.0) as u64;
    if eff < min_expected {
        return Err(MetricConformanceError::DelayNotReflected {
            metric: "effective_latency_ms".into(),
            expected: injected_delay,
            actual: Duration::from_millis(eff),
        });
    }

    if let Some(rtfx) = metrics.rtfx
        && (rtfx <= 0.0 || !rtfx.is_finite())
    {
        return Err(MetricConformanceError::InvalidNumeric {
            name: "rtfx".into(),
            value: f64::from(rtfx),
        });
    }

    Ok(metrics)
}

/// Run a TTS streaming runner with a slow consumer and report
/// `(active_compute, delivery_wait)`. It injects no provider delay, so it
/// cannot show that one is measured.
///
/// Superseded by [`assert_tts_first_frame_conformance`], which also checks that an injected first-frame delay is measured;
/// to be deprecated in the next SDK release.
pub async fn assert_tts_metrics_conformance<F, Fut>(
    run: F,
    consumer_delay_per_chunk: Duration,
) -> Result<(Duration, Duration), MetricConformanceError>
where
    F: FnOnce(mpsc::Sender<AudioFrame>, CancellationToken) -> Fut,
    Fut: Future<Output = Result<(), TtsError>> + Send + 'static,
{
    let measured =
        assert_tts_first_frame_conformance(run, consumer_delay_per_chunk, Duration::ZERO).await?;
    Ok((measured.active_compute, measured.delivery_wait))
}

/// What [`assert_tts_first_frame_conformance`] measured at the trait seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TtsConformance {
    /// From the call to the first audio frame received: the seam's
    /// time-to-first-byte.
    pub time_to_first_frame: Duration,
    /// The run's wall clock less the time the consumer held the channel.
    pub active_compute: Duration,
    /// How long the consumer held the channel in all.
    pub delivery_wait: Duration,
}

/// Drive a TTS streaming runner from the seam the engine measures at, with a
/// slow consumer, and check that the run's first audio frame arrives no
/// sooner than `injected_first_frame_delay` after the call: a provider that
/// takes that long to produce its first byte shows it at the seam. The
/// consumer sleeps `consumer_delay_per_chunk` after each frame, so a run
/// that counted the consumer's wait as its own would end later than the
/// frames alone account for; the two are reported apart.
///
/// Pass the real provider's `synthesize_stream` against a mock server that
/// delays its first byte by `injected_first_frame_delay`; a closure that
/// sleeps and sends frames proves only its own arithmetic.
pub async fn assert_tts_first_frame_conformance<F, Fut>(
    run: F,
    consumer_delay_per_chunk: Duration,
    injected_first_frame_delay: Duration,
) -> Result<TtsConformance, MetricConformanceError>
where
    F: FnOnce(mpsc::Sender<AudioFrame>, CancellationToken) -> Fut,
    Fut: Future<Output = Result<(), TtsError>> + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<AudioFrame>(1);
    let cancel = CancellationToken::new();

    let started = Instant::now();
    let task = tokio::spawn(run(tx, cancel));

    let mut time_to_first_frame: Option<Duration> = None;
    let mut delivery_wait = Duration::ZERO;

    while let Some(_frame) = rx.recv().await {
        if time_to_first_frame.is_none() {
            time_to_first_frame = Some(started.elapsed());
        }
        tokio::time::sleep(consumer_delay_per_chunk).await;
        delivery_wait += consumer_delay_per_chunk;
    }

    let run_res = task
        .await
        .map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?;
    run_res.map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?;

    let total_wall = started.elapsed();
    let Some(time_to_first_frame) = time_to_first_frame else {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "audio_frames".into(),
        });
    };
    if time_to_first_frame.is_zero() {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "time_to_first_frame".into(),
        });
    }
    let min_expected = injected_first_frame_delay.saturating_sub(TIMER_SLACK);
    if time_to_first_frame < min_expected {
        return Err(MetricConformanceError::DelayNotReflected {
            metric: "time_to_first_frame".into(),
            expected: injected_first_frame_delay,
            actual: time_to_first_frame,
        });
    }
    let active_compute = total_wall.saturating_sub(delivery_wait);
    if total_wall < delivery_wait {
        return Err(MetricConformanceError::BackpressureContamination {
            compute: active_compute,
            delivery_wait,
        });
    }

    Ok(TtsConformance {
        time_to_first_frame,
        active_compute,
        delivery_wait,
    })
}

/// Drive an LLM streaming runner with simulated prompt ingest and token generation.
/// Asserts that:
/// 1. `first_token_ms` is NOT stamped on empty delta tokens.
/// 2. `first_token_ms` reflects the initial prompt ingest / TTFT delay.
/// 3. `token_count` matches the actual number of generated non-empty tokens.
pub async fn assert_llm_metrics_conformance<F, Fut>(
    run: F,
    injected_prefill_delay: Duration,
) -> Result<f64, MetricConformanceError>
where
    F: FnOnce(mpsc::Sender<TextFragment>, CancellationToken) -> Fut,
    Fut: Future<Output = Result<(), TextProcessorError>> + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<TextFragment>(32);
    let cancel = CancellationToken::new();

    let task = tokio::spawn(run(tx, cancel));

    let mut first_token_ms: Option<f64> = None;
    let mut non_empty_tokens = 0u32;
    let mut reported_token_count: Option<u32> = None;

    while let Some(frag) = rx.recv().await {
        if frag.text.is_empty() {
            if frag.first_token_ms.is_some() {
                return Err(MetricConformanceError::TtftOnEmptyToken);
            }
        } else {
            non_empty_tokens += 1;
            if first_token_ms.is_none() && frag.first_token_ms.is_some() {
                first_token_ms = frag.first_token_ms;
            }
        }
        if frag.token_count.is_some() {
            reported_token_count = frag.token_count;
        }
    }

    let res = task
        .await
        .map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?;
    res.map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?;

    let ttft = first_token_ms.ok_or(MetricConformanceError::MissingTtft)?;

    if ttft <= 0.0 {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "first_token_ms".into(),
        });
    }
    if !ttft.is_finite() {
        return Err(MetricConformanceError::InvalidNumeric {
            name: "first_token_ms".into(),
            value: ttft,
        });
    }

    let min_expected = injected_prefill_delay.as_secs_f64() * 1000.0 - 15.0;
    if ttft < min_expected {
        return Err(MetricConformanceError::DelayNotReflected {
            metric: "first_token_ms".into(),
            expected: injected_prefill_delay,
            actual: Duration::from_secs_f64(ttft / 1000.0),
        });
    }

    if let Some(reported) = reported_token_count
        && reported != non_empty_tokens
    {
        return Err(MetricConformanceError::TokenCountMismatch {
            reported: Some(reported),
            actual: non_empty_tokens,
        });
    }

    Ok(ttft)
}

/// Check that a VAD reported no more speech than there was audio. It sees two
/// durations, not the backend that produced them.
///
/// Superseded by [`assert_vad_backend_conformance`], which runs the backend and times it;
/// to be deprecated in the next SDK release.
pub fn assert_vad_metrics_conformance(
    speech_duration: Duration,
    total_audio_duration: Duration,
    _hangover_duration: Duration,
) -> Result<(), MetricConformanceError> {
    if speech_duration > total_audio_duration {
        return Err(MetricConformanceError::InvalidNumeric {
            name: "speech_duration_ms".into(),
            value: speech_duration.as_secs_f64() * 1000.0,
        });
    }
    Ok(())
}

/// Run a VAD backend on one chunk and check what it measures: the chunk is
/// classified with a finite probability in `0.0..=1.0`, and the call takes
/// at least `injected_delay`, so a backend built on a deliberately slow
/// fake model is seen doing that work rather than answering from a
/// constant. Pass the real backend over a stub model that sleeps.
pub fn assert_vad_backend_conformance(
    vad: &mut dyn VadBackend,
    samples: &[i16],
    sample_rate: u32,
    injected_delay: Duration,
) -> Result<VadResult, MetricConformanceError> {
    let t0 = Instant::now();
    let result = vad
        .process_chunk(samples, sample_rate)
        .map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?;
    let elapsed = t0.elapsed();
    if !result.speech_prob.is_finite() || !(0.0..=1.0).contains(&result.speech_prob) {
        return Err(MetricConformanceError::InvalidNumeric {
            name: "speech_prob".into(),
            value: f64::from(result.speech_prob),
        });
    }
    if elapsed < injected_delay.saturating_sub(TIMER_SLACK) {
        return Err(MetricConformanceError::DelayNotReflected {
            metric: "vad_inference".into(),
            expected: injected_delay,
            actual: elapsed,
        });
    }
    Ok(result)
}

/// Feed a turn detector audio and ask it to judge a pause: the judgement
/// carries a finite confidence in `0.0..=1.0` when it carries one, and
/// takes at least `injected_delay`, so a detector over a deliberately slow
/// fake model is seen running it. Pass the real detector over a stub model
/// that sleeps, with enough audio for it to consult the model.
pub async fn assert_turn_detector_metrics_conformance(
    detector: &dyn TurnDetector,
    samples: &[i16],
    sample_rate: u32,
    transcript: &TranscriptionResult,
    pause: Duration,
    injected_delay: Duration,
) -> Result<TurnSignal, MetricConformanceError> {
    detector.feed_audio(samples, sample_rate);
    let t0 = Instant::now();
    let signal = detector.evaluate(transcript, pause).await;
    let elapsed = t0.elapsed();
    if let Some(c) = signal.confidence
        && (!c.is_finite() || !(0.0..=1.0).contains(&c))
    {
        return Err(MetricConformanceError::InvalidNumeric {
            name: "confidence".into(),
            value: f64::from(c),
        });
    }
    if elapsed < injected_delay.saturating_sub(TIMER_SLACK) {
        return Err(MetricConformanceError::DelayNotReflected {
            metric: "turn_evaluation".into(),
            expected: injected_delay,
            actual: elapsed,
        });
    }
    Ok(signal)
}

/// Check the figures a speech-to-speech plugin reports for a reply: audio
/// was produced, at a real sample rate, and not in no time. This checks
/// values, not a connection: the plugin's protocol adapter has no socket
/// in a unit test. The engine-side measurement of a speech-to-speech turn
/// (time to first audio at the bridge) is proven in the engine's own tests
/// against a fake protocol, not here.
pub fn assert_s2s_metrics_conformance(
    audio_samples_count: usize,
    sample_rate: u32,
    time_to_first_audio: Duration,
) -> Result<Duration, MetricConformanceError> {
    if audio_samples_count == 0 {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "audio_samples".into(),
        });
    }
    if sample_rate == 0 {
        return Err(MetricConformanceError::InvalidNumeric {
            name: "sample_rate".into(),
            value: 0.0,
        });
    }
    if time_to_first_audio == Duration::ZERO {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "time_to_first_audio".into(),
        });
    }
    let audio_dur = Duration::from_secs_f64(audio_samples_count as f64 / sample_rate as f64);
    Ok(audio_dur)
}

/// Encode `pcm` and decode it back through a real codec: the encoder
/// produces packets, the decoder gives back exactly as many samples as went
/// in, and the round trip took measurable time. Returns the round-trip
/// time.
pub fn assert_codec_roundtrip_conformance(
    enc: &mut dyn AudioEncoder,
    dec: &mut dyn AudioDecoder,
    pcm: &[i16],
) -> Result<Duration, MetricConformanceError> {
    let t0 = Instant::now();
    let packets = enc
        .encode(pcm)
        .map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?;
    if packets.is_empty() {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "packets".into(),
        });
    }
    let mut decoded = Vec::with_capacity(pcm.len());
    for packet in &packets {
        decoded.extend(
            dec.decode(packet)
                .map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?,
        );
    }
    let elapsed = t0.elapsed();
    if decoded.len() != pcm.len() {
        return Err(MetricConformanceError::InvalidNumeric {
            name: "decoded_samples".into(),
            value: decoded.len() as f64,
        });
    }
    if elapsed.is_zero() {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "codec_roundtrip".into(),
        });
    }
    Ok(elapsed)
}

/// Send a playback mark through a real media-stream dialect and decode the
/// carrier's echo of it `injected_delay` later: the dialect encodes the
/// mark as a frame, decodes the echo (built by `echo_frame` from the mark's
/// name) as [`DialectInbound::MarkAck`] of the same name, and the time
/// between the two is at least the delay. This is the measurement the
/// transport makes for `played_offset_ms`.
pub fn assert_dialect_mark_conformance(
    dialect: &mut dyn MediaStreamDialect,
    echo_frame: impl FnOnce(&str) -> MediaStreamFrame,
    injected_delay: Duration,
) -> Result<Duration, MetricConformanceError> {
    const MARK: &str = "vp-conformance-m1";
    let t0 = Instant::now();
    let sent = dialect
        .encode_mark(MARK)
        .map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?;
    if sent.is_none() {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "mark_frame".into(),
        });
    }
    std::thread::sleep(injected_delay);
    let inbound = dialect
        .decode_frame(echo_frame(MARK))
        .map_err(|e| MetricConformanceError::ProviderError(e.to_string()))?;
    let elapsed = t0.elapsed();
    if inbound != DialectInbound::MarkAck(MARK.to_string()) {
        return Err(MetricConformanceError::ProviderError(format!(
            "the mark echo decoded as {inbound:?}, not a mark ack"
        )));
    }
    if elapsed < injected_delay.saturating_sub(TIMER_SLACK) {
        return Err(MetricConformanceError::DelayNotReflected {
            metric: "mark_echo".into(),
            expected: injected_delay,
            actual: elapsed,
        });
    }
    Ok(elapsed)
}

/// Validate audio filter duration and delay floor metrics.
pub fn assert_filter_metrics_conformance(
    compute_duration: Duration,
    injected_delay: Duration,
) -> Result<(), MetricConformanceError> {
    if compute_duration == Duration::ZERO {
        return Err(MetricConformanceError::ZeroWithWork {
            name: "compute_duration_ms".into(),
        });
    }
    let min_expected = injected_delay.saturating_sub(Duration::from_millis(15));
    if compute_duration < min_expected {
        return Err(MetricConformanceError::DelayNotReflected {
            metric: "compute_duration_ms".into(),
            expected: injected_delay,
            actual: compute_duration,
        });
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/metrics.rs"]
mod tests;
