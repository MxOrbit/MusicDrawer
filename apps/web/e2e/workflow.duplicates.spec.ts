import { expect, test } from '@playwright/test';
import { DUPLICATE_FIXTURE } from './support/fixture.ts';
import { openedJobId, pathExists, waitForCompletion } from './support/jobs.ts';
import { chooseDirectory, expectCount } from './support/ui.ts';

const { directory, first, second, secondLyrics, third, thirdTitle, unrelated, files } = DUPLICATE_FIXTURE;
const relative = (name: string) => `${directory}/${name}`;

test('finds duplicates, previews the permanent deletion and deletes the chosen copies with their lyrics', async ({ page, request }) => {
  await page.goto('/');
  await page.getByRole('radiogroup', { name: 'Job type' }).getByText('Find duplicates', { exact: true }).click();
  await chooseDirectory(page, directory);
  await page.getByRole('button', { name: 'Start duplicate scan' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Find duplicates' })).toBeFocused();
  await waitForCompletion(request, openedJobId(page));
  await expectCount(page, 'Files scanned', files);
  await expectCount(page, 'Deleted', 0);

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

  await expectCount(page, 'Deleted', 2);
  await expectCount(page, 'Files scanned', files);
  const scanned = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem');
  await expect(scanned.filter({ hasText: 'Deleted as a duplicate' })).toHaveCount(2);
  await expect(scanned.filter({ hasText: first })).toContainText('Deleted as a duplicate');
  await expect(scanned.filter({ hasText: unrelated })).not.toContainText('Deleted as a duplicate');

  await page.reload();
  const reloaded = page.getByRole('article', { name: thirdTitle });
  await expect(reloaded.getByText('Resolved')).toBeVisible();
  await expect(reloaded.getByText('2 copies deleted')).toBeVisible();
  await expect(reloaded.getByRole('button', { name: /Delete \d+ selected/ })).toHaveCount(0);
});
