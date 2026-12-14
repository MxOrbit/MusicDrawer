import { expect, test } from '@playwright/test';
import { expectJobCounts, expectReasonCounts, fileBrowser, fileRow, inspector, knownJobIds, newJobSince, openJob, openLibrary, openRunPanel, showAllResults, startSelectionAction, submitAction } from './support/console.ts';
import { ALBUM_ARCHIVE_FIXTURE } from './support/fixture.ts';
import { allItems, fileText, pathExists, readFolder, scanFolder } from './support/jobs.ts';
import { text } from './support/text.ts';
import { chooseDestination } from './support/ui.ts';

const { source, picks, destination, picksDestination, whole, mixedFiles, complete, partial, companions } = ALBUM_ARCHIVE_FIXTURE;

test('archives a complete two-disc album whole and leaves a folder with mixed releases alone', async ({ page, request }) => {
  await openLibrary(page, source);
  const panel = await openRunPanel(page, 'archive_albums');
  await expect(panel.getByText(text('albumPlanning.archivePolicy'), { exact: true })).toBeVisible();
  await expect(panel.getByRole('checkbox', { name: text('archiveAlbums.lookupReleaseDate'), exact: true })).toBeChecked();
  await expect(panel.getByRole('radiogroup', { name: text('tagging.matchMode') })).toBeVisible();

  await expect(panel.getByRole('textbox', { name: text('archiveAlbums.destination'), exact: true })).toHaveValue(text('directoryPicker.root'));
  await chooseDestination(panel, page, destination);
  await expect(
    panel.getByText(text('archiveAlbums.example', { path: `/${destination}/Example Artist/Example Album` }), { exact: true }),
  ).toBeVisible();
  const before = await knownJobIds(request);
  await submitAction(panel, 'archive_albums');
  const jobId = await newJobSince(request, before, 'archive_albums');

  await expectJobCounts(request, jobId, { updated: whole.files.length, failed: 0 });
  await expectReasonCounts(request, jobId, { album_partial_selection: 0, album_mixed_releases: mixedFiles });

  const albumFolder = `${destination}/${whole.artist}/${whole.album}`;
  await openJob(page, jobId);
  await showAllResults(page);
  await expect(fileRow(page, '01 One.wav').getByText(`/${albumFolder}/CD1`, { exact: true })).toBeVisible();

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
  const completeFolder = `${complete.album} (2020)`;
  await scanFolder(request, picks);
  await openLibrary(page, picks);
  const panel = await startSelectionAction(
    page,
    [...complete.files, partial.files[0]],
    text('selection.organize'),
    text('jobKind.archive_albums'),
  );
  await expect(panel.locator('form').getByText(text('actions.scope', { count: 3 }), { exact: true })).toBeVisible();
  await chooseDestination(panel, page, picksDestination);
  const datedArtist = panel.getByRole('radio', { name: text('archiveAlbums.layouts.album_date_artist'), exact: true });
  const albumOnly = panel.getByRole('radio', { name: text('archiveAlbums.layouts.album'), exact: true });
  const datedArtistBox = await datedArtist.boundingBox();
  const albumOnlyBox = await albumOnly.boundingBox();
  expect(datedArtistBox).not.toBeNull();
  expect(albumOnlyBox).not.toBeNull();
  expect((datedArtistBox?.y ?? 0) < (albumOnlyBox?.y ?? 0)).toBe(true);
  await datedArtist.check();
  await expect(panel.getByText(text('archiveAlbums.layoutDescriptions.album_date_artist'), { exact: true })).toBeVisible();

  const lookup = panel.getByRole('checkbox', { name: text('archiveAlbums.lookupReleaseDate') });
  const cache = panel.getByRole('checkbox', { name: text('sourceCache.prefer'), exact: true });
  const sources = panel.getByText(text('tagging.catalogs'), { exact: true });
  const mode = panel.getByRole('radiogroup', { name: text('tagging.matchMode'), exact: true });
  await expect(lookup).toBeChecked();
  await expect(sources).toBeVisible();
  await expect(cache).toBeChecked();
  await cache.uncheck();
  await lookup.uncheck();
  await expect(sources).toBeHidden();
  await expect(cache).toBeHidden();
  await expect(mode).toBeHidden();
  await lookup.check();
  await expect(sources).toBeVisible();
  await expect(cache).not.toBeChecked();
  await mode.getByText(text('tagging.matchModes.relaxed'), { exact: true }).click();
  await expect(panel.getByText(text('archiveAlbums.matchModeDescription.relaxed'), { exact: true })).toBeVisible();

  await albumOnly.check();
  const before = await knownJobIds(request);
  const [submitted] = await Promise.all([
    page.waitForRequest((entry) => entry.method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'archive_albums'),
  ]);
  expect(submitted.postDataJSON()).toMatchObject({ archive_albums: { lookup_release_date: true, prefer_cache: false, match_mode: 'relaxed' } });
  const jobId = await newJobSince(request, before, 'archive_albums');

  await expectJobCounts(request, jobId, { updated: complete.files.length, failed: 0 });
  await expectReasonCounts(request, jobId, { album_partial_selection: 1 });

  await openJob(page, jobId);
  const reason = page.getByRole('combobox', { name: text('outcome.byReason') });
  await expect(reason.locator('option[value="album_partial_selection"]')).toHaveText(
    text('fileOrganization.reasonCount', { reason: text('reasons.album_partial_selection'), value: 1 }),
  );
  await reason.selectOption('album_partial_selection');
  const filtered = fileBrowser(page).getByRole('listitem');
  await expect(filtered).toHaveCount(1);
  await expect(filtered.first()).toContainText(partial.files[0]);
  await page.getByRole('button', { name: text('inspector.details'), exact: true }).click();
  await expect(inspector(page).locator('dd', { hasText: text('tagging.matchModes.relaxed') })).toBeVisible();
  await expect(inspector(page).locator('dd', { hasText: text('sourceCache.bypassed') })).toBeVisible();
  const statistics = inspector(page).getByRole('region', { name: text('jobControl.statistics') });
  await statistics.getByRole('button', { name: text('jobControl.statistics') }).click();
  await expect(statistics.getByText(text('jobControl.processedAlbums'), { exact: true }).locator('+ dd')).toHaveText('2');
  await expect(statistics.getByText(text('jobControl.processedFiles'), { exact: true }).locator('+ dd')).toHaveText('3');

  const archived = await readFolder(request, picksDestination);
  expect([...archived.keys()].sort()).toEqual(complete.files.map((file) => `${picksDestination}/${completeFolder}/${file}`));
  expect(archived.get(`${picksDestination}/${completeFolder}/pair-1.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
  expect(fileText(`${picksDestination}/${completeFolder}/${companions[0]}`)).toBe(`cover of ${complete.album}`);
  expect(pathExists(`${picks}/${complete.album}`)).toBe(false);

  const untouched = await readFolder(request, `${picks}/${partial.album}`);
  expect([...untouched.keys()].sort()).toEqual(partial.files.map((file) => `${picks}/${partial.album}/${file}`));
  expect(fileText(`${picks}/${partial.album}/${companions[0]}`)).toBe(`cover of ${partial.album}`);
});
