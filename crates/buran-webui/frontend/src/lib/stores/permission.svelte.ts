// Pending permission request: non-null while the modal is open.
import type { PermissionRequestNotification } from '$lib/api';

export type PendingPermission = PermissionRequestNotification['params'] & {
  options: { name?: string; kind?: string; [key: string]: unknown }[];
};

class PermissionStore {
  current = $state<PendingPermission | null>(null);

  open(n: PermissionRequestNotification) {
    const req = n.params.request ?? {};
    this.current = {
      ...(req as PendingPermission),
      sessionId: n.params.sessionId,
      request_id: n.params.request_id,
      options: (req['options'] as PendingPermission['options']) ?? [],
    };
  }

  /** Resolve locally (after sending the permission reply). */
  resolve() {
    this.current = null;
  }

  /** Close only if `requestId` is still the open one. */
  resolveIf(requestId: number) {
    if (this.current?.request_id === requestId) this.current = null;
  }
}

export const permission = new PermissionStore();
