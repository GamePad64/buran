<script lang="ts">
  import * as Dialog from '$lib/components/ui/dialog';
  import { Button } from '$lib/components/ui/button';
  import { Input } from '$lib/components/ui/input';
  import { hub, toast } from '$lib/hub.svelte';
  import { sessions } from '$lib/stores/sessions.svelte';

  let open = $state(false);
  let cwd = $state('');

  // Server-validated: the hub replies with a sessions envelope carrying the
  // fresh session (or an error envelope on a bad cwd). We watch for a new
  // session appearing after submit and close the dialog on success.
  const knownIds = $derived(Object.keys(sessions.byId));
  let snapshot: string[] = [];
  let awaiting = false;

  $effect(() => {
    if (!awaiting) return;
    const added = knownIds.find((id) => !snapshot.includes(id));
    if (added) {
      awaiting = false;
      open = false;
      hub.attach(added);
    }
  });

  function submit() {
    const dir = cwd.trim();
    if (!dir) return;
    snapshot = [...knownIds];
    awaiting = true;
    hub.newSession(dir);
    // If nothing lands shortly, the hub rejected the cwd (error toast).
    setTimeout(() => {
      if (awaiting) {
        awaiting = false;
        toast('failed to create session (check the path on the server)');
      }
    }, 3000);
  }
</script>

<Dialog.Root bind:open>
  <Dialog.Trigger>
    {#snippet child({ props })}
      <Button {...props} data-testid="new-session">New session</Button>
    {/snippet}
  </Dialog.Trigger>
  <Dialog.Content>
    <Dialog.Header>
      <Dialog.Title>New session</Dialog.Title>
      <Dialog.Description>Working directory on the server (validated by the hub).</Dialog.Description>
    </Dialog.Header>
    <div class="flex gap-2">
      <Input bind:value={cwd} placeholder="/path/to/project" data-testid="new-session-cwd" />
      <Button onclick={submit}>Create</Button>
    </div>
  </Dialog.Content>
</Dialog.Root>
