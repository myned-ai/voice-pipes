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
fn bench_ab_args_refuses_zero_reps() {
    let parse = |reps| TestCli::try_parse_from(["bench-ab", "--a", "piper:a.onnx", "--reps", reps]);
    assert_eq!(parse("3").expect("3 reps").bench.reps, 3);
    assert!(parse("0").is_err());
}
