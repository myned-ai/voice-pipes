//! One classic session: what it owns, the loop that drives it, and how it
//! is opened and closed.
//!
//! [`ClassicSession::open`] builds the session in the order its parts
//! depend on each other, [`ClassicSession::run`] is the `select!` with one
//! `on_*` method per event source, and [`ClassicSession::close`] is the
//! teardown. The handlers themselves are written on
//! [`ClassicSessionContext`], a borrowed view of the session that
//! [`ClassicSession::split`] hands out.

use std::collections::{HashMap, VecDeque};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::agent::client_tools::{ClientToolCalls, ClientToolConfig, ClientToolIndex};
use crate::agent::{AgentEvent, AgentSessionHandle, Scheduling};
use crate::audit::StreamingAuditSink;
use crate::audit::streaming::AuditEvent;
use crate::pipeline::events::PipelineEvent;
use crate::pipeline::{self, AudioChunk, AudioLedger, TurnMetricsSnapshot, Utterance};
use crate::text::TextProcessor;
use crate::transport::serve::session_events::session_event_channel;
use crate::transport::{
    ClientControl, ClientMessage, ErrorCode, ErrorComponent, ErrorSeverity, NegotiatedConfig,
    ServerControl, ServerMessage, SessionConfig, SessionMode,
};
use crate::tts::{TtsProvider, TtsSession};

use super::context::ClassicSessionContext;
use super::tool_wait::ToolWait;
use super::utils::{TtsOnlyGate, effective_output_chunking};
use super::warmup;
use super::{IDLE_OFFER_MAX_WAIT, closing_reason};
use crate::transport::serve::setup;
use crate::transport::serve::state::TransportState;
use crate::transport::serve::turn::TurnTracker;

/// The session's id, when the handshake got that far, and the tags to file
/// the session under or why it could not run.
use crate::transport::serve::outcome::{SessionEnd, SessionError, SessionOutcome};

/// Whether the loop goes round again.
type Flow = ControlFlow<SessionEnd>;

const GO_ON: Flow = ControlFlow::Continue(());

type SharedTtsSession = Arc<tokio::sync::Mutex<Option<Box<dyn TtsSession>>>>;

/// What the handshake settled: who the client is, how to reach it, and what
/// was negotiated with it.
struct Link {
    session_id: String,
    client_config: Option<SessionConfig>,
    streaming_audit: Option<StreamingAuditSink>,
    out_tx: mpsc::Sender<ServerMessage>,
    suppress_audio: Arc<AtomicBool>,
    pump_cancel: CancellationToken,
    pump_handle: tokio::task::JoinHandle<()>,
    observations: crate::transport::adaptive::ObservationSink,
    /// Held for the life of the session, as the runner always has.
    conditions: watch::Receiver<crate::transport::NetworkConditions>,
    session_mode: SessionMode,
    client_sample_rate: u32,
    negotiated_output: Option<u32>,
    stt_name: String,
    tts_name: String,
}

impl Link {
    /// Split what the handshake produced into the link, the negotiated
    /// config setup still reads, and the inbound channel the setup drain
    /// borrows first.
    fn from_boot(
        boot: setup::BootstrappedSession,
    ) -> (Self, NegotiatedConfig, mpsc::Receiver<ClientMessage>) {
        let negotiated = boot.negotiated;
        let link = Self {
            session_id: boot.session_id,
            client_config: boot.client_config,
            streaming_audit: boot.streaming_audit,
            out_tx: boot.out_tx,
            suppress_audio: boot.suppress_audio,
            pump_cancel: boot.pump_cancel,
            pump_handle: boot.pump_handle,
            observations: boot.observations,
            conditions: boot.conditions,
            session_mode: negotiated.mode,
            client_sample_rate: negotiated.input_sample_rate,
            negotiated_output: Some(negotiated.output_sample_rate),
            stt_name: negotiated.stt_provider.clone().unwrap_or_default(),
            tts_name: negotiated.tts_provider.clone().unwrap_or_default(),
        };
        (link, negotiated, boot.in_rx)
    }

    /// Let the pump flush what was last sent, then stop it. Dropping
    /// `out_tx` first lets the pacer and the pump drain to the client;
    /// cancelling first would race that flush.
    async fn flush_and_stop(self) -> String {
        drop(self.out_tx);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.pump_handle).await;
        self.pump_cancel.cancel();
        self.session_id
    }
}

/// The session's out-of-turn entry point and what arrives through it.
///
/// `bind_session` hands the handle to every text processor so an agentic
/// backend can push speech (`Say`/`Generate`), late tool results, and rich
/// client messages. Events are applied on the session loop (single-writer
/// rule); speech events queue in `pending` while a turn is active and drain
/// once the state machine returns to Listening.
struct Agent {
    rx: mpsc::Receiver<AgentEvent>,
    /// Held so `rx` yields `None` only at teardown.
    _tx: mpsc::Sender<AgentEvent>,
    handle: AgentSessionHandle,
    pending: VecDeque<AgentEvent>,
    /// Per-session allowlist: worker-declared tools (inline + catalog
    /// files, resolved at boot) merged with `Configure.options.client_tools`
    /// (later wins on name collision). Handed to the text processors so a
    /// function-calling LLM advertises them and surfaces recognized calls
    /// as `AgentEvent::ClientToolCall` — the pipeline routes, never executes.
    client_tools: ClientToolIndex,
    client_calls: ClientToolCalls,
    /// Optional opening greeting configured under `[agent] greeting = "..."`:
    /// fired once on the first loop iteration via the canonical `agent_say`
    /// path.
    greeting: Option<String>,
}

impl Agent {
    fn bind(
        state: &TransportState,
        link: &Link,
        processors: &Arc<Vec<Box<dyn TextProcessor>>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<AgentEvent>(32);
        let handle = AgentSessionHandle::new(tx.clone()).with_session_id(&link.session_id);
        for p in processors.iter() {
            p.bind_session(handle.session_handle());
        }

        let client_tools = {
            let empty_opts = HashMap::new();
            let opts = link
                .client_config
                .as_ref()
                .map_or(&empty_opts, |c| &c.options);
            let runtime_tools = crate::agent::client_tools::parse_options_tools(opts);
            ClientToolIndex::merge([state.client_tools.as_slice(), runtime_tools.as_slice()])
        };
        if !client_tools.is_empty() {
            for p in processors.iter() {
                p.configure_client_tools(
                    client_tools
                        .configs()
                        .iter()
                        .map(ClientToolConfig::spec)
                        .collect(),
                );
            }
        }

        let greeting = state
            .config
            .agent
            .as_ref()
            .and_then(|a| a.greeting.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        Self {
            rx,
            _tx: tx,
            handle,
            pending: VecDeque::new(),
            client_tools,
            client_calls: ClientToolCalls::default(),
            greeting,
        }
    }
}

/// Idle re-engagement.
///
/// While the session sits in Listening with no active turn, a configured
/// timeout fires an "are you still there?" prompt through the agent channel
/// (full agent-turn lifecycle). The prompt counter caps per silence stretch
/// and resets when the user speaks — the knobs every surveyed platform
/// ships (Vapi/Retell/Pipecat).
struct Idle {
    timeout: Option<std::time::Duration>,
    max_prompts: u32,
    message: String,
    deadline: Option<tokio::time::Instant>,
    prompts_sent: u32,
    /// The idle offer in flight, if any; it runs off the session loop.
    offer: Option<tokio::task::JoinHandle<()>>,
    stall_logged: Arc<AtomicBool>,
}

impl Idle {
    fn from_config(state: &TransportState) -> Self {
        let agent = state.config.agent.as_ref();
        Self {
            timeout: agent
                .and_then(|a| a.idle_timeout_ms)
                .map(std::time::Duration::from_millis),
            max_prompts: agent.map_or(0, |a| a.idle_max_prompts),
            message: agent.map(|a| a.idle_message.clone()).unwrap_or_default(),
            deadline: None,
            prompts_sent: 0,
            offer: None,
            stall_logged: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// What the session keeps about its turns.
struct Turns {
    tracker: TurnTracker,
    metrics_tx: mpsc::Sender<TurnMetricsSnapshot>,
    metrics_rx: mpsc::Receiver<TurnMetricsSnapshot>,
    /// Per-utterance audio ledgers -- kept so a late `PlaybackReport` can
    /// look up the text<->audio mapping for precise history truncation.
    audio_ledgers: HashMap<u32, Arc<parking_lot::Mutex<AudioLedger>>>,
    /// TTS cold-start flag -- first successful synthesis in this session is
    /// cold. Per-session granularity matches benchmark scenario reps (each
    /// rep is a fresh session, so the first turn of each rep is the cold
    /// one).
    tts_cold_start: Arc<AtomicBool>,
    tts_only_gate: TtsOnlyGate,
    tts_session: SharedTtsSession,
    /// When the last `ClearAudio` was sent, for barge-in RTT measurement.
    barge_in_sent_at: Option<std::time::Instant>,
    spec_manager: Option<Arc<pipeline::SpeculativeSessionManager>>,
    sanitize_cfg: Option<voice_pipes_sdk::SanitizeConfig>,
    default_tts_hints: Option<voice_pipes_sdk::SynthesisHints>,
}

impl Turns {
    /// The session's turn state before any turn, with no stateful TTS
    /// session and no speculation yet; `open` sets both once they exist.
    fn new(
        state: &TransportState,
        link: &Link,
        negotiated: &NegotiatedConfig,
        tts: &dyn TtsProvider,
    ) -> Self {
        let tracker = TurnTracker::new();
        let (metrics_tx, metrics_rx) = mpsc::channel::<TurnMetricsSnapshot>(4);
        let sanitize_cfg = Some(voice_pipes_sdk::SanitizeConfig::from_tts(
            state.config.tts.as_ref(),
            &link.tts_name,
            tts.supported_inline_tags(),
        ));
        let default_tts_hints =
            (negotiated.voice.is_some() || negotiated.language.is_some()).then(|| {
                crate::tts::SynthesisHints::default()
                    .with_voice(negotiated.voice.clone())
                    .with_language(negotiated.language.clone())
            });
        Self {
            tracker,
            metrics_tx,
            metrics_rx,
            audio_ledgers: HashMap::default(),
            tts_cold_start: Arc::new(AtomicBool::new(true)),
            tts_only_gate: TtsOnlyGate::default(),
            tts_session: Arc::new(tokio::sync::Mutex::new(None)),
            barge_in_sent_at: None,
            spec_manager: None,
            sanitize_cfg,
            default_tts_hints,
        }
    }
}

/// What a turn-starting handler takes besides the context: the parts of the
/// session it reads but that are not part of [`ClassicSessionContext`].
struct LoopRefs<'a> {
    state: &'a TransportState,
    pending_agent: &'a mut VecDeque<AgentEvent>,
    cancel_watch_tx: &'a watch::Sender<CancellationToken>,
    proc_audio_tx: &'a mpsc::Sender<AudioChunk>,
    text_utt_tx: &'a mpsc::Sender<Utterance>,
    post_processors: &'a Arc<Vec<Box<dyn pipeline::AudioPostProcessor>>>,
    output_chunking: &'a Option<crate::config::OutputChunkingConfig>,
    metrics_tx: &'a mpsc::Sender<TurnMetricsSnapshot>,
    tts_cold_start: &'a Arc<AtomicBool>,
    tts_only_gate: &'a TtsOnlyGate,
    client_config: &'a Option<SessionConfig>,
}

/// One client's classic (STT → LLM → TTS) session.
pub(super) struct ClassicSession<'s> {
    state: &'s TransportState,
    link: Link,
    in_rx: mpsc::Receiver<ClientMessage>,
    agent: Agent,
    idle: Idle,
    /// The waiting phrases under a slow client tool (`[agent.tool_wait]`).
    tool_wait: ToolWait,
    audio: setup::AudioPipelineHandles,
    turns: Turns,
    session_processors: Arc<Vec<Box<dyn TextProcessor>>>,
    /// For now these are shared across sessions -- same instances run for
    /// every connection. A future revision can build per-session if any
    /// processor needs session-scoped state.
    post_processors: Arc<Vec<Box<dyn pipeline::AudioPostProcessor>>>,
    output_chunking: Option<crate::config::OutputChunkingConfig>,
    session_recorder: Option<crate::audit::SessionRecorder>,
    /// Off-path annotators get one hub task each per session; dropping
    /// them at session end closes their streams.
    annotators: pipeline::AnnotatorHubs,
    /// This session's own event channel, recorded into its capture. Not the
    /// worker-wide one: see `session_events` for what sharing it cost.
    pe_tx: broadcast::Sender<PipelineEvent>,
    pe_rx: broadcast::Receiver<PipelineEvent>,
}

/// Which provider this session mode needs and the worker does not have, as
/// the structured log field, the phrase for the client, and the remedy.
///
/// What a session needs depends on its mode, not on the engine.
/// `SessionMode::TextInVoiceOut` and `Text` take no audio input, so
/// demanding an STT of them made a text-only worker impossible to configure
/// even though the mode exists for exactly that (`setup_audio_pipeline`
/// already builds no VAD/STT chain when `accepts_audio()` is false).
///
/// TTS is still required unconditionally: the mirror case (`VoiceInTextOut`,
/// no TTS) needs the stateful-session and synthesis paths to become optional
/// too, which is a larger change than this one.
///
/// Both are `Option` (None for realtime configs), so a realtime config
/// served by a build without the `realtime` feature also lands here.
fn missing_provider(
    state: &TransportState,
    mode: SessionMode,
) -> Option<(&'static str, &'static str, &'static str)> {
    if mode.accepts_audio() && state.stt.is_none() {
        Some((
            "stt",
            "an STT provider",
            "add an [stt] block to the pipeline config, or connect with a \
             text-input mode (text, text_in_voice_out)",
        ))
    } else if state.tts.is_none() {
        Some((
            "tts",
            "a TTS provider",
            "add a [tts] block to the pipeline config",
        ))
    } else {
        None
    }
}

/// Tell the client the worker cannot serve this session mode, and end.
async fn refuse_session(
    boot: setup::BootstrappedSession,
    state: &TransportState,
    missing: Option<(&'static str, &'static str, &'static str)>,
) -> SessionOutcome {
    let (kind, phrase, remedy) = missing.unwrap_or(("tts", "a TTS provider", "add a [tts] block"));
    let (link, negotiated, _in_rx) = Link::from_boot(boot);
    warn!(
        session_id = %link.session_id,
        mode = ?negotiated.mode,
        has_stt = state.stt.is_some(),
        has_tts = state.tts.is_some(),
        missing = kind,
        "classic pipeline is missing a provider this session mode requires; \
         closing session (a realtime config needs a build with the \
         `realtime` feature)"
    );
    let _ = link
        .out_tx
        .send(ServerMessage::Control(ServerControl::Error {
            code: ErrorCode::SessionCreateFailed,
            message: format!(
                "server misconfigured: session mode \"{}\" requires {phrase}, \
                 but none is configured — {remedy}",
                negotiated.mode.as_wire_str()
            ),
            severity: ErrorSeverity::Fatal,
            turn_id: None,
            component: Some(ErrorComponent::Transport),
        }))
        .await;
    let session_id = link.flush_and_stop().await;
    SessionOutcome::failed(
        session_id,
        SessionError::MissingProvider {
            mode: negotiated.mode.as_wire_str(),
            needs: phrase,
        },
    )
}

/// Build the session's text processors.
///
/// `block_in_place`: local-model construction is long synchronous CPU work;
/// let the runtime migrate other tasks off this worker thread. (Only valid
/// on the multi-thread runtime — current-thread test runtimes call the
/// builder directly.)
fn build_processors(
    state: &TransportState,
    audit: &Option<StreamingAuditSink>,
) -> Arc<Vec<Box<dyn TextProcessor>>> {
    match tokio::runtime::Handle::current().runtime_flavor() {
        tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| setup::build_session_processors(state, audit))
        }
        _ => setup::build_session_processors(state, audit),
    }
}

/// Open the provider's stateful TTS session, if it has one. A provider that
/// fails to open one is used statelessly.
async fn open_tts_session(
    tts: &dyn TtsProvider,
    session_id: &str,
    negotiated: &NegotiatedConfig,
) -> SharedTtsSession {
    let config = crate::tts::TtsSessionConfig::new(session_id.to_string())
        .with_voice(negotiated.voice.clone())
        .with_language(negotiated.language.clone())
        .with_input_sample_rate(negotiated.input_sample_rate)
        .with_output_sample_rate(negotiated.output_sample_rate);

    match tts.open_tts_session(&config).await {
        Ok(Some(s)) => {
            info!(session_id = %session_id, "opened stateful TTS session");
            Arc::new(tokio::sync::Mutex::new(Some(s)))
        }
        Ok(None) => Arc::new(tokio::sync::Mutex::new(None)),
        Err(e) => {
            warn!(session_id = %session_id, error = %e, "failed to open stateful TTS session; falling back to stateless");
            Arc::new(tokio::sync::Mutex::new(None))
        }
    }
}

/// Warm the STT, the TTS and the text processors in parallel, in the
/// background, so the cold-start cost (TLS handshake, provider-side model
/// load) is not paid on the user's first turn. The orchestration loop
/// starts at once and races against the first audio frame; what each
/// warm-up took goes to the capture (see `warmup`). A provider with
/// nothing to warm has a no-op `warm_up` and costs nothing.
fn spawn_warm_ups(
    link: &Link,
    stt_root: Option<&Arc<dyn crate::stt::SttProvider>>,
    tts_root: &Arc<dyn TtsProvider>,
    processors: &Arc<Vec<Box<dyn TextProcessor>>>,
) {
    let warm = warmup::Reporter {
        session_id: link.session_id.clone(),
        out_tx: link.out_tx.clone(),
        audit: link.streaming_audit.clone(),
    };

    // Skipped entirely for text-input modes, which have no STT to warm.
    if let Some(stt_root) = stt_root {
        // A provider whose warm-up is per process was warmed by the worker
        // at start and must not be warmed here, where it would hold an
        // inference set against the caller's first utterance.
        if stt_root.warm_up_scope() == crate::stt::WarmUpScope::PerProcess {
            warm.already_warm(&warmup::Stage::STT, &link.stt_name);
        } else {
            let (stt, name, warm) = (Arc::clone(stt_root), link.stt_name.clone(), warm.clone());
            tokio::spawn(async move {
                let started = std::time::Instant::now();
                let result = stt.warm_up().await;
                warm.finished(
                    &warmup::Stage::STT,
                    &name,
                    started,
                    result,
                    stt.as_component(),
                )
                .await;
            });
        }
    }
    {
        let (tts, name, warm) = (Arc::clone(tts_root), link.tts_name.clone(), warm.clone());
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            let result = tts.warm_up().await;
            warm.finished(
                &warmup::Stage::TTS,
                &name,
                started,
                result,
                tts.as_component(),
            )
            .await;
        })
    };
    {
        // One after another: a chain's processors often share a backend.
        let processors = Arc::clone(processors);
        tokio::spawn(async move {
            for processor in processors.iter() {
                let started = std::time::Instant::now();
                let result = processor.warm_up().await;
                warm.finished(
                    &warmup::Stage::LLM,
                    processor.name(),
                    started,
                    result,
                    processor.as_component(),
                )
                .await;
            }
        })
    };
}

/// The speculative-execution manager, when speculation is enabled in the
/// configuration, with the recogniser's partials routed to it and its first
/// turn started.
async fn start_speculation(
    state: &TransportState,
    processors: &Arc<Vec<Box<dyn TextProcessor>>>,
    tts: &Arc<dyn TtsProvider>,
    spec_rx: Option<mpsc::Receiver<Utterance>>,
) -> Option<Arc<pipeline::SpeculativeSessionManager>> {
    let spec_manager = state.config.speculative.enabled.then(|| {
        let manager = Arc::new(pipeline::SpeculativeSessionManager::new(
            Arc::clone(processors),
            Arc::clone(tts),
            state.config.speculative.clone(),
        ));

        if let Some(mut rx) = spec_rx {
            let mgr = Arc::clone(&manager);
            tokio::spawn(async move {
                while let Some(utt) = rx.recv().await {
                    mgr.handle_partial(&utt.text).await;
                }
            });
        }
        manager
    });

    if let Some(ref manager) = spec_manager {
        manager.start_turn().await;
    }
    spec_manager
}

/// Sleep until `deadline`, or for ever when there is none.
async fn sleep_until_or_never(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

impl<'s> ClassicSession<'s> {
    /// Build the session from a finished handshake.
    ///
    /// The order is the order of dependence, and of what the client sees:
    /// the setup drain runs from before the slow construction until just
    /// before `Listening` is announced, and the warm-ups start after it.
    pub(super) async fn open(
        boot: setup::BootstrappedSession,
        state: &'s TransportState,
    ) -> Result<Self, SessionOutcome> {
        let stt_root = state.stt.as_ref().map(Arc::clone);
        let tts_root = match (
            missing_provider(state, boot.negotiated.mode),
            state.tts.as_ref(),
        ) {
            (None, Some(tts)) => Arc::clone(tts),
            (missing, _) => return Err(refuse_session(boot, state, missing).await),
        };
        let (link, negotiated, in_rx) = Link::from_boot(boot);

        // Tell the client when the tier moves. Ends with the session.
        crate::transport::adaptive::spawn_quality_reporter(
            link.conditions.clone(),
            link.out_tx.clone(),
        );
        let output_chunking = effective_output_chunking(&state.config, &link.client_config);

        // ── Keep the inbound channel flowing during heavy setup ──
        // Per-session component construction below (local LLM weights, VAD
        // and turn-detector models) can take tens of seconds. The WS read
        // pump forwards frames into a bounded channel; if nothing drains it
        // while the client already streams mic audio, the pump blocks on the
        // full channel and stops reading the socket — the client's pong
        // frames go unread and the heartbeat watchdog closes the connection
        // (`missed_pongs`) before setup ever finishes. Drain and discard
        // pre-session *audio* (loss-tolerant; the pipeline isn't listening
        // yet), answer app-level pings, and HOLD everything else for replay:
        // `session_ready` has already gone out, so a client that sends a
        // typed message or a `tts_only_synthesize` right after it (the
        // benchmark runner does; so does any script) must not lose it to the
        // setup window — that showed up as a worker "not listening at all"
        // and a benchmark that timed out after 10 minutes on its first entry.
        // A closed transport surfaces as `None` from the returned receiver,
        // which the loop's own recv-arm handles.
        let session_recorder = setup::setup_session_recorder(state, &link.session_id);
        let drain = setup::SetupDrain::spawn(
            in_rx,
            link.out_tx.clone(),
            link.session_id.clone(),
            session_recorder
                .clone()
                .map(|r| (r, negotiated.input_sample_rate)),
        );

        let session_processors = build_processors(state, &link.streaming_audit);
        let agent = Agent::bind(state, &link, &session_processors);
        let idle = Idle::from_config(state);
        let tool_wait = ToolWait::from_config(
            state
                .config
                .agent
                .as_ref()
                .and_then(|a| a.tool_wait.as_ref()),
        );
        let post_processors = Arc::clone(&state.audio_post_processors);
        let annotators = pipeline::AnnotatorHubs::spawn(
            &state.annotators,
            &link.session_id,
            link.out_tx.clone(),
            negotiated.output_sample_rate,
        );

        // ── Audio pipeline (VAD -> barge-in -> STT) ──────────────
        // A turn detector that cannot be built (a model file gone missing
        // since validation) ends the session rather than running it with
        // different turn semantics. The event channel is made before the
        // pipeline, which announces dropped utterances on it.
        let pe_tx = session_event_channel(link.streaming_audit.as_ref(), &state.pipeline_event_tx);
        let pe_rx = pe_tx.subscribe();
        let mut audio = match setup::setup_audio_pipeline(
            state,
            &negotiated,
            &link.session_id,
            &link.streaming_audit,
            &pe_tx,
        ) {
            Ok(ap) => ap,
            Err(e) => {
                return SessionOutcome::fail(link.session_id, SessionError::Setup(e));
            }
        };

        let mut turns = Turns::new(state, &link, &negotiated, tts_root.as_ref());
        turns.tts_session =
            open_tts_session(tts_root.as_ref(), &link.session_id, &negotiated).await;

        // Reclaim the inbound receiver before saying `Listening`. Until this
        // point a drain task has been discarding the client's audio (and
        // holding its other frames, which come back first here); a client
        // told it is being listened to while that task still ran lost
        // whatever it said in between, which for a short utterance is all
        // of it.
        let in_rx = match drain.finish().await {
            Ok(rx) => rx,
            Err(join_err) => {
                warn!(
                    session_id = %link.session_id,
                    error = %join_err,
                    "setup drain task panicked; closing session"
                );
                let session_id = link.flush_and_stop().await;
                return SessionOutcome::fail(
                    session_id,
                    SessionError::SetupDrainPanicked(join_err.to_string()),
                );
            }
        };

        // Announce the initial `Listening` state right after `SessionReady`
        // and before spawning background warm-up tasks, so startup ordering
        // is deterministic and mirrors the realtime runner.
        let _ = link
            .out_tx
            .send(ServerMessage::Control(ServerControl::StateChanged {
                state: crate::transport::PipelineState::Listening,
            }))
            .await;
        spawn_warm_ups(&link, stt_root.as_ref(), &tts_root, &session_processors);
        turns.spec_manager =
            start_speculation(state, &session_processors, &tts_root, audio.spec_rx.take()).await;

        Ok(Self {
            state,
            link,
            in_rx,
            agent,
            idle,
            tool_wait,
            audio,
            turns,
            session_processors,
            post_processors,
            output_chunking,
            session_recorder,
            annotators,
            pe_tx,
            pe_rx,
        })
    }

    /// The borrowed view the handlers are written on, and the rest of what
    /// a handler may need alongside it.
    fn split(&mut self) -> (ClassicSessionContext<'_>, LoopRefs<'_>) {
        let ctx = ClassicSessionContext {
            session_id: &self.link.session_id,
            tracker: &mut self.turns.tracker,
            suppress_audio: &self.link.suppress_audio,
            out_tx: &self.link.out_tx,
            annotators: &self.annotators,
            turn_detector: self.audio.turn_detector.as_ref(),
            session_recorder: self.session_recorder.as_ref(),
            audio_tx: &self.audio.audio_tx,
            metrics_rx: &mut self.turns.metrics_rx,
            proc_audio_rx: &mut self.audio.proc_audio_rx,
            turn_state: &self.audio.turn_state,
            session_processors: &self.session_processors,
            streaming_audit: &self.link.streaming_audit,
            pe_tx: &self.pe_tx,
            stt_name: &self.link.stt_name,
            tts_name: &self.link.tts_name,
            client_sample_rate: self.link.client_sample_rate,
            negotiated_output: self.link.negotiated_output,
            audio_ledgers: &mut self.turns.audio_ledgers,
            barge_in_sent_at: &mut self.turns.barge_in_sent_at,
            tts_session: &self.turns.tts_session,
            spec_manager: &self.turns.spec_manager,
            sanitize_cfg: &self.turns.sanitize_cfg,
            default_tts_hints: &self.turns.default_tts_hints,
            observations: self.link.observations.clone(),
            client_tools: &self.agent.client_tools,
            client_calls: &mut self.agent.client_calls,
            tool_wait_phrases: self.tool_wait.phrases_sent(),
        };
        let refs = LoopRefs {
            state: self.state,
            pending_agent: &mut self.agent.pending,
            cancel_watch_tx: &self.audio.cancel_watch_tx,
            proc_audio_tx: &self.audio.proc_audio_tx,
            text_utt_tx: &self.audio.text_utt_tx,
            post_processors: &self.post_processors,
            output_chunking: &self.output_chunking,
            metrics_tx: &self.turns.metrics_tx,
            tts_cold_start: &self.turns.tts_cold_start,
            tts_only_gate: &self.turns.tts_only_gate,
            client_config: &self.link.client_config,
        };
        (ctx, refs)
    }

    fn ctx(&mut self) -> ClassicSessionContext<'_> {
        self.split().0
    }

    /// The orchestration loop: one arm per event source, in priority order.
    #[tracing::instrument(
        name = "session",
        skip_all,
        fields(session_id = %self.link.session_id, kind = "classic")
    )]
    pub(super) async fn run(&mut self) -> SessionEnd {
        loop {
            self.arm_idle();
            let idle_deadline = self.idle.deadline;
            let tool_wait_deadline = self.tool_wait.deadline;
            let cancel_fut = async {
                if let Some(ref cancel) = self.turns.tracker.current_cancel {
                    cancel.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            let flow = tokio::select! {
                biased;

                () = self.state.shutdown.cancelled() => self.on_shutdown(),
                () = std::future::ready(()), if self.agent.greeting.is_some() => {
                    self.on_greeting().await
                }
                () = cancel_fut, if self.turns.tracker.current_cancel.is_some() => {
                    self.on_barge_in().await
                }
                msg = self.in_rx.recv() => self.on_client_message(msg).await,
                utt = self.audio.utt_rx.recv() => self.on_utterance(utt).await,
                ev = self.pe_rx.recv() => self.on_pipeline_event(ev).await,
                chunk = self.audio.proc_audio_rx.recv() => self.on_audio_output(chunk).await,
                ev = self.agent.rx.recv() => self.on_agent_event(ev).await,
                () = std::future::ready(()), if self.queued_speech_can_start() => {
                    self.on_queued_speech().await
                }
                () = sleep_until_or_never(tool_wait_deadline) => self.on_tool_wait_deadline().await,
                () = sleep_until_or_never(idle_deadline) => self.on_idle_deadline(),
            };
            if let ControlFlow::Break(end) = flow {
                return end;
            }
        }
    }

    /// Arm/disarm the idle countdown from the current turn state each
    /// iteration: armed only while Listening with no active turn and
    /// prompts remaining; anything else clears it. The `user_speaking`
    /// probe covers speech the VAD has confirmed but that hasn't committed
    /// as a turn yet (endpointing still counting down) — without it the
    /// prompt can fire mid-sentence.
    fn arm_idle(&mut self) {
        let session_idle = self.turns.tracker.current_cancel.is_none()
            && pipeline::get_turn_state(&self.audio.turn_state) == pipeline::TurnState::Listening
            && !self.audio.user_speaking.load(Ordering::Acquire);
        // A client tool call in flight is a wait of ours, not the caller's:
        // the waiting phrases speak for it, and the idle prompt holds off.
        let waiting = self.agent.client_calls.in_flight();
        self.tool_wait
            .arm(tokio::time::Instant::now(), waiting, session_idle);
        if self.idle.timeout.is_none() {
            return;
        }
        if session_idle && !waiting && self.idle.prompts_sent < self.idle.max_prompts {
            if self.idle.deadline.is_none() {
                self.idle.deadline = self.idle.timeout.map(|d| tokio::time::Instant::now() + d);
            }
        } else {
            self.idle.deadline = None;
        }
    }

    /// Hand an agent event to the handler with the session's turn plumbing.
    async fn agent_event(&mut self, event: AgentEvent) {
        let (mut ctx, refs) = self.split();
        ctx.handle_agent_event(
            event,
            refs.pending_agent,
            refs.cancel_watch_tx,
            refs.proc_audio_tx,
            refs.post_processors,
            refs.output_chunking,
            refs.metrics_tx,
            refs.tts_cold_start,
            refs.state,
        )
        .await;
    }

    // ── Worker shutting down ────────────────────────────────
    fn on_shutdown(&self) -> Flow {
        info!(session_id = %self.link.session_id, "worker shutting down; ending the session");
        ControlFlow::Break(SessionEnd::WorkerShutdown)
    }

    // ── Configured opening greeting (`[agent] greeting`) ────
    async fn on_greeting(&mut self) -> Flow {
        if let Some(text) = self.agent.greeting.take() {
            self.agent_event(AgentEvent::Say {
                text,
                scheduling: Scheduling::WhenIdle,
            })
            .await;
        }
        GO_ON
    }

    // ── Server-side barge-in / Interruption ─────────────────
    async fn on_barge_in(&mut self) -> Flow {
        self.ctx().handle_server_barge_in().await;
        GO_ON
    }

    // ── Inbound from transport ──────────────────────────────
    async fn on_client_message(&mut self, msg: Option<ClientMessage>) -> Flow {
        let session_mode = self.link.session_mode;
        match msg {
            Some(ClientMessage::Audio(chunk)) => {
                if !self.ctx().handle_audio(chunk, session_mode).await {
                    return ControlFlow::Break(SessionEnd::PipelineClosed);
                }
            }
            Some(ClientMessage::Control(control)) => self.on_client_control(control).await,
            Some(ClientMessage::Message(pipeline_msg)) => {
                let (mut ctx, refs) = self.split();
                if !ctx
                    .handle_pipeline_message(pipeline_msg, refs.text_utt_tx)
                    .await
                {
                    return ControlFlow::Break(SessionEnd::PipelineClosed);
                }
            }
            None => {
                debug!(session_id = %self.link.session_id, "transport closed");
                return ControlFlow::Break(SessionEnd::ClientClosed);
            }
        }
        GO_ON
    }

    async fn on_client_control(&mut self, control: ClientControl) {
        match control {
            ClientControl::Cancel => self.ctx().handle_cancel().await,
            ClientControl::Ping { timestamp_ms } => self.ctx().handle_ping(timestamp_ms).await,
            ClientControl::PlaybackComplete { utterance_id } => {
                self.ctx().handle_playback_complete(utterance_id).await;
            }
            ClientControl::PlaybackReport {
                utterance_id,
                last_played_offset_ms,
                last_played_text,
            } => {
                self.ctx()
                    .handle_playback_report(utterance_id, last_played_offset_ms, last_played_text)
                    .await;
            }
            ClientControl::TimingReport {
                utterance_id,
                event,
                client_timestamp_ms,
                ..
            } => {
                self.ctx()
                    .handle_timing_report(utterance_id, event, client_timestamp_ms);
            }
            ClientControl::Configure(cfg) => self.ctx().handle_configure(cfg),
            ClientControl::Resume { .. } => {}
            ClientControl::InjectAudio {
                source,
                scenario_id,
                experiment_id,
                speed,
            } => {
                self.ctx()
                    .handle_inject_audio(source, scenario_id, experiment_id, speed);
            }
            ClientControl::CommitInput => {
                debug!(session_id = %self.link.session_id, "client commit_input received");
                let eou = AudioChunk::sentinel(self.link.client_sample_rate);
                let session_mode = self.link.session_mode;
                self.ctx().handle_audio(eou, session_mode).await;
            }
            ClientControl::ClearInput => {
                debug!(session_id = %self.link.session_id, "client clear_input received");
                self.audio.user_speaking.store(false, Ordering::Release);
            }
            other => self.on_client_report_or_request(other).await,
        }
    }

    /// The controls that carry a payload to unpack: playback and link
    /// reports, tool results, direct synthesis and `say`.
    async fn on_client_report_or_request(&mut self, control: ClientControl) {
        match control {
            ClientControl::PlaybackQuality {
                utterance_id,
                underrun_count,
                total_silence_ms,
                audio_ms,
                heard_ms,
                wall_ms,
                gaps,
                arrival_wall_ms,
                interrupted,
                annotation_late_count,
                annotation_late_ms_max,
            } => {
                let health = crate::api::types::PlaybackHealth {
                    underrun_count,
                    total_silence_ms,
                    audio_ms,
                    heard_ms,
                    wall_ms,
                    gaps,
                    arrival_wall_ms,
                    interrupted,
                    annotation_late_count,
                    annotation_late_ms_max,
                };
                self.ctx().handle_playback_quality(utterance_id, health);
            }
            ClientControl::NetReport {
                playback_buffer_ms,
                underruns,
                audio_received_ms,
                wall_ms,
                uplink_backlog_bytes,
            } => {
                // S3: the in-flight view. `PlaybackQuality` says the
                // same thing more accurately but only once the turn is
                // over, which is too late to act on during a long one.
                let arrival_rtf = (audio_received_ms > 0 && wall_ms > 0)
                    .then(|| wall_ms as f32 / audio_received_ms as f32);
                self.link
                    .observations
                    .observe(crate::transport::adaptive::Observation {
                        arrival_rtf,
                        underruns: Some(underruns),
                        uplink_backlog_bytes: Some(uplink_backlog_bytes),
                        ..Default::default()
                    });
                let _ = playback_buffer_ms; // reported for diagnostics
            }
            ClientControl::ClientToolResult {
                call_id,
                phase,
                result,
                speak,
            } => {
                // A resolved Completed/Failed becomes a Generate
                // event: Silent = context-only injection into the
                // LLM history, WhenIdle (opt-in speak) = a spoken
                // confirmation turn through the standard
                // agent-turn lifecycle.
                let resolved =
                    self.ctx()
                        .resolve_client_tool_result(&call_id, phase, result.as_ref(), speak);
                if let Some(ev) = resolved {
                    self.agent_event(ev).await;
                }
            }
            ClientControl::TtsOnlySynthesize {
                id,
                text,
                language,
                voice,
            } => {
                let (mut ctx, refs) = self.split();
                ctx.handle_tts_only_synthesize(
                    id,
                    text,
                    language,
                    voice,
                    refs.tts_cold_start,
                    refs.tts_only_gate,
                    refs.state,
                );
            }
            ClientControl::Say { text, interrupt } => self.on_client_say(text, interrupt).await,
            // Matched in `on_client_control`; named here so that a control
            // added to the protocol cannot be ignored by omission.
            ClientControl::Cancel
            | ClientControl::Ping { .. }
            | ClientControl::PlaybackComplete { .. }
            | ClientControl::PlaybackReport { .. }
            | ClientControl::TimingReport { .. }
            | ClientControl::Configure(_)
            | ClientControl::Resume { .. }
            | ClientControl::InjectAudio { .. }
            | ClientControl::CommitInput
            | ClientControl::ClearInput => {}
        }
    }

    async fn on_client_say(&mut self, text: String, interrupt: bool) {
        if text.trim().is_empty() {
            debug!(session_id = %self.link.session_id, "ignoring empty client say control");
            return;
        }
        let scheduling = if interrupt {
            Scheduling::Interrupt
        } else {
            Scheduling::WhenIdle
        };
        self.agent_event(AgentEvent::Say { text, scheduling }).await;
    }

    // ── New utterance from STT ──────────────────────────────
    async fn on_utterance(&mut self, utterance: Option<Utterance>) -> Flow {
        let Some(utterance) = utterance else {
            return ControlFlow::Break(SessionEnd::PipelineClosed);
        };
        // User activity: a fresh silence stretch gets a fresh idle-prompt
        // budget.
        if !utterance.source.is_agent() {
            self.idle.prompts_sent = 0;
        }
        let (mut ctx, refs) = self.split();
        ctx.handle_utterance(
            utterance,
            refs.cancel_watch_tx,
            refs.proc_audio_tx,
            refs.post_processors,
            refs.output_chunking,
            refs.metrics_tx,
            refs.tts_cold_start,
            refs.state,
        )
        .await;
        GO_ON
    }

    // ── Speech that made no turn ────────────────────────────
    // The STT stage announces it on the session's event channel; the client
    // is told, since from its side speech ended and nothing followed. Every
    // other event is the runner's own. Falling behind is harmless, and the
    // channel cannot close while the runner holds a sender.
    async fn on_pipeline_event(
        &mut self,
        event: Result<PipelineEvent, broadcast::error::RecvError>,
    ) -> Flow {
        if let Ok(PipelineEvent::UtteranceDropped {
            utterance_id,
            reason,
            audio_ms,
            ..
        }) = event
        {
            let _ = self
                .link
                .out_tx
                .send(ServerMessage::Control(ServerControl::UtteranceDropped {
                    utterance_id,
                    reason: reason.as_str().to_string(),
                    audio_ms,
                }))
                .await;
            let (mut ctx, refs) = self.split();
            ctx.answer_unheard_question(refs.text_utt_tx).await;
        }
        GO_ON
    }

    // ── Pipeline audio output (TTS -> client) ───────────────
    async fn on_audio_output(&mut self, chunk: Option<AudioChunk>) -> Flow {
        let Some(chunk) = chunk else {
            return ControlFlow::Break(SessionEnd::PipelineClosed);
        };
        let (mut ctx, refs) = self.split();
        ctx.handle_audio_output(chunk, refs.client_config, refs.state)
            .await;
        GO_ON
    }

    // ── Agent events (agentic system via AgentSessionHandle) ──
    async fn on_agent_event(&mut self, event: Option<AgentEvent>) -> Flow {
        // The session holds a sender, so None only at teardown.
        let Some(event) = event else {
            debug!(session_id = %self.link.session_id, "agent channel closed");
            return ControlFlow::Break(SessionEnd::PipelineClosed);
        };
        self.agent_event(event).await;
        GO_ON
    }

    /// Whether a queued `WhenIdle` event can be spoken now: one is waiting
    /// and the state machine is back in Listening with no active turn.
    /// Handling a speech event immediately opens a turn (Processing), so
    /// this goes false and the queue drains one per idle period — no busy
    /// spin.
    fn queued_speech_can_start(&self) -> bool {
        !self.agent.pending.is_empty()
            && self.turns.tracker.current_cancel.is_none()
            && pipeline::get_turn_state(&self.audio.turn_state) == pipeline::TurnState::Listening
    }

    // ── Drain queued agent speech once idle ─────────────────
    async fn on_queued_speech(&mut self) -> Flow {
        if let Some(event) = self.agent.pending.pop_front() {
            self.agent_event(event).await;
        }
        GO_ON
    }

    // ── Idle re-engagement countdown ────────────────────────
    // The deadline is absolute, so re-creating the sleep future each loop
    // iteration is fine.
    fn on_idle_deadline(&mut self) -> Flow {
        self.idle.deadline = None;
        if self.idle.prompts_sent >= self.idle.max_prompts {
            return GO_ON;
        }
        self.idle.prompts_sent += 1;
        info!(
            session_id = %self.link.session_id,
            prompt_number = self.idle.prompts_sent,
            of = self.idle.max_prompts,
            "idle re-engagement prompt"
        );
        // Bound agents get first refusal (they phrase the re-engagement
        // themselves — Retell's reminder_required precedent); the static
        // message is the no-agent fallback. An agent may never answer, so
        // the offer runs on its own task, bounded by the idle interval (at
        // most a few seconds), and the loop keeps carrying audio and
        // barge-ins meanwhile.
        let idle_ms = self.idle.timeout.map_or(0, |d| d.as_millis() as u64);
        let within = self
            .idle
            .timeout
            .unwrap_or(IDLE_OFFER_MAX_WAIT)
            .min(IDLE_OFFER_MAX_WAIT);
        if let Some(previous) = self.idle.offer.take() {
            previous.abort();
        }
        self.idle.offer = Some(self.agent.handle.spawn_idle_offer(
            idle_ms,
            self.idle.prompts_sent,
            within,
            self.idle.message.clone(),
            Arc::clone(&self.idle.stall_logged),
        ));
        GO_ON
    }

    /// The waiting countdown ran out: say the next phrase as an
    /// agent-initiated turn, and record which call it covered and how
    /// long the caller had waited by then.
    async fn on_tool_wait_deadline(&mut self) -> Flow {
        let Some(phrase) = self.tool_wait.fire(tokio::time::Instant::now()) else {
            return GO_ON;
        };
        let calls: Vec<serde_json::Value> = self
            .agent
            .client_calls
            .in_flight_calls()
            .map(|(call_id, meta)| serde_json::json!({ "call_id": call_id, "name": meta.name }))
            .collect();
        info!(
            session_id = %self.link.session_id,
            phrase_index = phrase.index,
            waited_ms = phrase.waited.as_millis() as u64,
            calls = calls.len(),
            "tool wait phrase"
        );
        if let Some(sink) = &self.link.streaming_audit {
            sink.record(AuditEvent::Trace(crate::audit::TraceEvent::new(
                "client_tools",
                "tool_wait_phrase",
                serde_json::json!({
                    "calls": calls,
                    "phrase_index": phrase.index,
                    "text": phrase.text,
                    "waited_ms": phrase.waited.as_millis() as u64,
                    "silence_ms": phrase.silence.as_millis() as u64,
                }),
            )));
        }
        self.agent_event(AgentEvent::Say {
            text: phrase.text,
            scheduling: Scheduling::WhenIdle,
        })
        .await;
        GO_ON
    }

    /// End the session: record a turn cut short, tell the client the
    /// totals and that the session is closing, and wait for what must be
    /// complete when the session is.
    pub(super) async fn close(mut self, end: SessionEnd) -> SessionOutcome {
        // If a turn was in-flight, write a terminated summary so the UI
        // can distinguish it from completed turns.
        if self.turns.tracker.utterance_start.is_some()
            && let Some(sink) = &self.link.streaming_audit
        {
            sink.record(AuditEvent::UtteranceDone {
                utterance_id: self.turns.tracker.current_utterance_id,
                interrupted: false,
                terminated: true,
                stt_provider: self.link.stt_name.clone(),
                tts_provider: self.link.tts_name.clone(),
            });
        }
        if let Some(cancel) = self.turns.tracker.current_cancel.take() {
            cancel.cancel();
        }
        if let Some(offer) = self.idle.offer.take() {
            offer.abort();
        }

        // Notify the client of the aggregate session metrics, then signal
        // closure. Best-effort: if the transport is already gone these
        // sends are dropped silently.
        let _ = self
            .link
            .out_tx
            .send(ServerMessage::Control(
                self.turns.tracker.session_aggregator.build_summary(),
            ))
            .await;
        let _ = self
            .link
            .out_tx
            .send(ServerMessage::Control(ServerControl::Closing {
                reason: closing_reason(self.state).to_string(),
            }))
            .await;

        let stt_handle = self.audio.stt_handle.take();
        stt_handle.as_ref().inspect(|h| h.abort());
        // Give the pump a bounded window to write the summary and
        // `Closing` (it exits by itself after `Closing`, see `session_pump`)
        // before cancelling — cancelling first raced the flush and the
        // client usually saw a bare socket close on server-initiated
        // endings.
        let pump_handle = &mut self.link.pump_handle;
        if tokio::time::timeout(std::time::Duration::from_secs(2), &mut *pump_handle)
            .await
            .is_err()
        {
            self.link.pump_cancel.cancel();
            pump_handle.abort();
            let _ = pump_handle.await;
        }
        if let Some(h) = stt_handle {
            let _ = h.await;
        }

        // Close stateful TTS session cleanly if opened
        if let Some(s) = self.turns.tts_session.lock().await.take() {
            let _ = s.close().await;
        }

        // Write the continuous recording. Waited on rather than left to the
        // writer task: the session directory is complete when the session
        // ends, and a tool reading it should not race the last file into
        // place.
        if let Some(recorder) = self.session_recorder.take() {
            recorder.finish().await;
        }

        let tags = self
            .link
            .client_config
            .take()
            .map(|c| c.tags)
            .unwrap_or_default();
        SessionOutcome::ended(self.link.session_id.clone(), end, tags)
    }
}
