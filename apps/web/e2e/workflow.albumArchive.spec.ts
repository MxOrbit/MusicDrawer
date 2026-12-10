import { expect, test } from '@playwright/test';
import { ALBUM_ARCHIVE_FIXTURE } from './support/fixture.ts';
import { allItems, fileText, openedJobId, pathExists, readFolder, waitForCompletion } from './support/jobs.ts';
import { chooseDestination, chooseDirectory, expectCount } from './support/ui.ts';

const { source, picks, destination, picksDestination, whole, mixedFiles, complete, partial, companions } = ALBUM_ARCHIVE_FIXTURE;

test('archives a complete two-disc album whole and leaves a folder with mixed releases alone', async ({ page, request }) => {
  await page.goto('/');
  await page.getByRole('radiogroup', { name: 'Job type' }).getByText('Archive albums', { exact: true }).click();
  await chooseDirectory(page, source, 'Source folder');

  await page.getByRole('button', { name: 'Start archiving albums' }).click();
  await expect(page.getByText('Choose a destination folder.')).toBeVisible();
  await chooseDestination(page, page, destination);
  await expect(
    page.getByText(`Example: the album folder is moved to /${destination}/Example Artist/Example Album.`, { exact: false }),
  ).toBeVisible();
  await page.getByRole('button', { name: 'Start archiving albums' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Archive albums' })).toBeFocused();
  const jobId = openedJobId(page);
  await waitForCompletion(request, jobId);
  await expectCount(page, 'Moved', whole.files.length);
  await expectCount(page, 'Tracks in partial selections', 0);
  await expectCount(page, 'Tracks in mixed-release folders', mixedFiles);
  await expectCount(page, 'Errors', 0);

  const albumFolder = `${destination}/${whole.artist}/${whole.album}`;
  const movedRow = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem').filter({ hasText: '01 One.wav' });
  await expect(movedRow.getByText('Old folder')).toBeVisible();
  await expect(movedRow.getByText(`/${albumFolder}/CD1`, { exact: true })).toBeVisible();

  const archived = await readFolder(request, destination);
  expect([...archived.keys()].sort()).toEqual(whole.files.map((file) => `${albumFolder}/${file}`).sort());
  expect(archived.get(`${albumFolder}/CD1/01 One.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
  for (const companion of companions) {
    expect(fileText(`${albumFolder}/${companion}`)).toBe(`${companion} of ${whole.album}`);
  }
  expect(pathExists(`${source}/${whole.album}`)).toBe(false);

  const remaining = await readFolder(request, source);
  expect([...remaining.keys()].sort()).toEqual([`${source}/Mixed Bag/mixed-a.wav`, `${source}/Mixed Bag/mixed-b.wav`]);
  const skipped = (await allItems(request, jobId)).filter((item) => item.status === 'skipped');
  expect(skipped.map((item) => item.reason)).toEqual(['album_mixed_releases', 'album_mixed_releases']);
});

test('moves an album whose files are all selected and skips an album selected only in part', async ({ page, request }) => {
  await page.goto('/');
  await chooseDirectory(page, picks);
  await page.getByRole('button', { name: 'Start scan' }).click();
  await expectCount(page, 'Files read', complete.files.length + partial.files.length);

  const files = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem');
  for (const file of [...complete.files, partial.files[0]]) {
    await files.filter({ hasText: file }).getByRole('checkbox').check();
  }
  await page.getByRole('button', { name: 'Archive selected albums' }).click();

  const dialog = page.getByRole('dialog', { name: 'Archive albums' });
  await expect(dialog.getByText(`Archive the albums of 3 selected files from /${picks}.`)).toBeVisible();
  await chooseDestination(dialog, page, picksDestination);
  await dialog.getByRole('radio', { name: 'Album only' }).check();
  await dialog.getByRole('button', { name: 'Start archiving albums' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Archive albums' })).toBeFocused();
  const jobId = openedJobId(page);
  await waitForCompletion(request, jobId);
  await expectCount(page, 'Moved', complete.files.length);
  await expectCount(page, 'Tracks in partial selections', 1);
  await expectCount(page, 'Errors', 0);

  await page.getByRole('combobox', { name: 'Filter by outcome' }).click();
  await page.getByRole('option', { name: 'Not every file of the album was selected' }).click();
  const filtered = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem');
  await expect(filtered).toHaveCount(1);
  await expect(filtered.first()).toContainText(partial.files[0]);

  const archived = await readFolder(request, picksDestination);
  expect([...archived.keys()].sort()).toEqual(complete.files.map((file) => `${picksDestination}/${complete.album}/${file}`));
  expect(archived.get(`${picksDestination}/${complete.album}/pair-1.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
  expect(fileText(`${picksDestination}/${complete.album}/${companions[0]}`)).toBe(`cover of ${complete.album}`);
  expect(pathExists(`${picks}/${complete.album}`)).toBe(false);

  const untouched = await readFolder(request, `${picks}/${partial.album}`);
  expect([...untouched.keys()].sort()).toEqual(partial.files.map((file) => `${picks}/${partial.album}/${file}`));
  expect(fileText(`${picks}/${partial.album}/${companions[0]}`)).toBe(`cover of ${partial.album}`);
});
