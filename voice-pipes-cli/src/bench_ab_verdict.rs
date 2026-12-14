//! The one-line verdict of `voice-pipes bench-ab`.
//!
//! A synthesiser that samples says the same sentence a little differently each
//! time, so two runs of one voice already differ in WER and latency. A winner
//! is named only when the gap between the variants is larger than that
//! variation, which is measured from the repeated takes of each utterance.

use std::collections::BTreeMap;

use serde_json::Value;

/// Smallest WER gap (a fraction, so 1 pp) worth naming a winner over, however
/// repeatable the two voices are.
const MIN_WER_GAP: f64 = 0.01;

/// Smallest latency gap (ms) worth naming a winner over.
const MIN_LATENCY_GAP_MS: f64 = 20.0;

/// Smallest latency gap worth naming a winner over, as a share of the slower
/// variant. The variants run one after the other, so a machine that is busier
/// during one of them shifts all its takes together, which the variation
/// between takes cannot show: one voice measured 7% apart from itself.
const MIN_LATENCY_GAP_SHARE: f64 = 0.2;

/// How many standard errors a gap must exceed to count as real.
const NOISE_MULTIPLIER: f64 = 3.0;

/// Repeated takes a variant needs beyond the first of each utterance before
/// its variation is an estimate and not a guess.
const MIN_REPEATS: usize = 4;

/// What the takes say about one metric of two variants.
enum Gap {
    /// Neither variant, or only one, reported the metric.
    Missing,
    /// Too few repeated takes to know how much the metric varies by itself.
    Unmeasured,
    /// The gap is small, or no larger than the variation between takes.
    WithinNoise,
    /// `a - b`, larger than the variation between takes.
    Real(f64),
}

/// The takes of one metric, grouped by the utterance they speak.
type Takes<'a> = BTreeMap<&'a str, Vec<f64>>;

fn collect_takes(variant: &Value, metric: impl Fn(&Value) -> Option<f64>) -> Takes<'_> {
    let mut takes = Takes::new();
    let entries = variant
        .get("scenarios")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| s.get("tts_entries").and_then(Value::as_array))
        .flatten();
    for entry in entries {
        if let (Some(text), Some(v)) = (entry.get("text").and_then(Value::as_str), metric(entry)) {
            takes.entry(text).or_default().push(v);
        }
    }
    takes
}

fn mean(vals: &[f64]) -> f64 {
    vals.iter().sum::<f64>() / vals.len() as f64
}

/// Variance between takes of the same utterance, pooled over utterances.
/// `None` when fewer than [`MIN_REPEATS`] takes are repeats.
fn take_variance(takes: &Takes<'_>) -> Option<f64> {
    let repeats: usize = takes.values().map(|v| v.len() - 1).sum();
    if repeats < MIN_REPEATS {
        return None;
    }
    let squares: f64 = takes
        .values()
        .map(|v| {
            let m = mean(v);
            v.iter().map(|x| (x - m).powi(2)).sum::<f64>()
        })
        .sum();
    Some(squares / repeats as f64)
}

/// Compare the mean of `a` and `b` over the utterances both have takes of. A
/// gap under `min_gap`, or under `min_share` of the larger mean, is no gap.
fn compare(mut a: Takes<'_>, mut b: Takes<'_>, min_gap: f64, min_share: f64) -> Gap {
    a.retain(|text, _| b.contains_key(text));
    b.retain(|text, _| a.contains_key(text));
    if a.is_empty() {
        return Gap::Missing;
    }
    let (Some(var_a), Some(var_b)) = (take_variance(&a), take_variance(&b)) else {
        return Gap::Unmeasured;
    };
    let utterances = a.len() as f64;
    let overall = |t: &Takes<'_>| t.values().map(|v| mean(v)).sum::<f64>() / utterances;
    let inverse_counts = |t: &Takes<'_>| t.values().map(|v| 1.0 / v.len() as f64).sum::<f64>();
    let standard_error =
        (var_a * inverse_counts(&a) + var_b * inverse_counts(&b)).sqrt() / utterances;
    let (mean_a, mean_b) = (overall(&a), overall(&b));
    let gap = mean_a - mean_b;
    let min_gap = min_gap.max(min_share * mean_a.max(mean_b));
    if gap.abs() < min_gap || gap.abs() <= NOISE_MULTIPLIER * standard_error {
        Gap::WithinNoise
    } else {
        Gap::Real(gap)
    }
}

/// A warm take's `field`; the cold first take times the model load as well.
fn warm_ms(entry: &Value, field: &str) -> Option<f64> {
    if entry.get("cold_start").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    entry.get(field).and_then(Value::as_f64)
}

/// Compare latency, on the audible figure when both variants have one and on
/// the raw figure otherwise, and name the figure used.
fn compare_latency(a: &Value, b: &Value) -> (Gap, &'static str) {
    let by = |field: &'static str| {
        compare(
            collect_takes(a, |e| warm_ms(e, field)),
            collect_takes(b, |e| warm_ms(e, field)),
            MIN_LATENCY_GAP_MS,
            MIN_LATENCY_GAP_SHARE,
        )
    };
    match by("audible_ttfb_ms") {
        Gap::Missing => (by("ttfb_ms"), "TTFB"),
        gap => (gap, "audible TTFB"),
    }
}

fn variant_name<'a>(variant: &'a Value, fallback: &'a str) -> &'a str {
    variant
        .get("variant_name")
        .and_then(Value::as_str)
        .unwrap_or(fallback)
}

fn single_model_line(variant: &Value) -> String {
    let name = variant_name(variant, "Variant A");
    let summary = variant.get("summary").unwrap_or(&Value::Null);
    let number = |key: &str| summary.get(key).and_then(Value::as_f64);
    let mut metrics: Vec<String> = Vec::new();
    if let Some(wer) = number("avg_wer") {
        metrics.push(format!("Avg WER {:.1}%", wer * 100.0));
    }
    if let Some(ms) = number("p50_tts_audible_ttfb_ms") {
        metrics.push(format!("P50 audible TTFB {ms:.0} ms"));
    } else if let Some(ms) = number("p50_tts_ttfb_ms") {
        metrics.push(format!("P50 TTFB {ms:.0} ms"));
    }
    if let Some(rtf) = number("avg_tts_rtf") {
        metrics.push(format!("Avg RTF {rtf:.3}"));
    }
    if metrics.is_empty() {
        format!("{name}: Benchmark complete")
    } else {
        format!("{name}: {}", metrics.join(", "))
    }
}

/// One line that says which variant won and by how much, or why none did.
pub(crate) fn compute_winner_line(results: &Value) -> String {
    let Some(variants) = results.get("variant_results").and_then(Value::as_array) else {
        return "Benchmark complete".into();
    };
    if variants.iter().any(|v| {
        v.pointer("/summary/scenarios_failed")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
    }) {
        return "Benchmark failed — see error details above".into();
    }
    let (a, b) = match variants.as_slice() {
        [] => return "Benchmark complete".into(),
        [a] => return single_model_line(a),
        [a, b, ..] => (a, b),
    };
    let (name_a, name_b) = (variant_name(a, "Variant A"), variant_name(b, "Variant B"));
    let lower = |gap: f64| if gap > 0.0 { name_b } else { name_a };

    let wer_of = |e: &Value| e.get("wer").and_then(Value::as_f64);
    let wer = compare(
        collect_takes(a, wer_of),
        collect_takes(b, wer_of),
        MIN_WER_GAP,
        0.0,
    );
    if let Gap::Real(gap) = wer {
        return format!(
            "Winner: {} ({:.1} pp lower WER)",
            lower(gap),
            gap.abs() * 100.0
        );
    }
    let (latency, figure) = compare_latency(a, b);
    match (wer, latency) {
        (Gap::Unmeasured, _) | (Gap::Missing, Gap::Unmeasured) => {
            "No winner declared: too few repeated takes to tell a real gap from run-to-run \
             variation (use --reps 3 or more)"
                .into()
        }
        (Gap::Missing, Gap::Real(gap)) => format!(
            "Winner: {} ({:.0} ms lower average {figure}; WER was not scored)",
            lower(gap),
            gap.abs()
        ),
        (_, Gap::Real(gap)) => format!(
            "Winner: {} ({:.0} ms lower average {figure}; no clear WER difference)",
            lower(gap),
            gap.abs()
        ),
        (Gap::Missing, Gap::Missing) => {
            format!("No shared metrics to compare {name_a} and {name_b}")
        }
        _ => format!(
            "No clear winner between {name_a} and {name_b}: the gaps are negligible or within \
             run-to-run variation"
        ),
    }
}

/// Takes the results hold for the variant with the fewest, or `None` when no
/// variant has per-utterance results (its session failed outright).
fn fewest_takes(results: &Value) -> Option<usize> {
    results
        .get("variant_results")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|v| {
            v.pointer("/scenarios/0/tts_entries")
                .and_then(Value::as_array)
        })
        .map(Vec::len)
        .min()
}

/// A warning when the orchestrator ran fewer takes than were asked for, as one
/// built before voice tests honoured repetitions does.
pub(crate) fn missing_takes_warning(results: &Value, expected: usize) -> Option<String> {
    let got = fewest_takes(results).filter(|got| *got < expected)?;
    Some(format!(
        "  [warn] The orchestrator returned {got} of {expected} takes. It is probably an older \
         build that ignores --reps; update it, or point --orchestrator-url at a free port to \
         start a current one."
    ))
}

#[cfg(test)]
#[path = "tests/bench_ab_verdict.rs"]
mod tests;
