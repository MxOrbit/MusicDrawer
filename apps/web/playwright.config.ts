import { randomUUID } from 'node:crypto';
import { defineConfig, devices } from '@playwright/test';
import { runToken } from './e2e/support/run.ts';

const bindAddress = process.env.E2E_BIND_ADDR ?? '127.0.0.1:3100';
const baseURL = `http://${bindAddress}`;
const browserChannel = process.env.E2E_BROWSER_CHANNEL;
const browserPath = process.env.E2E_CHROMIUM_PATH;

// Shared with the server and the test workers, so specs can inspect the files the server changed.
process.env.E2E_RUN_TOKEN ??= randomUUID();
runToken();

export default defineConfig({
  testDir: 'e2e',
  fullyParallel: false,
  workers: 1,
  forbidOnly: !!process.env.CI,
  retries: 0,
  reporter: process.env.CI ? [['list'], ['html', { open: 'never' }]] : 'list',
  timeout: 90_000,
  expect: { timeout: 15_000 },
  use: {
    baseURL,
    trace: 'retain-on-failure',
    permissions: ['clipboard-read', 'clipboard-write'],
  },
  projects: [
    {
      name: 'chromium',
      use: {
        ...devices['Desktop Chrome'],
        channel: browserChannel,
        launchOptions: browserPath ? { executablePath: browserPath } : {},
      },
    },
  ],
  webServer: {
    command: 'node e2e/support/start-server.ts',
    url: `${baseURL}/api/jobs`,
    reuseExistingServer: false,
    timeout: 300_000,
    gracefulShutdown: { signal: 'SIGTERM', timeout: 10_000 },
  },
});
