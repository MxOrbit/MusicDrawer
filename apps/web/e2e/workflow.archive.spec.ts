import { expect, test } from '@playwright/test';
import { showAllResults, expectJobCounts, expectReasonCounts, fileBrowser, fileRow, inspector, knownJobIds, newJobSince, openJob, openLibrary, startSelectionAction, submitAction } from './support/console.ts';
import { ARCHIVE_FIXTURE } from './support/fixture.ts';
import { allItems, readFolder, scanFolder } from './support/jobs.ts';
import { text } from './support/text.ts';
import { chooseDestination } from './support/ui.ts';

const { source, picks, destination, artists, picksArtists } = ARCHIVE_FIXTURE;

test('archives loose tracks with their lyrics and reports every outcome', async ({ page, request }) => {
  await openLibrary(page, source);
  await page.getByRole('button', { name: text('library.run'), exact: true }).click();
  await page.getByRole('menuitem', { name: text('jobKind.archive_tracks'), exact: true }).click();
  const panel = inspector(page);

  await submitAction(panel, 'archive_tracks');
  await expect(panel.getByText('Choose a destination folder.')).toBeVisible();
  await chooseDestination(panel, page, destination);
  await expect(panel.getByText(`Example: track01.flac is moved to /${destination}/Example Artist/track01.flac.`)).toBeVisible();
  const before = await knownJobIds(request);
  await submitAction(panel, 'archive_tracks');
  const archiveJobId = await newJobSince(request, before, 'archive_tracks');

  await expectJobCounts(request, archiveJobId, { updated: ARCHIVE_FIXTURE.moved, unchanged: 0, failed: 0 });
  await expectReasonCounts(request, archiveJobId, {
    album_track_excluded: ARCHIVE_FIXTURE.albumTracks,
    missing_tags: ARCHIVE_FIXTURE.missingTags,
    destination_exists: ARCHIVE_FIXTURE.collisions,
  });

  await openJob(page, archiveJobId);
  await showAllResults(page, request, archiveJobId);
  const movedRow = fileRow(page, 'drop-a.wav');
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

  await page.getByRole('combobox', { name: text('outcome.byReason') }).selectOption({ label: text('reasons.destination_exists') });
  const filtered = fileBrowser(page).getByRole('listitem');
  await expect(filtered).toHaveCount(ARCHIVE_FIXTURE.collisions);
  await expect(filtered.first()).toContainText('drop-d.wav');

  await page.getByRole('button', { name: text('tagging.tagMissingCount', { count: ARCHIVE_FIXTURE.missingTags }) }).click();
  await expect(inspector(page).getByText(text('tagging.scopeMissing', { count: ARCHIVE_FIXTURE.missingTags, folder: `/${source}` }))).toBeVisible();
  const beforeTag = await knownJobIds(request);
  await submitAction(inspector(page), 'tag');
  const tagJobId = await newJobSince(request, beforeTag, 'tag');
  expect(tagJobId).not.toBe(archiveJobId);
  await expectJobCounts(request, tagJobId, {});
  expect((await allItems(request, tagJobId)).map((item) => item.path)).toEqual([`${source}/untagged.wav`]);
});

test('archives only the selected files and tags them from their new folders', async ({ page, request }) => {
  await scanFolder(request, picks);
  await openLibrary(page, picks);

  const panel = await startSelectionAction(page, ['pick-a.wav', 'pick-b.wav'], text('selection.organize'), text('jobKind.archive_tracks'));
  await expect(panel.locator('form').getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
  await chooseDestination(panel, page, destination);
  const before = await knownJobIds(request);
  await submitAction(panel, 'archive_tracks');
  const archiveJobId = await newJobSince(request, before, 'archive_tracks');
  await expectJobCounts(request, archiveJobId, { updated: 2 });

  const unselected = await readFolder(request, picks);
  expect([...unselected.keys()]).toEqual([`${picks}/pick-c.wav`]);
  const archived = await readFolder(request, destination);
  expect(archived.has(`${destination}/${picksArtists.one}/pick-a.wav`)).toBe(true);
  expect(archived.get(`${destination}/${picksArtists.two}/pick-b.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);

  await openJob(page, archiveJobId);
  const tagPanel = await startSelectionAction(page, ['pick-a.wav', 'pick-b.wav'], text('selection.tagFromSources'));
  await expect(tagPanel.locator('form').getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
  const beforeTag = await knownJobIds(request);
  await submitAction(tagPanel, 'tag');
  const tagJobId = await newJobSince(request, beforeTag, 'tag');
  await expectJobCounts(request, tagJobId, {});
  expect((await allItems(request, tagJobId)).map((item) => item.path).sort()).toEqual([
    `${destination}/${picksArtists.one}/pick-a.wav`,
    `${destination}/${picksArtists.two}/pick-b.wav`,
  ]);
});
