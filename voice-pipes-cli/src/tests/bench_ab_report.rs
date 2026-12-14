use super::*;
use serde_json::json;
use tempfile::TempDir;

#[test]
fn write_html_report_renders_single_variant_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let out = tmp.path().join("single.html");
    let results = json!({
        "variant_results": [{
            "variant_name": "Piper (lessac)",
            "summary": {
                "p50_tts_ttfb_ms": 110.0,
                "p50_tts_audible_ttfb_ms": 140.0,
                "avg_tts_rtf": 0.2,
                "avg_wer": 0.01,
                "tts_failure_rate": 0.0
            },
            "scenarios": [{
                "tts_entries": [{
                    "entry_id": "plain-short-01",
                    "text": "Hello there.",
                    "wer": 0.0,
                    "audible_ttfb_ms": 140.0,
                    "rtf": 0.2,
                    "transcript": "Hello there."
                }]
            }]
        }]
    });
    write_html_report(
        &out,
        "Piper (lessac) (Plain)",
        "Piper (lessac): Avg WER 1.0%",
        &results,
    )
    .expect("write report");
    let html = std::fs::read_to_string(&out).expect("read report");
    assert!(html.contains("<h2>Utterances</h2>"));
    assert!(!html.contains("Side-by-Side Utterances"));
    assert!(html.contains("Piper (lessac)"));
    assert!(html.contains("plain-short-01"));
    assert!(html.contains("· Audible TTFB 140 ms ·"));
}
