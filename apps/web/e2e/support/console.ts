import { expect, type APIRequestContext, type Locator, type Page } from '@playwright/test';
import type { ConsoleJobKind } from '../../src/api/types';
import { jobStatus, type ApiJob } from './jobs.ts';
import { text } from './text.ts';

export const sidebar = (page: Page) => page.getByRole('complementary', { name: text('nav.label'), exact: true });
export const folderTree = (page: Page) => page.getByRole('tree', { name: text('folders.label'), exact: true });
export const queueSection = (page: Page) => page.getByRole('region', { name: text('jobControl.queue'), exact: true });
export const fileBrowser = (page: Page) => page.getByRole('region', { name: text('fileList.label'), exact: true });
export const selectionBar = (page: Page) => page.getByRole('region', { name: text('selection.barLabel'), exact: true });
export const inspector = (page: Page) => page.getByRole('complementary', { name: text('inspector.label'), exact: true });

/** Opens the library at a folder. The URL is the entry point, as with a bookmark. */
export async function openLibrary(page: Page, directory = '') {
  await page.goto(directory === '' ? '/' : `/?dir=${encodeURIComponent(directory)}`);
  await expect(fileBrowser(page)).toBeVisible();
}

/** Opens a folder the way a user does, through the sidebar tree. */
export async function openFolderInTree(page: Page, directory: string) {
  let path = '';
  for (const segment of directory.split('/')) {
    path = path === '' ? segment : `${path}/${segment}`;
    const link = folderTree(page).locator(`a[title="/${path}"]`);
    await link.click();
    await expect(link).toHaveAttribute('aria-current', 'page');
  }
}

/** Opens the "Run" menu of the library page and starts an action panel for the current folder. */
export async function openRunPanel(page: Page, kind: ConsoleJobKind) {
  await page.getByRole('button', { name: text('library.run'), exact: true }).click();
  const label = kind === 'archive_music' ? text('musicArchive.title') : text(`jobKind.${kind}`);
  await page.getByRole('menuitem', { name: label, exact: true }).click();
  const panel = inspector(page);
  await expect(panel.getByRole('heading', { name: text(`actionTitle.${kind}`) })).toBeVisible();
  return panel;
}

export async function submitAction(panel: Locator, kind: ConsoleJobKind) {
  const label = kind === 'archive_music' ? text('musicArchive.submit') : text(`newJob.submit.${kind}`);
  await panel.getByRole('button', { name: label, exact: true }).click();
}

/** The queue row of a job. */
export function queueRow(page: Page, kind: string, directory?: string): Locator {
  const rows = queueSection(page).getByRole('listitem').filter({ hasText: text(`jobKind.${kind}`) });
  return directory === undefined || directory === '' ? rows.first() : rows.filter({ has: page.locator(`[title="/${directory}"]`) }).first();
}

/** The ID of the job whose results page is open. */
export function jobIdFromUrl(page: Page): string {
  const id = new URL(page.url()).pathname.match(/^\/jobs\/([^/]+)$/)?.[1];
  expect(id).toBeDefined();
  return decodeURIComponent(id as string);
}

/**
 * Runs a job from the Run menu of a folder and returns its ID. The shell announces the start and
 * adds the job to the queue. The test then opens the result page from the queue, as a user would.
 */
export async function startFolderJob(page: Page, request: APIRequestContext, directory: string, kind: ConsoleJobKind, fill?: (panel: Locator) => Promise<void>): Promise<string> {
  await openLibrary(page, directory);
  const panel = await openRunPanel(page, kind);
  await fill?.(panel);
  const before = await knownJobIds(request);
  await submitAction(panel, kind);
  await expect(panel).toBeHidden();
  return newJobSince(request, before, kind);
}

export async function knownJobIds(request: APIRequestContext): Promise<Set<string>> {
  return new Set(((await (await request.get('/api/jobs')).json()) as ApiJob[]).map((job) => job.id));
}

/** Waits for the job a UI action created after `before` was taken and returns its ID. */
export async function newJobSince(request: APIRequestContext, before: ReadonlySet<string>, kind: string): Promise<string> {
  let created: ApiJob | undefined;
  await expect
    .poll(async () => {
      const jobs = (await (await request.get('/api/jobs')).json()) as ApiJob[];
      created = jobs.find((job) => !before.has(job.id) && job.kind === kind);
      return created?.id;
    })
    .toBeDefined();
  return (created as ApiJob).id;
}

/**
 * Runs an action of the selection bar. The bar shows the actions that fit the width and language and puts the rest
 * into its "More" menu, where a grouped action such as "Organize" lists its entries directly under the group name.
 * With `entry`, the helper picks that entry of the group, from the group's own menu or from the flattened one.
 */
export async function runSelectionAction(page: Page, action: string, entry?: string): Promise<void> {
  const bar = selectionBar(page);
  const direct = bar.getByRole('button', { name: action, exact: true });
  if (await direct.isVisible()) {
    await direct.click();
    if (entry !== undefined) {
      await page.getByRole('menuitem', { name: entry, exact: true }).click();
    }
    return;
  }
  await bar.getByRole('button', { name: text('selection.more'), exact: true }).click();
  await page.getByRole('menuitem', { name: entry ?? action, exact: true }).click();
}

/** Checks the rows and starts an action from the selection bar. Returns the inspector. */
export async function startSelectionAction(page: Page, names: readonly string[], action: string, entry?: string): Promise<Locator> {
  for (const name of names) {
    await rowCheckbox(page, name).check();
  }
  await expect(selectionBar(page).getByText(text('selection.summary', { count: names.length }))).toBeVisible();
  await runSelectionAction(page, action, entry);
  return inspector(page);
}

/** Opens the results page of a job through its queue row and waits for the list frame. */
export async function openJob(page: Page, jobId: string) {
  await page.goto(`/jobs/${encodeURIComponent(jobId)}`);
  await expect(page.locator('#main').getByRole('heading', { level: 2 }).first()).toBeVisible();
}

/** The job counters from the API, which the result page presents in its outcome chips. */
export async function expectJobCounts(request: APIRequestContext, jobId: string, expected: Partial<Record<'updated' | 'unchanged' | 'skipped' | 'failed' | 'missing_tags', number>>, status: 'completed' | 'partially_failed' = 'completed') {
  await expect.poll(async () => jobStatus(request, jobId)).toMatchObject({ status });
  const job = await jobStatus(request, jobId);
  expect(job).toMatchObject(expected);
}

/** The checkbox of a row, found through the file name the row announces. */
export function rowCheckbox(page: Page, name: string): Locator {
  return fileBrowser(page).getByRole('checkbox', { name: text('files.selectFile', { name }) });
}

/** A row of the file list by its file name. */
export function fileRow(page: Page, name: string): Locator {
  return fileBrowser(page).getByRole('listitem').filter({ hasText: name });
}

/** The result type checkboxes of a job's results. */
function outcomeGroup(page: Page): Locator {
  return page.getByRole('group', { name: text('fileList.thisRunGroup') });
}

/** The checkbox of one result type, found by its label. The accessible name ends with the count. */
export function outcomeCheckbox(page: Page, label: string): Locator {
  return outcomeGroup(page).getByRole('checkbox', { name: new RegExp(`^${label.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}\\s`) });
}

/** Shows only one result type, such as "No data", by clearing every other checked type. */
export async function showOnlyOutcome(page: Page, label: string) {
  const group = outcomeGroup(page);
  const target = outcomeCheckbox(page, label);
  const targetId = await target.getAttribute('id');
  await expect(group.locator(`label[for="${targetId}"]`)).toBeVisible();
  for (const checkbox of await group.getByRole('checkbox').all()) {
    const id = await checkbox.getAttribute('id');
    if ((await checkbox.isChecked()) !== (id === targetId)) {
      await group.locator(`label[for="${id}"]`).click();
    }
  }
  await expect(target).toBeChecked();
}

/** Reads the clipboard after a copy action and returns the copied paths. */
export async function copiedPaths(page: Page): Promise<string[]> {
  return (await page.evaluate(() => navigator.clipboard.readText())).split('\n');
}

/** How many files each outcome reason covers, from the same counts the result filters use. */
export async function expectReasonCounts(request: APIRequestContext, jobId: string, expected: Record<string, number>) {
  const response = await request.get(`/api/jobs/${jobId}/reason-counts`);
  expect(response.ok()).toBe(true);
  const counts = (await response.json()) as Record<string, number>;
  for (const [reason, count] of Object.entries(expected)) {
    expect(counts[reason] ?? 0, reason).toBe(count);
  }
}

/** Shows every result type of a job, unchanged results included, with the "All results" button. */
export async function showAllResults(page: Page) {
  const all = page.getByRole('button', { name: text('outcome.all', { count: 0, formatted: '' }).trim() });
  await all.click();
  await expect(all).toHaveAttribute('aria-pressed', 'true');
}
