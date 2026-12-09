/**
 * Self-contained standalone HTML benchmark report exporter.
 *
 * Generates a single `.html` file containing the experiment summary table,
 * per-entry TTS comparison (with transcripts & per-judge WER), and optionally
 * base64-embedded `<audio controls>` WAV clips so anyone can open the report
 * offline or publish it on GitHub Pages with zero backend required.
 */

import type { Experiment, ExperimentResults, TtsEntryResult } from './types';

export interface EmbeddedAudioMap {
  /** Keyed by `${variantId}::${scenarioId}::${entryId}` -> `data:audio/wav;base64,...` */
  [key: string]: string;
}

export function audioKey(variantId: string, scenarioId: string, entryId: string): string {
  return `${variantId}::${scenarioId}::${entryId}`;
}

export function escapeHtml(raw: string): string {
  return raw
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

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

function arrayBufferToBase64(buf: ArrayBuffer): string {
  const bytes = new Uint8Array(buf);
  let binary = '';
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

/**
 * Fetch available TTS WAVs from the orchestrator/BFF audio endpoint and encode
 * them as `data:audio/wav;base64,...` URLs for embedding in the HTML report.
 */
export async function fetchEmbeddedAudio(
  apiBase: string,
  experimentId: string,
  results: ExperimentResults,
  onProgress?: (done: number, total: number) => void,
  maxClips = 40,
): Promise<EmbeddedAudioMap> {
  const jobs: { key: string; url: string }[] = [];
  for (const vr of results.variant_results ?? []) {
    for (const sc of vr.scenarios ?? []) {
      for (const e of sc.tts_entries ?? []) {
        if (!e.audio_available) continue;
        if (jobs.length >= maxClips) break;
        const url = `${apiBase}/api/v1/benchmark/experiments/${encodeURIComponent(
          experimentId,
        )}/variants/${encodeURIComponent(vr.variant_id)}/scenarios/${encodeURIComponent(
          sc.scenario_id,
        )}/entries/${encodeURIComponent(e.entry_id)}/audio`;
        jobs.push({ key: audioKey(vr.variant_id, sc.scenario_id, e.entry_id), url });
      }
    }
  }

  const embedded: EmbeddedAudioMap = {};
  let done = 0;
  onProgress?.(0, jobs.length);
  for (const job of jobs) {
    try {
      const res = await fetch(job.url, { credentials: 'include' });
      if (res.ok) {
        const buf = await res.arrayBuffer();
        embedded[job.key] = `data:audio/wav;base64,${arrayBufferToBase64(buf)}`;
      }
    } catch {
      // Skip unreachable clips gracefully; report still exports cleanly.
    }
    done += 1;
    onProgress?.(done, jobs.length);
  }
  return embedded;
}

function renderEntryRows(
  results: ExperimentResults,
  embeddedAudio: EmbeddedAudioMap,
): string {
  const variants = results.variant_results ?? [];
  const firstSc = variants[0]?.scenarios?.find((s) => (s.tts_entries?.length ?? 0) > 0);
  if (!firstSc?.tts_entries?.length) return '';

  const scId = firstSc.scenario_id;
  const entryIds = firstSc.tts_entries.map((e) => e.entry_id);
  const byVariant: Map<string, Map<string, TtsEntryResult>> = new Map();
  for (const vr of variants) {
    const sc = vr.scenarios.find((s) => s.scenario_id === scId);
    const map = new Map<string, TtsEntryResult>();
    for (const e of sc?.tts_entries ?? []) {
      map.set(e.entry_id, e);
    }
    byVariant.set(vr.variant_id, map);
  }

  const headerCols = variants
    .map((v) => `<th>${escapeHtml(v.variant_name)}</th>`)
    .join('');

  const rows = entryIds
    .map((eid) => {
      const refEntry = byVariant.get(variants[0].variant_id)?.get(eid);
      const refText = refEntry?.text ?? '';
      const chips = refEntry
        ? `<span class="chip">${escapeHtml(refEntry.bucket)}</span> <span class="chip">${escapeHtml(refEntry.class)}</span>`
        : '';

      const cells = variants
        .map((v) => {
          const e = byVariant.get(v.variant_id)?.get(eid);
          if (!e) return '<td>—</td>';
          const src = embeddedAudio[audioKey(v.variant_id, scId, eid)];
          const audioHtml = src
            ? `<audio controls preload="none" src="${src}"></audio>`
            : '';
          const judgeLines = e.judge_scores
            ? Object.entries(e.judge_scores)
                .map(
                  ([j, s]) =>
                    `<div class="judge"><strong>${escapeHtml(j)}:</strong> WER ${fmtPct(s.wer)} · CER ${fmtPct(s.cer)} — <em>${escapeHtml(s.transcript)}</em></div>`,
                )
                .join('')
            : e.transcript
              ? `<div class="judge"><em>${escapeHtml(e.transcript)}</em></div>`
              : '';
          const verdictBadge =
            e.human_verdict === 'pass'
              ? ' · <strong class="good">Human: OK</strong>'
              : e.human_verdict === 'fail'
                ? ' · <strong class="bad">Human: Fail</strong>'
                : '';
          return `<td>
            <div class="metrics">TTFB <strong>${fmtMs(e.ttfb_ms)}</strong> · RTF <strong>${fmtRtf(e.rtf)}</strong> · WER <strong class="${(e.wer ?? 0) > 0.25 ? 'bad' : 'good'}">${fmtPct(e.wer)}</strong>${verdictBadge}</div>
            ${audioHtml}
            ${judgeLines}
          </td>`;
        })
        .join('');

      return `<tr>
        <td><div class="mono">${escapeHtml(eid)}</div><div class="chips">${chips}</div><div class="ref">${escapeHtml(refText)}</div></td>
        ${cells}
      </tr>`;
    })
    .join('\n');

  return `
    <h2>Per-Entry Comparison</h2>
    <table>
      <thead><tr><th>Utterance</th>${headerCols}</tr></thead>
      <tbody>${rows}</tbody>
    </table>`;
}

export function buildStandaloneHtmlReport(
  experiment: Experiment,
  results: ExperimentResults,
  embeddedAudio: EmbeddedAudioMap = {},
): string {
  const variants = results.variant_results ?? [];
  const hasTts = variants.some(
    (v) => v.summary.avg_tts_ttfb_ms != null || v.summary.avg_tts_rtf != null,
  );

  const summaryTable = hasTts
    ? `<table>
        <thead><tr><th>Variant</th><th>Avg TTFB</th><th>Cold Synth</th><th>Warm Synth</th><th>Avg RTF</th><th>Avg WER</th><th>Fail%</th></tr></thead>
        <tbody>
          ${variants
            .map((v) => {
              const s = v.summary;
              return `<tr>
                <td><strong>${escapeHtml(v.variant_name)}</strong></td>
                <td class="mono">${fmtMs(s.avg_tts_ttfb_ms)}</td>
                <td class="mono">${fmtMs(s.cold_tts_synthesis_ms)}</td>
                <td class="mono">${fmtMs(s.warm_tts_synthesis_ms)}</td>
                <td class="mono">${fmtRtf(s.avg_tts_rtf)}</td>
                <td class="mono">${fmtPct(s.avg_wer)}</td>
                <td class="mono">${fmtPct(s.tts_failure_rate)}</td>
              </tr>`;
            })
            .join('\n')}
        </tbody>
      </table>`
    : `<table>
        <thead><tr><th>Variant</th><th>P50 E2E</th><th>P90 E2E</th><th>Avg WER</th><th>Pass Rate</th></tr></thead>
        <tbody>
          ${variants
            .map((v) => {
              const s = v.summary;
              const pass = s.scenarios_run > 0 ? s.scenarios_passed / s.scenarios_run : null;
              return `<tr>
                <td><strong>${escapeHtml(v.variant_name)}</strong></td>
                <td class="mono">${fmtMs(s.p50_e2e_latency_ms)}</td>
                <td class="mono">${fmtMs(s.p90_e2e_latency_ms)}</td>
                <td class="mono">${fmtPct(s.avg_wer)}</td>
                <td class="mono">${fmtPct(pass)}</td>
              </tr>`;
            })
            .join('\n')}
        </tbody>
      </table>`;

  const entriesSection = renderEntryRows(results, embeddedAudio);
  const clipCount = Object.keys(embeddedAudio).length;

  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>${escapeHtml(experiment.name)} — Voice Pipes Benchmark Report</title>
<style>
  :root { color-scheme: dark; }
  body { margin: 0; padding: 32px 24px; font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif; background: #0b1120; color: #e2e8f0; line-height: 1.5; }
  .wrap { max-width: 1200px; margin: 0 auto; }
  h1 { margin: 0 0 6px; font-size: 26px; color: #f8fafc; }
  h2 { margin: 32px 0 12px; font-size: 18px; color: #cbd5e1; }
  .meta { font-size: 13px; color: #94a3b8; margin-bottom: 24px; }
  .desc { font-size: 14px; color: #cbd5e1; margin: 0 0 10px; }
  table { width: 100%; border-collapse: collapse; background: #111827; border: 1px solid #1e293b; border-radius: 10px; overflow: hidden; font-size: 13px; }
  th, td { padding: 10px 12px; border-bottom: 1px solid #1e293b; text-align: left; vertical-align: top; }
  th { background: #1e293b; color: #94a3b8; font-weight: 600; font-size: 12px; text-transform: uppercase; letter-spacing: 0.04em; }
  .mono { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; }
  .chip { display: inline-block; padding: 1px 6px; border-radius: 4px; background: #1e293b; color: #94a3b8; font-size: 11px; margin-top: 4px; }
  .ref { margin-top: 6px; color: #f1f5f9; max-width: 340px; }
  .metrics { font-size: 12px; color: #cbd5e1; margin-bottom: 6px; }
  .good { color: #34d399; }
  .bad { color: #f87171; }
  .judge { font-size: 11px; color: #94a3b8; margin-top: 4px; max-width: 360px; }
  audio { width: 220px; height: 28px; display: block; margin: 4px 0; }
  footer { margin-top: 36px; padding-top: 16px; border-top: 1px solid #1e293b; font-size: 12px; color: #64748b; }
  a { color: #818cf8; text-decoration: none; }
</style>
</head>
<body>
<div class="wrap">
  <h1>${escapeHtml(experiment.name)}</h1>
  ${experiment.description ? `<p class="desc">${escapeHtml(experiment.description)}</p>` : ''}
  <div class="meta">
    ${experiment.variants.length} variants · ${experiment.repetitions} repetitions · Status: ${escapeHtml(experiment.status)} · Exported ${escapeHtml(new Date().toISOString().slice(0, 10))}${clipCount > 0 ? ` · ${clipCount} embedded WAV clips` : ''}
  </div>
  <h2>Summary</h2>
  ${summaryTable}
  ${entriesSection}
  <footer>
    Measured with <a href="https://github.com/myned-ai/voice-pipes">Voice Pipes</a> — standalone offline HTML report.
  </footer>
</div>
</body>
</html>`;
}
