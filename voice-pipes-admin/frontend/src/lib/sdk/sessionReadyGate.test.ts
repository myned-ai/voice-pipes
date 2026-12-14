import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { SessionReadyGate } from "./sessionReadyGate";

describe("SessionReadyGate", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("holds a waiter until session_ready arrives", async () => {
    const gate = new SessionReadyGate();
    let result: boolean | null = null;
    void gate.wait(3000).then((r) => (result = r));

    await vi.advanceTimersByTimeAsync(500);
    expect(result).toBeNull();

    gate.markReady();
    await vi.advanceTimersByTimeAsync(0);
    expect(result).toBe(true);
  });

  it("answers at once when session_ready has already arrived", async () => {
    const gate = new SessionReadyGate();
    gate.markReady();
    await expect(gate.wait(3000)).resolves.toBe(true);
  });

  it("gives up after the time limit when the server never sends it", async () => {
    const gate = new SessionReadyGate();
    let result: boolean | null = null;
    void gate.wait(3000).then((r) => (result = r));

    await vi.advanceTimersByTimeAsync(2999);
    expect(result).toBeNull();
    await vi.advanceTimersByTimeAsync(1);
    expect(result).toBe(false);

    // A late session_ready does not answer the same waiter twice.
    gate.markReady();
    await vi.advanceTimersByTimeAsync(0);
    expect(result).toBe(false);
  });

  it("releases waiters of the old connection when a new one starts", async () => {
    const gate = new SessionReadyGate();
    let result: boolean | null = null;
    void gate.wait(3000).then((r) => (result = r));

    gate.reset();
    await vi.advanceTimersByTimeAsync(0);
    expect(result).toBe(false);
    expect(gate.isReady).toBe(false);
  });

  it("is not ready again after a reset", async () => {
    const gate = new SessionReadyGate();
    gate.markReady();
    gate.reset();
    let result: boolean | null = null;
    void gate.wait(100).then((r) => (result = r));
    await vi.advanceTimersByTimeAsync(100);
    expect(result).toBe(false);
  });
});
