// Pending permission request: non-null while the modal is open.
import type { PermissionRequestEnvelope } from '$lib/api';

export type PendingPermission = PermissionRequestEnvelope & { options: NonNullable<PermissionRequestEnvelope['options']> };

class PermissionStore {
  current = $state<PendingPermission | null>(null);

  open(env: PermissionRequestEnvelope) {
    this.current = { ...env, options: env.options ?? [] };
  }

  /** Resolve locally (after sending the permission envelope). */
  resolve() {
    this.current = null;
  }

  /** Close only if `requestId` is still the open one. */
  resolveIf(requestId: number) {
    if (this.current?.request_id === requestId) this.current = null;
  }
}

export const permission = new PermissionStore();
