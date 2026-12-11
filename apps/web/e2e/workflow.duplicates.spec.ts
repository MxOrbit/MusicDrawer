import { expect, test } from '@playwright/test';
import { expectJobCounts, fileBrowser, fileRow, openJob, showAllResults, startFolderJob } from './support/console.ts';
import { DUPLICATE_FIXTURE } from './support/fixture.ts';
import { pathExists } from './support/jobs.ts';
import { text } from './support/text.ts';

const { directory, first, second, secondLyrics, third, thirdTitle, unrelated } = DUPLICATE_FIXTURE;
const relative = (name: string) => `${directory}/${name}`;

test('finds duplicates, previews the permanent deletion and deletes the chosen copies with their lyrics', async ({ page, request }) => {
  const jobId = await startFolderJob(page, request, directory, 'find_duplicates');
  await expectJobCounts(request, jobId, { failed: 0 });
  await openJob(page, jobId);

  const group = page.getByRole('article', { name: thirdTitle });
  await expect(group.getByText('3 copies')).toBeVisible();
  await expect(group.getByText(relative(third), { exact: true }).first()).toBeVisible();
  await expect(group.getByText('Recommended to keep')).toBeVisible();
  await expect(group.getByRole('checkbox', { checked: true })).toHaveCount(2);
  await expect(group.getByText('Identical file content').first()).toBeVisible();
  await expect(group.getByText('Identical decoded audio').first()).toBeVisible();

  await group.getByRole('button', { name: 'Delete 2 selected copies…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Delete copies permanently' });
  const audio = dialog.getByRole('list', { name: 'Audio files' });
  await expect(audio.getByRole('listitem')).toHaveText([relative(first), relative(second)]);
  await expect(dialog.getByRole('list', { name: 'Lyrics files' }).getByRole('listitem')).toHaveText([relative(secondLyrics)]);
  expect(pathExists(relative(first))).toBe(true);
  expect(pathExists(relative(secondLyrics))).toBe(true);

  await dialog.getByRole('button', { name: 'Delete 2 files permanently' }).click();
  await expect(dialog).toBeHidden();
  await expect(group.getByText('Resolved')).toBeVisible();
  await expect(group.getByText('2 copies deleted')).toBeVisible();

  expect(pathExists(relative(first))).toBe(false);
  expect(pathExists(relative(second))).toBe(false);
  expect(pathExists(relative(secondLyrics))).toBe(false);
  expect(pathExists(relative(third))).toBe(true);
  expect(pathExists(relative(unrelated))).toBe(true);

  await page.getByRole('radiogroup', { name: text('inspector.duplicatesView') }).getByText(text('inspector.files'), { exact: true }).click();
  const scanned = fileBrowser(page).getByRole('listitem');
  await showAllResults(page, request, jobId);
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
  await expect(reloaded.getByText('Resolved')).toBeVisible();
  await expect(reloaded.getByText('2 copies deleted')).toBeVisible();
  await expect(reloaded.getByRole('button', { name: /Delete \d+ selected/ })).toHaveCount(0);
});
