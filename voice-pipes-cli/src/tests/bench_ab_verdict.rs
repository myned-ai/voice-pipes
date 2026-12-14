use super::*;
use serde_json::json;

/// A variant whose utterance `u<i>` was spoken once per value in `takes[i]`.
fn variant(name: &str, field: &str, takes: &[&[f64]]) -> Value {
    let entries: Vec<Value> = takes
        .iter()
        .enumerate()
        .flat_map(|(i, vals)| {
            vals.iter()
                .map(move |v| json!({"text": format!("u{i}"), field: v}))
        })
        .collect();
    json!({
        "variant_name": name,
        "summary": {"scenarios_failed": 0},
        "scenarios": [{"tts_entries": entries}],
    })
}

/// The same variant with a second metric merged into each take.
fn with_metric(mut variant: Value, field: &str, vals: &[f64]) -> Value {
    let entries = variant["scenarios"][0]["tts_entries"]
        .as_array_mut()
        .unwrap();
    assert_eq!(entries.len(), vals.len());
    for (e, v) in entries.iter_mut().zip(vals) {
        e[field] = json!(v);
    }
    variant
}

fn verdict(a: Value, b: Value) -> String {
    compute_winner_line(&json!({"variant_results": [a, b]}))
}

#[test]
fn a_gap_inside_the_variation_between_takes_names_no_winner() {
    // 13.3% against 16.7% on average, but single takes of either span 20 pp.
    let a = variant("A", "wer", &[&[0.0, 0.2, 0.2], &[0.2, 0.0, 0.2]]);
    let b = variant("B", "wer", &[&[0.2, 0.0, 0.2], &[0.2, 0.2, 0.2]]);
    let line = verdict(a, b);
    assert!(
        line.starts_with("No clear winner between A and B"),
        "{line}"
    );
}

#[test]
fn a_gap_larger_than_the_variation_names_the_lower_wer() {
    let a = variant("A", "wer", &[&[0.30, 0.31, 0.29], &[0.10, 0.11, 0.09]]);
    let b = variant("B", "wer", &[&[0.10, 0.11, 0.09], &[0.10, 0.09, 0.11]]);
    assert_eq!(
        verdict(a.clone(), b.clone()),
        "Winner: B (10.0 pp lower WER)"
    );
    assert_eq!(verdict(b, a), "Winner: B (10.0 pp lower WER)");
}

#[test]
fn utterances_that_differ_from_each_other_are_not_noise() {
    // Every voice fails the IBAN; that spread is the corpus, not the takes.
    let a = variant("A", "wer", &[&[0.0, 0.0, 0.0], &[0.50, 0.50, 0.50]]);
    let b = variant("B", "wer", &[&[0.0, 0.0, 0.0], &[0.40, 0.40, 0.40]]);
    assert_eq!(verdict(a, b), "Winner: B (5.0 pp lower WER)");
}

#[test]
fn a_repeatable_but_tiny_wer_gap_names_no_winner() {
    let a = variant("A", "wer", &[&[0.100; 3], &[0.1; 3]]);
    let b = variant("B", "wer", &[&[0.106; 3], &[0.1; 3]]);
    let line = verdict(a, b);
    assert!(line.starts_with("No clear winner"), "{line}");
}

#[test]
fn single_takes_never_name_a_winner() {
    let a = variant("A", "wer", &[&[0.5], &[0.5], &[0.5], &[0.5], &[0.5]]);
    let b = variant("B", "wer", &[&[0.0], &[0.0], &[0.0], &[0.0], &[0.0]]);
    let a = with_metric(a, "audible_ttfb_ms", &[900.0; 5]);
    let b = with_metric(b, "audible_ttfb_ms", &[90.0; 5]);
    let line = verdict(a, b);
    assert!(line.starts_with("No winner declared"), "{line}");
    assert!(line.contains("--reps 3"), "{line}");
}

#[test]
fn latency_decides_only_when_wer_does_not_and_says_which_latency() {
    let takes: &[&[f64]] = &[&[0.1; 3], &[0.1; 3]];
    let audible =
        |name, ms: &[f64]| with_metric(variant(name, "wer", takes), "audible_ttfb_ms", ms);
    let slow = audible("A", &[270.0, 275.0, 280.0, 300.0, 305.0, 310.0]);
    let fast = audible("B", &[90.0, 95.0, 85.0, 90.0, 95.0, 85.0]);
    assert_eq!(
        verdict(slow.clone(), fast),
        "Winner: B (200 ms lower average audible TTFB; no clear WER difference)"
    );
    let jittery = audible("B", &[100.0, 500.0, 220.0, 120.0, 520.0, 210.0]);
    let line = verdict(slow, jittery);
    assert!(line.starts_with("No clear winner"), "{line}");

    let a = variant("A", "ttfb_ms", &[&[270.0, 272.0, 274.0], &[270.0; 3]]);
    let b = variant("B", "ttfb_ms", &[&[90.0, 92.0, 94.0], &[90.0; 3]]);
    assert_eq!(
        verdict(a, b),
        "Winner: B (180 ms lower average TTFB; WER was not scored)",
        "a raw figure is not called audible"
    );
}

#[test]
fn the_cold_first_take_does_not_count_towards_latency() {
    let mut a = variant(
        "A",
        "audible_ttfb_ms",
        &[&[5000.0, 90.0, 91.0, 92.0], &[90.0, 91.0, 92.0]],
    );
    a["scenarios"][0]["tts_entries"][0]["cold_start"] = json!(true);
    let b = variant(
        "B",
        "audible_ttfb_ms",
        &[&[200.0, 201.0, 202.0], &[200.0, 201.0, 202.0]],
    );
    assert_eq!(
        verdict(a, b),
        "Winner: A (110 ms lower average audible TTFB; WER was not scored)"
    );
}

#[test]
fn a_single_model_line_names_the_latency_it_prints() {
    let line = |ttfb: Value| {
        compute_winner_line(&json!({"variant_results": [{
            "variant_name": "Piper (lessac)",
            "summary": ttfb,
        }]}))
    };
    assert_eq!(
        line(json!({"avg_wer": 0.025, "p50_tts_audible_ttfb_ms": 142.4,
                    "p50_tts_ttfb_ms": 110.0, "avg_tts_rtf": 0.185})),
        "Piper (lessac): Avg WER 2.5%, P50 audible TTFB 142 ms, Avg RTF 0.185"
    );
    assert_eq!(
        line(json!({"p50_tts_ttfb_ms": 110.0})),
        "Piper (lessac): P50 TTFB 110 ms"
    );
}

#[test]
fn a_failed_scenario_is_reported_instead_of_a_winner() {
    assert_eq!(
        compute_winner_line(&json!({"variant_results": [{
            "variant_name": "Piper (lessac)",
            "summary": {"scenarios_failed": 1}
        }]})),
        "Benchmark failed — see error details above"
    );
}

#[test]
fn an_orchestrator_that_ignores_reps_is_called_out() {
    let results = json!({"variant_results": [variant("A", "wer", &[&[0.1], &[0.1]])]});
    assert_eq!(missing_takes_warning(&results, 2), None);
    let warning = missing_takes_warning(&results, 6).expect("2 of 6 takes");
    assert!(warning.contains("2 of 6"), "{warning}");
}

/// Audible TTFBs of a real run of one Piper voice against itself. The second
/// run was 29 ms faster throughout, more than its takes vary.
#[test]
fn a_voice_does_not_beat_itself_when_the_machine_speeds_up() {
    let mut a = variant(
        "Piper one",
        "audible_ttfb_ms",
        &[
            &[253.0, 281.0, 250.0],
            &[433.0, 446.0, 504.0],
            &[374.0, 378.0, 443.0],
            &[434.0, 448.0, 420.0],
            &[423.0, 425.0, 506.0],
            &[347.0, 347.0, 364.0],
        ],
    );
    let mut b = variant(
        "Piper two",
        "audible_ttfb_ms",
        &[
            &[275.0, 224.0, 208.0],
            &[423.0, 444.0, 417.0],
            &[363.0, 411.0, 410.0],
            &[453.0, 401.0, 405.0],
            &[401.0, 390.0, 412.0],
            &[314.0, 324.0, 353.0],
        ],
    );
    for v in [&mut a, &mut b] {
        v["scenarios"][0]["tts_entries"][0]["cold_start"] = json!(true);
    }
    let line = verdict(a, b);
    assert!(line.starts_with("No clear winner"), "{line}");
}
