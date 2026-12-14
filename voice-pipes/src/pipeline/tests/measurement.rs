use super::{MeasurementFault, measurement_faults};
use crate::pipeline::metrics::TurnComponentMetrics;

fn component(kind: &str, extras: serde_json::Value) -> TurnComponentMetrics {
    let serde_json::Value::Object(extras) = extras else {
        panic!("extras is an object");
    };
    TurnComponentMetrics {
        component_id: format!("{kind}:fake"),
        kind: kind.into(),
        started_at_ms: 0,
        finished_at_ms: Some(100),
        latency_ms: Some(100),
        provider: Some("fake".into()),
        cold_start: false,
        error: None,
        extras,
    }
}

fn rules(faults: &[MeasurementFault]) -> Vec<(&str, &str)> {
    faults
        .iter()
        .map(|f| (f.rule.as_str(), f.metric.as_str()))
        .collect()
}

/// A turn whose numbers agree has no faults.
#[test]
fn a_consistent_turn_has_no_faults() {
    let llm = component(
        "llm",
        serde_json::json!({ "ttft_ms": 60, "llm_wait_ms": 100.0, "generation_ms": 200, "token_estimate": 12 }),
    );
    let tts = component(
        "tts",
        serde_json::json!({
            "ttfb_ms": 50, "tts_wait_ms": 50.0, "output_wait_ms": 30.0,
            "commit_to_first_audio_ms": 180.0, "audio_duration_ms": 1500
        }),
    );
    assert!(measurement_faults(&[llm, tts]).is_empty());
}

/// A model that generated tokens did not do it in no time: a zero TTFT is
/// a fault on the measurement, not a fast model.
#[test]
fn a_zero_ttft_on_a_turn_with_tokens_is_a_fault() {
    let llm = component(
        "llm",
        serde_json::json!({ "ttft_ms": 0, "generation_ms": 200, "token_count": 40 }),
    );
    let faults = measurement_faults(&[llm]);
    assert_eq!(rules(&faults), vec![("zero_with_work", "ttft_ms")]);
    assert_eq!(faults[0].component, "llm");
    assert_eq!(faults[0].value, 0.0);
}

/// A zero TTFT on a turn that did no work (a skipped model stage) is not a
/// contradiction.
#[test]
fn a_zero_ttft_without_work_is_not_a_fault() {
    let llm = component("llm", serde_json::json!({ "ttft_ms": 0 }));
    assert!(measurement_faults(&[llm]).is_empty());
}

/// Synthesis that produced audio took time to produce the first of it.
#[test]
fn a_zero_ttfb_with_audio_is_a_fault() {
    let tts = component(
        "tts",
        serde_json::json!({ "ttfb_ms": 0, "audio_duration_ms": 900 }),
    );
    assert_eq!(
        rules(&measurement_faults(&[tts])),
        vec![("zero_with_work", "ttfb_ms")]
    );
}

/// The provider's figure sits inside the engine's span; one that is longer
/// than its container was not measured where it says.
#[test]
fn a_provider_breakdown_longer_than_its_engine_span_is_a_fault() {
    let llm = component(
        "llm",
        serde_json::json!({ "ttft_ms": 450, "llm_wait_ms": 120.0, "generation_ms": 10 }),
    );
    let tts = component(
        "tts",
        serde_json::json!({ "ttfb_ms": 300, "tts_wait_ms": 80.0 }),
    );
    let faults = measurement_faults(&[llm, tts]);
    assert_eq!(
        rules(&faults),
        vec![
            ("breakdown_exceeds_stage", "ttft_ms"),
            ("breakdown_exceeds_stage", "ttfb_ms"),
        ]
    );
    assert_eq!(faults[0].bound, Some(120.0));
    assert_eq!(faults[1].bound, Some(80.0));
}

/// An integer-millisecond alias may round up past the 0.1 ms span by less
/// than a millisecond; that is rounding, not a fault.
#[test]
fn rounding_up_by_under_a_millisecond_is_not_a_fault() {
    let tts = component(
        "tts",
        serde_json::json!({ "ttfb_ms": 51, "tts_wait_ms": 50.4 }),
    );
    assert!(measurement_faults(&[tts]).is_empty());
}

/// The three waits telescope into the commit-to-first-audio span; when
/// they do not add up to it, one of them was not read from the same clock.
/// The model's wait is read from the model span, the rest from synthesis.
#[test]
fn stage_waits_that_do_not_add_up_are_a_fault() {
    let llm = component("llm", serde_json::json!({ "llm_wait_ms": 100.0 }));
    let tts = component(
        "tts",
        serde_json::json!({
            "tts_wait_ms": 50.0, "output_wait_ms": 30.0,
            "commit_to_first_audio_ms": 400.0
        }),
    );
    let faults = measurement_faults(&[llm, tts]);
    assert_eq!(
        rules(&faults),
        vec![("stages_disagree", "commit_to_first_audio_ms")]
    );
    assert_eq!(faults[0].value, 400.0);
    assert_eq!(faults[0].bound, Some(180.0));
}

/// A small disagreement is tolerated: under 50 ms, or under 5 % of the
/// total, whichever is the stricter.
#[test]
fn a_small_stage_disagreement_is_tolerated() {
    let llm = component("llm", serde_json::json!({ "llm_wait_ms": 100.0 }));
    let close = component(
        "tts",
        serde_json::json!({
            "tts_wait_ms": 50.0, "output_wait_ms": 30.0,
            "commit_to_first_audio_ms": 220.0
        }),
    );
    assert!(measurement_faults(&[llm, close]).is_empty());
    let llm = component("llm", serde_json::json!({ "llm_wait_ms": 1000.0 }));
    let long_turn = component(
        "tts",
        serde_json::json!({
            "tts_wait_ms": 500.0, "output_wait_ms": 300.0,
            "commit_to_first_audio_ms": 1860.0
        }),
    );
    assert!(measurement_faults(&[llm, long_turn]).is_empty());
}

/// A skipped model stage has no `llm_wait_ms`; the sum is the synthesis
/// waits alone and is judged against the total the same way.
#[test]
fn a_skipped_model_stage_adds_nothing_to_the_sum() {
    let tts = component(
        "tts",
        serde_json::json!({
            "tts_wait_ms": 50.0, "output_wait_ms": 30.0,
            "commit_to_first_audio_ms": 80.0
        }),
    );
    assert!(measurement_faults(&[tts]).is_empty());
}

/// With no waits recorded there is nothing to add up.
#[test]
fn no_stage_waits_means_no_disagreement() {
    let tts = component(
        "tts",
        serde_json::json!({ "commit_to_first_audio_ms": 400.0 }),
    );
    assert!(measurement_faults(&[tts]).is_empty());
}

/// A fused speech-to-speech component is checked like synthesis.
#[test]
fn a_realtime_component_is_checked_like_synthesis() {
    let rt = component(
        "realtime",
        serde_json::json!({ "ttfb_ms": 0, "audio_duration_ms": 2000 }),
    );
    let faults = measurement_faults(&[rt]);
    assert_eq!(rules(&faults), vec![("zero_with_work", "ttfb_ms")]);
    assert_eq!(faults[0].component, "realtime");
}

/// The fault serialises with its rule, metric, value and bound, so a report
/// can key it `measurement.<rule>` without re-deriving anything.
#[test]
fn a_fault_serialises_its_fields() {
    let tts = component(
        "tts",
        serde_json::json!({ "ttfb_ms": 300, "tts_wait_ms": 80.0 }),
    );
    let faults = measurement_faults(&[tts]);
    let json = serde_json::to_value(&faults[0]).expect("serialises");
    assert_eq!(json["rule"], "breakdown_exceeds_stage");
    assert_eq!(json["component"], "tts");
    assert_eq!(json["metric"], "ttfb_ms");
    assert_eq!(json["value"], 300.0);
    assert_eq!(json["bound"], 80.0);
}
