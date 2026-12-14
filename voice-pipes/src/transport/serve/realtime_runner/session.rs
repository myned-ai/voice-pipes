//! One speech-to-speech session: what it owns, the loop that drives it, and
//! how it is opened and closed.
//!
//! [`RealtimeSession::open`] connects the provider and builds the session,
//! [`RealtimeSession::run`] is the `select!` with one `on_*` method per
//! event source, and [`RealtimeSession::close`] is the teardown. The
//! handlers themselves are written on [`RealtimeSessionContext`], a
//! borrowed view of the session that [`RealtimeSession::split`] hands out.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::agent::client_tools::{ClientToolCalls, ClientToolIndex};
use crate::agent::{AgentEvent, AgentSessionHandle, Scheduling};
use crate::audit::StreamingAuditSink;
use crate::config::RealtimeProviderConfig;
use crate::pipeline::events::PipelineEvent;
use crate::pipeline::metrics::TurnMetricsSnapshot;
use crate::realtime::{
    Modalities, RealtimeClient, RealtimeEvent, RealtimeProtocol,
    SessionConfig as RealtimeSessionConfig, ToolRegistry, TurnDetection, build_tool_registry,
};
use crate::transport::serve::client_overrides;
use crate::transport::serve::session_events::session_event_channel;
use crate::transport::serve::setup;
use crate::transport::serve::state::TransportState;
use crate::transport::{
    ClientControl, ClientMessage, ErrorCode, ErrorSeverity, PipelineState, ServerControl,
    ServerMessage, SessionConfig,
};

use super::context::RealtimeSessionContext;
use super::endpoint_observer::EndpointObserver;
use super::turn::{
    self, PendingInterruption, PlaybackTail, RealtimeTurn, ResponseTracker, Resumption,
    SuppressGate, TerminalVerdict, WithdrawnCalls,
};

/// The session's id, when the handshake got that far, and the tags to file
/// the session under or why it ended in error.
use crate::transport::serve::outcome::{SessionEnd, SessionError, SessionOutcome};

type Options = HashMap<String, serde_json::Value>;
type PersistTurn = Box<dyn Fn(TurnMetricsSnapshot, Option<String>) + Send + Sync>;
type PlaybackHealthSlot = Arc<parking_lot::Mutex<Option<crate::api::types::PlaybackHealth>>>;
type Client = RealtimeClient<Box<dyn RealtimeProtocol>>;

/// What the loop does after an arm has run.
enum Step {
    /// Run the check that follows every event, then go round again.
    Settle,
    /// Go round again without that check.
    Again,
    /// Leave the loop, for this reason.
    End(SessionEnd),
}

/// Closes spaced closer than this window count as one escalating streak
/// (see [`RealtimeSession::on_provider_closed`]); reconnects stop at
/// `MAX_RAPID_PROVIDER_CLOSES`. Sized comfortably above the 1 s reconnect
/// back-off + connect time so a dying-on-arrival connection always lands
/// inside the window.
const RAPID_CLOSE_WINDOW: std::time::Duration = std::time::Duration::from_secs(15);

/// What the handshake settled: who the client is and how to reach it.
struct Link {
    session_id: String,
    client_config: Option<SessionConfig>,
    streaming_audit: Option<StreamingAuditSink>,
    out_tx: mpsc::Sender<ServerMessage>,
    /// The pump polls the raw flag; the runner drives it through the gate
    /// so suppression is always tied to a `ClearAudio` the client will
    /// answer.
    suppress_audio: SuppressGate,
    pump_cancel: CancellationToken,
    pump_handle: tokio::task::JoinHandle<()>,
    observations: crate::transport::adaptive::ObservationSink,
    /// Held for the life of the session, as the runner always has.
    conditions: watch::Receiver<crate::transport::NetworkConditions>,
    client_sample_rate: u32,
    output_sample_rate: u32,
}

impl Link {
    fn from_boot(boot: setup::BootstrappedSession) -> (Self, mpsc::Receiver<ClientMessage>) {
        let link = Self {
            session_id: boot.session_id,
            client_config: boot.client_config,
            streaming_audit: boot.streaming_audit,
            out_tx: boot.out_tx,
            suppress_audio: SuppressGate::new(boot.suppress_audio),
            pump_cancel: boot.pump_cancel,
            pump_handle: boot.pump_handle,
            observations: boot.observations,
            conditions: boot.conditions,
            client_sample_rate: boot.negotiated.input_sample_rate,
            output_sample_rate: boot.negotiated.output_sample_rate,
        };
        (link, boot.in_rx)
    }

    /// Tell the client what went wrong while the session was being set up.
    async fn report(&self, code: ErrorCode, message: String) {
        let _ = self
            .out_tx
            .send(ServerMessage::Control(ServerControl::Error {
                code,
                message,
                severity: ErrorSeverity::Error,
                turn_id: None,
                component: Some(crate::transport::ErrorComponent::Transport),
            }))
            .await;
    }

    /// Let the pump flush what was last sent, then stop it.
    async fn flush_and_stop(self) -> String {
        drop(self.out_tx);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.pump_handle).await;
        self.pump_cancel.cancel();
        self.session_id
    }
}

/// The provider side of the session: its connection and what was asked of
/// it.
struct Provider {
    label: String,
    model: Option<String>,
    client: Client,
    session_cfg: RealtimeSessionConfig,
    /// Inferred-completion idle window (`ElevenLabs` — no end-of-response
    /// wire event; see `RealtimeProtocol::inferred_completion_idle_ms`).
    /// Re-armed on every audio/text/function-call event of a response;
    /// when it fires, the response is treated as completed so the client
    /// leaves "speaking", the turn persists, and queued agent events
    /// drain — instead of all of that waiting for the *next* turn.
    inferred_idle: Option<std::time::Duration>,
    response_idle_deadline: Option<tokio::time::Instant>,
    rapid_closes: u32,
    total_closes: u32,
    last_close: Option<tokio::time::Instant>,
    /// The provider has said this connection is closing, and the session
    /// can resume on a new one.
    going_away: bool,
}

/// Tool dispatch and the agent channel.
///
/// The agent channel is the session's out-of-turn entry point: spawned tool
/// dispatches report completion on it, and the `AgentSessionHandle` given
/// to the tool-registry factory lets the agentic system push late tool
/// results, out-of-turn speech, and rich client messages.
struct Agent {
    tx: mpsc::Sender<AgentEvent>,
    rx: mpsc::Receiver<AgentEvent>,
    tool_registry: ToolRegistry,
    client_tools: ClientToolIndex,
    client_calls: ClientToolCalls,
    /// `responses` mirrors the provider response lifecycle
    /// (`ResponseStarted` → Completed/Cancelled, matched by response id
    /// where the provider has one) so agent output never races an in-flight
    /// response (providers reject concurrent responses). `kick_pending`
    /// defers a post-tool-output `response.create`; `pending` queues
    /// `WhenIdle` events. All three are written by the session loop only.
    responses: ResponseTracker,
    kick_pending: bool,
    pending: VecDeque<AgentEvent>,
    withdrawn_calls: WithdrawnCalls,
}

/// What the bridge keeps between events. Each field is documented where the
/// handlers use it, on [`RealtimeSessionContext`].
struct Bridge {
    audio_chunks_uplinked: u64,
    audio_chunks_downlinked: u64,
    session_audio_emitted_ms: u64,
    /// The base is advertised to clients in `session_ready`; keep them one
    /// value.
    next_utterance_id: u32,
    current_turn: Option<RealtimeTurn>,
    /// Accumulated input-audio duration in milliseconds, summed across
    /// every uplinked chunk and snapped onto the current turn at
    /// `ResponseCompleted` time. Reset per turn.
    input_audio_ms_acc: u64,
    /// Most-recently-flushed interrupted turn waiting for a client
    /// `PlaybackReport` so we can (a) tell the client the authoritative
    /// truncated assistant text via `TextTruncated` and (b) tell the
    /// provider to prune its conversation history to what was actually
    /// heard (`conversation.item.truncate`). Replaced on every new
    /// interruption; cleared once consumed.
    pending_interruption: Option<PendingInterruption>,
    /// The just-completed turn the client may still be playing (S2S audio
    /// arrives much faster than realtime). Keeps the audible tail
    /// interruptible: a `speech_started` here becomes a barge-in instead
    /// of a no-op. Armed on `ResponseCompleted`, cleared on the client's
    /// `PlaybackComplete` or wall-clock expiry. See `turn::PlaybackTail`.
    playback_tail: Option<PlaybackTail>,
    /// Realtime providers do not surface the user's microphone audio back
    /// to us, so we have to keep our own copy if we want the admin-UI
    /// Audio Capture widget to play "INPUT (MIC)". We append every
    /// uplinked sample here and flush as a single `AuditEvent::MicRaw`
    /// (keyed by the turn's `utterance_id`) at every turn-finish site. The
    /// buffer is intentionally session-scoped: user audio frequently
    /// arrives before `ResponseStarted`, so we cannot attribute it to a
    /// turn until the turn actually exists. Sample rate is the last seen
    /// client rate (chunks are already stamped with `client_sample_rate`
    /// upstream).
    pending_input_audio: Vec<i16>,
    pending_input_rate: u32,
    /// The realtime provider returns the user's transcribed words on a
    /// different event than its audio output, so the `TurnMetricsSnapshot`
    /// we build at turn-finish time does not carry it. Buffer the most
    /// recent final transcript here and drain it into the persisted
    /// `TurnRecord.detail.stt.text` so the admin Sessions detail view
    /// shows the user's words in the turn row (mirroring how classic STT
    /// pipelines populate the same field).
    pending_user_transcript: Option<String>,
    pending_user_transcript_flushed: bool,
    ignoring_stray_deltas: bool,
    /// TTFB anchor: the instant the user finished speaking (provider
    /// `InputSpeechStopped`, the last `InputTranscript` before a response,
    /// or a text submission) captured before the assistant turn exists.
    /// Drained into the turn's `ttfb_anchor` at creation so realtime TTFB
    /// is measured from end-of-user-speech rather than first-audio-byte,
    /// and its wall clock is stamped into the turn snapshot as
    /// `user_speech_end_epoch_ms` for the admin perceived-E2E metric.
    request_anchor: Option<turn::RequestAnchor>,
    /// vp's own end-of-speech observer on the uplink and its latest stamp.
    /// Measurement only.
    endpoint_observer: Option<EndpointObserver>,
    vp_speech_end: Option<turn::SpeechEndStamp>,
    /// Phantom-transcript window: set on `FunctionCall`, cleared on audible
    /// speech; zero-audio transcripts inside it never reach the client.
    phantom_transcript_guard: bool,
    /// Dedupe memory for late provider re-delivery of the final user
    /// transcription (see `RealtimeSessionContext` docs).
    last_flushed_user_transcript: Option<String>,
    /// Whether this session can resume on a new connection.
    resumption: Resumption,
}

impl Bridge {
    fn new(state: &TransportState, client_sample_rate: u32) -> Self {
        Self {
            audio_chunks_uplinked: 0,
            audio_chunks_downlinked: 0,
            session_audio_emitted_ms: 0,
            next_utterance_id: crate::transport::FIRST_UTTERANCE_ID,
            current_turn: None,
            input_audio_ms_acc: 0,
            pending_interruption: None,
            playback_tail: None,
            pending_input_audio: Vec::new(),
            pending_input_rate: client_sample_rate,
            pending_user_transcript: None,
            pending_user_transcript_flushed: false,
            ignoring_stray_deltas: false,
            request_anchor: None,
            endpoint_observer: EndpointObserver::from_config(
                state
                    .config
                    .realtime_provider
                    .as_ref()
                    .and_then(|c| c.endpoint_observer.as_ref()),
            ),
            vp_speech_end: None,
            phantom_transcript_guard: false,
            last_flushed_user_transcript: None,
            resumption: Resumption::default(),
        }
    }
}

/// What a handler takes besides the context: the parts of the session it
/// reads but that are not part of [`RealtimeSessionContext`].
struct LoopRefs<'a> {
    state: &'a TransportState,
    responses: &'a mut ResponseTracker,
    kick_pending: &'a mut bool,
    pending_agent: &'a mut VecDeque<AgentEvent>,
    resumption: &'a mut Resumption,
    in_rx: &'a mut mpsc::Receiver<ClientMessage>,
    session_cfg: &'a RealtimeSessionConfig,
    tool_registry: &'a ToolRegistry,
    agent_tx: &'a mpsc::Sender<AgentEvent>,
}

/// One client's session on a speech-to-speech provider.
pub(super) struct RealtimeSession<'s> {
    state: &'s TransportState,
    link: Link,
    in_rx: mpsc::Receiver<ClientMessage>,
    provider: Provider,
    agent: Agent,
    bridge: Bridge,
    session_recorder: Option<crate::audit::SessionRecorder>,
    /// This session's own event channel, recorded into its capture. Not the
    /// worker-wide one: see `session_events` for what sharing it cost.
    pe_tx: broadcast::Sender<PipelineEvent>,
    /// Post-audio chain, shared with the cascade runner (same instances run
    /// for every connection). Threaded into the context so provider audio
    /// and the EOU sentinel ride the same `audio_meta.extras` path as
    /// cascade.
    post_processors: Arc<Vec<Box<dyn crate::pipeline::AudioPostProcessor>>>,
    /// Off-path annotators: one hub task each; dropped with the session.
    annotators: crate::pipeline::AnnotatorHubs,
    persist_turn: PersistTurn,
    /// Client playback health for the most recent turn. Shared between the
    /// control-frame handler and `persist_turn`: the quality frame usually
    /// arrives after the server-side turn completed, so `persist_turn`
    /// takes whatever is present at build time and the capture artifact
    /// (written on arrival) is the always-correct consumer.
    pending_playback_health: PlaybackHealthSlot,
    session_aggregator: Arc<parking_lot::Mutex<crate::transport::serve::turn::SessionAggregator>>,
    loop_err: Option<anyhow::Error>,
}

/// The `[realtime_provider]` config with the dynamic param store's values
/// laid over it, so that mid-flight configuration edits apply to the next
/// session. `None` when the section is missing.
fn provider_config(state: &TransportState) -> Option<RealtimeProviderConfig> {
    let mut rt_cfg = state.config.realtime_provider.as_ref()?.clone();
    let store_arc = state.param_registry.store("realtime");
    let store_ref = store_arc.as_ref().and_then(|s| {
        s.as_any()
            .downcast_ref::<crate::api::param_store::AtomicParamStore>()
    });
    if let Some(store) = store_ref {
        if let Some(m) = store.string("model") {
            rt_cfg.model = Some((*m).clone());
        }
        if let Some(v) = store.string("voice") {
            rt_cfg.voice = Some((*v).clone());
        }
        if let Some(vad) = store.string("vad") {
            rt_cfg.vad = Some((*vad).clone());
        }
        if let Some(i) = store.string("instructions") {
            rt_cfg.instructions = Some((*i).clone());
        }
    }
    Some(rt_cfg)
}

/// How the provider is to detect the end of the user's turn.
///
/// Recognised `options` keys (client + worker.toml share the same
/// namespace):
///   `vad_threshold`        : f32   (default 0.7 — bumped from `OpenAI`'s
///                                   0.5 because speakers + default 0.5
///                                   routinely false-fires on the agent's
///                                   own TTS)
///   `vad_silence_ms`       : u32   (default 500 ms)
///   `vad_prefix_padding_ms`: u32   (default 500 ms — gives AEC more
///                                   head-room before commit)
#[expect(
    clippy::similar_names,
    reason = "the opt_f32/opt_u32/opt_str helper trio is intentionally parallel"
)]
fn turn_detection(
    client_config: Option<&SessionConfig>,
    rt_cfg: &RealtimeProviderConfig,
    client_opts: &Options,
) -> TurnDetection {
    let worker_opts = &rt_cfg.options;
    let opt_f32 = |k: &str| {
        client_opts
            .get(k)
            .or_else(|| worker_opts.get(k))
            .and_then(serde_json::Value::as_f64)
            .map(|v| v as f32)
    };
    let opt_u32 = |k: &str| {
        client_opts
            .get(k)
            .or_else(|| worker_opts.get(k))
            .and_then(serde_json::Value::as_u64)
            .map(|v| v as u32)
    };
    let opt_str = |k: &str| {
        client_opts
            .get(k)
            .or_else(|| worker_opts.get(k))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let effective_vad =
        if client_config.and_then(|c| c.turn_detection_mode.as_deref()) == Some("push_to_talk") {
            Some("none")
        } else {
            rt_cfg.vad.as_deref()
        };
    match effective_vad {
        Some("none" | "off") => TurnDetection::None,
        Some("semantic_vad") => TurnDetection::SemanticVad {
            eagerness: opt_str("vad_eagerness"),
        },
        // Default ("server_vad", missing, anything else) keeps provider VAD.
        _ => TurnDetection::ServerVad {
            silence_ms: Some(opt_u32("vad_silence_ms").unwrap_or(500)),
            threshold: Some(opt_f32("vad_threshold").unwrap_or(0.7)),
            prefix_padding_ms: Some(opt_u32("vad_prefix_padding_ms").unwrap_or(500)),
        },
    }
}

/// The session's server-side tools.
///
/// Precedence: a configured `[agent] endpoint` mounts the remote agent as
/// the tool backend; otherwise the compiled-in factory registry (empty
/// default, from `register_tool_registry_factory`).
#[cfg_attr(
    not(feature = "text-grpc"),
    expect(
        clippy::unused_async,
        reason = "only the remote agent backend, behind text-grpc, awaits"
    )
)]
async fn tool_registry(
    state: &TransportState,
    session_id: &str,
    agent_handle: AgentSessionHandle,
) -> ToolRegistry {
    let agent_endpoint = state.config.agent.as_ref().and_then(|a| a.endpoint.clone());
    match agent_endpoint {
        #[cfg(feature = "text-grpc")]
        Some(endpoint) => match crate::agent::grpc_link::GrpcAgentLink::connect(&endpoint).await {
            Ok(link) => {
                let backend = crate::agent::tool_backend::AgentToolBackend::start(
                    Arc::new(link),
                    agent_handle.clone(),
                );
                match backend.registry().await {
                    Ok(registry) => registry,
                    Err(e) => {
                        warn!(
                            session_id = %session_id,
                            error = %e,
                            "agent ListTools failed; continuing without agent tools"
                        );
                        build_tool_registry(agent_handle)
                    }
                }
            }
            Err(e) => {
                warn!(
                    session_id = %session_id,
                    endpoint = %endpoint,
                    error = %e,
                    "agent connect failed; continuing without agent tools"
                );
                build_tool_registry(agent_handle)
            }
        },
        #[cfg(not(feature = "text-grpc"))]
        Some(endpoint) => {
            warn!(
                session_id = %session_id,
                endpoint = %endpoint,
                "[agent] endpoint configured but the text-grpc feature is disabled"
            );
            build_tool_registry(agent_handle)
        }
        None => build_tool_registry(agent_handle),
    }
}

/// The session's client-side tools.
///
/// The per-session allowlist merges the worker's static declarations
/// (inline + catalog files, resolved at boot) with tools injected via
/// `Configure.options.client_tools` (later wins on collision). Dispatch is
/// a runner branch, never a `ToolHandler` — the pipeline only routes these
/// to the client. A runtime-injected tool may not take a name the server
/// registry answers to: the client is told and the tool is dropped.
async fn client_tools(
    state: &TransportState,
    link: &Link,
    registry: &ToolRegistry,
    client_opts: &Options,
) -> ClientToolIndex {
    let server_names: std::collections::HashSet<String> =
        registry.tool_specs().into_iter().map(|t| t.name).collect();
    let (runtime_tools, refused) = crate::agent::client_tools::reject_reserved_names(
        crate::agent::client_tools::parse_options_tools(client_opts),
        |name| server_names.contains(name),
    );
    if !refused.is_empty() {
        warn!(
            session_id = %link.session_id,
            refused = ?refused,
            "client tools refused: names belong to server-side tools"
        );
        let _ = link
            .out_tx
            .send(ServerMessage::Control(ServerControl::Error {
                code: ErrorCode::ClientToolRefused,
                message: format!(
                    "client tools refused (names belong to server-side tools): {}",
                    refused.join(", ")
                ),
                severity: ErrorSeverity::Warning,
                turn_id: None,
                component: None,
            }))
            .await;
    }
    ClientToolIndex::merge([state.client_tools.as_slice(), runtime_tools.as_slice()])
}

/// The system prompt sent to the provider: the operator's instructions,
/// the client's addition, the knowledge base, and the client-tool
/// convention.
fn instructions(
    rt_cfg: &RealtimeProviderConfig,
    client_opts: &Options,
    session_id: &str,
    has_client_tools: bool,
) -> String {
    // A client addition (only present when `instructions` is in
    // `client_overrides`) is appended after the operator's prompt, never
    // substituted for it.
    let instructions_override = client_overrides::merge_instructions(
        rt_cfg.instructions.as_deref(),
        client_opts.get("instructions").and_then(|v| v.as_str()),
    );
    // Optional knowledge base file — appended to instructions at
    // session-start. Read on every connect (cheap; files are small)
    // so operators can edit the KB without restarting the worker.
    // Failures are logged once and treated as "no KB" — we never
    // want a missing/unreadable file to break a live session.
    let kb_text =
        rt_cfg
            .knowledge_base_path
            .as_ref()
            .and_then(|p| match std::fs::read_to_string(p) {
                Ok(s) => Some(s),
                Err(e) => {
                    warn!(
                        session_id = %session_id,
                        path = %p.display(),
                        error = %e,
                        "failed to read realtime knowledge_base_path; continuing without it"
                    );
                    None
                }
            });
    let mut merged = match (instructions_override.is_empty(), kb_text) {
        (true, Some(kb)) => kb,
        (false, Some(kb)) => format!("{instructions_override}\n\n{kb}"),
        (_, None) => instructions_override,
    };
    // Belt-and-suspenders for the silent-by-default client-tool policy:
    // the per-call ack already instructs the model not to narrate,
    // but a standing system-prompt convention survives providers that
    // gloss over function outputs.
    if has_client_tools {
        if !merged.is_empty() {
            merged.push_str("\n\n");
        }
        merged.push_str(
            "Some tools are executed silently on the user's device (client-side tools). \
             When you call one, do not narrate, announce, or confirm the action — no \
             \"okay\", \"done\", \"let me check\", or similar. After calling a tool, say \
             nothing and produce no audio until the user speaks again or you are \
             explicitly instructed to respond. Function results and acknowledgements \
             are background data, never something to react to out loud.",
        );
    }
    merged
}

/// Map `[realtime_provider]` → the neutral `RealtimeSessionConfig`.
///
/// Precedence: per-session overrides from the client's `Configure` payload
/// (`SessionConfig.voice`, `SessionConfig.options.*`) win over the static
/// `[realtime_provider]` worker.toml defaults. This lets the Playground UI
/// tweak voice / instructions / VAD knobs without restarting the worker.
fn provider_session_config(
    link: &Link,
    rt_cfg: &RealtimeProviderConfig,
    client_opts: &Options,
    registry: &ToolRegistry,
    session_client_tools: &ClientToolIndex,
) -> RealtimeSessionConfig {
    // Per-session client overrides take precedence over worker.toml
    // defaults for voice / system-prompt. An empty client string is
    // treated as "not set" so users can clear an explicit override by
    // blanking the Playground field.
    let voice_override = link
        .client_config
        .as_ref()
        .and_then(|c| c.voice.as_ref())
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .or_else(|| rt_cfg.voice.clone());
    let merged_instructions = instructions(
        rt_cfg,
        client_opts,
        &link.session_id,
        !session_client_tools.is_empty(),
    );
    // Merge provider_options: client overrides win, worker.toml
    // defaults fill the rest. Providers read whichever keys they
    // care about and ignore the rest.
    let mut provider_options = rt_cfg.options.clone();
    for (k, v) in client_opts {
        provider_options.insert(k.clone(), v.clone());
    }
    // Advertised tools = server (agent) tools + client tools. The runner
    // checks the client allowlist first at dispatch time, so a shadowed
    // server spec is dropped here to keep the provider's declared list
    // collision-free.
    let mut tools = registry.tool_specs();
    if !session_client_tools.is_empty() {
        tools.retain(|t| {
            let shadowed = session_client_tools.lookup(&t.name).is_some();
            if shadowed {
                warn!(
                    session_id = %link.session_id,
                    tool = %t.name,
                    "server tool shadowed by a client tool of the same name"
                );
            }
            !shadowed
        });
        tools.extend(session_client_tools.tool_specs());
    }
    // An agent answering a person: the defaults wait for the user to speak
    // and transcribe what they say.
    RealtimeSessionConfig::new(merged_instructions)
        .with_voice(voice_override)
        // OpenAI Realtime GA `output_modalities` rejects the combined
        // `["audio", "text"]` value (`invalid_value` on session.update);
        // it only accepts `["audio"]` or `["text"]`. We want spoken
        // replies plus the transcript-via-audio path, so request audio
        // only — providers still surface the agent transcript via
        // `response.audio_transcript.delta` events independently of the
        // modality vector. Gemini Live's `responseModalities` accepts
        // either value too, so `Audio` is the portable default.
        .with_modalities(Modalities::Audio)
        .with_turn_detection(turn_detection(
            link.client_config.as_ref(),
            rt_cfg,
            client_opts,
        ))
        .with_tools(tools)
        .with_provider_options(provider_options)
}

/// What persists a finished turn.
///
/// Captured once so a `TurnRecord` is persisted for every completed (or
/// interrupted) realtime turn without re-reading `state.config` /
/// `client_config` from inside the hot loop. This mirrors what the classic
/// runner does via `build_turn_record` and is what makes realtime sessions
/// show up with non-zero turn counts (and per-turn detail rows) in the
/// admin Sessions view.
fn turn_persister(
    state: &TransportState,
    link: &Link,
    provider_label: &str,
    playback_health: &PlaybackHealthSlot,
    aggregator: &Arc<parking_lot::Mutex<crate::transport::serve::turn::SessionAggregator>>,
) -> PersistTurn {
    let pipeline_name = state.config.pipeline.name.clone();
    let session_tags: Vec<String> = link
        .client_config
        .as_ref()
        .map(|c| c.tags.clone())
        .unwrap_or_default();
    let turn_record_tx = state.turn_complete_tx.clone();
    let session_id = link.session_id.clone();
    let provider_label = provider_label.to_string();
    let playback_health = Arc::clone(playback_health);
    let aggregator = Arc::clone(aggregator);
    let (client_sample_rate, output_sample_rate) =
        (link.client_sample_rate, link.output_sample_rate);
    Box::new(
        move |snapshot: TurnMetricsSnapshot, user_text: Option<String>| {
            aggregator.lock().record(&snapshot);
            let Some(tx) = turn_record_tx.as_ref() else {
                return;
            };
            let record = crate::transport::serve::turn::build_realtime_turn_record(
                &session_id,
                &snapshot,
                &provider_label,
                client_sample_rate,
                output_sample_rate,
                &pipeline_name,
                session_tags.clone(),
                user_text,
                playback_health.lock().take(),
            );
            crate::transport::serve::turn::emit_record(tx, record, "turn");
        },
    )
}

/// The client options that may reach the provider.
///
/// Only allowlisted client options do. Everything read from the result
/// (`turn_detection`, the `provider_options` merge, client tools) reads the
/// filtered map; refused keys are logged once here and were already echoed
/// to the client in `session_ready`.
fn allowed_client_options(link: &Link, rt_cfg: &RealtimeProviderConfig) -> Options {
    let empty_opts = Options::new();
    let filtered = client_overrides::filter(
        link.client_config
            .as_ref()
            .map_or(&empty_opts, |c| &c.options),
        &rt_cfg.client_overrides,
    );
    if !filtered.ignored.is_empty() {
        warn!(
            session_id = %link.session_id,
            ignored = ?filtered.ignored,
            "client options refused: not in [realtime_provider] client_overrides"
        );
    }
    filtered.allowed
}

impl<'s> RealtimeSession<'s> {
    /// Build the session from a finished handshake: connect the provider,
    /// configure it, and announce `Listening`.
    pub(super) async fn open(
        boot: setup::BootstrappedSession,
        state: &'s TransportState,
        proto: Box<dyn RealtimeProtocol>,
    ) -> Result<Self, SessionOutcome> {
        let input_sample_rate = boot.negotiated.input_sample_rate;
        let (link, in_rx) = Link::from_boot(boot);
        // Keep the inbound channel drained (audio dropped, pings
        // answered, the rest held for replay) while the provider and agent
        // connects run below. The classic runner has done this around its
        // component setup since the "worker not listening" incident; the
        // realtime path had no drain, so a client that started streaming on
        // `session_ready` could stall the WS pump and trip the heartbeat
        // before the loop ever started.
        let session_recorder = setup::setup_session_recorder(state, &link.session_id);
        let drain = setup::SetupDrain::spawn(
            in_rx,
            link.out_tx.clone(),
            link.session_id.clone(),
            session_recorder.clone().map(|r| (r, input_sample_rate)),
        );
        // Tell the client when the tier moves. Ends with the session.
        crate::transport::adaptive::spawn_quality_reporter(
            link.conditions.clone(),
            link.out_tx.clone(),
        );

        // The dispatcher in `run_session` only calls us when
        // `realtime_provider` is Some; the else branch is unreachable
        // unless config is mutated mid-flight (which the runtime does not
        // support today).
        let Some(rt_cfg) = provider_config(state) else {
            drop(link.out_tx);
            link.pump_cancel.cancel();
            return SessionOutcome::fail(link.session_id, SessionError::RealtimeNotConfigured);
        };
        let mut client = match connect(&link, &rt_cfg, proto).await {
            Ok(client) => client,
            Err(e) => {
                return SessionOutcome::fail(
                    link.flush_and_stop().await,
                    SessionError::ProviderConnect(e),
                );
            }
        };

        let client_opts = allowed_client_options(&link, &rt_cfg);
        let (agent_tx, agent_rx) = mpsc::channel::<AgentEvent>(32);
        let agent_handle =
            AgentSessionHandle::new(agent_tx.clone()).with_session_id(&link.session_id);
        let registry = tool_registry(state, &link.session_id, agent_handle).await;
        let session_client_tools = client_tools(state, &link, &registry, &client_opts).await;
        let session_cfg = provider_session_config(
            &link,
            &rt_cfg,
            &client_opts,
            &registry,
            &session_client_tools,
        );
        if let Err(e) = client.apply_session_config(session_cfg.clone()).await {
            warn!(
                session_id = %link.session_id,
                provider = %rt_cfg.provider,
                error = %e,
                "failed to apply realtime session config"
            );
            link.report(
                ErrorCode::RealtimeConfigureFailed,
                format!("realtime session_update failed: {e}"),
            )
            .await;
            drop(link.out_tx);
            let _ = client.close().await;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), link.pump_handle).await;
            link.pump_cancel.cancel();
            return SessionOutcome::fail(link.session_id, SessionError::ProviderConfigure(e));
        }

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
                let _ = client.close().await;
                let session_id = link.flush_and_stop().await;
                return SessionOutcome::fail(
                    session_id,
                    SessionError::SetupDrainPanicked(join_err.to_string()),
                );
            }
        };

        let agent = Agent {
            tx: agent_tx,
            rx: agent_rx,
            tool_registry: registry,
            client_tools: session_client_tools,
            client_calls: ClientToolCalls::default(),
            responses: ResponseTracker::default(),
            kick_pending: false,
            pending: VecDeque::new(),
            withdrawn_calls: WithdrawnCalls::default(),
        };
        let mut session = Self::assemble(
            state,
            link,
            in_rx,
            client,
            &rt_cfg,
            session_cfg,
            agent,
            session_recorder,
        )
        .await;
        session.say_greeting().await;
        Ok(session)
    }

    /// Announce `Listening` and put the session together around a
    /// configured provider connection.
    #[expect(
        clippy::too_many_arguments,
        reason = "the parts `open` has built, handed over once"
    )]
    async fn assemble(
        state: &'s TransportState,
        link: Link,
        in_rx: mpsc::Receiver<ClientMessage>,
        client: Client,
        rt_cfg: &RealtimeProviderConfig,
        session_cfg: RealtimeSessionConfig,
        agent: Agent,
        session_recorder: Option<crate::audit::SessionRecorder>,
    ) -> Self {
        // Mirror the classic runner: announce `Listening` once the provider
        // session is wired up so the client transitions out of its initial
        // "connecting" state. Without this, the admin-UI playground keeps
        // its playback `AudioContext` un-started (it only calls
        // `playback.start()` on `state -> speaking`) and every enqueued
        // chunk is silently dropped because `ctx` is null.
        let _ = link
            .out_tx
            .send(ServerMessage::Control(ServerControl::StateChanged {
                state: PipelineState::Listening,
            }))
            .await;

        let pe_tx = session_event_channel(link.streaming_audit.as_ref(), &state.pipeline_event_tx);
        let bridge = Bridge::new(state, link.client_sample_rate);
        let pending_playback_health: PlaybackHealthSlot = Arc::new(parking_lot::Mutex::new(None));
        let session_aggregator = Arc::new(parking_lot::Mutex::new(
            crate::transport::serve::turn::SessionAggregator::default(),
        ));
        let persist_turn = turn_persister(
            state,
            &link,
            &rt_cfg.provider,
            &pending_playback_health,
            &session_aggregator,
        );
        let post_processors = Arc::clone(&state.audio_post_processors);
        let annotators = crate::pipeline::AnnotatorHubs::spawn(
            &state.annotators,
            &link.session_id,
            link.out_tx.clone(),
            link.output_sample_rate,
        );
        let inferred_idle = client
            .inferred_completion_idle_ms()
            .map(std::time::Duration::from_millis);
        let provider = Provider {
            label: rt_cfg.provider.clone(),
            model: rt_cfg.model.clone(),
            client,
            session_cfg,
            inferred_idle,
            response_idle_deadline: None,
            rapid_closes: 0,
            total_closes: 0,
            last_close: None,
            going_away: false,
        };
        Self {
            state,
            link,
            in_rx,
            provider,
            agent,
            bridge,
            session_recorder,
            pe_tx,
            post_processors,
            annotators,
            persist_turn,
            pending_playback_health,
            session_aggregator,
            loop_err: None,
        }
    }

    /// Speak the configured opening greeting (`[agent] greeting`), if any.
    async fn say_greeting(&mut self) {
        let greeting = self
            .state
            .config
            .agent
            .as_ref()
            .and_then(|a| a.greeting.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if let Some(text) = greeting {
            self.agent_event(AgentEvent::Say {
                text,
                scheduling: Scheduling::WhenIdle,
            })
            .await;
        }
    }

    /// The borrowed view the handlers are written on, and the rest of what
    /// a handler may need alongside it.
    fn split(&mut self) -> (RealtimeSessionContext<'_>, LoopRefs<'_>) {
        let ctx = RealtimeSessionContext {
            session_id: &self.link.session_id,
            provider_label: &self.provider.label,
            provider_model: &self.provider.model,
            client: &mut self.provider.client,
            out_tx: &self.link.out_tx,
            post_processors: self.post_processors.as_slice(),
            annotators: &self.annotators,
            session_recorder: self.session_recorder.as_ref(),
            observations: self.link.observations.clone(),
            suppress_audio: &self.link.suppress_audio,
            streaming_audit: &self.link.streaming_audit,
            pe_tx: &self.pe_tx,
            client_sample_rate: self.link.client_sample_rate,
            output_sample_rate: self.link.output_sample_rate,
            audio_chunks_uplinked: &mut self.bridge.audio_chunks_uplinked,
            audio_chunks_downlinked: &mut self.bridge.audio_chunks_downlinked,
            next_utterance_id: &mut self.bridge.next_utterance_id,
            current_turn: &mut self.bridge.current_turn,
            input_audio_ms_acc: &mut self.bridge.input_audio_ms_acc,
            pending_interruption: &mut self.bridge.pending_interruption,
            playback_tail: &mut self.bridge.playback_tail,
            pending_input_audio: &mut self.bridge.pending_input_audio,
            pending_input_rate: &mut self.bridge.pending_input_rate,
            pending_user_transcript: &mut self.bridge.pending_user_transcript,
            pending_user_transcript_flushed: &mut self.bridge.pending_user_transcript_flushed,
            ignoring_stray_deltas: &mut self.bridge.ignoring_stray_deltas,
            session_audio_emitted_ms: &mut self.bridge.session_audio_emitted_ms,
            request_anchor: &mut self.bridge.request_anchor,
            endpoint_observer: &mut self.bridge.endpoint_observer,
            vp_speech_end: &mut self.bridge.vp_speech_end,
            persist_turn: self.persist_turn.as_ref(),
            pending_playback_health: &self.pending_playback_health,
            client_tools: &self.agent.client_tools,
            client_calls: &mut self.agent.client_calls,
            phantom_transcript_guard: &mut self.bridge.phantom_transcript_guard,
            last_flushed_user_transcript: &mut self.bridge.last_flushed_user_transcript,
        };
        let refs = LoopRefs {
            state: self.state,
            responses: &mut self.agent.responses,
            kick_pending: &mut self.agent.kick_pending,
            pending_agent: &mut self.agent.pending,
            resumption: &mut self.bridge.resumption,
            in_rx: &mut self.in_rx,
            session_cfg: &self.provider.session_cfg,
            tool_registry: &self.agent.tool_registry,
            agent_tx: &self.agent.tx,
        };
        (ctx, refs)
    }

    fn ctx(&mut self) -> RealtimeSessionContext<'_> {
        self.split().0
    }

    /// The bridge loop: one arm per event source, in priority order.
    #[tracing::instrument(
        name = "session",
        skip_all,
        fields(session_id = %self.link.session_id, kind = "realtime")
    )]
    pub(super) async fn run(&mut self) -> SessionEnd {
        loop {
            let idle_deadline = self.provider.response_idle_deadline;
            let step = tokio::select! {
                biased;

                () = self.state.shutdown.cancelled() => self.on_shutdown(),
                msg = self.in_rx.recv() => self.on_client_message(msg).await,
                ev = self.agent.rx.recv() => self.on_agent_event(ev).await,
                ev = self.provider.client.next_event() => self.on_provider_event(ev).await,
                () = async {
                    tokio::time::sleep_until(
                        idle_deadline.unwrap_or_else(tokio::time::Instant::now),
                    )
                    .await;
                }, if idle_deadline.is_some() => self.on_response_idle().await,
            };
            match step {
                Step::End(end) => return end,
                Step::Again => {}
                Step::Settle => self.move_if_going_away().await,
            }
        }
    }

    /// The provider is closing this connection: once nothing is under way
    /// (no response, no turn, nothing queued for the model), move the
    /// session to a new one, resumed, so the close cuts nothing.
    async fn move_if_going_away(&mut self) {
        if !(self.provider.going_away
            && !self.agent.responses.is_active()
            && !self.agent.kick_pending
            && self.agent.pending.is_empty()
            && self.bridge.current_turn.is_none()
            && self.bridge.resumption.can_resume())
        {
            return;
        }
        self.provider.going_away = false;
        let (mut ctx, refs) = self.split();
        if ctx
            .move_to_new_connection(refs.session_cfg, refs.state, refs.resumption)
            .await
        {
            refs.responses.reset();
            *ctx.ignoring_stray_deltas = false;
        }
    }

    /// Hand an agent event to the handler with the session's response
    /// bookkeeping.
    async fn agent_event(&mut self, event: AgentEvent) {
        let (mut ctx, refs) = self.split();
        let _ = ctx
            .handle_agent_event(event, refs.responses, refs.kick_pending, refs.pending_agent)
            .await;
    }

    /// Hand queued `WhenIdle` events to the provider until one of them
    /// starts a response.
    async fn drain_queued_agent_events(&mut self) {
        while !self.agent.responses.is_active() {
            let Some(event) = self.agent.pending.pop_front() else {
                break;
            };
            self.agent_event(event).await;
        }
    }

    /// The provider is free for queued agent work: the deferred
    /// post-tool-output kick first, then `WhenIdle` events until one of
    /// them starts a response.
    async fn resume_queued_agent_work(&mut self) {
        if self.agent.kick_pending {
            self.agent.kick_pending = false;
            let (mut ctx, refs) = self.split();
            ctx.request_deferred_kick(refs.responses).await;
        }
        self.drain_queued_agent_events().await;
    }

    /// Give the response a fresh idle window, for a provider whose
    /// responses end by going quiet.
    fn rearm_response_idle(&mut self) {
        if let Some(d) = self.provider.inferred_idle {
            self.provider.response_idle_deadline = Some(tokio::time::Instant::now() + d);
        }
    }

    // ── Worker shutting down ────────────────────────────────
    fn on_shutdown(&self) -> Step {
        info!(session_id = %self.link.session_id, "worker shutting down; ending the session");
        Step::End(SessionEnd::WorkerShutdown)
    }

    // ── Inbound from transport ──────────────────────────────
    async fn on_client_message(&mut self, msg: Option<ClientMessage>) -> Step {
        match msg {
            Some(ClientMessage::Audio(chunk)) => {
                if let Err(e) = self.ctx().handle_client_audio(chunk).await {
                    warn!(
                        session_id = %self.link.session_id,
                        provider = %self.provider.label,
                        error = %e,
                        "realtime send_audio failed"
                    );
                    self.loop_err = Some(e);
                    return Step::End(SessionEnd::ProviderClosed);
                }
            }
            Some(ClientMessage::Control(control)) => self.on_client_control(control).await,
            Some(ClientMessage::Message(pm)) => {
                if let Err(e) = self.ctx().handle_client_message(pm).await {
                    warn!(
                        session_id = %self.link.session_id,
                        provider = %self.provider.label,
                        error = %e,
                        "realtime send_text failed"
                    );
                }
            }
            None => {
                debug!(session_id = %self.link.session_id, "transport closed");
                return Step::End(SessionEnd::ClientClosed);
            }
        }
        Step::Settle
    }

    async fn on_client_control(&mut self, control: ClientControl) {
        match control {
            ClientControl::Cancel => {
                if let Err(e) = self.ctx().handle_client_cancel().await {
                    warn!(
                        session_id = %self.link.session_id,
                        error = %e,
                        "realtime cancel failed"
                    );
                }
            }
            ClientControl::Ping { timestamp_ms } => {
                let _ = self.ctx().handle_client_ping(timestamp_ms).await;
            }
            ClientControl::PlaybackReport {
                utterance_id,
                last_played_offset_ms,
                last_played_text,
            } => {
                // Local persistence/events are completed before the
                // provider call inside the handler; a remaining error means
                // the provider's history kept the unheard tail — loud, not
                // silent.
                if let Err(e) = self
                    .ctx()
                    .handle_client_playback_report(
                        utterance_id,
                        last_played_offset_ms,
                        last_played_text,
                    )
                    .await
                {
                    warn!(
                        utterance_id,
                        error = %e,
                        "playback report: provider history truncation failed \
                         (turn persisted locally; provider may keep unheard text)"
                    );
                }
            }
            ClientControl::PlaybackComplete { utterance_id } => {
                let _ = self.ctx().handle_client_playback_complete(utterance_id);
            }
            ClientControl::TimingReport {
                utterance_id,
                event,
                client_timestamp_ms,
                ..
            } => {
                self.ctx()
                    .handle_client_timing_report(utterance_id, event, client_timestamp_ms);
            }
            ClientControl::Say { text, interrupt } => self.on_client_say(text, interrupt).await,
            ClientControl::CommitInput => {
                debug!(session_id = %self.link.session_id, "realtime client commit_input received");
                if let Err(e) = self.provider.client.create_response().await {
                    warn!(
                        session_id = %self.link.session_id,
                        provider = %self.provider.label,
                        error = %e,
                        "realtime commit_input (create_response) failed"
                    );
                }
            }
            ClientControl::ClearInput => {
                debug!(session_id = %self.link.session_id, "realtime client clear_input received");
                self.bridge.pending_input_audio.clear();
                self.bridge.input_audio_ms_acc = 0;
            }
            other => self.on_client_report_or_refusal(other).await,
        }
    }

    /// The controls that carry a payload to unpack, and the ones a
    /// speech-to-speech session does not serve.
    async fn on_client_report_or_refusal(&mut self, control: ClientControl) {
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
                self.ctx()
                    .handle_client_playback_quality(utterance_id, health);
            }
            ClientControl::ClientToolResult {
                call_id,
                phase,
                result,
                speak,
            } => {
                // A resolved Completed/Failed becomes a Generate
                // event: Silent = context-only injection, WhenIdle
                // (opt-in speak) = generated confirmation that
                // queues behind any active response.
                let resolved =
                    self.ctx()
                        .resolve_client_tool_result(&call_id, phase, result.as_ref(), speak);
                if let Some(ev) = resolved {
                    self.agent_event(ev).await;
                }
            }
            ClientControl::InjectAudio { .. } => {
                warn!(
                    session_id = %self.link.session_id,
                    "InjectAudio is not supported in realtime sessions yet"
                );
            }
            ClientControl::TtsOnlySynthesize { id, .. } => {
                let _ = self
                    .link
                    .out_tx
                    .send(ServerMessage::Control(ServerControl::TtsOnlyError {
                        id,
                        error: "TtsOnlySynthesize is not supported on realtime providers"
                            .to_string(),
                    }))
                    .await;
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
            ClientControl::Configure(_) | ClientControl::Resume { .. } => {
                warn!(
                    session_id = %self.link.session_id,
                    "duplicate Configure/Resume on an established realtime session -- ignoring"
                );
            }
            // Matched in `on_client_control`; named here so that a control
            // added to the protocol cannot be ignored by omission.
            ClientControl::Cancel
            | ClientControl::Ping { .. }
            | ClientControl::PlaybackReport { .. }
            | ClientControl::PlaybackComplete { .. }
            | ClientControl::TimingReport { .. }
            | ClientControl::Say { .. }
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

    // ── Agent events (spawned tool dispatches + agentic system
    // via AgentSessionHandle) ────────────────────────────────
    async fn on_agent_event(&mut self, event: Option<AgentEvent>) -> Step {
        // The session holds a sender, so `None` only at teardown; treat it
        // as such.
        let Some(event) = event else {
            debug!(session_id = %self.link.session_id, "agent channel closed");
            return Step::End(SessionEnd::PipelineClosed);
        };
        if let AgentEvent::ToolDispatchDone { call_id, name, .. } = &event
            && self.agent.withdrawn_calls.take(call_id)
        {
            debug!(
                session_id = %self.link.session_id,
                call_id = %call_id,
                tool = %name,
                "tool finished after the provider withdrew its call; result not sent"
            );
            return Step::Again;
        }
        self.agent_event(event).await;
        Step::Settle
    }

    // ── Inbound from realtime provider ──────────────────────
    async fn on_provider_event(&mut self, event: Option<RealtimeEvent>) -> Step {
        let Some(event) = event else {
            debug!(session_id = %self.link.session_id, "realtime event stream ended");
            return Step::End(SessionEnd::ProviderClosed);
        };
        match event {
            RealtimeEvent::ResponseAudioDelta {
                samples,
                sample_rate,
                alignment,
            } => {
                self.rearm_response_idle();
                let alignment = alignment.map(|words| words.into_iter().map(Into::into).collect());
                let _ = self
                    .ctx()
                    .handle_provider_audio_delta(samples, sample_rate, alignment)
                    .await;
            }
            RealtimeEvent::ResponseTextDelta { text } => {
                self.rearm_response_idle();
                let _ = self.ctx().handle_provider_text_delta(text).await;
            }
            RealtimeEvent::InputTranscript { text, is_final } => {
                let _ = self
                    .ctx()
                    .handle_provider_input_transcript(text, is_final)
                    .await;
            }
            RealtimeEvent::ResponseCompleted { response_id } => {
                self.on_response_terminal(response_id, false).await;
            }
            RealtimeEvent::ResponseCancelled { response_id } => {
                self.on_response_terminal(response_id, true).await;
            }
            RealtimeEvent::ResponseStarted { response_id } => {
                self.agent.responses.on_started(response_id);
                let _ = self.ctx().handle_provider_response_started().await;
            }
            RealtimeEvent::InputSpeechStarted => {
                let _ = self.ctx().handle_provider_input_speech_started().await;
            }
            RealtimeEvent::ResponseOutputItemAdded { item_id } => {
                let _ = self.ctx().handle_provider_item_added(item_id);
            }
            RealtimeEvent::InputSpeechStopped => self.ctx().note_user_speech_end(),
            RealtimeEvent::SessionUpdated => self.bridge.resumption.confirmed(),
            RealtimeEvent::InputAudioCommitted => {}
            RealtimeEvent::RateLimits { items } => {
                let _ = self.ctx().handle_provider_rate_limits(&items);
            }
            RealtimeEvent::FunctionCallsCancelled { call_ids } => {
                debug!(session_id = %self.link.session_id, call_ids = ?call_ids, "provider withdrew tool calls");
                self.agent.withdrawn_calls.withdraw(call_ids);
            }
            RealtimeEvent::SessionResumable { token } => self.bridge.resumption.issued(token),
            other => return self.on_provider_event_with_outcome(other).await,
        }
        Step::Settle
    }

    /// The provider events that carry a larger payload or can end the
    /// session.
    async fn on_provider_event_with_outcome(&mut self, event: RealtimeEvent) -> Step {
        match event {
            RealtimeEvent::ResponseUsage {
                response_id,
                total_tokens,
                input_tokens,
                output_tokens,
                input_text_tokens,
                input_audio_tokens,
                input_cached_tokens,
                output_text_tokens,
                output_audio_tokens,
            } => {
                let _ = self.ctx().handle_provider_usage(
                    response_id,
                    total_tokens,
                    input_tokens,
                    output_tokens,
                    input_text_tokens,
                    input_audio_tokens,
                    input_cached_tokens,
                    output_text_tokens,
                    output_audio_tokens,
                );
            }
            RealtimeEvent::FunctionCall {
                call_id,
                name,
                arguments,
            } => {
                // A tool call means the response is still alive (the model
                // may speak again after the result) — give it a fresh idle
                // window.
                if self.provider.response_idle_deadline.is_some() {
                    self.rearm_response_idle();
                }
                let (mut ctx, refs) = self.split();
                ctx.handle_provider_function_call(
                    call_id,
                    name,
                    arguments,
                    refs.tool_registry,
                    refs.agent_tx,
                )
                .await;
            }
            RealtimeEvent::GoingAway { time_left } => {
                info!(
                    session_id = %self.link.session_id,
                    time_left = ?time_left,
                    resumable = self.bridge.resumption.can_resume(),
                    "provider is closing the connection"
                );
                self.provider.going_away = self.bridge.resumption.can_resume();
            }
            RealtimeEvent::Error {
                code,
                message,
                recoverable,
            } => {
                let handled = self
                    .ctx()
                    .handle_provider_error(code, message, recoverable)
                    .await;
                if !matches!(handled, Ok(true)) {
                    return Step::End(SessionEnd::ProviderClosed);
                }
            }
            RealtimeEvent::Closed { code, reason } => {
                return self.on_provider_closed(code, reason).await;
            }
            // An event newer than this build: the provider speaks a
            // vocabulary the runner has no handling for yet.
            other => {
                debug!(session_id = %self.link.session_id, event = ?other, "unhandled realtime event");
            }
        }
        Step::Settle
    }

    /// A response ended, by completing or by being cancelled.
    async fn on_response_terminal(&mut self, response_id: Option<String>, cancelled: bool) {
        self.provider.response_idle_deadline = None;
        let verdict = self.agent.responses.on_terminal(response_id.as_deref());
        if verdict == TerminalVerdict::Stale {
            if cancelled {
                debug!(
                    session_id = %self.link.session_id,
                    response_id = ?response_id,
                    "ignoring cancellation of a response that is no longer tracked"
                );
            } else {
                debug!(
                    session_id = %self.link.session_id,
                    response_id = ?response_id,
                    "ignoring completion of a response that is no longer tracked"
                );
            }
            return;
        }
        if cancelled {
            let _ = self.ctx().handle_provider_response_cancelled().await;
        } else {
            let _ = self.ctx().handle_provider_response_completed().await;
        }
        // Only the active response finishing frees the provider for queued
        // agent work.
        if verdict == TerminalVerdict::Current {
            self.resume_queued_agent_work().await;
        }
    }

    /// The provider closed the connection: reconnect if that is allowed,
    /// end the session if not.
    async fn on_provider_closed(&mut self, code: Option<u16>, reason: String) -> Step {
        self.provider.response_idle_deadline = None;
        // Rapid-close counter: a close arriving shortly after the previous
        // one means the last reconnect died immediately — a permanent
        // condition the classifier may not recognise by text. Reset when
        // connections survive past the window.
        let now = tokio::time::Instant::now();
        self.provider.rapid_closes = match self.provider.last_close {
            Some(prev) if now.duration_since(prev) < RAPID_CLOSE_WINDOW => {
                self.provider.rapid_closes + 1
            }
            _ => 1,
        };
        self.provider.last_close = Some(now);
        self.provider.total_closes += 1;
        let (rapid_closes, total_closes) = (self.provider.rapid_closes, self.provider.total_closes);
        let (mut ctx, refs) = self.split();
        let reconnected = ctx
            .handle_provider_closed(
                code,
                reason,
                rapid_closes,
                total_closes,
                refs.session_cfg,
                refs.state,
                refs.resumption,
                refs.in_rx,
            )
            .await;
        match reconnected {
            Ok(true) => {
                // A reconnect is a fresh provider session. Anything we
                // believed about the old one is stale: a response that was
                // active when it died will never complete, so agent events
                // queued behind it would wait forever and the next real
                // response could be dropped as a "stray delta".
                self.provider.going_away = false;
                self.agent.responses.reset();
                self.agent.withdrawn_calls.reset();
                self.agent.kick_pending = false;
                self.bridge.ignoring_stray_deltas = false;
                self.drain_queued_agent_events().await;
                Step::Settle
            }
            Ok(false) => Step::End(SessionEnd::ProviderClosed),
            Err(e) => {
                self.loop_err = Some(e);
                Step::End(SessionEnd::ProviderClosed)
            }
        }
    }

    // ── Inferred response completion (idle) ─────────────────
    // Only armed for providers without an end-of-response wire event
    // (ElevenLabs). Same handling as a provider-sent ResponseCompleted.
    async fn on_response_idle(&mut self) -> Step {
        self.provider.response_idle_deadline = None;
        debug!(
            session_id = %self.link.session_id,
            provider = %self.provider.label,
            "response idle window elapsed; treating response as completed"
        );
        let _ = self.ctx().handle_provider_response_completed().await;
        self.agent.responses.finish_inferred();
        self.resume_queued_agent_work().await;
        Step::Settle
    }

    /// End the session: persist a turn still open, close the provider
    /// connection, tell the client the totals and that the session is
    /// closing, and wait for what must be complete when the session is.
    pub(super) async fn close(mut self, end: SessionEnd) -> SessionOutcome {
        info!(
            session_id = %self.link.session_id,
            provider = %self.provider.label,
            audio_chunks_uplinked = self.bridge.audio_chunks_uplinked,
            audio_chunks_downlinked = self.bridge.audio_chunks_downlinked,
            "realtime session ending"
        );

        // Persist a turn still in flight so it (and short single-exchange
        // sessions) reaches the session store even when the provider never
        // delivered a completion boundary before teardown.
        self.ctx().flush_open_turn(true);
        let _ = self.provider.client.close().await;
        // Say goodbye like the classic runner does, then give the pump a
        // bounded window to write it (it exits by itself after `Closing`)
        // before cancelling. Cancelling first raced the flush and a
        // server-initiated ending usually reached the client as a bare
        // close.
        let summary = self.session_aggregator.lock().build_summary();
        let Link {
            session_id,
            client_config,
            out_tx,
            pump_cancel,
            mut pump_handle,
            ..
        } = self.link;
        let _ = out_tx.send(ServerMessage::Control(summary)).await;
        let _ = out_tx
            .send(ServerMessage::Control(ServerControl::Closing {
                reason: crate::transport::serve::runner::closing_reason(self.state).to_string(),
            }))
            .await;
        drop(out_tx);
        if tokio::time::timeout(std::time::Duration::from_secs(2), &mut pump_handle)
            .await
            .is_err()
        {
            pump_cancel.cancel();
            pump_handle.abort();
        }

        // Write the continuous recording before returning, so the session
        // directory is complete when the session is.
        if let Some(recorder) = self.session_recorder {
            recorder.finish().await;
        }

        // The tags go into the final session record, as in the classic
        // runner.
        match self.loop_err {
            Some(e) => SessionOutcome::failed(session_id, SessionError::Provider(e)),
            None => SessionOutcome::ended(
                session_id,
                end,
                client_config.map(|c| c.tags).unwrap_or_default(),
            ),
        }
    }
}

/// Open the provider connection, telling the client if it cannot be opened.
#[tracing::instrument(
    name = "realtime_connect",
    skip_all,
    fields(session_id = %link.session_id, provider = %rt_cfg.provider)
)]
async fn connect(
    link: &Link,
    rt_cfg: &RealtimeProviderConfig,
    proto: Box<dyn RealtimeProtocol>,
) -> Result<Client, anyhow::Error> {
    info!(
        session_id = %link.session_id,
        provider = %rt_cfg.provider,
        model = ?rt_cfg.model,
        voice = ?rt_cfg.voice,
        client_sample_rate = link.client_sample_rate,
        output_sample_rate = link.output_sample_rate,
        "opening realtime S2S session"
    );
    let emit_rate = rt_cfg
        .output_emit_rate()
        .unwrap_or(crate::config::DEFAULT_OUTPUT_EMIT_RATE);
    match RealtimeClient::connect(proto, emit_rate).await {
        Ok(client) => Ok(client),
        Err(e) => {
            warn!(
                session_id = %link.session_id,
                provider = %rt_cfg.provider,
                error = %e,
                "failed to open realtime provider session"
            );
            link.report(
                ErrorCode::RealtimeConnectFailed,
                format!("realtime provider connect failed: {e}"),
            )
            .await;
            Err(e)
        }
    }
}
