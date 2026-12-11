use super::*;

/// An interruption with no time can be reported but not placed.
#[test]
fn a_pipeline_event_line_says_when_it_happened() {
    let at = std::time::UNIX_EPOCH + std::time::Duration::new(1_790_013_214, 15_000_000);
    let event = crate::pipeline::events::PipelineEvent::Interrupted {
        utterance_id: 2,
        trigger: crate::pipeline::events::InterruptionTrigger::ServerVad,
        played_ms: None,
    };
    let line: serde_json::Value =
        serde_json::from_slice(&pipeline_event_line(&event, at).unwrap()).unwrap();

    // The event's own fields are untouched, so existing readers keep working.
    assert_eq!(line["kind"], "interrupted");
    assert_eq!(line["utterance_id"], 2);
    assert_eq!(line["trigger"], "server_vad");
    // And it carries its time, in the shape the report's reader looks for.
    assert_eq!(line["timestamp"]["secs_since_epoch"], 1_790_013_214u64);
    assert_eq!(line["timestamp"]["nanos_since_epoch"], 15_000_000u64);
}
