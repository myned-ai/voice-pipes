import { describe, expect, it } from 'vitest';
import { buildExperimentMarkdown } from '../exportMarkdown';
import type { Experiment, ExperimentResults } from '../types';

const exp: Experiment = {
  id: 'exp-1',
  name: 'Pocket Base vs WER-RL',
  description: 'CPU A/B comparison',
  test_suite_id: 'suite-1',
  variants: [
    { id: 'v1', name: 'Base', config_path: 'a.toml', config_hash: 'h1', tags: [] },
    { id: 'v2', name: 'WER-RL', config_path: 'b.toml', config_hash: 'h2', tags: [] },
  ],
  repetitions: 3,
  status: 'complete',
  created_at: '2026-12-04T00:00:00Z',
};

describe('buildExperimentMarkdown', () => {
  it('formats a TTS Markdown comparison table with TTFB, RTF, and WER', () => {
    const results: ExperimentResults = {
      experiment_id: 'exp-1',
      completed_at: '2026-12-04T01:00:00Z',
      variant_results: [
        {
          variant_id: 'v1',
          variant_name: 'Base',
          scenarios: [],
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
            avg_tts_ttfb_ms: 356,
            cold_tts_synthesis_ms: 1519,
            warm_tts_synthesis_ms: 5220,
            avg_tts_rtf: 0.509,
            avg_wer: 0.444,
            tts_failure_rate: 0,
          },
        },
      ],
    };

    const md = buildExperimentMarkdown(exp, results);
    expect(md).toContain('### Pocket Base vs WER-RL');
    expect(md).toContain('| Variant | Avg TTFB | Cold Synth | Warm Synth | Avg RTF | Avg WER | Fail% |');
    expect(md).toContain('| Base | 356 ms | 1519 ms | 5220 ms | 0.509 | 44.4% | 0.0% |');
    expect(md).toContain('Measured with [Voice Pipes]');
  });
});
