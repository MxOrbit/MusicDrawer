import { test } from './support/test.ts';
import { expect } from '@playwright/test';
import { expectJobCounts, fileBrowser, fileRow, openJob, showAllResults, startFolderJob } from './support/console.ts';
import { DUPLICATE_FIXTURE } from './support/fixture.ts';
import { pathExists } from './support/jobs.ts';
import { text } from './support/text.ts';

const { directory, first, second, secondLyrics, translatedLyrics, third, thirdTitle, unrelated } = DUPLICATE_FIXTURE;
const relative = (name: string) => `${directory}/${name}`;

test('finds duplicates, previews the permanent deletion and deletes the chosen copies with their lyrics', async ({ page, request }) => {
  const jobId = await startFolderJob(page, request, directory, 'find_duplicates');
  await expectJobCounts(request, jobId, { failed: 0 });
  await openJob(page, jobId);

  const group = page.getByRole('article', { name: thirdTitle });
  await expect(group.getByText(text('duplicates.group.count', { count: 3 }))).toBeVisible();
  await expect(group.getByText(relative(third), { exact: true }).first()).toBeVisible();
  await expect(group.getByText(text('duplicates.group.recommendation', {
    number: 3,
    reason: text('duplicates.recommendationReason.modified_time'),
  }))).toBeVisible();
  await expect(group.getByRole('columnheader').first().getByText(text('duplicates.group.copy', { number: 3 }))).toBeVisible();
  await expect(group.getByRole('checkbox', { checked: true })).toHaveCount(2);
  await expect(group.getByText(text('duplicates.evidence.identical_file')).first()).toBeVisible();
  await expect(group.getByText(text('duplicates.evidence.identical_pcm')).first()).toBeVisible();
  await expect(page.getByText(text('automaticDecision.recommendations'))).toBeVisible();

  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: 'dark' });
  await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'dark');

  const review = group.getByRole('button', { name: text('duplicates.group.deleteSelected', { count: 2 }) });
  await review.click();
  const dialog = page.getByRole('dialog', { name: text('duplicates.delete.title') });
  const audio = dialog.getByRole('list', { name: text('duplicates.delete.audioFiles') });
  await expect(audio.getByRole('listitem')).toHaveText([relative(first), relative(second)]);
  const lyrics = dialog.getByRole('list', { name: text('duplicates.delete.lyricsFiles') });
  await expect(dialog.getByText(text('musicArchive.affectedLinkCount', { count: 0 }), { exact: true })).toBeVisible();
  const expectedLyrics = [secondLyrics, ...translatedLyrics].map(relative);
  await expect(lyrics.getByRole('listitem')).toHaveCount(expectedLyrics.length);
  for (const path of expectedLyrics) await expect(lyrics.getByText(path, { exact: true })).toBeAttached();
  await lyrics.focus();
  await expect(lyrics).toBeFocused();
  await page.keyboard.press('PageDown');
  await expect.poll(() => lyrics.evaluate((list) => list.scrollTop)).toBeGreaterThan(0);

  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(review).toBeFocused();
  expect(pathExists(relative(first))).toBe(true);
  for (const path of expectedLyrics) expect(pathExists(path)).toBe(true);

  await page.keyboard.press('Enter');
  await expect(dialog.getByRole('button', { name: text('duplicates.delete.cancel') })).toBeFocused();
  await dialog.getByRole('button', { name: text('duplicates.delete.confirm', { count: 2 + expectedLyrics.length }) }).click();
  await expect(dialog).toBeHidden();
  await expect(group.getByText(text('duplicates.state.resolved'))).toBeVisible();
  await expect(group.getByText(text('duplicates.group.deletedCount', { count: 2 }))).toBeVisible();

  expect(pathExists(relative(first))).toBe(false);
  expect(pathExists(relative(second))).toBe(false);
  for (const path of expectedLyrics) expect(pathExists(path)).toBe(false);
  expect(pathExists(relative(third))).toBe(true);
  expect(pathExists(relative(unrelated))).toBe(true);

  await page.getByRole('radiogroup', { name: text('inspector.duplicatesView') }).getByText(text('inspector.files'), { exact: true }).click();
  const scanned = fileBrowser(page).getByRole('listitem');
  await showAllResults(page);
  const deletedReason = text('reasons.duplicate_deleted');
  await expect(scanned.filter({ hasText: deletedReason })).toHaveCount(2);
  for (const name of [first, second]) {
    const row = fileRow(page, name);
    await expect(row.getByText(deletedReason, { exact: true })).toBeVisible();
    await expect(row.getByRole('checkbox', { name: text('fileList.noLongerAvailable', { name }) })).toBeDisabled();
  }
  await expect(fileRow(page, unrelated)).toBeVisible();
  await expect(fileRow(page, unrelated)).not.toContainText(deletedReason);

  await page.reload();
  const reloaded = page.getByRole('article', { name: thirdTitle });
  await expect(reloaded.getByText(text('duplicates.state.resolved'))).toBeVisible();
  await expect(reloaded.getByText(text('duplicates.group.deletedCount', { count: 2 }))).toBeVisible();
  await expect(reloaded.getByRole('button', { name: /Delete \d+ selected/ })).toHaveCount(0);
});
