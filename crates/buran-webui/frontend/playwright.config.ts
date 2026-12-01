import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: 'tests',
  use: { baseURL: process.env.BURAN_WEBUI_URL ?? 'http://127.0.0.1:8090' },
});
