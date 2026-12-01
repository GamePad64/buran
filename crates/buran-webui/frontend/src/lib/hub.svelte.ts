// App-wide connection singleton: routes envelopes into the stores and
// exposes send helpers the components call.
import type { InEnvelope, PermissionRequestEnvelope, SessionUpdateEnvelope } from '$lib/api';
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
      (env) => {
        switch (env.type) {
          case 'sessions':
            sessions.replaceAll(env.sessions);
            break;
          case 'session_update':
            sessions.applyUpdate(env);
            this.applyUpdateToFeed(env);
            break;
          case 'permission_request':
            permission.open(env as PermissionRequestEnvelope);
            break;
          case 'permission_resolved':
            permission.resolveIf(env.request_id);
            break;
          case 'error':
            toast(env.message || 'session busy');
            break;
        }
      },
      (ok) => {
        this.connected = ok;
      },
    );
  }

  private applyUpdateToFeed(env: SessionUpdateEnvelope) {
    const kind = env['sessionUpdate'];
    const sid = env.session_id;
    if (typeof kind !== 'string') return;
    switch (kind) {
      case 'agent_message_chunk':
      case 'agent_thought_chunk': {
        const content = env['content'] as { type?: string; text?: string } | undefined;
        if (content?.type === 'text' && content.text) {
          feed.append(sid, { kind: 'text', text: content.text });
        }
        break;
      }
      case 'tool_call': {
        feed.append(sid, {
          kind: 'tool_call',
          text: String(env['title'] ?? 'tool call'),
          toolCall: env as unknown as Record<string, unknown>,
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

  send(env: InEnvelope) {
    this.conn?.send(env);
  }

  prompt(sessionId: string, text: string) {
    sessions.markTurning(sessionId);
    this.send({ type: 'prompt', session_id: sessionId, blocks: [{ type: 'text', text }] });
  }

  cancel(sessionId: string) {
    this.send({ type: 'cancel', session_id: sessionId });
  }

  attach(sessionId: string) {
    sessions.attach(sessionId);
    this.send({ type: 'attach', session_id: sessionId });
  }

  detach(sessionId: string) {
    sessions.detach(sessionId);
    this.send({ type: 'detach', session_id: sessionId });
  }

  newSession(cwd: string) {
    this.send({ type: 'new_session', cwd });
  }

  replyPermission(requestId: number, sessionId: string, outcome: unknown) {
    this.send({ type: 'permission', session_id: sessionId, request_id: requestId, outcome });
    permission.resolve();
  }

  /** Restore a dead session: attach, then the hub reloads its transcript. */
  restore(sessionId: string) {
    this.attach(sessionId);
    this.send({ type: 'prompt', session_id: sessionId, blocks: [{ type: 'text', text: '/load' }] });
  }
}

export const hub = new Hub();
