import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { VoicePipesSessionCore } from "../VoicePipesSessionCore";
import type { TransportAdapter, TransportState, TransportCloseInfo } from "../../transport/adapter";
import type { ServerMessage } from "../../transport/types";
import type { WebRtcPlaybackMonitor } from "../../audio/webrtc-playback-monitor";

let activeFakeTransport: FakeWebRtcTransport | null = null;

class FakeWebRtcTransport implements TransportAdapter {
  state: TransportState = "disconnected";
  onMessage: ((msg: ServerMessage) => void) | null = null;
  onStateChange: ((state: TransportState, info?: TransportCloseInfo) => void) | null = null;
  onError: ((err: Error) => void) | null = null;
  onRemoteStream: ((stream: MediaStream) => void) | null = null;

  playbackReports: Array<{ uttId: number; offsetMs: number }> = [];
  playbackCompletes: number[] = [];

  async connect(): Promise<void> {
    this.state = "connected";
    this.onStateChange?.("connected");
  }
  disconnect(): void {
    this.state = "disconnected";
    this.onStateChange?.("disconnected");
  }
  sendAudio(): void {}
  sendText(): void {}
  sendControl(): void {}
  sendMessage(): void {}
  sendPlaybackReport(uttId: number, offsetMs: number): void {
    this.playbackReports.push({ uttId, offsetMs });
  }
  sendPlaybackComplete(uttId: number): void {
    this.playbackCompletes.push(uttId);
  }
}

vi.mock("../../transport", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../transport")>();
  return {
    ...actual,
    createTransport: vi.fn(() => {
      activeFakeTransport = new FakeWebRtcTransport();
      return activeFakeTransport;
    }),
  };
});

describe("VoicePipesSessionCore WebRTC multi-turn karaoke, draining, and barge-in", () => {
  beforeEach(() => {
    activeFakeTransport = null;
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("drives karaoke word highlighting, exits Draining cleanly, and recovers across barge-in turns", async () => {
    const core = new VoicePipesSessionCore();
    const highlights: Array<{ utteranceId: number; wordIndex: number }> = [];
    const states: string[] = [];

    core.on("wordHighlighted", ({ utteranceId, wordIndex }) => {
      highlights.push({ utteranceId, wordIndex });
    });
    core.on("stateChanged", (s) => {
      if (s) states.push(s);
    });

    await core.connect("http://localhost:8000/api/v1/playground/whip?worker_id=w1", "webrtc", {
      audio_format: "pcm_i16_le",
      sample_rate: 16000,
    });

    const t = activeFakeTransport!;
    const monitor = (core as unknown as { webrtcMonitor: WebRtcPlaybackMonitor }).webrtcMonitor;
    expect(monitor).toBeTruthy();

    // 1. Session ready
    t.onMessage?.({
      kind: "control",
      control: {
        action: "session_ready",
        session_id: "sess-1",
        negotiated: {
          audio_format: "pcm_i16_le",
          input_sample_rate: 16000,
          output_sample_rate: 16000,
          channels: 1,
        },
      },
    });
    expect(core.pipelineState).toBe("listening");

    // ── Turn 1: Normal cascade turn with total_fragment_duration_ms + state_changed -> draining ──
    t.onMessage?.({ kind: "control", control: { action: "state_changed", state: "speaking" } });
    t.onMessage?.({
      kind: "audio",
      samples: new Int16Array(0),
      seqNum: 0,
      endOfUtterance: false,
      endOfResponse: false,
      meta: {
        utteranceId: 1,
        fragment_idx: 0,
        total_fragment_duration_ms: 1400,
        caption: { text: "Hi! How can I help you today?" },
      },
    });

    // Server enters draining (waiting for our playback_complete)
    t.onMessage?.({ kind: "control", control: { action: "state_changed", state: "draining" } });
    expect(core.pipelineState).toBe("draining");

    // Acoustic onset at t=1000 ms
    monitor.sampleLevel(0.08, 1000);
    expect(monitor.playing).toBe(true);

    // Tick karaoke at t=1050 (word 0) and t=2100 (near end)
    const tick = (core as unknown as { tickHighlight: (nowMs: number, uttId: number | null) => void }).tickHighlight.bind(core);
    tick(50, 1);
    tick(1100, 1);
    expect(highlights.some((h) => h.utteranceId === 1 && h.wordIndex >= 4)).toBe(true);

    // Playback reaches 1400 ms -> monitor fires onPlaybackEnd -> FSM exits Draining -> listening
    monitor.sampleLevel(0.01, 2450);
    expect(core.pipelineState).toBe("listening");
    expect(t.playbackCompletes).toContain(1);

    // ── Turn 2: Barge-in interruption mid-utterance ──
    t.onMessage?.({ kind: "control", control: { action: "state_changed", state: "speaking" } });
    t.onMessage?.({
      kind: "audio",
      samples: new Int16Array(0),
      seqNum: 1,
      endOfUtterance: false,
      endOfResponse: false,
      meta: {
        utteranceId: 2,
        fragment_idx: 0,
        total_fragment_duration_ms: 2000,
        caption: { text: "Sure thing, let me explain everything in detail." },
      },
    });
    monitor.sampleLevel(0.08, 5000);
    // Simulate performance.now() at 5650 when clear_audio arrives (650 ms heard)
    vi.spyOn(performance, "now").mockReturnValue(5650);
    t.onMessage?.({ kind: "control", control: { action: "clear_audio", utterance_id: 2, reason: "barge_in" } });
    expect(core.pipelineState).toBe("listening");
    expect(t.playbackReports.find((r) => r.uttId === 2)?.offsetMs).toBe(650);
    vi.restoreAllMocks();

    // ── Turn 3: Post-interruption turn with estimated + trailing duration update for same fragment_idx ──
    t.onMessage?.({ kind: "control", control: { action: "state_changed", state: "speaking" } });
    t.onMessage?.({
      kind: "audio",
      samples: new Int16Array(0),
      seqNum: 2,
      endOfUtterance: false,
      endOfResponse: false,
      meta: {
        utteranceId: 3,
        fragment_idx: 0,
        caption: { text: "No problem, what else?", estimated_duration_ms: 900 },
      },
    });
    // Trailing duration update for the SAME fragment_idx = 0 (must replace 900 -> 1100, NOT sum to 2000)
    t.onMessage?.({
      kind: "audio",
      samples: new Int16Array(0),
      seqNum: 3,
      endOfUtterance: false,
      endOfResponse: false,
      meta: {
        utteranceId: 3,
        fragment_idx: 0,
        total_fragment_duration_ms: 1100,
        caption: { text: "No problem, what else?" },
      },
    });
    expect(monitor.totalExpectedDurationMs).toBe(1100);

    t.onMessage?.({ kind: "control", control: { action: "state_changed", state: "draining" } });
    expect(core.pipelineState).toBe("draining");

    monitor.sampleLevel(0.08, 8000);
    tick(800, 3);
    expect(highlights.some((h) => h.utteranceId === 3 && h.wordIndex >= 2)).toBe(true);

    // Finishes cleanly at 1100 ms -> back to listening
    monitor.sampleLevel(0.01, 9150);
    expect(core.pipelineState).toBe("listening");
    expect(t.playbackCompletes).toContain(3);

    // ── Late audio_meta for already-completed utterance 3 must NOT stick in speaking ──
    t.onMessage?.({
      kind: "audio",
      samples: new Int16Array(0),
      seqNum: 4,
      endOfUtterance: false,
      endOfResponse: false,
      meta: {
        utteranceId: 3,
        fragment_idx: 0,
        total_fragment_duration_ms: 1100,
        caption: { text: "No problem, what else?" },
      },
    });
    expect(core.pipelineState).toBe("listening");

    core.disconnect();
  });
});
