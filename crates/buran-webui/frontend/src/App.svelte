<script lang="ts">
  import { onMount } from 'svelte';
  import { Button } from '$lib/components/ui/button';
  import { Input } from '$lib/components/ui/input';
  import ConnectDialog from '$lib/components/ConnectDialog.svelte';
  import NewSessionDialog from '$lib/components/NewSessionDialog.svelte';
  import PermissionModal from '$lib/components/PermissionModal.svelte';
  import PromptBox from '$lib/components/PromptBox.svelte';
  import SessionList from '$lib/components/SessionList.svelte';
  import Transcript from '$lib/components/Transcript.svelte';
  import { hub, toasts } from '$lib/hub.svelte';
  import { cwdFilter, sessions, stateFilter, type SessionState } from '$lib/stores/sessions.svelte';

  onMount(() => hub.start());

  let selected = $state<string | null>(null);

  const states: (SessionState | 'all')[] = ['all', 'idle', 'turning', 'dead'];
  const selectedSession = $derived(selected ? sessions.byId[selected] : null);
</script>

<div class="mx-auto flex h-screen max-w-6xl flex-col gap-4 p-4">
  <header class="flex items-center gap-3">
    <h1 class="text-lg font-semibold">buran</h1>
    <span
      class="text-xs {hub.connected ? 'text-green-600' : 'text-red-600'}"
      data-testid="conn-status"
    >
      {hub.connected ? 'connected' : 'reconnecting…'}
    </span>
    <div class="ml-auto flex items-center gap-2">
      <Input
        class="w-48"
        placeholder="filter by cwd"
        bind:value={cwdFilter.value}
        data-testid="cwd-filter"
      />
      <div class="flex gap-1">
        {#each states as s (s)}
          <Button
            size="sm"
            variant={stateFilter.value === s ? 'default' : 'ghost'}
            onclick={() => (stateFilter.value = s)}
          >
            {s}
          </Button>
        {/each}
      </div>
      <NewSessionDialog />
      <ConnectDialog />
    </div>
  </header>

  <div class="grid min-h-0 flex-1 grid-cols-[minmax(280px,1fr)_2fr] gap-4">
    <div class="min-h-0 overflow-y-auto" data-testid="session-list">
      <SessionList groups={sessions.groupedByCwd} />
    </div>
    <div class="flex min-h-0 flex-col gap-3 rounded-lg border p-3">
      {#if selectedSession}
        <div class="text-xs text-muted-foreground font-mono">{selectedSession.session_id}</div>
        <Transcript sessionId={selectedSession.session_id} />
        <PromptBox sessionId={selectedSession.session_id} />
      {:else}
        <p class="text-sm text-muted-foreground">Select a session.</p>
      {/if}
    </div>
  </div>

  <PermissionModal />

  <div class="flex flex-col gap-1" data-testid="toasts">
    {#each toasts as t (t.id)}
      <div class="rounded border bg-destructive/10 px-3 py-1 text-sm text-destructive">
        {t.message}
      </div>
    {/each}
  </div>
</div>
