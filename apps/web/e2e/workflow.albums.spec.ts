import { expect, test } from '@playwright/test';
import { expectJobCounts, expectReasonCounts, fileRow, inspector, knownJobIds, newJobSince, openJob, openLibrary, openRunPanel, showAllResults, startSelectionAction, submitAction } from './support/console.ts';
import { GROUP_FIXTURE } from './support/fixture.ts';
import { allItems, readFolder, scanFolder } from './support/jobs.ts';
import { text } from './support/text.ts';
import { chooseAlbumsFolder, chooseExtraAlbumFolder } from './support/ui.ts';

const { source, picks, destination, extraFolder, batchAlbum, picksAlbum } = GROUP_FIXTURE;

test('groups every tagged track of a folder into album folders, links them and retags the rest', async ({ page, request }) => {
  await openLibrary(page, source);
  const panel = await openRunPanel(page, 'group_albums');

  await submitAction(panel, 'group_albums');
  await expect(panel.getByText('Choose an albums folder.')).toBeVisible();
  await expect(panel.getByRole('button', { name: 'Choose link folder…' })).toHaveCount(0);
  await chooseAlbumsFolder(panel, page, destination);
  await panel.getByRole('checkbox', { name: /Also link tracks into their other releases/ }).check();
  await chooseExtraAlbumFolder(panel, page, extraFolder);
  const before = await knownJobIds(request);
  await submitAction(panel, 'group_albums');
  const groupJobId = await newJobSince(request, before, 'group_albums');

  await expectJobCounts(request, groupJobId, { updated: GROUP_FIXTURE.moved, failed: 0 });
  await expectReasonCounts(request, groupJobId, { missing_tags: GROUP_FIXTURE.missingTags });
  const groupedItems = (await allItems(request, groupJobId)).filter((item) => item.status === 'updated');
  expect(groupedItems.map((item) => item.links).sort()).toEqual([
    [`${extraFolder}/Group A.wav`],
    [`${extraFolder}/Group B.wav`],
  ]);

  await openJob(page, groupJobId);
  await showAllResults(page, request, groupJobId);
  const movedRow = fileRow(page, 'Group A.wav');
  await expect(movedRow.getByText(`/${destination}/${batchAlbum}`, { exact: true })).toBeVisible();

  const grouped = await readFolder(request, destination);
  expect([...grouped.keys()].sort()).toEqual([
    `${destination}/${batchAlbum}/Group A.wav`,
    `${destination}/${batchAlbum}/Group B.wav`,
  ]);
  expect(grouped.get(`${destination}/${batchAlbum}/Group A.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
  expect([...(await readFolder(request, source)).keys()]).toEqual([`${source}/g-loose.wav`]);

  await page.getByRole('button', { name: text('tagging.tagMissingCount', { count: GROUP_FIXTURE.missingTags }) }).click();
  await expect(inspector(page).getByText(text('tagging.scopeMissing', { count: GROUP_FIXTURE.missingTags, folder: `/${source}` }))).toBeVisible();
  const beforeTag = await knownJobIds(request);
  await submitAction(inspector(page), 'tag');
  const tagJobId = await newJobSince(request, beforeTag, 'tag');
  expect(tagJobId).not.toBe(groupJobId);
  await expectJobCounts(request, tagJobId, {});
  expect((await allItems(request, tagJobId)).map((item) => item.path)).toEqual([`${source}/g-loose.wav`]);
});

test('groups only the selected files and links them into an extra album folder', async ({ page, request }) => {
  await scanFolder(request, picks);
  await openLibrary(page, picks);
  const panel = await startSelectionAction(page, ['c-a.wav', 'c-b.wav'], text('selection.organize'), text('jobKind.group_albums'));
  await expect(panel.locator('form').getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
  await chooseAlbumsFolder(panel, page, destination);
  await panel.getByRole('checkbox', { name: /Also link tracks into their other releases/ }).check();
  await chooseExtraAlbumFolder(panel, page, extraFolder);
  const before = await knownJobIds(request);
  await submitAction(panel, 'group_albums');
  const groupJobId = await newJobSince(request, before, 'group_albums');
  await expectJobCounts(request, groupJobId, { updated: 2 });

  expect([...(await readFolder(request, picks)).keys()]).toEqual([`${picks}/c-c.wav`]);
  const grouped = await readFolder(request, destination);
  expect(grouped.has(`${destination}/${picksAlbum}/Choice A.wav`)).toBe(true);
  expect(grouped.get(`${destination}/${picksAlbum}/Choice B.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);

  const items = await allItems(request, groupJobId);
  expect(items.map((item) => item.links).sort()).toEqual([[`${extraFolder}/Choice A.wav`], [`${extraFolder}/Choice B.wav`]]);

  await openJob(page, groupJobId);
  await showAllResults(page, request, groupJobId);
  await expect(fileRow(page, 'Choice A.wav').getByText(`/${extraFolder}/Choice A.wav`)).toBeVisible();
});
