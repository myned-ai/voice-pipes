//! A turn's metric snapshot, assembled from what was measured while the
//! turn ran.
//!
//! [`process_utterance`](super::process_utterance) measures; this module
//! turns the measurements into the snapshot. It awaits nothing and touches
//! no shared state, so what a snapshot says for a given set of measurements
//! can be tested without running a turn.

use std::time::{Duration, Instant};

use super::extras::{LlmExtras, SkipReason, SttExtras, TtsExtras, round_tenths_ms};
use super::metrics::{TurnMetricsSnapshot, TurnRecorder};
use super::throughput::{ChainStats, OutputThroughput};
use super::types::{Utterance, UtteranceSource};

/// What was measured over one turn.
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent facts about a turn, each reported as it is"
)]
pub(super) struct TurnMeasurements<'a> {
    /// The turn's utterance: its source and what recognising it took.
    pub(super) utterance: &'a Utterance,
    /// Whether the turn was cancelled before it finished.
    pub(super) interrupted: bool,
    /// When the turn was committed: zero on the snapshot's clock.
    pub(super) commit_start: Instant,
    /// When the reply started being worked on.
    pub(super) process_start: Instant,
    /// From the commit to the end of the turn.
    pub(super) process_total: Duration,
    /// The text model's name.
    pub(super) llm_provider_name: String,
    /// Whether a speculative reply was used in place of a fresh one.
    pub(super) is_accepted: bool,
    /// Time to first token: canonical, as perceived from the commit, and
    /// whether the provider reported the token itself.
    pub(super) ttft: Option<(Duration, Duration, bool)>,
    /// From the first token to the last.
    pub(super) llm_generation: Option<Duration>,
    pub(super) llm_token_estimate: Option<u32>,
    pub(super) llm_token_count: Option<u32>,
    pub(super) llm_input_tokens: Option<u32>,
    pub(super) llm_cached_tokens: Option<u32>,
    /// When the first text fragment was handed to synthesis.
    pub(super) first_frag_instant: Option<Instant>,
    pub(super) spec_rollbacks: Option<u32>,
    pub(super) spec_tokens_generated: Option<u32>,
    pub(super) spec_tokens_accepted: Option<u32>,
    pub(super) spec_efficiency: Option<f32>,
    /// The synthesiser's name.
    pub(super) tts_provider_name: String,
    /// Whether synthesis did not run on commit (speculative audio was used).
    pub(super) tts_skipped: bool,
    /// Whether this turn was the synthesiser's first.
    pub(super) cold_start_observed: bool,
    /// What went wrong in synthesis, if anything.
    pub(super) tts_error: Option<String>,
    /// Samples of audio the turn produced.
    pub(super) tts_total_samples: u64,
    pub(super) tts_observed_rate: Option<u32>,
    pub(super) tts_observed_channels: u16,
    /// Synthesis time; set only when the stage completed.
    pub(super) tts_synthesis: Option<Duration>,
    /// From the commit to the first audio out.
    pub(super) tts_ttfb: Option<Duration>,
    /// Silence at the head of the synthesised audio.
    pub(super) leading_silence_ms: Option<u64>,
    /// Characters fed to synthesis.
    pub(super) tts_chars: Option<u32>,
    /// When synthesis produced its first audio.
    pub(super) first_tts_audio_instant: Option<Instant>,
    /// When the first audio left for the client.
    pub(super) first_emit_instant: Option<Instant>,
    /// When synthesis produced its last audio.
    pub(super) last_tts_audio_at: Option<Instant>,
    /// Streaming-phase throughput of the output.
    pub(super) output_throughput: OutputThroughput,
    /// What the audio post-processors cost.
    pub(super) chain_stats: ChainStats,
}

/// The turn's snapshot: one span each for recognition (spoken turns only),
/// the text model and synthesis, on a clock that starts at the commit, then
/// the output throughput and the post-processors.
///
/// A stage that did not run has no timings and says why; a stage that was
/// interrupted is left open.
pub(super) fn assemble(measured: TurnMeasurements<'_>) -> TurnMetricsSnapshot {
    let m = &measured;
    let recorder = TurnRecorder::new_at(m.commit_start);
    let stages = Stages::of(m);
    record_stt(&recorder, m.utterance);
    record_llm(&recorder, m, &stages);
    record_tts(&recorder, m, &stages);

    let mut snapshot = recorder.snapshot(m.utterance.utterance_id, m.interrupted, None);
    snapshot.total_ms = m.process_total.as_millis() as u64;
    // Streaming-phase throughput + post-chain stats (interrupted turns
    // included: the span delivered so far).
    snapshot.components.extend(
        m.output_throughput
            .finish_at(Some(m.commit_start), stages.commit_to_first_audio_ms),
    );
    snapshot
        .components
        .extend(m.chain_stats.components_at(Some(m.commit_start)));
    if m.utterance.source.is_agent() {
        snapshot.initiator = crate::pipeline::metrics::TurnInitiator::Agent;
    }
    snapshot.measurement_faults = super::measurement::measurement_faults(&snapshot.components);
    for fault in &snapshot.measurement_faults {
        tracing::warn!(
            utterance_id = snapshot.utterance_id,
            rule = %fault.rule,
            component = %fault.component,
            metric = %fault.metric,
            value = fault.value,
            bound = ?fault.bound,
            "measurement fault on the turn record"
        );
    }
    snapshot
}

/// The critical path from the commit to the first audio out, as three
/// waits that follow one another (`commit -> first fragment -> first
/// synthesised audio -> first audio out`), and which stages did not run.
struct Stages {
    /// Why the text model was not asked, if it was not.
    llm_skip_reason: Option<SkipReason>,
    /// Why synthesis did not run on commit, if it did not.
    tts_skip_reason: Option<SkipReason>,
    /// Where the synthesis stage starts: the first fragment, or the commit
    /// when no model ran.
    tts_stage_anchor: Option<Instant>,
    llm_wait_ms: Option<f64>,
    tts_wait_ms: Option<f64>,
    output_wait_ms: Option<f64>,
    commit_to_first_audio_ms: Option<f64>,
}

impl Stages {
    fn of(m: &TurnMeasurements<'_>) -> Self {
        let llm_skip_reason = if m.is_accepted {
            Some(SkipReason::SpeculativeAccept)
        } else if m.utterance.source == UtteranceSource::AgentSay {
            Some(SkipReason::AgentSay)
        } else {
            None
        };
        let llm_ran = llm_skip_reason.is_none();
        let since =
            |from: Instant, to: Instant| round_tenths_ms(to.saturating_duration_since(from));
        let llm_wait_ms = llm_ran
            .then(|| m.first_frag_instant.map(|f| since(m.commit_start, f)))
            .flatten();
        let tts_stage_anchor = if llm_ran {
            m.first_frag_instant
        } else {
            Some(m.commit_start)
        };
        let tts_wait_ms = (!m.tts_skipped)
            .then(|| {
                tts_stage_anchor
                    .zip(m.first_tts_audio_instant)
                    .map(|(f, a)| since(f, a))
            })
            .flatten();
        let output_stage_anchor = if m.tts_skipped {
            Some(m.commit_start)
        } else {
            m.first_tts_audio_instant
        };
        Self {
            llm_skip_reason,
            tts_skip_reason: m.tts_skipped.then_some(SkipReason::SpeculativeAccept),
            tts_stage_anchor,
            llm_wait_ms,
            tts_wait_ms,
            output_wait_ms: output_stage_anchor
                .zip(m.first_emit_instant)
                .map(|(a, e)| since(a, e)),
            commit_to_first_audio_ms: m.first_emit_instant.map(|e| since(m.commit_start, e)),
        }
    }
}

/// The recognition span. The work happened upstream of the turn, so the
/// span is placed from what the utterance says it took. A turn the agent
/// started has no speech, and no span.
fn record_stt(recorder: &TurnRecorder, utterance: &Utterance) {
    if utterance.source.is_agent() {
        return;
    }
    let mut span = recorder.begin("stt", "stt");
    let inference = utterance.inference_metrics.as_ref();
    let processing_ms = utterance.stt_latency.map(|d| d.as_millis() as u64);
    span.extras_typed(&SttExtras {
        processing_ms,
        processing_anchor: Some(super::extras::PROCESSING_ANCHOR),
        processing_missing_reason: utterance.stt_latency_missing,
        endpointing_ms: utterance.endpointing_latency.map(|d| d.as_millis() as u64),
        turn_end_trigger: utterance.turn_end,
        stt_audio_duration_ms: utterance.stt_audio.map(|d| d.as_millis() as u64),
        stt_rtfx: inference.and_then(|i| i.rtfx),
        stt_algorithmic_delay_ms: inference.and_then(|i| i.algorithmic_delay_ms),
        stt_effective_latency_ms: inference.and_then(|i| i.effective_latency_ms),
        stt_inference_count: inference.and_then(|i| i.inference_count),
        stt_streaming_window_ms: inference.and_then(|i| i.streaming_window_ms),
    });
    span.finish_with_window(0, processing_ms);
}

/// The text model's span. A model that was not asked reports its skip
/// reason and the speculative counters, and no timing or token count.
fn record_llm(recorder: &TurnRecorder, m: &TurnMeasurements<'_>, stages: &Stages) {
    let ran = stages.llm_skip_reason.is_none();
    let (ttft_canonical, ttft_perceived, has_provider_first_token) = match m.ttft {
        Some((canonical, perceived, has_provider)) => {
            (Some(canonical), Some(perceived), has_provider)
        }
        None => (None, None, false),
    };
    let millis = |d: Duration| d.as_millis() as u64;
    let mut span = recorder.begin("llm", "llm");
    span.set_provider(m.llm_provider_name.clone());
    let text_aggregation_ms = (ran && has_provider_first_token)
        .then(|| {
            m.first_frag_instant.zip(ttft_canonical).map(|(f, c)| {
                millis(
                    f.saturating_duration_since(m.process_start)
                        .saturating_sub(c),
                )
            })
        })
        .flatten();
    span.extras_typed(&LlmExtras {
        ttft_ms: ran.then_some(ttft_canonical).flatten().map(millis),
        generation_ms: ran.then_some(m.llm_generation).flatten().map(millis),
        token_estimate: ran.then_some(m.llm_token_estimate).flatten(),
        token_count: ran.then_some(m.llm_token_count).flatten(),
        input_tokens: ran.then_some(m.llm_input_tokens).flatten(),
        cached_tokens: ran.then_some(m.llm_cached_tokens).flatten(),
        llm_perceived_ttft_ms: ran.then_some(ttft_perceived).flatten().map(millis),
        llm_wait_ms: stages.llm_wait_ms,
        text_aggregation_ms,
        stage_skipped_reason: stages.llm_skip_reason,
        speculative_rollbacks: m.spec_rollbacks,
        speculative_tokens_generated: m.spec_tokens_generated,
        speculative_tokens_accepted: m.spec_tokens_accepted,
        speculative_efficiency: m.spec_efficiency,
    });
    if ran {
        let start_ms = millis(m.process_start.saturating_duration_since(m.commit_start));
        let end_ms = m.llm_generation.map(|d| start_ms + millis(d));
        span.finish_with_window(start_ms, end_ms);
    } else {
        span.finish_with_window(0, None);
    }
}

/// How long the turn's audio plays, from its sample count.
fn audio_duration(m: &TurnMeasurements<'_>) -> Option<Duration> {
    match (m.tts_total_samples, m.tts_observed_rate) {
        (samples, Some(rate)) if samples > 0 && rate > 0 => {
            let secs = voice_pipes_sdk::audio::audio_duration_seconds(
                samples,
                rate,
                m.tts_observed_channels,
            );
            Some(Duration::from_secs_f64(secs))
        }
        _ => None,
    }
}

/// The synthesis span. Synthesis that did not run on commit reports its
/// skip reason and no timing of its own; the waits around it still stand.
fn record_tts(recorder: &TurnRecorder, m: &TurnMeasurements<'_>, stages: &Stages) {
    let ran = !m.tts_skipped;
    let audio = audio_duration(m);
    let rtf = match (m.tts_synthesis, audio) {
        (Some(synth), Some(audio)) if audio.as_secs_f64() > 0.0 => {
            Some((synth.as_secs_f64() / audio.as_secs_f64()) as f32)
        }
        _ => None,
    };
    let rtfx = match (m.tts_synthesis, audio) {
        (Some(synth), Some(audio)) if synth.as_secs_f64() > 0.0 => {
            Some((audio.as_secs_f64() / synth.as_secs_f64()) as f32)
        }
        _ => None,
    };
    let millis = |d: Duration| d.as_millis() as u64;

    let mut span = recorder.begin("tts", "tts");
    span.set_provider(m.tts_provider_name.clone());
    span.set_cold_start(m.cold_start_observed);
    if let Some(err) = m.tts_error.as_ref() {
        span.set_error(err.clone());
    }
    let ttfb_ms = ran.then(|| m.tts_ttfb.map(millis)).flatten();
    let leading_silence_ms = ran.then_some(m.leading_silence_ms).flatten();
    span.extras_typed(&TtsExtras {
        ttfb_ms,
        tts_leading_silence_ms: leading_silence_ms,
        tts_audible_ttfb_ms: ttfb_ms
            .zip(leading_silence_ms)
            .map(|(t, lead)| t.saturating_add(lead)),
        tts_wait_ms: stages.tts_wait_ms,
        output_wait_ms: stages.output_wait_ms,
        commit_to_first_audio_ms: stages.commit_to_first_audio_ms,
        stage_skipped_reason: stages.tts_skip_reason,
        synthesis_ms: ran.then(|| m.tts_synthesis.map(millis)).flatten(),
        audio_duration_ms: audio.map(millis),
        sample_rate: m.tts_observed_rate,
        chars: m.tts_chars,
        rtf,
        rtfx,
    });
    if ran && let Some(anchor) = stages.tts_stage_anchor {
        let start_ms = millis(anchor.saturating_duration_since(m.commit_start));
        // Closed only when the stage completed (`tts_synthesis` is set by
        // the end-of-utterance sentinel): an interrupted turn leaves the
        // span open, and that absence is itself the signal.
        let end_ms = m.tts_synthesis.map(|_| {
            m.last_tts_audio_at.map_or(start_ms, |t| {
                millis(t.saturating_duration_since(m.commit_start)).max(start_ms)
            })
        });
        span.finish_with_window(start_ms, end_ms);
    } else {
        span.finish_with_window(0, None);
    }
}

#[cfg(test)]
#[path = "tests/turn_snapshot.rs"]
mod tests;
