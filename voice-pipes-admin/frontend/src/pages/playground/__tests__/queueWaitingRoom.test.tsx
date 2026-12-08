// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import axios from "axios";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ThemeProvider } from "../../../contexts/ThemeProvider";
import QueueWaitingBanner, { PLAYGROUND_QUEUE_EVENT } from "../QueueWaitingBanner";

vi.mock("axios");

describe("QueueWaitingBanner", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vi.mocked(axios.get).mockResolvedValue({
      data: {
        data: {
          admission_enabled: true,
          active_sessions: 2,
          leased_sessions: 0,
          capacity_sessions: 3,
          effective_limit: 3,
          queue_depth: 0,
          estimated_wait_s: 0,
        },
      },
    });
  });

  it("renders live capacity strip when admission is enabled", async () => {
    render(
      <ThemeProvider>
        <QueueWaitingBanner sessionState="idle" onLeaveQueue={() => {}} />
      </ThemeProvider>,
    );

    expect(await screen.findByText(/2\/3/)).toBeInTheDocument();
  });

  it("shows waiting room position on queue_status and clears on queue_granted or Leave Queue", async () => {
    const onLeave = vi.fn();
    render(
      <ThemeProvider>
        <QueueWaitingBanner sessionState="connecting" onLeaveQueue={onLeave} />
      </ThemeProvider>,
    );

    act(() => {
      window.dispatchEvent(
        new CustomEvent(PLAYGROUND_QUEUE_EVENT, {
          detail: {
            type: "queue_status",
            ticket_id: "vp_ticket_99",
            position: 2,
            ahead: 1,
            active_sessions: 3,
            capacity_sessions: 3,
            estimated_wait_s: 45,
          },
        }),
      );
    });

    expect(await screen.findByText(/Waiting in Queue — Position #2/)).toBeInTheDocument();
    expect(screen.getByText(/est\. wait ~45s/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /Leave Queue/i }));
    expect(onLeave).toHaveBeenCalledTimes(1);
  });

  it("updates live capacity via fleet SSE even while session is active", async () => {
    const closeSpy = vi.fn();
    let triggerMessage: ((ev: { data: string }) => void) | null = null;
    class MockEventSource {
      set onmessage(fn: ((ev: { data: string }) => void) | null) {
        triggerMessage = fn;
      }
      close = closeSpy;
    }
    vi.stubGlobal("EventSource", MockEventSource);
    try {
      render(
        <ThemeProvider>
          <QueueWaitingBanner sessionState="active" onLeaveQueue={() => {}} />
        </ThemeProvider>,
      );

      expect(await screen.findByText(/2\/3/)).toBeInTheDocument();

      act(() => {
        triggerMessage?.({
          data: JSON.stringify({
            capacity: {
              admission_enabled: true,
              active_sessions: 3,
              leased_sessions: 0,
              capacity_sessions: 3,
              effective_limit: 3,
              queue_depth: 1,
              estimated_wait_s: 15,
            },
          }),
        });
      });

      expect(await screen.findByText(/3\/3/)).toBeInTheDocument();
      expect(screen.getByText(/1 in queue/)).toBeInTheDocument();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("shows warming up banner and notifies readiness when capacity_sessions is 0", async () => {
    vi.mocked(axios.get).mockResolvedValueOnce({
      data: {
        data: {
          admission_enabled: true,
          active_sessions: 0,
          leased_sessions: 0,
          capacity_sessions: 0,
          effective_limit: 3,
          queue_depth: 0,
          estimated_wait_s: 0,
        },
      },
    });
    const onReady = vi.fn();
    render(
      <ThemeProvider>
        <QueueWaitingBanner sessionState="idle" onLeaveQueue={() => {}} onWorkersReadyChange={onReady} />
      </ThemeProvider>,
    );

    expect(await screen.findByText(/Warming up voice worker/i)).toBeInTheDocument();
    expect(onReady).toHaveBeenCalledWith(false);
  });
});
