import { test } from './support/test.ts';
import { mkdirSync, readdirSync, renameSync, writeFileSync } from 'node:fs';
import { basename } from 'node:path';
import { expect, type APIRequestContext, type Locator, type Page } from '@playwright/test';
import type { Job, ListenerBatch, ListenerView, Source, WorkflowSummary } from '../src/api/types';
import {
  fileBrowser, inspector, queueSection, rowCheckbox, runSelectionAction, selectionBar,
  startFolderJob, submitAction,
} from './support/console.ts';
import { wavFile } from './support/fixture.ts';
import { allItems, musicPath, scanFolder, waitForCompletion } from './support/jobs.ts';
import { folderText, text, useLocale } from './support/text.ts';

const scan = { id: 'inventory', task: { kind: 'scan' }, mode: 'whole_directory' };
const trigger = { id: 'discovered', event: 'scan_added', enabled: true };
const jobLink = (scope: Locator, id: string) => scope.locator(`a[href="/jobs/${id}"]`);
const folderCard = (page: Page, directory: string) => page.getByRole('list', { name: text('rules.directories') })
  .getByRole('listitem').filter({ has: page.getByRole('heading', { name: folderText(directory), exact: true }) });
const listenerStatus = (card: Locator, source: 'scan' | 'files', status: 'ready' | 'inactive' | 'issue') =>
  card.getByText(text('fileEvents.listener.sourceStatus', {
    source: text(source === 'scan' ? 'fileEvents.listener.scan' : 'fileEvents.title'),
    status: text(`fileEvents.listener.${status}`),
  }), { exact: true });

function tracks(directory: string, prefix: string, count: number) {
  return Array.from({ length: count }, (_, index) => {
    const title = `${prefix}-${String(index).padStart(3, '0')}`;
    const name = `${title}.wav`;
    writeFileSync(musicPath(`${directory}/${name}`), wavFile({ artist: 'Listener ensemble', title }));
    return name;
  });
}

async function addSource(request: APIRequestContext, directory: string, plans: Record<string, unknown>[]) {
  const response = await request.post('/api/sources', { data: { directory, grace_seconds: 0, plans } });
  expect(response.status(), await response.text()).toBe(201);
  return await response.json() as Source;
}

async function batches(request: APIRequestContext, source: Source) {
  const response = await request.get(`/api/listeners/${source.id}/batches`, { params: { offset: 0, limit: 10 } });
  await expect(response).toBeOK();
  return await response.json() as ListenerBatch[];
}

async function listener(request: APIRequestContext, source: Source) {
  const response = await request.get('/api/listeners');
  await expect(response).toBeOK();
  const rows = (await response.json() as ListenerView[]).filter((row) => row.source_id === source.id);
  expect(rows).toHaveLength(1);
  return rows[0]!;
}

async function openBatches(page: Page, source: Source) {
  await page.goto('/automation');
  const card = folderCard(page, source.config.directory);
  await card.getByRole('link', { name: text('sources.listener.history'), exact: true }).click();
  await expect(page).toHaveURL(`/automation/listeners/${source.id}`);
  return page.getByRole('list', { name: text('listenerDetail.title'), exact: true });
}

async function expectFits(page: Page) {
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)).toBeLessThanOrEqual(1);
}

async function showResults(page: Page, count: number) {
  const name = text('outcome.all', { count, formatted: String(count) });
  const all = page.getByRole('button', { name, exact: true });
  await all.click();
  await expect(all).toHaveAttribute('aria-pressed', 'true');
}

async function submitLastResult(page: Page, request: APIRequestContext, step: Job, expectedNames: string[]) {
  const items = await allItems(request, step.id);
  expect(items.map((item) => basename(item.path)).sort()).toEqual(expectedNames);
  const last = items.at(-1)!;
  expect(last.fileId).toBeTruthy();
  const name = basename(last.path);
  const path = `/api/jobs/${step.id}/items`;
  await showResults(page, items.length);
  await expect(fileBrowser(page).getByRole('listitem').first()).toBeVisible();
  const nextPage = page.waitForResponse((entry) => {
    const url = new URL(entry.url());
    return url.pathname === path && Number(url.searchParams.get('offset')) > 0;
  });
  await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
  expect(await (await nextPage).json()).toContainEqual(expect.objectContaining({ file_id: last.fileId }));
  await expect.poll(async () => {
    await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
    return rowCheckbox(page, name).isVisible();
  }).toBe(true);

  const filtered = page.waitForResponse((entry) => {
    const url = new URL(entry.url());
    return url.pathname === path && url.searchParams.get('q') === name;
  });
  await page.getByRole('searchbox', { name: text('files.search') }).fill(name);
  expect(await (await filtered).json()).toMatchObject([{ file_id: last.fileId }]);
  const checkbox = rowCheckbox(page, name);
  await checkbox.focus();
  await page.keyboard.press('Space');
  await expect(selectionBar(page).getByText(text('selection.summary', { count: 1 }))).toBeVisible();
  await runSelectionAction(page, text('selection.tagFromSources'));
  const panel = inspector(page);
  await expect(panel.locator('form').getByText(text('actions.scope', { count: 1 }), { exact: true })).toBeVisible();
  await expect(panel.getByRole('radio', { name: text('tagging.matchModes.strict'), exact: true })).toBeChecked();
  const [response] = await Promise.all([
    page.waitForResponse((entry) => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'tag'),
  ]);
  expect(response.status(), await response.text()).toBe(202);
  expect(response.request().postDataJSON()).toMatchObject({
    kind: 'tag', selection: { mode: 'files', ids: [last.fileId] }, tagging: { match_mode: 'strict' },
  });
  const job = await response.json() as Job;
  expect(job.trigger).toBe('manual');
  await waitForCompletion(request, job.id);
  expect(await allItems(request, job.id)).toMatchObject([{ fileId: last.fileId }]);
}

test('a manual scan feeds one three-step batch and its last page starts an independent task', async ({ page, request }) => {
  const directory = 'Listener inbox';
  const intake = `${directory}/Intake`;
  const destination = 'Listener shelf';
  mkdirSync(musicPath(intake), { recursive: true });
  mkdirSync(musicPath(destination));
  tracks(intake, 'existing', 5);
  await scanFolder(request, intake);
  const plan = {
    id: 'collect', name: 'Collect new recordings', triggers: [trigger],
    steps: [
      scan,
      { id: 'fill', mode: 'incremental', task: { kind: 'inline', config: {
        kind: 'tag', tagging: { catalogs: ['musicbrainz'], fields: ['title'], match_mode: 'relaxed' },
      } } },
      { id: 'copy', mode: 'full', task: { kind: 'inline', config: {
        kind: 'archive_music', archive_music: { tracks: {
          destination, output: 'copy', directory_template: '', filename_template: '{title}',
        } },
      } } },
    ],
  };
  const source = await addSource(request, directory, [plan]);
  // The manual scan covers 20 tracks. Only the batch's own scan sees the other 106.
  const discovered = tracks(intake, 'external', 15);
  const expected = [...discovered, ...tracks(directory, 'internal', 106)].sort();
  await page.setViewportSize({ width: 1440, height: 960 });
  const scanId = await startFolderJob(page, request, intake, 'scan');
  await waitForCompletion(request, scanId);
  expect(await allItems(request, scanId)).toHaveLength(20);
  const [batch] = await batches(request, source);
  expect(batch).toMatchObject({
    scan_id: scanId, input_count: discovered.length,
    job: { kind: 'workflow', origin: { source_id: source.id, plan_id: plan.id, trigger_id: trigger.id, trigger: trigger.event } },
  });
  const id = batch!.job.id;
  await waitForCompletion(request, id);
  const summary = await request.get(`/api/jobs/${id}/workflow`);
  await expect(summary).toBeOK();
  const { steps } = await summary.json() as WorkflowSummary;
  expect(steps).toMatchObject([
    { key: 'inventory', job: { kind: 'scan', state: 'finished', result: 'succeeded' } },
    { key: 'fill', job: { kind: 'tag', state: 'finished', result: 'succeeded', origin: { mode: 'imported' }, tagging: { match_mode: 'relaxed' } } },
    { key: 'copy', job: { kind: 'archive_music', state: 'finished', result: 'succeeded', archive_music: { mode: 'database' } } },
  ]);
  expect(readdirSync(musicPath(destination)).sort()).toEqual(expected);
  await scanFolder(request, directory);
  const history = await batches(request, source);
  expect(history).toMatchObject([{ job: { id }, ended_at: expect.any(Number) }]);
  const deadline = history[0]!.ended_at! + 300_000;
  expect(await listener(request, source)).toMatchObject({
    enabled: true, current: null, backlog: 0, latest: { job: { id } }, visible_until: deadline,
  });

  await page.getByRole('link', { name: text('nav.history'), exact: true }).click();
  const finished = page.getByRole('table', { name: text('history.finished') });
  await expect(jobLink(finished, scanId)).toBeVisible();
  for (const jobId of [id, ...steps.map(({ job }) => job.id)]) await expect(jobLink(finished, jobId)).toHaveCount(0);
  const queued = jobLink(queueSection(page), id);
  await queued.focus();
  await page.keyboard.press('Enter');
  await expect(page).toHaveURL(`/jobs/${id}`);
  const list = await openBatches(page, source);
  await expect(list.getByText(text('listenerDetail.input', { count: discovered.length }), { exact: true })).toBeVisible();
  await expect(list.getByText(text('listenerDetail.trigger', { id: trigger.id }), { exact: true })).toBeVisible();
  await expect(jobLink(list, scanId)).toHaveAccessibleName(text('listenerDetail.fromScan'));
  await jobLink(list, id).click();
  await expect(page).toHaveURL(`/jobs/${id}`);
  const navigation = page.getByRole('navigation', { name: text('workflow.steps') });
  const results = page.getByRole('region', { name: text('workflow.stepResults') });
  for (const step of [steps[2]!, steps[0]!, steps[1]!]) {
    const label = text('workflow.stepName', { ordinal: step.ordinal, kind: text(`jobKind.${step.job.kind}`) });
    const link = navigation.getByRole('link', { name: label });
    await link.focus();
    await page.keyboard.press('Enter');
    await expect(link).toHaveAttribute('aria-current', 'step');
    await expect(results.getByRole('heading', { name: label, exact: true })).toBeVisible();
  }
  await submitLastResult(page, request, steps[1]!.job, expected);

  // Refresh just before the server's deadline, then let the queue timer expire the same entry.
  await page.clock.setFixedTime(deadline - 1_000);
  await page.reload();
  await expect(queued).toBeVisible();
  await page.clock.setFixedTime(deadline);
  await expect(queued).toHaveCount(0);
  await expect(results.getByRole('heading')).toBeVisible();
});

test.describe('Chinese listener on a narrow screen', () => {
  test.use({ locale: 'zh-CN', colorScheme: 'dark', viewport: { width: 390, height: 844 }, reducedMotion: 'reduce' });
  test.beforeEach(() => useLocale('zh-CN'));
  test.afterEach(() => useLocale('en'));

  test('adds a discovery trigger and opens a single-step result from shared folder history', async ({ page, request }) => {
    const directory = 'ListenerWithLongFolderName'.repeat(4);
    mkdirSync(musicPath(directory));
    const source = await addSource(request, directory, [
      { id: 'first', name: 'First observer', triggers: [trigger], steps: [scan] },
    ]);
    await page.goto('/automation');
    await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN');
    await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'dark');
    const card = folderCard(page, directory);
    await card.getByRole('button', { name: text('plans.add'), exact: true }).click();
    const editor = page.getByRole('dialog', { name: text('plans.add'), exact: true });
    const name = 'Second observer';
    await editor.getByRole('textbox', { name: text('plans.name'), exact: true }).fill(name);
    await editor.getByRole('button', { name: text('plans.scanAdded.add'), exact: true }).click();
    await expect(editor.getByRole('switch', { name: text('plans.scanAdded.enable') })).toBeChecked();
    const save = editor.getByRole('button', { name: text('plans.save'), exact: true });
    await expect(save).toBeInViewport({ ratio: 0.99 });
    const [saved] = await Promise.all([
      page.waitForResponse((entry) => entry.request().method() === 'PUT' && new URL(entry.url()).pathname === `/api/sources/${source.id}`),
      save.click(),
    ]);
    expect(saved.ok(), await saved.text()).toBe(true);
    const plan = (await saved.json() as Source).config.plans?.find((entry) => entry.name === name);
    expect(plan?.triggers).toMatchObject([{ event: 'scan_added', enabled: true }]);
    await expect(editor).toBeHidden();
    await expect(listenerStatus(card, 'scan', 'ready')).toBeVisible();
    await expect(listenerStatus(card, 'files', 'inactive')).toBeVisible();
    await expectFits(page);

    const [file] = tracks(directory, 'shared', 1);
    const scanJob = await scanFolder(request, directory);
    const runs = await batches(request, source);
    expect(runs).toHaveLength(2);
    for (const batch of runs) {
      expect(batch).toMatchObject({ scan_id: scanJob.id, input_count: 1, job: { kind: 'scan' } });
      await waitForCompletion(request, batch.job.id);
    }
    const added = runs.find(({ job }) => job.origin?.plan_id === plan!.id);
    expect(added?.job.origin?.trigger_id).toBe(plan!.triggers![0]!.id);
    expect(await listener(request, source)).toMatchObject({ enabled: true, backlog: 0, current: null });
    const list = await openBatches(page, source);
    for (const batch of runs) await expect(jobLink(list, batch.job.id)).toBeVisible();
    await expectFits(page);
    await jobLink(list, added!.job.id).click();
    await expect(page).toHaveURL(`/jobs/${added!.job.id}`);
    await showResults(page, 1);
    await expect(rowCheckbox(page, file!)).toBeVisible();
    await expectFits(page);
    await page.getByRole('link', { name: text('listenerDetail.title'), exact: true }).click();
    await expect(list).toBeVisible();
  });
});

test.describe('German listener reminders', () => {
  test.use({ locale: 'de', colorScheme: 'light', viewport: { width: 1024, height: 800 } });
  test.beforeEach(() => useLocale('de'));
  test.afterEach(() => useLocale('en'));

  test('dismisses a failed batch and an offline folder independently across reloads and new events', async ({ page, request }) => {
    const directory = 'Listener alerts';
    const intake = `${directory}/Intake`;
    mkdirSync(musicPath(intake), { recursive: true });
    // The outer scan succeeds. Only the listener's folder-wide scan sees this broken file.
    writeFileSync(musicPath(`${directory}/broken.mp3`), 'not audio');
    const source = await addSource(request, directory, [
      { id: 'index', name: 'Index new tracks', triggers: [trigger], steps: [scan] },
    ]);
    await page.goto('/automation');
    await expect(page.locator('html')).toHaveAttribute('lang', 'de');
    const card = folderCard(page, directory);
    const queue = queueSection(page);
    const label = { directory: folderText(directory) };
    const hideBatch = queue.getByRole('button', { name: text('queue.listener.dismissBatch', label), exact: true });
    const hideIssue = queue.getByRole('button', { name: text('queue.listener.dismissIncident', label), exact: true });
    const issue = listenerStatus(card, 'scan', 'issue');
    const ready = listenerStatus(card, 'scan', 'ready');
    await expect(ready).toBeVisible();
    await expect(listenerStatus(card, 'files', 'inactive')).toBeVisible();
    for (const prefix of ['first', 'next']) {
      tracks(intake, prefix, 1);
      const submitted = await scanFolder(request, intake);
      const [batch] = await batches(request, source);
      expect(batch).toMatchObject({ scan_id: submitted.id, input_count: 1 });
      const batchLink = jobLink(queue, batch!.job.id);
      await expect(batchLink).toBeVisible();
      await expect(hideBatch).toBeVisible();
      expect(await listener(request, source)).toMatchObject({
        incident: null, visible_until: null, latest: { job: { id: batch!.job.id, state: 'finished', result: 'partially_failed', failed: 1 } },
      });
      const offline = musicPath(`${directory}-offline`);
      renameSync(musicPath(directory), offline);
      try {
        await expect(issue).toBeVisible();
        const row = queue.getByRole('listitem').filter({ has: page.getByRole('link', { name: text('queue.listener.serviceIssue') }) });
        await expect(jobLink(row, batch!.job.id)).toBeVisible();
        await expectFits(page);
        await hideBatch.focus();
        await page.keyboard.press('Enter');
        await expect(batchLink).toHaveCount(0);
        await expect(hideIssue).toBeVisible();
        await page.reload();
        await expect(hideIssue).toBeVisible();
        await expect(hideBatch).toHaveCount(0);
        await hideIssue.click();
        await page.reload();
        await expect(issue).toBeVisible();
        await expect(hideIssue).toHaveCount(0);
        await expect(hideBatch).toHaveCount(0);
      } finally {
        renameSync(offline, musicPath(directory));
      }
      await expect(ready).toBeVisible();
    }
    const list = await openBatches(page, source);
    const history = await batches(request, source);
    expect(history).toHaveLength(2);
    for (const { job } of history) await expect(jobLink(list, job.id)).toBeVisible();
  });
});
