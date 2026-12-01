import { describe, expect, it } from 'vitest';
import { permission } from './permission.svelte';

const request = {
  type: 'permission_request' as const,
  session_id: 's1',
  request_id: 1,
  options: [{ name: 'Allow', kind: 'allow_once' }],
};

describe('permission store', () => {
  it('open → resolve → null', () => {
    expect(permission.current).toBeNull();
    permission.open(request);
    expect(permission.current?.request_id).toBe(1);
    permission.resolve();
    expect(permission.current).toBeNull();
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
    permission.open({ ...request, request_id: 2 });
    expect(permission.current?.request_id).toBe(2);
    permission.resolve();
  });

  it('normalizes a missing options array to empty', () => {
    permission.open({ type: 'permission_request', session_id: 's1', request_id: 3 });
    expect(permission.current?.options).toEqual([]);
    permission.resolve();
  });
});
