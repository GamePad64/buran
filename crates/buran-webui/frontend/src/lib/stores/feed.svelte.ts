// Per-session transcript feed: ring buffer capped at 500 entries.
export type FeedEntry = {
  /** Monotonic per-session sequence for ordering. */
  seq: number;
  kind: 'text' | 'tool_call' | 'system';
  text: string;
  /** Tool-call payload, if kind === 'tool_call'. */
  toolCall?: Record<string, unknown>;
};

export const FEED_CAP = 500;

export class FeedStore {
  private buffers = $state<Record<string, FeedEntry[]>>({});
  private seqs = new Map<string, number>();

  append(sessionId: string, entry: Omit<FeedEntry, 'seq'>) {
    const seq = (this.seqs.get(sessionId) ?? 0) + 1;
    this.seqs.set(sessionId, seq);
    const buf = this.buffers[sessionId] ?? [];
    buf.push({ ...entry, seq });
    // Ring-buffer trim: drop the oldest beyond the cap.
    this.buffers[sessionId] = buf.length > FEED_CAP ? buf.slice(buf.length - FEED_CAP) : buf;
  }

  /** Entries for the transcript pane, oldest first. */
  entries(sessionId: string): FeedEntry[] {
    return this.buffers[sessionId] ?? [];
  }

  clear(sessionId: string) {
    delete this.buffers[sessionId];
  }
}

export const feed = new FeedStore();
