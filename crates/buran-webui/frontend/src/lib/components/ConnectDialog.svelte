<script lang="ts">
  import * as Dialog from '$lib/components/ui/dialog';
  import { Button } from '$lib/components/ui/button';
  import { fetchQr, type QrPayload } from '$lib/api';

  let open = $state(false);
  let qr = $state<QrPayload | null>(null);
  let loading = $state(false);
  let unavailable = $state(false);

  // Fetch when the dialog opens (token came through the page URL once; the
  // api layer re-sends it — here we rely on the browser session, which
  // already passed token-gated calls to reach this page).
  async function load() {
    loading = true;
    unavailable = false;
    qr = null;
    try {
      qr = await fetchQr();
      if (qr === null) unavailable = true;
    } catch {
      unavailable = true;
    } finally {
      loading = false;
    }
  }

  const opened = $derived(open);
  $effect(() => {
    if (opened && !qr && !loading && !unavailable) void load();
  });
</script>

<Dialog.Root bind:open>
  <Dialog.Trigger>
    {#snippet child({ props })}
      <Button {...props} variant="outline" data-testid="connect-dialog">Connect</Button>
    {/snippet}
  </Dialog.Trigger>
  <Dialog.Content data-testid="connect-dialog-content">
    <Dialog.Header>
      <Dialog.Title>Connect another device</Dialog.Title>
      <Dialog.Description>
        Scan this QR with the buran client to attach to this hub over the
        connectome. The link contains the hub's first-contact secret.
      </Dialog.Description>
    </Dialog.Header>
    {#if loading}
      <p class="text-sm text-muted-foreground" data-testid="qr-loading">loading…</p>
    {:else if qr}
      <div class="mx-auto w-fit bg-white p-2" data-testid="qr-svg">
        {@html qr.svg}
      </div>
    {:else if unavailable}
      <p class="text-sm text-muted-foreground" data-testid="qr-unavailable">
        The hub is running without <code>--connectome</code>; there is no
        connectome link to show.
      </p>
    {/if}
  </Dialog.Content>
</Dialog.Root>
