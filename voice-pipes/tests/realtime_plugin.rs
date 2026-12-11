//! A speech-to-speech provider registered from outside the engine, through
//! the public API alone, as a plugin crate would: its name resolves, a
//! second provider under a taken name is refused, and a whole session runs
//! on it. A loopback WebSocket stands in for the vendor; the session takes
//! the caller's audio up, and the provider's transcript, tool call and
//! spoken reply come back down to the transport. A call the provider
//! withdraws is not answered, and a session moves to a new connection,
//! resumed, when the provider closes the old one.

#![cfg(feature = "realtime")]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

use voice_pipes::config::PipelineConfig;
use voice_pipes::pipeline::AudioChunk;
use voice_pipes::sdk::s2s::codec::{decode_pcm16_b64, encode_pcm16_b64};
use voice_pipes::sdk::s2s::{
    CloseClass, ConnectInfo, Modalities, RealtimeConfig, RealtimeEvent, RealtimeFactory,
    RealtimeProtocol, SessionConfig, default_classify_close,
};
use voice_pipes::sdk::secrets::Secret;
use voice_pipes::sdk::{BuildContext, ConfigError};
use voice_pipes::transport::direct::{DirectTransport, channel_pair};
use voice_pipes::transport::serve::{TransportState, run_session};
use voice_pipes::transport::session_store::{SessionStore, SessionStoreConfig};
use voice_pipes::transport::{
    ClientControl, ClientMessage, PipelineState, ServerControl, ServerMessage,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(60);
const RATE: u32 = 16_000;

// ── The plugin ──────────────────────────────────────────────

/// A wire mapper for the loopback vendor below: one JSON object per frame,
/// its kind in `type`.
struct LoopbackProtocol {
    url: String,
    /// What the vendor takes beyond audio, off unless the config's options
    /// ask for it: typed text and context messages (`text = true`), a
    /// request to respond (`kick = true`), and responses that end by going
    /// quiet for `idle_ms`.
    text: bool,
    kick: bool,
    idle_ms: Option<u64>,
}

impl RealtimeProtocol for LoopbackProtocol {
    fn name(&self) -> &'static str {
        "loopback"
    }
    fn native_input_sample_rate(&self) -> u32 {
        RATE
    }
    fn native_output_sample_rate(&self) -> u32 {
        RATE
    }
    fn connect_info(&self) -> anyhow::Result<ConnectInfo> {
        Ok(ConnectInfo::new(self.url.clone()))
    }
    fn build_session_update(&self, cfg: &SessionConfig) -> Vec<serde_json::Value> {
        let tools: Vec<&str> = cfg.tools.iter().map(|t| t.name.as_str()).collect();
        let resume = cfg.resume_token.as_ref().map(Secret::expose);
        vec![serde_json::json!({ "type": "session", "tools": tools, "resume": resume })]
    }
    fn build_audio_append(&self, b64_pcm: &str) -> serde_json::Value {
        serde_json::json!({ "type": "audio", "data": b64_pcm })
    }
    fn build_response_create(&self, _m: Modalities) -> Option<serde_json::Value> {
        self.kick.then(|| serde_json::json!({ "type": "kick" }))
    }
    fn build_text_message(&self, text: &str) -> Option<serde_json::Value> {
        self.text
            .then(|| serde_json::json!({ "type": "text", "text": text }))
    }
    fn build_context_message(
        &self,
        text: &str,
        respond: bool,
        _m: Modalities,
    ) -> Vec<serde_json::Value> {
        if self.text {
            vec![serde_json::json!({ "type": "context", "text": text, "respond": respond })]
        } else {
            Vec::new()
        }
    }
    fn inferred_completion_idle_ms(&self) -> Option<u64> {
        self.idle_ms
    }
    fn build_cancel(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "type": "cancel" }))
    }
    fn build_function_call_output(
        &self,
        call_id: &str,
        _name: &str,
        result: &str,
        _silent: bool,
    ) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "type": "tool_result", "call_id": call_id, "result": result }))
    }
    fn classify_close(&self, code: Option<u16>, reason: &str) -> CloseClass {
        if reason.contains("no such session") {
            CloseClass::Unresumable
        } else {
            default_classify_close(code, reason)
        }
    }
    fn parse_event(&self, v: &serde_json::Value) -> Vec<RealtimeEvent> {
        let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        match v["type"].as_str() {
            Some("ready") => vec![RealtimeEvent::SessionUpdated],
            Some("transcript") => vec![RealtimeEvent::InputTranscript {
                text: text("text"),
                is_final: true,
            }],
            Some("tool_call") => vec![RealtimeEvent::function_call(
                text("call_id"),
                text("name"),
                text("arguments"),
            )],
            Some("started") => vec![RealtimeEvent::ResponseStarted { response_id: None }],
            Some("text") => vec![RealtimeEvent::ResponseTextDelta { text: text("text") }],
            Some("audio") => decode_pcm16_b64(&text("data"), RATE)
                .map(|samples| {
                    vec![RealtimeEvent::ResponseAudioDelta {
                        samples,
                        sample_rate: RATE,
                        alignment: None,
                    }]
                })
                .unwrap_or_default(),
            Some("done") => vec![RealtimeEvent::ResponseCompleted { response_id: None }],
            Some("cancel_calls") => vec![RealtimeEvent::FunctionCallsCancelled {
                call_ids: v["ids"]
                    .as_array()
                    .map(|ids| {
                        ids.iter()
                            .filter_map(|id| id.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
            }],
            Some("resumable") => vec![RealtimeEvent::SessionResumable {
                token: Secret::new(text("token")),
            }],
            Some("go_away") => vec![RealtimeEvent::GoingAway { time_left: None }],
            Some("speech_started") => vec![RealtimeEvent::InputSpeechStarted],
            _ => Vec::new(),
        }
    }
}

struct LoopbackFactory;

impl RealtimeFactory for LoopbackFactory {
    fn name(&self) -> &'static str {
        "loopback"
    }
    fn aliases(&self) -> &[&str] {
        &["loop"]
    }
    fn default_api_key_env(&self) -> &'static str {
        "LOOPBACK_API_KEY"
    }
    fn validate(&self, _cfg: &RealtimeConfig) -> Vec<ConfigError> {
        Vec::new()
    }
    fn build(
        &self,
        cfg: &RealtimeConfig,
        _ctx: &BuildContext<'_>,
    ) -> Result<Box<dyn RealtimeProtocol>, voice_pipes::sdk::BuildError> {
        let url = cfg
            .options
            .get("url")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("no vendor url in the options"))?;
        let flag =
            |name: &str| cfg.options.get(name).and_then(serde_json::Value::as_bool) == Some(true);
        Ok(Box::new(LoopbackProtocol {
            url: url.to_string(),
            text: flag("text"),
            kick: flag("kick"),
            idle_ms: cfg
                .options
                .get("idle_ms")
                .and_then(serde_json::Value::as_u64),
        }))
    }
}

fn loopback() -> Box<dyn RealtimeFactory> {
    Box::new(LoopbackFactory)
}

/// A second plugin answering to the first one's alias.
struct ShadowingFactory;

impl RealtimeFactory for ShadowingFactory {
    fn name(&self) -> &'static str {
        "loop"
    }
    fn default_api_key_env(&self) -> &'static str {
        "X"
    }
    fn validate(&self, _cfg: &RealtimeConfig) -> Vec<ConfigError> {
        Vec::new()
    }
    fn build(
        &self,
        _cfg: &RealtimeConfig,
        _ctx: &BuildContext<'_>,
    ) -> Result<Box<dyn RealtimeProtocol>, voice_pipes::sdk::BuildError> {
        Err(voice_pipes_sdk::BuildError::failed("never built"))
    }
}

fn shadowing() -> Box<dyn RealtimeFactory> {
    Box::new(ShadowingFactory)
}

/// How long the server-side tool takes: long enough for the provider to
/// withdraw the call while it runs.
const LOOKUP_TAKES: Duration = Duration::from_millis(200);

/// A server-side tool that answers after [`LOOKUP_TAKES`].
struct SlowLookup;

#[async_trait::async_trait]
impl voice_pipes::realtime::ToolHandler for SlowLookup {
    fn name(&self) -> &'static str {
        "lookup"
    }
    fn description(&self) -> &'static str {
        "Look something up."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }
    async fn invoke(
        &self,
        _arguments: &str,
    ) -> Result<voice_pipes::realtime::ToolOutcome, voice_pipes::realtime::ToolError> {
        tokio::time::sleep(LOOKUP_TAKES).await;
        Ok(voice_pipes::realtime::ToolOutcome::Done("found".into()))
    }
}

fn tools(_handle: voice_pipes::agent::AgentSessionHandle) -> voice_pipes::realtime::ToolRegistry {
    let mut registry = voice_pipes::realtime::ToolRegistry::new();
    registry.register(Arc::new(SlowLookup));
    registry
}

/// The registries are process-wide; every test registers through here once.
fn register() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        voice_pipes::realtime::register_realtime_factory(loopback)
            .expect("the first registration succeeds");
        voice_pipes::realtime::register_tool_registry_factory(tools);
    });
}

// ── The vendor ──────────────────────────────────────────────

/// Frames the vendor received, in order, each with the index of the
/// connection it came on as `conn`.
type Recorded = Arc<parking_lot::Mutex<Vec<serde_json::Value>>>;

/// What the vendor does in answer to a frame.
enum Reply {
    Send(serde_json::Value),
    Close(u16, &'static str),
}

/// The vendor's answers to frame `frame` on connection `conn`, given
/// whether it is the first audio on that connection.
type Script = fn(conn: usize, frame: &serde_json::Value, first_audio: bool) -> Vec<Reply>;

/// Accept connections, numbered from 0, and answer each frame by `script`.
async fn start_vendor(script: Script) -> (String, Recorded) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("ws://{}", listener.local_addr().expect("addr"));
    let recorded: Recorded = Arc::default();
    let seen = Arc::clone(&recorded);
    tokio::spawn(async move {
        let connections = AtomicUsize::new(0);
        while let Ok((stream, _)) = listener.accept().await {
            let conn = connections.fetch_add(1, Ordering::SeqCst);
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let mut heard = false;
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(text) = msg else { continue };
                    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    let first_audio = v["type"] == "audio" && !heard;
                    heard |= first_audio;
                    let replies = script(conn, &v, first_audio);
                    v["conn"] = conn.into();
                    seen.lock().push(v);
                    for reply in replies {
                        let sent = match reply {
                            Reply::Send(frame) => {
                                ws.send(Message::Text(frame.to_string().into())).await
                            }
                            Reply::Close(code, reason) => {
                                let _ = ws
                                    .close(Some(CloseFrame {
                                        code: code.into(),
                                        reason: reason.into(),
                                    }))
                                    .await;
                                // Read on until the client answers the
                                // close: a socket dropped with frames
                                // unread is reset, and a reset can discard
                                // what the client has received but not yet
                                // read, this close frame included.
                                while let Some(Ok(_)) = ws.next().await {}
                                return;
                            }
                        };
                        if sent.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (url, recorded)
}

/// A spoken reply: the response opens, carries some audio, and closes.
fn spoken_reply() -> Vec<Reply> {
    let audio = encode_pcm16_b64(&vec![1_000_i16; 3_200]);
    vec![
        Reply::Send(serde_json::json!({ "type": "started" })),
        Reply::Send(serde_json::json!({ "type": "audio", "data": audio })),
        Reply::Send(serde_json::json!({ "type": "done" })),
    ]
}

/// Wait, within the test's bound, until the vendor has received a frame
/// matching `wanted`, and return the frames so far.
async fn wait_for_frame(
    recorded: &Recorded,
    wanted: impl Fn(&serde_json::Value) -> bool,
) -> Vec<serde_json::Value> {
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    loop {
        let frames = recorded.lock().clone();
        if frames.iter().any(&wanted) || tokio::time::Instant::now() >= deadline {
            return frames;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ── The session ─────────────────────────────────────────────

fn state(config: PipelineConfig) -> Arc<TransportState> {
    let navigate = serde_json::from_value(serde_json::json!({
        "name": "navigate",
        "description": "Navigate the UI to a named screen.",
        "parameters": { "type": "object",
            "properties": { "screen": { "type": "string" } },
            "required": ["screen"] },
    }))
    .expect("a client tool");
    Arc::new(TransportState {
        config: Arc::new(config),
        stt: None,
        tts: None,
        processors: Arc::new(vec![]),
        audio_post_processors: Arc::new(vec![]),
        annotators: Arc::new(vec![]),
        active_sessions: Arc::new(AtomicUsize::new(0)),
        active_sessions_notify: None,
        max_sessions: 4,
        ready: AtomicBool::new(true),
        shutdown: tokio_util::sync::CancellationToken::new(),
        turn_complete_tx: None,
        session_event_tx: None,
        session_store: Arc::new(SessionStore::new(SessionStoreConfig::default())),
        pipeline_event_tx: tokio::sync::broadcast::channel(16).0,
        param_registry: Arc::new(voice_pipes::api::param_store::ParamRegistry::new()),
        component_registry: Arc::new(voice_pipes::component::ComponentRegistry::new()),
        client_tools: Arc::new(vec![navigate]),
    })
}

/// The pipeline config selecting the loopback provider, by its alias, at
/// the vendor at `url`.
fn config(url: &str) -> PipelineConfig {
    toml::from_str(&format!(
        "[realtime_provider]\nprovider = \"loop\"\n[realtime_provider.options]\nurl = \"{url}\"\n"
    ))
    .expect("config")
}

async fn next_message(client: &DirectTransport) -> ServerMessage {
    timeout(TEST_TIMEOUT, client.recv_server())
        .await
        .expect("timed out waiting for the session")
        .expect("transport error")
        .expect("transport closed")
}

/// Open a session on `config` and wait until it listens: audio sent while
/// the provider connection opens is dropped.
async fn open_session(config: PipelineConfig) -> (DirectTransport, tokio::task::JoinHandle<()>) {
    open_session_on(state(config)).await
}

/// [`open_session`] on a state the test keeps a hold of.
async fn open_session_on(
    state: Arc<TransportState>,
) -> (DirectTransport, tokio::task::JoinHandle<()>) {
    let (client, server) = channel_pair();
    let session = tokio::spawn(run_session(Box::new(server), state));
    client
        .send_client(ClientMessage::Control(ClientControl::Configure(
            voice_pipes::transport::SessionConfig {
                sample_rate: RATE,
                ..Default::default()
            },
        )))
        .await
        .expect("configure");
    assert!(matches!(
        next_message(&client).await,
        ServerMessage::Control(ServerControl::SessionReady(_))
    ));
    while !matches!(
        next_message(&client).await,
        ServerMessage::Control(ServerControl::StateChanged {
            state: voice_pipes::transport::PipelineState::Listening
        })
    ) {}
    (client, session)
}

/// The caller says something.
async fn speak(client: &DirectTransport) {
    for _ in 0..5 {
        client
            .send_client(ClientMessage::Audio(AudioChunk::audio(
                vec![500; 1_600],
                RATE,
            )))
            .await
            .expect("audio");
    }
}

/// Wait for connection 0 to finish its session handshake before sending
/// audio, since audio sent while the provider opens is dropped.
async fn speak_after_handshake(client: &DirectTransport, recorded: &Recorded) {
    let _ = wait_for_frame(recorded, |f| f["type"] == "session" && f["conn"] == 0).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    for _ in 0..20 {
        speak(client).await;
        if recorded.lock().iter().any(|f| f["type"] == "audio") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Read the session's messages until one carries audio; return the
/// warnings and errors seen on the way.
async fn until_audio(client: &DirectTransport) -> Vec<String> {
    let mut errors = Vec::new();
    loop {
        match next_message(client).await {
            ServerMessage::Audio(chunk) if !chunk.samples.is_empty() => return errors,
            ServerMessage::Control(ServerControl::Error { message, .. }) => errors.push(message),
            _ => {}
        }
    }
}

#[test]
fn the_provider_resolves_by_name_and_alias_and_a_taken_name_is_refused() {
    register();
    for name in ["loopback", "loop"] {
        let f = voice_pipes::realtime::lookup_realtime_factory(name).expect("found");
        assert_eq!(f.name(), "loopback");
    }
    assert!(voice_pipes::realtime::register_realtime_factory(loopback).is_err());
    assert!(voice_pipes::realtime::register_realtime_factory(shadowing).is_err());
    let names: Vec<&str> = voice_pipes::realtime::realtime_factories()
        .iter()
        .map(|f| f.name())
        .collect();
    assert_eq!(names, ["loopback"], "a refused provider is not registered");
}

/// Acknowledge the session; on the caller's first audio, answer with a
/// transcript of it, a tool call, and a spoken reply, then call the slow
/// server-side tool and withdraw the call while it runs.
fn conversation(_conn: usize, frame: &serde_json::Value, first_audio: bool) -> Vec<Reply> {
    if frame["type"] == "session" {
        return vec![Reply::Send(serde_json::json!({ "type": "ready" }))];
    }
    if !first_audio {
        return Vec::new();
    }
    let mut replies = vec![
        Reply::Send(
            serde_json::json!({ "type": "transcript", "text": "open the settings screen" }),
        ),
        Reply::Send(serde_json::json!({
            "type": "tool_call",
            "call_id": "c1",
            "name": "navigate",
            "arguments": "{\"screen\":\"settings\"}",
        })),
    ];
    replies.extend(spoken_reply());
    replies.extend([
        Reply::Send(serde_json::json!({
            "type": "tool_call",
            "call_id": "c2",
            "name": "lookup",
            "arguments": "{}",
        })),
        Reply::Send(serde_json::json!({ "type": "cancel_calls", "ids": ["c2"] })),
    ]);
    replies
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_runs_on_a_provider_the_engine_never_saw() {
    register();
    let (url, recorded) = start_vendor(conversation).await;
    let config = config(&url);
    assert!(
        voice_pipes::config::validate(&config)
            .iter()
            .all(|e| !e.field.starts_with("realtime_provider")),
        "the plugin's name validates"
    );
    let (client, session) = open_session(config).await;

    // The caller speaks; the audio goes up to the vendor.
    speak_after_handshake(&client, &recorded).await;

    // The transcript, the tool call and the spoken reply come back down.
    let (mut heard, mut tool_call, mut audio) = (false, false, false);
    while !(heard && tool_call && audio) {
        match next_message(&client).await {
            ServerMessage::Message(m) if m.kind == "trigger_action" => {
                let payload = m.payload.expect("payload");
                assert_eq!(payload["call_id"], "c1");
                assert_eq!(payload["arguments"]["screen"], "settings");
                tool_call = true;
            }
            ServerMessage::Message(m) if m.text.as_deref() == Some("open the settings screen") => {
                heard = true;
            }
            ServerMessage::Audio(chunk) if !chunk.samples.is_empty() => audio = true,
            _ => {}
        }
    }

    // The session declared the client tool, sent the caller's audio, and
    // acknowledged the tool call back to the vendor. The acknowledgement
    // is written after the call reaches the client, so it may still be on
    // its way.
    let frames = wait_for_frame(&recorded, |f| f["type"] == "tool_result").await;
    assert!(
        frames.iter().any(|f| f["type"] == "session"
            && f["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|t| t == "navigate"))),
        "{frames:?}"
    );
    assert!(frames.iter().any(|f| f["type"] == "audio"), "{frames:?}");
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "tool_result" && f["call_id"] == "c1"),
        "{frames:?}"
    );

    // The withdrawn call's tool finishes, and its result stays here.
    tokio::time::sleep(LOOKUP_TAKES * 3).await;
    let frames = recorded.lock().clone();
    assert!(
        !frames
            .iter()
            .any(|f| f["type"] == "tool_result" && f["call_id"] == "c2"),
        "{frames:?}"
    );
    session.abort();
}

/// Connection 0 issues a resumption token, answers the caller, and says
/// it is closing; a connection presenting the token is taken up as the
/// same session, and answers too.
fn closing_after_one_reply(
    conn: usize,
    frame: &serde_json::Value,
    first_audio: bool,
) -> Vec<Reply> {
    match (conn, frame["type"].as_str()) {
        (0, Some("session")) => vec![
            Reply::Send(serde_json::json!({ "type": "ready" })),
            Reply::Send(serde_json::json!({ "type": "resumable", "token": "t1" })),
        ],
        (0, Some("audio")) if first_audio => {
            let mut replies = spoken_reply();
            replies.push(Reply::Send(serde_json::json!({ "type": "go_away" })));
            replies
        }
        (_, Some("session")) if frame["resume"] == "t1" => {
            vec![Reply::Send(serde_json::json!({ "type": "ready" }))]
        }
        (_, Some("session")) => vec![Reply::Close(1008, "no such session")],
        (_, Some("audio")) if first_audio => spoken_reply(),
        _ => Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closing_connection_is_left_for_a_resumed_one() {
    register();
    let (url, recorded) = start_vendor(closing_after_one_reply).await;
    let (client, session) = open_session(config(&url)).await;

    speak(&client).await;
    let errors = until_audio(&client).await;
    assert!(errors.is_empty(), "{errors:?}");

    // Once the reply is over, the session opens a new connection with
    // the token, before the old one closes.
    let frames = wait_for_frame(&recorded, |f| f["type"] == "session" && f["conn"] == 1).await;
    let resumed = frames
        .iter()
        .find(|f| f["type"] == "session" && f["conn"] == 1)
        .unwrap_or_else(|| panic!("no second connection: {frames:?}"));
    assert_eq!(resumed["resume"], "t1", "{frames:?}");

    // The caller carries on, on the new connection, unaware of the move.
    speak(&client).await;
    let errors = until_audio(&client).await;
    assert!(errors.is_empty(), "the move is seamless: {errors:?}");
    let frames = recorded.lock().clone();
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "audio" && f["conn"] == 1),
        "{frames:?}"
    );
    session.abort();
}

/// Connection 0 issues a resumption token and drops on the caller's
/// first audio; connection 1 refuses the token; a fresh connection is
/// taken up and answers.
fn refusing_the_token(conn: usize, frame: &serde_json::Value, first_audio: bool) -> Vec<Reply> {
    match (conn, frame["type"].as_str()) {
        (0, Some("session")) => vec![
            Reply::Send(serde_json::json!({ "type": "ready" })),
            Reply::Send(serde_json::json!({ "type": "resumable", "token": "t1" })),
        ],
        (0, Some("audio")) if first_audio => vec![Reply::Close(1011, "going down")],
        (_, Some("session")) if frame["resume"].is_string() => {
            vec![Reply::Close(1008, "no such session")]
        }
        (_, Some("session")) => vec![Reply::Send(serde_json::json!({ "type": "ready" }))],
        (_, Some("audio")) if first_audio => spoken_reply(),
        _ => Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_resumption_starts_a_fresh_session() {
    register();
    let (url, recorded) = start_vendor(refusing_the_token).await;
    let (client, session) = open_session(config(&url)).await;

    speak_after_handshake(&client, &recorded).await;
    let frames = wait_for_frame(&recorded, |f| f["type"] == "session" && f["conn"] == 2).await;
    let sessions: Vec<_> = frames
        .iter()
        .filter(|f| f["type"] == "session")
        .map(|f| (f["conn"].clone(), f["resume"].clone()))
        .collect();
    assert_eq!(
        sessions,
        [
            (0.into(), serde_json::Value::Null),
            (1.into(), "t1".into()),
            (2.into(), serde_json::Value::Null),
        ],
        "{frames:?}"
    );

    // The session lives on, fresh, and the caller is told.
    tokio::time::sleep(Duration::from_millis(200)).await;
    speak(&client).await;
    let errors = until_audio(&client).await;
    assert!(
        errors.iter().any(|e| e.contains("fresh session")),
        "{errors:?}"
    );
    session.abort();
}

// ── The order of what a session says ────────────────────────
//
// What the client is told, and in which order, over a whole turn and when
// one is cut short or the session ends under it. Each trace is the whole
// control sequence from the caller's speech on, so a change to the session
// loop that reorders, drops or repeats a message fails here.

/// The control messages in `messages` as short tokens, in order, with
/// immediate repeats folded. Audio and chat messages are left out: how many
/// there are depends on chunking and timing.
fn control_tokens(messages: &[ServerMessage]) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for message in messages {
        let ServerMessage::Control(control) = message else {
            continue;
        };
        let token = match control {
            ServerControl::StateChanged { state } => format!("state:{state:?}").to_lowercase(),
            ServerControl::ClearAudio { reason, .. } => format!("clear_audio:{reason}"),
            ServerControl::TurnMetrics { snapshot } => {
                format!("turn_metrics:interrupted={}", snapshot.interrupted)
            }
            ServerControl::Closing { reason } => format!("closing:{reason}"),
            ServerControl::Error { code, .. } => format!("error:{code}"),
            _ => continue,
        };
        if tokens.last() != Some(&token) {
            tokens.push(token);
        }
    }
    tokens
}

/// Read until `wanted` matches and return everything read, the match
/// included.
async fn read_through(
    client: &DirectTransport,
    wanted: impl Fn(&ServerMessage) -> bool,
) -> Vec<ServerMessage> {
    let mut seen = Vec::new();
    loop {
        let message = next_message(client).await;
        let done = wanted(&message);
        seen.push(message);
        if done {
            return seen;
        }
    }
}

fn is_state(message: &ServerMessage, wanted: PipelineState) -> bool {
    matches!(
        message,
        ServerMessage::Control(ServerControl::StateChanged { state }) if *state == wanted
    )
}

/// The vendor hears the caller and answers with one whole spoken reply.
fn one_spoken_turn(_conn: usize, frame: &serde_json::Value, first_audio: bool) -> Vec<Reply> {
    if frame["type"] == "session" {
        return vec![Reply::Send(serde_json::json!({ "type": "ready" }))];
    }
    if !first_audio {
        return Vec::new();
    }
    let mut replies = vec![Reply::Send(
        serde_json::json!({ "type": "transcript", "text": "what time is it" }),
    )];
    replies.extend(spoken_reply());
    replies
}

/// The vendor starts a spoken reply and does not finish it.
fn a_reply_left_open(_conn: usize, frame: &serde_json::Value, first_audio: bool) -> Vec<Reply> {
    if frame["type"] == "session" {
        return vec![Reply::Send(serde_json::json!({ "type": "ready" }))];
    }
    if !first_audio {
        return Vec::new();
    }
    let audio = encode_pcm16_b64(&vec![1_000_i16; 3_200]);
    vec![
        Reply::Send(serde_json::json!({ "type": "transcript", "text": "tell me a story" })),
        Reply::Send(serde_json::json!({ "type": "started" })),
        Reply::Send(serde_json::json!({ "type": "audio", "data": audio })),
    ]
}

/// The vendor starts a spoken reply and then hears the caller talk over it.
fn a_reply_talked_over(conn: usize, frame: &serde_json::Value, first_audio: bool) -> Vec<Reply> {
    let mut replies = a_reply_left_open(conn, frame, first_audio);
    if first_audio {
        replies.push(Reply::Send(serde_json::json!({ "type": "speech_started" })));
    }
    replies
}

/// Open a session at a vendor answering by `script`, have the caller speak,
/// and return once the reply's first audio has reached the client, with what
/// was read on the way.
async fn session_mid_reply(
    script: Script,
) -> (
    Arc<TransportState>,
    DirectTransport,
    tokio::task::JoinHandle<()>,
    Recorded,
    Vec<ServerMessage>,
) {
    register();
    let (url, recorded) = start_vendor(script).await;
    let state = state(config(&url));
    let (client, session) = open_session_on(Arc::clone(&state)).await;
    speak_after_handshake(&client, &recorded).await;
    let seen = read_through(
        &client,
        |m| matches!(m, ServerMessage::Audio(chunk) if !chunk.samples.is_empty()),
    )
    .await;
    (state, client, session, recorded, seen)
}

/// A whole spoken turn: the session speaks, reports the turn, and listens
/// again once the vendor says the reply is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spoken_turn_is_spoken_reported_and_listened_after() {
    let (_state, client, session, _recorded, mut seen) = session_mid_reply(one_spoken_turn).await;
    seen.extend(read_through(&client, |m| is_state(m, PipelineState::Listening)).await);
    assert_eq!(
        control_tokens(&seen),
        [
            "state:speaking",
            "turn_metrics:interrupted=false",
            "state:listening",
        ]
    );
    session.abort();
}

/// The client cancels a reply that is still coming: the client is told to
/// drop its audio, the turn is reported interrupted, the session listens
/// again, and the vendor is told to stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_reply_is_cleared_and_reported_and_the_vendor_told() {
    let (_state, client, session, recorded, mut seen) = session_mid_reply(a_reply_left_open).await;
    client
        .send_client(ClientMessage::Control(ClientControl::Cancel))
        .await
        .expect("cancel");
    seen.extend(read_through(&client, |m| is_state(m, PipelineState::Listening)).await);
    assert_eq!(
        control_tokens(&seen),
        [
            "state:speaking",
            "clear_audio:client_cancel",
            "turn_metrics:interrupted=true",
            "state:listening",
        ]
    );
    let frames = wait_for_frame(&recorded, |f| f["type"] == "cancel").await;
    assert!(frames.iter().any(|f| f["type"] == "cancel"), "{frames:?}");
    session.abort();
}

/// The caller talks over a reply: the client is told to drop its audio, the
/// turn is reported interrupted, and the session takes up the new speech.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_the_caller_talks_over_is_cleared_and_reported() {
    register();
    let (url, recorded) = start_vendor(a_reply_talked_over).await;
    let (client, session) = open_session(config(&url)).await;
    speak_after_handshake(&client, &recorded).await;
    // Not through the reply's audio: the interruption may silence it before
    // it is sent on.
    let seen = read_through(&client, |m| is_state(m, PipelineState::Processing)).await;
    assert_eq!(
        control_tokens(&seen),
        [
            "state:speaking",
            "clear_audio:server_vad",
            "turn_metrics:interrupted=true",
            "state:processing",
        ]
    );
    session.abort();
}

/// The worker shuts down while a reply is coming: the client is told why,
/// and the session ends and gives its slot back without waiting for the
/// vendor to finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_mid_reply_closes_the_session_with_its_reason() {
    let (state, client, session, _recorded, mut seen) = session_mid_reply(a_reply_left_open).await;
    state.shutdown.cancel();
    seen.extend(
        read_through(&client, |m| {
            matches!(m, ServerMessage::Control(ServerControl::Closing { .. }))
        })
        .await,
    );
    assert_eq!(
        control_tokens(&seen),
        ["state:speaking", "closing:worker_shutdown"]
    );
    timeout(TEST_TIMEOUT, session)
        .await
        .expect("the session ends on shutdown though the reply is open")
        .expect("the session task does not panic");
    assert_eq!(state.active_sessions.load(Ordering::SeqCst), 0);
}

/// The client goes away while a reply is coming: the session ends and
/// gives its slot back, though the vendor never finishes the reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_leaves_mid_reply_frees_its_session() {
    let (state, client, session, _recorded, _seen) = session_mid_reply(a_reply_left_open).await;
    assert_eq!(state.active_sessions.load(Ordering::SeqCst), 1);
    drop(client);
    timeout(TEST_TIMEOUT, session)
        .await
        .expect("the session ends when its client leaves mid-reply")
        .expect("the session task does not panic");
    assert_eq!(state.active_sessions.load(Ordering::SeqCst), 0);
}

// ── The loop's other arms ───────────────────────────────────

/// Acknowledge the session and say nothing else.
fn a_silent_vendor(_conn: usize, frame: &serde_json::Value, _first_audio: bool) -> Vec<Reply> {
    if frame["type"] == "session" {
        return vec![Reply::Send(serde_json::json!({ "type": "ready" }))];
    }
    Vec::new()
}

async fn send_control(client: &DirectTransport, control: ClientControl) {
    client
        .send_client(ClientMessage::Control(control))
        .await
        .expect("control");
}

/// What a speech-to-speech session does not serve is refused by name or
/// passed over, and the session goes on: direct synthesis is answered with
/// an error carrying its id; a second `Configure`, an audio injection, a
/// cleared input and a link report produce nothing; the ping after them is
/// answered. On its way out the session sends its summary and then
/// `Closing`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controls_a_realtime_session_does_not_serve_leave_it_running() {
    register();
    let (url, _recorded) = start_vendor(a_silent_vendor).await;
    let state = state(config(&url));
    let (client, session) = open_session_on(Arc::clone(&state)).await;

    send_control(
        &client,
        ClientControl::TtsOnlySynthesize {
            id: "entry-1".into(),
            text: "One sentence.".into(),
            language: None,
            voice: None,
        },
    )
    .await;
    let refused = loop {
        if let ServerMessage::Control(ServerControl::TtsOnlyError { id, .. }) =
            next_message(&client).await
        {
            break id;
        }
    };
    assert_eq!(refused, "entry-1");

    send_control(
        &client,
        ClientControl::Configure(voice_pipes::transport::SessionConfig::default()),
    )
    .await;
    send_control(
        &client,
        ClientControl::InjectAudio {
            source: "absent.wav".into(),
            scenario_id: None,
            experiment_id: None,
            speed: 1.0,
        },
    )
    .await;
    send_control(&client, ClientControl::ClearInput).await;
    send_control(
        &client,
        ClientControl::NetReport {
            playback_buffer_ms: 100,
            underruns: 0,
            audio_received_ms: 1_000,
            wall_ms: 1_000,
            uplink_backlog_bytes: 0,
        },
    )
    .await;
    send_control(&client, ClientControl::Ping { timestamp_ms: 42 }).await;
    let mut before_pong = Vec::new();
    let echoed = loop {
        match next_message(&client).await {
            ServerMessage::Control(ServerControl::Pong {
                client_timestamp_ms,
                ..
            }) => break client_timestamp_ms,
            other => before_pong.push(format!("{other:?}")),
        }
    };
    assert_eq!(echoed, 42);
    assert!(before_pong.is_empty(), "{before_pong:?}");

    state.shutdown.cancel();
    let mut ending = Vec::new();
    while let Ok(Ok(Some(message))) = timeout(TEST_TIMEOUT, client.recv_server()).await {
        match message {
            ServerMessage::Control(ServerControl::SessionSummary { turns, .. }) => {
                ending.push(format!("summary:turns={turns}"));
            }
            ServerMessage::Control(ServerControl::Closing { reason }) => {
                ending.push(format!("closing:{reason}"));
            }
            _ => {}
        }
    }
    assert_eq!(ending, ["summary:turns=0", "closing:worker_shutdown"]);
    timeout(TEST_TIMEOUT, session)
        .await
        .expect("the session ends")
        .expect("the session task does not panic");
}

/// A vendor that cannot be reached: the client is told the provider
/// connection failed, and the session ends and gives its slot back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vendor_that_cannot_be_reached_ends_the_session_with_an_error() {
    register();
    // A port nothing listens on: bound, read, and released.
    let url = {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        format!("ws://{}", listener.local_addr().expect("addr"))
    };
    let state = state(config(&url));
    let (client, server) = channel_pair();
    let session = tokio::spawn(run_session(Box::new(server), Arc::clone(&state)));
    send_control(
        &client,
        ClientControl::Configure(voice_pipes::transport::SessionConfig {
            sample_rate: RATE,
            ..Default::default()
        }),
    )
    .await;

    let code = loop {
        match next_message(&client).await {
            ServerMessage::Control(ServerControl::Error { code, .. }) => break code,
            ServerMessage::Control(ServerControl::StateChanged { state }) => {
                panic!("the session announced {state:?} without a provider")
            }
            _ => {}
        }
    };
    assert_eq!(
        code,
        voice_pipes::transport::ErrorCode::RealtimeConnectFailed
    );
    timeout(TEST_TIMEOUT, session)
        .await
        .expect("the session ends when the provider cannot be reached")
        .expect("the session task does not panic");
    assert_eq!(state.active_sessions.load(Ordering::SeqCst), 0);
}

// ── What the loop does when a response ends ─────────────────

/// [`config`] with one more line in the provider's options.
fn config_with(url: &str, option: &str) -> PipelineConfig {
    toml::from_str(&format!(
        "[realtime_provider]\nprovider = \"loop\"\n[realtime_provider.options]\nurl = \"{url}\"\n{option}\n"
    ))
    .expect("config")
}

/// A session on `config` that has heard the caller and is playing the
/// vendor's reply.
async fn mid_reply_on(
    config: PipelineConfig,
    recorded: &Recorded,
) -> (DirectTransport, tokio::task::JoinHandle<()>) {
    let (client, session) = open_session(config).await;
    speak_after_handshake(&client, recorded).await;
    let _ = read_through(
        &client,
        |m| matches!(m, ServerMessage::Audio(chunk) if !chunk.samples.is_empty()),
    )
    .await;
    (client, session)
}

/// The vendor starts a spoken reply and ends it when the session sends it
/// typed text.
fn a_reply_open_until_text(
    conn: usize,
    frame: &serde_json::Value,
    first_audio: bool,
) -> Vec<Reply> {
    if frame["type"] == "text" {
        return vec![Reply::Send(serde_json::json!({ "type": "done" }))];
    }
    a_reply_left_open(conn, frame, first_audio)
}

/// Speech asked of the agent while a reply is coming waits for the reply
/// to end and is then put to the vendor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speech_queued_behind_a_reply_is_spoken_when_the_reply_ends() {
    register();
    let (url, recorded) = start_vendor(a_reply_open_until_text).await;
    let (client, session) = mid_reply_on(config_with(&url, "text = true"), &recorded).await;

    send_control(
        &client,
        ClientControl::Say {
            text: "The kettle is on.".into(),
            interrupt: false,
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let early: Vec<_> = recorded
        .lock()
        .iter()
        .filter(|f| f["type"] == "context")
        .cloned()
        .collect();
    assert!(early.is_empty(), "spoken over the reply: {early:?}");

    client
        .send_client(ClientMessage::Message(
            voice_pipes::transport::PipelineMessage::text(
                "that is all",
                voice_pipes::transport::MessageRole::User,
            ),
        ))
        .await
        .expect("text");
    let frames = wait_for_frame(&recorded, |f| f["type"] == "context").await;
    let said: Vec<_> = frames.iter().filter(|f| f["type"] == "context").collect();
    assert_eq!(said.len(), 1, "{frames:?}");
    assert_eq!(said[0]["respond"], true);
    assert!(
        said[0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("The kettle is on."),
        "{said:?}"
    );
    session.abort();
}

/// The vendor calls the slow server-side tool inside a reply, and ends the
/// reply when the tool's result reaches it.
fn a_tool_call_inside_a_reply(
    conn: usize,
    frame: &serde_json::Value,
    first_audio: bool,
) -> Vec<Reply> {
    if frame["type"] == "tool_result" {
        return vec![Reply::Send(serde_json::json!({ "type": "done" }))];
    }
    let mut replies = a_reply_left_open(conn, frame, first_audio);
    if first_audio {
        replies.push(Reply::Send(serde_json::json!({
            "type": "tool_call",
            "call_id": "c1",
            "name": "lookup",
            "arguments": "{}",
        })));
    }
    replies
}

/// A tool result that arrives while a reply is coming is sent at once, and
/// the request to respond to it is held until the reply has ended: the
/// vendor is asked once, after the result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_request_to_answer_a_tool_result_waits_for_the_reply_to_end() {
    register();
    let (url, recorded) = start_vendor(a_tool_call_inside_a_reply).await;
    let (_client, session) = mid_reply_on(config_with(&url, "kick = true"), &recorded).await;

    let frames = wait_for_frame(&recorded, |f| f["type"] == "kick").await;
    let order: Vec<&str> = frames
        .iter()
        .filter_map(|f| f["type"].as_str())
        .filter(|t| *t == "tool_result" || *t == "kick")
        .collect();
    assert_eq!(order, ["tool_result", "kick"], "{frames:?}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let kicks = recorded
        .lock()
        .iter()
        .filter(|f| f["type"] == "kick")
        .count();
    assert_eq!(kicks, 1, "the vendor was asked to respond more than once");
    session.abort();
}

/// A vendor whose replies end by going quiet: the session treats the reply
/// as over once nothing has come for the idle window, reports the turn and
/// listens again, though the vendor never says the reply is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_that_goes_quiet_is_ended_after_the_idle_window() {
    register();
    let (url, recorded) = start_vendor(a_reply_left_open).await;
    let (client, session) = open_session(config_with(&url, "idle_ms = 150")).await;
    speak_after_handshake(&client, &recorded).await;

    let seen = read_through(&client, |m| is_state(m, PipelineState::Listening)).await;
    assert_eq!(
        control_tokens(&seen),
        [
            "state:speaking",
            "turn_metrics:interrupted=false",
            "state:listening",
        ]
    );
    session.abort();
}
