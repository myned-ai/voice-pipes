/**
 * Head-to-head comparison summary banner for multi-variant benchmarks.
 *
 * Renders an overall verdict ("Which one is better") plus a compact
 * per-metric table with exact deltas and per-metric winner pills.
 * Returns `null` for single-variant experiments.
 */

import { Trophy, Minus, Scale } from 'lucide-react';
import type { VariantResults } from './types';
import {
  computeSummaryComparison,
  type MetricFormat,
} from './ttsCompareHelpers';

interface Props {
  variantResults: VariantResults[];
  isDark: boolean;
}

function fmtValue(v: number | null, format: MetricFormat): string {
  if (v == null) return '—';
  switch (format) {
    case 'ms':
      return v < 1000 ? `${Math.round(v)} ms` : `${(v / 1000).toFixed(2)} s`;
    case 'pct':
    case 'passRate':
      return `${(v * 100).toFixed(1)}%`;
    case 'rtf':
      return v.toFixed(2);
  }
}

function fmtDelta(
  delta: number | null,
  format: MetricFormat,
  lowerIsBetter: boolean,
  tieEpsilon: number,
): { text: string; tone: 'better' | 'worse' | 'neutral' } {
  if (delta == null) return { text: '—', tone: 'neutral' };
  const abs = Math.abs(delta);
  const sign = delta > 0 ? '+' : '';
  const isNeutral = abs <= tieEpsilon;
  const improved = lowerIsBetter ? delta < 0 : delta > 0;
  const tone = isNeutral ? 'neutral' : improved ? 'better' : 'worse';

  switch (format) {
    case 'ms':
      return { text: `${sign}${Math.round(delta)} ms`, tone };
    case 'pct':
    case 'passRate':
      return { text: `${sign}${(delta * 100).toFixed(1)} pp`, tone };
    case 'rtf':
      return { text: `${sign}${delta.toFixed(2)}`, tone };
  }
}

export default function ComparisonSummaryBanner({ variantResults, isDark }: Props) {
  if (variantResults.length < 2) return null;

  const { rows, verdict } = computeSummaryComparison(variantResults);
  if (rows.length === 0) return null;

  const isTwoVariant = variantResults.length === 2;

  return (
    <div
      data-testid="comparison-summary-banner"
      className={`rounded-xl border mb-6 overflow-hidden ${
        isDark ? 'bg-slate-800/90 border-slate-700' : 'bg-white border-gray-200'
      }`}
    >
      {/* Overall verdict header */}
      <div
        className={`px-5 py-4 flex flex-wrap items-center justify-between gap-3 border-b ${
          verdict.winnerVariantId
            ? isDark
              ? 'bg-emerald-500/10 border-emerald-500/25'
              : 'bg-emerald-50 border-emerald-200'
            : isDark
              ? 'bg-slate-800 border-slate-700'
              : 'bg-gray-50 border-gray-200'
        }`}
      >
        <div className="flex items-center gap-3">
          <div
            className={`w-9 h-9 rounded-lg flex items-center justify-center shrink-0 ${
              verdict.winnerVariantId
                ? 'bg-emerald-500/20 text-emerald-400'
                : isDark
                  ? 'bg-slate-700 text-slate-300'
                  : 'bg-gray-200 text-gray-600'
            }`}
          >
            {verdict.winnerVariantId ? <Trophy size={18} /> : <Scale size={18} />}
          </div>
          <div>
            <div
              className={`text-sm font-bold ${
                isDark ? 'text-white' : 'text-gray-900'
              }`}
              data-testid="comparison-overall-verdict"
            >
              {verdict.winnerVariantName
                ? `${verdict.winnerVariantName} wins overall`
                : 'Overall tie across measured metrics'}
            </div>
            <div
              className={`text-xs mt-0.5 ${
                isDark ? 'text-slate-300' : 'text-gray-600'
              }`}
            >
              {verdict.reason}
            </div>
          </div>
        </div>

        {/* Per-variant win count pills */}
        <div className="flex flex-wrap items-center gap-2 text-xs">
          {variantResults.map((vr, idx) => {
            const isOverall = vr.variant_id === verdict.winnerVariantId;
            return (
              <span
                key={vr.variant_id}
                className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full font-medium border ${
                  isOverall
                    ? isDark
                      ? 'bg-emerald-500/20 border-emerald-500/40 text-emerald-300'
                      : 'bg-emerald-100 border-emerald-300 text-emerald-800'
                    : isDark
                      ? 'bg-slate-700/60 border-slate-600 text-slate-300'
                      : 'bg-gray-100 border-gray-200 text-gray-700'
                }`}
              >
                {isOverall && <Trophy size={11} />}
                <span>{vr.variant_name}:</span>
                <span className="font-mono font-bold">{verdict.metricWins[idx]}</span>
              </span>
            );
          })}
        </div>
      </div>

      {/* Head-to-head metric table */}
      <div className="overflow-x-auto">
        <table className="w-full text-xs border-collapse">
          <thead>
            <tr
              className={`text-left border-b ${
                isDark
                  ? 'text-slate-400 border-slate-700 bg-slate-900/40'
                  : 'text-gray-500 border-gray-200 bg-gray-50/70'
              }`}
            >
              <th className="py-2.5 px-4 font-medium">Metric</th>
              {variantResults.map((vr) => (
                <th key={vr.variant_id} className="py-2.5 px-4 font-medium">
                  {vr.variant_name}
                </th>
              ))}
              {isTwoVariant && (
                <th className="py-2.5 px-4 font-medium">
                  Delta ({variantResults[1].variant_name} vs {variantResults[0].variant_name})
                </th>
              )}
              <th className="py-2.5 px-4 font-medium">Better</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((row) => {
              const deltaInfo = fmtDelta(
                row.delta,
                row.format,
                row.lowerIsBetter,
                row.tieEpsilon,
              );
              const winnerName =
                row.winnerIdx != null
                  ? variantResults[row.winnerIdx].variant_name
                  : null;
              return (
                <tr
                  key={row.key}
                  className={`border-b last:border-b-0 ${
                    isDark ? 'border-slate-700/60' : 'border-gray-100'
                  }`}
                >
                  <td
                    className={`py-2.5 px-4 font-medium ${
                      isDark ? 'text-slate-200' : 'text-gray-800'
                    }`}
                  >
                    {row.label}
                  </td>
                  {row.values.map((val, idx) => {
                    const isWinner = row.winnerIdx === idx;
                    return (
                      <td
                        key={variantResults[idx].variant_id}
                        className={`py-2.5 px-4 font-mono ${
                          isWinner
                            ? 'text-emerald-400 font-semibold'
                            : isDark
                              ? 'text-slate-300'
                              : 'text-gray-700'
                        }`}
                      >
                        {fmtValue(val, row.format)}
                      </td>
                    );
                  })}
                  {isTwoVariant && (
                    <td
                      className={`py-2.5 px-4 font-mono font-medium ${
                        deltaInfo.tone === 'better'
                          ? 'text-emerald-400'
                          : deltaInfo.tone === 'worse'
                            ? 'text-amber-400'
                            : isDark
                              ? 'text-slate-400'
                              : 'text-gray-500'
                      }`}
                    >
                      {deltaInfo.text}
                    </td>
                  )}
                  <td className="py-2.5 px-4">
                    {winnerName ? (
                      <span
                        className={`inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[11px] font-medium ${
                          isDark
                            ? 'bg-emerald-500/15 text-emerald-300'
                            : 'bg-emerald-50 text-emerald-700'
                        }`}
                      >
                        <Trophy size={10} />
                        {winnerName}
                      </span>
                    ) : (
                      <span
                        className={`inline-flex items-center gap-1 text-[11px] ${
                          isDark ? 'text-slate-500' : 'text-gray-400'
                        }`}
                      >
                        <Minus size={10} />
                        Tie
                      </span>
                    )}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}
