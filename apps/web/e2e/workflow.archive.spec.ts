import { expect, test } from '@playwright/test';
import { ARCHIVE_FIXTURE } from './support/fixture.ts';
import { allItems, openedJobId, readFolder, waitForCompletion } from './support/jobs.ts';
import { chooseDestination, chooseDirectory, expectCount } from './support/ui.ts';

const { source, picks, destination, artists, picksArtists } = ARCHIVE_FIXTURE;

test('archives loose tracks with their lyrics and reports every outcome', async ({ page, request }) => {
  await page.goto('/');
  await page.getByRole('radiogroup', { name: 'Job type' }).getByText('Archive loose tracks', { exact: true }).click();
  await chooseDirectory(page, source, 'Source folder');

  await page.getByRole('button', { name: 'Start archiving' }).click();
  await expect(page.getByText('Choose a destination folder.')).toBeVisible();
  await chooseDestination(page, page, destination);
  await expect(page.getByText(`Example: track01.flac is moved to /${destination}/Example Artist/track01.flac.`)).toBeVisible();
  await page.getByRole('button', { name: 'Start archiving' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Archive loose tracks' })).toBeFocused();
  const archiveJobId = openedJobId(page);
  await waitForCompletion(request, archiveJobId);
  await expectCount(page, 'Moved', ARCHIVE_FIXTURE.moved);
  await expectCount(page, 'Unchanged', 0);
  await expectCount(page, 'Album tracks left out', ARCHIVE_FIXTURE.albumTracks);
  await expectCount(page, 'Missing tags', ARCHIVE_FIXTURE.missingTags);
  await expectCount(page, 'Name collisions', ARCHIVE_FIXTURE.collisions);
  await expectCount(page, 'Errors', 0);

  const movedRow = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem').filter({ hasText: 'drop-a.wav' });
  await expect(movedRow.getByText('Old folder')).toBeVisible();
  await expect(movedRow.getByText(`/${source}`, { exact: true })).toBeVisible();
  await expect(movedRow.getByText(`/${destination}/${artists.a}`, { exact: true })).toBeVisible();

  const archived = await readFolder(request, destination);
  for (const name of ['drop-a', 'drop-c']) {
    const moved = archived.get(`${destination}/${artists.a}/${name}.wav`);
    expect(moved?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
  }
  expect(archived.has(`${destination}/${artists.b}/drop-b.wav`)).toBe(true);
  expect(archived.has(`${destination}/${artists.b}/drop-d.wav`)).toBe(true);

  const remaining = await readFolder(request, source);
  expect([...remaining.keys()].sort()).toEqual([`${source}/album-track.wav`, `${source}/drop-d.wav`, `${source}/untagged.wav`]);

  await page.getByRole('combobox', { name: 'Filter by outcome' }).click();
  await page.getByRole('option', { name: 'Destination exists' }).click();
  const filtered = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem');
  await expect(filtered).toHaveCount(ARCHIVE_FIXTURE.collisions);
  await expect(filtered.first()).toContainText('drop-d.wav');

  const tagMissing = page.getByRole('button', { name: 'Tag the file missing tags' });
  await tagMissing.click();
  const dialog = page.getByRole('dialog', { name: 'Tag files' });
  await expect(dialog.getByText(`Tag the ${ARCHIVE_FIXTURE.missingTags} file missing tags in /${source}.`)).toBeVisible();
  await dialog.getByRole('button', { name: 'Start tagging' }).click();
  await expect(page.getByRole('heading', { level: 2, name: 'Tag files' })).toBeFocused();
  const tagJobId = openedJobId(page);
  expect(tagJobId).not.toBe(archiveJobId);
  await waitForCompletion(request, tagJobId);
  expect((await allItems(request, tagJobId)).map((item) => item.path)).toEqual([`${source}/untagged.wav`]);
});

test('archives only the selected files and tags them from their new folders', async ({ page, request }) => {
  await page.goto('/');
  await chooseDirectory(page, picks);
  await page.getByRole('button', { name: 'Start scan' }).click();
  await expectCount(page, 'Files read', 3);

  const files = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem');
  await files.filter({ hasText: 'pick-a.wav' }).getByRole('checkbox').check();
  await files.filter({ hasText: 'pick-b.wav' }).getByRole('checkbox').check();
  await page.getByRole('button', { name: 'Archive selected files' }).click();

  const archiveDialog = page.getByRole('dialog', { name: 'Archive files' });
  await expect(archiveDialog.getByText(`Archive 2 selected files from /${picks}.`)).toBeVisible();
  await chooseDestination(archiveDialog, page, destination);
  await archiveDialog.getByRole('button', { name: 'Start archiving' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Archive loose tracks' })).toBeFocused();
  const archiveJobId = openedJobId(page);
  await waitForCompletion(request, archiveJobId);
  await expectCount(page, 'Moved', 2);

  const unselected = await readFolder(request, picks);
  expect([...unselected.keys()]).toEqual([`${picks}/pick-c.wav`]);
  const archived = await readFolder(request, destination);
  expect(archived.has(`${destination}/${picksArtists.one}/pick-a.wav`)).toBe(true);
  expect(archived.get(`${destination}/${picksArtists.two}/pick-b.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);

  const moved = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem');
  await moved.filter({ hasText: 'pick-a.wav' }).getByRole('checkbox').check();
  await moved.filter({ hasText: 'pick-b.wav' }).getByRole('checkbox').check();
  await page.getByRole('button', { name: 'Tag 2 selected files' }).click();
  const tagDialog = page.getByRole('dialog', { name: 'Tag files' });
  await expect(tagDialog.getByText(`Tag 2 selected files in /${destination}.`)).toBeVisible();
  await tagDialog.getByRole('button', { name: 'Start tagging' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Tag files' })).toBeFocused();
  const tagJobId = openedJobId(page);
  await waitForCompletion(request, tagJobId);
  expect((await allItems(request, tagJobId)).map((item) => item.path).sort()).toEqual([
    `${destination}/${picksArtists.one}/pick-a.wav`,
    `${destination}/${picksArtists.two}/pick-b.wav`,
  ]);
});
