/**
 * Zero-dependency browser Opus encoder/decoder built on the WebCodecs API
 * (`AudioEncoder` / `AudioDecoder`).
 *
 * Used by `WebSocketAdapter` when a session negotiates `audio_format: "opus"`
 * (`MSG_TYPE_AUDIO_OPUS = 0x02`). Encodes 20 ms mono PCM frames into RFC 6716
 * Opus packets for uplink, and decodes inbound Opus packets back to mono
 * `Int16Array` PCM for the existing playback pipeline.
 */

import { StreamingResampler } from "../audio/resampler";

export function isWebCodecsOpusSupported(): boolean {
  return (
    typeof globalThis.AudioEncoder === "function" &&
    typeof globalThis.AudioDecoder === "function" &&
    typeof globalThis.AudioData === "function" &&
    typeof globalThis.EncodedAudioChunk === "function"
  );
}

/**
 * Buffers arbitrary-size mono `Int16Array` chunks into exact 20 ms frames and
 * encodes them into raw Opus packets via WebCodecs `AudioEncoder`.
 */
export class BrowserOpusEncoder {
  private encoder: AudioEncoder | null = null;
  private readonly sampleRate: number;
  private readonly frameSamples: number;
  private readonly onPacket: (packet: Uint8Array, seqNum: number) => void;
  private readonly onError: (err: Error) => void;
  private pending = new Int16Array(0);
  private timestampUs = 0;
  private nextSeqNum = 0;
  private closed = false;

  constructor(
    sampleRate: number,
    onPacket: (packet: Uint8Array, seqNum: number) => void,
    onError: (err: Error) => void,
  ) {
    this.sampleRate = sampleRate;
    this.frameSamples = Math.max(1, Math.round((sampleRate * 20) / 1000));
    this.onPacket = onPacket;
    this.onError = onError;

    const enc = new AudioEncoder({
      output: (chunk: EncodedAudioChunk) => {
        if (this.closed) return;
        const buf = new Uint8Array(chunk.byteLength);
        chunk.copyTo(buf);
        const seq = this.nextSeqNum++;
        this.onPacket(buf, seq);
      },
      error: (err: DOMException) => {
        this.onError(new Error(`Opus encoder error: ${err.message}`));
      },
    });
    enc.configure({
      codec: "opus",
      sampleRate,
      numberOfChannels: 1,
      bitrate: 24_000,
    });
    this.encoder = enc;
  }

  encode(pcm16: Int16Array, seqNumHint?: number): void {
    if (this.closed || !this.encoder || this.encoder.state !== "configured") return;
    if (seqNumHint != null && this.nextSeqNum === 0) {
      this.nextSeqNum = seqNumHint;
    }

    // Append incoming samples to the 20 ms staging buffer.
    const combined = new Int16Array(this.pending.length + pcm16.length);
    combined.set(this.pending, 0);
    combined.set(pcm16, this.pending.length);

    let offset = 0;
    while (offset + this.frameSamples <= combined.length) {
      const frame = combined.slice(offset, offset + this.frameSamples);
      const audioData = new AudioData({
        format: "s16",
        sampleRate: this.sampleRate,
        numberOfChannels: 1,
        numberOfFrames: frame.length,
        timestamp: this.timestampUs,
        data: frame,
      });
      this.timestampUs += Math.round((frame.length / this.sampleRate) * 1_000_000);
      this.encoder.encode(audioData);
      audioData.close();
      offset += this.frameSamples;
    }

    this.pending = combined.slice(offset);
  }

  close(): void {
    this.closed = true;
    this.pending = new Int16Array(0);
    if (this.encoder) {
      try {
        if (this.encoder.state !== "closed") {
          this.encoder.close();
        }
      } catch {
        // Ignore close races during teardown.
      }
      this.encoder = null;
    }
  }
}

/**
 * Decodes inbound raw Opus packets into mono `Int16Array` PCM via WebCodecs
 * `AudioDecoder`, preserving strict 1:1 FIFO pairing with caller metadata
 * (including empty EOU sentinel frames).
 */
export class BrowserOpusDecoder<TMeta> {
  private decoder: AudioDecoder | null = null;
  private readonly targetSampleRate: number;
  private resampler: StreamingResampler | null = null;
  private resamplerInputRate: number | null = null;
  private readonly onDecoded: (pcm16: Int16Array, meta: TMeta) => void;
  private readonly onError: (err: Error) => void;
  private readonly metaQueue: TMeta[] = [];
  private readonly pendingEou: { remainingBefore: number; meta: TMeta; endOfUtterance: boolean }[] = [];
  private timestampUs = 0;
  private closed = false;

  constructor(
    sampleRate: number,
    onDecoded: (pcm16: Int16Array, meta: TMeta) => void,
    onError: (err: Error) => void,
  ) {
    this.targetSampleRate = sampleRate;
    this.onDecoded = onDecoded;
    this.onError = onError;

    const dec = new AudioDecoder({
      output: (audioData: AudioData) => {
        if (this.closed) {
          audioData.close();
          return;
        }
        try {
          const n = audioData.numberOfFrames;
          const decodedRate = audioData.sampleRate;
          const f32 = new Float32Array(n);
          audioData.copyTo(f32, { planeIndex: 0, format: "f32" });
          let pcm16: Int16Array = new Int16Array(n);
          for (let i = 0; i < n; i++) {
            const clamped = Math.max(-1, Math.min(1, f32[i]));
            pcm16[i] = clamped < 0 ? Math.round(clamped * 32768) : Math.round(clamped * 32767);
          }
          // WebCodecs Opus decoders emit 48 kHz regardless of the configured
          // sampleRate hint. Resample continuously to the negotiated playback
          // rate so pitch and duration match AudioPlaybackService.
          if (decodedRate > 0 && decodedRate !== this.targetSampleRate) {
            if (!this.resampler || this.resamplerInputRate !== decodedRate) {
              this.resampler = new StreamingResampler(decodedRate, this.targetSampleRate);
              this.resamplerInputRate = decodedRate;
            }
            pcm16 = this.resampler.process(pcm16);
          }
          const meta = this.metaQueue.shift();
          if (meta !== undefined) {
            this.onDecoded(pcm16, meta);
          }
          this.drainReadyEou();
        } finally {
          audioData.close();
        }
      },
      error: (err: DOMException) => {
        this.onError(new Error(`Opus decoder error: ${err.message}`));
      },
    });
    dec.configure({
      codec: "opus",
      sampleRate: 48_000,
      numberOfChannels: 1,
    });
    this.decoder = dec;
  }

  /** `endOfUtterance` matters only for an empty packet: the server sends
   *  one at the end of an utterance and one after a caption update that has
   *  no audio. Only the first ends the audio stream, so only it resets the
   *  resampler; a reset between two fragments of one utterance would put a
   *  seam in the audio. */
  decode(packet: Uint8Array, meta: TMeta, endOfUtterance = true): void {
    if (this.closed || !this.decoder || this.decoder.state !== "configured") return;
    if (packet.byteLength === 0) {
      // Empty frame: deliver strictly after all previously queued Opus
      // packets have finished decoding.
      if (this.metaQueue.length === 0) {
        this.onDecoded(new Int16Array(0), meta);
      } else {
        this.pendingEou.push({ remainingBefore: this.metaQueue.length, meta, endOfUtterance });
      }
      return;
    }

    this.metaQueue.push(meta);
    const chunk = new EncodedAudioChunk({
      type: "key",
      timestamp: this.timestampUs,
      data: packet,
    });
    this.timestampUs += 20_000;
    this.decoder.decode(chunk);
  }

  private drainReadyEou(): void {
    for (const entry of this.pendingEou) {
      entry.remainingBefore -= 1;
    }
    while (this.pendingEou.length > 0 && this.pendingEou[0].remainingBefore <= 0) {
      const next = this.pendingEou.shift()!;
      if (next.endOfUtterance) this.resampler?.reset();
      this.onDecoded(new Int16Array(0), next.meta);
    }
  }

  close(): void {
    this.closed = true;
    this.metaQueue.length = 0;
    this.pendingEou.length = 0;
    if (this.decoder) {
      try {
        if (this.decoder.state !== "closed") {
          this.decoder.close();
        }
      } catch {
        // Ignore close races during teardown.
      }
      this.decoder = null;
    }
  }
}
