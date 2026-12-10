import { tmpdir } from 'node:os';
import { join } from 'node:path';

const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

/** The identifier of one E2E run. The Playwright config creates it, and the server and the specs read it. */
export function runToken(): string {
  const token = process.env.E2E_RUN_TOKEN;
  if (token === undefined || !UUID_PATTERN.test(token)) {
    throw new Error('E2E_RUN_TOKEN must be a lowercase UUID. Start the suite with Playwright, which sets it.');
  }
  return token;
}

/** The directory the server of this run creates, fills and finally deletes. */
export function runWorkDirectory(): string {
  return join(tmpdir(), `musicdrawer-e2e-${runToken()}`);
}
