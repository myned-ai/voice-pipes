import { describe, expect, it } from 'vitest';
import { audioKey, buildStandaloneHtmlReport, escapeHtml } from '../exportHtml';
import type { Experiment, ExperimentResults } from '../types';

const exp: Experiment = {
  id: 'exp-html-1',
  name: 'Base <vs> WER-RL',
  description: 'CPU A/B "hard text" test',
  test_suite_id: 'suite-1',
  variants: [
    { id: 'v1', name: 'Base', config_path: 'a.toml', config_hash: 'h1', tags: [] },
    { id: 'v2', name: 'WER-RL', config_path: 'b.toml', config_hash: 'h2', tags: [] },
  ],
  repetitions: 3,
  status: 'complete',
  created_at: '2026-12-04T00:00:00Z',
};

describe('exportHtml', () => {
  it('escapes HTML special characters safely', () => {
    expect(escapeHtml('<script>"a" & \'b\'</script>')).toBe(
      '&lt;script&gt;&quot;a&quot; &amp; &#39;b&#39;&lt;/script&gt;',
    );
  });

  it('builds a standalone HTML report with summary, per-entry judges, and embedded WAV audio', () => {
    const results: ExperimentResults = {
      experiment_id: 'exp-html-1',
      completed_at: '2026-12-04T01:00:00Z',
      variant_results: [
        {
          variant_id: 'v1',
          variant_name: 'Base',
          scenarios: [
            {
              scenario_id: 'sc1',
              scenario_name: 'Corpus',
              session_ids: [],
              status: 'passed',
              metrics: {
                e2e_latency_ms: null,
                ttft_ms: null,
                ttfb_ms: null,
                stt_text: null,
                response_text: null,
                audio_duration_s: null,
              },
              latency_samples: [],
              tts_entries: [
                {
                  entry_id: 'num-01',
                  text: 'Charge $14.99',
                  bucket: 'short',
                  class: 'numerics',
                  ttfb_ms: 320,
                  rtf: 0.51,
                  wer: 0.2,
                  audio_available: true,
                  judge_scores: {
                    'parakeet-tdt': { wer: 0.2, cer: 0.1, transcript: 'Charge fourteen' },
                  },
                },
              ],
            },
          ],
          summary: {
            scenarios_run: 1,
            scenarios_passed: 1,
            scenarios_failed: 0,
            avg_e2e_latency_ms: null,
            p50_e2e_latency_ms: null,
            p90_e2e_latency_ms: null,
            p99_e2e_latency_ms: null,
            avg_ttft_ms: null,
            avg_ttfb_ms: null,
            avg_tts_ttfb_ms: 320,
            cold_tts_synthesis_ms: 1200,
            warm_tts_synthesis_ms: 5000,
            avg_tts_rtf: 0.51,
            avg_wer: 0.2,
            tts_failure_rate: 0,
          },
        },
      ],
    };

    const embedded = {
      [audioKey('v1', 'sc1', 'num-01')]: 'data:audio/wav;base64,UklGRg==',
    };
    const html = buildStandaloneHtmlReport(exp, results, embedded);

    expect(html).toContain('<!DOCTYPE html>');
    expect(html).toContain('Base &lt;vs&gt; WER-RL');
    expect(html).toContain('CPU A/B &quot;hard text&quot; test');
    expect(html).toContain('1 embedded WAV clips');
    expect(html).toContain('<audio controls preload="none" src="data:audio/wav;base64,UklGRg=="></audio>');
    expect(html).toContain('parakeet-tdt:');
    expect(html).toContain('Measured with <a href="https://github.com/myned-ai/voice-pipes">Voice Pipes</a>');
  });
});
