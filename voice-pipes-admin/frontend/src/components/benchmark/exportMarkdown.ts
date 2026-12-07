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

/**
 * Format an experiment's full results — summary metrics, per-utterance
 * reference vs. hypothesis transcripts, per-judge WER/CER breakdowns, human
 * verdicts, leading silence, and any errors — into a structured Markdown
 * dossier ready to paste into an LLM for root-cause analysis.
 */
export function buildExperimentLlmReport(
  experiment: Experiment,
  results: ExperimentResults,
): string {
  const lines: string[] = [];
  const variants = results.variant_results ?? [];

  const judgeNames = new Set<string>();
  for (const vr of variants) {
    for (const sc of vr.scenarios) {
      for (const e of sc.tts_entries ?? []) {
        for (const j of Object.keys(e.judge_scores ?? {})) {
          judgeNames.add(j);
        }
      }
    }
  }
  const judges = Array.from(judgeNames).sort();

  lines.push(`# Voice Pipes Benchmark Diagnostic Report: ${experiment.name}`);
  lines.push('');
  lines.push(`- **Experiment ID:** \`${experiment.id}\``);
  if (experiment.description) {
    lines.push(`- **Description:** ${experiment.description}`);
  }
  lines.push(
    `- **Status:** ${experiment.status} · **Variants:** ${variants.length} · **Repetitions:** ${experiment.repetitions}`,
  );
  if (judges.length > 0) {
    lines.push(`- **ASR Judges:** ${judges.join(', ')}`);
  }
  lines.push('');

  const hasTts = variants.some(
    (v) =>
      v.summary.avg_tts_ttfb_ms != null ||
      v.summary.avg_tts_rtf != null ||
      v.scenarios.some((s) => (s.tts_entries?.length ?? 0) > 0),
  );

  lines.push('## Variant Summary');
  lines.push('');
  if (hasTts) {
    lines.push(
      '| Variant | Avg TTFB | P50 TTFB | Leading Silence | Audible TTFB | Cold Synth | Warm Synth | Avg RTF | Avg WER | Human-Adj WER | Fail% |',
    );
    lines.push('|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|');
    for (const v of variants) {
      const s = v.summary;
      const humanAdj =
        s.avg_human_adjusted_wer != null
          ? `${fmtPct(s.avg_human_adjusted_wer)} (${s.human_reviewed_count ?? 0} rev)`
          : '—';
      lines.push(
        `| ${v.variant_name} | ${fmtMs(s.avg_tts_ttfb_ms)} | ${fmtMs(s.p50_tts_ttfb_ms)} | ${fmtMs(s.avg_tts_leading_silence_ms)} | ${fmtMs(s.avg_tts_audible_ttfb_ms)} | ${fmtMs(s.cold_tts_synthesis_ms)} | ${fmtMs(s.warm_tts_synthesis_ms)} | ${fmtRtf(s.avg_tts_rtf)} | ${fmtPct(s.avg_wer)} | ${humanAdj} | ${fmtPct(s.tts_failure_rate)} |`,
      );
    }
  } else {
    lines.push('| Variant | P50 E2E | P90 E2E | Avg TTFT | Avg TTFB | Avg WER | Pass Rate |');
    lines.push('|---|---:|---:|---:|---:|---:|---:|');
    for (const v of variants) {
      const s = v.summary;
      const passRate = s.scenarios_run > 0 ? s.scenarios_passed / s.scenarios_run : null;
      lines.push(
        `| ${v.variant_name} | ${fmtMs(s.p50_e2e_latency_ms)} | ${fmtMs(s.p90_e2e_latency_ms)} | ${fmtMs(s.avg_ttft_ms)} | ${fmtMs(s.avg_ttfb_ms)} | ${fmtPct(s.avg_wer)} | ${fmtPct(passRate)} |`,
      );
    }
  }

  // Group TTS entries by entry_id across variants for side-by-side LLM inspection.
  const orderedIds: string[] = [];
  const entryMeta = new Map<string, { text: string; bucket: string; cls: string }>();
  const byVariant = variants.map((v) => {
    const map = new Map<string, NonNullable<typeof v.scenarios[number]['tts_entries']>[number]>();
    for (const sc of v.scenarios) {
      for (const e of sc.tts_entries ?? []) {
        if (!entryMeta.has(e.entry_id)) {
          orderedIds.push(e.entry_id);
          entryMeta.set(e.entry_id, { text: e.text, bucket: e.bucket, cls: e.class });
        }
        map.set(e.entry_id, e);
      }
    }
    return map;
  });

  if (orderedIds.length > 0) {
    lines.push('', '## Per-Utterance Breakdown');
    for (const entryId of orderedIds) {
      const meta = entryMeta.get(entryId);
      if (!meta) continue;
      lines.push('', `### \`${entryId}\` (${meta.bucket} · ${meta.cls})`);
      lines.push(`- **Reference:** ${meta.text}`);
      variants.forEach((v, idx) => {
        const e = byVariant[idx]?.get(entryId);
        if (!e) {
          lines.push(`- **${v.variant_name}:** *(no result)*`);
          return;
        }
        if (e.error) {
          lines.push(`- **${v.variant_name}:** ERROR — ${e.error}`);
          return;
        }
        const metricsParts = [
          `WER ${fmtPct(e.wer)}`,
          `CER ${fmtPct(e.cer)}`,
          `TTFB ${fmtMs(e.ttfb_ms)}`,
        ];
        if (e.leading_silence_ms != null) {
          metricsParts.push(`lead_sil ${fmtMs(e.leading_silence_ms)}`);
        }
        if (e.rtf != null) {
          metricsParts.push(`RTF ${fmtRtf(e.rtf)}`);
        }
        if (e.silent) {
          metricsParts.push('SILENT_AUDIO');
        }
        if (e.human_verdict) {
          metricsParts.push(
            `human=${e.human_verdict}${e.human_note ? ` ("${e.human_note}")` : ''}`,
          );
        }
        lines.push(`- **${v.variant_name}** (${metricsParts.join(', ')}):`);
        if (e.transcript != null) {
          lines.push(`  - Consensus transcript: ${e.transcript}`);
        }
        const js = e.judge_scores ?? {};
        const jKeys = Object.keys(js).sort();
        if (jKeys.length > 1) {
          for (const jk of jKeys) {
            const jv = js[jk];
            lines.push(
              `  - Judge \`${jk}\` (WER ${fmtPct(jv.wer)}, CER ${fmtPct(jv.cer)}): ${jv.transcript}`,
            );
          }
        }
      });
    }
  }

  // Include scenario-level errors or non-TTS scenario details.
  const errorLines: string[] = [];
  for (const v of variants) {
    for (const sc of v.scenarios) {
      if (sc.error_message || sc.status === 'error' || sc.status === 'failed') {
        errorLines.push(
          `- **${v.variant_name} / ${sc.scenario_name}** (${sc.status}): ${sc.error_message ?? 'failed expectations'}`,
        );
      }
    }
  }
  if (errorLines.length > 0) {
    lines.push('', '## Scenario Errors & Failures', '', ...errorLines);
  }

  lines.push(
    '',
    '## Analysis Request',
    'Please analyze these benchmark results: (1) compare latency, leading silence, RTF, and WER/CER across variants; (2) separate genuine TTS mispronunciations/digit drops from ASR judge or text-normalization artifacts (using per-judge transcripts and CER vs. WER); and (3) recommend concrete next steps.',
  );

  return lines.join('\n');
}
