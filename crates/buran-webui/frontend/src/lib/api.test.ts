import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  decodeNotification,
  encodeRequest,
  fetchQr,
  rpcId,
  type RpcRequest,
} from './api';

describe('JSON-RPC codec', () => {
  it('decodes a session/update notification', () => {
    const n = decodeNotification(
      '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk"}}}',
    );
    expect(n.method).toBe('session/update');
    const p = n as { params: { sessionId: string; update: Record<string, unknown> } };
    expect(p.params.sessionId).toBe('s1');
    expect(p.params.update.sessionUpdate).toBe('agent_message_chunk');
  });

  it('decodes a permission/request notification', () => {
    const n = decodeNotification(
      '{"jsonrpc":"2.0","method":"permission/request","params":{"sessionId":"s1","request_id":7,"request":{"options":[{"name":"Allow","kind":"allow_once"}]}}}',
    );
    expect(n.method).toBe('permission/request');
    const p = n as { params: { request_id: number; request: { options: { name: string }[] } } };
    expect(p.params.request_id).toBe(7);
    expect(p.params.request.options[0]?.name).toBe('Allow');
  });

  it('passes unknown methods through verbatim', () => {
    const n = decodeNotification('{"jsonrpc":"2.0","method":"_buran/sessionUpdated","params":{}}');
    expect(n.method).toBe('_buran/sessionUpdated');
  });

  it('wraps a response-looking frame as _unknown (no method)', () => {
    const n = decodeNotification('{"jsonrpc":"2.0","id":3,"result":null}');
    expect(n.method).toBe('_unknown');
  });

  it('roundtrips a request with jsonrpc envelope and camelCase params', () => {
    const req: RpcRequest = {
      jsonrpc: '2.0',
      id: rpcId(),
      method: 'session/prompt',
      params: { sessionId: 's1', blocks: [{ type: 'text', text: 'hi' }] },
    };
    expect(JSON.parse(encodeRequest(req))).toEqual({
      jsonrpc: '2.0',
      id: req.id,
      method: 'session/prompt',
      params: { sessionId: 's1', blocks: [{ type: 'text', text: 'hi' }] },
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
