import { describe, expect, it } from 'vitest';
import { decode, encode, type InEnvelope } from './api';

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
