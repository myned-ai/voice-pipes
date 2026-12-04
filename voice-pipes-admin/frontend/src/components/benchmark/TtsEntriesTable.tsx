/**
 * Per-entry table for `tts_only_corpus` scenarios.
 *
 * Each row shows the input text, bucket/class chips, latency + RTF
 * measurements, cold/warm flag, the round-trip transcript with WER,
 * and an inline audio player that streams the worker-host WAV via the
 * orchestrator's audio endpoint.
 */

import { useMemo, useState } from 'react';
import axios from 'axios';
import { AlertTriangle, Play, Snowflake, Flame, ThumbsUp, ThumbsDown } from 'lucide-react';
import { API_BASE } from '../../config/api';
import type { TtsEntryResult } from './types';
import { diffWords } from './wordDiff';

interface Props {
  experimentId: string;
  variantId: string;
  scenarioId: string;
  entries: TtsEntryResult[];
  isDark: boolean;
}

function fmtMs(ms: number | null | undefined): string {
  if (ms == null) return '—';
  if (ms < 1000) return `${Math.round(ms)} ms`;
  return `${(ms / 1000).toFixed(2)} s`;
}

function fmtRtf(rtf: number | null | undefined): string {
  if (rtf == null) return '—';
  return rtf.toFixed(2);
}

function fmtPct(rate: number | null | undefined): string {
  if (rate == null) return '—';
  return `${(rate * 100).toFixed(1)}%`;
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

export default function TtsEntriesTable({
  experimentId,
  variantId,
  scenarioId,
  entries,
  isDark,
}: Props) {
  const [activeAudio, setActiveAudio] = useState<string | null>(null);
  const [selectedJudge, setSelectedJudge] = useState<string>('__consensus__');
  const [verdictOverrides, setVerdictOverrides] = useState<Record<string, 'pass' | 'fail' | null>>({});

  const setReview = async (entryId: string, nextVerdict: 'pass' | 'fail' | null) => {
    setVerdictOverrides((prev) => ({ ...prev, [entryId]: nextVerdict }));
    try {
      await axios.patch(
        `${API_BASE}/api/v1/benchmark/experiments/${encodeURIComponent(
          experimentId,
        )}/variants/${encodeURIComponent(variantId)}/scenarios/${encodeURIComponent(
          scenarioId,
        )}/entries/${encodeURIComponent(entryId)}/review`,
        { verdict: nextVerdict },
      );
    } catch {
      // Revert optimistic update on failure.
      setVerdictOverrides((prev) => {
        const copy = { ...prev };
        delete copy[entryId];
        return copy;
      });
    }
  };

  const judgeNames = useMemo(() => {
    const set = new Set<string>();
    for (const e of entries) {
      if (e.judge_scores) {
        for (const name of Object.keys(e.judge_scores)) {
          set.add(name);
        }
      }
    }
    return [...set].sort();
  }, [entries]);

  if (!entries.length) return null;

  const activeJudge =
    selectedJudge !== '__consensus__' && judgeNames.includes(selectedJudge)
      ? selectedJudge
      : '__consensus__';

  const hasWer = entries.some(
    (e) => e.wer != null || (e.judge_scores && Object.keys(e.judge_scores).length > 0),
  );
  // Workers that predate the speech stats report neither field.
  const hasSpeech = entries.some((e) => e.speech_ratio != null || e.silent);
  const hasLeadingSilence = entries.some((e) => e.leading_silence_ms != null);
  const hasAudibleTtfb = entries.some((e) => e.audible_ttfb_ms != null);

  return (
    <div data-testid="tts-entries-table" className="overflow-x-auto">
      {judgeNames.length > 0 && (
        <div className="flex items-center justify-end gap-2 mb-2 text-xs">
          <span className={isDark ? 'text-slate-400' : 'text-gray-500'}>ASR Judge:</span>
          <select
            aria-label="ASR Judge"
            value={activeJudge}
            onChange={(ev) => setSelectedJudge(ev.target.value)}
            className={`px-2 py-1 rounded border text-xs ${
              isDark
                ? 'bg-slate-800 border-slate-700 text-slate-200'
                : 'bg-white border-gray-300 text-gray-800'
            }`}
          >
            <option value="__consensus__">
              {judgeNames.length > 1 ? `Consensus (${judgeNames.length} judges)` : `Default (${judgeNames[0]})`}
            </option>
            {judgeNames.map((name) => (
              <option key={name} value={name}>
                {name}
              </option>
            ))}
          </select>
        </div>
      )}
      <table
        className={`w-full text-xs border-collapse ${
          isDark ? 'text-slate-300' : 'text-gray-700'
        }`}
      >
        <thead>
          <tr
            className={`text-left ${
              isDark ? 'text-slate-400 border-slate-700' : 'text-gray-500 border-gray-200'
            } border-b`}
          >
            <Th>Entry</Th>
            <Th>Text</Th>
            <Th align="right">TTFB</Th>
            {hasLeadingSilence && <Th align="right">Lead sil</Th>}
            {hasAudibleTtfb && <Th align="right">Audible</Th>}
            <Th align="right">Synth</Th>
            <Th align="right">RTF</Th>
            <Th align="center">Cold</Th>
            {hasSpeech && <Th align="right">Speech</Th>}
            {hasWer && <Th align="right">WER</Th>}
            <Th>Status</Th>
            <Th align="center">Review</Th>
            <Th align="center">Audio</Th>
          </tr>
        </thead>
        <tbody>
          {entries.map((e) => {
            const failed = e.error != null;
            const rowKey = e.entry_id;
            const judgeScore =
              activeJudge !== '__consensus__' ? e.judge_scores?.[activeJudge] : undefined;
            const activeWer = judgeScore != null ? judgeScore.wer : e.wer;
            const activeTranscript =
              judgeScore != null ? judgeScore.transcript : e.transcript;
            const diffTokens = activeTranscript ? diffWords(e.text, activeTranscript) : null;
            return (
              <tr
                key={rowKey}
                className={`align-top border-b ${
                  isDark ? 'border-slate-800' : 'border-gray-100'
                }`}
              >
                <Td>
                  <div className="font-mono">{e.entry_id}</div>
                  <div className="flex gap-1 mt-1">
                    <Chip label={e.bucket} isDark={isDark} />
                    <Chip label={e.class} isDark={isDark} />
                  </div>
                </Td>
                <Td>
                  <div className="max-w-md whitespace-normal break-words">{e.text}</div>
                  {activeTranscript && (
                    <details className="mt-1 text-[11px] max-w-md whitespace-normal break-words">
                      <summary
                        className={`cursor-pointer ${
                          isDark ? 'text-slate-500' : 'text-gray-400'
                        }`}
                      >
                        transcript{activeJudge !== '__consensus__' ? ` (${activeJudge})` : judgeNames.length > 1 ? ` (${judgeNames.length} judges)` : ''}
                      </summary>
                      {activeJudge === '__consensus__' && e.judge_scores && Object.keys(e.judge_scores).length > 1 ? (
                        <div className="mt-1.5 space-y-1.5">
                          {Object.entries(e.judge_scores).map(([jName, jScore]) => (
                            <div key={jName} className="leading-relaxed">
                              <span className={`font-mono text-[10px] mr-1.5 ${isDark ? 'text-slate-400' : 'text-gray-500'}`}>
                                {jName} ({fmtPct(jScore.wer)}):
                              </span>
                              <span
                                className={`inline-flex flex-wrap gap-x-1 gap-y-0.5 ${
                                  isDark ? 'text-slate-300' : 'text-gray-700'
                                }`}
                              >
                                {diffWords(e.text, jScore.transcript).map((tok, idx) => (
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
                            </div>
                          ))}
                        </div>
                      ) : (
                        <div
                          className={`mt-1 leading-relaxed whitespace-normal break-words flex flex-wrap gap-x-1 gap-y-0.5 ${
                            isDark ? 'text-slate-300' : 'text-gray-700'
                          }`}
                        >
                          {diffTokens?.map((tok, idx) => (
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
                        </div>
                      )}
                    </details>
                  )}
                </Td>
                <Td align="right" mono>
                  {fmtMs(e.ttfb_ms)}
                </Td>
                {hasLeadingSilence && (
                  <Td align="right" mono>
                    <span
                      className={
                        e.leading_silence_ms != null && e.leading_silence_ms >= 50
                          ? 'text-amber-400'
                          : undefined
                      }
                      title="Leading near-silence before audible speech onset"
                    >
                      {fmtMs(e.leading_silence_ms)}
                    </span>
                  </Td>
                )}
                {hasAudibleTtfb && (
                  <Td align="right" mono>
                    <span title="TTFB + leading silence">
                      {fmtMs(e.audible_ttfb_ms)}
                    </span>
                  </Td>
                )}
                <Td align="right" mono>
                  {fmtMs(e.synthesis_ms)}
                </Td>
                <Td align="right" mono>
                  {fmtRtf(e.rtf)}
                </Td>
                <Td align="center">
                  {e.cold_start ? (
                    <span title="Cold start">
                      <Snowflake size={12} className="inline text-sky-400" />
                    </span>
                  ) : (
                    <span title="Warm">
                      <Flame size={12} className="inline text-amber-400 opacity-60" />
                    </span>
                  )}
                </Td>
                {hasSpeech && (
                  <Td align="right" mono>
                    {e.silent ? (
                      <span
                        className="text-red-400 font-semibold"
                        title={`No speech energy in the audio (peak ${e.peak_amplitude ?? '?'})`}
                      >
                        silent
                      </span>
                    ) : e.speech_ratio != null ? (
                      <span title="Share of 100 ms windows carrying speech energy">
                        {fmtPct(e.speech_ratio)}
                      </span>
                    ) : (
                      '—'
                    )}
                  </Td>
                )}
                {hasWer && (
                  <Td align="right" mono>
                    {activeWer != null ? (
                      <span
                        className={
                          activeWer > 0.25
                            ? 'text-red-400 font-semibold'
                            : isDark
                              ? 'text-slate-200'
                              : 'text-gray-800'
                        }
                      >
                        {fmtPct(activeWer)}
                      </span>
                    ) : (
                      '—'
                    )}
                  </Td>
                )}
                <Td>
                  {failed ? (
                    <span className="inline-flex items-center gap-1 text-red-400">
                      <AlertTriangle size={11} />
                      <span className="truncate max-w-[12rem]" title={e.error ?? ''}>
                        {e.error}
                      </span>
                    </span>
                  ) : e.silent ? (
                    <span className="inline-flex items-center gap-1 text-red-400">
                      <AlertTriangle size={11} />
                      no speech
                    </span>
                  ) : (
                    <span className={isDark ? 'text-emerald-400' : 'text-emerald-600'}>ok</span>
                  )}
                </Td>
                <Td align="center">
                  {(() => {
                    const verdict =
                      Object.prototype.hasOwnProperty.call(verdictOverrides, e.entry_id)
                        ? verdictOverrides[e.entry_id]
                        : (e.human_verdict ?? null);
                    return (
                      <div className="inline-flex items-center gap-1">
                        <button
                          type="button"
                          aria-label={`Mark ${e.entry_id} as pass`}
                          aria-pressed={verdict === 'pass'}
                          title={verdict === 'pass' ? 'Clear pass verdict' : 'Mark audio as OK'}
                          onClick={() => setReview(e.entry_id, verdict === 'pass' ? null : 'pass')}
                          className={`p-1 rounded transition-colors ${
                            verdict === 'pass'
                              ? 'bg-emerald-500/20 text-emerald-400'
                              : isDark
                                ? 'text-slate-500 hover:text-emerald-400 hover:bg-slate-800'
                                : 'text-gray-400 hover:text-emerald-600 hover:bg-gray-100'
                          }`}
                        >
                          <ThumbsUp size={12} />
                        </button>
                        <button
                          type="button"
                          aria-label={`Mark ${e.entry_id} as fail`}
                          aria-pressed={verdict === 'fail'}
                          title={verdict === 'fail' ? 'Clear fail verdict' : 'Mark audio as bad'}
                          onClick={() => setReview(e.entry_id, verdict === 'fail' ? null : 'fail')}
                          className={`p-1 rounded transition-colors ${
                            verdict === 'fail'
                              ? 'bg-red-500/20 text-red-400'
                              : isDark
                                ? 'text-slate-500 hover:text-red-400 hover:bg-slate-800'
                                : 'text-gray-400 hover:text-red-600 hover:bg-gray-100'
                          }`}
                        >
                          <ThumbsDown size={12} />
                        </button>
                      </div>
                    );
                  })()}
                </Td>
                <Td align="center">
                  {e.audio_available ? (
                    activeAudio === rowKey ? (
                      <audio
                        controls
                        autoPlay
                        src={audioUrl(experimentId, variantId, scenarioId, e.entry_id)}
                        className="h-7 max-w-[12rem]"
                        data-testid={`tts-audio-${e.entry_id}`}
                      />
                    ) : (
                      <button
                        type="button"
                        onClick={() => setActiveAudio(rowKey)}
                        className={`inline-flex items-center gap-1 px-2 py-0.5 rounded text-[11px] ${
                          isDark
                            ? 'bg-indigo-500/15 text-indigo-300 hover:bg-indigo-500/25'
                            : 'bg-indigo-50 text-indigo-600 hover:bg-indigo-100'
                        }`}
                        aria-label={`Play audio for ${e.entry_id}`}
                      >
                        <Play size={10} /> Play
                      </button>
                    )
                  ) : (
                    <span className={isDark ? 'text-slate-600' : 'text-gray-300'}>—</span>
                  )}
                </Td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

function Th({
  children,
  align = 'left',
}: {
  children: React.ReactNode;
  align?: 'left' | 'right' | 'center';
}) {
  const a = align === 'right' ? 'text-right' : align === 'center' ? 'text-center' : 'text-left';
  return <th className={`py-2 px-2 font-medium ${a}`}>{children}</th>;
}

function Td({
  children,
  align = 'left',
  mono = false,
}: {
  children: React.ReactNode;
  align?: 'left' | 'right' | 'center';
  mono?: boolean;
}) {
  const a = align === 'right' ? 'text-right' : align === 'center' ? 'text-center' : 'text-left';
  return <td className={`py-2 px-2 ${a} ${mono ? 'font-mono' : ''}`}>{children}</td>;
}

function Chip({ label, isDark }: { label: string; isDark: boolean }) {
  return (
    <span
      className={`inline-block px-1.5 py-0.5 rounded text-[10px] uppercase tracking-wide ${
        isDark ? 'bg-slate-700 text-slate-300' : 'bg-gray-100 text-gray-600'
      }`}
    >
      {label}
    </span>
  );
}
