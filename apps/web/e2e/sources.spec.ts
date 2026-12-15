import { expect, test, type APIRequestContext, type Locator, type Page } from '@playwright/test';
import type { Job, Source } from '../src/api/types';
import { SOURCE_FIXTURE } from './support/fixture.ts';
import { jobIdFromUrl } from './support/console.ts';
import { allItems, waitForCompletion } from './support/jobs.ts';
import { text } from './support/text.ts';
import { chooseDirectory } from './support/ui.ts';

async function listSources(request: APIRequestContext): Promise<Source[]> {
  const response = await request.get('/api/sources');
  expect(response.ok()).toBe(true);
  return (await response.json()) as Source[];
}

async function tabBackToAlbumSwitch(page: Page, dialog: Locator): Promise<Locator> {
  const albums = dialog.getByRole('group', { name: text('musicArchive.albums'), exact: true });
  await albums.getByRole('radio', { name: text('musicArchive.outputMove'), exact: true }).focus();
  await page.keyboard.press('Shift+Tab');
  const toggle = albums.getByRole('switch', { name: text('musicArchive.albums'), exact: true });
  await expect(toggle).toBeFocused();
  return toggle;
}

/** The scan now button starts a job. The test opens its page from the queue, as the sidebar offers. */
async function openStartedJob(page: Page, request: APIRequestContext): Promise<string> {
  const jobs = async () => (await (await request.get('/api/jobs')).json()) as Job[];
  const known = new Set((await jobs()).map((job) => job.id));
  await page.getByRole('button', { name: 'Scan now' }).click();
  let started: Job | undefined;
  await expect.poll(async () => (started = (await jobs()).find((job) => !known.has(job.id)))).toBeDefined();
  await page.goto(`/jobs/${encodeURIComponent((started as Job).id)}`);
  return jobIdFromUrl(page);
}

test('keeps schedules independent of a manual folder scan', async ({ page, request }) => {
  expect(await listSources(request)).toEqual([]);

  await page.goto('/');
  const openAutomation = () => page.getByRole('link', { name: text('nav.sources'), exact: true }).first().click();
  await openAutomation();
  await expect(page).toHaveURL(/\/automation/);
  await expect(page.getByText('No folders configured for automation yet.')).toBeVisible();

  await page.getByRole('button', { name: 'Add folder' }).click();
  const addDialog = page.getByRole('dialog', { name: 'Add folder' });
  await expect(addDialog.getByRole('button', { name: / No schedule$/ })).toHaveCount(3);
  const newArchiveHeader = addDialog.getByRole('button', { name: `${text('musicArchive.title')} No schedule`, exact: true });
  await expect(newArchiveHeader).toBeVisible();
  for (const kind of ['group_albums', 'archive_albums']) {
    await expect(addDialog.getByText(text(`jobKind.${kind}`), { exact: true })).toHaveCount(0);
  }
  await expect(addDialog.getByText(text('jobKind.find_duplicates'), { exact: true })).toHaveCount(0);
  await expect(addDialog.getByText('Enabled', { exact: true })).toHaveCount(0);
  await expect(addDialog.getByText('Disabled', { exact: true })).toHaveCount(0);
  await newArchiveHeader.click();
  const newAlbumSwitch = await tabBackToAlbumSwitch(page, addDialog);
  await page.keyboard.press('Enter');
  await expect(addDialog).toBeVisible();
  await expect(newAlbumSwitch).toBeChecked();
  expect(await listSources(request)).toEqual([]);
  await newArchiveHeader.click();

  const watch = addDialog.getByLabel('Watch for file changes', { exact: true });
  await expect(watch).toBeHidden();
  await addDialog.getByRole('button', { name: 'Library scan No schedule', exact: true }).click();
  await expect(addDialog.getByLabel('Enable Library scan', { exact: true })).toBeChecked();
  await expect(watch).toBeVisible();
  await expect(watch).not.toBeChecked();
  await expect(addDialog.getByRole('textbox', { name: text('folderAutomation.folder'), exact: true })).toHaveValue(text('directoryPicker.root'));
  await chooseDirectory(page, SOURCE_FIXTURE.directory);
  await addDialog.getByRole('button', { name: 'Save settings' }).click();
  await expect(addDialog).toBeHidden();

  await expect(page.getByRole('heading', { name: `/${SOURCE_FIXTURE.directory}` })).toBeVisible();
  const [created] = await listSources(request);
  expect(created?.config).toEqual({ directory: SOURCE_FIXTURE.directory, watch: false, grace_seconds: 300, watch_quiet_seconds: 10, actions: [] });

  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  const editor = page.getByRole('dialog', { name: 'Edit folder automation' });
  await expect(editor.getByRole('textbox', { name: text('folderAutomation.folder'), exact: true })).toHaveValue(`/${SOURCE_FIXTURE.directory}`);
  await expect(editor.getByText('The folder cannot be changed after the source is created.')).toBeVisible();
  await expect(editor.getByRole('button', { name: 'Browse…' })).toHaveCount(0);
  const scanHeader = editor.getByRole('button', { name: /^Library scan(?: |$)/ });
  await expect(scanHeader).toHaveAccessibleName('Library scan No schedule');
  await scanHeader.click();
  const scanMaster = editor.getByLabel('Enable Library scan', { exact: true });
  await expect(scanMaster).toBeChecked();
  const timeframe = editor.getByRole('group', { name: 'Daily run times' });
  await timeframe.getByRole('button', { name: 'Add time' }).click();
  await timeframe.getByRole('button', { name: 'Add time' }).click();
  // Keep both schedules away from the browser's current local time while they are active.
  const { firstTime, secondTime } = await page.evaluate(() => {
    function later(hours: number) {
      const date = new Date(Date.now() + hours * 60 * 60 * 1000);
      return `${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`;
    }
    return { firstTime: later(2), secondTime: later(3) };
  });
  await timeframe.getByLabel('Time', { exact: true }).nth(0).fill(firstTime);
  await expect(scanHeader).not.toHaveAccessibleName(/Active schedules: 2/);
  await timeframe.getByLabel('Time', { exact: true }).nth(1).fill(secondTime);
  await expect(scanHeader).toHaveAccessibleName('Library scan Active schedules: 2');
  await editor.getByRole('button', { name: 'Save settings' }).click();
  await expect(editor).toBeHidden();

  const scanSummary = page.getByRole('list', { name: 'Action', exact: true }).getByRole('listitem')
    .filter({ has: page.getByText('Library scan', { exact: true }) });
  await expect(scanSummary.getByText('Active schedules: 2', { exact: true })).toBeVisible();
  await expect(page.getByText('Enabled', { exact: true })).toHaveCount(0);

  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  await expect(scanHeader).toHaveAccessibleName('Library scan Active schedules: 2');
  await scanHeader.click();
  const savedWatch = editor.getByLabel('Watch for file changes', { exact: true });
  await savedWatch.check();
  await expect(scanHeader).toHaveAccessibleName(/Watching for changes/);
  await scanMaster.click();
  await expect(scanHeader).toHaveAccessibleName('Library scan Disabled');
  await expect(savedWatch).toBeDisabled();
  await expect(savedWatch).toBeChecked();
  await expect(timeframe.getByLabel('Time', { exact: true }).nth(0)).toBeDisabled();
  await expect(timeframe.getByLabel('Time', { exact: true }).nth(0)).toHaveValue(firstTime);
  await expect(timeframe.getByLabel('Time', { exact: true }).nth(1)).toBeDisabled();
  await expect(timeframe.getByLabel('Time', { exact: true }).nth(1)).toHaveValue(secondTime);

  const archiveName = text('musicArchive.title');
  await editor.getByRole('button', { name: `${archiveName} No schedule`, exact: true }).click();
  await editor.getByLabel(`Enable ${archiveName}`, { exact: true }).click();
  await expect(editor.getByRole('button', { name: `${archiveName} Disabled`, exact: true })).toBeVisible();
  await editor.getByRole('button', { name: 'Tag files No schedule', exact: true }).click();
  const preferCache = editor.getByRole('checkbox', { name: text('sourceCache.prefer'), exact: true });
  await expect(preferCache).toBeChecked();
  await preferCache.uncheck();
  await editor.getByRole('button', { name: 'Save settings' }).click();
  await expect(editor).toBeHidden();

  await expect(scanSummary.getByText('Disabled', { exact: true })).toBeVisible();
  await expect(scanSummary.getByText(/^(?:Enabled|No schedule|Active schedules: \d+|Watching for changes)$/)).toHaveCount(0);
  await expect(scanSummary.getByText(new RegExp(`Daily at ${firstTime}.*paused`))).toBeVisible();
  await expect(scanSummary.getByText(new RegExp(`Daily at ${secondTime}.*paused`))).toBeVisible();
  const [updated] = await listSources(request);
  expect(updated?.config).toMatchObject({ watch: true, disabled_unconfigured_actions: ['archive_music'] });
  expect(updated?.config.actions).toMatchObject([{
    action: { kind: 'scan' },
    enabled: false,
    on_discovery: false,
    scope: 'incremental',
    schedules: [{ time: firstTime }, { time: secondTime }],
  }, {
    action: { kind: 'tag', tagging: { prefer_cache: false } },
    enabled: true,
    on_discovery: false,
    schedules: [],
  }]);

  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  await expect(scanHeader).toHaveAccessibleName('Library scan Disabled');
  await expect(editor.getByRole('button', { name: `${archiveName} Disabled`, exact: true })).toBeVisible();
  await scanHeader.click();
  await expect(savedWatch).toBeDisabled();
  await expect(savedWatch).toBeChecked();
  await editor.getByRole('button', { name: 'Tag files No schedule', exact: true }).click();
  await expect(preferCache).not.toBeChecked();
  await editor.getByRole('button', { name: 'Cancel', exact: true }).click();
  await expect(editor).toBeHidden();

  const jobId = await openStartedJob(page, request);
  await expect(page.getByRole('heading', { level: 2, name: text('jobKind.scan') })).toBeVisible();
  await page.getByRole('button', { name: text('inspector.details') }).click();
  await expect(page.getByText(`Manual run on source /${SOURCE_FIXTURE.directory}`)).toBeVisible();
  await waitForCompletion(request, jobId);
  expect(((await (await request.get(`/api/jobs/${jobId}`)).json()) as Job).updated).toBe(SOURCE_FIXTURE.files);
  expect(await allItems(request, jobId)).toHaveLength(SOURCE_FIXTURE.files);
  const job = (await (await request.get(`/api/jobs/${jobId}`)).json()) as Job;
  expect(job.origin).toEqual({ source_id: created?.id, trigger: 'manual' });

  await page.keyboard.press('Escape');
  await openAutomation();
  await page.getByRole('link', { name: `/${SOURCE_FIXTURE.directory}`, exact: true }).click();
  await expect(page.getByRole('heading', { name: `/${SOURCE_FIXTURE.directory}` })).toBeVisible();

  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  await editor.getByLabel(text('folderAutomation.grace'), { exact: true }).fill('0');
  const archiveHeader = editor.getByRole('button', { name: new RegExp(`^${archiveName}(?: |$)`) });
  await archiveHeader.click();
  await editor.getByLabel(`Enable ${archiveName}`, { exact: true }).check();
  const scope = editor.getByRole('radiogroup', { name: text('musicArchive.scopeLabel'), exact: true });
  await expect(scope.getByRole('radio', { name: text('musicArchive.scopeMode.scan'), exact: true })).toBeChecked();
  const beforeArchiveEdit = (await listSources(request))[0];
  const albumSwitch = await tabBackToAlbumSwitch(page, editor);
  await page.keyboard.press('Enter');
  await expect(editor).toBeVisible();
  await expect(albumSwitch).toBeChecked();
  expect((await listSources(request))[0]).toEqual(beforeArchiveEdit);
  await page.keyboard.press('Space');
  await expect(albumSwitch).not.toBeChecked();
  const tracks = editor.getByRole('group', { name: text('musicArchive.tracks'), exact: true });
  await tracks.getByRole('button', { name: text('musicArchive.edit') }).click();
  await tracks.getByLabel(text('musicArchive.folder'), { exact: true }).selectOption('keep');
  await tracks.getByLabel(text('musicArchive.name'), { exact: true }).selectOption('{title}');
  const archiveTimes = editor.getByRole('group', { name: 'Daily run times' });
  await archiveTimes.getByRole('button', { name: 'Add time' }).click();
  await archiveTimes.getByLabel('Time', { exact: true }).fill(firstTime);
  await editor.getByRole('button', { name: 'Save settings' }).press('Enter');
  await expect(editor).toBeHidden();

  const savedSource = (await listSources(request))[0];
  expect(savedSource?.config.actions?.find(({ action }) => action.kind === 'archive_music')).toMatchObject({
    action: { kind: 'archive_music', archive_music: { mode: 'scan', albums: null, tracks: { destination: null, filename_template: '{title}' } } },
    schedules: [{ time: firstTime }],
  });
  const runArchive = page.getByRole('button', { name: text('musicArchive.automationRun', { action: archiveName }) });
  const archiveResponse = page.waitForResponse((response) => response.request().method() === 'POST' && response.url().endsWith(`/api/sources/${created?.id}/run/archive_music`));
  await runArchive.click();
  const accepted = await archiveResponse;
  expect(accepted.status()).toBe(202);
  const archiveJob = await accepted.json() as Job;
  expect(archiveJob).toMatchObject({ kind: 'archive_music', origin: { source_id: created?.id, trigger: 'manual' } });
  await expect(page).toHaveURL(`/jobs/${archiveJob.id}`);
  await waitForCompletion(request, archiveJob.id);
  expect(((await (await request.get(`/api/jobs/${archiveJob.id}`)).json()) as Job).updated).toBe(SOURCE_FIXTURE.files);

  await openAutomation();
  await page.getByRole('link', { name: `/${SOURCE_FIXTURE.directory}`, exact: true }).click();
  await page.getByRole('button', { name: 'Remove', exact: true }).click();
  const removeDialog = page.getByRole('dialog', { name: 'Remove folder automation' });
  await removeDialog.getByRole('button', { name: 'Remove folder automation' }).click();
  await expect(page.getByText('No folders configured for automation yet.')).toBeVisible();
  expect(await listSources(request)).toEqual([]);
});

test('keeps automatic decisions and Save visible while scrolling the folder form', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.goto('/automation');
  const title = text('folderAutomation.addTitle');
  await page.getByRole('button', { name: title }).click();
  const dialog = page.getByRole('dialog', { name: title });
  const tag = dialog.getByRole('button', { name: `${text('jobKind.tag')} ${text('sources.scheduleNone')}` });
  await tag.click();
  const overwrite = dialog.getByLabel(text('tagging.overwrite'), { exact: true });
  await expect(overwrite).toBeVisible();
  await tag.hover();
  const initialTop = await tag.evaluate(button => button.getBoundingClientRect().top);
  await page.mouse.wheel(0, 500);
  await expect.poll(() => tag.evaluate(button => button.getBoundingClientRect().top)).toBeLessThan(initialTop);
  await overwrite.check();
  await dialog.getByLabel(text('folderAutomation.includeExisting'), { exact: true }).check();
  const risk = dialog.getByRole('note', { name: text('automaticDecision.warning') });
  await expect(risk).toContainText(text('automaticDecision.tags'));
  const save = dialog.getByRole('button', { name: text('folderAutomation.save') });
  await expect(risk).toBeInViewport({ ratio: 0.99 });
  await expect(save).toBeInViewport({ ratio: 0.99 });
  await tag.click();
  await expect(risk).toBeInViewport({ ratio: 0.99 });
  await expect(save).toBeInViewport({ ratio: 0.99 });

  const archive = dialog.getByRole('button', { name: `${text('musicArchive.title')} ${text('sources.scheduleNone')}`, exact: true });
  await archive.click();
  await dialog.getByRole('checkbox', { name: text('fileOrganization.updateCue'), exact: true }).uncheck();
  await archive.click();
  await expect(risk).toContainText(text('automaticDecision.attachments'));
  await expect(risk).toContainText(text('automaticDecision.tags'));
  await expect(risk).toBeInViewport({ ratio: 0.99 });
  await expect(save).toBeInViewport({ ratio: 0.99 });
});
