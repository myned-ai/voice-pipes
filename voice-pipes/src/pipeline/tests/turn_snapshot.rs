use std::time::{Duration, Instant};

use super::{TurnMeasurements, assemble};
use crate::pipeline::metrics::{TurnComponentMetrics, TurnMetricsSnapshot};
use crate::pipeline::throughput::{ChainStats, OutputThroughput};
use crate::pipeline::types::{SttLatencyMissing, Utterance, UtteranceSource};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A spoken turn that ran whole: committed at `t0`, first text fragment
/// 100 ms later, first synthesised audio at 150 ms, first audio out at
/// 180 ms, synthesis over at 400 ms.
fn whole_turn(utterance: &Utterance, t0: Instant) -> TurnMeasurements<'_> {
    TurnMeasurements {
        utterance,
        interrupted: false,
        commit_start: t0,
        process_start: t0,
        process_total: ms(450),
        llm_provider_name: "fake-llm".into(),
        is_accepted: false,
        ttft: Some((ms(60), ms(60), true)),
        llm_generation: Some(ms(200)),
        llm_token_estimate: Some(12),
        llm_token_count: None,
        llm_input_tokens: None,
        llm_cached_tokens: None,
        first_frag_instant: Some(t0 + ms(100)),
        spec_rollbacks: None,
        spec_tokens_generated: None,
        spec_tokens_accepted: None,
        spec_efficiency: None,
        tts_provider_name: "fake-tts".into(),
        tts_skipped: false,
        cold_start_observed: false,
        tts_error: None,
        tts_total_samples: 16_000,
        tts_observed_rate: Some(16_000),
        tts_observed_channels: 1,
        tts_synthesis: Some(ms(250)),
        // First fragment to first synthesised audio, as the engine
        // measures it: the same 50 ms as `tts_wait_ms`.
        tts_ttfb: Some(ms(50)),
        leading_silence_ms: Some(20),
        tts_chars: Some(11),
        first_tts_audio_instant: Some(t0 + ms(150)),
        first_emit_instant: Some(t0 + ms(180)),
        last_tts_audio_at: Some(t0 + ms(400)),
        output_throughput: OutputThroughput::default(),
        chain_stats: ChainStats::default(),
    }
}

fn spoken() -> Utterance {
    Utterance {
        text: "hello".into(),
        utterance_id: 7,
        stt_latency: Some(ms(140)),
        endpointing_latency: Some(ms(520)),
        ..Utterance::default()
    }
}

fn span<'a>(snapshot: &'a TurnMetricsSnapshot, kind: &str) -> &'a TurnComponentMetrics {
    snapshot
        .component_by_kind(kind)
        .unwrap_or_else(|| panic!("no {kind} span in {snapshot:?}"))
}

/// The three waits a caller sits through add up to the wait for the first
/// audio, and each is measured from the end of the one before.
#[test]
fn the_stages_of_a_whole_turn_add_up_to_the_wait_for_first_audio() {
    let utterance = spoken();
    let snapshot = assemble(whole_turn(&utterance, Instant::now()));

    assert_eq!(snapshot.utterance_id, 7);
    assert!(!snapshot.interrupted);
    assert_eq!(snapshot.total_ms, 450);
    let llm = span(&snapshot, "llm");
    let tts = span(&snapshot, "tts");
    assert_eq!(llm.extras["llm_wait_ms"], 100.0);
    assert_eq!(tts.extras["tts_wait_ms"], 50.0);
    assert_eq!(tts.extras["output_wait_ms"], 30.0);
    assert_eq!(tts.extras["commit_to_first_audio_ms"], 180.0);
    // Leading silence is added to the first byte to say when it was heard.
    assert_eq!(tts.extras["ttfb_ms"], 50);
    assert_eq!(tts.extras["tts_audible_ttfb_ms"], 70);
    // One second of audio synthesised in 250 ms.
    assert_eq!(tts.extras["audio_duration_ms"], 1000);
    assert_eq!(tts.extras["rtf"], 0.25);
    // The synthesis span runs from the first fragment to the last audio.
    assert_eq!((tts.started_at_ms, tts.finished_at_ms), (100, Some(400)));
}

/// A turn whose numbers agree carries no measurement fault, and the field
/// stays off the wire.
#[test]
fn a_consistent_turn_carries_no_measurement_fault() {
    let utterance = spoken();
    let snapshot = assemble(whole_turn(&utterance, Instant::now()));
    assert!(
        snapshot.measurement_faults.is_empty(),
        "{:?}",
        snapshot.measurement_faults
    );
    let json = serde_json::to_value(&snapshot).expect("serialises");
    assert!(json.get("measurement_faults").is_none());
}

/// A provider that reports a first token later than the engine saw the
/// first fragment is flagged on the record itself, where every consumer
/// reads it, in place of the report blaming synthesis for the gap.
#[test]
fn a_provider_ttft_past_the_engine_span_is_a_fault_on_the_record() {
    let utterance = spoken();
    let mut measured = whole_turn(&utterance, Instant::now());
    // The engine's wait to the first fragment is 100 ms; the provider
    // claims its first token took 900 ms.
    measured.ttft = Some((ms(900), ms(900), true));
    let snapshot = assemble(measured);

    assert_eq!(
        snapshot.measurement_faults.len(),
        1,
        "{:?}",
        snapshot.measurement_faults
    );
    let fault = &snapshot.measurement_faults[0];
    assert_eq!(fault.rule, "breakdown_exceeds_stage");
    assert_eq!(fault.component, "llm");
    assert_eq!(fault.metric, "ttft_ms");
    assert_eq!(fault.value, 900.0);
    assert_eq!(fault.bound, Some(100.0));
    let json = serde_json::to_value(&snapshot).expect("serialises");
    assert_eq!(
        json["measurement_faults"][0]["rule"],
        "breakdown_exceeds_stage"
    );
}

/// Recognition is reported as it was measured upstream, with where its
/// clock starts.
#[test]
fn a_spoken_turn_carries_its_recognition_time_and_anchor() {
    let utterance = spoken();
    let snapshot = assemble(whole_turn(&utterance, Instant::now()));
    let stt = span(&snapshot, "stt");
    assert_eq!(stt.extras["processing_ms"], 140);
    assert_eq!(stt.extras["processing_anchor"], "end_of_speech");
    assert_eq!(stt.extras["endpointing_ms"], 520);
    assert_eq!(stt.latency_ms, Some(140));
    assert_eq!(snapshot.stt_latency_ms(), Some(140));
}

/// The recognition span carries the engine's count of the turn's audio and
/// what ended the turn; the provider's own audio figure does not stand in
/// for the count.
#[test]
fn the_recognition_span_carries_the_turns_audio_and_what_ended_it() {
    use crate::pipeline::types::TurnEndTrigger;
    let utterance = Utterance {
        stt_audio: Some(ms(9_150)),
        turn_end: Some(TurnEndTrigger::Timeout),
        inference_metrics: Some(crate::stt::InferenceMetrics::measured(3.38, ms(170), 4)),
        ..spoken()
    };
    let snapshot = assemble(whole_turn(&utterance, Instant::now()));
    let stt = span(&snapshot, "stt");
    assert_eq!(stt.extras["stt_audio_duration_ms"], 9_150);
    assert_eq!(stt.extras["turn_end_trigger"], "timeout");
    assert_eq!(stt.extras["stt_inference_count"], 4);

    // Not known is absent, never a zero or a guess.
    let snapshot = assemble(whole_turn(&spoken(), Instant::now()));
    let stt = span(&snapshot, "stt");
    assert!(stt.extras.get("stt_audio_duration_ms").is_none());
    assert!(stt.extras.get("turn_end_trigger").is_none());
}

/// A final that came before the end of speech has no recognition time: the
/// snapshot says why and reports no number, on the span or in its extras.
#[test]
fn a_missing_recognition_time_is_absent_with_its_reason_never_zero() {
    let utterance = Utterance {
        stt_latency: None,
        stt_latency_missing: Some(SttLatencyMissing::FinalPrecededCommit),
        stt_audio: None,
        turn_end: None,
        ..spoken()
    };
    let snapshot = assemble(whole_turn(&utterance, Instant::now()));
    let stt = span(&snapshot, "stt");
    assert!(stt.extras.get("processing_ms").is_none());
    assert_eq!(
        stt.extras["processing_missing_reason"],
        "final_preceded_commit"
    );
    assert_eq!(stt.latency_ms, None);
    assert_eq!(snapshot.stt_latency_ms(), None);
}

/// Words the agent supplied: nothing was recognised and no model was asked,
/// so there is no recognition span, the model's timings are absent with the
/// reason, and synthesis is timed from the commit.
#[test]
fn an_agent_say_turn_has_no_recognition_and_a_skipped_model() {
    let utterance = Utterance {
        source: UtteranceSource::AgentSay,
        stt_latency: None,
        endpointing_latency: None,
        ..spoken()
    };
    let snapshot = assemble(whole_turn(&utterance, Instant::now()));

    assert!(snapshot.component_by_kind("stt").is_none());
    let llm = span(&snapshot, "llm");
    assert_eq!(llm.extras["stage_skipped_reason"], "agent_say");
    for absent in ["ttft_ms", "generation_ms", "llm_wait_ms", "token_estimate"] {
        assert!(
            llm.extras.get(absent).is_none(),
            "{absent} on a skipped model"
        );
    }
    assert_eq!(llm.latency_ms, None);
    let tts = span(&snapshot, "tts");
    assert_eq!(tts.extras["tts_wait_ms"], 150.0);
}

/// A turn cut short before synthesis finished: it is marked interrupted,
/// reports no synthesis time, and its synthesis span is left open.
#[test]
fn an_interrupted_turn_leaves_its_synthesis_span_open() {
    let utterance = spoken();
    let snapshot = assemble(TurnMeasurements {
        interrupted: true,
        tts_synthesis: None,
        ..whole_turn(&utterance, Instant::now())
    });
    assert!(snapshot.interrupted);
    let tts = span(&snapshot, "tts");
    assert!(tts.extras.get("synthesis_ms").is_none());
    assert_eq!(tts.finished_at_ms, None);
    assert_eq!(tts.latency_ms, None);
}

/// Speculative audio used in place of synthesis on commit: synthesis says
/// it was skipped and the output is timed from the commit.
#[test]
fn accepted_speculative_audio_skips_both_stages_and_says_so() {
    let utterance = spoken();
    let snapshot = assemble(TurnMeasurements {
        is_accepted: true,
        tts_skipped: true,
        ..whole_turn(&utterance, Instant::now())
    });
    let llm = span(&snapshot, "llm");
    let tts = span(&snapshot, "tts");
    assert_eq!(llm.extras["stage_skipped_reason"], "speculative_accept");
    assert_eq!(tts.extras["stage_skipped_reason"], "speculative_accept");
    assert!(tts.extras.get("ttfb_ms").is_none());
    assert!(tts.extras.get("tts_wait_ms").is_none());
    assert_eq!(tts.extras["output_wait_ms"], 180.0);
}
