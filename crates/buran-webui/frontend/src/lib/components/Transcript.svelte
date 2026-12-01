<script lang="ts">
  import { marked } from 'marked';
  import { feed, type FeedEntry } from '$lib/stores/feed.svelte';

  let { sessionId }: { sessionId: string } = $props();

  const entries = $derived(feed.entries(sessionId));

  function render(text: string): string {
    return marked.parse(text, { async: false }) as string;
  }
</script>

<div class="flex flex-col gap-3 overflow-y-auto" data-testid="transcript">
  {#each entries as e (e.seq)}
    {#if e.kind === 'text'}
      {@html render(e.text)}
    {:else if e.kind === 'tool_call'}
      <details class="rounded border text-sm">
        <summary class="cursor-pointer px-2 py-1 text-muted-foreground">
          Tool call: {e.text}
        </summary>
        <pre class="overflow-x-auto px-2 pb-2 text-xs">{JSON.stringify(e.toolCall, null, 2)}</pre>
      </details>
    {:else}
      <p class="text-xs text-muted-foreground">{e.text}</p>
    {/if}
  {/each}
  {#if entries.length === 0}
    <p class="text-sm text-muted-foreground" data-testid="transcript-empty">
      No transcript yet — attach to a session and send a prompt.
    </p>
  {/if}
</div>
