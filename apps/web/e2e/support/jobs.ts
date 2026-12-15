import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { expect, type APIRequestContext } from '@playwright/test';
import { runWorkDirectory } from './run.ts';

export interface ApiJob {
  id: string;
  status: string;
  kind: string;
  directory: string;
  updated: number;
  unchanged: number;
  skipped: number;
  failed: number;
  missing_tags: number;
  selected_count?: number | null;
  origin?: { source_id: string; trigger: string; batch_id?: string | null } | null;
}

export interface ApiMedia {
  title?: string | null;
  artist?: string | null;
  album?: string | null;
  album_artist?: string | null;
  date?: string | null;
  track?: number | null;
  disc?: number | null;
  lyrics_bytes?: number | null;
}

/** One job result row as returned by `GET /api/jobs/{id}/items`. */
interface ApiJobFile {
  id: string;
  file_id?: string | null;
  current?: { id: string; path: string; availability: string; media?: ApiMedia | null } | null;
  result: {
    path: string;
    actual_path: string;
    status: string;
    reason?: string | null;
    links: string[];
    missing: string[];
    updated_fields: string[];
    observation?: string | null;
    replaced_file_id?: string | null;
  };
}

/** A job result joined with the current file record, so specs can read both the run outcome and the tags on disk. */
export interface ApiItem {
  rowId: string;
  fileId: string | null;
  path: string;
  actual_path: string;
  status: string;
  reason?: string | null;
  observation?: string | null;
  links: string[];
  missing: string[];
  updated_fields: string[];
  /** Current tags of the file, not the tags at the time of the run. */
  media?: ApiMedia | null;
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

export async function waitForCompletion(request: APIRequestContext, jobId: string) {
  await expect
    .poll(async () => ((await (await request.get(`/api/jobs/${jobId}`)).json()) as ApiJob).status, { timeout: 60_000 })
    .toBe('completed');
}

function toItem(row: ApiJobFile): ApiItem {
  return {
    rowId: row.id,
    fileId: row.file_id ?? null,
    path: row.result.path,
    actual_path: row.result.actual_path,
    status: row.result.status,
    reason: row.result.reason,
    observation: row.result.observation,
    links: row.result.links,
    missing: row.result.missing,
    updated_fields: row.result.updated_fields,
    media: row.current?.media ?? null,
  };
}

/** Every result row of a job. Normal no-change results are hidden by default, so the helper asks for all of them. */
export async function allItems(request: APIRequestContext, jobId: string, filter: { reason?: string } = {}): Promise<ApiItem[]> {
  const items: ApiItem[] = [];
  for (;;) {
    const response = await request.get(`/api/jobs/${jobId}/items`, {
      params: { include_unchanged: true, offset: items.length, limit: ITEMS_PER_REQUEST, ...filter },
    });
    expect(response.ok()).toBe(true);
    const batch = (await response.json()) as ApiJobFile[];
    items.push(...batch.map(toItem));
    if (batch.length < ITEMS_PER_REQUEST) {
      return items;
    }
  }
}

/** Starts a job through the API and returns it. */
export async function createJob(request: APIRequestContext, data: Record<string, unknown>): Promise<ApiJob> {
  const selection = data.selection as { mode?: string } | undefined;
  expect(['files', 'missing_tags', undefined]).toContain(selection?.mode);
  const response = await request.post('/api/jobs', { data });
  expect(response.ok()).toBe(true);
  return (await response.json()) as ApiJob;
}

/** Runs a library scan of a folder and waits for it. The scan registers the files, so their IDs exist afterwards. */
export async function scanFolder(request: APIRequestContext, directory: string): Promise<ApiJob> {
  const job = await createJob(request, { kind: 'scan', directory });
  await waitForCompletion(request, job.id);
  return job;
}

/** Stable file IDs of every current file in a folder, captured the way the console's "select all matching" does. */
export async function folderFileIds(request: APIRequestContext, directory: string, query: { q?: string } = {}): Promise<string[]> {
  const response = await request.post('/api/library/selection', { data: { directory, ...query } });
  expect(response.ok()).toBe(true);
  return ((await response.json()) as { ids: string[] }).ids;
}

/** Scans a folder through the API and returns what is on disk, keyed by root-relative path. */
export async function readFolder(request: APIRequestContext, directory: string): Promise<Map<string, ApiItem>> {
  const { id } = await scanFolder(request, directory);
  return new Map((await allItems(request, id)).map((item) => [item.actual_path === '' ? item.path : item.actual_path, item]));
}

/** Asserts that a job request body selects files by stable ID and never by path. */
export function expectIdSelection(body: { selection?: { mode: string; ids?: string[]; paths?: unknown } | null }) {
  expect(body.selection?.mode).toBe('files');
  expect(body.selection?.ids?.length).toBeGreaterThan(0);
  expect(body.selection).not.toHaveProperty('paths');
}

export async function jobStatus(request: APIRequestContext, jobId: string): Promise<ApiJob> {
  const response = await request.get(`/api/jobs/${jobId}`);
  expect(response.ok()).toBe(true);
  return (await response.json()) as ApiJob;
}
