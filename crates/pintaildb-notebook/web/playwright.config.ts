// End-to-end tests of the notebook: the real server binary (built with web/dist in it) and a browser.
// `npm run build`, then `cargo build -p pintaildb-notebook`, then `npm run e2e`.
import { defineConfig, devices } from '@playwright/test';

const ci = !!process.env.CI;

export default defineConfig({
  testDir: './e2e',
  // one server, one kernel: the tests run one at a time
  workers: 1,
  fullyParallel: false,
  timeout: 60_000,
  expect: { timeout: 15_000 },
  retries: ci ? 1 : 0,
  globalSetup: './e2e/server.ts',
  reporter: ci ? [['line'], ['html', { open: 'never' }]] : 'list',
  use: {
    viewport: { width: 1280, height: 900 },
    contextOptions: { reducedMotion: 'reduce' },
    trace: 'retain-on-failure',
    acceptDownloads: true,
  },
  projects: [{ name: 'chromium', use: { ...devices['Desktop Chrome'], viewport: { width: 1280, height: 900 } } }],
});
