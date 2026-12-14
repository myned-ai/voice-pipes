use super::*;

fn make_barge(
    interrupted: bool,
    trigger: Option<&str>,
    rtt: Option<u64>,
    recovery: Option<u64>,
    follow_up_completed: bool,
) -> BargeInResult {
    BargeInResult {
        interrupted,
        trigger: trigger.map(std::string::ToString::to_string),
        barge_in_rtt_ms: rtt,
        tts_overrun_ms: None,
        recovery_ms: recovery,
        follow_up_completed,
        ..Default::default()
    }
}

#[test]
fn score_barge_in_flags_missing_interrupt() {
    let exp = ScenarioExpected {
        must_interrupt: true,
        ..Default::default()
    };
    let barge = make_barge(false, None, None, None, false);
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &[], &mut failures);
    assert!(failures.iter().any(|f| f.contains("must_interrupt")));
}

#[test]
fn score_barge_in_flags_rtt_cap() {
    let exp = ScenarioExpected {
        must_interrupt: true,
        max_barge_in_rtt_ms: Some(100),
        ..Default::default()
    };
    let barge = make_barge(true, Some("client_cancel"), Some(250), None, false);
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &[], &mut failures);
    assert!(failures.iter().any(|f| f.contains("max_barge_in_rtt_ms")));
}

#[test]
fn score_barge_in_flags_recovery_cap() {
    let exp = ScenarioExpected {
        must_interrupt: true,
        max_recovery_ms: Some(500),
        ..Default::default()
    };
    let barge = make_barge(true, Some("client_cancel"), Some(50), Some(900), false);
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &[], &mut failures);
    assert!(failures.iter().any(|f| f.contains("max_recovery_ms")));
}

#[test]
fn score_barge_in_flags_wrong_trigger() {
    let exp = ScenarioExpected {
        must_interrupt: true,
        interruption_trigger: Some(ExpectedTrigger::ServerVad),
        ..Default::default()
    };
    let barge = make_barge(true, Some("client_cancel"), Some(50), None, false);
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &[], &mut failures);
    assert!(failures.iter().any(|f| f.contains("interruption_trigger")));
}

#[test]
fn score_barge_in_flags_followup_incomplete() {
    let exp = ScenarioExpected {
        must_interrupt: true,
        follow_up_must_complete: true,
        ..Default::default()
    };
    let barge = make_barge(true, Some("client_cancel"), Some(50), Some(200), false);
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &[], &mut failures);
    assert!(
        failures
            .iter()
            .any(|f| f.contains("follow_up_must_complete"))
    );
}

fn turn_with_response(id: &str, response: Option<&str>) -> TurnResult {
    TurnResult {
        turn_id: id.to_string(),
        utterance_id: None,
        stt_text: None,
        response_text: response.map(std::string::ToString::to_string),
        e2e_latency_ms: Some(500.0),
        completed: true,
        agent_turns_seen: 0,
        expectation_failures: Vec::new(),
        error: None,
    }
}

/// `pipeline_must_say` distinguishes a real post-interrupt answer from
/// stray residue of the cancelled response (e.g. `ElevenLabs`' "Old...").
#[test]
fn score_barge_in_flags_missing_pipeline_must_say() {
    let exp = ScenarioExpected {
        must_interrupt: true,
        pipeline_must_say: vec!["Tokyo".to_string()],
        ..Default::default()
    };
    let barge = make_barge(true, Some("server_vad"), Some(50), Some(100), true);
    let turns = [turn_with_response("interrupt-reply", Some("Old..."))];
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &turns, &mut failures);
    assert!(failures.iter().any(|f| f.contains("pipeline_must_say")));
}

#[test]
fn score_barge_in_pipeline_must_say_is_case_insensitive() {
    let exp = ScenarioExpected {
        pipeline_must_say: vec!["tokyo".to_string()],
        ..Default::default()
    };
    let barge = make_barge(true, Some("server_vad"), Some(50), Some(100), true);
    let turns = [turn_with_response(
        "interrupt-reply",
        Some("The capital of Japan is Tokyo."),
    )];
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &turns, &mut failures);
    assert!(failures.is_empty(), "got failures: {failures:?}");
}

#[test]
fn score_barge_in_passes_when_within_budget() {
    let exp = ScenarioExpected {
        must_interrupt: true,
        interruption_trigger: Some(ExpectedTrigger::ClientCancel),
        max_barge_in_rtt_ms: Some(500),
        max_recovery_ms: Some(1500),
        follow_up_must_complete: true,
        ..Default::default()
    };
    let barge = make_barge(true, Some("client_cancel"), Some(120), Some(300), true);
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &[], &mut failures);
    assert!(failures.is_empty(), "got failures: {failures:?}");
}

#[test]
fn score_barge_in_flags_false_trigger_overrun_and_leaked_context() {
    let exp = ScenarioExpected {
        must_not_interrupt: true,
        max_tts_overrun_ms: Some(100),
        follow_up_must_not_mention: vec!["unheard secret".to_string()],
        ..Default::default()
    };
    let mut barge = make_barge(true, Some("server_vad"), Some(40), Some(80), true);
    barge.tts_overrun_ms = Some(250);
    barge.expected_no_interrupt = true;
    let turns = [turn_with_response(
        "follow-up",
        Some("As I said, the Unheard Secret is 42."),
    )];
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &turns, &mut failures);
    assert!(failures.iter().any(|f| f.contains("must_not_interrupt")));
    assert!(failures.iter().any(|f| f.contains("max_tts_overrun_ms")));
    assert!(
        failures
            .iter()
            .any(|f| f.contains("follow_up_must_not_mention"))
    );
}

#[test]
fn trigger_for_mode_maps_all_variants() {
    use std::path::PathBuf;
    assert_eq!(
        trigger_for_mode(&InterruptMode::ClientCancel),
        "client_cancel"
    );
    assert_eq!(
        trigger_for_mode(&InterruptMode::InjectAudio {
            path: PathBuf::from("x.wav")
        }),
        "server_vad"
    );
    assert_eq!(
        trigger_for_mode(&InterruptMode::InjectText {
            text: "stop".into()
        }),
        "early_barge"
    );
}

#[test]
fn score_barge_in_accepts_server_vad_for_inject_audio() {
    let exp = ScenarioExpected {
        must_interrupt: true,
        interruption_trigger: Some(ExpectedTrigger::ServerVad),
        ..Default::default()
    };
    let barge = make_barge(true, Some("server_vad"), Some(80), Some(200), false);
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &[], &mut failures);
    assert!(failures.is_empty(), "got failures: {failures:?}");
}

#[test]
fn score_barge_in_accepts_early_barge_for_inject_text() {
    let exp = ScenarioExpected {
        must_interrupt: true,
        interruption_trigger: Some(ExpectedTrigger::EarlyBarge),
        ..Default::default()
    };
    let barge = make_barge(true, Some("early_barge"), Some(40), Some(150), false);
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &[], &mut failures);
    assert!(failures.is_empty(), "got failures: {failures:?}");
}

#[test]
fn a_cap_on_something_unmeasured_is_not_met() {
    let exp = ScenarioExpected {
        max_barge_in_rtt_ms: Some(100),
        max_tts_overrun_ms: Some(100),
        max_recovery_ms: Some(500),
        ..Default::default()
    };
    let mut failures = Vec::new();
    score_barge_in(
        &exp,
        &make_barge(true, Some("server_vad"), None, None, false),
        &[],
        &mut failures,
    );
    assert_eq!(failures.len(), 3, "{failures:?}");
    assert!(failures.iter().all(|f| f.contains("not measured")));
}

#[test]
fn an_interrupt_after_the_agent_finished_proves_nothing() {
    let mut barge = make_barge(false, None, None, None, false);
    barge.fired_while_speaking = Some(false);
    let exp = ScenarioExpected {
        must_not_interrupt: true,
        ..Default::default()
    };
    let mut failures = Vec::new();
    score_barge_in(&exp, &barge, &[], &mut failures);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].contains("not speaking"));
}

#[test]
fn after_interrupt_needs_one_of_the_wanted_reactions() {
    let exp = ScenarioExpected {
        after_interrupt: vec![InterruptReaction::KeptTalking, InterruptReaction::Continued],
        ..Default::default()
    };
    for (reaction, ok) in [
        (Some(InterruptReaction::Continued), true),
        (Some(InterruptReaction::Repeated), false),
        (None, false),
    ] {
        let mut barge = make_barge(true, Some("server_vad"), None, None, true);
        barge.reaction = reaction;
        let mut failures = Vec::new();
        score_barge_in(&exp, &barge, &[], &mut failures);
        assert_eq!(failures.is_empty(), ok, "{reaction:?}: {failures:?}");
    }
}

/// A worker whose agent recites the months, stops when spoken or typed to, and
/// then says `reply`. Returns every control message the client sent.
async fn fake_agent(
    reply: &'static str,
) -> (String, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
    use voice_pipes::transport::wire::BinaryHeader;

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
        let says = |uid: u32, text: &str, seconds: usize| {
            [
                json(
                    "audio_meta",
                    serde_json::json!({"utterance_id": uid, "fragment_idx": 0, "text": text}),
                ),
                Message::Binary(
                    BinaryHeader::audio_pcm(0, true, false)
                        .encode_with_pcm(&vec![0; seconds * 16_000])
                        .into(),
                ),
            ]
        };
        // As the engine does, a turn's metrics overtake its captions and audio.
        let turn = |uid: u32, text: &str, seconds: usize| {
            let metrics = control(serde_json::json!({
                "action": "turn_metrics",
                "snapshot": {
                    "utterance_id": uid, "total_ms": 5, "interrupted": false, "components": [],
                },
            }));
            std::iter::once(metrics).chain(says(uid, text, seconds))
        };
        let mut seen = Vec::new();
        let (mut interrupted, mut typed, mut answered) = (false, false, false);
        while let Some(Ok(msg)) = ws.next().await {
            let mut out = Vec::new();
            match msg {
                Message::Binary(frame) => {
                    let (header, _) = BinaryHeader::decode(&frame).unwrap();
                    if !interrupted {
                        interrupted = true;
                        out.push(control(serde_json::json!({
                            "action": "clear_audio", "reason": "server_vad", "utterance_id": 1,
                        })));
                    }
                    if header.is_end_of_utterance() && !reply.is_empty() {
                        out.extend(turn(2, reply, 1));
                    }
                }
                Message::Text(text) => {
                    let env: serde_json::Value = serde_json::from_str(&text).unwrap();
                    let payload = env["payload"].clone();
                    match payload["action"].as_str() {
                        Some("configure") => out.push(control(
                            serde_json::json!({"action": "session_ready", "session_id": "s"}),
                        )),
                        Some("playback_report") => out.push(control(serde_json::json!({
                            "action": "text_truncated", "utterance_id": 1,
                            "final_text": "January, February, March,",
                        }))),
                        Some("playback_complete") if typed && !answered => {
                            answered = true;
                            out.extend(turn(2, reply, 0));
                        }
                        Some("playback_complete") if !typed => out.push(control(
                            serde_json::json!({"action": "state_changed", "state": "listening"}),
                        )),
                        Some(_) => {}
                        None if payload["message_id"] == "bench-s-bargein" => {
                            typed = true;
                            out.push(control(serde_json::json!({
                                "action": "clear_audio", "utterance_id": 1,
                            })));
                        }
                        None if payload["message_id"] == "bench-s-t2" => {
                            out.extend(turn(3, "Goodbye.", 0));
                        }
                        None => out.extend(says(1, "January, February, March, April, May,", 20)),
                    }
                    seen.push(payload);
                }
                _ => break,
            }
            for msg in out {
                if ws.send(msg).await.is_err() {
                    return seen;
                }
            }
        }
        seen
    });
    (url, worker)
}

async fn interrupt_fake_agent(
    reply: &'static str,
    mode: serde_json::Value,
    follow_up: serde_json::Value,
    expected: serde_json::Value,
) -> (ScenarioResult, Vec<serde_json::Value>) {
    let (url, worker) = fake_agent(reply).await;
    let scenario: TestScenario = serde_json::from_value(serde_json::json!({
        "id": "s", "name": "s",
        "input": {
            "type": "barge_in",
            "initial": {"id": "t1", "input": {"type": "text", "text": "The months?"}},
            "interrupt": {
                "mode": mode, "fire_on": {"kind": "playback_offset", "offset_ms": 600},
            },
            "follow_up": follow_up,
        },
        "expected": expected,
    }))
    .unwrap();
    let variant: Variant = serde_json::from_value(serde_json::json!({
        "id": "v", "name": "v", "config_path": "", "config_hash": "", "tags": [],
    }))
    .unwrap();
    let config = RunnerConfig {
        settle_timeout: Duration::from_millis(400),
        ..RunnerConfig::default()
    };
    let result = crate::runner::run_scenario(&url, "exp", &variant, &scenario, 1, &config).await;
    (result, worker.await.unwrap())
}

#[tokio::test]
async fn a_spoken_interrupt_reports_playback_and_labels_the_reply() {
    let (result, seen) = interrupt_fake_agent(
        "Right. April, May, June, July.",
        serde_json::json!({"kind": "inject_audio", "path": "builtin:go-on"}),
        serde_json::Value::Null,
        serde_json::json!({
            "must_interrupt": true, "max_recovery_ms": 1000, "max_tts_overrun_ms": 100,
            "after_interrupt": ["continued"],
            "initial_reply": "January February March April May June July August",
        }),
    )
    .await;

    assert_eq!(result.status, ScenarioRunStatus::Passed, "{result:?}");
    assert_eq!(seen[0]["output_sample_rate"], 16_000);
    let report = seen
        .iter()
        .find(|m| m["action"] == "playback_report")
        .unwrap();
    let played = report["last_played_offset_ms"].as_u64().unwrap();
    assert!((600..1500).contains(&played), "played {played} ms of 20 s");
    let barge = result.barge_in.unwrap();
    assert_eq!(barge.heard_ms, Some(played));
    assert_eq!(barge.reaction, Some(InterruptReaction::Continued));
    assert_eq!(barge.tts_overrun_ms, Some(0), "all audio came before");
    assert!(barge.recovery_ms.is_some());
}

/// A scripted follow-up sent on top of the answer would interrupt that too.
#[tokio::test]
async fn a_follow_up_waits_for_the_answer_to_play_out() {
    let (result, seen) = interrupt_fake_agent(
        "Right. April, May, June, July.",
        serde_json::json!({"kind": "inject_audio", "path": "builtin:go-on"}),
        serde_json::json!({"id": "t2", "input": {"type": "text", "text": "Bye."}}),
        serde_json::json!({"follow_up_must_complete": true, "after_interrupt": ["continued"], "initial_reply": "January February March April May June July August"}),
    )
    .await;

    assert_eq!(result.status, ScenarioRunStatus::Passed, "{result:?}");
    let at = |found: &dyn Fn(&serde_json::Value) -> bool| seen.iter().position(found).unwrap();
    let played = at(&|m| m["action"] == "playback_complete" && m["utterance_id"] == 2);
    let asked = at(&|m| m["message_id"] == "bench-s-t2");
    assert!(played < asked, "{seen:?}");
    let turns = result.turns.unwrap();
    let ids: Vec<&str> = turns.iter().map(|t| t.turn_id.as_str()).collect();
    assert_eq!(ids, ["t1", "interrupt-reply", "t2"]);
    assert_eq!(turns[2].response_text.as_deref(), Some("Goodbye."));
}

#[tokio::test]
async fn the_reply_to_a_typed_interrupt_is_captured() {
    let (result, _) = interrupt_fake_agent(
        "Hi there.",
        serde_json::json!({"kind": "inject_text", "text": "Just say hi."}),
        serde_json::Value::Null,
        serde_json::json!({"must_interrupt": true, "pipeline_must_say": ["hi there"]}),
    )
    .await;
    assert_eq!(result.status, ScenarioRunStatus::Passed, "{result:?}");
    assert_eq!(result.turns.unwrap()[1].turn_id, "interrupt-reply");
}

#[tokio::test]
async fn every_builtin_clip_can_be_spoken() {
    for name in [
        "capital-of-france",
        "days-instead",
        "go-on",
        "knock",
        "mm-hmm",
        "repeat-that",
        "stop",
    ] {
        let path = std::path::PathBuf::from(format!("builtin:{name}"));
        let clip = load_interrupt_audio(&path).await.unwrap();
        assert!(clip.speech > Duration::from_millis(100), "{name}");
    }
    let unknown = load_interrupt_audio(std::path::Path::new("builtin:nope")).await;
    assert!(unknown.is_err_and(|e| e.to_string().contains("mm-hmm")));
    let outside = load_interrupt_audio(std::path::Path::new("../Cargo.toml")).await;
    assert!(outside.is_err_and(|e| e.to_string().contains("escapes")));
}

/// The shipped suites parse, and name only clips that exist.
#[tokio::test]
async fn the_example_suites_have_their_clips() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/benchmark");
    let mut clips = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let is_suite = path.extension().is_some_and(|e| e == "json")
            && !path.ends_with("synthetic-caller-mock-script.json");
        if !is_suite {
            continue;
        }
        let json = std::fs::read_to_string(&path).unwrap();
        let suite: TestSuite =
            serde_json::from_str(&json).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for scenario in suite.scenarios {
            if let ScenarioInput::BargeIn { interrupt, .. } = scenario.input
                && let InterruptMode::InjectAudio { path } = interrupt.mode
            {
                load_interrupt_audio(&path).await.unwrap();
                clips += 1;
            }
        }
    }
    assert!(clips >= 7, "{clips} clips");
}
