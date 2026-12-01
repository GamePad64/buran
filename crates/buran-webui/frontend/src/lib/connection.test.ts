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
    conn.send({ type: 'attach', session_id: 's1' });
    conn.send({ type: 'attach', session_id: 's2' });
    const attachCount = first.sent.filter((t) => t.includes('"attach"')).length;
    // Explicit attach sends go out directly (socket open), plus none extra.
    expect(attachCount).toBe(2);

    // Drop the socket: server subscription state dies with it.
    first.onclose?.();
    reconnect();
    const second = sockets[1];
    expect(second).toBeTruthy();
    second.open();

    // Both sessions must be re-attached on the new socket.
    const reattached = second.sent
      .filter((t) => t.includes('"attach"'))
      .map((t) => JSON.parse(t).session_id)
      .sort();
    expect(reattached).toEqual(['s1', 's2']);
  });

  it('does not re-attach a session detached before reconnect', () => {
    const { sockets, factory } = makeHarness();
    const conn = new Connection('/api/ws', () => {}, undefined, factory);
    sockets[0].open();
    conn.send({ type: 'attach', session_id: 's1' });
    conn.send({ type: 'detach', session_id: 's1' });
    sockets[0].onclose?.();
    reconnect();
    sockets[1].open();
    expect(sockets[1].sent.some((t) => t.includes('"attach"'))).toBe(false);
  });

  it('flushes queued envelopes after re-attaching on reconnect', () => {
    const { sockets, factory } = makeHarness();
    const conn = new Connection('/api/ws', () => {}, undefined, factory);
    sockets[0].open();
    conn.send({ type: 'attach', session_id: 's1' });
    sockets[0].onclose?.();
    reconnect();
    conn.send({ type: 'prompt', session_id: 's1', blocks: [{ type: 'text', text: 'hi' }] });
    const second = sockets[1];
    second.open();
    const parsed = second.sent.map((t) => JSON.parse(t));
    // Re-attach first, queued prompt second.
    expect(parsed[0]).toEqual({ type: 'attach', session_id: 's1' });
    expect(parsed[1].type).toBe('prompt');
  });

  it('bounds the offline queue, dropping the oldest', () => {
    const { sockets, factory } = makeHarness();
    const conn = new Connection('/api/ws', () => {}, undefined, factory);
    // Never open the socket: everything queues.
    for (let i = 0; i < OFFLINE_QUEUE_CAP + 5; i++) {
      conn.send({
        type: 'prompt',
        session_id: 's1',
        blocks: [{ type: 'text', text: String(i) }],
      });
    }
    sockets[0].open();
    const prompts = sockets[0].sent
      .map((t) => JSON.parse(t))
      .filter((e) => e.type === 'prompt');
    expect(prompts.length).toBe(OFFLINE_QUEUE_CAP);
    expect(prompts[0].blocks[0].text).toBe('5'); // oldest five dropped
    expect(prompts.at(-1)?.blocks[0].text).toBe(String(OFFLINE_QUEUE_CAP + 4));
    expect(console.warn).toHaveBeenCalled();
  });
});
