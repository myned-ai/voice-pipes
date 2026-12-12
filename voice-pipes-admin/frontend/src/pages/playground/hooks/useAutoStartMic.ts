import { useEffect, useRef } from "react";

/**
 * Start the microphone when a voice session becomes active, so the user can
 * speak without a second click.
 *
 * Once per session: after that the mic button is the user's, and a mic they
 * turned off stays off. A text session never starts it.
 */
export function useAutoStartMic(
  connected: boolean,
  voice: boolean,
  startMic: () => void | Promise<void>,
): void {
  const started = useRef(false);
  useEffect(() => {
    if (!connected) {
      started.current = false;
      return;
    }
    if (started.current || !voice) return;
    started.current = true;
    void startMic();
  }, [connected, voice, startMic]);
}
