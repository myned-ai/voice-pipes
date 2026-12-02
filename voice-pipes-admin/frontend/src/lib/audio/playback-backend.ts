// PlaybackBackend — transport-agnostic playback contract shared by
// AudioPlaybackService (WebSocket PCM/WebAudio) and WebRtcPlaybackMonitor
// (native WebRTC <audio> + AnalyserNode + NetEQ drift monitor), as well as any
// future transport playback backend (e.g. WebTransport).

import type { PlaybackSource } from "./playback-clock";

export interface PlaybackBackend {
  /** Real-time output RMS level (0..1) for visualizers. */
  readonly level: number;
  /** Whether an utterance is currently audible. */
  readonly playing: boolean;
  /** Total enqueued or expected duration (ms) of the current utterance. */
  readonly totalDurationMs: number;

  onPlaybackStart: ((utteranceId: number) => void) | null;
  onPlaybackEnd: ((utteranceId: number) => void) | null;

  /** Prepare for a new agent utterance. */
  beginUtterance(utteranceId: number): void;
  /** Immediately silence/flush active playback and return exact heard ms. */
  flush(): number;
  /** Exact audible duration (ms) heard so far in the current utterance. */
  getHeardDurationMs(): number;
  /** Remaining buffered/expected audio ahead of the current playhead (ms). */
  getScheduledAheadMs(): number;
  /** Optional: signal that the server finished emitting audio for this turn
   *  (used by stream-based backends like WebRTC when `state_changed -> draining`). */
  markEndOfUtterance?(): void;
  /** Tear down audio resources and stop monitoring. */
  stop(): void;
  /** Project this backend into a `PlaybackSource` for `DefaultPlaybackClock`. */
  asPlaybackSource(): PlaybackSource;
}
