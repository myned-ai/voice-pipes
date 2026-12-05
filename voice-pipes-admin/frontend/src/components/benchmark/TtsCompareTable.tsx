/**
 * Side-by-side TTS entry comparison.
 *
 * Pivots entries by `entry_id` across every variant that recorded
 * results for a `tts_only_corpus` scenario. Each row shows the input
 * text once, per-variant WER + latency + audio player + backend diff
 * transcript + human review verdict, and a clear per-row Winner badge.
 */

import { useMemo, useState } from 'react';
import axios from 'axios';
import {
  Play,
  Snowflake,
  AlertTriangle,
  Trophy,
  Minus,
  ThumbsUp,
  ThumbsDown,
} from 'lucide-react';
import { API_BASE } from '../../config/api';
import type { DiffToken, TtsEntryResult } from './types';
import TablePagination from './TablePagination';
import {
  determineEntryWinner,
  effectiveEntryWer,
  type CompareVariantSlice,
} from './ttsCompareHelpers';

interface Props {
  experimentId: string;
  scenarioId: string;
  /** Already filtered to the active scenario. */
  variants: CompareVariantSlice[];
  isDark: boolean;
  onReviewUpdated?: () => void;
}

function fmtMs(ms: number | null | undefined): string {
  if (ms == null) return '—';
  if (ms < 1000) return `${Math.round(ms)} ms`;
  return `${(ms / 1000).toFixed(2)} s`;
}

function fmtPct(rate: number | null | undefined): string {
  if (rate == null) return '—';
  return `${(rate * 100).toFixed(1)}%`;
}

function fmtRtf(rtf: number | null | undefined): string {
  if (rtf == null) return '—';
  return rtf.toFixed(2);
}

function audioUrl(
  experimentId: string,
  variantId: string,
  scenarioId: string,
  entryId: string,
): string {
  return `${API_BASE}/api/v1/benchmark/experiments/${encodeURIComponent(
    experimentId,
  )}/variants/${encodeURIComponent(variantId)}/scenarios/${encodeURIComponent(
    scenarioId,
  )}/entries/${encodeURIComponent(entryId)}/audio`;
}

function renderDiffOrText(
  diff: DiffToken[] | undefined,
  fallbackText: string,
  isDark: boolean,
) {
  if (!diff || diff.length === 0) {
    return (
      <span className={`italic ${isDark ? 'text-slate-400' : 'text-gray-500'}`}>
        {fallbackText}
      </span>
    );
  }
  return (
    <span
      className={`inline-flex flex-wrap gap-x-1 gap-y-0.5 ${
        isDark ? 'text-slate-300' : 'text-gray-700'
      }`}
    >
      {diff.map((tok, idx) => (
        <span
          key={idx}
          className={
            tok.kind === 'del'
              ? 'line-through text-red-400/80 break-all'
              : tok.kind === 'ins'
                ? 'bg-amber-500/20 text-amber-300 px-0.5 rounded break-all'
                : 'break-words'
          }
        >
          {tok.text}
        </span>
      ))}
    </span>
  );
}

type FilterMode = 'all' | 'diffs' | string;

export default function TtsCompareTable({
  experimentId,
  scenarioId,
  variants,
  isDark,
  onReviewUpdated,
}: Props) {
  // Active audio key per cell (`${entryId}::${variantId}`).
  const [active, setActive] = useState<Set<string>>(new Set());
  const [selectedJudge, setSelectedJudge] = useState<string>('__consensus__');
  const [filterMode, setFilterMode] = useState<FilterMode>('all');
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(10);
  // Optimistic human verdict overrides keyed by `${entryId}::${variantId}`.
  const [verdictOverrides, setVerdictOverrides] = useState<
    Record<string, 'pass' | 'fail' | null>
  >({});

  const judgeNames = useMemo(() => {
    const set = new Set<string>();
    for (const v of variants) {
      for (const e of v.entries) {
        if (e.judge_scores) {
          for (const name of Object.keys(e.judge_scores)) {
            set.add(name);
          }
        }
      }
    }
    return [...set].sort();
  }, [variants]);

  // Union of entry ids across all variants, in order of appearance.
  const { orderedIds, matrix } = useMemo(() => {
    const seen = new Set<string>();
    const ids: string[] = [];
    const mat = new Map<string, Map<string, TtsEntryResult>>();
    for (const v of variants) {
      for (const e of v.entries) {
        if (!seen.has(e.entry_id)) {
          seen.add(e.entry_id);
          ids.push(e.entry_id);
        }
        if (!mat.has(e.entry_id)) mat.set(e.entry_id, new Map());
        mat.get(e.entry_id)!.set(v.variantId, e);
      }
    }
    return { orderedIds: ids, matrix: mat };
  }, [variants]);

  const rowsWithWinners = useMemo(() => {
    return orderedIds.map((entryId) => {
      const cellEntries = variants.map((v) => {
        const raw = matrix.get(entryId)?.get(v.variantId);
        const key = `${entryId}::${v.variantId}`;
        const entry =
          raw && key in verdictOverrides
            ? { ...raw, human_verdict: verdictOverrides[key] }
            : raw;
        return {
          variantId: v.variantId,
          variantName: v.variantName,
          entry,
        };
      });
      const canonical = cellEntries.find((c) => c.entry != null)?.entry;
      const winner = determineEntryWinner(cellEntries, selectedJudge);
      return {
        entryId,
        text: canonical?.text ?? entryId,
        bucket: canonical?.bucket,
        textClass: canonical?.class,
        cells: cellEntries,
        winner,
      };
    });
  }, [orderedIds, variants, matrix, verdictOverrides, selectedJudge]);

  if (variants.length < 2 || orderedIds.length === 0) return null;

  // Win tallies across all entries.
  const winCounts = new Map<string, number>();
  for (const v of variants) winCounts.set(v.variantId, 0);
  let tieCount = 0;
  for (const r of rowsWithWinners) {
    if (r.winner.winnerVariantId) {
      winCounts.set(
        r.winner.winnerVariantId,
        (winCounts.get(r.winner.winnerVariantId) ?? 0) + 1,
      );
    } else {
      tieCount += 1;
    }
  }
  const diffCount = rowsWithWinners.length - tieCount;

  const filteredRows = rowsWithWinners.filter((r) => {
    if (filterMode === 'all') return true;
    if (filterMode === 'diffs') return r.winner.winnerVariantId != null;
    return r.winner.winnerVariantId === filterMode;
  });

  const effectiveSize = pageSize === 0 ? Math.max(1, filteredRows.length) : pageSize;
  const totalPages = Math.max(1, Math.ceil(filteredRows.length / effectiveSize));
  const safePage = Math.min(page, totalPages);
  const pagedRows =
    pageSize === 0
      ? filteredRows
      : filteredRows.slice((safePage - 1) * pageSize, safePage * pageSize);

  const selectFilter = (next: FilterMode) => {
    setFilterMode(next);
    setPage(1);
  };

  const toggleAudio = (key: string) => {
    setActive((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const setReview = async (
    variantId: string,
    entryId: string,
    nextVerdict: 'pass' | 'fail' | null,
  ) => {
    const key = `${entryId}::${variantId}`;
    setVerdictOverrides((prev) => ({ ...prev, [key]: nextVerdict }));
    try {
      await axios.patch(
        `${API_BASE}/api/v1/benchmark/experiments/${encodeURIComponent(
          experimentId,
        )}/variants/${encodeURIComponent(variantId)}/scenarios/${encodeURIComponent(
          scenarioId,
        )}/entries/${encodeURIComponent(entryId)}/review`,
        { verdict: nextVerdict },
      );
      onReviewUpdated?.();
    } catch {
      setVerdictOverrides((prev) => {
        const copy = { ...prev };
        delete copy[key];
        return copy;
      });
    }
  };

  return (
    <div data-testid="tts-compare-table" className="space-y-3">
      {/* Toolbar: Win tally, filters, judge selector */}
      <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
        <div className="flex flex-wrap items-center gap-1.5">
          <FilterPill
            active={filterMode === 'all'}
            onClick={() => selectFilter('all')}
            isDark={isDark}
          >
            All ({rowsWithWinners.length})
          </FilterPill>
          <FilterPill
            active={filterMode === 'diffs'}
            onClick={() => selectFilter('diffs')}
            isDark={isDark}
          >
            Differences ({diffCount})
          </FilterPill>
          {variants.map((v) => (
            <FilterPill
              key={v.variantId}
              active={filterMode === v.variantId}
              onClick={() => selectFilter(v.variantId)}
              isDark={isDark}
            >
              <Trophy size={10} className="inline mr-1 text-emerald-400" />
              {v.variantName} ({winCounts.get(v.variantId) ?? 0})
            </FilterPill>
          ))}
          <span
            className={`px-2 py-0.5 text-[11px] ${
              isDark ? 'text-slate-400' : 'text-gray-500'
            }`}
          >
            Ties: {tieCount}
          </span>
        </div>

        {judgeNames.length > 0 && (
          <label
            className={`inline-flex items-center gap-1.5 ${
              isDark ? 'text-slate-400' : 'text-gray-500'
            }`}
          >
            <span>ASR Judge:</span>
            <select
              aria-label="Comparison ASR Judge"
              value={selectedJudge}
              onChange={(e) => setSelectedJudge(e.target.value)}
              className={`rounded px-2 py-1 text-xs border ${
                isDark
                  ? 'bg-slate-800 border-slate-700 text-slate-200'
                  : 'bg-white border-gray-300 text-gray-800'
              }`}
            >
              <option value="__consensus__">
                Consensus ({judgeNames.length} {judgeNames.length === 1 ? 'judge' : 'judges'})
              </option>
              {judgeNames.map((name) => (
                <option key={name} value={name}>
                  {name}
                </option>
              ))}
            </select>
          </label>
        )}
      </div>

      <div className="overflow-x-auto">
        <table
          className={`w-full text-xs border-collapse ${
            isDark ? 'text-slate-300' : 'text-gray-700'
          }`}
        >
          <thead>
            <tr
              className={`text-left border-b ${
                isDark
                  ? 'text-slate-400 border-slate-700'
                  : 'text-gray-500 border-gray-200'
              }`}
            >
              <th className="py-2 px-2 font-medium w-64">Entry</th>
              {variants.map((v) => (
                <th key={v.variantId} className="py-2 px-2 font-medium">
                  {v.variantName}
                </th>
              ))}
              <th className="py-2 px-2 font-medium w-36">Better</th>
            </tr>
          </thead>
          <tbody>
            {pagedRows.map((row) => (
              <tr
                key={row.entryId}
                className={`align-top border-b ${
                  isDark ? 'border-slate-800' : 'border-gray-100'
                }`}
              >
                {/* Reference Entry */}
                <td className="py-3 px-2">
                  <div className="font-mono text-[11px] font-medium">
                    {row.entryId}
                  </div>
                  {(row.bucket || row.textClass) && (
                    <div className="flex flex-wrap gap-1 mt-1">
                      {row.bucket && (
                        <span
                          className={`px-1.5 py-0.5 rounded text-[10px] uppercase ${
                            isDark
                              ? 'bg-slate-700 text-slate-300'
                              : 'bg-gray-100 text-gray-600'
                          }`}
                        >
                          {row.bucket}
                        </span>
                      )}
                      {row.textClass && (
                        <span
                          className={`px-1.5 py-0.5 rounded text-[10px] uppercase ${
                            isDark
                              ? 'bg-slate-700 text-slate-300'
                              : 'bg-gray-100 text-gray-600'
                          }`}
                        >
                          {row.textClass}
                        </span>
                      )}
                    </div>
                  )}
                  <div className="max-w-xs whitespace-normal break-words mt-1.5">
                    {row.text}
                  </div>
                </td>

                {/* Variant cells */}
                {row.cells.map((cell) => {
                  const e = cell.entry;
                  const isRowWinner = row.winner.winnerVariantId === cell.variantId;
                  if (!e) {
                    return (
                      <td
                        key={cell.variantId}
                        className={`py-3 px-2 ${
                          isDark ? 'text-slate-600' : 'text-gray-300'
                        }`}
                      >
                        —
                      </td>
                    );
                  }
                  const failed = e.error != null;
                  const cellKey = `${row.entryId}::${cell.variantId}`;
                  const wer = effectiveEntryWer(e, selectedJudge);
                  const singleJudgeScore =
                    selectedJudge !== '__consensus__'
                      ? e.judge_scores?.[selectedJudge]
                      : undefined;
                  const judgeEntries = e.judge_scores
                    ? Object.entries(e.judge_scores)
                    : [];
                  const hasTranscript =
                    singleJudgeScore != null ||
                    judgeEntries.length > 0 ||
                    (e.transcript != null && e.transcript.length > 0);
                  const werColor =
                    wer == null
                      ? isDark
                        ? 'text-slate-400'
                        : 'text-gray-500'
                      : wer === 0
                        ? 'text-emerald-400'
                        : wer > 0.25
                          ? 'text-red-400'
                          : 'text-amber-400';

                  return (
                    <td
                      key={cell.variantId}
                      className={`py-3 px-2 ${
                        isRowWinner
                          ? isDark
                            ? 'bg-emerald-500/5'
                            : 'bg-emerald-50/60'
                          : ''
                      }`}
                    >
                      {failed ? (
                        <div className="text-red-400 inline-flex items-center gap-1">
                          <AlertTriangle size={11} />
                          <span
                            className="truncate max-w-[12rem]"
                            title={e.error ?? ''}
                          >
                            {e.error}
                          </span>
                        </div>
                      ) : (
                        <div className="space-y-1.5">
                          {/* Headline metrics */}
                          <div className="flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-[11px]">
                            {wer != null && (
                              <span
                                className={`font-semibold ${werColor}`}
                                title="Word Error Rate (lower is better)"
                              >
                                WER {fmtPct(wer)}
                              </span>
                            )}
                            <span
                              className={isDark ? 'text-slate-400' : 'text-gray-500'}
                              title={`Raw TTFB: ${fmtMs(e.ttfb_ms)} · Audible TTFB: ${fmtMs(e.audible_ttfb_ms)}`}
                            >
                              TTFB {fmtMs(e.audible_ttfb_ms ?? e.ttfb_ms)}
                            </span>
                            {e.rtf != null && (
                              <span
                                className={isDark ? 'text-slate-400' : 'text-gray-500'}
                              >
                                RTF {fmtRtf(e.rtf)}
                              </span>
                            )}
                            {e.cold_start && (
                              <span title="Cold start">
                                <Snowflake
                                  size={10}
                                  className="inline text-sky-400"
                                />
                              </span>
                            )}
                          </div>

                          {/* Audio + human review controls */}
                          <div className="flex flex-wrap items-center gap-1.5">
                            {e.audio_available ? (
                              active.has(cellKey) ? (
                                <audio
                                  controls
                                  autoPlay
                                  src={audioUrl(
                                    experimentId,
                                    cell.variantId,
                                    scenarioId,
                                    row.entryId,
                                  )}
                                  className="h-7 max-w-[12rem]"
                                  data-testid={`tts-compare-audio-${row.entryId}-${cell.variantId}`}
                                />
                              ) : (
                                <button
                                  type="button"
                                  onClick={() => toggleAudio(cellKey)}
                                  className={`inline-flex items-center gap-1 px-2 py-0.5 rounded text-[11px] ${
                                    isDark
                                      ? 'bg-indigo-500/15 text-indigo-300 hover:bg-indigo-500/25'
                                      : 'bg-indigo-50 text-indigo-600 hover:bg-indigo-100'
                                  }`}
                                  aria-label={`Play ${row.entryId} on ${cell.variantName}`}
                                >
                                  <Play size={10} /> Play
                                </button>
                              )
                            ) : null}

                            {/* Human review thumbs */}
                            <button
                              type="button"
                              onClick={() =>
                                setReview(
                                  cell.variantId,
                                  row.entryId,
                                  e.human_verdict === 'pass' ? null : 'pass',
                                )
                              }
                              title="Mark as sounding OK"
                              aria-label={`Mark ${row.entryId} on ${cell.variantName} as OK`}
                              className={`p-1 rounded transition-colors ${
                                e.human_verdict === 'pass'
                                  ? 'bg-emerald-500/20 text-emerald-400'
                                  : isDark
                                    ? 'text-slate-500 hover:text-emerald-400 hover:bg-slate-700'
                                    : 'text-gray-400 hover:text-emerald-600 hover:bg-gray-100'
                              }`}
                            >
                              <ThumbsUp size={11} />
                            </button>
                            <button
                              type="button"
                              onClick={() =>
                                setReview(
                                  cell.variantId,
                                  row.entryId,
                                  e.human_verdict === 'fail' ? null : 'fail',
                                )
                              }
                              title="Mark as sounding wrong"
                              aria-label={`Mark ${row.entryId} on ${cell.variantName} as bad`}
                              className={`p-1 rounded transition-colors ${
                                e.human_verdict === 'fail'
                                  ? 'bg-red-500/20 text-red-400'
                                  : isDark
                                    ? 'text-slate-500 hover:text-red-400 hover:bg-slate-700'
                                    : 'text-gray-400 hover:text-red-600 hover:bg-gray-100'
                              }`}
                            >
                              <ThumbsDown size={11} />
                            </button>
                          </div>

                          {/* Backend-computed diff transcript */}
                          {hasTranscript && (
                            <details
                              open={wer != null && wer > 0}
                              className="max-w-sm whitespace-normal break-words"
                            >
                              <summary
                                className={`cursor-pointer select-none text-[11px] ${
                                  isDark
                                    ? 'text-slate-400 hover:text-slate-200'
                                    : 'text-gray-500 hover:text-gray-800'
                                }`}
                              >
                                transcript
                              </summary>
                              <div className="mt-1 space-y-1 text-[11px]">
                                {singleJudgeScore ? (
                                  renderDiffOrText(
                                    singleJudgeScore.diff,
                                    singleJudgeScore.transcript,
                                    isDark,
                                  )
                                ) : judgeEntries.length > 0 ? (
                                  judgeEntries.map(([jName, jScore]) => (
                                    <div key={jName} className="leading-snug">
                                      <span
                                        className={`font-mono text-[10px] mr-1.5 ${
                                          isDark
                                            ? 'text-slate-400'
                                            : 'text-gray-500'
                                        }`}
                                      >
                                        {jName} ({fmtPct(jScore.wer)}):
                                      </span>
                                      {renderDiffOrText(
                                        jScore.diff,
                                        jScore.transcript,
                                        isDark,
                                      )}
                                    </div>
                                  ))
                                ) : (
                                  <span
                                    className={`italic ${
                                      isDark ? 'text-slate-400' : 'text-gray-500'
                                    }`}
                                  >
                                    {e.transcript}
                                  </span>
                                )}
                              </div>
                            </details>
                          )}
                        </div>
                      )}
                    </td>
                  );
                })}

                {/* Winner cell */}
                <td className="py-3 px-2">
                  {row.winner.winnerVariantName ? (
                    <div className="space-y-0.5">
                      <span
                        className={`inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[11px] font-medium ${
                          isDark
                            ? 'bg-emerald-500/15 text-emerald-300'
                            : 'bg-emerald-50 text-emerald-700'
                        }`}
                      >
                        <Trophy size={10} />
                        {row.winner.winnerVariantName}
                      </span>
                      <div
                        className={`text-[10px] font-mono ${
                          isDark ? 'text-slate-400' : 'text-gray-500'
                        }`}
                      >
                        {row.winner.detail}
                      </div>
                    </div>
                  ) : (
                    <span
                      className={`inline-flex items-center gap-1 text-[11px] ${
                        isDark ? 'text-slate-500' : 'text-gray-400'
                      }`}
                    >
                      <Minus size={10} />
                      {row.winner.detail}
                    </span>
                  )}
                </td>
              </tr>
            ))}
            {filteredRows.length === 0 && (
              <tr>
                <td
                  colSpan={variants.length + 2}
                  className={`py-6 text-center text-xs ${
                    isDark ? 'text-slate-500' : 'text-gray-400'
                  }`}
                >
                  No entries match this filter.
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
      <TablePagination
        totalItems={filteredRows.length}
        page={safePage}
        pageSize={pageSize}
        onPageChange={setPage}
        onPageSizeChange={setPageSize}
        isDark={isDark}
      />
    </div>
  );
}

function FilterPill({
  active,
  onClick,
  isDark,
  children,
}: {
  active: boolean;
  onClick: () => void;
  isDark: boolean;
  children: React.ReactNode;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={`px-2.5 py-1 rounded-full text-[11px] font-medium border transition-colors ${
        active
          ? isDark
            ? 'bg-indigo-500/20 border-indigo-400/50 text-indigo-200'
            : 'bg-indigo-50 border-indigo-300 text-indigo-700'
          : isDark
            ? 'bg-slate-800 border-slate-700 text-slate-300 hover:bg-slate-700'
            : 'bg-white border-gray-200 text-gray-600 hover:bg-gray-50'
      }`}
    >
      {children}
    </button>
  );
}
