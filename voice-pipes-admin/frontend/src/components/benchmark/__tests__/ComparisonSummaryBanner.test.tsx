import { describe, expect, it } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/react';
import ComparisonSummaryBanner from '../ComparisonSummaryBanner';
import TtsCompareTable from '../TtsCompareTable';
import { computeSummaryComparison, determineEntryWinner } from '../ttsCompareHelpers';
import type { VariantResults, TtsEntryResult } from '../types';

function makeVariant(
  id: string,
  name: string,
  summary: Partial<VariantResults['summary']>,
): VariantResults {
  return {
    variant_id: id,
    variant_name: name,
    scenarios: [],
    summary: {
      scenarios_run: 1,
      scenarios_passed: 1,
      scenarios_failed: 0,
      avg_e2e_latency_ms: null,
      p50_e2e_latency_ms: null,
      p90_e2e_latency_ms: null,
      p95_e2e_latency_ms: null,
      p99_e2e_latency_ms: null,
      avg_ttft_ms: null,
      avg_ttfb_ms: null,
      avg_wer: null,
      ...summary,
    },
  };
}

function makeEntry(overrides: Partial<TtsEntryResult>): TtsEntryResult {
  return {
    entry_id: 'e1',
    text: 'Your order number is 482197.',
    bucket: 'short',
    class: 'numerics',
    ttfb_ms: 200,
    audible_ttfb_ms: 240,
    synthesis_ms: 500,
    audio_duration_ms: 1500,
    rtf: 0.33,
    cold_start: false,
    audio_available: true,
    ...overrides,
  };
}

describe('ComparisonSummaryBanner & computeSummaryComparison', () => {
  it('picks the lower-WER TTS variant as overall winner and renders deltas', () => {
    const variants = [
      makeVariant('base', 'Model Base', {
        avg_wer: 0.244,
        p50_tts_ttfb_ms: 240,
        p50_tts_audible_ttfb_ms: 260,
        avg_tts_rtf: 0.50,
        tts_failure_rate: 0,
      }),
      makeVariant('rl', 'Model WER-RL', {
        avg_wer: 0.223,
        p50_tts_ttfb_ms: 238,
        p50_tts_audible_ttfb_ms: 258,
        avg_tts_rtf: 0.48,
        tts_failure_rate: 0,
      }),
    ];

    const { verdict } = computeSummaryComparison(variants);
    expect(verdict.winnerVariantId).toBe('rl');

    render(<ComparisonSummaryBanner variantResults={variants} isDark />);
    expect(screen.getByTestId('comparison-overall-verdict').textContent).toContain(
      'Model WER-RL wins overall',
    );
    expect(screen.getByText('-2.1 pp')).toBeTruthy();
  });

  it('returns null for single-variant experiments', () => {
    const { container } = render(
      <ComparisonSummaryBanner
        variantResults={[makeVariant('only', 'Only Variant', { avg_wer: 0.1 })]}
        isDark
      />,
    );
    expect(container.firstChild).toBeNull();
  });
});

describe('TtsCompareTable & determineEntryWinner', () => {
  it('determines per-entry winner by WER and supports filtering', () => {
    const variants = [
      {
        variantId: 'a',
        variantName: 'Model A',
        entries: [
          makeEntry({
            entry_id: 'utt-1',
            text: 'Order 482197',
            wer: 0.2,
            judge_scores: {
              parakeet: {
                wer: 0.2,
                cer: 0.1,
                transcript: 'Order 482198',
                diff: [
                  { text: 'order', kind: 'same' },
                  { text: '482197', kind: 'del' },
                  { text: '482198', kind: 'ins' },
                ],
              },
            },
          }),
          makeEntry({ entry_id: 'utt-2', text: 'Hello world', wer: 0.0 }),
        ],
      },
      {
        variantId: 'b',
        variantName: 'Model B',
        entries: [
          makeEntry({
            entry_id: 'utt-1',
            text: 'Order 482197',
            wer: 0.0,
            judge_scores: {
              parakeet: {
                wer: 0.0,
                cer: 0.0,
                transcript: 'Order 482197',
                diff: [
                  { text: 'order', kind: 'same' },
                  { text: '482197', kind: 'same' },
                ],
              },
            },
          }),
          makeEntry({ entry_id: 'utt-2', text: 'Hello world', wer: 0.0 }),
        ],
      },
    ];

    const winner = determineEntryWinner(
      [
        { variantId: 'a', variantName: 'Model A', entry: variants[0].entries[0] },
        { variantId: 'b', variantName: 'Model B', entry: variants[1].entries[0] },
      ],
      '__consensus__',
    );
    expect(winner.winnerVariantId).toBe('b');
    expect(winner.basis).toBe('wer');

    render(
      <TtsCompareTable
        experimentId="exp-1"
        scenarioId="sc-1"
        variants={variants}
        isDark
      />,
    );

    expect(screen.getByText('utt-1')).toBeTruthy();
    expect(screen.getByText('utt-2')).toBeTruthy();
    expect(screen.getByText('-20.0 pp WER')).toBeTruthy();

    // Filter to Differences only -> utt-2 (tie) should disappear.
    fireEvent.click(screen.getByRole('button', { name: /Differences \(1\)/i }));
    expect(screen.getByText('utt-1')).toBeTruthy();
    expect(screen.queryByText('utt-2')).toBeNull();
  });

  it('paginates long entry lists and supports switching pages and page size', () => {
    const entriesA = Array.from({ length: 15 }, (_, i) =>
      makeEntry({ entry_id: `utt-${i + 1}`, text: `Utterance ${i + 1}`, wer: 0.0 }),
    );
    const entriesB = Array.from({ length: 15 }, (_, i) =>
      makeEntry({ entry_id: `utt-${i + 1}`, text: `Utterance ${i + 1}`, wer: 0.0 }),
    );

    render(
      <TtsCompareTable
        experimentId="exp-1"
        scenarioId="sc-1"
        variants={[
          { variantId: 'a', variantName: 'Model A', entries: entriesA },
          { variantId: 'b', variantName: 'Model B', entries: entriesB },
        ]}
        isDark
      />,
    );

    expect(screen.getByText('Showing 1–10 of 15')).toBeTruthy();
    expect(screen.getByText('utt-1')).toBeTruthy();
    expect(screen.queryByText('utt-11')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: /Next page/i }));
    expect(screen.getByText('Showing 11–15 of 15')).toBeTruthy();
    expect(screen.getByText('utt-11')).toBeTruthy();
    expect(screen.queryByText('utt-1')).toBeNull();

    fireEvent.change(screen.getByLabelText('Rows per page'), { target: { value: '0' } });
    expect(screen.getByText('Showing 1–15 of 15')).toBeTruthy();
    expect(screen.getByText('utt-1')).toBeTruthy();
    expect(screen.getByText('utt-15')).toBeTruthy();
  });
});
