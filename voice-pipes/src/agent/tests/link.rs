use super::*;

fn text_of(bytes: usize) -> String {
    "a".repeat(bytes)
}

/// Every text field an agent can send, as a frame carrying `text` in it.
fn frames_carrying(text: &str) -> Vec<(&'static str, AgentToPipeline)> {
    let text = text.to_string();
    vec![
        (
            "agent_name",
            AgentToPipeline::SessionAck {
                protocol_version: AGENT_PROTOCOL_VERSION,
                agent_name: text.clone(),
            },
        ),
        (
            "TurnFragment.text",
            AgentToPipeline::TurnFragment {
                turn_id: 1,
                text: text.clone(),
                is_end_of_response: false,
                first_token_ms: None,
                token_count: None,
            },
        ),
        (
            "Say.text",
            AgentToPipeline::Say {
                text: text.clone(),
                scheduling: Scheduling::default(),
            },
        ),
        (
            "Message.kind",
            AgentToPipeline::Message {
                kind: text.clone(),
                text: None,
                payload_json: None,
                record_in_history: false,
            },
        ),
        (
            "Message.text",
            AgentToPipeline::Message {
                kind: "card".to_string(),
                text: Some(text.clone()),
                payload_json: None,
                record_in_history: false,
            },
        ),
        (
            "Message.payload_json",
            AgentToPipeline::Message {
                kind: "card".to_string(),
                text: None,
                payload_json: Some(text.clone()),
                record_in_history: false,
            },
        ),
        (
            "ToolResult.output",
            AgentToPipeline::ToolResult {
                call_id: "c1".to_string(),
                pending: false,
                output: text.clone(),
            },
        ),
        (
            "CompleteTool.result",
            AgentToPipeline::CompleteTool {
                call_id: "c1".to_string(),
                result: text,
                scheduling: Scheduling::default(),
            },
        ),
    ]
}

#[test]
fn a_field_at_the_limit_is_accepted_in_every_frame() {
    for (field, frame) in frames_carrying(&text_of(MAX_AGENT_TEXT_BYTES)) {
        assert_eq!(frame_violation(&frame), None, "{field} at the limit");
    }
}

#[test]
fn a_field_one_byte_over_is_refused_and_named_in_every_frame() {
    let bytes = MAX_AGENT_TEXT_BYTES + 1;
    for (field, frame) in frames_carrying(&text_of(bytes)) {
        assert_eq!(
            frame_violation(&frame),
            Some(FrameViolation::Oversized { field, bytes }),
            "{field} one byte over"
        );
    }
}

/// The bound is on bytes, not characters: a string under the limit in
/// characters and over it in bytes is refused.
#[test]
fn the_bound_counts_bytes_not_characters() {
    let text = "é".repeat(MAX_AGENT_TEXT_BYTES / 2 + 1);
    assert!(text.chars().count() < MAX_AGENT_TEXT_BYTES);
    let frame = AgentToPipeline::Say {
        text,
        scheduling: Scheduling::default(),
    };
    assert!(matches!(
        frame_violation(&frame),
        Some(FrameViolation::Oversized {
            field: "Say.text",
            ..
        })
    ));
}

#[test]
fn the_engines_own_message_kinds_are_refused() {
    for kind in RESERVED_MESSAGE_KINDS {
        let frame = AgentToPipeline::Message {
            kind: (*kind).to_string(),
            text: Some("{}".to_string()),
            payload_json: None,
            record_in_history: false,
        };
        assert_eq!(
            frame_violation(&frame),
            Some(FrameViolation::ReservedKind),
            "{kind}"
        );
    }
}

/// A near-miss spelling of a reserved kind is refused too: a client that
/// trims or lower-cases what it reads would otherwise act on it.
#[test]
fn a_reserved_kind_is_refused_in_any_case_or_padding() {
    for kind in [
        "Trigger_Action",
        "TRIGGER_ACTION",
        " trigger_action",
        "client_tool_result\n",
    ] {
        let frame = AgentToPipeline::Message {
            kind: kind.to_string(),
            text: None,
            payload_json: None,
            record_in_history: false,
        };
        assert_eq!(
            frame_violation(&frame),
            Some(FrameViolation::ReservedKind),
            "{kind:?}"
        );
    }
}

#[test]
fn other_message_kinds_stay_open() {
    for kind in [
        "tool_call",
        "card",
        "trigger_actions",
        "my_trigger_action",
        "",
    ] {
        let frame = AgentToPipeline::Message {
            kind: kind.to_string(),
            text: None,
            payload_json: None,
            record_in_history: true,
        };
        assert_eq!(frame_violation(&frame), None, "{kind:?}");
    }
}

#[test]
fn cancel_carries_nothing_to_refuse() {
    assert_eq!(frame_violation(&AgentToPipeline::Cancel), None);
}

#[test]
fn a_violation_says_what_was_wrong_without_the_text() {
    let oversized = FrameViolation::Oversized {
        field: "Say.text",
        bytes: 70_000,
    }
    .to_string();
    assert_eq!(oversized, "Say.text is 70000 bytes; limit 65536");
    assert_eq!(
        FrameViolation::ReservedKind.to_string(),
        "message kind is reserved for the engine"
    );
}

#[test]
fn the_limiter_allows_one_burst_and_then_refuses() {
    let mut limiter = OutOfTurnLimiter::new();
    for n in 0..OUT_OF_TURN_BURST {
        assert!(limiter.allow(), "frame {n} of the burst");
    }
    assert!(!limiter.allow(), "the frame after the burst");
    assert!(!limiter.allow(), "and the one after that");
}

/// Tokens come back evenly over the window: a quarter of it buys one frame,
/// not the whole burst.
#[test]
fn the_limiter_refills_one_frame_per_share_of_the_window() {
    let mut limiter = OutOfTurnLimiter::new();
    while limiter.allow() {}

    let share = OUT_OF_TURN_WINDOW / OUT_OF_TURN_BURST + std::time::Duration::from_millis(50);
    limiter.last = std::time::Instant::now()
        .checked_sub(share)
        .expect("the clock is past one share of the window");
    assert!(limiter.allow(), "one share of the window buys one frame");
    assert!(!limiter.allow(), "and only one");
}

/// A long quiet spell does not bank more than one burst.
#[test]
fn the_limiter_never_banks_more_than_one_burst() {
    let mut limiter = OutOfTurnLimiter::new();
    while limiter.allow() {}

    limiter.last = std::time::Instant::now()
        .checked_sub(OUT_OF_TURN_WINDOW * 3)
        .expect("the clock is past three windows");
    let allowed = (0..OUT_OF_TURN_BURST * 3)
        .filter(|_| limiter.allow())
        .count();
    assert_eq!(allowed, OUT_OF_TURN_BURST as usize);
}

struct SilentLink;

#[async_trait]
impl AgentLink for SilentLink {
    async fn send(&self, _event: PipelineToAgent) -> Result<(), AgentLinkError> {
        Err(AgentLinkError::new("link down"))
    }

    async fn recv(&self) -> Option<AgentToPipeline> {
        None
    }
}

/// A classic-only agent implements neither tools nor a close notice.
#[tokio::test]
async fn a_link_exposes_no_tools_unless_it_says_so() {
    let link = SilentLink;
    assert_eq!(link.list_tools().await.expect("default"), Vec::new());
    link.close("test over");
    let err = link
        .send(PipelineToAgent::SessionEnd {
            reason: "done".to_string(),
        })
        .await
        .expect_err("the link is down");
    assert_eq!(err.to_string(), "link down");
}
