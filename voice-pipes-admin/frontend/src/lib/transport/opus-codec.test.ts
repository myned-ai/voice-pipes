import { describe, it, expect, afterEach, vi } from "vitest";
import { BrowserOpusEncoder, BrowserOpusDecoder } from "./opus-codec";
import { StreamingResampler } from "../audio/resampler";

describe("BrowserOpusEncoder & BrowserOpusDecoder", () => {
  const g = globalThis as unknown as Record<string, unknown>;
  const origEnc = g.AudioEncoder;
  const origDec = g.AudioDecoder;
  const origData = g.AudioData;
  const origChunk = g.EncodedAudioChunk;

  afterEach(() => {
    g.AudioEncoder = origEnc;
    g.AudioDecoder = origDec;
    g.AudioData = origData;
    g.EncodedAudioChunk = origChunk;
  });

  it("buffers arbitrary PCM chunks into 20ms frames and emits Opus packets", () => {
    const encodedFrames: number[] = [];

    class FakeAudioData {
      readonly numberOfFrames: number;
      readonly sampleRate: number;
      constructor(init: { numberOfFrames: number; sampleRate: number }) {
        this.numberOfFrames = init.numberOfFrames;
        this.sampleRate = init.sampleRate;
      }
      close() {}
    }

    class FakeAudioEncoder {
      state = "unconfigured";
      private readonly onOut: (chunk: { byteLength: number; copyTo: (dst: Uint8Array) => void }) => void;
      constructor(init: { output: (chunk: { byteLength: number; copyTo: (dst: Uint8Array) => void }) => void }) {
        this.onOut = init.output;
      }
      configure() {
        this.state = "configured";
      }
      encode(data: FakeAudioData) {
        encodedFrames.push(data.numberOfFrames);
        const bytes = new Uint8Array([0xf8, 0x01, 0x02, 0x03]);
        this.onOut({
          byteLength: bytes.byteLength,
          copyTo: (dst: Uint8Array) => dst.set(bytes),
        });
      }
      close() {
        this.state = "closed";
      }
    }

    g.AudioData = FakeAudioData;
    g.AudioEncoder = FakeAudioEncoder;

    const packets: { len: number; seq: number }[] = [];
    const enc = new BrowserOpusEncoder(
      16_000,
      (pkt, seq) => packets.push({ len: pkt.byteLength, seq }),
      (err) => { throw err; },
    );

    // 20ms @ 16kHz = 320 samples. Send 500 samples -> 1 full frame (320), 180 buffered.
    enc.encode(new Int16Array(500), 10);
    expect(encodedFrames).toEqual([320]);
    expect(packets).toEqual([{ len: 4, seq: 10 }]);

    // Send 200 more -> 380 buffered -> 1 more full frame (320), 60 left.
    enc.encode(new Int16Array(200));
    expect(encodedFrames).toEqual([320, 320]);
    expect(packets).toEqual([{ len: 4, seq: 10 }, { len: 4, seq: 11 }]);
    enc.close();
  });

  it("resamples 48kHz WebCodecs Opus output to 16kHz and preserves FIFO EOU ordering", () => {
    const callbacks: (() => void)[] = [];

    class FakeEncodedAudioChunk {
      readonly data: Uint8Array;
      constructor(init: { data: Uint8Array }) {
        this.data = init.data;
      }
    }

    class FakeAudioDecoder {
      state = "unconfigured";
      private readonly onOut: (ad: {
        numberOfFrames: number;
        sampleRate: number;
        copyTo: (dst: Float32Array) => void;
        close: () => void;
      }) => void;
      constructor(init: {
        output: (ad: {
          numberOfFrames: number;
          sampleRate: number;
          copyTo: (dst: Float32Array) => void;
          close: () => void;
        }) => void;
      }) {
        this.onOut = init.output;
      }
      configure() {
        this.state = "configured";
      }
      decode() {
        // Defer output to simulate async WebCodecs decoding at 48kHz (960 frames = 20ms).
        callbacks.push(() => {
          this.onOut({
            numberOfFrames: 960,
            sampleRate: 48_000,
            copyTo: (dst: Float32Array) => dst.fill(0.25),
            close: () => {},
          });
        });
      }
      close() {
        this.state = "closed";
      }
    }

    g.EncodedAudioChunk = FakeEncodedAudioChunk;
    g.AudioDecoder = FakeAudioDecoder;

    const delivered: { samples: number; tag: string }[] = [];
    const dec = new BrowserOpusDecoder<string>(
      16_000,
      (pcm, tag) => delivered.push({ samples: pcm.length, tag }),
      (err) => { throw err; },
    );

    // Queue 2 Opus packets followed by an empty EOU sentinel.
    dec.decode(new Uint8Array([0xf8, 0x11]), "pkt-1");
    dec.decode(new Uint8Array([0xf8, 0x22]), "pkt-2");
    dec.decode(new Uint8Array(0), "eou");

    // EOU must not fire before the 2 queued Opus packets finish decoding.
    expect(delivered).toEqual([]);

    callbacks.shift()!();
    expect(delivered).toHaveLength(1);
    expect(delivered[0].tag).toBe("pkt-1");
    // 960 samples @ 48kHz resampled to 16kHz => ~320 samples (within +/-2 for filter seam).
    expect(delivered[0].samples).toBeGreaterThanOrEqual(318);
    expect(delivered[0].samples).toBeLessThanOrEqual(321);

    callbacks.shift()!();
    expect(delivered).toHaveLength(3);
    expect(delivered[1].tag).toBe("pkt-2");
    expect(delivered[2]).toEqual({ samples: 0, tag: "eou" });
    dec.close();
  });

  it("resets the resampler at the end of an utterance, not after a caption update's empty frame", () => {
    // Decoded audio is delivered when the test says so, at 48 kHz, so the
    // decoder resamples to 16 kHz and has a resampler to reset.
    const decodes: (() => void)[] = [];
    g.EncodedAudioChunk = class {
      readonly data: Uint8Array;
      constructor(init: { data: Uint8Array }) {
        this.data = init.data;
      }
    };
    g.AudioDecoder = class {
      state = "unconfigured";
      private readonly out: (ad: unknown) => void;
      constructor(init: { output: (ad: unknown) => void }) {
        this.out = init.output;
      }
      configure() {
        this.state = "configured";
      }
      decode() {
        decodes.push(() =>
          this.out({
            numberOfFrames: 960,
            sampleRate: 48_000,
            copyTo: (dst: Float32Array) => dst.fill(0.25),
            close: () => {},
          }),
        );
      }
      close() {
        this.state = "closed";
      }
    };
    const reset = vi.spyOn(StreamingResampler.prototype, "reset");
    try {
      const delivered: string[] = [];
      const dec = new BrowserOpusDecoder<string>(
        16_000,
        (_pcm, tag) => delivered.push(tag),
        (err) => { throw err; },
      );

      // Fragment 0's audio, then the empty frame of its closing caption update.
      dec.decode(new Uint8Array([0xf8, 0x11]), "frag-0");
      dec.decode(new Uint8Array(0), "frag-0-update", false);
      decodes.shift()!();
      expect(delivered).toEqual(["frag-0", "frag-0-update"]);
      expect(reset).not.toHaveBeenCalled();

      // Fragment 1's audio, then the utterance's end.
      dec.decode(new Uint8Array([0xf8, 0x22]), "frag-1");
      dec.decode(new Uint8Array(0), "eou", true);
      decodes.shift()!();
      expect(delivered).toEqual(["frag-0", "frag-0-update", "frag-1", "eou"]);
      expect(reset).toHaveBeenCalledTimes(1);
      dec.close();
    } finally {
      reset.mockRestore();
    }
  });
});
