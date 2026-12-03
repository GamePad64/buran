// WebSocket connection with auto-reconnect and exponential backoff.
import { decode, encode, type InEnvelope, type OutEnvelope } from './api';

/**
 * Offline send queue cap. Chosen over "clear stale prompts on reconnect"
 * because a buffered prompt is the user's own input — silently discarding
 * typed text is worse than dropping a decade-old stale prompt. Overflow
 * drops the oldest with a console.warn.
 */
export const OFFLINE_QUEUE_CAP = 100;

export type ConnectionHandler = (env: OutEnvelope) => void;

export class Connection {
  private socket: WebSocket | null = null;
  private attempts = 0;
  private closed = false;
  private queue: InEnvelope[] = [];
  /** Session ids marked attached; re-emitted on every (re)connect because
   * the server's subscription map is per-socket and dies with the old
   * socket. */
  private attachedSessions = new Set<string>();

  constructor(
    private url: string,
    private onEnvelope: ConnectionHandler,
    private onStatus?: (connected: boolean) => void,
    /** Injectable socket factory for tests; defaults to a browser WebSocket. */
    private openSocket?: () => FakeSocket,
  ) {
    this.connect();
  }

  /** Track attached sessions so reconnect can restore subscriptions. */
  markAttached(sessionId: string) {
    this.attachedSessions.add(sessionId);
  }

  markDetached(sessionId: string) {
    this.attachedSessions.delete(sessionId);
  }

  private connect() {
    if (this.closed) return;
    if (this.openSocket) {
      this.wire(this.openSocket());
      return;
    }
    const proto = location.protocol === 'https:' ? 'wss' : 'ws';
    this.wire(new WebSocket(`${proto}://${location.host}${this.url}`));
  }

  private wire(socket: WebSocket | FakeSocket) {
    this.socket = socket;
    socket.onopen = () => {
      this.attempts = 0;
      this.onStatus?.(true);
      // Server subscriptions are per-socket: re-attach everything first,
      // then flush anything queued while offline.
      for (const sid of this.attachedSessions) {
        socket.send(encode({ type: 'attach', session_id: sid }));
      }
      for (const env of this.queue) socket.send(encode(env));
      this.queue = [];
    };
    socket.onmessage = (ev: MessageEvent | { data: string }) => {
      try {
        this.onEnvelope(decode(String(ev.data)));
      } catch {
        this.onEnvelope({ type: 'error', message: 'malformed envelope' });
      }
    };
    socket.onclose = () => {
      this.onStatus?.(false);
      this.scheduleReconnect();
    };
    socket.onerror = () => socket.close();
  }

  private scheduleReconnect() {
    if (this.closed) return;
    const delay = Math.min(500 * 2 ** this.attempts, 15_000);
    this.attempts += 1;
    setTimeout(() => this.connect(), delay);
  }

  send(env: InEnvelope) {
    if (env.type === 'attach') this.markAttached(env.session_id);
    if (env.type === 'detach') this.markDetached(env.session_id);
    if (this.socket?.readyState === WebSocket.OPEN) {
      this.socket.send(encode(env));
    } else {
      // Buffer while reconnecting so prompts survive a hub restart;
      // drop the oldest beyond the cap (see OFFLINE_QUEUE_CAP).
      this.queue.push(env);
      if (this.queue.length > OFFLINE_QUEUE_CAP) {
        this.queue.shift();
        console.warn(
          `offline queue overflow: dropped oldest envelope (cap ${OFFLINE_QUEUE_CAP})`,
        );
      }
    }
  }

  close() {
    this.closed = true;
    this.socket?.close();
  }
}

/** Minimal socket shape Connection needs — the browser WebSocket and the
 * vitest fake both satisfy it. */
export type FakeSocket = {
  readyState: number;
  send(data: string): void;
  close(): void;
  onopen: (() => void) | null;
  onmessage: ((ev: { data: string }) => void) | null;
  onclose: (() => void) | null;
  onerror: (() => void) | null;
};
