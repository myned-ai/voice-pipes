import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";

// The server closes each spoken fragment with a caption that carries no
// audio: the same text again with the fragment's measured length. It
// corrects the caption the client already has; shown as a caption of its
// own it doubles every sentence in the transcript.

const h = vi.hoisted(() => ({ fake: null as unknown as ReturnType<typeof makeFakeTransport> }));

vi.mock("../../transport", async (importActual) => {
  const actual = await importActual<typeof import("../../transport")>();
  return { ...actual, createTransport: () => h.fake };
});

import { VoicePipesSessionCore } from "../VoicePipesSessionCore";
import type { ServerMessage } from "../../transport/types";

function deliver(core: VoicePipesSessionCore, msg: unknown) {
  core["handleMessage"](msg as ServerMessage);
}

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

const UTT = 1;

/** What the classic pipeline sends for one fragment: the opening caption
 *  with audio, then the closing caption with none. */
function fragment(core: VoicePipesSessionCore, idx: number, text: string, seq: number) {
  deliver(core, {
    kind: "audio",
    samples: new Int16Array(800),
    seqNum: seq,
    endOfUtterance: false,
    meta: { utteranceId: UTT, fragment_idx: idx, caption: { text, estimated_duration_ms: 900 } },
  });
  deliver(core, {
    kind: "audio",
    samples: new Int16Array(0),
    seqNum: seq + 1,
    endOfUtterance: false,
    meta: {
      utteranceId: UTT,
      fragment_idx: idx,
      total_fragment_duration_ms: 1000,
      caption: { text, estimated_duration_ms: 900 },
    },
  });
}

describe("VoicePipesSessionCore — a fragment's closing caption", () => {
  let core: VoicePipesSessionCore;
  let assistantText: string[];

  beforeEach(async () => {
    h.fake = makeFakeTransport();
    core = new VoicePipesSessionCore();
    assistantText = [];
    core.on("textDelta", (d: { role: string; text: string }) => {
      if (d.role === "assistant") assistantText.push(d.text);
    });
    await core.connect("ws://test:8800/ws", "websocket");
    core["_speakingUtteranceId"] = UTT;
  });

  afterEach(() => {
    core.destroy();
  });

  it("puts each fragment's text in the transcript once", () => {
    fragment(core, 0, "Hello!", 1);
    fragment(core, 1, "How can I help you today?", 3);

    expect(assistantText).toEqual(["Hello!", "How can I help you today?"]);
  });

  it("records each fragment's words once and takes the measured length", () => {
    fragment(core, 0, "Hello there", 1);

    const table = core["tables"].get(UTT);
    expect(table?.timings.map((w: { word: string }) => w.word)).toEqual(["Hello", "there"]);
    expect(table?.totalDurationMs).toBe(1000);
  });
});
