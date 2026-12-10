import { expect, test } from '@playwright/test';
import { GROUP_FIXTURE } from './support/fixture.ts';
import { allItems, openedJobId, readFolder, waitForCompletion } from './support/jobs.ts';
import { chooseAlbumsFolder, chooseDirectory, chooseExtraAlbumFolder, expectCount } from './support/ui.ts';

const { source, picks, destination, extraFolder, batchAlbum, picksAlbum } = GROUP_FIXTURE;

test('groups every tagged track of a folder into album folders, links them and retags the rest', async ({ page, request }) => {
  await page.goto('/');
  await page.getByRole('radiogroup', { name: 'Job type' }).getByText('Group into albums', { exact: true }).click();
  await chooseDirectory(page, source, 'Source folder');

  await page.getByRole('button', { name: 'Start grouping' }).click();
  await expect(page.getByText('Choose an albums folder.')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Choose link folder…' })).toHaveCount(0);
  await chooseAlbumsFolder(page, page, destination);
  await page.getByRole('checkbox', { name: /Also link tracks into their other releases/ }).check();
  await chooseExtraAlbumFolder(page, page, extraFolder);
  await page.getByRole('button', { name: 'Start grouping' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Group into albums' })).toBeFocused();
  const groupJobId = openedJobId(page);
  await waitForCompletion(request, groupJobId);
  await expectCount(page, 'Grouped', GROUP_FIXTURE.moved);
  const groupedItems = (await allItems(request, groupJobId)).filter((item) => item.status === 'updated');
  expect(groupedItems.map((item) => item.links).sort()).toEqual([
    [`${extraFolder}/Group A.wav`],
    [`${extraFolder}/Group B.wav`],
  ]);
  await expectCount(page, 'Missing tags', GROUP_FIXTURE.missingTags);
  await expectCount(page, 'Errors', 0);

  const movedRow = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem').filter({ hasText: 'Group A.wav' });
  await expect(movedRow.getByText('Old folder')).toBeVisible();
  await expect(movedRow.getByText(`/${destination}/${batchAlbum}`, { exact: true })).toBeVisible();

  const grouped = await readFolder(request, destination);
  expect([...grouped.keys()].sort()).toEqual([
    `${destination}/${batchAlbum}/Group A.wav`,
    `${destination}/${batchAlbum}/Group B.wav`,
  ]);
  expect(grouped.get(`${destination}/${batchAlbum}/Group A.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
  expect([...(await readFolder(request, source)).keys()]).toEqual([`${source}/g-loose.wav`]);

  await page.getByRole('button', { name: 'Tag the file missing tags' }).click();
  const dialog = page.getByRole('dialog', { name: 'Tag files' });
  await expect(dialog.getByText(`Tag the ${GROUP_FIXTURE.missingTags} file missing tags in /${source}.`)).toBeVisible();
  await dialog.getByRole('button', { name: 'Start tagging' }).click();
  await expect(page.getByRole('heading', { level: 2, name: 'Tag files' })).toBeFocused();
  const tagJobId = openedJobId(page);
  expect(tagJobId).not.toBe(groupJobId);
  await waitForCompletion(request, tagJobId);
  expect((await allItems(request, tagJobId)).map((item) => item.path)).toEqual([`${source}/g-loose.wav`]);
});

test('groups only the selected files and links them into an extra album folder', async ({ page, request }) => {
  await page.goto('/');
  await chooseDirectory(page, picks);
  await page.getByRole('button', { name: 'Start scan' }).click();
  await expectCount(page, 'Files read', 3);

  const files = page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem');
  await files.filter({ hasText: 'c-a.wav' }).getByRole('checkbox').check();
  await files.filter({ hasText: 'c-b.wav' }).getByRole('checkbox').check();
  await page.getByRole('button', { name: 'Group selected files into albums' }).click();

  const dialog = page.getByRole('dialog', { name: 'Group into albums' });
  await expect(dialog.getByText(`Group 2 selected files from /${picks} into albums.`)).toBeVisible();
  await chooseAlbumsFolder(dialog, page, destination);
  await dialog.getByRole('checkbox', { name: /Also link tracks into their other releases/ }).check();
  await chooseExtraAlbumFolder(dialog, page, extraFolder);
  await dialog.getByRole('button', { name: 'Start grouping' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Group into albums' })).toBeFocused();
  const groupJobId = openedJobId(page);
  await waitForCompletion(request, groupJobId);
  await expectCount(page, 'Grouped', 2);
  await expect(page.getByText(`/${extraFolder}`, { exact: true })).toBeVisible();

  expect([...(await readFolder(request, picks)).keys()]).toEqual([`${picks}/c-c.wav`]);
  const grouped = await readFolder(request, destination);
  expect(grouped.has(`${destination}/${picksAlbum}/Choice A.wav`)).toBe(true);
  expect(grouped.get(`${destination}/${picksAlbum}/Choice B.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);

  const items = await allItems(request, groupJobId);
  expect(items.map((item) => item.links).sort()).toEqual([[`${extraFolder}/Choice A.wav`], [`${extraFolder}/Choice B.wav`]]);
  await expect(files.filter({ hasText: 'Choice A.wav' }).getByText(`/${extraFolder}/Choice A.wav`)).toBeVisible();
});
