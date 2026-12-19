// WebSocket connection with auto-reconnect and exponential backoff,
// speaking JSON-RPC 2.0: requests go out (with a pending-promise map by
// id), notifications come in.
import {
  decodeNotification,
  encodeRequest,
  rpcId,
  type RpcNotification,
  type RpcRequest,
} from './api';

/**
 * Offline send queue cap. Chosen over "clear stale prompts on reconnect"
 * because a buffered prompt is the user's own input — silently discarding
 * typed text is worse than dropping a decade-old stale prompt. Overflow
 * drops the oldest with a console.warn.
 */
export const OFFLINE_QUEUE_CAP = 100;

export type NotificationHandler = (n: RpcNotification) => void;

export class Connection {
  private socket: WebSocket | null = null;
  private attempts = 0;
  private closed = false;
  private queue: string[] = [];
  /** Pending request promises keyed by JSON-RPC id; rejected if the
   * socket dies before the response arrives. */
  private pending = new Map<number, { resolve: (v: unknown) => void; reject: (e: Error) => void }>();
  /** Session ids marked attached; re-emitted on every (re)connect because
   * the server's subscription map is per-socket and dies with the old
   * socket. */
  private attachedSessions = new Set<string>();

  constructor(
    private url: string,
    private onNotification: NotificationHandler,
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
        socket.send(encodeRequest({ jsonrpc: '2.0', id: rpcId(), method: 'session/attach', params: { sessionId: sid } }));
      }
      for (const frame of this.queue) socket.send(frame);
      this.queue = [];
    };
    socket.onmessage = (ev: MessageEvent | { data: string }) => {
      let frame: ReturnType<typeof decodeNotification>;
      try {
        const v = JSON.parse(String(ev.data)) as { id?: unknown; method?: string };
        if (v.method === undefined && v.id !== undefined && v.id !== null) {
          // A response: settle the pending promise, never the handler.
          const key = Number(v.id);
          const p = this.pending.get(key);
          if (p) {
            this.pending.delete(key);
            if (v['error'] !== undefined) {
              const e = v['error'] as { message?: string };
              p.reject(new Error(e?.message ?? 'rpc error'));
            } else {
              p.resolve(v['result']);
            }
          }
          return;
        }
        frame = decodeNotification(String(ev.data));
      } catch {
        this.onNotification({ method: '_malformed' });
        return;
      }
      this.onNotification(frame);
    };
    socket.onclose = () => {
      this.onStatus?.(false);
      // Every in-flight request dies with the socket; reject so callers
      // do not hang forever.
      for (const [, p] of this.pending) p.reject(new Error('connection closed'));
      this.pending.clear();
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

  /** Send a JSON-RPC request; resolves with the result, rejects on an
   * error response or a dropped connection. */
  call<T = unknown>(method: string, params?: unknown): Promise<T> {
    const id = rpcId();
    const frame = encodeRequest({ jsonrpc: '2.0', id, method, params });
    if (this.socket?.readyState === WebSocket.OPEN) {
      return new Promise<T>((resolve, reject) => {
        this.pending.set(id, {
          resolve: resolve as (v: unknown) => void,
          reject,
        });
        this.socket!.send(frame);
      });
    }
    // Buffer raw frames while reconnecting so prompts survive a hub
    // restart; fire-and-forget (no pending promise — nothing to settle
    // if the response never comes). Drop the oldest beyond the cap.
    this.queue.push(frame);
    if (this.queue.length > OFFLINE_QUEUE_CAP) {
      this.queue.shift();
      console.warn(
        `offline queue overflow: dropped oldest frame (cap ${OFFLINE_QUEUE_CAP})`,
      );
    }
    return Promise.reject(new Error('connection offline; request queued'));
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

export type { RpcRequest };
