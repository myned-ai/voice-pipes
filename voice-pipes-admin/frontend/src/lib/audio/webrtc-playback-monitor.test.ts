import { describe, expect, it, vi } from "vitest";
import { SPEECH_ONSET_RMS, WebRtcPlaybackMonitor } from "./webrtc-playback-monitor";

describe("WebRtcPlaybackMonitor", () => {
  it("reports 0 ms heard before acoustic speech onset and starts clock at exact onset", () => {
    const monitor = new WebRtcPlaybackMonitor();
    const onStart = vi.fn();
    monitor.onPlaybackStart = onStart;

    monitor.beginUtterance(7);
    monitor.addExpectedDurationMs(1200);

    // Silence while audio is still in flight / NetEQ buffer
    monitor.sampleLevel(0.001, 1000);
    expect(monitor.playing).toBe(false);
    expect(monitor.getHeardDurationMs(1150)).toBe(0);
    expect(onStart).not.toHaveBeenCalled();

    // First audible sample reaches the ear at t=1200 ms
    monitor.sampleLevel(SPEECH_ONSET_RMS + 0.02, 1200);
    expect(monitor.playing).toBe(true);
    expect(monitor.level).toBeGreaterThan(0);
    expect(onStart).toHaveBeenCalledWith(7);

    // 450 ms later, exact heard duration is 450 ms (accounting for network + NetEQ delay)
    expect(monitor.getHeardDurationMs(1650)).toBe(450);
    expect(monitor.getUtteranceId()).toBe(7);
    expect(monitor.getTotalMs()).toBeGreaterThanOrEqual(1200);
  });

  it("instantly mutes <audio> on barge-in flush, returns exact heardMs, and unmutes on next utterance", () => {
    const monitor = new WebRtcPlaybackMonitor();
    const fakeAudio = { muted: false, pause: vi.fn(), srcObject: null } as unknown as HTMLAudioElement;
    monitor.attachStream({} as MediaStream, fakeAudio);

    monitor.beginUtterance(3);
    monitor.addExpectedDurationMs(2000);
    monitor.sampleLevel(0.08, 5000);

    // User barges in 620 ms after speech became audible
    const heardMs = monitor.flush(5620);
    expect(heardMs).toBe(620);
    expect(fakeAudio.muted).toBe(true);
    expect(monitor.playing).toBe(false);
    expect(monitor.level).toBe(0);

    // Next agent utterance automatically unmutes <audio>
    monitor.beginUtterance(4);
    expect(fakeAudio.muted).toBe(false);
    monitor.stop();
  });

  it("clamps heard duration to totalExpectedDurationMs and fires onPlaybackEnd after EOU", () => {
    const monitor = new WebRtcPlaybackMonitor();
    const onEnd = vi.fn();
    monitor.onPlaybackEnd = onEnd;

    monitor.beginUtterance(11);
    monitor.addExpectedDurationMs(800);
    monitor.markEndOfUtterance();
    monitor.sampleLevel(0.05, 2000);

    // Mid-utterance
    monitor.sampleLevel(0.05, 2400);
    expect(onEnd).not.toHaveBeenCalled();

    // Reached end of expected speech duration
    monitor.sampleLevel(0.01, 2850);
    expect(onEnd).toHaveBeenCalledWith(11);
    expect(monitor.playing).toBe(false);
  });

  it("corrects NetEQ deceleration/concealment and acceleration drift on long monologues without jumping backward", () => {
    const monitor = new WebRtcPlaybackMonitor();
    monitor.beginUtterance(20);
    monitor.addExpectedDurationMs(60_000);
    monitor.sampleLevel(0.05, 10_000);

    // Baseline inbound-rtp stats at start of monologue
    monitor.applyInboundAudioStats({
      sampleRate: 48_000,
      concealedSamples: 1000,
      insertedSamplesForDeceleration: 500,
      removedSamplesForAcceleration: 200,
    });

    // 30 s into monologue: NetEQ inserted 4800 samples (100 ms) + concealed 2400 samples (50 ms)
    // = 150 ms of stretch -> actual server speech played is 30,000 - 150 = 29,850 ms
    monitor.applyInboundAudioStats({
      sampleRate: 48_000,
      concealedSamples: 1000 + 2400,
      insertedSamplesForDeceleration: 500 + 4800,
      removedSamplesForAcceleration: 200,
    });
    expect(monitor.getHeardDurationMs(40_000)).toBe(29_850);

    // Even if a sudden burst of concealment arrives 10 ms later, clock never jumps backward
    monitor.applyInboundAudioStats({
      sampleRate: 48_000,
      concealedSamples: 1000 + 9600,
      insertedSamplesForDeceleration: 500 + 4800,
      removedSamplesForAcceleration: 200,
    });
    expect(monitor.getHeardDurationMs(40_010)).toBe(29_850);

    // NetEQ accelerates to catch up (+9600 removed = +200 ms relative to baseline)
    monitor.applyInboundAudioStats({
      sampleRate: 48_000,
      concealedSamples: 1000 + 2400,
      insertedSamplesForDeceleration: 500 + 4800,
      removedSamplesForAcceleration: 200 + 9600,
    });
    // Net offset = (+200 - 100 - 50) = +50 ms -> 31,000 + 50 = 31,050 ms
    expect(monitor.getHeardDurationMs(41_000)).toBe(31_050);
  });

  it("exits Draining cleanly via fallback onset + trailing silence even when totalExpectedMs is 0", () => {
    const monitor = new WebRtcPlaybackMonitor();
    const onStart = vi.fn();
    const onEnd = vi.fn();
    monitor.onPlaybackStart = onStart;
    monitor.onPlaybackEnd = onEnd;

    monitor.beginUtterance(42);
    monitor.noteAudioMetaArrived(1000);

    // AudioContext suspended -> RMS stays 0, fallback onset fires after 120 ms
    monitor.sampleLevel(0, 1050);
    expect(onStart).not.toHaveBeenCalled();
    monitor.sampleLevel(0, 1130);
    expect(onStart).toHaveBeenCalledWith(42);
    expect(monitor.playing).toBe(true);

    // Server transitions to listening -> markEndOfUtterance()
    monitor.markEndOfUtterance(1500);
    monitor.sampleLevel(0, 1600);
    expect(onEnd).not.toHaveBeenCalled();
    // After 250 ms of trailing silence, onPlaybackEnd fires (never stuck in Draining)
    monitor.sampleLevel(0, 1860);
    expect(onEnd).toHaveBeenCalledWith(42);
    expect(monitor.playing).toBe(false);
  });

  it("does not end prematurely on an intra-sentence pause after fast-TTS EOU", () => {
    const monitor = new WebRtcPlaybackMonitor();
    // Simulate running AudioContext so acoustic silence tracking is active
    (monitor as unknown as { ctx: { state: string } }).ctx = { state: "running" };
    const onEnd = vi.fn();
    monitor.onPlaybackEnd = onEnd;

    monitor.beginUtterance(10001);
    monitor.recordFragmentMeta(0, 2000);

    // Acoustic onset at t=1000 ("Hi!")
    monitor.sampleLevel(0.08, 1000);
    expect(monitor.playing).toBe(true);

    // Fast TTS finishes synthesis at t=1540 -> EOU arrives while 1.46 s remain
    monitor.markEndOfUtterance(1540);

    // 350 ms intra-sentence pause between "Hi!" and "How can I help you today?"
    monitor.sampleLevel(0, 1550);
    monitor.sampleLevel(0, 1900);
    expect(onEnd).not.toHaveBeenCalled();
    expect(monitor.playing).toBe(true);

    // Speech resumes for second clause
    monitor.sampleLevel(0.09, 1950);
    expect(onEnd).not.toHaveBeenCalled();

    // Near expected end (playedMs = 1850 >= 2000 - 250), 250 ms of trailing silence finishes cleanly
    monitor.sampleLevel(0, 2850);
    expect(onEnd).not.toHaveBeenCalled();
    monitor.sampleLevel(0, 3110);
    expect(onEnd).toHaveBeenCalledWith(10001);
    expect(monitor.playing).toBe(false);
  });

  it("uses Tier 1 RTP playout sync for exact onset, karaoke position, barge-in heardMs, and EOU", () => {
    const monitor = new WebRtcPlaybackMonitor();
    const onStart = vi.fn();
    const onEnd = vi.fn();
    monitor.onPlaybackStart = onStart;
    monitor.onPlaybackEnd = onEnd;

    let currentRtp = 0xfffffe00; // near 32-bit wrap boundary to verify wrap-safe math
    let currentSyncTs = 1000;
    monitor.attachPlayoutSyncProvider(() => ({
      rtpTimestamp: currentRtp >>> 0,
      timestamp: currentSyncTs,
    }));

    monitor.beginUtterance(77);
    // Gateway paced first frame at 0x00000000 (wrapped past 0xfffffe00)
    monitor.applyRtpSync({ utteranceId: 77, phase: "start", rtpTimestamp: 0, clockRate: 48_000 }, 1000);
    // Final frame at 99 * 960 = 95040 (2000 ms total)
    monitor.applyRtpSync({ utteranceId: 77, phase: "end", rtpTimestamp: 95_040, clockRate: 48_000, durationMs: 2000 }, 1050);

    // NetEQ still playing older audio (delta < 0) -> stays armed, heardMs === 0
    monitor.sampleLevel(0, 1020);
    expect(onStart).not.toHaveBeenCalled();
    expect(monitor.getHeardDurationMs(1020)).toBe(0);

    // NetEQ reaches rtp_start_ts (0) -> immediate Tier 1 onset even with rms = 0 (suspended AudioContext)
    currentRtp = 0;
    currentSyncTs = 1100;
    monitor.sampleLevel(0, 1100);
    expect(onStart).toHaveBeenCalledWith(77);
    expect(monitor.playing).toBe(true);

    // 50 frames played (48,000 ticks = 1000 ms) + 10 ms sub-frame interpolation = 1010 ms
    currentRtp = 48_000;
    currentSyncTs = 2100;
    monitor.sampleLevel(0, 2110);
    expect(monitor.getHeardDurationMs(2110)).toBe(1010);
    // Even a 600 ms silent pause does NOT prematurely end while rtpTimestamp < rtpEndTs
    monitor.sampleLevel(0, 2710);
    expect(onEnd).not.toHaveBeenCalled();

    // NetEQ reaches final frame (95,040) -> finishes after final 20 ms frame plays out
    currentRtp = 95_040;
    currentSyncTs = 3080;
    monitor.sampleLevel(0, 3080);
    expect(onEnd).not.toHaveBeenCalled();
    monitor.sampleLevel(0, 3105);
    expect(onEnd).toHaveBeenCalledWith(77);
    expect(monitor.playing).toBe(false);
  });
});
