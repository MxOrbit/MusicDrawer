import { test as base } from '@playwright/test';
import { lstatSync } from 'node:fs';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { runWorkDirectory } from './run.ts';

export const test = base.extend<{ isolatedJobConfigurations: void }>({
  isolatedJobConfigurations: [async ({}, use) => {
    // The test server shares one temporary library. Remembered values belong to the scenario that created them.
    const path = join(runWorkDirectory(), 'musicdrawer.db');
    if (!lstatSync(path).isFile()) throw new Error('Expected the run’s temporary SQLite database');
    const database = new DatabaseSync(path, { timeout: 5000 });
    try {
      database.exec('DELETE FROM manual_job_configs');
    } finally {
      database.close();
    }
    await use();
  }, { auto: true }],
});
