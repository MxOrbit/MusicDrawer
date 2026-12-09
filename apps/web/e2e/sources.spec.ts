import { expect, test, type APIRequestContext, type Page } from '@playwright/test';
import type { Job, Source } from '../src/api/types';
import { SOURCE_FIXTURE } from './support/fixture.ts';
import { allItems, openedJobId, waitForCompletion } from './support/jobs.ts';
import { chooseDirectory, expectCount } from './support/ui.ts';

async function listSources(request: APIRequestContext): Promise<Source[]> {
  const response = await request.get('/api/sources');
  expect(response.ok()).toBe(true);
  return (await response.json()) as Source[];
}

async function openEditor(page: Page) {
  await page.getByRole('button', { name: `Edit: /${SOURCE_FIXTURE.directory}` }).click();
  return page.getByRole('dialog', { name: 'Edit source' });
}

test('imports a folder once by hand, edits its schedule and scans it from the source list', async ({ page, request }) => {
  expect(await listSources(request)).toEqual([]);

  await page.goto('/');
  await page.getByRole('navigation', { name: 'Main' }).getByRole('button', { name: 'Sources' }).click();
  await expect(page.getByText(/No source folders yet/)).toBeVisible();

  await page.getByRole('button', { name: 'Add source' }).click();
  const addDialog = page.getByRole('dialog', { name: 'Add source' });
  await expect(addDialog.getByRole('checkbox', { name: /Watch for new and changed files/ })).not.toBeChecked();
  await expect(addDialog.getByRole('checkbox', { name: /Run on a daily schedule/ })).not.toBeChecked();
  await expect(addDialog.getByLabel('Time', { exact: true })).toHaveCount(0);
  await chooseDirectory(page, SOURCE_FIXTURE.directory, 'Source folder');
  await addDialog.getByRole('button', { name: 'Save source' }).click();
  await expect(addDialog).toBeHidden();

  const entry = page.getByRole('listitem').filter({ hasText: `/${SOURCE_FIXTURE.directory}` });
  await expect(entry.getByText('Not watching')).toBeVisible();
  await expect(entry.getByText('No schedule')).toBeVisible();
  const [created] = await listSources(request);
  expect(created?.config).toEqual({
    directory: SOURCE_FIXTURE.directory,
    watch: false,
    schedule: null,
    action: { kind: 'scan' },
  });

  const scheduleDialog = await openEditor(page);
  await expect(scheduleDialog.getByText('The folder cannot be changed after the source is created.')).toBeVisible();
  await expect(scheduleDialog.getByRole('button', { name: 'Browse…' })).toHaveCount(0);
  await scheduleDialog.getByRole('checkbox', { name: /Run on a daily schedule/ }).check();
  await scheduleDialog.getByLabel('Time', { exact: true }).fill('03:30');
  const timezone = scheduleDialog.getByRole('combobox', { name: 'Time zone', exact: true });
  await timezone.click();
  await timezone.fill('Asia/Tokyo');
  await page.getByRole('option', { name: 'Asia/Tokyo', exact: true }).click();
  await expect(timezone).toHaveValue('Asia/Tokyo');
  await scheduleDialog.getByRole('button', { name: 'Save source' }).click();
  await expect(entry.getByText('Daily at 03:30 (Asia/Tokyo)')).toBeVisible();
  expect((await listSources(request))[0]?.config.schedule).toEqual({ enabled: true, time: '03:30', timezone: 'Asia/Tokyo' });

  const pauseDialog = await openEditor(page);
  await pauseDialog.getByRole('checkbox', { name: /Run on a daily schedule/ }).uncheck();
  await pauseDialog.getByRole('button', { name: 'Save source' }).click();
  await expect(entry.getByText('Daily at 03:30 (Asia/Tokyo), paused')).toBeVisible();
  expect((await listSources(request))[0]?.config).toMatchObject({
    watch: false,
    schedule: { enabled: false, time: '03:30', timezone: 'Asia/Tokyo' },
  });

  const actionDialog = await openEditor(page);
  await actionDialog.getByRole('radiogroup', { name: 'Action' }).getByText('Tag files', { exact: true }).click();
  await actionDialog.getByRole('button', { name: 'Save source' }).click();
  await expect(entry.getByRole('button', { name: `Tag files now: /${SOURCE_FIXTURE.directory}` })).toBeVisible();
  await expect(entry.getByRole('button', { name: /^Scan now/ })).toHaveCount(0);
  expect((await listSources(request))[0]?.config.action).toMatchObject({ kind: 'tag' });

  const restoreDialog = await openEditor(page);
  await restoreDialog.getByRole('radiogroup', { name: 'Action' }).getByText('Library scan', { exact: true }).click();
  await restoreDialog.getByRole('button', { name: 'Save source' }).click();
  await expect(entry.getByRole('button', { name: /^Tag files now/ })).toHaveCount(0);
  expect((await listSources(request))[0]?.config.action).toEqual({ kind: 'scan' });

  await entry.getByRole('button', { name: `Scan now: /${SOURCE_FIXTURE.directory}` }).click();
  await expect(page.getByRole('heading', { level: 2, name: 'Library scan' })).toBeVisible();
  await expect(page.getByText(`Manual run on source /${SOURCE_FIXTURE.directory}`)).toBeVisible();
  const jobId = openedJobId(page);
  await waitForCompletion(request, jobId);
  await expectCount(page, 'Files read', SOURCE_FIXTURE.files);
  expect(await allItems(request, jobId)).toHaveLength(SOURCE_FIXTURE.files);
  const job = (await (await request.get(`/api/jobs/${jobId}`)).json()) as Job;
  expect(job.origin).toEqual({ source_id: created?.id, trigger: 'manual' });

  await page.getByRole('navigation', { name: 'Main' }).getByRole('button', { name: 'Sources' }).click();
  await page.getByRole('button', { name: `Delete: /${SOURCE_FIXTURE.directory}` }).click();
  await page.getByRole('dialog', { name: 'Delete source' }).getByRole('button', { name: 'Delete source' }).click();
  await expect(page.getByText(/No source folders yet/)).toBeVisible();
  expect(await listSources(request)).toEqual([]);
});
