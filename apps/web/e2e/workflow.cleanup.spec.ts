import { test } from './support/test.ts';
import { mkdirSync, writeFileSync } from 'node:fs';
import { expect, type Locator, type Page } from '@playwright/test';
import { CLEANUP_CATEGORIES } from '../src/features/cleanup/options.ts';
import { inspector, openJob, openLibrary, openRunPanel, submitAction } from './support/console.ts';
import { fileText, musicPath, pathExists, waitForCompletion, type ApiJob } from './support/jobs.ts';
import type { components } from '../src/api/schema';
import { text } from './support/text.ts';

async function submitScan(page: Page, panel: Locator, directory: string, categories: readonly string[]) {
  const [response] = await Promise.all([
    page.waitForResponse((item) => item.request().method() === 'POST' && new URL(item.url()).pathname === '/api/jobs'),
    submitAction(panel, 'cleanup_scan'),
  ]);
  expect(response.request().postDataJSON()).toEqual({
    kind: 'cleanup_scan', directory, cleanup_scan: { categories }, remember_configuration: true,
  });
  expect(response.ok(), `Cleanup scan returned ${response.status()}`).toBe(true);
  return (await response.json()).id as string;
}

test('reviews read-only cleanup results across pages and confirms a protected folder explicitly', async ({ page, request }) => {
  const directory = 'T06 cleanup';
  const album = `${directory}/Album leftovers`;
  const cover = `${album}/cover.png`;
  const member = `${album}/notes-50.txt`;
  const memberDirectory = `${album}/zz-scans`;
  const nestedMember = `${memberDirectory}/notes.txt`;
  const result = `${directory}/orphan-500.lrc`;
  const lyrics = '[00:00.01]Lyrics from the scan';
  const pending = 501;
  mkdirSync(musicPath(memberDirectory), { recursive: true });
  writeFileSync(musicPath(nestedMember), 'Notes inside a selected folder');
  writeFileSync(musicPath(cover), Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aTioAAAAASUVORK5CYII=', 'base64'));
  for (let i = 0; i <= 50; i++) writeFileSync(musicPath(`${album}/notes-${String(i).padStart(2, '0')}.txt`), 'User notes');
  for (let i = 0; i < pending; i++) writeFileSync(musicPath(`${directory}/orphan-${String(i).padStart(3, '0')}.lrc`), lyrics);

  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' });
  await openLibrary(page);
  const panel = await openRunPanel(page, 'cleanup_scan');
  await panel.getByRole('button', { name: text('newJob.browse') }).click();
  const picker = page.getByRole('dialog', { name: text('directoryPicker.title') });
  await picker.getByRole('button', { name: text('directoryPicker.openFolder', { name: directory }), exact: true }).click();
  await picker.getByRole('button', { name: text('directoryPicker.selectNamed', { name: directory }), exact: true }).click();
  await expect(panel.getByRole('textbox', { name: text('newJob.directory') })).toHaveValue(`/${directory}`);

  const categorySwitch = (category: string) => panel.getByRole('switch', {
    name: text('cleanup.scanCategory', { category: text(`cleanup.category.${category}`) }), exact: true,
  });
  await expect(panel.getByRole('switch', { name: text('newJob.rememberConfiguration'), exact: true })).toBeChecked();
  await expect(panel.getByRole('switch')).toHaveCount(CLEANUP_CATEGORIES.length * 2 + 1);
  for (const category of CLEANUP_CATEGORIES) {
    await expect(categorySwitch(category)).toBeChecked();
    await categorySwitch(category).uncheck();
  }
  await expect(panel.getByText(text('cleanup.chooseCategory'))).toBeVisible();
  await expect(panel.getByRole('button', { name: text('newJob.submit.cleanup_scan'), exact: true })).toBeDisabled();
  const categories = ['orphan_lyrics', 'orphan_album_attachments'];
  for (const category of categories) await categorySwitch(category).check();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);

  const jobId = await submitScan(page, panel, directory, categories);
  await waitForCompletion(request, jobId);
  await openJob(page, jobId);
  const results = page.getByRole('region', { name: text('cleanup.results') });
  const count = (number: number) => results.getByText(text('cleanup.selectedCount', { number }), { exact: true });
  const checkbox = (path: string) => results.getByRole('checkbox', { name: text('cleanup.selectPath', { path }), exact: true });
  const inspect = (path: string) => results.getByRole('button', { name: text('cleanup.openPath', { path }), exact: true });
  const status = results.getByRole('combobox', { name: text('cleanup.filterStatus'), exact: true });
  const category = results.getByRole('combobox', { name: text('cleanup.filterCategory'), exact: true });
  const search = results.getByRole('searchbox', { name: text('cleanup.search') });
  const selectMatching = results.getByRole('button', { name: text('cleanup.selectMatching') });
  await expect(checkbox(album)).toBeVisible();
  const ordinarySelection = page.waitForResponse((item) => new URL(item.url()).pathname === `/api/jobs/${jobId}/cleanup/selection`);
  await selectMatching.click();
  expect(new URL((await ordinarySelection).url()).searchParams.has('status')).toBe(false);
  await expect(count(pending)).toBeVisible();
  await expect(checkbox(album)).not.toBeChecked();
  await results.getByRole('navigation', { name: text('cleanup.resultPages') }).getByRole('button', { name: text('cleanup.pageNumber', { number: 6 }) }).click();
  await expect(checkbox(result)).toBeChecked();
  await expect(results.getByRole('button', { name: text('cleanup.copyVisible') })).toBeEnabled();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);

  await search.fill('orphan-500.lrc');
  await category.selectOption('orphan_lyrics');
  await expect(checkbox(result)).toBeChecked();
  const preview = page.getByRole('dialog', { name: text('cleanup.entryDetails') });
  await inspect(result).focus();
  await page.keyboard.press('Enter');
  await expect(preview.getByText(lyrics, { exact: true })).toBeVisible();
  expect(fileText(result)).toBe(lyrics);
  await page.keyboard.press('Escape');
  await expect(preview).toBeHidden();
  await expect(inspect(result)).toBeFocused();
  await expect(count(pending)).toBeVisible();
  await expect(checkbox(result)).toBeChecked();

  const changed = '[00:00.01]Replacement made after reading the original';
  writeFileSync(musicPath(result), changed);
  await inspect(result).click();
  await expect(preview.getByText(text('errors.cleanup_candidate_changed'))).toBeVisible();
  await expect(preview.getByText(changed)).toBeHidden();
  await preview.getByRole('button', { name: text('controls.closeDialog') }).click();
  await results.getByRole('button', { name: text('selection.clear') }).click();
  await search.clear();
  await category.selectOption('');

  await status.selectOption('needs_confirmation');
  await results.getByRole('button', { name: text('cleanup.showMembers', { path: album }) }).click();
  const members = results.getByRole('group', { name: text('cleanup.directoryMembers', { path: album }) });
  await members.getByRole('navigation', { name: text('cleanup.memberPages') }).getByRole('button', { name: text('cleanup.pagination.next') }).click();
  await checkbox(nestedMember).check();
  await expect(checkbox(memberDirectory)).toHaveJSProperty('indeterminate', true);
  await checkbox(memberDirectory).check();
  await expect(checkbox(nestedMember)).toBeChecked();
  await expect(checkbox(nestedMember)).toBeDisabled();
  await expect(count(1)).toBeVisible();
  await checkbox(memberDirectory).uncheck();
  await checkbox(member).check();
  await expect(checkbox(album)).toHaveJSProperty('indeterminate', true);
  await expect(count(1)).toBeVisible();
  const explicitSelection = page.waitForResponse((item) => new URL(item.url()).pathname === `/api/jobs/${jobId}/cleanup/selection`);
  await selectMatching.click();
  expect(new URL((await explicitSelection).url()).searchParams.get('status')).toBe('needs_confirmation');
  await expect(checkbox(album)).toBeChecked();
  await expect(checkbox(member)).toBeChecked();
  await expect(checkbox(member)).toBeDisabled();
  await expect(count(1)).toBeVisible();
  await results.getByRole('button', { name: text('selection.copyPaths') }).click();
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe(album);

  await page.emulateMedia({ colorScheme: 'light' });
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);

  await page.setViewportSize({ width: 1024, height: 768 });
  await page.goto('/jobs');
  await page.getByRole('combobox', { name: text('history.kind') }).selectOption('cleanup_scan');
  await page.getByRole('table', { name: text('history.finished') }).getByRole('link', { name: text('jobKind.cleanup_scan') }).click();
  await expect(status).toHaveValue('needs_confirmation');
  await expect(checkbox(album)).toBeChecked();
  await expect(checkbox(member)).toBeChecked();

  await page.getByRole('button', { name: text('cleanup.scanAgain'), exact: true }).click();
  await expect(inspector(page).getByRole('textbox', { name: text('newJob.directory') })).toHaveValue(`/${directory}`);
  for (const category of CLEANUP_CATEGORIES) {
    await expect(categorySwitch(category)).toBeChecked({ checked: categories.includes(category) });
  }
  for (const category of CLEANUP_CATEGORIES) await categorySwitch(category).check();
  const nextJob = await submitScan(page, panel, directory, CLEANUP_CATEGORIES);
  expect(nextJob).not.toBe(jobId);
  await waitForCompletion(request, nextJob);
  await openJob(page, nextJob);
  await expect(checkbox(album)).not.toBeChecked();
  await expect(results.getByRole('button', { name: text('selection.clear') })).toHaveCount(0);

  const scopeResponse = await request.post('/api/jobs', {
    data: { kind: 'cleanup_scan', directory: album, cleanup_scan: { categories } },
  });
  expect(scopeResponse.status()).toBe(202);
  const scopedJob = (await scopeResponse.json()).id as string;
  await waitForCompletion(request, scopedJob);
  await openJob(page, scopedJob);
  await expect(inspect(album)).toBeVisible();
  await expect(checkbox(album)).toHaveCount(0);
  await results.getByRole('button', { name: text('cleanup.showMembers', { path: album }) }).click();
  await checkbox(cover).check();
  await expect(count(1)).toBeVisible();
});

test('runs automatic cleanup and records two confirmations under the original scan', async ({ page, request }) => {
  const directory = 'T07 cleanup';
  const clutter = `${directory}/.DS_Store`;
  const album = `${directory}/Album leftovers`;
  const attachment = `${album}/Purchase receipt.txt`;
  const untouched = `${album}/cover.jpg`;
  const selected = [`${directory}/orphan-one.lrc`, `${directory}/orphan-two.lrc`];
  const changed = `${directory}/orphan-changed.lrc`;
  mkdirSync(musicPath(album), { recursive: true });
  writeFileSync(musicPath(clutter), 'clutter');
  writeFileSync(musicPath(attachment), 'Only this member may be removed');
  writeFileSync(musicPath(untouched), 'Cover fixture');
  for (const path of [...selected, changed]) writeFileSync(musicPath(path), 'Original lyrics');

  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' });
  await openLibrary(page, directory);
  const panel = await openRunPanel(page, 'cleanup_scan');
  const field = (kind: 'scanCategory' | 'autoCleanCategory', category: string) => panel.getByRole('switch', {
    name: text(`cleanup.${kind}`, { category: text(`cleanup.category.${category}`) }), exact: true,
  });
  const scanClutter = field('scanCategory', 'system_clutter');
  const autoClutter = field('autoCleanCategory', 'system_clutter');
  await expect(autoClutter).not.toBeChecked();
  await autoClutter.check();
  await scanClutter.uncheck();
  await expect(autoClutter).not.toBeChecked();
  await expect(autoClutter).toBeDisabled();
  await scanClutter.check();
  await expect(autoClutter).not.toBeChecked();
  await autoClutter.check();
  const grace = panel.getByLabel(text('cleanup.graceHours'));
  await expect(grace).toHaveValue('24');
  await grace.fill('0');
  const [created] = await Promise.all([
    page.waitForResponse((response) => response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/jobs'),
    panel.getByRole('button', { name: text('cleanup.scanAndClean'), exact: true }).click(),
  ]);
  expect(created.status()).toBe(202);
  expect(created.request().postDataJSON().cleanup_scan.grace_hours).toBe(0);
  expect(created.request().postDataJSON().cleanup_scan.auto_clean).toEqual(['system_clutter']);
  const jobId = (await created.json()).id as string;
  await waitForCompletion(request, jobId);
  expect(pathExists(clutter)).toBe(false);
  await openJob(page, jobId);
  const results = page.getByRole('region', { name: text('cleanup.results') });
  const operations = page.getByRole('region', { name: text('cleanup.manualOperations') });
  type Operation = components['schemas']['CleanupOperation'];
  async function operationRows(): Promise<Operation[]> {
    const response = await request.get(`/api/jobs/${jobId}/cleanup/operations`);
    expect(response.ok()).toBe(true);
    return (await response.json()).items;
  }
  expect(await operationRows()).toHaveLength(0);
  const automatic = page.getByText(text('cleanup.automaticStage'), { exact: true });
  await expect(automatic).toBeVisible();
  const confirm = page.getByRole('dialog', { name: text('cleanup.confirmTitle') });
  const confirmButton = confirm.getByRole('button', { name: text('cleanup.confirmSubmit'), exact: true });
  const status = results.getByRole('combobox', { name: text('cleanup.filterStatus'), exact: true });
  const checkbox = (path: string) => results.getByRole('checkbox', { name: text('cleanup.selectPath', { path }), exact: true });
  const openMember = results.getByRole('button', { name: text('cleanup.showMembers', { path: album }) });
  const cleanPath = (path: string) => results.getByRole('button', { name: text('cleanup.cleanPath', { path }), exact: true });

  await openMember.click();
  await cleanPath(attachment).click();
  await expect(confirm).toBeVisible();
  expect(pathExists(attachment)).toBe(true);
  await confirmButton.click();
  await expect(confirm).toBeHidden();
  await expect.poll(async () => (await operationRows()).map((item) => [item.status, item.cleaned])).toEqual([['completed', 1]]);
  expect(pathExists(attachment)).toBe(false);
  expect(fileText(untouched)).toBe('Cover fixture');
  await status.selectOption('cleaned_manually');
  await openMember.click();
  const filteredMembers = results.getByRole('group', { name: text('cleanup.directoryMembers', { path: album }) });
  await expect(filteredMembers.getByRole('button', { name: text('cleanup.openPath', { path: attachment }), exact: true })).toBeVisible();
  await expect(filteredMembers.getByRole('button', { name: text('cleanup.openPath', { path: untouched }), exact: true })).toHaveCount(0);
  await status.selectOption('');

  writeFileSync(musicPath(changed), 'User replacement after the scan');
  for (const path of [...selected, changed]) await checkbox(path).check();
  await results.getByRole('button', { name: text('cleanup.cleanSelected') }).click();
  await confirmButton.click();
  await expect(confirm).toBeHidden();
  await expect.poll(async () => (await operationRows()).map((item) => [item.status, item.cleaned, item.invalidated]).sort())
    .toEqual([['completed', 1, 0], ['completed', 2, 1]]);
  for (const path of selected) expect(pathExists(path)).toBe(false);
  expect(fileText(changed)).toBe('User replacement after the scan');
  await expect(operations).toBeVisible();
  await status.selectOption('invalidated');
  await results.getByRole('combobox', { name: text('cleanup.filterReason'), exact: true }).selectOption('changed');
  await expect(results.getByRole('button', { name: text('cleanup.openPath', { path: changed }), exact: true })).toBeVisible();
  await operations.getByRole('button', { name: text('cleanup.operationItems'), exact: true }).first().click();
  await expect(operations.getByText(changed, { exact: true })).toBeVisible();
  const jobs = (await (await request.get('/api/jobs')).json()) as ApiJob[];
  expect(jobs.filter((job) => job.kind === 'cleanup_scan' && job.directory === directory).map((job) => job.id)).toEqual([jobId]);

  await page.getByRole('button', { name: text('cleanup.scanAgain'), exact: true }).click();
  await page.setViewportSize({ width: 320, height: 740 });
  await expect(grace).toHaveValue('0');
  for (const category of CLEANUP_CATEGORIES) {
    await expect(field('autoCleanCategory', category)).toBeChecked({ checked: category === 'system_clutter' });
  }
  await expect(panel.getByRole('button', { name: text('cleanup.scanAndClean'), exact: true })).toBeVisible();
  expect((await (await request.get('/api/jobs')).json() as ApiJob[])
    .filter(job => job.kind === 'cleanup_scan' && job.directory === directory).map(job => job.id)).toEqual([jobId]);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});
