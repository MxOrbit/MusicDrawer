import { test } from './support/test.ts';
import { mkdirSync, readFileSync, statSync } from 'node:fs';
import { expect } from '@playwright/test';
import { expectJobCounts, fileRow, inspector, knownJobIds, newJobSince, openJob, openLibrary, openRunPanel, showAllResults, startSelectionAction, submitAction } from './support/console.ts';
import { ALBUM_ARCHIVE_FIXTURE } from './support/fixture.ts';
import { allItems, expectIdSelection, fileText, musicPath, pathExists, scanFolder } from './support/jobs.ts';
import { text } from './support/text.ts';
import { openArchiveRule, archiveRule, chooseArchiveDestination, openArchiveSection, useOfflineAlbumRule } from './support/ui.ts';

const { source, picks, destination, picksDestination, whole, complete, partial, companions } = ALBUM_ARCHIVE_FIXTURE;

test('archives a two-disc album with its attachments and splits another folder by release', async ({ page, request }) => {
  await openLibrary(page, source);
  const panel = await openRunPanel(page, 'archive_music');
  await panel.getByRole('switch', { name: text('newJob.rememberConfiguration') }).uncheck();
  const albums = await openArchiveRule(panel, 'albums');
  await chooseArchiveDestination(albums, page, destination);
  await expect(albums.getByRole('combobox', { name: text('musicArchive.disc'), exact: true })).toHaveValue('auto');
  await expect(albums.getByText(text('musicArchive.discAutoHint'), { exact: true })).toBeVisible();
  await useOfflineAlbumRule(albums);

  const before = await knownJobIds(request);
  await submitAction(panel, 'archive_music');
  const jobId = await newJobSince(request, before, 'archive_music');
  await expectJobCounts(request, jobId, { updated: whole.files.length + 2, skipped: 0, failed: 0 });

  const albumFolder = `${destination}/${whole.artist}/${whole.album}`;
  await openJob(page, jobId);
  await showAllResults(page);
  await expect(fileRow(page, '01 One.wav').getByText(`/${albumFolder}/CD1`, { exact: true })).toBeVisible();
  await expect(fileRow(page, 'unknown.wav').getByText(`/${albumFolder}/Unknown Disc`, { exact: true })).toBeVisible();

  const records = await allItems(request, jobId);
  expect(records.map(row => row.actual_path).sort()).toEqual([
    ...whole.files.map(file => `${albumFolder}/${file}`),
    `${destination}/Mixed A/Mixed Album A/mixed-a.wav`, `${destination}/Mixed B/Mixed Album B/mixed-b.wav`,
  ].sort());
  expect(fileText(`${albumFolder}/CD1/01 One.lrc`)).toBe('[00:00.00]01 One\n');
  for (const companion of companions) {
    expect(fileText(`${albumFolder}/${companion}`)).toBe(`${companion} of ${whole.album}`);
  }
  expect(pathExists(`${source}/${whole.album}`)).toBe(false);
  expect(fileText(`${source}/Mixed Bag/notes.txt`)).toBe('Unassigned notes');
  for (const release of [`${destination}/Mixed A/Mixed Album A`, `${destination}/Mixed B/Mixed Album B`]) {
    expect(pathExists(`${release}/notes.txt`)).toBe(false);
  }
});

test('moves a full and a partial album selection while preserving the unselected peer and its cover', async ({ page, request }) => {
  const scan = await scanFolder(request, picks);
  const selected = [...complete.files, partial.files[0]];
  const rows = await allItems(request, scan.id);
  const expectedIds = rows.filter(row => selected.some(name => row.path.endsWith(`/${name}`))).map(row => row.fileId);
  expect(expectedIds).toHaveLength(3);
  const peer = `${picks}/${partial.album}/${partial.files[1]}`;
  const peerBytes = readFileSync(musicPath(peer));
  const peerInode = statSync(musicPath(peer)).ino;
  const cover = `${picks}/${partial.album}/${companions[0]}`;
  const coverInode = statSync(musicPath(cover)).ino;

  await openLibrary(page, picks);
  const panel = await startSelectionAction(page, selected, text('musicArchive.title'));
  await expect(panel.locator('form').getByText(text('actions.scope', { count: 3 }), { exact: true })).toBeVisible();
  const albums = await openArchiveRule(panel, 'albums');
  await chooseArchiveDestination(albums, page, picksDestination);
  const layout = albums.getByRole('combobox', { name: text('musicArchive.folder'), exact: true });
  const layouts = await layout.locator('option').evaluateAll(options => options.map(option => (option as HTMLOptionElement).value));
  expect(layouts.indexOf('{album} ({date}) - {album_artist}')).toBeLessThan(layouts.indexOf('{album} ({date})'));
  await layout.selectOption('{album} ({date}) - {album_artist}');
  await expect(albums.getByText(text('archiveAlbums.layoutDescriptions.album_date_artist'), { exact: true })).toBeVisible();

  await openArchiveSection(albums, 'online');
  const lookup = albums.getByRole('checkbox', { name: text('archiveAlbums.lookupReleaseDate'), exact: true });
  const cache = albums.getByRole('checkbox', { name: text('sourceCache.prefer'), exact: true });
  const sources = albums.getByRole('combobox', { name: text('tagging.catalogs'), exact: true });
  const mode = albums.getByRole('radiogroup', { name: text('tagging.matchMode'), exact: true });
  const remember = panel.getByRole('switch', { name: text('newJob.rememberConfiguration'), exact: true });
  await expect(lookup).not.toBeChecked();
  await expect(sources).toBeHidden();
  await expect(remember).toBeChecked();
  await remember.uncheck();
  await lookup.check();
  await expect(sources).toBeVisible();
  await expect(cache).toBeChecked();
  await cache.uncheck();
  await lookup.uncheck();
  await expect(sources).toBeHidden();
  await expect(cache).toBeHidden();
  await expect(mode).toBeHidden();
  await expect(remember).not.toBeChecked();
  await lookup.check();
  await expect(sources).toBeVisible();
  await expect(cache).not.toBeChecked();
  await mode.getByText(text('tagging.matchModes.relaxed'), { exact: true }).click();
  await expect(albums.getByText(text('archiveAlbums.matchModeDescription.relaxed'), { exact: true })).toBeVisible();

  await layout.selectOption('{album} ({date})');
  const before = await knownJobIds(request);
  const [submitted] = await Promise.all([
    page.waitForRequest(entry => entry.method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'archive_music'),
  ]);
  const body = submitted.postDataJSON();
  expectIdSelection(body);
  expect([...body.selection.ids].sort()).toEqual(expectedIds.sort());
  expect(body).toMatchObject({ remember_configuration: false, archive_music: { albums: { lookup_release_date: true, prefer_cache: false, match_mode: 'relaxed' } } });
  const jobId = await newJobSince(request, before, 'archive_music');
  await expectJobCounts(request, jobId, { updated: 3, skipped: 0, failed: 0 });
  await openJob(page, jobId);
  await page.getByRole('button', { name: text('inspector.details'), exact: true }).click();
  await expect(inspector(page).getByText(text('tagging.matchModes.relaxed'), { exact: true })).toBeVisible();
  await expect(inspector(page).getByText(text('sourceCache.bypassed'), { exact: true })).toBeVisible();
  const statistics = inspector(page).getByRole('region', { name: text('jobControl.statistics') });
  await statistics.getByRole('button', { name: text('jobControl.statistics') }).click();
  await expect(statistics.getByText(text('jobControl.processedAlbums'), { exact: true }).locator('+ dd')).toHaveText('2');
  await expect(statistics.getByText(text('jobControl.processedFiles'), { exact: true }).locator('+ dd')).toHaveText('3');

  const completePath = `${picksDestination}/${complete.album} (2020)`;
  const partialPath = `${picksDestination}/${partial.album} (2020)`;
  expect((await allItems(request, jobId)).map(row => row.actual_path).sort()).toEqual([
    ...complete.files.map(file => `${completePath}/${file}`), `${partialPath}/${partial.files[0]}`,
  ].sort());
  expect(fileText(`${completePath}/pair-1.lrc`)).toBe('[00:00.00]pair-1\n');
  expect(fileText(`${completePath}/${companions[0]}`)).toBe(`cover of ${complete.album}`);
  expect(pathExists(`${picks}/${complete.album}/${companions[0]}`)).toBe(false);
  expect(pathExists(`${picks}/${partial.album}/${partial.files[0]}`)).toBe(false);
  expect(statSync(musicPath(peer)).ino).toBe(peerInode);
  expect(readFileSync(musicPath(peer))).toEqual(peerBytes);
  expect(statSync(musicPath(cover)).ino).toBe(coverInode);
  expect(fileText(cover)).toBe(`cover of ${partial.album}`);
  expect(fileText(`${partialPath}/${companions[0]}`)).toBe(fileText(cover));
  expect(statSync(musicPath(`${partialPath}/${companions[0]}`)).ino).not.toBe(coverInode);
});

test('keeps target extras across a valid source change and persists the switch by action', async ({ page, request }) => {
  const initial = 'Configuration Initial Source';
  const alternate = 'Configuration Alternate Source';
  const target = 'Configuration Target';
  for (const path of [initial, alternate, target]) mkdirSync(musicPath(path));

  await openLibrary(page, initial);
  let panel = await openRunPanel(page, 'archive_music');
  const remember = () => panel.getByRole('switch', { name: text('newJob.rememberConfiguration'), exact: true });
  await expect(remember()).toHaveCount(1);
  await expect(remember()).toBeChecked();
  await remember().uncheck();
  await page.reload();
  panel = await openRunPanel(page, 'tag');
  await expect(remember()).toBeChecked();
  await panel.getByRole('button', { name: text('controls.cancel'), exact: true }).click();
  panel = await openRunPanel(page, 'archive_music');
  await expect(remember()).not.toBeChecked();

  await archiveRule(panel, 'albums').getByRole('switch', { name: text('musicArchive.albums'), exact: true }).uncheck();
  await chooseArchiveDestination(await openArchiveRule(panel, 'tracks'), page, target);
  const extras = panel.getByRole('checkbox', { name: text('musicArchive.scopeExtras'), exact: true });
  await extras.check();

  async function chooseSource(directory: string) {
    await panel.getByRole('button', { name: text('newJob.browse'), exact: true }).click();
    const picker = page.getByRole('dialog', { name: text('directoryPicker.title'), exact: true });
    await picker.getByRole('button', { name: text('directoryPicker.root'), exact: true }).click();
    await picker.getByRole('button', { name: text('directoryPicker.openFolder', { name: directory }), exact: true }).click();
    await picker.getByRole('button', { name: text('directoryPicker.selectNamed', { name: directory }), exact: true }).click();
    await expect(panel.getByRole('textbox', { name: text('newJob.sourceDirectory'), exact: true })).toHaveValue(`/${directory}`);
  }

  const submit = panel.getByRole('button', { name: text('musicArchive.submit'), exact: true });
  await chooseSource(alternate);
  await expect(extras).toBeChecked();
  await expect(submit).toBeEnabled();

  await chooseSource(target);
  await expect(extras).toBeChecked();
  await expect(extras).toHaveAttribute('aria-invalid', 'true');
  await expect(submit).toBeDisabled();
  await chooseSource(alternate);
  await expect(extras).toBeChecked();
  await expect(submit).toBeEnabled();
  const before = await knownJobIds(request);
  const [accepted] = await Promise.all([
    page.waitForResponse(entry => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'archive_music'),
  ]);
  expect(accepted.ok()).toBe(true);
  expect(accepted.request().postDataJSON()).toMatchObject({
    directory: alternate, remember_configuration: false, archive_music: {
      mode: 'scan', include_target_extras: true, tracks: { destination: target },
    },
  });
  const id = await newJobSince(request, before, 'archive_music');
  await expectJobCounts(request, id, { failed: 0 });
});
