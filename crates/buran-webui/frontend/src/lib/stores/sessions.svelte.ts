// Session list store: registry + client state (attached, turning, dead)
// and cwd/state filters.
import type { SessionInfo } from '$lib/api';

/** The params of a `session/update` notification (hub ACP update shape). */
export type SessionUpdateParams = { sessionId: string; update: Record<string, unknown> };

export type SessionState = 'idle' | 'turning' | 'dead';

export type ClientSession = SessionInfo & {
  state: SessionState;
  attached: boolean;
};

export const cwdFilter = $state({ value: '' });
export const stateFilter = $state<{ value: SessionState | 'all' }>({ value: 'all' });

class SessionsStore {
  byId = $state<Record<string, ClientSession>>({});

  upsert(info: SessionInfo) {
    const existing = this.byId[info.session_id];
    this.byId[info.session_id] = {
      ...info,
      state: existing?.state ?? 'idle',
      attached: existing?.attached ?? false,
    };
  }

  replaceAll(sessions: SessionInfo[]) {
    const next: Record<string, ClientSession> = {};
    for (const info of sessions) {
      next[info.session_id] = this.byId[info.session_id] ?? {
        ...info,
        state: 'idle' as const,
        attached: false,
      };
    }
    this.byId = next;
  }

  markTurning(sessionId: string) {
    const s = this.byId[sessionId];
    if (s) s.state = 'turning';
  }

  markIdle(sessionId: string) {
    const s = this.byId[sessionId];
    if (s) s.state = 'idle';
  }

  /** A session/update notification with a `stop` completion marks the
   * turn done. */
  applyUpdate(params: SessionUpdateParams) {
    const kind = params.update['sessionUpdate'];
    const s = this.byId[params.sessionId];
    if (!s) return;
    if (kind === 'agent_message_chunk' || kind === 'agent_thought_chunk') {
      s.state = 'turning';
    } else if (kind === 'stop' || kind === 'done') {
      s.state = 'idle';
    }
  }

  attach(sessionId: string) {
    const s = this.byId[sessionId];
    if (s) s.attached = true;
  }

  detach(sessionId: string) {
    const s = this.byId[sessionId];
    if (s) s.attached = false;
  }

  get filtered(): ClientSession[] {
    return Object.values(this.byId).filter((s) => {
      if (cwdFilter.value && !s.cwd.includes(cwdFilter.value)) return false;
      if (stateFilter.value !== 'all' && s.state !== stateFilter.value) return false;
      return true;
    });
  }

  /** Grouped by cwd for the dashboard cards. */
  get groupedByCwd(): Map<string, ClientSession[]> {
    const map = new Map<string, ClientSession[]>();
    for (const s of this.filtered) {
      const list = map.get(s.cwd) ?? [];
      list.push(s);
      map.set(s.cwd, list);
    }
    return map;
  }
}

export const sessions = new SessionsStore();
