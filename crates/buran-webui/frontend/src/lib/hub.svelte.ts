// App-wide connection singleton: routes JSON-RPC notifications into the
// stores and exposes send helpers the components call.
import type {
  PermissionRequestNotification,
  RpcNotification,
  RpcRequest,
} from '$lib/api';
import { Connection } from '$lib/connection';
import { feed } from '$lib/stores/feed.svelte';
import { permission } from '$lib/stores/permission.svelte';
import { sessions } from '$lib/stores/sessions.svelte';

export const toasts = $state<{ id: number; message: string }[]>([]);

let toastId = 0;
export function toast(message: string) {
  const id = ++toastId;
  toasts.push({ id, message });
  setTimeout(() => {
    const i = toasts.findIndex((t) => t.id === id);
    if (i >= 0) toasts.splice(i, 1);
  }, 4000);
}

class Hub {
  connected = $state(false);
  private conn: Connection | null = null;

  start() {
    if (this.conn) return;
    this.conn = new Connection(
      '/api/ws',
      (n) => {
        this.route(n);
      },
      (ok) => {
        this.connected = ok;
      },
    );
  }

  private route(n: RpcNotification) {
    switch (n.method) {
      case 'session/update': {
        const env = n as SessionUpdateLike;
        sessions.applyUpdate(env.params);
        this.applyUpdateToFeed(env.params);
        break;
      }
      case 'permission/request':
        permission.open(n as PermissionRequestNotification);
        break;
      case 'permission/resolved':
        permission.resolveIf((n as PermissionRequestNotification).params.request_id);
        break;
      case '_malformed':
        toast('malformed message from server');
        break;
    }
  }

  private applyUpdateToFeed(env: { sessionId: string; update: Record<string, unknown> }) {
    const kind = env.update['sessionUpdate'];
    const sid = env.sessionId;
    if (typeof kind !== 'string') return;
    switch (kind) {
      case 'agent_message_chunk':
      case 'agent_thought_chunk': {
        const content = env.update['content'] as { type?: string; text?: string } | undefined;
        if (content?.type === 'text' && content.text) {
          feed.append(sid, { kind: 'text', text: content.text });
        }
        break;
      }
      case 'tool_call': {
        feed.append(sid, {
          kind: 'tool_call',
          text: String(env.update['title'] ?? 'tool call'),
          toolCall: env.update,
        });
        break;
      }
      case 'stop':
      case 'done': {
        sessions.markIdle(sid);
        break;
      }
    }
  }

  private send(req: RpcRequest) {
    void this.conn?.call(req.method, req.params).catch((e) => toast(String(e.message ?? e)));
  }

  prompt(sessionId: string, text: string) {
    sessions.markTurning(sessionId);
    this.send({
      jsonrpc: '2.0',
      id: 0,
      method: 'session/prompt',
      params: { sessionId, blocks: [{ type: 'text', text }] },
    });
  }

  cancel(sessionId: string) {
    this.send({ jsonrpc: '2.0', id: 0, method: 'session/cancel', params: { sessionId } });
  }

  attach(sessionId: string) {
    sessions.attach(sessionId);
    this.conn?.markAttached(sessionId);
    this.send({ jsonrpc: '2.0', id: 0, method: 'session/attach', params: { sessionId } });
  }

  detach(sessionId: string) {
    sessions.detach(sessionId);
    this.conn?.markDetached(sessionId);
    this.send({ jsonrpc: '2.0', id: 0, method: 'session/detach', params: { sessionId } });
  }

  newSession(cwd: string) {
    void this.conn
      ?.call('session/new', { cwd })
      .then((result) => {
        const sid = (result as { sessionId?: string })?.sessionId;
        if (sid) {
          sessions.upsert({ session_id: sid, cwd });
          this.attach(sid);
        }
      })
      .catch((e) => toast(String(e.message ?? e)));
  }

  replyPermission(requestId: number, sessionId: string, outcome: unknown) {
    this.send({
      jsonrpc: '2.0',
      id: 0,
      method: 'permission/reply',
      params: { request_id: requestId, sessionId, outcome },
    });
    permission.resolve();
  }

  /** Restore a dead session: attach, then the hub reloads its transcript. */
  restore(sessionId: string) {
    this.attach(sessionId);
    this.send({
      jsonrpc: '2.0',
      id: 0,
      method: 'session/prompt',
      params: { sessionId, blocks: [{ type: 'text', text: '/load' }] },
    });
  }
}

/** Loosely typed view of the session/update notification params. */
type SessionUpdateLike = RpcNotification & {
  params: { sessionId: string; update: Record<string, unknown> };
};

export const hub = new Hub();
