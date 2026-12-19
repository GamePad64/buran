import { describe, expect, it } from 'vitest';
import { permission } from './permission.svelte';

const request = {
  method: 'permission/request' as const,
  params: {
    sessionId: 's1',
    request_id: 1,
    request: { options: [{ name: 'Allow', kind: 'allow_once' }] },
  },
};

describe('permission store', () => {
  it('open → resolve → null', () => {
    expect(permission.current).toBeNull();
    permission.open(request);
    expect(permission.current?.request_id).toBe(1);
    permission.resolve();
    expect(permission.current).toBeNull();
  });

  it('lifts options out of the nested request payload', () => {
    permission.open(request);
    expect(permission.current?.options[0]?.name).toBe('Allow');
    expect(permission.current?.sessionId).toBe('s1');
    permission.resolve();
  });

  it('resolveIf closes only the matching request', () => {
    permission.open(request);
    permission.resolveIf(999);
    expect(permission.current).not.toBeNull();
    permission.resolveIf(1);
    expect(permission.current).toBeNull();
  });

  it('a newer request replaces the older one', () => {
    permission.open(request);
    permission.open({
      method: 'permission/request',
      params: { ...request.params, request_id: 2 },
    });
    expect(permission.current?.request_id).toBe(2);
    permission.resolve();
  });

  it('normalizes a missing options array to empty', () => {
    permission.open({
      method: 'permission/request',
      params: { sessionId: 's1', request_id: 3 },
    });
    expect(permission.current?.options).toEqual([]);
    permission.resolve();
  });
});
