<script lang="ts">
  import { Textarea } from '$lib/components/ui/textarea';
  import { Button } from '$lib/components/ui/button';
  import { hub, toast } from '$lib/hub.svelte';
  import { sessions } from '$lib/stores/sessions.svelte';

  let { sessionId }: { sessionId: string } = $props();

  let text = $state('');
  const busy = $derived(sessions.byId[sessionId]?.state === 'turning');

  function send() {
    const body = text.trim();
    if (!body || busy) return;
    hub.prompt(sessionId, body);
    text = '';
  }

  function onKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      if (busy) {
        toast('session busy');
        return;
      }
      send();
    }
  }
</script>

<div class="flex items-end gap-2">
  <Textarea
    bind:value={text}
    onkeydown={onKeydown}
    placeholder={busy ? 'Session is turning…' : 'Type a prompt, Enter to send'}
    disabled={busy}
    data-testid="prompt-input"
  />
  <Button onclick={send} disabled={busy || text.trim().length === 0} data-testid="prompt-send">
    Send
  </Button>
  {#if busy}
    <Button variant="destructive" onclick={() => hub.cancel(sessionId)}>Cancel</Button>
  {/if}
</div>
