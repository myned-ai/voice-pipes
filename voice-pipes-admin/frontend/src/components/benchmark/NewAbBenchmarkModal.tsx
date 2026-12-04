/**
 * Quick 1-screen A/B TTS Benchmark Wizard modal.
 *
 * Lets operators pick 2+ active workers from the live fleet, choose a curated
 * TTS corpus preset (or paste custom utterances), configure repetitions, and
 * launch an A/B experiment in one click — jumping straight into the live SSE
 * progress view.
 */

import { useState } from 'react';
import axios from 'axios';
import { Loader2, Play, Sparkles, X } from 'lucide-react';
import { API_BASE } from '../../config/api';
import { unwrap, useBenchmarkScorers } from '../../pages/benchmarks/useBenchmarkApi';
import type { TtsContentClass, TtsLengthBucket } from './types';

export interface WizardWorkerInfo {
  id: string;
  status?: string;
  pipeline_name?: string | null;
  pipeline_config_hash?: string | null;
  tags?: string[];
}

interface PresetEntry {
  id: string;
  text: string;
  bucket: TtsLengthBucket;
  class: TtsContentClass;
}

const CORPUS_PRESETS: Record<string, { label: string; description: string; entries: PresetEntry[] }> = {
  plain: {
    label: 'Plain Conversational (4)',
    description: 'Clean baseline utterances across short, medium, and long lengths.',
    entries: [
      { id: 'plain-short-01', text: 'Hello there, how can I help you today?', bucket: 'short', class: 'plain' },
      { id: 'plain-short-02', text: 'Sure, give me just a moment to check that.', bucket: 'short', class: 'plain' },
      { id: 'plain-medium-01', text: 'I checked the latest weather forecast for the weekend, and it looks like mild temperatures, light winds, and a small chance of rain on Saturday afternoon.', bucket: 'medium', class: 'plain' },
      { id: 'plain-long-01', text: 'Voice technology has come a long way over the past decade. What used to require expensive cloud infrastructure can now run entirely on a laptop, with latency low enough to feel like a natural conversation. Done well, the user forgets that they are talking to a machine at all.', bucket: 'long', class: 'plain' },
    ],
  },
  hard_numerics: {
    label: 'Hard Numerics & IBANs (6)',
    description: 'Numbers, phone numbers, currencies, SEPA IBANs, and routing/PIN codes.',
    entries: [
      { id: 'num-order-01', text: 'Your order number is 4 8 2 1 9 7.', bucket: 'short', class: 'numerics' },
      { id: 'num-phone-01', text: 'You can reach our support desk at +1 415 890 2743 between 8:30 AM and 6:00 PM.', bucket: 'medium', class: 'numerics' },
      { id: 'num-currency-01', text: 'Your account ending in 7421 was charged $129.95 on April 30th, 2026; the new monthly rate is $14.99, a 12.5% discount.', bucket: 'medium', class: 'numerics' },
      { id: 'num-iban-01', text: 'Please confirm the destination IBAN: DE89 3704 0044 0532 0130 00.', bucket: 'short', class: 'numerics' },
      { id: 'num-routing-01', text: 'The routing number is 021000021 and the verification PIN is 904812.', bucket: 'short', class: 'numerics' },
      { id: 'mixed-flight-01', text: 'I booked the 9:30 AM flight UA-882 from SFO to JFK on June 12th. Confirmation code: A4K-7H2. Total cost was $478.20.', bucket: 'medium', class: 'mixed' },
    ],
  },
  full_stress: {
    label: 'Full Mixed Stress Test (10)',
    description: 'Plain control + hard numerics + SKUs + multilingual names + punctuation.',
    entries: [
      { id: 'plain-short-01', text: 'Hello there, how can I help you today?', bucket: 'short', class: 'plain' },
      { id: 'plain-medium-01', text: 'I checked the latest weather forecast for the weekend, and it looks like mild temperatures and light winds.', bucket: 'medium', class: 'plain' },
      { id: 'num-order-01', text: 'Your order number is 4 8 2 1 9 7.', bucket: 'short', class: 'numerics' },
      { id: 'num-currency-01', text: 'Your account ending in 7421 was charged $129.95 on April 30th, 2026; the new monthly rate is $14.99, a 12.5% discount.', bucket: 'medium', class: 'numerics' },
      { id: 'num-iban-01', text: 'Please confirm the destination IBAN: DE89 3704 0044 0532 0130 00.', bucket: 'short', class: 'numerics' },
      { id: 'num-routing-01', text: 'The routing number is 021000021 and the verification PIN is 904812.', bucket: 'short', class: 'numerics' },
      { id: 'mixed-flight-01', text: 'I booked the 9:30 AM flight UA-882 from SFO to JFK on June 12th. Confirmation code: A4K-7H2.', bucket: 'medium', class: 'mixed' },
      { id: 'mixed-names-01', text: 'Dr. Wojciech Zielinski and Sofia Lindqvist are scheduled to meet Jean-Luc Moreau in Zurich at 2:15 PM.', bucket: 'medium', class: 'mixed' },
      { id: 'mixed-acronyms-01', text: 'The voice pipeline runs over gRPC or WebSockets alongside ONNX VAD and SQLite telemetry on CPU.', bucket: 'medium', class: 'mixed' },
      { id: 'punct-short-01', text: "Wait — really? That's... interesting!", bucket: 'short', class: 'punctuation' },
    ],
  },
};

interface Props {
  workers: WizardWorkerInfo[];
  isDark: boolean;
  onClose: () => void;
  onLaunched: (experimentId: string) => void;
}

export default function NewAbBenchmarkModal({ workers, isDark, onClose, onLaunched }: Props) {
  const activeWorkers = workers.filter((w) => !w.status || w.status === 'active');
  const scorers = useBenchmarkScorers();

  const [selectedWorkerIds, setSelectedWorkerIds] = useState<string[]>(() =>
    activeWorkers.slice(0, 2).map((w) => w.id),
  );
  const [name, setName] = useState(() => `tts-ab-${new Date().toISOString().slice(0, 10)}`);
  const [presetKey, setPresetKey] = useState<string>('hard_numerics');
  const [customLines, setCustomLines] = useState('');
  const [repetitions, setRepetitions] = useState(3);
  const [launching, setLaunching] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const toggleWorker = (id: string) => {
    setSelectedWorkerIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    );
  };

  const resolveEntries = (): PresetEntry[] => {
    if (presetKey !== 'custom') {
      return CORPUS_PRESETS[presetKey]?.entries ?? [];
    }
    return customLines
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean)
      .map((text, idx) => ({
        id: `custom-${String(idx + 1).padStart(2, '0')}`,
        text,
        bucket: text.split(/\s+/).length <= 10 ? 'short' : text.split(/\s+/).length <= 45 ? 'medium' : 'long',
        class: 'mixed',
      }));
  };

  const handleLaunch = async () => {
    const entries = resolveEntries();
    if (selectedWorkerIds.length === 0) {
      setError('Select at least 1 active worker (2+ for A/B comparison).');
      return;
    }
    if (entries.length === 0) {
      setError('Provide at least 1 utterance in the corpus.');
      return;
    }
    setLaunching(true);
    setError(null);
    try {
      const suiteRes = await axios.post(`${API_BASE}/api/v1/benchmark/suites`, {
        name: `${name.trim() || 'tts-ab'}-suite`,
        description: `Quick A/B TTS corpus (${presetKey})`,
        scenarios: [
          {
            id: 'tts-corpus',
            name: 'TTS A/B Corpus',
            input: { type: 'tts_only_corpus', entries },
          },
        ],
      });
      const suite = unwrap<{ id: string }>(suiteRes.data);

      const variants = selectedWorkerIds.map((wid) => {
        const w = activeWorkers.find((x) => x.id === wid);
        return {
          id: wid,
          name: w?.pipeline_name || wid,
          config_path: '',
          config_hash: w?.pipeline_config_hash || '',
          tags: w?.tags && w.tags.length > 0 ? w.tags : [],
        };
      });

      const expRes = await axios.post(`${API_BASE}/api/v1/benchmark/experiments`, {
        name: name.trim() || 'tts-ab',
        description: `Quick A/B TTS benchmark (${entries.length} utterances × ${repetitions} reps)`,
        test_suite_id: suite.id,
        repetitions,
        variants,
      });
      const exp = unwrap<{ id: string }>(expRes.data);

      await axios.post(`${API_BASE}/api/v1/benchmark/experiments/${encodeURIComponent(exp.id)}/run`);
      onLaunched(exp.id);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      setLaunching(false);
    }
  };

  const panelCls = isDark
    ? 'bg-slate-900 border-slate-700 text-slate-100'
    : 'bg-white border-gray-200 text-gray-900';
  const inputCls = isDark
    ? 'bg-slate-800 border-slate-700 text-slate-100'
    : 'bg-white border-gray-300 text-gray-900';

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Quick A/B TTS Benchmark"
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4"
    >
      <div className={`w-full max-w-xl rounded-xl border shadow-2xl p-6 max-h-[90vh] overflow-y-auto ${panelCls}`}>
        <div className="flex items-center justify-between mb-4">
          <div className="flex items-center gap-2">
            <Sparkles size={18} className="text-indigo-400" />
            <h2 className="text-lg font-semibold">Quick A/B TTS Benchmark</h2>
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label="Close"
            className="p-1 rounded hover:bg-slate-700/40"
          >
            <X size={16} />
          </button>
        </div>

        {/* Step 1: Experiment Name & Repetitions */}
        <div className="grid grid-cols-3 gap-3 mb-4">
          <div className="col-span-2">
            <label className="block text-xs font-medium mb-1 opacity-80">Experiment Name</label>
            <input
              type="text"
              value={name}
              onChange={(e) => setName(e.target.value)}
              className={`w-full px-3 py-1.5 rounded-lg border text-sm ${inputCls}`}
            />
          </div>
          <div>
            <label className="block text-xs font-medium mb-1 opacity-80">Repetitions</label>
            <input
              type="number"
              min={1}
              max={10}
              value={repetitions}
              onChange={(e) => setRepetitions(Math.max(1, Math.min(10, Number(e.target.value) || 1)))}
              className={`w-full px-3 py-1.5 rounded-lg border text-sm ${inputCls}`}
            />
          </div>
        </div>

        {/* Step 2: Workers */}
        <div className="mb-4">
          <label className="block text-xs font-medium mb-1.5 opacity-80">
            Select Active Workers ({selectedWorkerIds.length} selected)
          </label>
          {activeWorkers.length === 0 ? (
            <p className="text-xs text-amber-400">
              No active workers registered. Start at least one worker before launching.
            </p>
          ) : (
            <div className="space-y-1.5">
              {activeWorkers.map((w) => {
                const checked = selectedWorkerIds.includes(w.id);
                return (
                  <label
                    key={w.id}
                    className={`flex items-center justify-between gap-2 px-3 py-2 rounded-lg border cursor-pointer text-xs ${
                      checked
                        ? 'border-indigo-500 bg-indigo-500/10'
                        : isDark
                          ? 'border-slate-700 bg-slate-800/50'
                          : 'border-gray-200 bg-gray-50'
                    }`}
                  >
                    <div className="flex items-center gap-2">
                      <input
                        type="checkbox"
                        checked={checked}
                        onChange={() => toggleWorker(w.id)}
                      />
                      <span className="font-medium">{w.pipeline_name || w.id}</span>
                      <span className="font-mono opacity-60">({w.id})</span>
                    </div>
                    {w.tags && w.tags.length > 0 && (
                      <span className="font-mono text-[11px] opacity-60">{w.tags.join(', ')}</span>
                    )}
                  </label>
                );
              })}
            </div>
          )}
        </div>

        {/* Step 3: Corpus */}
        <div className="mb-4">
          <label className="block text-xs font-medium mb-1.5 opacity-80">TTS Corpus</label>
          <select
            aria-label="TTS Corpus"
            value={presetKey}
            onChange={(e) => setPresetKey(e.target.value)}
            className={`w-full px-3 py-1.5 rounded-lg border text-sm mb-1.5 ${inputCls}`}
          >
            {Object.entries(CORPUS_PRESETS).map(([k, p]) => (
              <option key={k} value={k}>
                {p.label}
              </option>
            ))}
            <option value="custom">Custom utterances (one per line)</option>
          </select>
          {presetKey !== 'custom' ? (
            <p className="text-xs opacity-70">{CORPUS_PRESETS[presetKey]?.description}</p>
          ) : (
            <textarea
              rows={4}
              placeholder="Enter one utterance per line…"
              value={customLines}
              onChange={(e) => setCustomLines(e.target.value)}
              className={`w-full px-3 py-2 rounded-lg border text-xs font-mono ${inputCls}`}
            />
          )}
        </div>

        {/* Scorer info */}
        <div className="mb-4 text-xs opacity-75">
          {scorers.length > 0 ? (
            <span>
              Round-trip WER/CER judges enabled: <strong className="font-mono">{scorers.join(', ')}</strong>
            </span>
          ) : (
            <span>
              No round-trip WER judge configured on orchestrator (pass{' '}
              <code className="font-mono">--tts-scorer-config</code> to enable WER/CER).
            </span>
          )}
        </div>

        {error && <p className="text-xs text-red-400 mb-3">{error}</p>}

        <div className="flex justify-end gap-2">
          <button
            type="button"
            onClick={onClose}
            className={`px-4 py-2 rounded-lg text-xs font-medium border ${
              isDark ? 'border-slate-700 hover:bg-slate-800' : 'border-gray-300 hover:bg-gray-50'
            }`}
          >
            Cancel
          </button>
          <button
            type="button"
            onClick={handleLaunch}
            disabled={launching || selectedWorkerIds.length === 0}
            className="inline-flex items-center gap-1.5 px-4 py-2 rounded-lg text-xs font-medium bg-indigo-500 hover:bg-indigo-600 text-white disabled:opacity-50"
          >
            {launching ? <Loader2 size={13} className="animate-spin" /> : <Play size={13} />}
            {launching ? 'Launching…' : 'Create & Run'}
          </button>
        </div>
      </div>
    </div>
  );
}
