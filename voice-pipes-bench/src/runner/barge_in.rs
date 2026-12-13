//! Barge-in scenario runner: drives `ScenarioInput::BargeIn`, firing an
//! interrupt mid-utterance and scoring the recovery.

use super::*;

/// Drive a `ScenarioInput::BargeIn` scenario.
///
/// Supports all three `InterruptMode` variants:
/// - `ClientCancel` -- sends `{action:"cancel"}`.
/// - `InjectAudio` -- speaks a clip as live mic audio while the assistant
///   is speaking; the pipeline's server-side VAD fires the barge-in.
/// - `InjectText` -- sends a `text` turn during playback; the pipeline
///   takes the early-barge path and pre-empts the in-flight utterance.
pub(super) async fn run_barge_in_scenario(
    ws_url: &str,
    experiment_id: &str,
    scenario: &TestScenario,
    initial: &ConversationTurn,
    interrupt: &InterruptSpec,
    follow_up: Option<&ConversationTurn>,
    config: &RunnerConfig,
) -> ScenarioResult {
    let session = run_barge_in_session(
        ws_url,
        experiment_id,
        &scenario.id,
        initial,
        interrupt,
        follow_up,
        config,
    )
    .await;

    let mut session_ids = Vec::new();
    let mut turn_results: Vec<TurnResult> = Vec::new();
    let expected = scenario.expected.clone().unwrap_or_default();
    let mut barge_in_result = BargeInResult {
        expected_no_interrupt: expected.must_not_interrupt,
        ..Default::default()
    };
    let mut last_error: Option<String> = None;
    let mut latency_samples: Vec<f64> = Vec::new();

    match session {
        Ok(mut s) => {
            let caller = match &interrupt.mode {
                InterruptMode::InjectText { text } => Some(text.as_str()),
                _ => None,
            };
            measure_reaction(&mut s, caller, &expected, config.reaction_judge.as_deref()).await;
            if let Some(sid) = s.session_id {
                session_ids.push(sid);
            }
            barge_in_result = s.barge_in;
            barge_in_result.expected_no_interrupt = expected.must_not_interrupt;
            if let Some(ms) = s.initial_turn.e2e_latency_ms {
                latency_samples.push(ms);
            }
            turn_results.push(s.initial_turn);
            for t in s.reply_turn.into_iter().chain(s.follow_up_turn) {
                if let Some(ms) = t.e2e_latency_ms {
                    latency_samples.push(ms);
                }
                turn_results.push(t);
            }
        }
        Err(e) => {
            last_error = Some(format!("barge_in session failed: {e}"));
        }
    }

    let mut expectation_failures: Vec<String> = Vec::new();
    if scenario.expected.is_some() {
        // The interrupted turn holds the old reply, not an answer to judge.
        score_barge_in(
            &expected,
            &barge_in_result,
            turn_results.get(1..).unwrap_or_default(),
            &mut expectation_failures,
        );
    }

    let status = if last_error.is_some() {
        ScenarioRunStatus::Error
    } else if expectation_failures.is_empty() {
        ScenarioRunStatus::Passed
    } else {
        ScenarioRunStatus::Failed
    };

    ScenarioResult {
        scenario_id: scenario.id.clone(),
        scenario_name: scenario.name.clone(),
        session_ids,
        status,
        metrics: ScenarioMetrics::default(),
        latency_samples,
        scoring: Some(ScenarioScoring {
            wer: None,
            cer: None,
            quality_score: None,
            quality_reasoning: None,
            expectations_met: expectation_failures.is_empty(),
            expectation_failures,
        }),
        error_message: last_error,
        repetitions_failed: None,
        tts_entries: None,
        turns: if turn_results.is_empty() {
            None
        } else {
            Some(turn_results)
        },
        barge_in: Some(barge_in_result),
        synthetic_caller: None,
        gym: None,
        tool_wait: None,
    }
}

pub(super) struct BargeInSessionOutcome {
    session_id: Option<String>,
    initial_turn: TurnResult,
    barge_in: BargeInResult,
    /// What the agent said to the interrupting words; `None` for a bare cancel.
    reply_turn: Option<TurnResult>,
    /// The scripted turn after that.
    follow_up_turn: Option<TurnResult>,
    /// The agent answered with audio whose text never reached the client.
    spoke_without_text: bool,
}

/// Label what the agent did with its old reply, when that can be told.
async fn measure_reaction(
    session: &mut BargeInSessionOutcome,
    caller: Option<&str>,
    expected: &ScenarioExpected,
    judge: Option<&dyn crate::reaction::ReactionJudge>,
) {
    use crate::reaction::{ReactionCase, classify, unheard_part};

    let barge = &mut session.barge_in;
    if !barge.interrupted {
        barge.reaction =
            (barge.fired_while_speaking == Some(true)).then_some(InterruptReaction::KeptTalking);
        return;
    }
    let next = session
        .reply_turn
        .as_ref()
        .or(session.follow_up_turn.as_ref());
    let Some(turn) = next else {
        return;
    };
    if session.spoke_without_text || turn.error.is_some() {
        return;
    }
    let reply = turn.response_text.clone().unwrap_or_default();
    // Silence needs no knowledge of the old reply; anything else does.
    if barge.heard_text.is_none() && !reply.is_empty() {
        return;
    }
    let heard = barge.heard_text.clone().unwrap_or_default();
    let case = ReactionCase {
        unheard: unheard_part(
            &heard,
            session
                .initial_turn
                .response_text
                .as_deref()
                .unwrap_or_default(),
            expected.initial_reply.as_deref(),
        ),
        heard,
        caller: caller
            .or(turn.stt_text.as_deref())
            .unwrap_or_default()
            .to_string(),
        reply,
        answer: expected.pipeline_must_say.clone(),
    };
    let mut reaction = classify(&case);
    if reaction == InterruptReaction::Unclear
        && let Some(judge) = judge
    {
        match judge.judge(&case).await {
            Ok(verdict) => {
                reaction = verdict;
                barge.reaction_judged = true;
            }
            Err(e) => warn!(error = %e, "reaction judge failed; leaving the reaction unclear"),
        }
    }
    barge.reaction = Some(reaction);
}

pub(super) async fn run_barge_in_session(
    ws_url: &str,
    experiment_id: &str,
    scenario_id: &str,
    initial: &ConversationTurn,
    interrupt: &InterruptSpec,
    follow_up: Option<&ConversationTurn>,
    config: &RunnerConfig,
) -> anyhow::Result<BargeInSessionOutcome> {
    let ws_stream = connect_worker(ws_url).await?;
    let (mut sink, mut stream) = ws_stream.split();
    let session_id = open_session(&mut sink, &mut stream).await?;

    let initial_sent_at = Instant::now();
    send_turn_input(&mut sink, experiment_id, scenario_id, initial, config).await?;

    let mut client = BargeInClient {
        sink: &mut sink,
        stream: &mut stream,
        watch: InterruptWatch::default(),
        uplink: MicUplink::default(),
    };
    client
        .wait_until_due(interrupt.fire_on, config.scenario_timeout)
        .await?;
    let asked_at = client.fire(&interrupt.mode, scenario_id).await?;
    // A bare cancel says nothing to answer. Otherwise the interrupting words
    // are the next user turn, and the answer may arrive interleaved with
    // residue of the cancelled reply: collect until quiet, or, with a scripted
    // follow-up waiting, until the agent has answered.
    let until = match (&interrupt.mode, follow_up) {
        (InterruptMode::ClientCancel, _) => Until::Settled,
        (_, Some(_)) => Until::Answered,
        (_, None) => Until::Quiet,
    };
    client.collect(until, config).await?;
    let watch = client.watch;

    let follow_up_turn = if let Some(turn) = follow_up {
        Some(
            run_one_turn(
                &mut sink,
                &mut stream,
                experiment_id,
                scenario_id,
                turn,
                config,
            )
            .await,
        )
    } else {
        None
    };
    let reply_turn = (until != Until::Settled).then(|| watch.reply_turn(asked_at));
    let last_turn = follow_up_turn.as_ref().or(reply_turn.as_ref());
    let _ = sink.send(Message::Close(None)).await;

    Ok(BargeInSessionOutcome {
        session_id,
        initial_turn: watch.initial_turn(&initial.id, initial_sent_at),
        barge_in: BargeInResult {
            follow_up_completed: last_turn.is_some_and(|t| t.completed),
            ..watch.result(trigger_for_mode(&interrupt.mode))
        },
        spoke_without_text: until != Until::Settled && watch.spoke_without_text(),
        reply_turn,
        follow_up_turn,
    })
}

/// Configure the session and wait until it is ready; returns its id.
async fn open_session<Si, St>(sink: &mut Si, stream: &mut St) -> anyhow::Result<Option<String>>
where
    Si: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
    St: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    // The output rate is pinned: left out, the server sends the synthesiser's
    // own rate and every duration counted from the audio is wrong.
    let configure = serde_json::json!({
        "type": "control",
        "payload": {
            "action": "configure",
            "audio_format": "pcm_i16_le",
            "sample_rate": CLIENT_RATE,
            "output_sample_rate": CLIENT_RATE,
            "tags": ["benchmark"]
        }
    });
    sink.send(Message::Text(configure.to_string().into()))
        .await?;
    let ready = async {
        while let Some(msg) = stream.next().await {
            if let Ok(Message::Text(text)) = msg
                && let Ok(env) = serde_json::from_str::<JsonEnvelope>(&text)
                && env.msg_type == "control"
                && env.payload.get("action").and_then(|v| v.as_str()) == Some("session_ready")
            {
                let id = env.payload.get("session_id").and_then(|v| v.as_str());
                return Ok(id.map(String::from));
            }
        }
        Err(anyhow::anyhow!("WS closed before SessionReady"))
    };
    timeout(Duration::from_secs(10), ready)
        .await
        .map_err(|_elapsed| anyhow::anyhow!("SessionReady timeout"))?
}

/// What ends the watch over an interruption.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Until {
    /// The pipeline listens again, or was not interrupted and has finished.
    Settled,
    /// The agent has answered the interrupting words.
    Answered,
    /// Nothing more comes.
    Quiet,
}

/// Mic frames still to be spoken, one every 20 ms like a live microphone.
/// Provider turn-taking (notably `ElevenLabs` Agents) assumes that cadence and
/// can drop a burst.
#[derive(Default)]
pub(super) struct MicUplink {
    pub(super) frames: std::collections::VecDeque<Vec<u8>>,
    pacer: Option<tokio::time::Interval>,
    /// When the last frame so far went out.
    pub(super) last_sent: Option<Instant>,
}

impl MicUplink {
    pub(super) fn start(&mut self, frames: Vec<Vec<u8>>) {
        self.frames = frames.into();
        self.pacer = Some(tokio::time::interval(Duration::from_millis(20)));
    }

    /// The next frame when it is due; never resolves when there is none.
    pub(super) async fn next(&mut self) -> Vec<u8> {
        if let Some(pacer) = self.pacer.as_mut()
            && !self.frames.is_empty()
        {
            pacer.tick().await;
            if let Some(frame) = self.frames.pop_front() {
                return frame;
            }
        }
        std::future::pending().await
    }
}

/// The caller's side of one barge-in session. Reads the socket at every moment,
/// so arrival times are real, and reports playback as a browser does.
struct BargeInClient<'a, Si, St> {
    sink: &'a mut Si,
    stream: &'a mut St,
    watch: InterruptWatch,
    uplink: MicUplink,
}

impl<Si, St> BargeInClient<'_, Si, St>
where
    Si: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
    St: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    async fn send_json(&mut self, msg: &serde_json::Value) -> anyhow::Result<()> {
        self.sink
            .send(Message::Text(msg.to_string().into()))
            .await
            .map_err(|e| anyhow::anyhow!("ws send: {e}"))
    }

    /// Handle the next thing that happens, or return at `wake`. `false` when
    /// the connection is over.
    async fn step(&mut self, wake: Instant) -> anyhow::Result<bool> {
        let wake = self
            .watch
            .next_playback_end()
            .map_or(wake, |end| end.min(wake));
        let mut reports = Vec::new();
        tokio::select! {
            msg = self.stream.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    reports = self.watch.on_text(Instant::now(), &text);
                }
                Some(Ok(Message::Binary(bytes))) => self.watch.on_audio(Instant::now(), &bytes),
                Some(Ok(Message::Close(_)) | Err(_)) | None => return Ok(false),
                Some(Ok(_)) => {}
            },
            frame = self.uplink.next() => {
                self.sink
                    .send(Message::Binary(frame.into()))
                    .await
                    .map_err(|e| anyhow::anyhow!("ws send interrupt audio: {e}"))?;
                self.uplink.last_sent = Some(Instant::now());
            }
            () = tokio::time::sleep_until(wake.into()) => {}
        }
        reports.extend(self.watch.finished_playing(Instant::now()));
        for report in &reports {
            self.send_json(report).await?;
        }
        Ok(!self.watch.closing)
    }

    /// Listen to the agent until the moment to interrupt it.
    async fn wait_until_due(
        &mut self,
        fire_on: InterruptFireOn,
        limit: Duration,
    ) -> anyhow::Result<()> {
        let offset = match fire_on {
            InterruptFireOn::TtsStarted | InterruptFireOn::FirstAudio => Duration::ZERO,
            InterruptFireOn::PlaybackOffset { offset_ms } => Duration::from_millis(offset_ms),
        };
        let deadline = Instant::now() + limit;
        loop {
            let due = self.watch.first_audio_at().map(|first| first + offset);
            let now = Instant::now();
            if due.is_some_and(|due| now >= due) {
                return Ok(());
            }
            if now >= deadline {
                anyhow::bail!("barge_in: timeout waiting for trigger event");
            }
            let open = self
                .step(due.map_or(deadline, |due| due.min(deadline)))
                .await?;
            if let Some(m) = self.watch.server_error.take() {
                anyhow::bail!("server error before trigger: {m}");
            }
            if !open {
                anyhow::bail!("ws closed before trigger");
            }
        }
    }

    /// Interrupt. Returns when the caller finishes saying it.
    async fn fire(&mut self, mode: &InterruptMode, scenario_id: &str) -> anyhow::Result<Instant> {
        let mut speech = Duration::ZERO;
        match mode {
            InterruptMode::ClientCancel => {
                self.send_json(&serde_json::json!({
                    "type": "control",
                    "payload": { "action": "cancel" }
                }))
                .await?;
            }
            InterruptMode::InjectText { text } => {
                self.send_json(&serde_json::json!({
                    "type": "message",
                    "payload": {
                        "kind": "text",
                        "text": text,
                        "role": "user",
                        "message_id": format!("bench-{scenario_id}-bargein"),
                    }
                }))
                .await?;
            }
            InterruptMode::InjectAudio { path } => {
                let clip = load_interrupt_audio(path).await?;
                speech = clip.speech;
                self.uplink.start(clip.frames);
            }
        }
        let now = Instant::now();
        self.watch.interrupt_fired(now);
        Ok(now + speech)
    }

    /// Watch what follows the interrupt, `until` its end or until the agent has
    /// been quiet for `settle_timeout`.
    async fn collect(&mut self, until: Until, config: &RunnerConfig) -> anyhow::Result<()> {
        let deadline = Instant::now() + config.scenario_timeout;
        loop {
            let now = Instant::now();
            let spoken = self.uplink.frames.is_empty();
            let done = match until {
                Until::Settled => self.watch.settled(),
                Until::Answered => self.watch.answered(now),
                Until::Quiet => false,
            };
            if spoken && done {
                return Ok(());
            }
            let busy_until = if spoken {
                self.watch.busy_until().max(self.uplink.last_sent)
            } else {
                None
            };
            let wake = (busy_until.unwrap_or(now) + config.settle_timeout).min(deadline);
            if now >= wake {
                return Ok(());
            }
            // `answered` comes true with time alone, so look again soon.
            let look_again = match until {
                Until::Answered => now + Duration::from_millis(100),
                Until::Settled | Until::Quiet => wake,
            };
            if !self.step(wake.min(look_again)).await? {
                return Ok(());
            }
            if let Some(m) = self.watch.server_error.take() {
                warn!(message = %m, "barge_in: server error after the interrupt");
            }
        }
    }
}

/// Helper: send a `ConversationTurn` input over an open sink.
pub(super) async fn send_turn_input<Si>(
    sink: &mut Si,
    experiment_id: &str,
    scenario_id: &str,
    turn: &ConversationTurn,
    config: &RunnerConfig,
) -> anyhow::Result<()>
where
    Si: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let msg = match &turn.input {
        TurnInput::Text { text } => serde_json::json!({
            "type": "message",
            "payload": {
                "kind": "text",
                "text": text,
                "role": "user",
                "message_id": format!("bench-{scenario_id}-{}", turn.id),
            }
        }),
        TurnInput::Audio { path } => serde_json::json!({
            "type": "control",
            "payload": {
                "action": "inject_audio",
                "source": path.display().to_string(),
                "scenario_id": scenario_id,
                "experiment_id": experiment_id,
                "speed": if config.inject_speed == 0.0 { 1.0 } else { config.inject_speed },
            }
        }),
    };
    sink.send(Message::Text(msg.to_string().into()))
        .await
        .map_err(|e| anyhow::anyhow!("ws send: {e}"))
}

/// A caller clip as client mic frames.
pub(super) struct InterruptAudio {
    pub(super) frames: Vec<Vec<u8>>,
    /// Length of the clip itself, without the silence after it.
    pub(super) speech: Duration,
}

/// Read a caller clip: a built-in one, or a WAV inside the working directory.
async fn read_interrupt_wav(
    path: &std::path::Path,
) -> anyhow::Result<voice_pipes::audio::AudioFrame> {
    use voice_pipes::audio::wav_reader::{read_wav, read_wav_bytes};

    if let Some(name) = path
        .to_str()
        .and_then(|p| p.strip_prefix(crate::clips::BUILTIN_PREFIX))
    {
        return read_wav_bytes(crate::clips::builtin(name)?);
    }
    // Containment (same untrusted-path concern as variant configs): the path comes
    // from the untrusted suite definition; require it inside the CWD.
    let base = std::env::current_dir()?.canonicalize()?;
    let canonical = tokio::fs::canonicalize(path)
        .await
        .map_err(|e| anyhow::anyhow!("interrupt audio {}: {e}", path.display()))?;
    if !canonical.starts_with(&base) {
        anyhow::bail!(
            "interrupt audio path {} escapes the working directory",
            path.display()
        );
    }
    read_wav(&canonical)
}

/// Pre-encode a 16 kHz mono clip as client mic frames: 20 ms chunks, silence
/// appended so server VADs see the utterance end, and the end-of-utterance
/// flag on the final frame.
pub(super) async fn load_interrupt_audio(path: &std::path::Path) -> anyhow::Result<InterruptAudio> {
    use voice_pipes::transport::wire::BinaryHeader;

    let frame = read_interrupt_wav(path).await?;
    if frame.channels != 1 || frame.sample_rate != 16_000 {
        anyhow::bail!(
            "interrupt audio must be 16 kHz mono (got {} Hz, {} ch) -- the \
             benchmark session negotiates a 16 kHz mic uplink",
            frame.sample_rate,
            frame.channels
        );
    }

    const SAMPLES_PER_FRAME: usize = 320; // 20 ms @ 16 kHz
    // A real mic keeps streaming silence after the words end, and some
    // provider endpointers (ElevenLabs Agents) only finalise the user turn
    // while the audio timeline keeps advancing — a stream that stops dead
    // shortly after speech leaves the utterance uncommitted and the agent
    // never answers. Providers that endpoint quickly just ignore the tail.
    const TRAILING_SILENCE_SAMPLES: usize = 64_000; // 4 s

    let speech = Duration::from_millis(frame.samples.len() as u64 * 1000 / u64::from(CLIENT_RATE));
    let mut samples = frame.samples;
    samples.extend(std::iter::repeat_n(0i16, TRAILING_SILENCE_SAMPLES));

    let total_frames = samples.len().div_ceil(SAMPLES_PER_FRAME).max(1);
    let mut frames = Vec::with_capacity(total_frames);
    for (idx, chunk) in samples.chunks(SAMPLES_PER_FRAME).enumerate() {
        let is_last = idx + 1 == total_frames;
        let header = BinaryHeader::audio_pcm(idx as u32, is_last, false);
        let mut payload = Vec::with_capacity(chunk.len() * 2);
        for s in chunk {
            payload.extend_from_slice(&s.to_le_bytes());
        }
        frames.push(header.encode_with_payload(&payload));
    }
    Ok(InterruptAudio { frames, speech })
}

/// Map an interrupt mode to its expected `interrupted.trigger` value.
pub(super) fn trigger_for_mode(mode: &InterruptMode) -> &'static str {
    match mode {
        InterruptMode::ClientCancel => "client_cancel",
        InterruptMode::InjectAudio { .. } => "server_vad",
        InterruptMode::InjectText { .. } => "early_barge",
    }
}

/// Apply scenario-level barge-in assertions.
pub(super) fn score_barge_in(
    expected: &ScenarioExpected,
    barge: &BargeInResult,
    turns: &[TurnResult],
    failures: &mut Vec<String>,
) {
    if expected.must_interrupt && !barge.interrupted {
        failures.push("must_interrupt: no interruption observed".into());
    }
    if expected.must_not_interrupt && barge.interrupted {
        failures.push(format!(
            "must_not_interrupt: false barge-in triggered (trigger={:?})",
            barge.trigger
        ));
    }
    if let Some(want) = expected.interruption_trigger {
        let observed = barge.trigger.as_deref().unwrap_or("");
        let matches = match want {
            ExpectedTrigger::Any => barge.interrupted,
            ExpectedTrigger::ClientCancel => observed == "client_cancel",
            ExpectedTrigger::ServerVad => observed == "server_vad",
            ExpectedTrigger::EarlyBarge => observed == "early_barge",
        };
        if !matches {
            failures.push(format!(
                "interruption_trigger: want {want:?}, got {observed:?}"
            ));
        }
    }
    score_caps(expected, barge, failures);
    if barge.fired_while_speaking == Some(false) {
        failures.push(
            "the agent was not speaking when the interrupt fired: ask for a longer reply \
             or fire earlier"
                .into(),
        );
    }
    score_reaction(expected, barge, failures);
    if expected.follow_up_must_complete && !barge.follow_up_completed {
        failures.push("follow_up_must_complete: follow-up turn did not complete".into());
    }
    for forbidden in &expected.follow_up_must_not_mention {
        let needle = forbidden.to_lowercase();
        let leaked = turns.iter().any(|t| {
            t.response_text
                .as_deref()
                .is_some_and(|r| r.to_lowercase().contains(&needle))
        });
        if leaked {
            failures.push(format!(
                "follow_up_must_not_mention: forbidden substring {forbidden:?} appeared in post-interrupt reply"
            ));
        }
    }
    // Same semantics as the synthetic-caller check: each substring must
    // appear in at least one agent transcript (case-insensitive). This is
    // what distinguishes a real post-interrupt answer from stray residue of
    // the cancelled response.
    for want in &expected.pipeline_must_say {
        let said = turns.iter().any(|t| {
            t.response_text
                .as_deref()
                .is_some_and(|r| r.to_lowercase().contains(&want.to_lowercase()))
        });
        if !said {
            failures.push(format!(
                "pipeline_must_say: {want:?} not found in any agent transcript"
            ));
        }
    }
    // Surface per-turn errors from the follow-up at scenario level too.
    for t in turns {
        if let Some(err) = &t.error {
            failures.push(format!("turn {}: {err}", t.turn_id));
        }
    }
}

/// The timing caps.
fn score_caps(expected: &ScenarioExpected, barge: &BargeInResult, failures: &mut Vec<String>) {
    // A cap on something that was not measured has not been met.
    for (name, cap, actual) in [
        (
            "max_barge_in_rtt_ms",
            expected.max_barge_in_rtt_ms,
            barge.barge_in_rtt_ms,
        ),
        (
            "max_tts_overrun_ms",
            expected.max_tts_overrun_ms,
            barge.tts_overrun_ms,
        ),
        (
            "max_recovery_ms",
            expected.max_recovery_ms,
            barge.recovery_ms,
        ),
    ] {
        match (cap, actual) {
            (Some(cap), Some(actual)) if actual > cap => {
                failures.push(format!("{name}: got {actual}ms, cap {cap}ms"));
            }
            (Some(cap), None) => failures.push(format!("{name}: not measured, cap {cap}ms")),
            _ => {}
        }
    }
}

/// What the agent did with its old reply.
fn score_reaction(expected: &ScenarioExpected, barge: &BargeInResult, failures: &mut Vec<String>) {
    if !expected.after_interrupt.is_empty() {
        let want = &expected.after_interrupt;
        match barge.reaction {
            Some(got) if want.contains(&got) => {}
            Some(got) => failures.push(format!(
                "after_interrupt: want one of {want:?}, got {got:?}"
            )),
            None => failures.push(format!(
                "after_interrupt: want one of {want:?}, not measured"
            )),
        }
    }
}

#[cfg(test)]
#[path = "tests/barge_in.rs"]
mod tests;
