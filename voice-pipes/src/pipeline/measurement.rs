//! Measurement faults: a turn's numbers checked against each other.
//!
//! A metric that cannot be true (a zero time-to-first-token on a turn that
//! generated tokens, a provider breakdown longer than the engine span that
//! contains it, stage waits that do not add up to the span they telescope)
//! is a fault in the measurement, not slowness. Flagging it on the turn
//! record, at the place the record is built, means every consumer (the
//! admin report, the bench collector, a `jq` over the capture) sees the
//! same verdict, and no consumer charges the impossible value to the next
//! component. The admin report applies the same rules again on old captures
//! that predate this field.

use serde::{Deserialize, Serialize};

use super::metrics::TurnComponentMetrics;

/// Stage waits are allowed to miss their telescoped total by this much
/// before the disagreement is a fault: rounding to 0.1 ms and the
/// separate reads of one clock account for far less.
const STAGE_SUM_TOLERANCE_MS: f64 = 50.0;
/// ... and by this fraction of the total.
const STAGE_SUM_TOLERANCE_RATIO: f64 = 0.05;
/// A provider's integer-millisecond breakdown may round up past the
/// engine's 0.1 ms span by less than a millisecond.
const CONTAINMENT_TOLERANCE_MS: f64 = 1.0;

/// One impossible or contradictory value on a turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasurementFault {
    /// Which check failed: `zero_with_work`, `breakdown_exceeds_stage` or
    /// `stages_disagree`. Reports key it as `measurement.<rule>`.
    pub rule: String,
    /// The component whose numbers disagree (`llm`, `tts`, `realtime`).
    pub component: String,
    /// The metric that cannot be true.
    pub metric: String,
    /// Its value.
    pub value: f64,
    /// The value it was checked against, when the check is a comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound: Option<f64>,
    /// What is wrong, in a sentence.
    pub detail: String,
}

/// The faults in a turn's components. Empty when every number is
/// consistent with the others, or when nothing was measured.
#[must_use]
pub fn measurement_faults(components: &[TurnComponentMetrics]) -> Vec<MeasurementFault> {
    let mut faults = Vec::new();
    for c in components {
        match c.kind.as_str() {
            "llm" => llm_faults(c, &mut faults),
            "tts" | "realtime" => tts_faults(c, &mut faults),
            _ => {}
        }
    }
    let llm = components.iter().find(|c| c.kind == "llm");
    if let Some(tts) = components.iter().find(|c| c.kind == "tts") {
        stage_sum_fault(llm, tts, &mut faults);
    }
    faults
}

fn num(c: &TurnComponentMetrics, key: &str) -> Option<f64> {
    c.extras.get(key).and_then(serde_json::Value::as_f64)
}

fn positive(c: &TurnComponentMetrics, key: &str) -> bool {
    num(c, key).is_some_and(|v| v > 0.0)
}

fn llm_faults(c: &TurnComponentMetrics, out: &mut Vec<MeasurementFault>) {
    let ttft = num(c, "ttft_ms");
    let did_work = [
        "generation_ms",
        "token_count",
        "token_estimate",
        "llm_perceived_ttft_ms",
    ]
    .iter()
    .any(|k| positive(c, k));
    if let Some(t) = ttft
        && t <= 0.0
        && did_work
    {
        out.push(MeasurementFault {
            rule: "zero_with_work".into(),
            component: c.kind.clone(),
            metric: "ttft_ms".into(),
            value: t,
            bound: None,
            detail: "the model reported no time to first token on a turn that generated tokens; the value is treated as missing, not as a fast model".into(),
        });
    }
    if let Some(t) = ttft
        && let Some(wait) = num(c, "llm_wait_ms")
        && t > wait + CONTAINMENT_TOLERANCE_MS
    {
        out.push(MeasurementFault {
            rule: "breakdown_exceeds_stage".into(),
            component: c.kind.clone(),
            metric: "ttft_ms".into(),
            value: t,
            bound: Some(wait),
            detail: format!(
                "the provider's ttft_ms ({t:.1} ms) is longer than the engine's llm_wait_ms ({wait:.1} ms) that contains it"
            ),
        });
    }
}

fn tts_faults(c: &TurnComponentMetrics, out: &mut Vec<MeasurementFault>) {
    let ttfb = num(c, "ttfb_ms");
    if let Some(t) = ttfb
        && t <= 0.0
        && positive(c, "audio_duration_ms")
    {
        out.push(MeasurementFault {
            rule: "zero_with_work".into(),
            component: c.kind.clone(),
            metric: "ttfb_ms".into(),
            value: t,
            bound: None,
            detail: "synthesis reported no time to first audio on a turn that produced audio; the value is treated as missing".into(),
        });
    }
    if let Some(t) = ttfb
        && let Some(wait) = num(c, "tts_wait_ms")
        && t > wait + CONTAINMENT_TOLERANCE_MS
    {
        out.push(MeasurementFault {
            rule: "breakdown_exceeds_stage".into(),
            component: c.kind.clone(),
            metric: "ttfb_ms".into(),
            value: t,
            bound: Some(wait),
            detail: format!(
                "the provider's ttfb_ms ({t:.1} ms) is longer than the engine's tts_wait_ms ({wait:.1} ms) that contains it"
            ),
        });
    }
}

/// `commit_to_first_audio_ms` on the synthesis span is built as the model
/// span's `llm_wait` plus the synthesis span's `tts_wait` and
/// `output_wait`; when the record's three waits do not add up to it, one
/// of the four was not read from the clock it claims.
fn stage_sum_fault(
    llm: Option<&TurnComponentMetrics>,
    tts: &TurnComponentMetrics,
    out: &mut Vec<MeasurementFault>,
) {
    let Some(total) = num(tts, "commit_to_first_audio_ms").filter(|t| *t > 0.0) else {
        return;
    };
    let waits = [
        llm.and_then(|c| num(c, "llm_wait_ms")),
        num(tts, "tts_wait_ms"),
        num(tts, "output_wait_ms"),
    ];
    if waits.iter().all(Option::is_none) {
        return;
    }
    let sum: f64 = waits.iter().flatten().sum();
    let diff = (sum - total).abs();
    if diff > STAGE_SUM_TOLERANCE_MS && diff / total > STAGE_SUM_TOLERANCE_RATIO {
        out.push(MeasurementFault {
            rule: "stages_disagree".into(),
            component: tts.kind.clone(),
            metric: "commit_to_first_audio_ms".into(),
            value: total,
            bound: Some(sum),
            detail: format!(
                "the stage waits add up to {sum:.1} ms but commit_to_first_audio_ms is {total:.1} ms, {diff:.1} ms apart"
            ),
        });
    }
}

#[cfg(test)]
#[path = "tests/measurement.rs"]
mod tests;
