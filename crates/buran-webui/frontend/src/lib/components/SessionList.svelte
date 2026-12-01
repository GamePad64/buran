<script lang="ts">
  import { Badge } from '$lib/components/ui/badge';
  import { Card, CardContent, CardHeader, CardTitle } from '$lib/components/ui/card';
  import { Button } from '$lib/components/ui/button';
  import type { ClientSession } from '$lib/stores/sessions.svelte';
  import { hub } from '$lib/hub.svelte';

  let { groups }: { groups: Map<string, ClientSession[]> } = $props();

  const stateVariant: Record<ClientSession['state'], 'default' | 'secondary' | 'destructive'> = {
    idle: 'secondary',
    turning: 'default',
    dead: 'destructive',
  };

  function label(s: ClientSession): string {
    return s.state === 'turning' ? 'Turning' : s.state === 'dead' ? 'Dead' : 'Idle';
  }
</script>

<div class="flex flex-col gap-4">
  {#each groups.entries() as [cwd, list] (cwd)}
    <Card>
      <CardHeader>
        <CardTitle class="text-sm font-medium break-all">{cwd}</CardTitle>
      </CardHeader>
      <CardContent class="flex flex-col gap-2">
        {#each list as s (s.session_id)}
          <div class="flex items-center gap-2">
            <Badge variant={stateVariant[s.state]}>{label(s)}</Badge>
            <span class="font-mono text-xs text-muted-foreground truncate flex-1">
              {s.session_id}
            </span>
            {#if !s.attached}
              <Button size="sm" variant="outline" onclick={() => hub.attach(s.session_id)}>
                Attach
              </Button>
            {:else}
              <Button size="sm" variant="ghost" onclick={() => hub.detach(s.session_id)}>
                Detach
              </Button>
            {/if}
            {#if s.state === 'dead'}
              <Button size="sm" onclick={() => hub.restore(s.session_id)}>Restore</Button>
            {/if}
          </div>
        {/each}
      </CardContent>
    </Card>
  {/each}
  {#if groups.size === 0}
    <p class="text-sm text-muted-foreground">No sessions match the filters.</p>
  {/if}
</div>
