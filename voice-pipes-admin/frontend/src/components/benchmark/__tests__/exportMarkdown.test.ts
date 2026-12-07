import { describe, expect, it } from 'vitest';
import { buildExperimentLlmReport } from '../exportMarkdown';
import type { Experiment, ExperimentResults } from '../types';

const EXP: Experiment = {
  id: 'exp-1',
  name: 'Pocket Base vs Pocket WER-RL',
  description: 'A/B TTS test',
  created_at: '2026-12-07T00:00:00Z',
  status: 'complete',
  test_suite_id: 'suite-1',
  repetitions: 1,
  variants: [
    { id: 'a', name: 'Pocket Base', config_path: 'a.toml', config_hash: 'h1', tags: ['a'] },
    { id: 'b', name: 'Pocket WER-RL', config_path: 'b.toml', config_hash: 'h2', tags: ['b'] },
  ],
};

const RESULTS: ExperimentResults = {
  experiment_id: 'exp-1',
  completed_at: '2026-12-07T00:01:00Z',
  variant_results: [
    {
      variant_id: 'a',
      variant_name: 'Pocket Base',
      summary: {
        scenarios_run: 1,
        scenarios_passed: 1,
        scenarios_failed: 0,
        avg_e2e_latency_ms: null,
        p50_e2e_latency_ms: null,
        p90_e2e_latency_ms: null,
        p99_e2e_latency_ms: null,
        avg_ttft_ms: null,
        avg_ttfb_ms: 139,
        avg_tts_ttfb_ms: 139,
        p50_tts_ttfb_ms: 132,
        avg_tts_leading_silence_ms: 72,
        avg_tts_audible_ttfb_ms: 211,
        avg_tts_rtf: 0.402,
        avg_wer: 0.205,
        avg_human_adjusted_wer: 0.05,
        human_reviewed_count: 2,
        tts_failure_rate: 0,
      },
      scenarios: [
        {
          scenario_id: 'tts-corpus',
          scenario_name: 'Hard Numerics',
          session_ids: [],
          status: 'passed',
          latency_samples: [139],
          metrics: {
            e2e_latency_ms: null,
            ttft_ms: null,
            ttfb_ms: 139,
            stt_text: null,
            response_text: null,
            audio_duration_s: 3.2,
          },
          tts_entries: [
            {
              entry_id: 'mixed-flight-01',
              text: 'Flight UA-882 at 9:30 AM.',
              bucket: 'medium',
              class: 'mixed',
              ttfb_ms: 139,
              leading_silence_ms: 72,
              rtf: 0.402,
              transcript: 'Flight UA882 at 9:30 a.m.',
              wer: 0.2,
              cer: 0.03,
              human_verdict: 'pass',
              human_note: 'Spoken accurately',
              judge_scores: {
                whisper: { wer: 0.2, cer: 0.03, transcript: 'Flight UA882 at 9:30 a.m.' },
                'parakeet-tdt': { wer: 0.1, cer: 0.02, transcript: 'Flight UA 882 at 9:30 AM.' },
              },
            },
          ],
        },
      ],
    },
  ],
};

describe('buildExperimentLlmReport', () => {
  it('includes summary metrics, per-utterance transcripts, per-judge scores, and human review', () => {
    const md = buildExperimentLlmReport(EXP, RESULTS);
    expect(md).toContain('# Voice Pipes Benchmark Diagnostic Report: Pocket Base vs Pocket WER-RL');
    expect(md).toContain('parakeet-tdt, whisper');
    expect(md).toContain('5.0% (2 rev)');
    expect(md).toContain('### `mixed-flight-01` (medium · mixed)');
    expect(md).toContain('**Reference:** Flight UA-882 at 9:30 AM.');
    expect(md).toContain('human=pass ("Spoken accurately")');
    expect(md).toContain('Judge `whisper` (WER 20.0%, CER 3.0%): Flight UA882 at 9:30 a.m.');
    expect(md).toContain('Judge `parakeet-tdt` (WER 10.0%, CER 2.0%): Flight UA 882 at 9:30 AM.');
    expect(md).toContain('## Analysis Request');
  });
});
