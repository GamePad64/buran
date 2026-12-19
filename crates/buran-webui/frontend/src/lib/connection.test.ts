// @vitest-environment node
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Connection, OFFLINE_QUEUE_CAP, type FakeSocket } from './connection';

/** Deterministic fake socket harness: no timers needed — tests trigger
 * onopen/onclose directly. */
function makeHarness() {
  const sockets: FakeSocket[] = [];
  const factory = () => {
    const s = {
      // CONNECTING until onopen fires, matching a real WebSocket.
      readyState: 0,
      sent: [] as string[],
      send(data: string) {
        (s.sent as string[]).push(data);
      },
      close() {},
      open() {
        s.readyState = 1;
        s.onopen?.();
      },
    } as FakeSocket & { sent: string[]; open(): void };
    sockets.push(s);
    return s;
  };
  return { sockets, factory };
}

/** Parse the last attach frames a socket sent, extracting sessionIds. */
function attachIds(socket: FakeSocket): string[] {
  return socket.sent
    .map((t) => JSON.parse(t))
    .filter((f) => f.method === 'session/attach')
    .map((f) => f.params.sessionId)
    .sort();
}

describe('Connection reconnect', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(console, 'warn').mockImplementation(() => {});
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  /** Backoff schedule fires reconnect via setTimeout; run it now. */
  function reconnect() {
    vi.advanceTimersByTime(15_000);
  }

  it('re-emits attach for every attached session on reconnect', () => {
    const { sockets, factory } = makeHarness();
    const conn = new Connection('/api/ws', () => {}, undefined, factory);

    const first = sockets[0];
    first.open();
    conn.markAttached('s1');
    conn.markAttached('s2');

    // Drop the socket: server subscription state dies with it.
    first.onclose?.();
    reconnect();
    const second = sockets[1];
    expect(second).toBeTruthy();
    second.open();

    // Both sessions must be re-attached on the new socket.
    expect(attachIds(second)).toEqual(['s1', 's2']);
  });

  it('does not re-attach a session detached before reconnect', () => {
    const { sockets, factory } = makeHarness();
    const conn = new Connection('/api/ws', () => {}, undefined, factory);
    sockets[0].open();
    conn.markAttached('s1');
    conn.markDetached('s1');
    sockets[0].onclose?.();
    reconnect();
    sockets[1].open();
    expect(attachIds(sockets[1])).toEqual([]);
  });

  it('flushes queued requests after re-attaching on reconnect', () => {
    const { sockets, factory } = makeHarness();
    const conn = new Connection('/api/ws', () => {}, undefined, factory);
    sockets[0].open();
    conn.markAttached('s1');
    sockets[0].onclose?.();
    reconnect();
    conn.call('session/prompt', { sessionId: 's1', blocks: [{ type: 'text', text: 'hi' }] }).catch(
      () => {},
    );
    const second = sockets[1];
    second.open();
    const parsed = second.sent.map((t) => JSON.parse(t));
    // Re-attach first, queued prompt second.
    expect(parsed[0].method).toBe('session/attach');
    expect(parsed[0].params.sessionId).toBe('s1');
    expect(parsed[1].method).toBe('session/prompt');
  });

  it('bounds the offline queue, dropping the oldest', () => {
    const { sockets, factory } = makeHarness();
    const conn = new Connection('/api/ws', () => {}, undefined, factory);
    // Never open the socket: everything queues (each call rejects).
    for (let i = 0; i < OFFLINE_QUEUE_CAP + 5; i++) {
      conn.call('session/prompt', {
        sessionId: 's1',
        blocks: [{ type: 'text', text: String(i) }],
      }).catch(() => {});
    }
    sockets[0].open();
    const prompts = sockets[0].sent
      .map((t) => JSON.parse(t))
      .filter((f) => f.method === 'session/prompt');
    expect(prompts.length).toBe(OFFLINE_QUEUE_CAP);
    expect(prompts[0].params.blocks[0].text).toBe('5'); // oldest five dropped
    expect(prompts.at(-1)?.params.blocks[0].text).toBe(String(OFFLINE_QUEUE_CAP + 4));
    expect(console.warn).toHaveBeenCalled();
  });

  it('settles a pending call on an ok response', async () => {
    const { sockets, factory } = makeHarness();
    const received: unknown[] = [];
    const conn = new Connection('/api/ws', (n) => received.push(n), undefined, factory);
    const socket = sockets[0];
    socket.open();
    const p = conn.call<{ sessionId: string }>('session/new', { cwd: '/tmp/proj' });
    const sent = JSON.parse(socket.sent[0]);
    // The wire frame is a well-formed JSON-RPC request.
    expect(sent.jsonrpc).toBe('2.0');
    expect(sent.method).toBe('session/new');
    socket.onmessage?.({ data: JSON.stringify({ jsonrpc: '2.0', id: sent.id, result: { sessionId: 'new-1' } }) });
    await expect(p).resolves.toEqual({ sessionId: 'new-1' });
    // The response never reached the notification handler.
    expect(received).toEqual([]);
  });

  it('rejects a pending call on an error response', async () => {
    const { sockets, factory } = makeHarness();
    const conn = new Connection('/api/ws', () => {}, undefined, factory);
    const socket = sockets[0];
    socket.open();
    const p = conn.call('bogus/method');
    const sent = JSON.parse(socket.sent[0]);
    socket.onmessage?.({
      data: JSON.stringify({ jsonrpc: '2.0', id: sent.id, error: { code: -32601, message: 'method not found' } }),
    });
    await expect(p).rejects.toThrow('method not found');
  });

  it('rejects in-flight calls when the socket drops', async () => {
    const { sockets, factory } = makeHarness();
    const conn = new Connection('/api/ws', () => {}, undefined, factory);
    const socket = sockets[0];
    socket.open();
    const p = conn.call('session/prompt', { sessionId: 's1' });
    socket.onclose?.();
    await expect(p).rejects.toThrow('connection closed');
  });

  it('routes notifications to the handler, not the pending map', () => {
    const { sockets, factory } = makeHarness();
    const notes: string[] = [];
    const conn = new Connection('/api/ws', (n) => notes.push(n.method), undefined, factory);
    const socket = sockets[0];
    socket.open();
    socket.onmessage?.({
      data: JSON.stringify({ jsonrpc: '2.0', method: 'session/update', params: { sessionId: 's1' } }),
    });
    expect(notes).toEqual(['session/update']);
  });
});
