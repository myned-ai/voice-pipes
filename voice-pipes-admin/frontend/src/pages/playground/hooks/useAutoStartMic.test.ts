import { describe, it, expect, vi } from "vitest";
import { renderHook } from "@testing-library/react";
import { useAutoStartMic } from "./useAutoStartMic";

type Props = { connected: boolean; voice: boolean; startMic: () => void };

function mount(initial: Props) {
  return renderHook((p: Props) => useAutoStartMic(p.connected, p.voice, p.startMic), {
    initialProps: initial,
  });
}

describe("useAutoStartMic", () => {
  it("starts the mic when a voice session becomes active", () => {
    const startMic = vi.fn();
    const hook = mount({ connected: false, voice: true, startMic });
    expect(startMic).not.toHaveBeenCalled();
    hook.rerender({ connected: true, voice: true, startMic });
    expect(startMic).toHaveBeenCalledTimes(1);
  });

  it("does not start it again in the same session, so a mic turned off stays off", () => {
    const startMic = vi.fn();
    const hook = mount({ connected: true, voice: true, startMic });
    expect(startMic).toHaveBeenCalledTimes(1);
    // The user stops the mic and a setting changes the callback's identity.
    const changed = vi.fn();
    hook.rerender({ connected: true, voice: true, startMic: changed });
    expect(changed).not.toHaveBeenCalled();
    expect(startMic).toHaveBeenCalledTimes(1);
  });

  it("starts it again for the next session", () => {
    const startMic = vi.fn();
    const hook = mount({ connected: true, voice: true, startMic });
    hook.rerender({ connected: false, voice: true, startMic });
    hook.rerender({ connected: true, voice: true, startMic });
    expect(startMic).toHaveBeenCalledTimes(2);
  });

  it("leaves the mic alone in a text session", () => {
    const startMic = vi.fn();
    mount({ connected: true, voice: false, startMic });
    expect(startMic).not.toHaveBeenCalled();
  });
});
