// WebSocket connection with auto-reconnect and exponential backoff.
import { decode, encode, type InEnvelope, type OutEnvelope } from './api';

export type ConnectionHandler = (env: OutEnvelope) => void;

export class Connection {
  private socket: WebSocket | null = null;
  private attempts = 0;
  private closed = false;
  private queue: InEnvelope[] = [];

  constructor(
    private url: string,
    private onEnvelope: ConnectionHandler,
    private onStatus?: (connected: boolean) => void,
  ) {
    this.connect();
  }

  private connect() {
    if (this.closed) return;
    const proto = location.protocol === 'https:' ? 'wss' : 'ws';
    this.socket = new WebSocket(`${proto}://${location.host}${this.url}`);
    this.socket.onopen = () => {
      this.attempts = 0;
      this.onStatus?.(true);
      // Flush anything queued while offline.
      for (const env of this.queue) this.send(env);
      this.queue = [];
    };
    this.socket.onmessage = (ev) => {
      try {
        this.onEnvelope(decode(String(ev.data)));
      } catch {
        this.onEnvelope({ type: 'error', message: 'malformed envelope' });
      }
    };
    this.socket.onclose = () => {
      this.onStatus?.(false);
      this.scheduleReconnect();
    };
    this.socket.onerror = () => this.socket?.close();
  }

  private scheduleReconnect() {
    if (this.closed) return;
    const delay = Math.min(500 * 2 ** this.attempts, 15_000);
    this.attempts += 1;
    setTimeout(() => this.connect(), delay);
  }

  send(env: InEnvelope) {
    if (this.socket?.readyState === WebSocket.OPEN) {
      this.socket.send(encode(env));
    } else {
      // Buffer while reconnecting so prompts survive a hub restart.
      this.queue.push(env);
    }
  }

  close() {
    this.closed = true;
    this.socket?.close();
  }
}
