use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::speculative::{SpeculativeCommitResult, SpeculativeSessionManager};
use crate::config::OutputChunkingConfig;
use crate::text::{self, TextFragment, TextProcessor};
use crate::transport::{ErrorCode, ErrorComponent, ErrorSeverity, ServerControl, ServerMessage};
use crate::tts::TtsProvider;

use super::events::PipelineEvent;
use super::metrics::TurnMetricsSnapshot;
use super::post_audio::{self, AudioPostProcessor};
use super::tts::tts_task;
use super::types::{AudioChunk, AudioLedger, Utterance, UtteranceSource};

/// Base backoff for the first LLM retry attempt, in milliseconds.
const LLM_RETRY_BASE_BACKOFF_MS: u64 = 100;
/// Cap applied to the exponential backoff between attempts.
const LLM_RETRY_MAX_BACKOFF_MS: u64 = 1_000;
/// The longest rate-limit wait a turn sits through before retrying; a
/// service asking for more fails the turn, since the user is waiting for
/// the reply.
const LLM_RETRY_MAX_RATE_LIMIT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The fragment whose audio is going out, counted until the next caption
/// starts another, then recorded in the [`AudioLedger`] so a barge-in can
/// tell how much of each fragment was heard.
#[derive(Default)]
struct FragmentTally {
    text: Option<String>,
    spoken_text: Option<String>,
    idx: u32,
    text_offset: usize,
    samples: u64,
    rate: u32,
    word_timings: Option<Vec<super::types::WordTiming>>,
    /// Where the next fragment's text starts in the whole reply.
    next_offset: usize,
}

impl FragmentTally {
    /// Begin counting the fragment `caption` announces.
    fn start(&mut self, caption: &super::types::CaptionMeta, sample_rate: u32) {
        self.text = Some(caption.text.clone());
        self.spoken_text.clone_from(&caption.spoken_text);
        self.idx = caption.fragment_idx;
        self.text_offset = self.next_offset;
        self.next_offset += caption.text.len();
        self.samples = 0;
        self.rate = sample_rate;
        self.word_timings.clone_from(&caption.word_timings);
    }

    /// Record the fragment being counted, if any, in `ledger`.
    fn flush(&mut self, ledger: &parking_lot::Mutex<AudioLedger>) {
        if let Some(text) = self.text.take() {
            ledger.lock().push(
                text,
                self.spoken_text.take(),
                self.text_offset,
                self.idx,
                self.samples,
                self.rate,
                self.word_timings.take(),
            );
        }
    }
}

/// How long the LLM-to-TTS bridge gets to report after the LLM stream has
/// closed or the turn was cancelled, before it is aborted.
const BRIDGE_REPORT_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// A text-to-speech session shared between a session's turns: `None`
/// inside until the first turn opens it.
pub type SharedTtsSession = Arc<tokio::sync::Mutex<Option<Box<dyn crate::tts::TtsSession>>>>;

/// What a turn runs on: the session's providers and settings, and where
/// the turn is recorded.
pub struct TurnContext {
    /// The text chain; the last processor is the model that answers.
    pub processors: Arc<Vec<Box<dyn TextProcessor>>>,
    /// Run over the synthesised audio before it leaves.
    pub post_processors: Arc<Vec<Box<dyn AudioPostProcessor>>>,
    pub tts: Arc<dyn TtsProvider>,
    /// The session's synthesis session, when it keeps one across turns.
    pub tts_session: Option<SharedTtsSession>,
    /// The rate the client asked for; the synthesiser's own when `None`.
    pub output_rate: Option<u32>,
    pub output_chunking: Option<OutputChunkingConfig>,
    /// Where the turn's text and audio are captured.
    pub audit: Option<crate::audit::StreamingAuditSink>,
    /// The session's pipeline-event channel.
    pub pe_tx: Option<tokio::sync::broadcast::Sender<PipelineEvent>>,
    /// What was sent out, fragment by fragment, so a barge-in can tell how
    /// much was heard.
    pub ledger: Arc<parking_lot::Mutex<AudioLedger>>,
    /// Whether the synthesiser has yet to speak. The first turn to produce
    /// audio clears it and reports itself cold. Pass `false` to opt out.
    pub tts_cold_start: Arc<AtomicBool>,
    pub spec_manager: Option<Arc<SpeculativeSessionManager>>,
    pub sanitize_cfg: Option<voice_pipes_sdk::SanitizeConfig>,
    pub default_tts_hints: Option<voice_pipes_sdk::SynthesisHints>,
}

impl std::fmt::Debug for TurnContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnContext")
            .field("tts", &self.tts.name())
            .field("processors", &self.processors.len())
            .field("post_processors", &self.post_processors.len())
            .field("output_rate", &self.output_rate)
            .finish_non_exhaustive()
    }
}

/// Process a single utterance through LLM -> TTS, streaming audio chunks
/// to `audio_tx`.  Returns timing metrics.  Returns when generation is
/// complete or when `cancel` is triggered (user interruption).
#[tracing::instrument(
    name = "turn",
    skip_all,
    fields(utterance_id = utterance.utterance_id, source = ?utterance.source)
)]
pub async fn process_utterance(
    utterance: &Utterance,
    audio_tx: mpsc::Sender<AudioChunk>,
    event_tx: mpsc::Sender<ServerMessage>,
    cancel: CancellationToken,
    ctx: TurnContext,
) -> TurnMetricsSnapshot {
    let TurnContext {
        processors,
        post_processors,
        tts,
        tts_session,
        output_rate,
        output_chunking,
        audit,
        pe_tx,
        ledger,
        tts_cold_start,
        spec_manager,
        sanitize_cfg,
        default_tts_hints,
    } = ctx;
    let process_start = std::time::Instant::now();
    let (frag_tx, mut frag_rx) = mpsc::channel::<TextFragment>(16);
    let (tts_frag_tx, tts_frag_rx) = mpsc::channel::<TextFragment>(16);
    let (tts_audio_tx, mut tts_audio_rx) = mpsc::channel::<AudioChunk>(32);

    let cancel_llm = cancel.clone();
    let cancel_tts = cancel.clone();
    let cancel_fwd = cancel.clone();
    let processors2 = std::sync::Arc::clone(&processors);
    let text = utterance.text.clone();
    let utterance_id = utterance.utterance_id;

    // Audit: LLM input
    if let Some(ref a) = audit {
        a.record(crate::audit::AuditEvent::LlmInput {
            utterance_id,
            text: utterance.text.clone(),
        });
    }
    if let Some(ref tx) = pe_tx {
        let _ = tx.send(PipelineEvent::LlmStarted { utterance_id });
    }

    // Shared flag to prevent cascading errors from reaching the client.
    let error_reported = Arc::new(AtomicBool::new(false));

    // Resolve the LLM (last-in-chain) error policy once, outside the spawned
    // task, so the closure doesn't need to hold the processors Arc just for
    // policy lookup.
    let llm_component = processors.last().and_then(|p| p.as_component());
    let llm_error_action = crate::component::classify_streaming_error(
        llm_component
            .as_deref()
            .map(|c| c as &dyn crate::component::Component),
        "text",
    );
    // Distil into (suppress, max_retries) so the spawned task only carries
    // primitives and doesn't need to re-pattern-match the enum.
    let (llm_suppress, llm_max_retries) = match llm_error_action {
        crate::component::ErrorAction::Suppress => (true, 0u8),
        crate::component::ErrorAction::Retry { max_attempts } => (false, max_attempts),
        crate::component::ErrorAction::Propagate => (false, 0u8),
    };

    let llm_provider_name = processors
        .last()
        .map_or_else(|| "unknown".to_string(), |p| p.name().to_string());

    let mut spec_rollbacks = None;
    let mut spec_tokens_generated = None;
    let mut spec_tokens_accepted = None;
    let mut spec_efficiency = None;

    let commit_res = if let Some(ref manager) = spec_manager {
        Some(manager.commit(&utterance.text).await)
    } else {
        None
    };

    let mut is_accepted = false;
    let mut opt_audio_stream = None;
    let mut opt_text_stream = None;
    // The accepted speculation's assistant response text (NOT the user
    // transcript) -- becomes this turn's full_text in the EOU sentinel.
    let mut accepted_full_text = String::new();

    if let Some(res) = commit_res {
        match res {
            SpeculativeCommitResult::Accepted {
                rollbacks,
                tokens_generated,
                tokens_accepted,
                accepted_text,
                audio_stream,
                text_stream,
            } => {
                is_accepted = true;
                spec_rollbacks = Some(rollbacks);
                spec_tokens_generated = Some(tokens_generated);
                spec_tokens_accepted = Some(tokens_accepted);
                if tokens_generated > 0 {
                    spec_efficiency =
                        Some((tokens_accepted as f32 / tokens_generated as f32) * 100.0);
                }
                accepted_full_text = accepted_text;
                opt_audio_stream = audio_stream;
                opt_text_stream = text_stream;
            }
            SpeculativeCommitResult::Rejected {
                rollbacks,
                tokens_generated,
            } => {
                spec_rollbacks = Some(rollbacks);
                spec_tokens_generated = Some(tokens_generated);
            }
        }
    }

    let mut llm_handle;
    let bridge_handle;
    let tts_handle;

    // Bridge -> snapshot channel carrying `(canonical_ttft, perceived_ttft, has_provider_first_token)`.
    let (ttft_tx, ttft_rx) =
        tokio::sync::oneshot::channel::<(std::time::Duration, std::time::Duration, bool)>();
    let (llm_done_tx, llm_done_rx) = tokio::sync::oneshot::channel::<(
        std::time::Duration,
        u32,
        Option<u32>,
        Option<u32>,
        Option<u32>,
    )>();
    // Notify the audio forwarding loop when the first LLM fragment is sent to TTS.
    let (first_frag_tx, first_frag_rx) = tokio::sync::oneshot::channel::<std::time::Instant>();
    // Channel to carry the full accumulated LLM text to the EOU sentinel
    let (accumulated_text_tx, mut accumulated_text_rx) = tokio::sync::oneshot::channel::<String>();
    let commit_start = utterance.committed_at.unwrap_or(process_start);
    let tts_skipped = is_accepted && opt_audio_stream.is_some();

    if is_accepted {
        // full_text is the assistant's generated response, not the user's
        // transcript. Speculative audio/text was produced before the utterance
        // id was known, so it carries a placeholder id (0); stamp the real id
        // onto every forwarded chunk below.
        if !accepted_full_text.is_empty() {
            let _ = accumulated_text_tx.send(accepted_full_text);
        }
        drop((llm_done_tx, ttft_tx));
        let _ = first_frag_tx.send(std::time::Instant::now());

        llm_handle = tokio::spawn(async {});

        if let Some((buffered_audio, mut subsequent_audio_rx)) = opt_audio_stream {
            bridge_handle = tokio::spawn(async {});
            let tts_audio_tx_clone = tts_audio_tx.clone();
            // The forwarder's clone must be the only sender. With
            // the original alive until this function returns, the forward
            // loop below could never observe `None` and every accepted
            // speculative turn would park here forever (no TurnMetrics, leaked
            // task + ledger per turn).
            drop(tts_audio_tx);
            let cancel_fwd_clone = cancel.clone();
            tts_handle = tokio::spawn(async move {
                for mut chunk in buffered_audio {
                    chunk.utterance_id = utterance_id;
                    if tts_audio_tx_clone.send(chunk).await.is_err() {
                        return;
                    }
                }
                while let Some(mut chunk) = subsequent_audio_rx.recv().await {
                    if cancel_fwd_clone.is_cancelled() {
                        break;
                    }
                    chunk.utterance_id = utterance_id;
                    if tts_audio_tx_clone.send(chunk).await.is_err() {
                        break;
                    }
                }
            });
        } else if let Some((buffered_fragments, mut subsequent_fragments_rx)) = opt_text_stream {
            let tts_frag_tx_clone = tts_frag_tx.clone();
            // Same as the audio path — the forwarder's clone must
            // be the last sender so `tts_task` sees the fragment stream end.
            drop(tts_frag_tx);
            let cancel_fwd_clone = cancel.clone();
            // The forwarder stands in for the bridge in this path; keep its
            // handle so teardown aborts it with the others.
            bridge_handle = tokio::spawn(async move {
                for frag in buffered_fragments {
                    if tts_frag_tx_clone.send(frag).await.is_err() {
                        return;
                    }
                }
                while let Some(frag) = subsequent_fragments_rx.recv().await {
                    if cancel_fwd_clone.is_cancelled() {
                        break;
                    }
                    if tts_frag_tx_clone.send(frag).await.is_err() {
                        break;
                    }
                }
            });

            let tts_event_tx = event_tx.clone();
            let tts_session_task =
                tts_session.unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(None)));
            let cancel_tts = cancel.clone();
            let error_reported = Arc::new(AtomicBool::new(false));
            let sanitize_arg = sanitize_cfg.clone();
            let hints_arg = default_tts_hints.clone();
            tts_handle = tokio::spawn(tts_task(
                tts_frag_rx,
                tts_audio_tx,
                cancel_tts,
                crate::pipeline::SynthesisContext {
                    tts: std::sync::Arc::clone(&tts),
                    tts_session: tts_session_task,
                    output_rate,
                    output_chunking,
                    utterance_id,
                    audit: audit.clone(),
                    event_tx: tts_event_tx,
                    error_reported,
                    sanitize_cfg: sanitize_arg,
                    default_hints: hints_arg,
                },
            ));
        } else {
            bridge_handle = tokio::spawn(async {});
            tts_handle = tokio::spawn(async {});
        }
    } else {
        // Spawn LLM (text chain) for this utterance.
        let llm_error_reported = std::sync::Arc::clone(&error_reported);
        let llm_event_tx = event_tx.clone();
        let utterance_source = utterance.source;
        llm_handle = tokio::spawn(async move {
            if cancel_llm.is_cancelled() {
                return;
            }
            // Agent `Say` turn: the text IS the assistant output — skip
            // the LLM chain and hand it straight to the bridge/TTS. The
            // bridge still accumulates it, so audit, EOU full_text, and
            // LlmCompleted all carry the spoken text.
            if utterance_source == UtteranceSource::AgentSay {
                let _ = frag_tx
                    .send(TextFragment::new(text).with_is_end_of_response(true))
                    .await;
                return;
            }
            let result = run_llm_chain_with_retry(
                processors2,
                text,
                frag_tx,
                cancel_llm,
                llm_max_retries,
                utterance_source == UtteranceSource::AgentGenerate,
            )
            .await;
            let Err(e) = result else { return };
            tracing::error!(error = %e, "text processing failed");
            if llm_suppress {
                return;
            }
            if !llm_error_reported.swap(true, Ordering::SeqCst) {
                let err_msg = ServerMessage::Control(ServerControl::Error {
                    code: ErrorCode::LlmRetriesExhausted,
                    message: format!("Language model failed: {e}"),
                    severity: ErrorSeverity::Error,
                    turn_id: None,
                    component: Some(ErrorComponent::Llm),
                });
                match llm_event_tx.send(err_msg).await {
                    Ok(()) => tracing::info!("pipeline error sent to client"),
                    Err(se) => {
                        tracing::warn!(error = %se, "failed to send pipeline error to client -- channel closed");
                    }
                }
            }
        });

        // Bridge: intercept LLM fragments to accumulate full output for audit,
        // then forward to TTS.
        let bridge_start = std::time::Instant::now();
        let llm_provider_name_for_bridge = llm_provider_name.clone();
        let audit_bridge = audit.clone();
        let cancel_bridge = cancel.clone();
        let bridge_pe_tx = pe_tx.clone();
        let sanitize_cfg_bridge = sanitize_cfg.clone().unwrap_or_else(|| {
            voice_pipes_sdk::SanitizeConfig::from_tts(None, tts.name(), tts.supported_inline_tags())
        });
        let sentence_chunking = tts.sentence_chunking();
        bridge_handle = tokio::spawn(async move {
            let mut accumulated = String::new();
            let llm_start = std::time::Instant::now();
            let mut ttft_tx = Some(ttft_tx);
            let mut first_frag_tx = Some(first_frag_tx);
            let mut accumulated_text_tx = Some(accumulated_text_tx);
            let mut real_token_count: Option<u32> = None;
            let mut real_input_tokens: Option<u32> = None;
            let mut real_cached_tokens: Option<u32> = None;
            loop {
                tokio::select! {
                    biased;
                    () = cancel_bridge.cancelled() => break,
                    frag = frag_rx.recv() => if let Some(f) = frag {
                        if let Some(tx) = ttft_tx.take() {
                            let perceived = bridge_start.elapsed();
                            let has_provider_first_token = f.first_token_ms.is_some();
                            let canonical = f
                                .first_token_ms
                                .map_or(perceived, |ms| std::time::Duration::from_secs_f64(ms / 1000.0));
                            let _ = tx.send((canonical, perceived, has_provider_first_token));
                            if let Some(ref tx) = bridge_pe_tx {
                                let _ = tx.send(PipelineEvent::LlmFirstToken {
                                    utterance_id,
                                    elapsed_ms: perceived.as_millis() as u64,
                                });
                            }
                            if sentence_chunking
                                && let Some(tx) = first_frag_tx.take()
                            {
                                let _ = tx.send(std::time::Instant::now());
                            }
                        }
                        if f.token_count.is_some() {
                            real_token_count = f.token_count;
                        }
                        if f.input_tokens.is_some() {
                            real_input_tokens = f.input_tokens;
                        }
                        if f.cached_tokens.is_some() {
                            real_cached_tokens = f.cached_tokens;
                        }
                        accumulated.push_str(&f.text);
                        // The response text is complete at the final
                        // fragment; hand it to the audio loop now, before
                        // the fragment reaches TTS. The LLM stream may
                        // stay open a while longer (usage parsing, history
                        // bookkeeping), and the end-of-utterance sentinel
                        // must not wait for that.
                        if f.is_end_of_response
                            && !accumulated.is_empty()
                            && let Some(tx) = accumulated_text_tx.take()
                        {
                            let _ = tx.send(accumulated.clone());
                        }
                        if !sentence_chunking
                            && f.is_end_of_response
                            && let Some(tx) = first_frag_tx.take()
                        {
                            let _ = tx.send(std::time::Instant::now());
                        }
                        if tts_frag_tx.send(f).await.is_err() {
                            break;
                        }
                    } else {
                        if !sentence_chunking
                            && !accumulated.is_empty()
                            && let Some(tx) = first_frag_tx.take()
                        {
                            let _ = tx.send(std::time::Instant::now());
                        }
                        break;
                    },
                }
            }
            let llm_generation = llm_start.elapsed();
            let token_estimate = accumulated.split_whitespace().count() as u32;
            let _ = llm_done_tx.send((
                llm_generation,
                token_estimate,
                real_token_count,
                real_input_tokens,
                real_cached_tokens,
            ));
            if let Some(ref a) = audit_bridge {
                let dual = voice_pipes_sdk::sanitize_dual_track(&accumulated, &sanitize_cfg_bridge);
                a.record(crate::audit::AuditEvent::LlmOutput {
                    utterance_id,
                    text: accumulated.clone(),
                    spoken_text: Some(dual.spoken),
                    tts_directives: dual.directives,
                    stripped_directives: dual.stripped,
                    latency: llm_generation,
                    is_partial: cancel_bridge.is_cancelled(),
                });
                if utterance_source != UtteranceSource::AgentSay {
                    let elapsed_ms = llm_generation.as_secs_f64() * 1000.0;
                    a.record(crate::audit::AuditEvent::Trace(
                        crate::audit::TraceEvent::new(
                            format!("llm:{llm_provider_name_for_bridge}"),
                            "llm_timing",
                            serde_json::json!({
                                "utterance_id": utterance_id,
                                "elapsed_ms": (elapsed_ms * 10.0).round() / 10.0,
                                "tokens": token_estimate,
                                "provider": &llm_provider_name_for_bridge,
                            }),
                        ),
                    ));
                }
            }
            // Streams that end without a flagged final fragment deliver the
            // text when the channel closes.
            if !accumulated.is_empty()
                && let Some(tx) = accumulated_text_tx.take()
            {
                let _ = tx.send(accumulated.clone());
            }
            if let Some(ref tx) = bridge_pe_tx {
                let _ = tx.send(PipelineEvent::LlmCompleted {
                    utterance_id,
                    text_len: accumulated.len(),
                    elapsed_ms: llm_generation.as_millis() as u64,
                    is_partial: cancel_bridge.is_cancelled(),
                });
            }
        });

        // Spawn TTS for this utterance.
        let tts_event_tx = event_tx.clone();
        let tts_session_task =
            tts_session.unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(None)));
        tts_handle = tokio::spawn(tts_task(
            tts_frag_rx,
            tts_audio_tx,
            cancel_tts,
            crate::pipeline::SynthesisContext {
                tts: std::sync::Arc::clone(&tts),
                tts_session: tts_session_task,
                output_rate,
                output_chunking,
                utterance_id,
                audit: audit.clone(),
                event_tx: tts_event_tx,
                error_reported,
                sanitize_cfg,
                default_hints: default_tts_hints,
            },
        ));
    }

    // Forward TTS audio to the caller's audio_tx, respecting cancellation.
    // Capture TTFA (time to first audio) on the first non-empty chunk,
    // and TTS TTFB (pipeline-internal, from first LLM fragment to first audio).
    let mut ttfa: Option<std::time::Duration> = None;
    let mut tts_ttfb: Option<std::time::Duration> = None;
    let mut tts_synthesis: Option<std::time::Duration> = None;
    // When the TTS stage's last audio reached this loop: the end of the TTS
    // span on the turn's timeline. Kept apart from `tts_synthesis`, which is
    // a duration with overlap and downstream wait taken out and so does not
    // say when the stage finished.
    let mut last_tts_audio_at: Option<std::time::Instant> = None;
    let mut first_frag_rx = Some(first_frag_rx);
    let mut first_frag_instant: Option<std::time::Instant> = None;
    let mut first_tts_audio_instant: Option<std::time::Instant> = None;
    let mut first_emit_instant: Option<std::time::Instant> = None;
    // Aggregate audio sample count + native rate so the runner can compute
    // realtime-factor and audio-duration without re-walking the pipeline.
    let mut tts_total_samples: u64 = 0;
    let mut tts_observed_rate: Option<u32> = None;
    let mut tts_observed_channels: u16 = 1;
    let mut leading_silence = super::extras::LeadingSilenceTracker::default();
    // Cold-start: snapshot before the first synthesis, swap atomically once
    // we observe a real audio chunk.  We keep a local copy so the metric we
    // report reflects "this turn was the cold one", not "the provider is
    // currently warm" (which is always the case after rep 1).
    let cold_start_was_set = tts_cold_start.load(Ordering::SeqCst);
    let mut cold_start_observed = false;

    // AudioLedger: accumulate text<->audio mapping per-fragment (provided by runner).
    let mut fragment = FragmentTally::default();

    if let Some(ref tx) = pe_tx {
        let _ = tx.send(PipelineEvent::TtsStarted { utterance_id });
    }
    // Streaming-phase throughput (`output` component) and per-processor
    // chain stats (`audio_post:<name>`).
    let mut output_throughput = crate::pipeline::OutputThroughput::default();
    let mut chain_stats = crate::pipeline::ChainStats::default();
    loop {
        tokio::select! {
            biased;
            () = cancel_fwd.cancelled() => break,
            // Receive the instant the first LLM fragment was forwarded to TTS.
            frag_instant = async {
                if let Some(ref mut rx) = first_frag_rx {
                    rx.await.ok()
                } else {
                    std::future::pending::<Option<std::time::Instant>>().await
                }
            }, if first_frag_rx.is_some() => {
                first_frag_instant = frag_instant;
                first_frag_rx = None;
            },
            chunk = tts_audio_rx.recv() => match chunk {
                Some(mut c) => {
                    if ttfa.is_none() && !c.samples.is_empty() {
                        if first_frag_instant.is_none()
                            && let Some(mut rx) = first_frag_rx.take()
                        {
                            first_frag_instant = rx.try_recv().ok();
                        }
                        let now = std::time::Instant::now();
                        first_tts_audio_instant = Some(now);
                        ttfa = Some(now.saturating_duration_since(process_start));
                        // TTS TTFB = time from first LLM fragment to first audio sample
                        // (when TTS actually ran).
                        if !tts_skipped
                            && let Some(frag_t) = first_frag_instant
                        {
                            tts_ttfb = Some(now.saturating_duration_since(frag_t));
                        }
                        if let Some(ref tx) = pe_tx {
                            let _ = tx.send(PipelineEvent::TtsFirstAudio {
                                utterance_id,
                                elapsed_ms: now.saturating_duration_since(process_start).as_millis() as u64,
                            });
                        }
                        // First real audio: consume the cold-start flag.
                        // `swap` returns the previous value; we record whether
                        // *this* call observed cold = true.
                        cold_start_observed = tts_cold_start.swap(false, Ordering::SeqCst);
                    }
                    // Track running sample total + native sample rate so we can
                    // derive audio-duration / RTF after the loop.
                    if !c.samples.is_empty() {
                        tts_total_samples += c.samples.len() as u64;
                        leading_silence.push(&c.samples, c.sample_rate, c.channels);
                        if tts_observed_rate.is_none() && c.sample_rate > 0 {
                            tts_observed_rate = Some(c.sample_rate);
                        }
                        if c.channels > 0 {
                            tts_observed_channels = c.channels;
                        }
                        if c.sample_rate > 0 {
                            output_throughput.on_source_frames(
                                c.samples.len() as u64 / u64::from(c.channels.max(1)),
                                c.sample_rate,
                            );
                        }
                    }

                    // ── AudioLedger bookkeeping ─────────────────────
                    // When a chunk carries CaptionMeta:
                    // - A 0-sample chunk matching the active `fragment_idx` is
                    //   `tts_task`'s end-of-fragment metadata update carrying
                    //   `word_timings` / `total_fragment_duration_ms`. Attach
                    //   those timings and flush the fragment once without
                    //   starting a duplicate 0-ms entry.
                    // - Otherwise it marks the start of a new fragment: flush
                    //   the previous fragment's accumulated samples and begin
                    //   the new one (skipping 0-sample captions that produced
                    //   no audio at all).
                    if let Some(ref caption) = c.caption {
                        if c.samples.is_empty()
                            && fragment.text.is_some()
                            && fragment.idx == caption.fragment_idx
                        {
                            if caption.word_timings.is_some() {
                                fragment.word_timings.clone_from(&caption.word_timings);
                            }
                            fragment.flush(&ledger);
                        } else {
                            fragment.flush(&ledger);
                            if !c.samples.is_empty() {
                                fragment.start(caption, c.sample_rate);
                            }
                        }
                    }
                    if !c.samples.is_empty() {
                        last_tts_audio_at = Some(std::time::Instant::now());
                        fragment.samples +=
                            c.samples.len() as u64 / u64::from(c.channels.max(1));
                    }

                    // Flush final fragment on end-of-utterance sentinel.
                    if c.is_end_of_utterance {
                        // Stamp total TTS synthesis duration: sentinel chunk synth_duration or active elapsed.
                        if !tts_skipped {
                            tts_synthesis = c.synth_duration.or_else(|| first_frag_instant.map(|t| t.elapsed()));
                        }
                        fragment.flush(&ledger);
                    }

                    // On the EOU sentinel, embed the full LLM text directly in
                    // the chunk so it travels through the same ordered pipeline
                    // as the audio -- no separate async task, no race possible.
                    // The client will emit a synthetic text event from this field
                    // in the same JS call-stack tick as the EOU audio event.
                    if c.is_end_of_utterance {
                        let text_result = tokio::time::timeout(
                            std::time::Duration::from_millis(500),
                            &mut accumulated_text_rx,
                        ).await;
                        if let Ok(Ok(text)) = text_result {
                            c.full_text = Some(text);
                        }
                    }

                    // Run post-TTS processors.  Failures are logged and skipped
                    // inside `run_chain` -- the chunk is never dropped.
                    if !post_processors.is_empty() {
                        post_audio::run_chain(&post_processors, &mut c, &event_tx, &mut chain_stats)
                            .await;
                    }

                    let has_audio = !c.samples.is_empty();
                    tokio::select! {
                        biased;
                        () = cancel_fwd.cancelled() => break,
                        res = audio_tx.send(c) => {
                            if res.is_err() {
                                break;
                            }
                            if has_audio {
                                output_throughput.on_emit();
                                first_emit_instant.get_or_insert_with(std::time::Instant::now);
                            }
                        }
                    }
                }
                None => break,
            },
        }
    }

    // No post-loop text dispatch needed -- full_text is embedded directly in
    // the EOU sentinel above.  If the loop exited early (cancellation), the
    // chunk was never sent so there is nothing to confirm on the client.

    // Push remaining partial fragment into ledger on cancellation.
    fragment.flush(&ledger);

    // Ensure spawned tasks finish. Give `llm_handle` a brief window to finish
    // recording partial assistant history upon cooperative cancellation before
    // force-aborting it.
    tts_handle.abort();
    if cancel.is_cancelled() {
        if tokio::time::timeout(std::time::Duration::from_millis(250), &mut llm_handle)
            .await
            .is_err()
        {
            llm_handle.abort();
            let _ = llm_handle.await;
        }
    } else {
        let _ = llm_handle.await;
    }
    // The bridge reports the LLM timing, the token counts and the `LlmOutput`
    // audit record after its loop, and the loop ends when the LLM stream
    // closes (joined above) or on cancel. Aborting it before that dropped
    // all three at random; it is aborted only if it does not finish.
    let mut bridge_handle = bridge_handle;
    if tokio::time::timeout(BRIDGE_REPORT_GRACE, &mut bridge_handle)
        .await
        .is_err()
    {
        bridge_handle.abort();
        let _ = bridge_handle.await;
    }
    let _ = tts_handle.await;
    if let Some(ref tx) = pe_tx {
        let _ = tx.send(PipelineEvent::TtsCompleted { utterance_id });
    }

    // Collect LLM generation metrics from the bridge.
    let (llm_generation, llm_token_estimate, llm_token_count, llm_input_tokens, llm_cached_tokens) =
        match llm_done_rx.await.ok() {
            Some((d, est, count, inp, cached)) => (Some(d), Some(est), count, inp, cached),
            None => (None, None, None, None, None),
        };

    // Characters actually fed to TTS (the agent's reply, from the
    // ledger), not the user's transcript: RTF-per-character and cost
    // analysis in the admin BFF are computed against this count.
    let tts_chars = u32::try_from(
        ledger
            .lock()
            .entries
            .iter()
            .map(|e| e.text.chars().count())
            .sum::<usize>(),
    )
    .ok();
    // "No audio produced" detection: only meaningful when the turn was not
    // cancelled (cancellation is the user's fault, not the TTS engine's).
    let tts_error = (tts_total_samples == 0 && !cancel.is_cancelled())
        .then(|| "tts produced no audio".to_string());
    // If we never produced audio, the cold flag was not consumed -- preserve
    // it so the next turn gets a chance to be the cold one.  Restore by
    // re-storing the snapshot we took at entry.
    if !cold_start_observed && cold_start_was_set && tts_total_samples == 0 {
        tts_cold_start.store(true, Ordering::SeqCst);
    }

    let ttft = ttft_rx.await.ok();
    let process_total = commit_start.elapsed();

    super::turn_snapshot::assemble(super::turn_snapshot::TurnMeasurements {
        utterance,
        interrupted: cancel.is_cancelled(),
        commit_start,
        process_start,
        process_total,
        llm_provider_name,
        is_accepted,
        ttft,
        llm_generation,
        llm_token_estimate,
        llm_token_count,
        llm_input_tokens,
        llm_cached_tokens,
        first_frag_instant,
        spec_rollbacks,
        spec_tokens_generated,
        spec_tokens_accepted,
        spec_efficiency,
        tts_provider_name: tts.name().to_string(),
        tts_skipped,
        cold_start_observed,
        tts_error,
        tts_total_samples,
        tts_observed_rate,
        tts_observed_channels,
        tts_synthesis,
        tts_ttfb,
        leading_silence_ms: leading_silence.leading_silence_ms(),
        tts_chars,
        first_tts_audio_instant,
        first_emit_instant,
        last_tts_audio_at,
        output_throughput,
        chain_stats,
    })
}

/// Run the LLM (text) chain with first-token-gated retry.
///
/// Mirrors [`super::tts::spawn_synthesis_task`] for text streaming:
/// each retry attempt writes into a per-attempt inner channel; we relay
/// fragments to `frag_tx` as soon as they arrive, flipping the
/// `token_seen` gate on the first one.  When the chain returns a transient
/// `Err` before any token has crossed the gate (and `max_retries > 0` and
/// the turn has not been cancelled), the call is replayed after a jittered
/// exponential backoff (from 100ms, capped at 1s), or after the wait a
/// rate limit names; a rate limit asking for more than
/// `LLM_RETRY_MAX_RATE_LIMIT_WAIT` fails the turn instead.  Once a token has
/// been forwarded any later error propagates as-is so the client never
/// sees duplicated output.
///
/// Returns `Ok(())` on chain success, the latest error on terminal
/// failure (retries exhausted or token already forwarded), or `Ok(())`
/// when cancelled mid-attempt or when the downstream `frag_tx` was
/// dropped.
#[tracing::instrument(
    name = "llm_chain",
    skip_all,
    fields(max_retries, context_mode, chars = text.len())
)]
pub(super) async fn run_llm_chain_with_retry(
    processors: Arc<Vec<Box<dyn TextProcessor>>>,
    text: String,
    frag_tx: mpsc::Sender<TextFragment>,
    cancel: CancellationToken,
    max_retries: u8,
    // Agent `Generate` turn: `text` is injected context, not user
    // input — the chain runs via `process_context_stream` so
    // history-keeping processors don't record a synthetic user turn.
    context_mode: bool,
) -> Result<(), text::TextProcessorError> {
    let mut attempts_remaining = max_retries;
    let mut token_seen = false;

    loop {
        let (inner_tx, mut inner_rx) = mpsc::channel::<TextFragment>(16);
        let processors_attempt = std::sync::Arc::clone(&processors);
        let text_attempt = text.clone();
        let cancel_attempt = cancel.clone();
        // Aborted with this task: a chain that outlived its turn would write
        // into the next turn's history.
        let chain_handle = AbortOnDropHandle::new(tokio::spawn(async move {
            if context_mode {
                text::run_chain_context_stream(
                    &processors_attempt,
                    &text_attempt,
                    inner_tx,
                    cancel_attempt,
                )
                .await
            } else {
                text::run_chain_stream(&processors_attempt, &text_attempt, inner_tx, cancel_attempt)
                    .await
            }
        }));

        // Relay fragments until the inner channel closes.
        while let Some(frag) = inner_rx.recv().await {
            token_seen = true;
            if frag_tx.send(frag).await.is_err() {
                if cancel.is_cancelled() {
                    // Let `chain_handle` finish its cooperative cancellation path
                    // (e.g. `ConversationMemoryWrapper` appending partial text to
                    // history) rather than aborting it mid-commit.
                    drop(inner_rx);
                    break;
                }
                chain_handle.abort();
                return Ok(());
            }
        }

        let chain_result = match chain_handle.await {
            Ok(r) => r,
            Err(je) if je.is_panic() => Err(text::TextProcessorError::new(
                "text-chain",
                format!("LLM task panicked: {je}"),
            )),
            Err(je) => Err(text::TextProcessorError::new("text-chain", je.to_string())),
        };

        match chain_result {
            Ok(()) => return Ok(()),
            Err(e) => {
                // Only a failure that may pass is worth another attempt; a
                // refused request or a bad configuration fails again.
                // A rate limit longer than a spoken turn can wait fails the
                // turn now rather than holding the reply.
                let waits_too_long = e
                    .retry_after()
                    .is_some_and(|wait| wait > LLM_RETRY_MAX_RATE_LIMIT_WAIT);
                if !token_seen
                    && e.is_transient()
                    && !waits_too_long
                    && attempts_remaining > 0
                    && !cancel.is_cancelled()
                {
                    let attempt = u32::from(max_retries - attempts_remaining + 1);
                    let backoff = voice_pipes_sdk::reconnect::backoff_with_jitter(
                        std::time::Duration::from_millis(LLM_RETRY_BASE_BACKOFF_MS),
                        std::time::Duration::from_millis(LLM_RETRY_MAX_BACKOFF_MS),
                        attempt,
                    );
                    // A rate limit is waited out for as long as the service
                    // asked, up to the cap above.
                    let delay = e.retry_after().map_or(backoff, |wait| wait.max(backoff));
                    tracing::warn!(
                        error = %e,
                        attempt,
                        of = max_retries,
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        "LLM call failed before any token; retrying after backoff"
                    );
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = cancel.cancelled() => return Ok(()),
                    }
                    attempts_remaining -= 1;
                    continue;
                }
                if waits_too_long && !token_seen {
                    tracing::warn!(
                        error = %e,
                        "LLM rate limit asks for a longer wait than a turn allows; the turn fails"
                    );
                }
                if token_seen && attempts_remaining > 0 {
                    tracing::warn!(
                        error = %e,
                        "LLM call failed after a token was already forwarded; retry skipped to avoid duplicated output"
                    );
                }
                return Err(e);
            }
        }
    }
}
