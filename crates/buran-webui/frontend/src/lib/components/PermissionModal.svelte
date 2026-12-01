<script lang="ts">
  import * as Dialog from '$lib/components/ui/dialog';
  import { Button } from '$lib/components/ui/button';
  import { permission } from '$lib/stores/permission.svelte';
  import { hub } from '$lib/hub.svelte';

  const open = $derived(permission.current !== null);
  const req = $derived(permission.current);
</script>

<Dialog.Root {open} onOpenChange={(v) => { if (!v) return; }}>
  <Dialog.Content>
    <Dialog.Header>
      <Dialog.Title>Permission requested</Dialog.Title>
      <Dialog.Description>
        {req ? `Session ${req.session_id} requests permission.` : ''}
      </Dialog.Description>
    </Dialog.Header>
    {#if req}
      <div class="flex flex-wrap gap-2">
        {#each req.options as opt, i (i)}
          <Button
            data-testid="permission-option"
            onclick={() => hub.replyPermission(req.request_id, req.session_id, opt)}
          >
            {opt.name ?? opt.kind ?? JSON.stringify(opt)}
          </Button>
        {/each}
        {#if req.options.length === 0}
          <Button onclick={() => hub.replyPermission(req.request_id, req.session_id, { outcome: 'denied' })}>
            Deny
          </Button>
        {/if}
      </div>
    {/if}
  </Dialog.Content>
</Dialog.Root>
