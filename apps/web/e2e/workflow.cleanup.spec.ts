import { mkdirSync, writeFileSync } from 'node:fs';
import { expect, test, type Locator, type Page } from '@playwright/test';
import { CLEANUP_CATEGORIES } from '../src/features/cleanup/options.ts';
import { inspector, openJob, openLibrary, openRunPanel, submitAction } from './support/console.ts';
import { fileText, musicPath, waitForCompletion } from './support/jobs.ts';
import { text } from './support/text.ts';

async function submitScan(page: Page, panel: Locator, directory: string, categories: readonly string[]) {
  const [response] = await Promise.all([
    page.waitForResponse((item) => item.request().method() === 'POST' && new URL(item.url()).pathname === '/api/jobs'),
    submitAction(panel, 'cleanup_scan'),
  ]);
  expect(response.request().postDataJSON()).toEqual({ kind: 'cleanup_scan', directory, cleanup_scan: { categories } });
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

  const categorySwitch = (category: string) => panel.getByRole('switch', { name: text(`cleanup.category.${category}`), exact: true });
  await expect(panel.getByRole('switch')).toHaveCount(8);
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
    if (categories.includes(category)) await expect(categorySwitch(category)).toBeChecked();
    else await expect(categorySwitch(category)).not.toBeChecked();
  }
  const nextJob = await submitScan(page, panel, directory, categories);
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
