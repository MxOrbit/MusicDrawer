import { expect, type APIRequestContext, type Page } from '@playwright/test';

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
  media?: { lyrics_bytes?: number | null } | null;
}

const ITEMS_PER_REQUEST = 500;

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
