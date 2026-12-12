import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

// A session is "active" from the moment the socket connects, which is
// before the server's `session_ready` names the input rate it chose. A
// microphone started in that gap must not capture at the proposed rate:
// the server then reads 48 kHz audio as 16 kHz for the whole session.

let captureStarts: number[] = [];

vi.mock("../../audio/capture", () => ({
  AudioCaptureService: class FakeCapture {
    active = false;
    level = 0;
    private rate = 0;
    onSamples: ((samples: Int16Array) => void) | null = null;
    get actualSampleRate() {
      return this.rate;
    }
    async start(sampleRate: number) {
      this.rate = sampleRate;
      captureStarts.push(sampleRate);
      this.active = true;
    }
    stop() {
      this.active = false;
    }
    setMuted() {}
  },
}));

const h = vi.hoisted(() => ({ fake: null as unknown as ReturnType<typeof makeFakeTransport> }));

vi.mock("../../transport", async (importActual) => {
  const actual = await importActual<typeof import("../../transport")>();
  return { ...actual, createTransport: () => h.fake };
});

import { VoicePipesSessionCore } from "../VoicePipesSessionCore";

function makeFakeTransport() {
  return {
    _state: "disconnected" as "disconnected" | "connecting" | "connected",
    onMessage: null as null | ((msg: unknown) => void),
    onStateChange: null as null | ((state: unknown, info?: unknown) => void),
    onError: null as null | ((err: Error) => void),
    get state() {
      return this._state;
    },
    async connect() {
      this._state = "connected";
      this.onStateChange?.("connected");
    },
    disconnect() {
      this._state = "disconnected";
      this.onStateChange?.("disconnected");
    },
    sendAudio() {},
    sendText() {},
    sendControl() {},
    sendMessage() {},
  };
}

function deliverSessionReady(core: VoicePipesSessionCore, inputRate: number) {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  (core as any).handleSessionReadyControl({
    action: "session_ready",
    session_id: "s1",
    session_token: "t1",
    resumed: false,
    negotiated: {
      audio_format: "pcm_i16_le",
      input_sample_rate: inputRate,
      output_sample_rate: 16000,
      channels: 1,
      protocol_version: 1,
    },
  });
}

describe("startMic on a connection that is not ready yet", () => {
  let core: VoicePipesSessionCore;

  beforeEach(async () => {
    vi.useFakeTimers();
    captureStarts = [];
    h.fake = makeFakeTransport();
    core = new VoicePipesSessionCore();
    await core.connect("ws://test:8800/ws", "websocket");
  });

  afterEach(() => {
    core.destroy();
    vi.useRealTimers();
  });

  it("waits for session_ready and captures at the rate it names", async () => {
    expect(core.sessionState).toBe("active");
    const started = core.startMic(48000);

    await vi.advanceTimersByTimeAsync(200);
    expect(captureStarts).toEqual([]);

    deliverSessionReady(core, 16000);
    await expect(started).resolves.toBe(16000);
    expect(captureStarts).toEqual([16000]);
  });

  it("opens one capture when it is called twice before it finished", async () => {
    const first = core.startMic(48000);
    const second = core.startMic(48000);

    deliverSessionReady(core, 16000);
    await Promise.all([first, second]);

    expect(captureStarts).toEqual([16000]);
  });

  it("goes on with the requested rate when the server never sends session_ready", async () => {
    const started = core.startMic(48000);

    await vi.advanceTimersByTimeAsync(3000);
    await expect(started).resolves.toBe(48000);
    expect(captureStarts).toEqual([48000]);
  });

  it("does not start a microphone that was stopped while it waited", async () => {
    const started = core.startMic(48000);
    core.stopMic();

    deliverSessionReady(core, 16000);
    await started;

    expect(captureStarts).toEqual([]);
  });

  it("forgets the previous connection's rate", async () => {
    deliverSessionReady(core, 16000);
    await core.connect("ws://test:8800/ws", "websocket");

    const started = core.startMic(48000);
    await vi.advanceTimersByTimeAsync(3000);
    await started;

    expect(captureStarts).toEqual([48000]);
  });
});
