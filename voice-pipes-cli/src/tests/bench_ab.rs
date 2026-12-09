use super::*;
use clap::Parser;

#[derive(Parser)]
struct TestCli {
    #[command(flatten)]
    bench: BenchAbArgs,
}

#[test]
fn bench_ab_args_allows_single_model_without_b() {
    let parsed = TestCli::try_parse_from([
        "bench-ab",
        "--a",
        "piper:models/en_US-lessac-medium.onnx",
        "--preset",
        "plain",
    ])
    .expect("single-model args should parse");
    assert_eq!(parsed.bench.a, "piper:models/en_US-lessac-medium.onnx");
    assert!(parsed.bench.b.is_none());
}

#[test]
fn bench_ab_args_parses_two_models() {
    let parsed = TestCli::try_parse_from([
        "bench-ab",
        "--a",
        "piper:models/a.onnx",
        "--b",
        "kokoro:models/kokoro",
    ])
    .expect("two-model args should parse");
    assert_eq!(parsed.bench.a, "piper:models/a.onnx");
    assert_eq!(parsed.bench.b.as_deref(), Some("kokoro:models/kokoro"));
}

#[test]
fn compute_winner_line_single_model_summary() {
    let results = json!({
        "variant_results": [{
            "variant_name": "Piper (lessac)",
            "summary": {
                "scenarios_failed": 0,
                "avg_wer": 0.025,
                "p50_tts_audible_ttfb_ms": 142.4,
                "avg_tts_rtf": 0.185
            }
        }]
    });
    assert_eq!(
        compute_winner_line(&results),
        "Piper (lessac): Avg WER 2.5%, P50 TTFB 142 ms, Avg RTF 0.185"
    );
}

#[test]
fn compute_winner_line_single_model_failure() {
    let results = json!({
        "variant_results": [{
            "variant_name": "Piper (lessac)",
            "summary": {
                "scenarios_failed": 1
            }
        }]
    });
    assert_eq!(
        compute_winner_line(&results),
        "Benchmark failed — see error details above"
    );
}
