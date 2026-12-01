import { describe, expect, it } from 'vitest';
import { FEED_CAP, FeedStore } from './feed.svelte';

describe('feed store', () => {
  it('appends with monotonic sequence numbers', () => {
    const f = new FeedStore();
    f.append('s1', { kind: 'text', text: 'a' });
    f.append('s1', { kind: 'text', text: 'b' });
    const entries = f.entries('s1');
    expect(entries.map((e) => e.text)).toEqual(['a', 'b']);
    expect(entries[0].seq).toBeLessThan(entries[1].seq);
  });

  it('keeps per-session buffers independent', () => {
    const f = new FeedStore();
    f.append('s1', { kind: 'text', text: 'x' });
    f.append('s2', { kind: 'text', text: 'y' });
    expect(f.entries('s1').map((e) => e.text)).toEqual(['x']);
    expect(f.entries('s2').map((e) => e.text)).toEqual(['y']);
  });

  it('trims to the 500-entry ring buffer cap', () => {
    const f = new FeedStore();
    for (let i = 0; i < FEED_CAP + 20; i++) {
      f.append('s1', { kind: 'text', text: String(i) });
    }
    const entries = f.entries('s1');
    expect(entries.length).toBe(FEED_CAP);
    // Oldest dropped, newest retained.
    expect(entries[0].text).toBe('20');
    expect(entries.at(-1)?.text).toBe(String(FEED_CAP + 19));
  });

  it('clear empties a session buffer', () => {
    const f = new FeedStore();
    f.append('s1', { kind: 'text', text: 'x' });
    f.clear('s1');
    expect(f.entries('s1')).toEqual([]);
  });
});
