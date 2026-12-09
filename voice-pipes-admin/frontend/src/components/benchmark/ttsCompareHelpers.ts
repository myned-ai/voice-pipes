/**
 * Pure comparison helpers for multi-variant benchmarks.
 *
 * Lives in its own file so component files only export React components
 * (required by the project's react-refresh lint rule).
 */

import type { TtsEntryResult, VariantResults, VariantSummary } from './types';

export interface CompareVariantSlice {
  variantId: string;
  variantName: string;
  entries: TtsEntryResult[];
}

export function buildCompareVariants(
  variantResults: VariantResults[],
  scenarioId: string,
): CompareVariantSlice[] {
  return variantResults
    .map((vr) => {
      const sc = vr.scenarios.find((s) => s.scenario_id === scenarioId);
      return {
        variantId: vr.variant_id,
        variantName: vr.variant_name,
        entries: sc?.tts_entries ?? [],
      };
    })
    .filter((v) => v.entries.length > 0);
}

export type MetricFormat = 'ms' | 'pct' | 'rtf' | 'passRate';

export interface ComparisonMetricRow {
  key: string;
  label: string;
  format: MetricFormat;
  /** True if smaller numbers are better (WER, latency, RTF, failures). */
  lowerIsBetter: boolean;
  /** Minimum absolute difference required to declare a winner instead of a tie. */
  tieEpsilon: number;
  values: (number | null)[];
  /** Index into `variantResults` of the winning variant, or null if tie / insufficient data. */
  winnerIdx: number | null;
  /** Delta of variant[1] - variant[0] when comparing 2 variants (null otherwise). */
  delta: number | null;
}

export interface OverallVerdict {
  winnerVariantId: string | null;
  winnerVariantName: string | null;
  reason: string;
  metricWins: number[];
}

function getSummaryMetric(s: VariantSummary, key: string): number | null {
  switch (key) {
    case 'avg_wer':
      return s.avg_wer ?? null;
    case 'avg_human_adjusted_wer':
      return s.avg_human_adjusted_wer ?? null;
    case 'p50_e2e_latency_ms':
      return s.p50_e2e_latency_ms ?? null;
    case 'p95_e2e_latency_ms':
      return s.p95_e2e_latency_ms ?? null;
    case 'p50_tts_audible_ttfb_ms':
      return s.p50_tts_audible_ttfb_ms ?? null;
    case 'p50_tts_ttfb_ms':
      return s.p50_tts_ttfb_ms ?? null;
    case 'p95_tts_ttfb_ms':
      return s.p95_tts_ttfb_ms ?? null;
    case 'avg_tts_rtf':
      return s.avg_tts_rtf ?? null;
    case 'tts_failure_rate':
      return s.tts_failure_rate ?? null;
    case 'pass_rate':
      return s.scenarios_run > 0 ? s.scenarios_passed / s.scenarios_run : null;
    default:
      return null;
  }
}

interface MetricSpec {
  key: string;
  label: string;
  format: MetricFormat;
  lowerIsBetter: boolean;
  tieEpsilon: number;
  /** Higher weight breaks ties in overall verdict (e.g., WER for TTS-only). */
  priority: number;
}

const METRIC_SPECS: MetricSpec[] = [
  { key: 'avg_human_adjusted_wer', label: 'Human-Adjusted WER', format: 'pct', lowerIsBetter: true, tieEpsilon: 0.002, priority: 4 },
  { key: 'avg_wer', label: 'WER (Accuracy)', format: 'pct', lowerIsBetter: true, tieEpsilon: 0.002, priority: 3 },
  { key: 'p50_e2e_latency_ms', label: 'P50 E2E Latency', format: 'ms', lowerIsBetter: true, tieEpsilon: 5, priority: 3 },
  { key: 'p95_e2e_latency_ms', label: 'P95 E2E Latency', format: 'ms', lowerIsBetter: true, tieEpsilon: 10, priority: 2 },
  { key: 'p50_tts_audible_ttfb_ms', label: 'P50 Audible TTFB', format: 'ms', lowerIsBetter: true, tieEpsilon: 5, priority: 2 },
  { key: 'p50_tts_ttfb_ms', label: 'P50 TTS TTFB', format: 'ms', lowerIsBetter: true, tieEpsilon: 5, priority: 2 },
  { key: 'p95_tts_ttfb_ms', label: 'P95 TTS TTFB', format: 'ms', lowerIsBetter: true, tieEpsilon: 10, priority: 1 },
  { key: 'avg_tts_rtf', label: 'Avg RTF', format: 'rtf', lowerIsBetter: true, tieEpsilon: 0.01, priority: 1 },
  { key: 'tts_failure_rate', label: 'TTS Failures', format: 'pct', lowerIsBetter: true, tieEpsilon: 0.001, priority: 2 },
  { key: 'pass_rate', label: 'Scenario Pass Rate', format: 'passRate', lowerIsBetter: false, tieEpsilon: 0.001, priority: 2 },
];

export function computeSummaryComparison(variantResults: VariantResults[]): {
  rows: ComparisonMetricRow[];
  verdict: OverallVerdict;
} {
  const rows: ComparisonMetricRow[] = [];
  const metricWins = variantResults.map(() => 0);
  const weightedScore = variantResults.map(() => 0);

  for (const spec of METRIC_SPECS) {
    const values = variantResults.map((vr) => getSummaryMetric(vr.summary, spec.key));
    const present = values
      .map((v, idx) => ({ v, idx }))
      .filter((x): x is { v: number; idx: number } => x.v != null);

    // Need at least 2 variants with this metric to compare.
    if (present.length < 2) continue;

    // Skip `pass_rate` when all variants are 100% and we already have richer metrics.
    if (spec.key === 'pass_rate' && present.every((x) => x.v === 1) && rows.length > 0) {
      continue;
    }

    // Find best and second-best to determine if there is a clear winner beyond tieEpsilon.
    const sorted = [...present].sort((a, b) =>
      spec.lowerIsBetter ? a.v - b.v : b.v - a.v,
    );
    const best = sorted[0];
    const second = sorted[1];
    const diff = Math.abs(best.v - second.v);
    const winnerIdx = diff > spec.tieEpsilon ? best.idx : null;

    if (winnerIdx != null) {
      metricWins[winnerIdx] += 1;
      weightedScore[winnerIdx] += spec.priority;
    }

    const delta =
      variantResults.length === 2 && values[0] != null && values[1] != null
        ? values[1] - values[0]
        : null;

    rows.push({
      key: spec.key,
      label: spec.label,
      format: spec.format,
      lowerIsBetter: spec.lowerIsBetter,
      tieEpsilon: spec.tieEpsilon,
      values,
      winnerIdx,
      delta,
    });
  }

  // Pick overall winner by weighted score, breaking ties by raw metric wins.
  let bestIdx: number | null = null;
  let bestWeight = 0;
  let tie = false;
  for (let i = 0; i < variantResults.length; i++) {
    const w = weightedScore[i];
    if (w > bestWeight) {
      bestWeight = w;
      bestIdx = i;
      tie = false;
    } else if (w > 0 && w === bestWeight) {
      if (bestIdx != null && metricWins[i] > metricWins[bestIdx]) {
        bestIdx = i;
        tie = false;
      } else if (bestIdx != null && metricWins[i] === metricWins[bestIdx]) {
        tie = true;
      }
    }
  }

  if (bestIdx == null || tie) {
    return {
      rows,
      verdict: {
        winnerVariantId: null,
        winnerVariantName: null,
        reason: rows.length === 0 ? 'Not enough shared metrics to compare' : 'Close tie across measured metrics',
        metricWins,
      },
    };
  }

  const winner = variantResults[bestIdx];
  const wonLabels = rows
    .filter((r) => r.winnerIdx === bestIdx)
    .map((r) => r.label);

  return {
    rows,
    verdict: {
      winnerVariantId: winner.variant_id,
      winnerVariantName: winner.variant_name,
      reason: `Leads on ${wonLabels.join(', ')} (${metricWins[bestIdx]}/${rows.length} metrics)`,
      metricWins,
    },
  };
}

/**
 * Determine the winning variant for a single TTS utterance across variants.
 *
 * Priority:
 *  1. Failure vs success (non-error beats error)
 *  2. Human verdict if present (`pass` beats `fail`)
 *  3. Lower WER (when difference > 0.1 pp)
 *  4. Lower audible TTFB (or raw TTFB) when difference >= 15 ms
 */
export interface EntryWinnerResult {
  winnerVariantId: string | null;
  winnerVariantName: string | null;
  basis: 'pass' | 'human' | 'wer' | 'latency' | 'tie';
  detail: string;
}

export function effectiveEntryWer(
  entry: TtsEntryResult,
  selectedJudge: string,
): number | null {
  if (selectedJudge === '__consensus__') {
    return entry.wer ?? null;
  }
  const j = entry.judge_scores?.[selectedJudge];
  return j ? j.wer : (entry.wer ?? null);
}

export function determineEntryWinner(
  variants: { variantId: string; variantName: string; entry: TtsEntryResult | undefined }[],
  selectedJudge: string,
): EntryWinnerResult {
  const present = variants.filter(
    (v): v is { variantId: string; variantName: string; entry: TtsEntryResult } =>
      v.entry != null,
  );
  if (present.length < 2) {
    return { winnerVariantId: null, winnerVariantName: null, basis: 'tie', detail: '—' };
  }

  // 1. Non-error beats error.
  const ok = present.filter((v) => v.entry.error == null);
  if (ok.length === 1 && ok.length < present.length) {
    return {
      winnerVariantId: ok[0].variantId,
      winnerVariantName: ok[0].variantName,
      basis: 'pass',
      detail: 'succeeded',
    };
  }
  if (ok.length === 0) {
    return { winnerVariantId: null, winnerVariantName: null, basis: 'tie', detail: 'all failed' };
  }

  // 2. Human verdict if any variant was explicitly passed/failed.
  const humanPassed = ok.filter((v) => v.entry.human_verdict === 'pass');
  const humanFailed = ok.filter((v) => v.entry.human_verdict === 'fail');
  if (humanPassed.length === 1 && humanFailed.length > 0) {
    return {
      winnerVariantId: humanPassed[0].variantId,
      winnerVariantName: humanPassed[0].variantName,
      basis: 'human',
      detail: 'human review',
    };
  }

  // 3. Lower WER.
  const withWer = ok
    .map((v) => ({ ...v, wer: effectiveEntryWer(v.entry, selectedJudge) }))
    .filter((v): v is typeof v & { wer: number } => v.wer != null);

  if (withWer.length >= 2) {
    const sorted = [...withWer].sort((a, b) => a.wer - b.wer);
    const diff = sorted[1].wer - sorted[0].wer;
    if (diff > 0.001) {
      return {
        winnerVariantId: sorted[0].variantId,
        winnerVariantName: sorted[0].variantName,
        basis: 'wer',
        detail: `-${(diff * 100).toFixed(1)} pp WER`,
      };
    }
  }

  // 4. Faster audible TTFB (or raw TTFB) when difference >= 15 ms.
  const withLat = ok
    .map((v) => ({
      ...v,
      lat: v.entry.audible_ttfb_ms ?? v.entry.ttfb_ms ?? null,
    }))
    .filter((v): v is typeof v & { lat: number } => v.lat != null);

  if (withLat.length >= 2) {
    const sorted = [...withLat].sort((a, b) => a.lat - b.lat);
    const diff = sorted[1].lat - sorted[0].lat;
    if (diff >= 15) {
      return {
        winnerVariantId: sorted[0].variantId,
        winnerVariantName: sorted[0].variantName,
        basis: 'latency',
        detail: `-${Math.round(diff)} ms`,
      };
    }
  }

  return { winnerVariantId: null, winnerVariantName: null, basis: 'tie', detail: 'Tie' };
}
