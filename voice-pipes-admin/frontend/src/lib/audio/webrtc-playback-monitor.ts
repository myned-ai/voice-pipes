// WebRtcPlaybackMonitor — AEC-safe audio level meter, acoustic speech-onset
// clock, and instant barge-in mute for native WebRTC `<audio>` playback.
//
// Why this exists:
// In WebRTC mode, remote agent audio plays through a native `<audio>` element
// so Chrome/Edge engage hardware Acoustic Echo Cancellation (AEC) and the
// NetEQ jitter buffer. Tapping the same `MediaStream` with a read-only
// `MediaStreamAudioSourceNode -> AnalyserNode` (NOT connected to speakers)
// gives us:
//   1. Real-time `level` (0..1) for the Playground's Agent AudioVisualiser.
//   2. Acoustic speech-onset detection (`speechOnsetPerf`), so `heardMs`
//      automatically accounts for gateway transcode + network RTT + NetEQ
//      jitter-buffer delay — preserving exact barge-in word precision.
//   3. Instant `audioEl.muted = true` on `flush()` so any 40–80 ms of audio
//      already buffered in NetEQ is silenced immediately on barge-in.

import type { AudioPlayoutSync, InboundAudioStats } from "../transport/adapter";
import type { RtpSyncEvent } from "../transport/types";
import type { PlaybackBackend } from "./playback-backend";
import type { PlaybackSource } from "./playback-clock";

/** Wrap-safe signed 32-bit RTP timestamp delta (`a - b`, RFC 3550). */
export function signedRtpDelta(a: number, b: number): number {
  return (a - b) | 0;
}

/** One paced Opus RTP frame duration (ms) at 48 kHz (960 samples). */
const OPUS_FRAME_DURATION_MS = 20;

/** RMS threshold (0..1 float32 scale) above which remote speech is audible. */
export const SPEECH_ONSET_RMS = 0.004;
/** Polling interval (ms) for AnalyserNode RMS + onset/completion checks (~60 Hz). */
const MONITOR_POLL_MS = 16;
/** Polling interval (ms) for RTCPeerConnection inbound-rtp NetEQ drift stats. */
const STATS_POLL_MS = 500;
/** Sanity clamp (ms) on cumulative NetEQ drift correction within one utterance. */
const MAX_NETEQ_CORRECTION_MS = 1500;
/** Fallback onset delay (ms) after first `audio_meta` if AudioContext is
 *  suspended (no user gesture yet) or audio is whisper-quiet. */
const FALLBACK_ONSET_DELAY_MS = 120;
/** Trailing silence duration (ms) after EOU that confirms playback finished
 *  once near the expected utterance duration (or when duration is unknown). */
const TRAILING_SILENCE_END_MS = 250;
/** Margin (ms) before `totalExpectedMs` within which short trailing silence
 *  (`TRAILING_SILENCE_END_MS`) may confirm early completion. Prevents normal
 *  intra-sentence pauses (e.g. "Hi! [300 ms] How can I help you?") from
 *  prematurely ending an utterance when fast TTS sends EOU mid-playback. */
const NEAR_EXPECTED_END_MARGIN_MS = 250;
/** Extended continuous silence (ms) after EOU that concludes playback even if
 *  the provider significantly over-estimated `totalExpectedMs`. */
const EXTENDED_SILENCE_END_MS = 1500;
/** Grace timeout (ms) after EOU if playback never acoustically started. */
const UNSTARTED_EOU_GRACE_MS = 400;

export class WebRtcPlaybackMonitor implements PlaybackBackend, PlaybackSource {
  private ctx: AudioContext | null = null;
  private source: MediaStreamAudioSourceNode | null = null;
  private analyser: AnalyserNode | null = null;
  private timeDomainBuf: Float32Array<ArrayBuffer> | null = null;
  private audioEl: HTMLAudioElement | null = null;
  private pollTimer: number | null = null;
  private statsTimer: number | null = null;
  private statsProvider: (() => Promise<InboundAudioStats | null>) | null = null;
  private playoutSyncProvider: (() => AudioPlayoutSync | null) | null = null;

  private _level = 0;
  private _currentUtteranceId: number | null = null;
  private _armed = false;
  private _playing = false;
  private _eouReceived = false;
  private _speechOnsetPerf: number | null = null;
  private _firstMetaPerf: number | null = null;
  private _eouReceivedPerf: number | null = null;
  private _silenceSincePerf: number | null = null;
  private _totalExpectedMs = 0;
  private _fragmentDurations = new Map<number, number>();
  private _nextSyntheticFragIdx = 0;
  private _baselineStats: InboundAudioStats | null = null;
  private _neteqOffsetMs = 0;
  private _highWaterMs = 0;
  private _rtpStartTs: number | null = null;
  private _rtpEndTs: number | null = null;
  private _rtpClockRate = 48_000;
  private _rtpEndReachedPerf: number | null = null;
  private _lastPlayoutSync: AudioPlayoutSync | null = null;
  private _pendingRtpAnchors = new Map<
    number,
    { startTs?: number; endTs?: number; clockRate: number; durationMs?: number }
  >();

  onPlaybackStart: ((utteranceId: number) => void) | null = null;
  onPlaybackEnd: ((utteranceId: number) => void) | null = null;

  get level(): number {
    return this._level;
  }

  get playing(): boolean {
    return this._playing;
  }

  get currentUtteranceId(): number | null {
    return this._currentUtteranceId;
  }

  get totalExpectedDurationMs(): number {
    return this._totalExpectedMs;
  }

  get totalDurationMs(): number {
    return this._totalExpectedMs;
  }

  asPlaybackSource(): PlaybackSource {
    return this;
  }

  /** Attach the remote WebRTC `MediaStream` and its `<audio>` element.
   *  The `AnalyserNode` is read-only (never connected to `ctx.destination`),
   *  leaving audio output solely on `<audio>` for browser AEC and NetEQ. */
  attachStream(stream: MediaStream, audioEl: HTMLAudioElement | null): void {
    this.detachAnalyser();
    this.audioEl = audioEl;

    if (typeof AudioContext !== "undefined") {
      try {
        const ctx = new AudioContext();
        const source = ctx.createMediaStreamSource(stream);
        const analyser = ctx.createAnalyser();
        analyser.fftSize = 512;
        analyser.smoothingTimeConstant = 0.2;
        source.connect(analyser);
        // Deliberately NOT connecting `analyser` to `ctx.destination`.
        this.ctx = ctx;
        this.source = source;
        this.analyser = analyser;
        this.timeDomainBuf = new Float32Array(new ArrayBuffer(analyser.fftSize * 4));
        if (ctx.state === "suspended") {
          void ctx.resume().catch(() => {});
        }
      } catch {
        // Headless / test environments without Web Audio still work via wall-clock fallback.
      }
    }
    if (this.audioEl && (this._armed || this._playing)) {
      this.audioEl.muted = false;
    }

    if (this.pollTimer === null && typeof window !== "undefined") {
      this.pollTimer = window.setInterval(() => this.pollAnalyser(), MONITOR_POLL_MS);
    }
  }

  /** Optional: register a stats provider (`TransportAdapter.getInboundAudioStats`)
   *  to poll NetEQ stretch/compression counters every 500 ms during long utterances. */
  attachStatsProvider(provider: (() => Promise<InboundAudioStats | null>) | null): void {
    this.statsProvider = provider;
    if (this.statsTimer !== null && typeof window !== "undefined") {
      window.clearInterval(this.statsTimer);
      this.statsTimer = null;
    }
    if (provider && typeof window !== "undefined") {
      this.statsTimer = window.setInterval(() => {
        if (!this._playing || !this.statsProvider) return;
        void this.statsProvider().then((stats) => {
          if (stats && this._playing) {
            this.applyInboundAudioStats(stats);
          }
        }).catch(() => {});
      }, STATS_POLL_MS);
    }
  }

  /** Optional: register a synchronous playout-sync provider
   *  (`TransportAdapter.getAudioPlayoutSync`, backed by
   *  `RTCRtpReceiver.getSynchronizationSources()`) for exact ±20 ms RTP
   *  playout alignment (Tier 1 clock). */
  attachPlayoutSyncProvider(provider: (() => AudioPlayoutSync | null) | null): void {
    this.playoutSyncProvider = provider;
  }

  /** Apply an `rtp_sync` anchor emitted by the WebRTC edge gateway when the
   *  first (`start`) or final (`end`) Opus RTP frame of an utterance is paced. */
  applyRtpSync(sync: RtpSyncEvent, nowPerf: number = performance.now()): void {
    if (this._currentUtteranceId !== sync.utteranceId) {
      const existing = this._pendingRtpAnchors.get(sync.utteranceId) ?? {
        clockRate: sync.clockRate,
      };
      existing.clockRate = sync.clockRate;
      if (sync.phase === "start") {
        existing.startTs = sync.rtpTimestamp >>> 0;
      } else {
        existing.endTs = sync.rtpTimestamp >>> 0;
        if (sync.durationMs !== undefined) existing.durationMs = sync.durationMs;
      }
      this._pendingRtpAnchors.set(sync.utteranceId, existing);
      return;
    }

    this._rtpClockRate = sync.clockRate > 0 ? sync.clockRate : 48_000;
    if (sync.phase === "start") {
      if (this._rtpStartTs === null) {
        this._rtpStartTs = sync.rtpTimestamp >>> 0;
      }
    } else {
      this._rtpEndTs = sync.rtpTimestamp >>> 0;
      if (sync.durationMs !== undefined && sync.durationMs > 0 && this._totalExpectedMs <= 0) {
        this._totalExpectedMs = sync.durationMs;
      }
      this.markEndOfUtterance(nowPerf);
    }
  }

  /** Apply an `inbound-rtp` audio stats snapshot to correct cumulative NetEQ
   *  deceleration, concealment, and acceleration drift on long monologues. */
  applyInboundAudioStats(stats: InboundAudioStats): void {
    if (!this._baselineStats) {
      this._baselineStats = { ...stats };
      return;
    }
    const sr = stats.sampleRate > 0 ? stats.sampleRate : 48_000;
    const dConcealed = Math.max(0, stats.concealedSamples - this._baselineStats.concealedSamples);
    const dInserted = Math.max(0, stats.insertedSamplesForDeceleration - this._baselineStats.insertedSamplesForDeceleration);
    const dRemoved = Math.max(0, stats.removedSamplesForAcceleration - this._baselineStats.removedSamplesForAcceleration);
    // Inserted/concealed samples stretch wall time relative to server speech
    // timeline (subtract); removed samples compress wall time (add).
    const rawOffsetMs = ((dRemoved - dInserted - dConcealed) / sr) * 1000;
    this._neteqOffsetMs = Math.max(
      -MAX_NETEQ_CORRECTION_MS,
      Math.min(MAX_NETEQ_CORRECTION_MS, rawOffsetMs),
    );
  }

  /** Prepare for a new agent utterance: unmute `<audio>` and arm acoustic
   *  speech-onset detection so the clock starts when audio reaches the ear. */
  beginUtterance(utteranceId: number): void {
    this._currentUtteranceId = utteranceId;
    this._armed = true;
    this._playing = false;
    this._eouReceived = false;
    this._speechOnsetPerf = null;
    this._firstMetaPerf = null;
    this._eouReceivedPerf = null;
    this._silenceSincePerf = null;
    this._totalExpectedMs = 0;
    this._fragmentDurations.clear();
    this._nextSyntheticFragIdx = 0;
    this._baselineStats = null;
    this._neteqOffsetMs = 0;
    this._highWaterMs = 0;
    this._rtpStartTs = null;
    this._rtpEndTs = null;
    this._rtpClockRate = 48_000;
    this._rtpEndReachedPerf = null;
    this._lastPlayoutSync = null;
    const pending = this._pendingRtpAnchors.get(utteranceId);
    if (pending) {
      this._pendingRtpAnchors.delete(utteranceId);
      this._rtpClockRate = pending.clockRate > 0 ? pending.clockRate : 48_000;
      if (pending.startTs !== undefined) this._rtpStartTs = pending.startTs;
      if (pending.endTs !== undefined) {
        this._rtpEndTs = pending.endTs;
        this._eouReceived = true;
        this._eouReceivedPerf = performance.now();
        if (pending.durationMs !== undefined && pending.durationMs > 0) {
          this._totalExpectedMs = pending.durationMs;
        }
      }
    }
    if (this.audioEl) {
      this.audioEl.muted = false;
    }
    if (this.ctx?.state === "suspended") {
      void this.ctx.resume().catch(() => {});
    }
    if (this.statsProvider) {
      void this.statsProvider().then((stats) => {
        if (stats && this._currentUtteranceId === utteranceId && !this._baselineStats) {
          this._baselineStats = { ...stats };
        }
      }).catch(() => {});
    }
  }

  /** Accumulate expected fragment duration from `audio_meta` frames so
   *  `WordTimingTable` offsets, `getTotalMs()`, and natural completion match
   *  the server's speech timeline. */
  addExpectedDurationMs(durationMs: number): void {
    if (durationMs > 0 && Number.isFinite(durationMs)) {
      this._totalExpectedMs += durationMs;
    }
  }

  /** Record a fragment's `audio_meta` duration, deduplicating trailing duration
   *  updates for the same `fragmentIdx` so `totalExpectedDurationMs` is never
   *  double-counted and callers know whether to insert a new `WordTimingTable`
   *  fragment or update the last fragment's duration. */
  recordFragmentMeta(
    fragmentIdx: number | undefined,
    durationMs: number,
  ): { isUpdate: boolean; anchorMs: number } {
    const key = fragmentIdx ?? this._nextSyntheticFragIdx++;
    const safeMs = durationMs > 0 && Number.isFinite(durationMs) ? durationMs : 0;
    const prev = this._fragmentDurations.get(key);
    if (prev !== undefined) {
      if (safeMs > 0 && safeMs !== prev) {
        this._totalExpectedMs = Math.max(0, this._totalExpectedMs - prev + safeMs);
        this._fragmentDurations.set(key, safeMs);
      }
      return { isUpdate: true, anchorMs: this._totalExpectedMs };
    }
    const anchorMs = this._totalExpectedMs;
    this._fragmentDurations.set(key, safeMs);
    this._totalExpectedMs += safeMs;
    return { isUpdate: false, anchorMs };
  }

  /** Note that the first `audio_meta` arrived for this utterance, arming the
   *  short fallback onset clock in case `AudioContext` is suspended (e.g.
   *  greeting before first user click). */
  noteAudioMetaArrived(nowPerf: number = performance.now()): void {
    if (this._firstMetaPerf === null) {
      this._firstMetaPerf = nowPerf;
    }
  }

  /** Mark that the server finished emitting audio for this utterance (either
   *  `audio_meta` `is_final: true` or `state_changed -> listening`), allowing
   *  `onPlaybackEnd` once the audible audio finishes draining. */
  markEndOfUtterance(nowPerf: number = performance.now()): void {
    if (!this._eouReceived) {
      this._eouReceived = true;
      this._eouReceivedPerf = nowPerf;
    }
  }

  private finishUtterance(): void {
    if (this._currentUtteranceId === null) return;
    const finishedId = this._currentUtteranceId;
    this._armed = false;
    this._playing = false;
    this._eouReceived = false;
    this._eouReceivedPerf = null;
    this._silenceSincePerf = null;
    this._level = 0;
    this.onPlaybackEnd?.(finishedId);
  }

  /** Feed an RMS sample (0..1) and timestamp into the monitor. Called at ~60 Hz
   *  from the `AnalyserNode` poller, and directly from unit tests. */
  sampleLevel(rms: number, nowPerf: number = performance.now()): void {
    const playout = this.playoutSyncProvider?.() ?? null;
    if (playout) {
      this._lastPlayoutSync = playout;
    }
    const effectiveRms = rms > 0 ? rms : (playout?.audioLevel ?? 0);
    // Smooth perceptual scaling matching AudioPlaybackService's meter feel.
    this._level = effectiveRms > 0 ? Math.min(1, effectiveRms * 3.5) : 0;

    if (this._armed && this._currentUtteranceId !== null) {
      const hasRtpStart = this._rtpStartTs !== null && playout !== null;
      const rtpOnset =
        hasRtpStart && signedRtpDelta(playout.rtpTimestamp, this._rtpStartTs!) >= 0;
      const acousticOnset = !hasRtpStart && effectiveRms >= SPEECH_ONSET_RMS;
      const fallbackOnset =
        !hasRtpStart &&
        this._firstMetaPerf !== null &&
        nowPerf - this._firstMetaPerf >= FALLBACK_ONSET_DELAY_MS;
      if (rtpOnset || acousticOnset || fallbackOnset) {
        this._armed = false;
        this._playing = true;
        this._speechOnsetPerf = nowPerf;
        this._silenceSincePerf = null;
        this.onPlaybackStart?.(this._currentUtteranceId);
        return;
      }
      if (
        this._eouReceived &&
        this._eouReceivedPerf !== null &&
        nowPerf - this._eouReceivedPerf >= UNSTARTED_EOU_GRACE_MS
      ) {
        this.finishUtterance();
        return;
      }
    }

    if (this._playing && this._eouReceived && this._currentUtteranceId !== null) {
      // Tier 1: exact RTP end-of-utterance completion via `rtp_sync(end)` +
      // `RTCRtpReceiver.getSynchronizationSources().rtpTimestamp`.
      if (this._rtpEndTs !== null && playout !== null) {
        if (signedRtpDelta(playout.rtpTimestamp, this._rtpEndTs) >= 0) {
          if (this._rtpEndReachedPerf === null) {
            this._rtpEndReachedPerf = nowPerf;
          }
          if (nowPerf - this._rtpEndReachedPerf >= OPUS_FRAME_DURATION_MS) {
            this.finishUtterance();
            return;
          }
        }
      }

      // Track trailing silence so we finish cleanly even when `totalExpectedMs`
      // is unknown, slightly over-estimated, or final RTP packets were lost.
      if (effectiveRms < SPEECH_ONSET_RMS) {
        if (this._silenceSincePerf === null) {
          this._silenceSincePerf = nowPerf;
        }
      } else {
        this._silenceSincePerf = null;
      }

      const playedMs = this.getPlayedDurationMs(nowPerf);
      const silenceMs = this._silenceSincePerf !== null ? nowPerf - this._silenceSincePerf : 0;
      const ctxRunning = this.ctx?.state === "running";

      const reachedExpected =
        this._rtpEndTs === null &&
        this._totalExpectedMs > 0 &&
        playedMs >= this._totalExpectedMs;
      const reachedTrailingSilence =
        this._silenceSincePerf !== null &&
        (this._rtpEndTs !== null
          ? silenceMs >= EXTENDED_SILENCE_END_MS
          : this._totalExpectedMs <= 0
            ? silenceMs >= TRAILING_SILENCE_END_MS
            : ctxRunning &&
              ((playedMs >= Math.max(0, this._totalExpectedMs - NEAR_EXPECTED_END_MARGIN_MS) &&
                silenceMs >= TRAILING_SILENCE_END_MS) ||
                silenceMs >= EXTENDED_SILENCE_END_MS));

      if (reachedExpected || reachedTrailingSilence) {
        this.finishUtterance();
      }
    }
  }

  /** Exact audible duration (ms) played for the current utterance. Returns 0
   *  if speech has not yet reached the ear (prevents over-reporting on early
   *  barge-in). Prefers Tier 1 RTP playout (`getSynchronizationSources()` vs
   *  `rtp_sync` start anchor, ±20 ms with sub-frame interpolation) and falls
   *  back automatically to Tier 2 wall-clock + NetEQ `getStats()` drift. */
  getPlayedDurationMs(nowPerf: number = performance.now()): number {
    if (this._speechOnsetPerf === null && this._rtpStartTs === null) return 0;

    let rawMs: number | null = null;
    if (this._rtpStartTs !== null) {
      const sync = this.playoutSyncProvider?.() ?? this._lastPlayoutSync;
      if (sync) {
        const deltaTicks = signedRtpDelta(sync.rtpTimestamp, this._rtpStartTs);
        if (deltaTicks >= 0) {
          const ticksPerMs = this._rtpClockRate / 1000;
          const frameMs = deltaTicks / ticksPerMs;
          const subFrameMs = Math.max(0, Math.min(OPUS_FRAME_DURATION_MS, nowPerf - sync.timestamp));
          rawMs = frameMs + subFrameMs;
        } else {
          return 0;
        }
      }
    }

    if (rawMs === null) {
      if (this._speechOnsetPerf === null) return 0;
      const wallElapsed = Math.max(0, nowPerf - this._speechOnsetPerf);
      rawMs = Math.max(0, wallElapsed + this._neteqOffsetMs);
    }

    let corrected = Math.max(0, rawMs);
    if (this._totalExpectedMs > 0) {
      corrected = Math.min(corrected, this._totalExpectedMs);
    }
    if (corrected < this._highWaterMs) {
      return this._highWaterMs;
    }
    this._highWaterMs = corrected;
    return corrected;
  }

  /** Alias matching `AudioPlaybackService.getHeardDurationMs()`. */
  getHeardDurationMs(nowPerf: number = performance.now()): number {
    return this.getPlayedDurationMs(nowPerf);
  }

  /** Instant barge-in flush: snapshot exact `heardMs`, immediately mute the
   *  `<audio>` element to silence any in-flight NetEQ jitter-buffer packets,
   *  and stop the utterance clock. */
  flush(nowPerf: number = performance.now()): number {
    const heardMs = this.getHeardDurationMs(nowPerf);
    if (this.audioEl) {
      this.audioEl.muted = true;
    }
    this._armed = false;
    this._playing = false;
    this._eouReceived = false;
    this._speechOnsetPerf = null;
    this._fragmentDurations.clear();
    this._nextSyntheticFragIdx = 0;
    this._baselineStats = null;
    this._neteqOffsetMs = 0;
    this._highWaterMs = 0;
    this._rtpStartTs = null;
    this._rtpEndTs = null;
    this._rtpClockRate = 48_000;
    this._rtpEndReachedPerf = null;
    this._lastPlayoutSync = null;
    this._level = 0;
    return heardMs;
  }

  // ── PlaybackSource contract (consumed by DefaultPlaybackClock) ──

  getNowMs(): number {
    return this.getPlayedDurationMs();
  }

  getTotalMs(): number {
    const played = this.getPlayedDurationMs();
    return Math.max(played, this._totalExpectedMs);
  }

  getUtteranceId(): number | null {
    return this._currentUtteranceId;
  }

  isRunning(): boolean {
    return this._playing;
  }

  getScheduledAheadMs(): number {
    if (!this._playing || this._totalExpectedMs <= 0) return 0;
    return Math.max(0, this._totalExpectedMs - this.getPlayedDurationMs());
  }

  private pollAnalyser(): void {
    if (!this.analyser || !this.timeDomainBuf) {
      this.sampleLevel(0, performance.now());
      return;
    }
    this.analyser.getFloatTimeDomainData(this.timeDomainBuf);
    let sumSq = 0;
    for (let i = 0; i < this.timeDomainBuf.length; i++) {
      const s = this.timeDomainBuf[i];
      sumSq += s * s;
    }
    const rms = Math.sqrt(sumSq / this.timeDomainBuf.length);
    this.sampleLevel(rms, performance.now());
  }

  private detachAnalyser(): void {
    try {
      this.source?.disconnect();
    } catch {
      // ignore
    }
    try {
      this.analyser?.disconnect();
    } catch {
      // ignore
    }
    if (this.ctx) {
      void this.ctx.close().catch(() => {});
    }
    this.source = null;
    this.analyser = null;
    this.ctx = null;
    this.timeDomainBuf = null;
  }

  stop(): void {
    if (this.pollTimer !== null && typeof window !== "undefined") {
      window.clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
    if (this.statsTimer !== null && typeof window !== "undefined") {
      window.clearInterval(this.statsTimer);
      this.statsTimer = null;
    }
    this.statsProvider = null;
    this.playoutSyncProvider = null;
    this._pendingRtpAnchors.clear();
    this._rtpStartTs = null;
    this._rtpEndTs = null;
    this._rtpEndReachedPerf = null;
    this._lastPlayoutSync = null;
    this.detachAnalyser();
    if (this.audioEl) {
      this.audioEl.pause();
      this.audioEl.srcObject = null;
      this.audioEl = null;
    }
    this._armed = false;
    this._playing = false;
    this._eouReceived = false;
    this._speechOnsetPerf = null;
    this._currentUtteranceId = null;
    this._totalExpectedMs = 0;
    this._level = 0;
  }
}
