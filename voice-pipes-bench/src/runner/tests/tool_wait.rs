use super::*;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn turn(id: u32, first_audio: Instant, audio: Duration) -> AgentTurn {
    let mut t = AgentTurn::new(id);
    t.first_audio_at = Some(first_audio);
    t.clock.push(first_audio, audio);
    t
}

#[test]
fn the_longest_gap_is_the_longest_stretch_without_agent_audio() {
    let t0 = Instant::now();
    // Silence 1 s, speech 2 s, silence 3 s, speech 1 s, silence 2 s.
    let a = turn(1, t0 + ms(1000), ms(2000));
    let b = turn(2, t0 + ms(6000), ms(1000));
    assert_eq!(longest_gap(t0, t0 + ms(9000), &[&a, &b]), ms(3000));
    // Nothing said at all: the whole window.
    assert_eq!(longest_gap(t0, t0 + ms(9000), &[]), ms(9000));
    // Overlapping audio counts once.
    let c = turn(3, t0 + ms(1500), ms(500));
    assert_eq!(longest_gap(t0, t0 + ms(9000), &[&a, &c, &b]), ms(3000));
}

fn lookup(delay_ms: u64) -> SlowTool {
    serde_json::from_value(serde_json::json!({
        "name": "lookup_order",
        "description": "Look up an order.",
        "delay_ms": delay_ms,
        "result": {"status": "shipped"},
    }))
    .unwrap()
}

fn heard(at_ms: u64, text: &str) -> HeardWhileWaiting {
    HeardWhileWaiting {
        at_ms,
        text: Some(text.to_string()),
        duration_ms: 1000,
    }
}

fn measured() -> ToolWaitResult {
    ToolWaitResult {
        tool_called: true,
        called_at_ms: Some(1200),
        delay_ms: 6000,
        result_sent_at_ms: Some(7200),
        heard_while_waiting: vec![heard(3500, "One moment, please.")],
        first_heard_ms: Some(3500),
        longest_silence_ms: Some(3500),
        result_spoken: true,
        result_heard_ms: Some(1800),
        result_text: Some("Your order ships tomorrow.".into()),
        ..Default::default()
    }
}

fn score(expected: serde_json::Value, result: &ToolWaitResult) -> Vec<String> {
    let expected: ScenarioExpected = serde_json::from_value(expected).unwrap();
    let mut failures = Vec::new();
    score_tool_wait(&expected, &lookup(6000), result, &mut failures);
    failures
}

#[test]
fn a_measured_wait_within_its_caps_passes() {
    let failures = score(
        serde_json::json!({
            "first_phrase_within_ms": 5000,
            "max_silence_ms": 5000,
            "result_spoken": true,
            "pipeline_must_say": ["tomorrow"],
            "must_not_say": ["still there"],
        }),
        &measured(),
    );
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn an_agent_that_never_calls_the_tool_fails() {
    let failures = score(
        serde_json::json!({}),
        &ToolWaitResult {
            delay_ms: 6000,
            ..Default::default()
        },
    );
    assert_eq!(
        failures,
        vec!["the agent did not call the tool \"lookup_order\""]
    );
    let failures = score(
        serde_json::json!({}),
        &ToolWaitResult {
            delay_ms: 6000,
            other_tool: Some("cancel_order".into()),
            ..Default::default()
        },
    );
    assert!(
        failures[0].contains("called \"cancel_order\""),
        "{failures:?}"
    );
}

#[test]
fn caps_fail_when_exceeded_or_unmeasured() {
    let mut result = measured();
    result.longest_silence_ms = Some(6100);
    let failures = score(serde_json::json!({"max_silence_ms": 5000}), &result);
    assert_eq!(failures, vec!["max_silence_ms: got 6100ms, cap 5000ms"]);
    result.first_heard_ms = None;
    let failures = score(serde_json::json!({"first_phrase_within_ms": 5000}), &result);
    assert_eq!(
        failures,
        vec!["first_phrase_within_ms: not measured, cap 5000ms"]
    );
}

#[test]
fn a_quick_tool_may_not_be_covered_by_a_phrase() {
    let mut result = measured();
    // Said before the call: the agent's own "let me check", allowed.
    result.heard_while_waiting = vec![heard(900, "Let me check.")];
    assert!(score(serde_json::json!({"no_wait_phrase": true}), &result).is_empty());
    result
        .heard_while_waiting
        .push(heard(3500, "One moment, please."));
    let failures = score(serde_json::json!({"no_wait_phrase": true}), &result);
    assert_eq!(
        failures,
        vec!["no_wait_phrase: the agent said \"One moment, please.\" while the tool ran"]
    );
}

#[test]
fn the_result_must_or_must_not_be_spoken_as_asked() {
    let mut result = measured();
    let failures = score(serde_json::json!({"result_spoken": false}), &result);
    assert!(
        failures[0].starts_with("result_spoken: the agent spoke"),
        "{failures:?}"
    );
    result.result_spoken = false;
    result.result_text = None;
    let failures = score(serde_json::json!({"result_spoken": true}), &result);
    assert_eq!(
        failures,
        vec!["result_spoken: the agent said nothing about the result"]
    );
}

#[test]
fn what_was_said_is_checked_case_insensitively() {
    let failures = score(
        serde_json::json!({"pipeline_must_say": ["TOMORROW"], "must_not_say": ["one MOMENT"]}),
        &measured(),
    );
    assert_eq!(
        failures,
        vec!["must_not_say: the agent said \"one MOMENT\""]
    );
}

#[test]
fn the_example_suite_parses() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/benchmark/slow-tasks.json"
    ))
    .unwrap();
    let suite: TestSuite = serde_json::from_str(&text).unwrap();
    assert_eq!(suite.scenarios.len(), 6);
    for scenario in &suite.scenarios {
        let ScenarioInput::ToolWait { tool, .. } = &scenario.input else {
            panic!("{} is not a tool_wait scenario", scenario.id);
        };
        assert_eq!(tool.name, "lookup_order");
        assert!(tool.speak_on_result);
    }
}

// ── Against a fake worker ───────────────────────────────────

/// How the fake worker behaves after the call.
#[derive(Clone, Copy)]
struct FakeAgent {
    /// Calls the declared tool when asked (else answers in prose).
    calls_tool: bool,
    /// Says "One moment." this long after the tool-call turn is played out.
    phrase_after: Option<Duration>,
    /// Speaks the result when it arrives.
    speaks_result: bool,
}

/// A worker whose agent calls `lookup_order` when asked, may say a waiting
/// phrase, answers anything typed meanwhile with "Okay.", and may announce
/// the result. Returns every control or message payload the client sent.
async fn fake_worker(
    agent: FakeAgent,
) -> (String, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let worker = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let json = |kind: &str, payload: serde_json::Value| {
            let envelope = serde_json::json!({"type": kind, "payload": payload});
            Message::Text(envelope.to_string().into())
        };
        let control = |payload| json("control", payload);
        let says = |uid: u32, text: &str, tenths: usize| {
            [
                json(
                    "audio_meta",
                    serde_json::json!({"utterance_id": uid, "fragment_idx": 0, "text": text}),
                ),
                Message::Binary(
                    BinaryHeader::audio_pcm(0, true, false)
                        .encode_with_pcm(&vec![0; tenths * 1_600])
                        .into(),
                ),
            ]
        };
        let turn = |uid: u32, text: &str, tenths: usize| {
            let metrics = control(serde_json::json!({
                "action": "turn_metrics",
                "snapshot": {
                    "utterance_id": uid, "total_ms": 5, "interrupted": false, "components": [],
                },
            }));
            std::iter::once(metrics).chain(says(uid, text, tenths))
        };
        let mut seen = Vec::new();
        let mut next_uid = 2;
        let mut phrase_due: Option<Duration> = None;
        while let Some(Ok(msg)) = ws.next().await {
            let mut out = Vec::new();
            let Message::Text(text) = msg else { continue };
            let env: serde_json::Value = serde_json::from_str(&text).unwrap();
            let payload = env["payload"].clone();
            match payload["action"].as_str() {
                Some("configure") => out.push(control(
                    serde_json::json!({"action": "session_ready", "session_id": "s"}),
                )),
                // The tool-call turn played out: the engine would be idle.
                Some("playback_complete") if payload["utterance_id"] == 1 => {
                    phrase_due = agent.phrase_after;
                }
                Some("client_tool_result") => {
                    if agent.speaks_result {
                        out.extend(turn(next_uid, "Your order ships tomorrow.", 3));
                        next_uid += 1;
                    }
                }
                Some(_) => {}
                None if payload["message_id"] == "bench-s-ask" => {
                    if agent.calls_tool {
                        // A silent tool-call turn: its empty end frame, then the command.
                        out.push(json("audio_meta", serde_json::json!({"utterance_id": 1})));
                        out.push(Message::Binary(
                            BinaryHeader::audio_pcm(0, true, false)
                                .encode_with_pcm(&[])
                                .into(),
                        ));
                        out.push(json(
                            "message",
                            serde_json::json!({
                                "kind": "trigger_action", "role": "assistant",
                                "payload": {
                                    "call_id": "c1", "name": "lookup_order",
                                    "arguments": {"order_number": "4411"},
                                    "speak_on_result": true,
                                },
                            }),
                        ));
                    } else {
                        out.extend(turn(1, "I cannot look that up.", 2));
                    }
                }
                None => {
                    out.extend(turn(next_uid, "Okay.", 1));
                    next_uid += 1;
                }
            }
            seen.push(payload);
            for msg in out {
                if ws.send(msg).await.is_err() {
                    return seen;
                }
            }
            if let Some(after) = phrase_due.take() {
                tokio::time::sleep(after).await;
                for msg in turn(next_uid, "One moment.", 2) {
                    if ws.send(msg).await.is_err() {
                        return seen;
                    }
                }
                next_uid += 1;
            }
        }
        seen
    });
    (url, worker)
}

async fn run_against(
    agent: FakeAgent,
    delay_ms: u64,
    during_wait: serde_json::Value,
    expected: serde_json::Value,
) -> (ScenarioResult, Vec<serde_json::Value>) {
    let (url, worker) = fake_worker(agent).await;
    let scenario: TestScenario = serde_json::from_value(serde_json::json!({
        "id": "s", "name": "s",
        "input": {
            "type": "tool_wait",
            "request": {"id": "ask", "input": {"type": "text", "text": "Where is my order?"}},
            "tool": {
                "name": "lookup_order", "description": "Look up an order.",
                "delay_ms": delay_ms, "result": {"arrives": "tomorrow"},
            },
            "during_wait": during_wait,
        },
        "expected": expected,
    }))
    .unwrap();
    let variant: Variant = serde_json::from_value(serde_json::json!({
        "id": "v", "name": "v", "config_path": "", "config_hash": "", "tags": [],
    }))
    .unwrap();
    let config = RunnerConfig {
        settle_timeout: ms(400),
        scenario_timeout: Duration::from_secs(5),
        ..RunnerConfig::default()
    };
    let result = crate::runner::run_scenario(&url, "exp", &variant, &scenario, 1, &config).await;
    (result, worker.await.unwrap())
}

#[tokio::test]
async fn a_slow_lookup_is_covered_and_its_result_heard() {
    let agent = FakeAgent {
        calls_tool: true,
        phrase_after: Some(ms(300)),
        speaks_result: true,
    };
    let (result, seen) = run_against(
        agent,
        1200,
        serde_json::Value::Null,
        serde_json::json!({
            "first_phrase_within_ms": 1000, "max_silence_ms": 1000,
            "result_spoken": true, "pipeline_must_say": ["tomorrow"],
        }),
    )
    .await;
    let wait = result.tool_wait.as_ref().expect("tool_wait result");
    assert_eq!(result.status, ScenarioRunStatus::Passed, "{result:?}");
    assert!(wait.tool_called);
    assert_eq!(wait.heard_while_waiting.len(), 1, "{wait:?}");
    assert_eq!(
        wait.heard_while_waiting[0].text.as_deref(),
        Some("One moment.")
    );
    assert_eq!(wait.heard_while_waiting[0].duration_ms, 200);
    assert!(wait.result_spoken);
    assert_eq!(
        wait.result_text.as_deref(),
        Some("Your order ships tomorrow.")
    );
    let silence = wait.longest_silence_ms.expect("silence measured");
    assert!((250..1000).contains(&silence), "{wait:?}");
    assert!(wait.result_sent_at_ms.unwrap() >= wait.called_at_ms.unwrap() + 1200);

    // The client declared the tool, played out every turn and sent the result.
    let configure = &seen[0];
    assert_eq!(
        configure["options"]["client_tools"][0]["name"],
        "lookup_order"
    );
    let actions: Vec<&str> = seen.iter().filter_map(|p| p["action"].as_str()).collect();
    assert!(actions.contains(&"client_tool_result"), "{actions:?}");
    assert_eq!(
        actions
            .iter()
            .filter(|a| **a == "playback_complete")
            .count(),
        3,
        "the silent call turn, the phrase and the result: {actions:?}"
    );
}

#[tokio::test]
async fn a_silent_wait_fails_its_caps_and_a_quick_one_needs_no_phrase() {
    let agent = FakeAgent {
        calls_tool: true,
        phrase_after: None,
        speaks_result: true,
    };
    let (result, _) = run_against(
        agent,
        1200,
        serde_json::Value::Null,
        serde_json::json!({"max_silence_ms": 800, "result_spoken": true}),
    )
    .await;
    let wait = result.tool_wait.as_ref().unwrap();
    assert!(wait.heard_while_waiting.is_empty());
    assert!(wait.longest_silence_ms.unwrap() >= 1200, "{wait:?}");
    assert_eq!(result.status, ScenarioRunStatus::Failed);
    let failures = &result.scoring.as_ref().unwrap().expectation_failures;
    assert!(
        failures[0].starts_with("max_silence_ms: got"),
        "{failures:?}"
    );

    let (result, _) = run_against(
        agent,
        100,
        serde_json::Value::Null,
        serde_json::json!({"no_wait_phrase": true, "result_spoken": true}),
    )
    .await;
    assert_eq!(result.status, ScenarioRunStatus::Passed, "{result:?}");
}

#[tokio::test]
async fn words_during_the_wait_are_answered_and_counted() {
    let agent = FakeAgent {
        calls_tool: true,
        phrase_after: None,
        speaks_result: false,
    };
    let (result, seen) = run_against(
        agent,
        1200,
        serde_json::json!({"at_ms": 300, "input": {"type": "text", "text": "Never mind."}}),
        serde_json::json!({"result_spoken": false, "pipeline_must_say": ["okay"]}),
    )
    .await;
    let wait = result.tool_wait.as_ref().unwrap();
    assert_eq!(result.status, ScenarioRunStatus::Passed, "{result:?}");
    assert!(!wait.result_spoken);
    assert!(wait.interjected_at_ms.is_some());
    assert_eq!(wait.heard_while_waiting.len(), 1);
    assert!(seen.iter().any(|p| p["text"] == "Never mind."));
}

#[tokio::test]
async fn an_agent_that_answers_in_prose_instead_fails_at_the_timeout() {
    let agent = FakeAgent {
        calls_tool: false,
        phrase_after: None,
        speaks_result: true,
    };
    let (result, _) =
        run_against(agent, 1200, serde_json::Value::Null, serde_json::json!({})).await;
    assert_eq!(result.status, ScenarioRunStatus::Error, "{result:?}");
    assert!(
        result
            .error_message
            .as_deref()
            .unwrap()
            .contains("never called the tool"),
        "{result:?}"
    );
}
