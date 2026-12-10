import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { expect, type APIRequestContext, type Page } from '@playwright/test';
import { runWorkDirectory } from './run.ts';

export interface ApiJob {
  id: string;
  status: string;
}

export interface ApiItem {
  path: string;
  actual_path: string;
  status: string;
  reason?: string | null;
  links?: string[];
  media?: {
    title?: string | null;
    artist?: string | null;
    album?: string | null;
    album_artist?: string | null;
    date?: string | null;
    track?: number | null;
    disc?: number | null;
    lyrics_bytes?: number | null;
  } | null;
}

const ITEMS_PER_REQUEST = 500;

/** Resolves a root-relative path to the file the server works on. */
export function musicPath(relativePath: string): string {
  return join(runWorkDirectory(), 'music', relativePath);
}

export function pathExists(relativePath: string): boolean {
  return existsSync(musicPath(relativePath));
}

export function fileText(relativePath: string): string {
  return readFileSync(musicPath(relativePath), 'utf8');
}

export function openedJobId(page: Page): string {
  const jobId = new URL(page.url()).searchParams.get('job');
  expect(jobId).not.toBeNull();
  return jobId as string;
}

export async function waitForCompletion(request: APIRequestContext, jobId: string) {
  await expect
    .poll(async () => ((await (await request.get(`/api/jobs/${jobId}`)).json()) as ApiJob).status, { timeout: 60_000 })
    .toBe('completed');
}

export async function allItems(request: APIRequestContext, jobId: string): Promise<ApiItem[]> {
  const items: ApiItem[] = [];
  for (;;) {
    const response = await request.get(`/api/jobs/${jobId}/items`, { params: { offset: items.length, limit: ITEMS_PER_REQUEST } });
    expect(response.ok()).toBe(true);
    const batch = (await response.json()) as ApiItem[];
    items.push(...batch);
    if (batch.length < ITEMS_PER_REQUEST) {
      return items;
    }
  }
}

/** Scans a folder through the API and returns what is on disk, keyed by root-relative path. */
export async function readFolder(request: APIRequestContext, directory: string): Promise<Map<string, ApiItem>> {
  const created = await request.post('/api/jobs', { data: { kind: 'scan', directory } });
  expect(created.ok()).toBe(true);
  const { id } = (await created.json()) as ApiJob;
  await waitForCompletion(request, id);
  return new Map((await allItems(request, id)).map((item) => [item.actual_path === '' ? item.path : item.actual_path, item]));
}
