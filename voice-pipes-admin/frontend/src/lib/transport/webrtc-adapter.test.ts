import { describe, expect, it, vi } from "vitest";
import { createTransport } from "./index";
import { decodeDataChannelEnvelope, parseWhipIceLinkHeaders, WebRtcAdapter } from "./webrtc-adapter";

describe("createTransport", () => {
  it("constructs WebRtcAdapter without experimental opt-in", () => {
    const t = createTransport("webrtc");
    expect(t).toBeInstanceOf(WebRtcAdapter);
    expect(t.state).toBe("disconnected");
  });
});

describe("parseWhipIceLinkHeaders", () => {
  it("extracts STUN and TURN servers from RFC 9725 Link headers", () => {
    const header =
      '<stun:stun.l.google.com:19302>; rel="ice-server", ' +
      '<turn:turn.example.com:3478?transport=udp>; rel="ice-server"; username="u1"; credential="p1"; credential-type="password"';
    const servers = parseWhipIceLinkHeaders(header);
    expect(servers).toEqual([
      { urls: "stun:stun.l.google.com:19302" },
      {
        urls: "turn:turn.example.com:3478?transport=udp",
        username: "u1",
        credential: "p1",
      },
    ]);
  });

  it("returns empty array when Link header is null or has no ice-server", () => {
    expect(parseWhipIceLinkHeaders(null)).toEqual([]);
    expect(parseWhipIceLinkHeaders('</whip/session/1>; rel="self"')).toEqual([]);
  });
});

describe("WebRtcAdapter", () => {
  it("ignores sendAudio calls since audio flows over RTP MediaStreamTrack", () => {
    const adapter = new WebRtcAdapter();
    expect(() => adapter.sendAudio(new Int16Array([1, 2, 3]), 1)).not.toThrow();
    expect(vi.fn()).toBeTypeOf("function");
  });
});

describe("decodeDataChannelEnvelope", () => {
  it("decodes control and audio_meta envelopes into ServerMessages matching ws-adapter", () => {
    let seq = 0;
    const ctrl = decodeDataChannelEnvelope(
      JSON.stringify({ type: "control", payload: { action: "clear_audio", utterance_id: 4 } }),
      () => seq++,
    );
    expect(ctrl).toEqual([
      { kind: "control", control: { action: "clear_audio", utterance_id: 4 } },
    ]);

    const metaMsgs = decodeDataChannelEnvelope(
      JSON.stringify({
        type: "audio_meta",
        payload: {
          utterance_id: 5,
          text: "Hello there",
          total_fragment_duration_ms: 650,
          is_final: true,
          full_text: "Hello there",
        },
      }),
      () => seq++,
    );
    expect(metaMsgs).toHaveLength(2);
    expect(metaMsgs[0]?.kind).toBe("audio");
    if (metaMsgs[0]?.kind === "audio") {
      expect(metaMsgs[0].meta.utteranceId).toBe(5);
      expect(metaMsgs[0].meta.total_fragment_duration_ms).toBe(650);
      expect(metaMsgs[0].meta.caption?.text).toBe("Hello there");
      // `is_final` marks the last text fragment (sent at fragment START), NOT
      // end-of-utterance — EOU arrives via `state_changed -> draining`.
      expect(metaMsgs[0].endOfUtterance).toBe(false);
      expect(metaMsgs[0].endOfResponse).toBe(true);
    }
    expect(metaMsgs[1]).toEqual({ kind: "text", text: "Hello there", messageId: "llm-5" });

    const rtpStart = decodeDataChannelEnvelope(
      JSON.stringify({
        type: "rtp_sync",
        payload: { utterance_id: 5, phase: "start", rtp_timestamp: 960, clock_rate: 48000 },
      }),
      () => seq++,
    );
    expect(rtpStart).toEqual([
      {
        kind: "rtp_sync",
        sync: { utteranceId: 5, phase: "start", rtpTimestamp: 960, clockRate: 48000 },
      },
    ]);

    const rtpEnd = decodeDataChannelEnvelope(
      JSON.stringify({
        type: "rtp_sync",
        payload: { utterance_id: 5, phase: "end", rtp_timestamp: 96000, clock_rate: 48000, duration_ms: 2000 },
      }),
      () => seq++,
    );
    expect(rtpEnd).toEqual([
      {
        kind: "rtp_sync",
        sync: { utteranceId: 5, phase: "end", rtpTimestamp: 96000, clockRate: 48000, durationMs: 2000 },
      },
    ]);
  });
});

describe("WebRtcAdapter Bearer auth & WHIP signaling lifecycle", () => {
  it("attaches Bearer token, custom headers, and credentials to OPTIONS, POST, and DELETE", async () => {
    const fetchCalls: Array<{ url: string; init: RequestInit }> = [];
    const sentDcMessages: string[] = [];
    let capturedIceServers: RTCIceServer[] | undefined;

    class FakeRTCPeerConnection {
      iceGatheringState = "complete";
      localDescription: { sdp: string } | null = null;
      connectionState = "connected";
      ontrack: ((ev: unknown) => void) | null = null;
      onconnectionstatechange: (() => void) | null = null;
      private dc: {
        readyState: string;
        onopen: (() => void) | null;
        onerror: (() => void) | null;
        onclose: (() => void) | null;
        onmessage: ((ev: { data: string }) => void) | null;
        send: (data: string) => void;
        close: () => void;
      } | null = null;

      constructor(cfg?: RTCConfiguration) {
        capturedIceServers = cfg?.iceServers;
      }
      addTransceiver() {
        return { sender: { replaceTrack: vi.fn().mockResolvedValue(undefined) } };
      }
      createDataChannel() {
        this.dc = {
          readyState: "open",
          onopen: null,
          onerror: null,
          onclose: null,
          onmessage: null,
          send: (d: string) => sentDcMessages.push(d),
          close: vi.fn(),
        };
        return this.dc;
      }
      async createOffer() {
        return { type: "offer", sdp: "v=0\r\ns=offer\r\n" };
      }
      async setLocalDescription(desc: { sdp: string }) {
        this.localDescription = desc;
      }
      async setRemoteDescription() {
        // Trigger DataChannel open once remote answer is applied.
        queueMicrotask(() => this.dc?.onopen?.());
      }
      addEventListener() {}
      removeEventListener() {}
      close() {}
    }

    const origFetch = globalThis.fetch;
    const origPc = globalThis.RTCPeerConnection;
    globalThis.RTCPeerConnection = FakeRTCPeerConnection as unknown as typeof RTCPeerConnection;
    globalThis.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      fetchCalls.push({ url, init: init ?? {} });
      if (init?.method === "OPTIONS") {
        return new Response(null, {
          status: 204,
          headers: { Link: '<turn:turn.acme.test:3478>; rel="ice-server"; username="u"; credential="p"' },
        });
      }
      if (init?.method === "POST") {
        return new Response("v=0\r\ns=answer\r\n", {
          status: 201,
          headers: {
            "Content-Type": "application/sdp",
            Location: "/whip/session/sess-99",
          },
        });
      }
      return new Response(null, { status: 200 });
    }) as unknown as typeof fetch;

    try {
      const adapter = new WebRtcAdapter();
      await adapter.connect(
        "https://webrtc.acme.test/whip",
        { audio_format: "pcm_i16_le", sample_rate: 16000 },
        { token: "jwt-ephemeral-123", headers: { "X-Tenant-Id": "acme" }, credentials: "omit" },
      );

      expect(capturedIceServers).toEqual([
        { urls: "turn:turn.acme.test:3478", username: "u", credential: "p" },
      ]);
      expect(sentDcMessages).toHaveLength(1);
      expect(JSON.parse(sentDcMessages[0]!)).toMatchObject({
        type: "control",
        payload: { action: "configure", sample_rate: 16000 },
      });

      adapter.disconnect();
      expect(fetchCalls.map((c) => c.init.method)).toEqual(["OPTIONS", "POST", "DELETE"]);
      for (const call of fetchCalls) {
        const hdrs = call.init.headers as Record<string, string>;
        expect(hdrs.Authorization).toBe("Bearer jwt-ephemeral-123");
        expect(hdrs["X-Tenant-Id"]).toBe("acme");
        expect(call.init.credentials).toBe("omit");
      }
      expect(fetchCalls[2]?.url).toBe("https://webrtc.acme.test/whip/session/sess-99");
    } finally {
      globalThis.fetch = origFetch;
      globalThis.RTCPeerConnection = origPc;
    }
  });
});
