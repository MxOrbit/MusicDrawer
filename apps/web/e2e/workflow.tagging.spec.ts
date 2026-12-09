import { expect, test, type APIRequestContext, type Page } from '@playwright/test';
import { EXPECTED_RENAME, FIXTURE_ALBUM, FIXTURE_DIRECTORY, SINGLES, SINGLES_DIRECTORY } from './support/fixture.ts';
import { chooseDirectory, expectCount } from './support/ui.ts';

interface ApiJob {
  id: string;
  status: string;
}

interface ApiItem {
  path: string;
  actual_path: string;
  status: string;
  media?: { album?: string | null; track?: number | null } | null;
}

const ITEMS_PER_REQUEST = 500;

function openedJobId(page: Page): string {
  const jobId = new URL(page.url()).searchParams.get('job');
  expect(jobId).not.toBeNull();
  return jobId as string;
}

async function waitForCompletion(request: APIRequestContext, jobId: string) {
  await expect
    .poll(async () => ((await (await request.get(`/api/jobs/${jobId}`)).json()) as ApiJob).status, { timeout: 60_000 })
    .toBe('completed');
}

async function allItems(request: APIRequestContext, jobId: string, reason?: string): Promise<ApiItem[]> {
  const items: ApiItem[] = [];
  for (;;) {
    const response = await request.get(`/api/jobs/${jobId}/items`, {
      params: { offset: items.length, limit: ITEMS_PER_REQUEST, ...(reason === undefined ? {} : { reason }) },
    });
    expect(response.ok()).toBe(true);
    const batch = (await response.json()) as ApiItem[];
    items.push(...batch);
    if (batch.length < ITEMS_PER_REQUEST) {
      return items;
    }
  }
}

async function readSingles(request: APIRequestContext): Promise<Map<string, ApiItem>> {
  const created = await request.post('/api/jobs', { data: { kind: 'scan', directory: SINGLES_DIRECTORY } });
  expect(created.ok()).toBe(true);
  const { id } = (await created.json()) as ApiJob;
  await waitForCompletion(request, id);
  const items = await allItems(request, id);
  return new Map(items.map((item) => [item.actual_path.split('/').pop() ?? item.actual_path, item]));
}

function single(name: string) {
  const found = SINGLES.find((candidate) => candidate.title === name);
  expect(found).toBeDefined();
  return found as (typeof SINGLES)[number];
}

test.describe.configure({ mode: 'serial' });

test('tags only the files selected from scan results', async ({ page, request }) => {
  await page.goto('/');
  await chooseDirectory(page, SINGLES_DIRECTORY);
  await page.getByRole('button', { name: 'Start scan' }).click();
  await expectCount(page, 'Files read', SINGLES.length);

  const files = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem');
  await files.filter({ hasText: 'Alpha' }).getByRole('checkbox').check();
  await files.filter({ hasText: 'Beta' }).getByRole('checkbox').check();
  await page.getByRole('button', { name: 'Tag 2 selected files' }).click();

  const dialog = page.getByRole('dialog', { name: 'Tag files' });
  await expect(dialog.getByText(`Tag 2 selected files in /${SINGLES_DIRECTORY}.`)).toBeVisible();
  await dialog.getByRole('button', { name: 'Start tagging' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Tag files' })).toBeFocused();
  await expectCount(page, 'Updated', 2);
  await expectCount(page, 'Failed', 0);

  const tagged = await readSingles(request);
  for (const title of ['Alpha', 'Beta']) {
    const { file, track } = single(title);
    expect(tagged.get(file)?.media).toMatchObject({ album: FIXTURE_ALBUM, track });
  }
  expect(tagged.get(single('Gamma').file)?.media?.album ?? null).toBeNull();
});

test('tags a whole folder with the chosen match mode', async ({ page, request }) => {
  await page.goto('/');
  await page.getByRole('radiogroup', { name: 'Job type' }).getByText('Tag files', { exact: true }).click();
  await expect(page.getByRole('checkbox', { name: 'Overwrite existing tags' })).not.toBeChecked();
  await page.getByRole('radiogroup', { name: 'Match mode' }).getByText('Relaxed', { exact: true }).click();
  await chooseDirectory(page, SINGLES_DIRECTORY);
  await page.getByRole('button', { name: 'Start tagging' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Tag files' })).toBeFocused();
  await expect(page.locator('dd', { hasText: /^Relaxed$/ })).toBeVisible();
  await waitForCompletion(request, openedJobId(page));
  await expectCount(page, 'Failed', 0);

  const items = await allItems(request, openedJobId(page));
  const statusOf = (title: string) => items.find((item) => item.path.endsWith(single(title).file))?.status;
  expect(statusOf('Gamma')).toBe('updated');
  expect(statusOf('Unlisted')).not.toBe('updated');

  const tagged = await readSingles(request);
  expect(tagged.get(single('Gamma').file)?.media).toMatchObject({ album: FIXTURE_ALBUM, track: 3 });
  expect(tagged.get(single('Unlisted').file)?.media?.album ?? null).toBeNull();
});

test('tags every missing-tag file of a rename job without listing the files', async ({ page, request }) => {
  await page.goto('/');
  await page.getByRole('radiogroup', { name: 'Job type' }).getByText('Filename rename', { exact: true }).click();
  await chooseDirectory(page, FIXTURE_DIRECTORY);
  await page.getByRole('button', { name: 'Start renaming' }).click();
  await expectCount(page, 'Missing tags', EXPECTED_RENAME.missingTags);
  const renameJobId = openedJobId(page);
  await waitForCompletion(request, renameJobId);

  const tagAll = page.getByRole('button', { name: `Tag all ${EXPECTED_RENAME.missingTags} files missing tags` });
  await expect(tagAll).toBeEnabled();
  await tagAll.click();
  const dialog = page.getByRole('dialog', { name: 'Tag files' });
  await expect(dialog.getByText(`Tag the ${EXPECTED_RENAME.missingTags} files missing tags in /${FIXTURE_DIRECTORY}.`)).toBeVisible();
  await dialog.getByRole('button', { name: 'Start tagging' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Tag files' })).toBeFocused();
  const tagJobId = openedJobId(page);
  expect(tagJobId).not.toBe(renameJobId);
  await waitForCompletion(request, tagJobId);

  const missing = await allItems(request, renameJobId, 'missing_tags');
  const processed = await allItems(request, tagJobId);
  expect(missing).toHaveLength(EXPECTED_RENAME.missingTags);
  expect(processed.map((item) => item.path).sort()).toEqual(missing.map((item) => item.actual_path).sort());
});
