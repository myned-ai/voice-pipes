// WebRTC Transport Adapter — RFC 9725 WHIP signaling + RTP Opus audio +
// ordered "voice-pipes" RTCDataChannel for JSON control/transcript/metrics.

import type {
  AudioPlayoutSync,
  InboundAudioStats,
  TransportAdapter,
  TransportCloseInfo,
  TransportConnectOptions,
  TransportState,
} from "./adapter";
import type {
  AudioAnnotation,
  AudioMeta,
  ClientControl,
  PipelineMessage,
  PlaybackQuality,
  RtpSyncEvent,
  ServerControl,
  ServerMessage,
  SessionConfig,
  WordTiming,
} from "./types";

const ICE_GATHER_TIMEOUT_MS = 2000;

/** Parse RFC 9725 `Link` headers (`<stun:...>; rel="ice-server"`) into RTCIceServer[]. */
export function parseWhipIceLinkHeaders(linkHeader: string | null): RTCIceServer[] {
  if (!linkHeader) return [];
  const servers: RTCIceServer[] = [];
  for (const part of linkHeader.split(",")) {
    const urlMatch = part.match(/<([^>]+)>/);
    if (!urlMatch) continue;
    if (!/rel\s*=\s*"?ice-server"?/i.test(part)) continue;
    const server: RTCIceServer = { urls: urlMatch[1] };
    const userMatch = part.match(/;\s*username\s*=\s*"([^"]*)"/i);
    if (userMatch) server.username = userMatch[1];
    const credMatch = part.match(/;\s*credential\s*=\s*"([^"]*)"/i);
    if (credMatch) server.credential = credMatch[1];
    servers.push(server);
  }
  return servers;
}

/** Decode a server `JsonEnvelope` string arriving over the `"voice-pipes"`
 *  `RTCDataChannel` into one or more `ServerMessage` items matching
 *  `WebSocketAdapter`'s exact discriminated union.
 *
 *  In WebRTC mode, audio samples flow over RTP rather than binary frames, so
 *  `audio_meta` envelopes emit a zero-sample `kind: "audio"` message carrying
 *  the parsed `AudioMeta` (caption, word timings, `total_fragment_duration_ms`,
 *  `utteranceId`) so `VoicePipesSessionCore`'s karaoke and timing tables work
 *  identically to WebSocket mode. */
export function decodeDataChannelEnvelope(data: string, nextSeqNum: () => number): ServerMessage[] {
  let envelope: { type?: string; payload?: Record<string, unknown> };
  try {
    envelope = JSON.parse(data);
  } catch {
    return [];
  }
  const type = envelope.type;
  const payload = envelope.payload ?? {};

  if (type === "control") {
    return [{ kind: "control", control: payload as unknown as ServerControl }];
  }
  if (type === "text") {
    return [{
      kind: "text",
      text: (payload.text as string) ?? "",
      messageId: (payload.message_id as string) ?? "",
    }];
  }
  if (type === "audio_meta") {
    const meta: AudioMeta = { timestampMs: Date.now() };
    if (payload.text != null) {
      meta.caption = {
        text: String(payload.text),
        estimated_duration_ms: payload.estimated_duration_ms as number | undefined,
        word_timings: payload.word_timings as WordTiming[] | undefined,
      };
    }
    if (payload.utterance_id != null) meta.utteranceId = Number(payload.utterance_id);
    if (payload.full_text != null) meta.fullText = String(payload.full_text);
    if (payload.fragment_idx != null) meta.fragment_idx = Number(payload.fragment_idx);
    if (payload.is_final != null) meta.is_final = Boolean(payload.is_final);
    if (payload.total_fragment_duration_ms != null) {
      meta.total_fragment_duration_ms = Number(payload.total_fragment_duration_ms);
    }
    if (payload.extras != null && typeof payload.extras === "object" && !Array.isArray(payload.extras)) {
      meta.extras = payload.extras as Record<string, unknown>;
    }
    if (payload.server_timestamp_ms != null) {
      meta.serverTimestampMs = Number(payload.server_timestamp_ms);
    }
    // `audio_meta.is_final` marks the last *text fragment* of the response and
    // is emitted at the START of that fragment's TTS synthesis (before audio
    // finishes). End-of-utterance for WebRTC playback is signalled exclusively
    // by `state_changed -> draining` / `listening` once synthesis completes.
    const isFinalFragment = Boolean(meta.is_final);
    const out: ServerMessage[] = [{
      kind: "audio",
      samples: new Int16Array(0),
      seqNum: nextSeqNum(),
      endOfUtterance: false,
      endOfResponse: isFinalFragment,
      meta,
    }];
    if (isFinalFragment && meta.fullText) {
      out.push({
        kind: "text",
        text: meta.fullText,
        messageId: `llm-${meta.utteranceId ?? 0}`,
      });
    }
    return out;
  }
  if (type === "audio_annotation") {
    if (
      typeof payload.utterance_id === "number" &&
      typeof payload.start_ms === "number" &&
      typeof payload.duration_ms === "number" &&
      typeof payload.kind === "string"
    ) {
      const annotation: AudioAnnotation = {
        utteranceId: payload.utterance_id,
        startMs: payload.start_ms,
        durationMs: payload.duration_ms,
        kind: payload.kind,
        extras:
          payload.extras != null && typeof payload.extras === "object" && !Array.isArray(payload.extras)
            ? (payload.extras as Record<string, unknown>)
            : {},
      };
      if (payload.server_timestamp_ms != null) {
        annotation.serverTimestampMs = Number(payload.server_timestamp_ms);
      }
      return [{ kind: "annotation", annotation }];
    }
    return [];
  }
  if (type === "rtp_sync") {
    if (
      typeof payload.utterance_id === "number" &&
      (payload.phase === "start" || payload.phase === "end") &&
      typeof payload.rtp_timestamp === "number"
    ) {
      const sync: RtpSyncEvent = {
        utteranceId: payload.utterance_id,
        phase: payload.phase,
        rtpTimestamp: payload.rtp_timestamp >>> 0,
        clockRate: typeof payload.clock_rate === "number" && payload.clock_rate > 0 ? payload.clock_rate : 48_000,
      };
      if (typeof payload.duration_ms === "number" && payload.duration_ms >= 0) {
        sync.durationMs = payload.duration_ms;
      }
      return [{ kind: "rtp_sync", sync }];
    }
    return [];
  }
  if (type === "data") {
    return [{ kind: "data", payload }];
  }
  if (type === "message") {
    return [{ kind: "message", message: payload as unknown as PipelineMessage }];
  }
  return [];
}

export class WebRtcAdapter implements TransportAdapter {
  private _state: TransportState = "disconnected";
  private pc: RTCPeerConnection | null = null;
  private dc: RTCDataChannel | null = null;
  private audioSender: RTCRtpSender | null = null;
  private sessionResourceUrl: string | null = null;
  private pendingConfig: SessionConfig | undefined;
  private connectOpts: TransportConnectOptions = {};
  private syntheticAudioSeq = 0;

  onMessage: ((msg: ServerMessage) => void) | null = null;
  onStateChange: ((state: TransportState, info?: TransportCloseInfo) => void) | null = null;
  onError: ((err: Error) => void) | null = null;
  onRemoteStream: ((stream: MediaStream) => void) | null = null;

  get state(): TransportState {
    return this._state;
  }

  private setState(next: TransportState, info?: TransportCloseInfo): void {
    if (this._state === next) return;
    this._state = next;
    this.onStateChange?.(next, info);
  }

  async connect(url: string, config?: SessionConfig, opts?: TransportConnectOptions): Promise<void> {
    if (this._state !== "disconnected") {
      this.disconnect();
    }
    this.pendingConfig = config;
    this.connectOpts = opts ?? {};
    this.syntheticAudioSeq = 0;
    this.setState("connecting");

    const iceServers = await this.discoverIceServers(url);
    const pc = new RTCPeerConnection({ iceServers });
    this.pc = pc;

    // Audio transceiver: sendrecv so we can both send mic audio and receive agent TTS.
    const transceiver = pc.addTransceiver("audio", { direction: "sendrecv" });
    this.audioSender = transceiver.sender;

    // Ordered reliable DataChannel matching the WebSocket JSON control/transcript plane.
    const dc = pc.createDataChannel("voice-pipes", { ordered: true });
    this.dc = dc;

    pc.ontrack = (ev) => {
      const stream = ev.streams?.[0] ?? new MediaStream([ev.track]);
      this.onRemoteStream?.(stream);
    };

    pc.onconnectionstatechange = () => {
      if (pc.connectionState === "failed" || pc.connectionState === "closed") {
        this.teardown({ code: 1006, reason: `WebRTC ${pc.connectionState}`, wasClean: false });
      }
    };

    const dcOpenPromise = new Promise<void>((resolve, reject) => {
      const timer = window.setTimeout(() => {
        reject(new Error("WebRTC DataChannel open timed out"));
      }, 15_000);

      dc.onopen = () => {
        window.clearTimeout(timer);
        this.setState("connected");
        if (this.pendingConfig) {
          const cfg = this.pendingConfig;
          this.sendControl({
            action: "configure",
            audio_format: cfg.audio_format,
            sample_rate: cfg.sample_rate,
            output_sample_rate: cfg.output_sample_rate,
            channels: cfg.channels,
            language: cfg.language,
            voice: cfg.voice,
            options: cfg.options,
            app_data: cfg.app_data,
            mode: cfg.mode,
            protocol_version: cfg.protocol_version,
            tags: cfg.tags,
            barge_in_enabled: cfg.barge_in_enabled,
            turn_detection_mode: cfg.turn_detection_mode,
            accepts_negotiated_input_rate: cfg.accepts_negotiated_input_rate ?? true,
          });
        }
        resolve();
      };

      dc.onerror = () => {
        window.clearTimeout(timer);
        const err = new Error("WebRTC DataChannel error");
        this.onError?.(err);
        reject(err);
      };

      dc.onclose = () => {
        if (this._state === "connected") {
          this.teardown({ code: 1000, reason: "DataChannel closed", wasClean: true });
        }
      };

      dc.onmessage = (ev) => {
        if (typeof ev.data !== "string") return;
        const messages = decodeDataChannelEnvelope(ev.data, () => this.syntheticAudioSeq++);
        for (const msg of messages) {
          this.onMessage?.(msg);
        }
      };
    });

    try {
      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      await this.waitForIceGathering(pc, ICE_GATHER_TIMEOUT_MS);

      const sdpOffer = pc.localDescription?.sdp ?? offer.sdp;
      if (!sdpOffer) {
        throw new Error("Failed to generate local SDP offer");
      }

      const resp = await fetch(url, {
        method: "POST",
        headers: this.buildSignalingHeaders({ "Content-Type": "application/sdp" }),
        body: sdpOffer,
        credentials: this.connectOpts.credentials ?? "include",
      });

      if (!resp.ok) {
        const text = await resp.text().catch(() => "");
        throw new Error(`WHIP signaling failed (HTTP ${resp.status}): ${text || resp.statusText}`);
      }

      const location = resp.headers.get("Location");
      if (location) {
        try {
          this.sessionResourceUrl = new URL(location, url).toString();
        } catch {
          this.sessionResourceUrl = location;
        }
      }

      const answerSdp = await resp.text();
      await pc.setRemoteDescription({ type: "answer", sdp: answerSdp });
      await dcOpenPromise;
    } catch (err) {
      const e = err instanceof Error ? err : new Error(String(err));
      this.onError?.(e);
      this.teardown({ code: 1006, reason: e.message, wasClean: false });
      throw e;
    }
  }

  private buildSignalingHeaders(extra?: Record<string, string>): Record<string, string> {
    const out: Record<string, string> = { ...(this.connectOpts.headers ?? {}), ...(extra ?? {}) };
    if (this.connectOpts.token) {
      out.Authorization = `Bearer ${this.connectOpts.token}`;
    }
    return out;
  }

  /** RFC 9725 §4.4: pre-flight `OPTIONS` discovers STUN/TURN `Link` servers. */
  private async discoverIceServers(url: string): Promise<RTCIceServer[]> {
    try {
      const resp = await fetch(url, {
        method: "OPTIONS",
        headers: this.buildSignalingHeaders(),
        credentials: this.connectOpts.credentials ?? "include",
      });
      if (resp.ok) {
        const parsed = parseWhipIceLinkHeaders(resp.headers.get("Link"));
        if (parsed.length > 0) return parsed;
      }
    } catch {
      // Fall back to default public STUN when OPTIONS is unavailable.
    }
    return [{ urls: "stun:stun.l.google.com:19302" }];
  }

  private waitForIceGathering(pc: RTCPeerConnection, timeoutMs: number): Promise<void> {
    if (pc.iceGatheringState === "complete") {
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      const timer = window.setTimeout(() => {
        pc.removeEventListener("icegatheringstatechange", onStateChange);
        resolve();
      }, timeoutMs);
      const onStateChange = () => {
        if (pc.iceGatheringState === "complete") {
          window.clearTimeout(timer);
          pc.removeEventListener("icegatheringstatechange", onStateChange);
          resolve();
        }
      };
      pc.addEventListener("icegatheringstatechange", onStateChange);
    });
  }

  /** Attach (or clear with `null`) the browser microphone `MediaStream` onto the RTP sender. */
  async attachMicStream(stream: MediaStream | null): Promise<void> {
    if (!this.audioSender) return;
    const track = stream?.getAudioTracks()[0] ?? null;
    await this.audioSender.replaceTrack(track);
  }

  /** Query `RTCPeerConnection.getStats()` for NetEQ deceleration/acceleration/PLC
   *  sample counters on the inbound Opus audio track. */
  async getInboundAudioStats(): Promise<InboundAudioStats | null> {
    if (!this.pc) return null;
    try {
      const stats = await this.pc.getStats();
      for (const report of stats.values()) {
        const r = report as unknown as Record<string, unknown>;
        if (r.type === "inbound-rtp" && r.kind === "audio") {
          return {
            sampleRate: 48_000,
            concealedSamples: Number(r.concealedSamples ?? 0),
            insertedSamplesForDeceleration: Number(r.insertedSamplesForDeceleration ?? 0),
            removedSamplesForAcceleration: Number(r.removedSamplesForAcceleration ?? 0),
          };
        }
      }
    } catch {
      // Ignore transient getStats() errors while closing.
    }
    return null;
  }

  private sendJson(payload: unknown): void {
    if (this.dc?.readyState === "open") {
      this.dc.send(JSON.stringify(payload));
    }
  }

  private teardown(info?: TransportCloseInfo): void {
    const resourceUrl = this.sessionResourceUrl;
    this.sessionResourceUrl = null;
    if (resourceUrl) {
      void fetch(resourceUrl, {
        method: "DELETE",
        headers: this.buildSignalingHeaders(),
        credentials: this.connectOpts.credentials ?? "include",
      }).catch(() => {});
    }
    try {
      this.dc?.close();
    } catch {
      // ignore
    }
    try {
      this.pc?.close();
    } catch {
      // ignore
    }
    this.dc = null;
    this.pc = null;
    this.audioSender = null;
    this.setState("disconnected", info);
  }

  disconnect(): void {
    this.teardown({ code: 1000, reason: "client disconnect", wasClean: true });
  }

  /** Query `RTCRtpReceiver.getSynchronizationSources()` on the remote audio
   *  receiver to read the exact 48 kHz RTP timestamp currently being played out
   *  of the browser's NetEQ jitter buffer. */
  getAudioPlayoutSync(): AudioPlayoutSync | null {
    if (!this.pc || typeof this.pc.getReceivers !== "function") return null;
    try {
      const receiver = this.pc.getReceivers().find((r) => r.track?.kind === "audio");
      if (!receiver || typeof receiver.getSynchronizationSources !== "function") return null;
      const sources = receiver.getSynchronizationSources();
      if (!sources || sources.length === 0) return null;
      let latest = sources[0];
      for (let i = 1; i < sources.length; i++) {
        if (sources[i].timestamp > latest.timestamp) {
          latest = sources[i];
        }
      }
      return {
        rtpTimestamp: latest.rtpTimestamp >>> 0,
        timestamp: latest.timestamp,
        audioLevel: latest.audioLevel,
      };
    } catch {
      return null;
    }
  }

  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  sendAudio(_pcm16: Int16Array, _seqNum: number): void {
    // Audio flows natively over the WebRTC Opus RTP MediaStreamTrack.
  }

  sendText(text: string, messageId: string): void {
    this.sendJson({
      type: "message",
      payload: { kind: "text", text, message_id: messageId, role: "user" },
    });
  }

  sendControl(control: ClientControl): void {
    this.sendJson({ type: "control", payload: control });
  }

  sendMessage(message: PipelineMessage): void {
    this.sendJson({ type: "message", payload: message });
  }

  sendTimingReport(utteranceId: number, event: string, detail?: unknown): void {
    this.sendControl({
      action: "timing_report",
      utterance_id: utteranceId,
      event,
      client_timestamp_ms: Date.now(),
      detail,
    });
  }

  sendPlaybackReport(utteranceId: number, lastPlayedOffsetMs: number, lastPlayedText?: string): void {
    this.sendControl({
      action: "playback_report",
      utterance_id: utteranceId,
      last_played_offset_ms: Math.round(lastPlayedOffsetMs),
      last_played_text: lastPlayedText,
    });
  }

  sendPlaybackQuality(quality: PlaybackQuality): void {
    this.sendControl({
      action: "playback_quality",
      utterance_id: quality.utteranceId,
      underrun_count: quality.underrunCount,
      total_silence_ms: quality.totalSilenceMs,
      audio_ms: quality.audioMs,
      heard_ms: quality.heardMs,
      wall_ms: quality.wallMs,
      arrival_wall_ms: quality.arrivalWallMs,
      interrupted: quality.interrupted,
      annotation_late_count: quality.annotationLateCount,
      annotation_late_ms_max: quality.annotationLateMsMax,
      gaps: quality.gaps.map((g) => ({ at_audio_ms: g.atAudioMs, silence_ms: g.silenceMs })),
    });
  }

  sendPlaybackComplete(utteranceId: number): void {
    this.sendControl({
      action: "playback_complete",
      utterance_id: utteranceId,
    });
  }
}
