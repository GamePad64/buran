import { test, expect } from '@playwright/test';

// Smoke test against a running `buran-webui` (loopback, no token).
// Falls back to a static server over ../assets when the webui binary is
// not up (no hub) — the SPA still must mount and render its shell.
// Skipped entirely when neither is available (e.g. CI without a hub).
const BASE = process.env.BURAN_WEBUI_URL ?? 'http://127.0.0.1:8090';

test('dashboard loads and mounts the app shell', async ({ page, request }) => {
  let reachable = false;
  try {
    reachable = (await request.get(BASE)).ok();
  } catch {
    reachable = false;
  }
  test.skip(!reachable, 'no webui (or static) server running');
  await page.goto(BASE);
  await expect(page.locator('#app')).toHaveCount(1);
  // The Svelte app mounts synchronously; the header title renders.
  await expect(page.getByRole('heading', { name: 'buran' })).toBeVisible();
});
