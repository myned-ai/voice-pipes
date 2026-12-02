import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { describe, expect, it } from "vitest";
import * as ClientSdk from "../index";
import * as ReactSdk from "../react/index";

const LIB_ROOT = resolve(__dirname, "../..");

function collectTsFiles(dir: string): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    const st = statSync(full);
    if (st.isDirectory()) {
      if (entry === "__tests__") continue;
      out.push(...collectTsFiles(full));
    } else if (/\.tsx?$/.test(entry) && !/\.test\.tsx?$/.test(entry)) {
      out.push(full);
    }
  }
  return out;
}

describe("publishable SDK architectural boundaries", () => {
  it("keeps sdk, transport, and audio free of Admin Console UI imports", () => {
    const dirs = ["sdk", "transport", "audio"].map((d) => join(LIB_ROOT, d));
    const forbidden = /from\s+["'][^"']*(?:pages\/|components\/|contexts\/|config\/api)/;
    const violations: string[] = [];

    for (const dir of dirs) {
      for (const file of collectTsFiles(dir)) {
        const src = readFileSync(file, "utf8");
        if (forbidden.test(src)) {
          violations.push(relative(LIB_ROOT, file));
        }
      }
    }
    expect(violations).toEqual([]);
  });

  it("keeps the headless client SDK (outside sdk/react) free of React imports", () => {
    const dirs = ["sdk", "transport", "audio"].map((d) => join(LIB_ROOT, d));
    const reactImport = /from\s+["']react["']/;
    const violations: string[] = [];

    for (const dir of dirs) {
      for (const file of collectTsFiles(dir)) {
        const rel = relative(LIB_ROOT, file).replace(/\\/g, "/");
        if (rel.startsWith("sdk/react/")) continue;
        const src = readFileSync(file, "utf8");
        if (reactImport.test(src)) {
          violations.push(rel);
        }
      }
    }
    expect(violations).toEqual([]);
  });

  it("exposes expected public API from client and react barrel entrypoints", () => {
    expect(typeof ClientSdk.VoicePipesSessionCore).toBe("function");
    expect(typeof ClientSdk.createTransport).toBe("function");
    expect(typeof ClientSdk.WebSocketAdapter).toBe("function");
    expect(typeof ClientSdk.WebRtcAdapter).toBe("function");
    expect(typeof ClientSdk.AudioCaptureService).toBe("function");
    expect(typeof ClientSdk.AudioPlaybackService).toBe("function");
    expect(typeof ClientSdk.WebRtcPlaybackMonitor).toBe("function");
    expect(typeof ClientSdk.DefaultPlaybackClock).toBe("function");
    expect(typeof ClientSdk.interruptReducer).toBe("function");
    expect(typeof ClientSdk.transcriptReducer).toBe("function");
    expect(typeof ClientSdk.mergePlaybackMetrics).toBe("function");
    expect(typeof ReactSdk.useVoicePipesSession).toBe("function");
    expect(ReactSdk.VoicePipesSessionCore).toBe(ClientSdk.VoicePipesSessionCore);
  });
});
