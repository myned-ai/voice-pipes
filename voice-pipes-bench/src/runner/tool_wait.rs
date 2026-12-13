//! Slow-task scenario runner: drives `ScenarioInput::ToolWait`. The
//! benchmark is the client of a client tool: it declares the tool, lets the
//! agent call it, holds the result for the configured delay, and listens to
//! what the caller hears meanwhile.

use super::*;
use voice_pipes::transport::wire::{BinaryHeader, MSG_TYPE_AUDIO_PCM_I16};

/// Drive a `ScenarioInput::ToolWait` scenario.
pub(super) async fn run_tool_wait_scenario(
    ws_url: &str,
    experiment_id: &str,
    scenario: &TestScenario,
    request: &ConversationTurn,
    tool: &SlowTool,
    during_wait: Option<&DuringWait>,
    config: &RunnerConfig,
) -> ScenarioResult {
    let expected = scenario.expected.clone().unwrap_or_default();
    let session = run_tool_wait_session(
        ws_url,
        experiment_id,
        &scenario.id,
        request,
        tool,
        during_wait,
        config,
    )
    .await;

    let mut session_ids = Vec::new();
    let mut result = ToolWaitResult {
        delay_ms: tool.delay_ms,
        ..Default::default()
    };
    let mut last_error: Option<String> = None;
    match session {
        Ok(s) => {
            session_ids.extend(s.session_id);
            result = s.result;
        }
        Err(e) => last_error = Some(format!("tool_wait session failed: {e}")),
    }

    let mut expectation_failures: Vec<String> = Vec::new();
    if last_error.is_none() {
        score_tool_wait(&expected, tool, &result, &mut expectation_failures);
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
        latency_samples: result
            .first_heard_ms
            .map(|ms| ms as f64)
            .into_iter()
            .collect(),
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
        turns: None,
        barge_in: None,
        synthetic_caller: None,
        gym: None,
        tool_wait: Some(result),
    }
}

pub(super) struct ToolWaitSessionOutcome {
    session_id: Option<String>,
    result: ToolWaitResult,
}

/// One session: ask, answer the call late, listen throughout.
pub(super) async fn run_tool_wait_session(
    ws_url: &str,
    experiment_id: &str,
    scenario_id: &str,
    request: &ConversationTurn,
    tool: &SlowTool,
    during_wait: Option<&DuringWait>,
    config: &RunnerConfig,
) -> anyhow::Result<ToolWaitSessionOutcome> {
    let ws_stream = connect_worker(ws_url).await?;
    let (mut sink, mut stream) = ws_stream.split();
    let session_id = open_session_with_tool(&mut sink, &mut stream, tool).await?;

    let sent_at = Instant::now();
    send_turn_input(&mut sink, experiment_id, scenario_id, request, config).await?;
    let mut client = ToolWaitClient {
        sink: &mut sink,
        stream: &mut stream,
        watch: WaitWatch::new(sent_at, &tool.name),
        uplink: MicUplink::default(),
    };
    client.run(scenario_id, tool, during_wait, config).await?;
    let result = client.watch.result(tool);
    let _ = sink.send(Message::Close(None)).await;
    Ok(ToolWaitSessionOutcome { session_id, result })
}

/// Configure the session with the tool declared, and wait until it is ready.
async fn open_session_with_tool<Si, St>(
    sink: &mut Si,
    stream: &mut St,
    tool: &SlowTool,
) -> anyhow::Result<Option<String>>
where
    Si: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
    St: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let configure = serde_json::json!({
        "type": "control",
        "payload": {
            "action": "configure",
            "audio_format": "pcm_i16_le",
            "sample_rate": CLIENT_RATE,
            "output_sample_rate": CLIENT_RATE,
            "tags": ["benchmark"],
            "options": {
                "client_tools": [{
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                    "speak_on_result": tool.speak_on_result,
                }]
            }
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

// ── The client ──────────────────────────────────────────────

/// The caller's side of one slow-task session: reads the socket at every
/// moment, reports playback as a browser does, and answers the tool call
/// when the scenario says.
struct ToolWaitClient<'a, Si, St> {
    sink: &'a mut Si,
    stream: &'a mut St,
    watch: WaitWatch,
    uplink: MicUplink,
}

impl<Si, St> ToolWaitClient<'_, Si, St>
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
                    .map_err(|e| anyhow::anyhow!("ws send mic audio: {e}"))?;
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

    /// The whole wait: until the agent has spoken about the result and
    /// played it out, or has been quiet for the settle time after it.
    async fn run(
        &mut self,
        scenario_id: &str,
        tool: &SlowTool,
        during_wait: Option<&DuringWait>,
        config: &RunnerConfig,
    ) -> anyhow::Result<()> {
        let deadline = Instant::now() + config.scenario_timeout;
        let delay = Duration::from_millis(tool.delay_ms);
        loop {
            let now = Instant::now();
            let mut due: Vec<Instant> = Vec::new();
            if let Some(call) = self.watch.call_at() {
                if self.watch.result_sent_at.is_none() {
                    let at = call + delay;
                    if now >= at {
                        self.answer(tool).await?;
                    } else {
                        due.push(at);
                    }
                }
                if let Some(say) = during_wait
                    && self.watch.interjected_at.is_none()
                {
                    let at = call + Duration::from_millis(say.at_ms);
                    if now >= at {
                        self.interject(scenario_id, say).await?;
                    } else {
                        due.push(at);
                    }
                }
            }
            let now = Instant::now();
            if self
                .watch
                .done(now, tool.speak_on_result, config.settle_timeout)
            {
                return Ok(());
            }
            if now >= deadline {
                if self.watch.call_at().is_none() && self.watch.other_tool.is_none() {
                    anyhow::bail!("timeout: the agent never called the tool {:?}", tool.name);
                }
                return Ok(());
            }
            // `done` comes true with time alone, so look again soon.
            let wake = due
                .into_iter()
                .chain([deadline, now + Duration::from_millis(100)])
                .min()
                .unwrap_or(deadline);
            if !self.step(wake).await? {
                return Ok(());
            }
            if let Some(m) = self.watch.server_error.take() {
                warn!(message = %m, "tool_wait: server error during the wait");
            }
        }
    }

    /// Send the tool's result.
    async fn answer(&mut self, tool: &SlowTool) -> anyhow::Result<()> {
        let Some(call_id) = self.watch.call_id().map(str::to_string) else {
            return Ok(());
        };
        self.send_json(&serde_json::json!({
            "type": "control",
            "payload": {
                "action": "client_tool_result",
                "call_id": call_id,
                "phase": "completed",
                "result": tool.result,
            }
        }))
        .await?;
        self.watch.result_sent_at = Some(Instant::now());
        Ok(())
    }

    /// The caller says something while the tool runs.
    async fn interject(&mut self, scenario_id: &str, say: &DuringWait) -> anyhow::Result<()> {
        match &say.input {
            TurnInput::Text { text } => {
                self.send_json(&serde_json::json!({
                    "type": "message",
                    "payload": {
                        "kind": "text",
                        "text": text,
                        "role": "user",
                        "message_id": format!("bench-{scenario_id}-during-wait"),
                    }
                }))
                .await?;
            }
            TurnInput::Audio { path } => {
                let clip = load_interrupt_audio(path).await?;
                self.uplink.start(clip.frames);
            }
        }
        self.watch.interjected_at = Some(Instant::now());
        Ok(())
    }
}

// ── What the caller sees ────────────────────────────────────

struct Call {
    id: String,
    at: Instant,
}

/// What arrived on the socket over the wait. Holds no socket: it is fed
/// frames with the time they arrived and says which playback reports to
/// send.
pub(super) struct WaitWatch {
    tool_name: String,
    /// When the request went out.
    sent_at: Instant,
    /// In the order they were last captioned: audio belongs to the last one.
    turns: Vec<AgentTurn>,
    call: Option<Call>,
    /// A tool the agent called that is not the declared one.
    pub(super) other_tool: Option<String>,
    pub(super) result_sent_at: Option<Instant>,
    pub(super) interjected_at: Option<Instant>,
    last_content: Option<Instant>,
    /// A turn begun after the result went out has its metrics.
    result_completed: bool,
    pub(super) server_error: Option<String>,
    pub(super) closing: bool,
}

impl WaitWatch {
    pub(super) fn new(sent_at: Instant, tool_name: &str) -> Self {
        Self {
            tool_name: tool_name.to_string(),
            sent_at,
            turns: Vec::new(),
            call: None,
            other_tool: None,
            result_sent_at: None,
            interjected_at: None,
            last_content: None,
            result_completed: false,
            server_error: None,
            closing: false,
        }
    }

    pub(super) fn call_at(&self) -> Option<Instant> {
        self.call.as_ref().map(|c| c.at)
    }

    fn call_id(&self) -> Option<&str> {
        self.call.as_ref().map(|c| c.id.as_str())
    }

    /// Whether the wait has run its course: the agent has spoken about the
    /// result (when it is to be spoken) and everything has played out and
    /// gone quiet, or nothing has come for `settle` since the result went
    /// out.
    fn done(&self, now: Instant, spoken: bool, settle: Duration) -> bool {
        const QUIET: Duration = Duration::from_millis(500);
        let Some(result_at) = self.result_sent_at else {
            // A call to the wrong tool is never answered: give up once quiet.
            return self.other_tool.is_some() && now >= self.last_content.unwrap_or(now) + settle;
        };
        let all_settled = self.turns.iter().all(|t| t.settled);
        let quiet_since = |after: Duration| {
            self.last_content.is_none_or(|at| now >= at + after)
                && self.turns.iter().all(|t| !t.clock.is_playing(now))
        };
        let answered = (!spoken || self.result_completed) && all_settled && quiet_since(QUIET);
        answered || now >= result_at.max(self.last_content.unwrap_or(result_at)) + settle
    }

    fn turn_mut(&mut self, id: u32) -> &mut AgentTurn {
        let turn = match self.turns.iter().position(|t| t.id == id) {
            Some(at) => self.turns.remove(at),
            None => AgentTurn::new(id),
        };
        self.turns.push(turn);
        self.turns.last_mut().expect("just pushed")
    }

    /// When the next complete utterance will have played out.
    fn next_playback_end(&self) -> Option<Instant> {
        self.turns
            .iter()
            .filter(|t| t.ended && !t.settled)
            .filter_map(|t| t.clock.ends_at())
            .min()
    }

    /// `playback_complete` for every utterance that has played out by `now`.
    fn finished_playing(&mut self, now: Instant) -> Vec<serde_json::Value> {
        self.turns
            .iter_mut()
            .filter(|t| t.ended && !t.settled && !t.clock.is_playing(now))
            .map(|t| {
                t.settled = true;
                playback_complete(t.id)
            })
            .collect()
    }

    pub(super) fn on_audio(&mut self, now: Instant, bytes: &[u8]) {
        let Ok((header, payload)) = BinaryHeader::decode(bytes) else {
            return;
        };
        if header.msg_type != MSG_TYPE_AUDIO_PCM_I16 {
            return;
        }
        let samples = (payload.len() / 2) as u64;
        let audio = Duration::from_micros(samples * 1_000_000 / u64::from(CLIENT_RATE));
        self.last_content = Some(now);
        let Some(turn) = self.turns.last_mut() else {
            return;
        };
        turn.ended |= header.is_end_of_utterance() || header.is_end_of_response();
        if !turn.settled && !audio.is_zero() {
            turn.first_audio_at.get_or_insert(now);
            turn.clock.push(now, audio);
        }
    }

    /// Take in one JSON frame; returns the reports to send back.
    pub(super) fn on_text(&mut self, now: Instant, text: &str) -> Vec<serde_json::Value> {
        let Ok(env) = serde_json::from_str::<JsonEnvelope>(text) else {
            return Vec::new();
        };
        self.last_content = Some(now);
        match env.msg_type.as_str() {
            "message" => self.on_message(now, &env.payload),
            "audio_meta" => self.on_caption(&env.payload),
            "control" => return self.on_control(now, &env.payload),
            _ => {}
        }
        Vec::new()
    }

    fn on_message(&mut self, now: Instant, payload: &serde_json::Value) {
        if str_at(payload, "kind") != Some("trigger_action") {
            return;
        }
        // The command's fields sit in the message's own `payload`.
        let command = payload.get("payload").unwrap_or(payload);
        let name = str_at(command, "name").unwrap_or("");
        let id = str_at(command, "call_id").unwrap_or("");
        if name == self.tool_name {
            if self.call.is_none() {
                self.call = Some(Call {
                    id: id.to_string(),
                    at: now,
                });
            }
        } else {
            self.other_tool.get_or_insert_with(|| name.to_string());
        }
    }

    fn on_caption(&mut self, payload: &serde_json::Value) {
        let Some(id) = utterance_id(payload) else {
            return;
        };
        let full = str_at(payload, "full_text").map(String::from);
        let caption = str_at(payload, "text").map(String::from);
        let turn = self.turn_mut(id);
        if let Some(full) = full {
            turn.full_text = Some(full);
        }
        if let Some(text) = caption
            && !turn.captions_seen.is_repeat(payload)
        {
            turn.captions.push(text);
        }
    }

    fn on_control(&mut self, now: Instant, payload: &serde_json::Value) -> Vec<serde_json::Value> {
        match str_at(payload, "action").unwrap_or("") {
            "clear_audio" => return self.on_clear_audio(now, payload),
            "turn_metrics" => {
                let snapshot = payload.get("snapshot").unwrap_or(&serde_json::Value::Null);
                let id = utterance_id(snapshot);
                if let Some(turn) = self.turns.iter_mut().find(|t| Some(t.id) == id) {
                    if let Some(text) = str_at(snapshot, "llm_response_text")
                        && text.len() > turn.text().len()
                    {
                        turn.full_text = Some(text.to_string());
                    }
                    if let Some(sent) = self.result_sent_at
                        && turn.first_audio_at.is_none_or(|at| at >= sent)
                    {
                        self.result_completed = true;
                    }
                }
            }
            "error" => {
                self.server_error =
                    Some(str_at(payload, "message").unwrap_or("unknown").to_string());
            }
            "closing" => self.closing = true,
            _ => {}
        }
        Vec::new()
    }

    /// Flush like a browser does: drop what is buffered, then tell the engine
    /// how much was played and that playback is over.
    fn on_clear_audio(
        &mut self,
        now: Instant,
        payload: &serde_json::Value,
    ) -> Vec<serde_json::Value> {
        let id = utterance_id(payload).or_else(|| self.turns.last().map(|t| t.id));
        let Some(id) = id else { return Vec::new() };
        let Some(turn) = self.turns.iter_mut().find(|t| t.id == id) else {
            return Vec::new();
        };
        let played = turn.clock.played(now);
        turn.settled = true;
        vec![playback_report(id, played), playback_complete(id)]
    }

    /// What it amounts to.
    pub(super) fn result(&self, tool: &SlowTool) -> ToolWaitResult {
        let since_sent = |at: Instant| at.duration_since(self.sent_at).as_millis() as u64;
        let mut spoken: Vec<&AgentTurn> = self
            .turns
            .iter()
            .filter(|t| t.first_audio_at.is_some())
            .collect();
        spoken.sort_by_key(|t| t.first_audio_at);
        let before_result = |t: &AgentTurn| {
            self.result_sent_at
                .is_none_or(|sent| t.first_audio_at.is_some_and(|at| at < sent))
        };
        let heard_while_waiting = spoken
            .iter()
            .filter(|t| before_result(t))
            .map(|t| HeardWhileWaiting {
                at_ms: t.first_audio_at.map_or(0, since_sent),
                text: Some(t.text()).filter(|s| !s.trim().is_empty()),
                duration_ms: t.clock.received().as_millis() as u64,
            })
            .collect();
        let result_turn = spoken.iter().find(|t| !before_result(t));
        let result_first_audio = result_turn.and_then(|t| t.first_audio_at);
        // The window the caller waited through: from the request to hearing
        // the result, or to the result going out when nothing is said of it.
        let window_end = if tool.speak_on_result {
            result_first_audio
        } else {
            self.result_sent_at
        };
        ToolWaitResult {
            tool_called: self.call.is_some(),
            other_tool: self.other_tool.clone(),
            called_at_ms: self.call_at().map(since_sent),
            delay_ms: tool.delay_ms,
            result_sent_at_ms: self.result_sent_at.map(since_sent),
            heard_while_waiting,
            first_heard_ms: spoken
                .first()
                .and_then(|t| t.first_audio_at)
                .map(since_sent),
            longest_silence_ms: window_end
                .map(|end| longest_gap(self.sent_at, end, &spoken).as_millis() as u64),
            result_spoken: result_turn.is_some(),
            result_heard_ms: result_first_audio
                .zip(self.result_sent_at)
                .map(|(heard, sent)| heard.duration_since(sent).as_millis() as u64),
            result_text: result_turn
                .map(|t| t.text())
                .filter(|s| !s.trim().is_empty()),
            interjected_at_ms: self.interjected_at.map(since_sent),
        }
    }
}

/// The longest stretch between `from` and `to` in which none of `turns`
/// was playing.
fn longest_gap(from: Instant, to: Instant, turns: &[&AgentTurn]) -> Duration {
    let mut covered_until = from;
    let mut longest = Duration::ZERO;
    for turn in turns {
        let Some(start) = turn.first_audio_at else {
            continue;
        };
        if start >= to {
            break;
        }
        longest = longest.max(start.saturating_duration_since(covered_until));
        let end = turn.clock.ends_at().unwrap_or(start).min(to);
        covered_until = covered_until.max(end);
    }
    longest.max(to.saturating_duration_since(covered_until))
}

fn str_at<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(serde_json::Value::as_str)
}

// ── Scoring ─────────────────────────────────────────────────

pub(super) fn score_tool_wait(
    expected: &ScenarioExpected,
    tool: &SlowTool,
    result: &ToolWaitResult,
    failures: &mut Vec<String>,
) {
    if !result.tool_called {
        match &result.other_tool {
            Some(other) => failures.push(format!(
                "the agent called {other:?}, not the declared tool {:?}",
                tool.name
            )),
            None => failures.push(format!("the agent did not call the tool {:?}", tool.name)),
        }
    }
    // A cap on something that was not measured has not been met.
    for (name, cap, actual) in [
        (
            "first_phrase_within_ms",
            expected.first_phrase_within_ms,
            result.first_heard_ms,
        ),
        (
            "max_silence_ms",
            expected.max_silence_ms,
            result.longest_silence_ms,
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
    if expected.no_wait_phrase
        && let Some(called) = result.called_at_ms
    {
        for said in result
            .heard_while_waiting
            .iter()
            .filter(|h| h.at_ms >= called)
        {
            failures.push(format!(
                "no_wait_phrase: the agent said {:?} while the tool ran",
                said.text.as_deref().unwrap_or("(no text)")
            ));
        }
    }
    if let Some(want) = expected.result_spoken
        && want != result.result_spoken
    {
        failures.push(if want {
            "result_spoken: the agent said nothing about the result".to_string()
        } else {
            format!(
                "result_spoken: the agent spoke about the result anyway: {:?}",
                result.result_text.as_deref().unwrap_or("(no text)")
            )
        });
    }
    let said: Vec<String> = result
        .heard_while_waiting
        .iter()
        .filter_map(|h| h.text.clone())
        .chain(result.result_text.clone())
        .map(|t| t.to_lowercase())
        .collect();
    for want in &expected.pipeline_must_say {
        if !said.iter().any(|t| t.contains(&want.to_lowercase())) {
            failures.push(format!(
                "pipeline_must_say: {want:?} not found in any agent transcript"
            ));
        }
    }
    for forbidden in &expected.must_not_say {
        if said.iter().any(|t| t.contains(&forbidden.to_lowercase())) {
            failures.push(format!("must_not_say: the agent said {forbidden:?}"));
        }
    }
}

#[cfg(test)]
#[path = "tests/tool_wait.rs"]
mod tests;
