/**
 * Holds back work that needs what the server says in `session_ready`
 * (the input rate it chose, above all) until that message has arrived.
 *
 * The session is "active" from the moment the socket connects, which is
 * before `session_ready`. A microphone started in that gap captures at the
 * rate the client proposed, and if the server lowered it the audio is sent
 * at the wrong rate for the whole session.
 */
export class SessionReadyGate {
  private ready = false;
  private waiters: Array<(ready: boolean) => void> = [];

  get isReady(): boolean {
    return this.ready;
  }

  /** A new connection: nothing is known yet. Anyone still waiting on the
   *  old one is released with `false`. */
  reset(): void {
    this.ready = false;
    this.release(false);
  }

  /** `session_ready` arrived. */
  markReady(): void {
    this.ready = true;
    this.release(true);
  }

  /**
   * Resolves `true` once `session_ready` has arrived, or `false` when the
   * wait ran out or the connection was replaced. The time limit is for a
   * server that never sends the message: the caller then goes on with what
   * it proposed.
   */
  wait(timeoutMs: number): Promise<boolean> {
    if (this.ready) return Promise.resolve(true);
    return new Promise<boolean>((resolve) => {
      const done = (ready: boolean) => {
        clearTimeout(timer);
        resolve(ready);
      };
      const timer = setTimeout(() => {
        this.waiters = this.waiters.filter((w) => w !== done);
        resolve(false);
      }, timeoutMs);
      this.waiters.push(done);
    });
  }

  private release(ready: boolean): void {
    const waiters = this.waiters;
    this.waiters = [];
    for (const w of waiters) w(ready);
  }
}
