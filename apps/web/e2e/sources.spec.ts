import { expect, test, type APIRequestContext } from '@playwright/test';
import type { Job, Source } from '../src/api/types';
import { SOURCE_FIXTURE } from './support/fixture.ts';
import { allItems, openedJobId, waitForCompletion } from './support/jobs.ts';
import { chooseDirectory, expectCount } from './support/ui.ts';

async function listSources(request: APIRequestContext): Promise<Source[]> {
  const response = await request.get('/api/sources');
  expect(response.ok()).toBe(true);
  return (await response.json()) as Source[];
}

test('keeps schedules independent of a manual folder scan', async ({ page, request }) => {
  expect(await listSources(request)).toEqual([]);

  await page.goto('/');
  const nav = page.getByRole('navigation', { name: 'Main' });
  await nav.getByRole('button', { name: 'Folder Automation' }).click();
  await expect(page.getByText('No folders configured for automation yet.')).toBeVisible();

  await page.getByRole('button', { name: 'Add folder' }).click();
  const addDialog = page.getByRole('dialog', { name: 'Add folder' });
  await expect(addDialog.getByRole('checkbox', { name: 'Watch for file changes' })).not.toBeChecked();
  await expect(addDialog.getByText('Disabled', { exact: true })).toHaveCount(7);
  await chooseDirectory(page, SOURCE_FIXTURE.directory);
  await addDialog.getByRole('button', { name: 'Save settings' }).click();
  await expect(addDialog).toBeHidden();

  await expect(page.getByRole('heading', { name: `/${SOURCE_FIXTURE.directory}` })).toBeVisible();
  const [created] = await listSources(request);
  expect(created?.config).toEqual({ directory: SOURCE_FIXTURE.directory, watch: false, grace_seconds: 300, actions: [] });

  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  const editor = page.getByRole('dialog', { name: 'Edit folder automation' });
  await expect(editor.getByText('The folder cannot be changed after the source is created.')).toBeVisible();
  await expect(editor.getByRole('button', { name: 'Browse…' })).toHaveCount(0);
  await editor.getByRole('button', { name: 'Library scan Disabled' }).click();
  const timeframe = editor.getByRole('group', { name: 'Daily run times' });
  await expect(timeframe.getByText('No schedule')).toBeVisible();
  await timeframe.getByRole('button', { name: 'Add time' }).click();
  await timeframe.getByRole('button', { name: 'Add time' }).click();
  await timeframe.getByLabel('Time', { exact: true }).nth(0).fill('03:30');
  await timeframe.getByLabel('Time', { exact: true }).nth(1).fill('04:30');
  await expect(editor.getByRole('checkbox', { name: 'Enable Library scan' })).not.toBeChecked();
  await editor.getByRole('button', { name: 'Save settings' }).click();
  await expect(editor).toBeHidden();
  await expect(page.getByText(/Daily at 03:30.*paused/)).toBeVisible();
  await expect(page.getByText(/Daily at 04:30.*paused/)).toBeVisible();
  expect((await listSources(request))[0]?.config.actions).toMatchObject([{
    action: { kind: 'scan' },
    enabled: false,
    on_discovery: false,
    scope: 'incremental',
    schedules: [{ time: '03:30' }, { time: '04:30' }],
  }]);

  await page.getByRole('button', { name: 'Scan now' }).click();
  await expect(page.getByRole('heading', { level: 2, name: 'Library scan' })).toBeVisible();
  await expect(page.getByText(`Manual run on source /${SOURCE_FIXTURE.directory}`)).toBeVisible();
  const jobId = openedJobId(page);
  await waitForCompletion(request, jobId);
  await expectCount(page, 'Files read', SOURCE_FIXTURE.files);
  expect(await allItems(request, jobId)).toHaveLength(SOURCE_FIXTURE.files);
  const job = (await (await request.get(`/api/jobs/${jobId}`)).json()) as Job;
  expect(job.origin).toEqual({ source_id: created?.id, trigger: 'manual' });

  await nav.getByRole('button', { name: 'Folder Automation' }).click();
  await expect(page.getByRole('heading', { name: `/${SOURCE_FIXTURE.directory}` })).toBeVisible();
  await page.getByRole('button', { name: 'Remove', exact: true }).click();
  const removeDialog = page.getByRole('dialog', { name: 'Remove folder automation' });
  await removeDialog.getByRole('button', { name: 'Remove folder automation' }).click();
  await expect(page.getByText('No folders configured for automation yet.')).toBeVisible();
  expect(await listSources(request)).toEqual([]);
});
