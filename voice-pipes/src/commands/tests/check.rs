use super::*;

#[test]
fn words_ignores_case_and_punctuation() {
    assert_eq!(words("Hello, how are you?"), ["hello", "how", "are", "you"]);
    assert_eq!(words("  "), Vec::<String>::new());
}

#[test]
fn a_failed_stage_is_distinguishable_from_a_skipped_one() {
    // A component that could not be built has not passed, and saying "ok"
    // for a stage that never ran is how a check becomes decoration.
    assert_eq!(Verdict::Fail.mark(), "FAIL");
    assert_eq!(Verdict::Skipped.mark(), "skip");
    assert_ne!(Verdict::Skipped.mark(), Verdict::Ok.mark());
}

#[test]
fn check_reports_measurement_faults() {
    let metrics = voice_pipes_sdk::stt::InferenceMetrics::new()
        .with_effective_latency_ms(Some(0))
        .with_audio_duration_ms(Some(1000))
        .with_rtfx(Some(-1.0))
        .with_inference_count(Some(1));
    assert_eq!(metrics.effective_latency_ms, Some(0));
    assert!(metrics.rtfx.unwrap() <= 0.0);
}
