use super::*;

fn turn(id: &str, latency: Option<f64>, completed: bool) -> TurnResult {
    TurnResult {
        agent_turns_seen: 0,
        turn_id: id.into(),
        utterance_id: None,
        stt_text: None,
        response_text: None,
        e2e_latency_ms: latency,
        completed,
        expectation_failures: Vec::new(),
        error: None,
    }
}

#[test]
fn score_conversation_flags_missing_turns() {
    let exp = ScenarioExpected {
        turns_completed: Some(2),
        ..Default::default()
    };
    let turns = vec![turn("t1", Some(100.0), true), turn("t2", None, false)];
    let mut failures = Vec::new();
    score_conversation(&exp, &turns, &mut failures);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].contains("turns_completed"));
}

#[test]
fn score_conversation_flags_per_turn_latency_cap() {
    let exp = ScenarioExpected {
        max_latency_ms_per_turn: Some(500),
        ..Default::default()
    };
    let turns = vec![turn("t1", Some(200.0), true), turn("t2", Some(800.0), true)];
    let mut failures = Vec::new();
    score_conversation(&exp, &turns, &mut failures);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].contains("turn t2"));
}

#[test]
fn score_conversation_flags_latency_drift() {
    // Base 100ms, allow +25% => 125ms cap. t2 at 200ms must fail.
    let exp = ScenarioExpected {
        max_latency_drift_pct: Some(25.0),
        ..Default::default()
    };
    let turns = vec![turn("t1", Some(100.0), true), turn("t2", Some(200.0), true)];
    let mut failures = Vec::new();
    score_conversation(&exp, &turns, &mut failures);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].contains("drift"));
}

#[test]
fn score_conversation_passes_when_within_budget() {
    let exp = ScenarioExpected {
        turns_completed: Some(2),
        max_latency_ms_per_turn: Some(500),
        max_latency_drift_pct: Some(50.0),
        ..Default::default()
    };
    let turns = vec![turn("t1", Some(200.0), true), turn("t2", Some(250.0), true)];
    let mut failures = Vec::new();
    score_conversation(&exp, &turns, &mut failures);
    assert!(failures.is_empty(), "unexpected failures: {failures:?}");
}

#[test]
fn apply_turn_assertions_flags_missing_substring() {
    let conv = ConversationTurn {
        expect_followups: 0,
        followup_timeout_ms: None,
        id: "t1".into(),
        input: TurnInput::Text { text: "hi".into() },
        expected: None,
    };
    let exp = TurnExpected {
        transcript_contains: vec!["weather".into()],
        ..Default::default()
    };
    let mut result = TurnResult {
        agent_turns_seen: 0,
        turn_id: "t1".into(),
        utterance_id: None,
        stt_text: Some("hello there".into()),
        response_text: None,
        e2e_latency_ms: Some(200.0),
        completed: true,
        expectation_failures: Vec::new(),
        error: None,
    };
    apply_turn_assertions(&conv, &exp, &mut result);
    assert_eq!(result.expectation_failures.len(), 1);
}

#[test]
fn apply_turn_assertions_passes_case_insensitive_substring() {
    let conv = ConversationTurn {
        expect_followups: 0,
        followup_timeout_ms: None,
        id: "t1".into(),
        input: TurnInput::Text { text: "hi".into() },
        expected: None,
    };
    let exp = TurnExpected {
        transcript_contains: vec!["HELLO".into()],
        ..Default::default()
    };
    let mut result = TurnResult {
        agent_turns_seen: 0,
        turn_id: "t1".into(),
        utterance_id: None,
        stt_text: Some("hello there".into()),
        response_text: None,
        e2e_latency_ms: None,
        completed: true,
        expectation_failures: Vec::new(),
        error: None,
    };
    apply_turn_assertions(&conv, &exp, &mut result);
    assert!(result.expectation_failures.is_empty());
}

/// The engine's `turn_metrics` overtakes the captions and audio of the turn.
/// Without the acknowledgement the engine takes the next typed turn for an
/// interruption and drops the reply from the conversation.
#[tokio::test]
async fn a_finished_reply_is_acknowledged_before_the_next_turn() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let worker = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let mut seen = Vec::new();
        let mut uid = 0;
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let env: serde_json::Value = serde_json::from_str(&text).unwrap();
            let payload = &env["payload"];
            let replies = match payload["action"].as_str() {
                Some("configure") => vec![serde_json::json!({
                    "type": "control", "payload": {"action": "session_ready"},
                })],
                Some(action) => {
                    seen.push(format!("{action} {}", payload["utterance_id"]));
                    continue;
                }
                None => {
                    seen.push("text".to_string());
                    uid += 1;
                    vec![
                        serde_json::json!({"type": "control", "payload": {
                            "action": "turn_metrics",
                            "snapshot": {
                                "utterance_id": uid, "total_ms": 5, "interrupted": false,
                                "components": [],
                            },
                        }}),
                        serde_json::json!({"type": "audio_meta", "payload": {
                            "utterance_id": uid, "fragment_idx": 0, "text": "Hi.",
                        }}),
                    ]
                }
            };
            let speaks = replies.len() > 1;
            for reply in replies {
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
            if speaks {
                // A gap as long as a chunk, longer than the metrics grace.
                tokio::time::sleep(Duration::from_millis(650)).await;
                let last = voice_pipes::transport::wire::BinaryHeader::audio_pcm(0, true, false);
                ws.send(Message::Binary(last.encode_with_pcm(&[0; 160]).into()))
                    .await
                    .unwrap();
                seen.push("delivered".to_string());
            }
        }
        seen
    });
    let turns: Vec<ConversationTurn> = serde_json::from_value(serde_json::json!([
        {"id": "a", "input": {"type": "text", "text": "Hello"}},
        {"id": "b", "input": {"type": "text", "text": "Again"}},
    ]))
    .unwrap();

    let config = RunnerConfig {
        settle_timeout: Duration::from_secs(3),
        ..RunnerConfig::default()
    };
    let session = run_conversation_session(&url, "exp", "s", &turns, &config)
        .await
        .unwrap();

    assert_eq!(session.turns[1].utterance_id, Some(2));
    assert_eq!(session.turns[1].response_text.as_deref(), Some("Hi."));
    assert_eq!(session.turns[1].e2e_latency_ms, Some(5.0));
    assert_eq!(
        worker.await.unwrap(),
        [
            "text",
            "delivered",
            "playback_complete 1",
            "text",
            "delivered",
            "playback_complete 2"
        ]
    );
}
