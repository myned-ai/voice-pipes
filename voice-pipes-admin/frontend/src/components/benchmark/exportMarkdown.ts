/**
 * Format an experiment's results as a clean Markdown summary table suitable
 * for pasting into GitHub PRs, READMEs, or LinkedIn/blog posts.
 */

import type { Experiment, ExperimentResults } from './types';

function fmtMs(ms: number | null | undefined): string {
  if (ms == null) return '—';
  return `${Math.round(ms)} ms`;
}

function fmtRtf(rtf: number | null | undefined): string {
  if (rtf == null) return '—';
  return rtf.toFixed(3);
}

function fmtPct(rate: number | null | undefined): string {
  if (rate == null) return '—';
  return `${(rate * 100).toFixed(1)}%`;
}

export function buildExperimentMarkdown(
  experiment: Experiment,
  results: ExperimentResults,
): string {
  const lines: string[] = [];
  lines.push(`### ${experiment.name}`);
  if (experiment.description) {
    lines.push('', experiment.description);
  }
  lines.push(
    '',
    `- **Variants:** ${experiment.variants.length} · **Repetitions:** ${experiment.repetitions} · **Status:** ${experiment.status}`,
    '',
  );

  const variants = results.variant_results ?? [];
  const hasTts = variants.some(
    (v) => v.summary.avg_tts_ttfb_ms != null || v.summary.avg_tts_rtf != null,
  );

  if (hasTts) {
    lines.push('| Variant | Avg TTFB | Cold Synth | Warm Synth | Avg RTF | Avg WER | Fail% |');
    lines.push('|---|---:|---:|---:|---:|---:|---:|');
    for (const v of variants) {
      const s = v.summary;
      lines.push(
        `| ${v.variant_name} | ${fmtMs(s.avg_tts_ttfb_ms)} | ${fmtMs(s.cold_tts_synthesis_ms)} | ${fmtMs(s.warm_tts_synthesis_ms)} | ${fmtRtf(s.avg_tts_rtf)} | ${fmtPct(s.avg_wer)} | ${fmtPct(s.tts_failure_rate)} |`,
      );
    }
  } else {
    lines.push('| Variant | P50 E2E | P90 E2E | Avg WER | Pass Rate |');
    lines.push('|---|---:|---:|---:|---:|');
    for (const v of variants) {
      const s = v.summary;
      const passRate = s.scenarios_run > 0 ? s.scenarios_passed / s.scenarios_run : null;
      lines.push(
        `| ${v.variant_name} | ${fmtMs(s.p50_e2e_latency_ms)} | ${fmtMs(s.p90_e2e_latency_ms)} | ${fmtPct(s.avg_wer)} | ${fmtPct(passRate)} |`,
      );
    }
  }

  lines.push('', '*Measured with [Voice Pipes](https://github.com/myned-ai/voice-pipes).*');
  return lines.join('\n');
}
