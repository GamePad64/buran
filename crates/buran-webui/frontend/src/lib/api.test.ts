import { afterEach, describe, expect, it, vi } from 'vitest';
import { decode, encode, fetchQr, type InEnvelope } from './api';

describe('envelope codec', () => {
  it('decodes a session_update with flattened payload', () => {
    const env = decode('{"type":"session_update","session_id":"s1","sessionUpdate":"agent_message_chunk"}');
    expect(env.type).toBe('session_update');
    if (env.type === 'session_update') {
      expect(env.session_id).toBe('s1');
      expect(env.sessionUpdate).toBe('agent_message_chunk');
    }
  });

  it('decodes a permission_request with options', () => {
    const env = decode(
      '{"type":"permission_request","session_id":"s1","request_id":7,"options":[{"name":"Allow","kind":"allow_once"}]}',
    );
    expect(env.type).toBe('permission_request');
    if (env.type === 'permission_request') {
      expect(env.request_id).toBe(7);
      expect(env.options?.[0]?.name).toBe('Allow');
    }
  });

  it('decodes sessions list', () => {
    const env = decode('{"type":"sessions","sessions":[{"session_id":"a","cwd":"/tmp"}]}');
    expect(env.type).toBe('sessions');
  });

  it('turns unknown types into an error envelope', () => {
    const env = decode('{"type":"hover","x":1}');
    expect(env).toEqual({ type: 'error', message: expect.stringContaining('hover') });
  });

  it('roundtrips an inbound prompt in snake_case', () => {
    const inbound: InEnvelope = {
      type: 'prompt',
      session_id: 's1',
      blocks: [{ type: 'text', text: 'hi' }],
    };
    expect(JSON.parse(encode(inbound))).toEqual({
      type: 'prompt',
      session_id: 's1',
      blocks: [{ type: 'text', text: 'hi' }],
    });
  });
});

describe('fetchQr', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('decodes an SVG payload', async () => {
    const svg = '<svg xmlns="http://www.w3.org/2000/svg"><path d="M0,0h1v1h-1z"/></svg>';
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(
      new Response(svg, { status: 200, headers: { 'content-type': 'image/svg+xml' } }),
    ));
    const qr = await fetchQr('sekrit');
    expect(qr).not.toBeNull();
    expect(qr?.svg.startsWith('<svg')).toBe(true);
    expect(qr?.name).toBe('buran-hub');
  });

  it('sends the token as a query parameter', async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response('<svg/>', { status: 200 }),
    );
    vi.stubGlobal('fetch', fetchMock);
    await fetchQr('s k/rit');
    expect(fetchMock.mock.calls[0]?.[0]).toBe('/api/qr?token=s%20k%2Frit');
  });

  it('returns null on 404 (connectome off)', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response('nope', { status: 404 })));
    expect(await fetchQr()).toBeNull();
  });

  it('throws on a non-SVG 200', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response('oops', { status: 200 })));
    await expect(fetchQr()).rejects.toThrow('non-SVG');
  });
});
