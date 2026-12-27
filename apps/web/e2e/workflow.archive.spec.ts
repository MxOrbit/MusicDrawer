import { test } from './support/test.ts';
import { lstatSync, mkdirSync, readFileSync, readlinkSync, renameSync, statSync, writeFileSync } from 'node:fs';
import { expect } from '@playwright/test';
import { showAllResults, expectJobCounts, expectReasonCounts, fileBrowser, fileRow, knownJobIds, newJobSince, openJob, openLibrary, openRunPanel, startSelectionAction, submitAction, inspector } from './support/console.ts';
import { ARCHIVE_FIXTURE, wavFile } from './support/fixture.ts';
import { allItems, expectIdSelection, fileText, jobStatus, musicPath, pathExists, readFolder, scanFolder } from './support/jobs.ts';
import { text } from './support/text.ts';
import { openArchiveRule, archiveRule, chooseArchiveDestination, openArchiveSection, useOfflineAlbumRule } from './support/ui.ts';

const { source, picks, destination, artists, picksArtists } = ARCHIVE_FIXTURE;

test('copies both album releases independently while moving loose tracks in the same keyboard-submitted run', async ({ page, request }) => {
  const input = 'Output mixed input';
  const albumsTo = 'Output album copies';
  const tracksTo = 'Output loose moves';
  for (const dir of [input, albumsTo, tracksTo]) mkdirSync(musicPath(dir));
  const albumName = 'edition.wav';
  const looseName = 'loose.wav';
  const albumSource = `${input}/${albumName}`;
  const albumCopy = `${albumsTo}/Artist/Release/${albumName}`;
  const collectionCopy = `${albumsTo}/Collection Artist/Collection/${albumName}`;
  const looseSource = `${input}/${looseName}`;
  const looseMove = `${tracksTo}/Artist/${looseName}`;
  // ID3v2.4 text frames use NUL separators for multiple values.
  const bytes = wavFile({
    artist: 'Artist', albumArtist: 'Artist\0Collection Artist', album: 'Release\0Collection', title: 'Edition', releaseDate: '2020',
  });
  writeFileSync(musicPath(albumSource), bytes);
  writeFileSync(musicPath(looseSource), wavFile({ artist: 'Artist', title: 'Loose' }));
  const albumInode = statSync(musicPath(albumSource)).ino;
  const looseInode = statSync(musicPath(looseSource)).ino;

  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: 'dark' });
  await openLibrary(page, input);
  const panel = await openRunPanel(page, 'archive_music');
  const albums = await openArchiveRule(panel, 'albums');
  const tracks = await openArchiveRule(panel, 'tracks');
  await expect(albums.getByRole('button', { name: text('musicArchive.edit'), exact: true })).toHaveAttribute('aria-expanded', 'false');
  const move = albums.getByRole('radio', { name: text('musicArchive.outputMove'), exact: true });
  await move.focus();
  await page.keyboard.press('ArrowRight');
  await expect(albums.getByRole('radio', { name: text('musicArchive.outputCopy'), exact: true })).toBeChecked();
  await expect(albums.getByText(text('musicArchive.copyRisk'), { exact: true })).toBeVisible();
  await expect(tracks.getByRole('radio', { name: text('musicArchive.outputMove'), exact: true })).toBeChecked();
  await chooseArchiveDestination(albums, page, albumsTo);
  await chooseArchiveDestination(tracks, page, tracksTo);
  await useOfflineAlbumRule(albums);
  await expect(albums.getByRole('combobox', { name: text('musicArchive.outputConflict'), exact: true })).toHaveValue('skip');
  const scope = panel.getByRole('radiogroup', { name: text('musicArchive.scopeLabel'), exact: true });
  const scan = scope.getByRole('radio', { name: text('musicArchive.scopeMode.scan'), exact: true });
  const extras = panel.getByRole('checkbox', { name: text('musicArchive.scopeExtras'), exact: true });
  await expect(scan).toBeChecked();
  await expect(extras).not.toBeChecked();
  await expect(scope).toHaveAccessibleDescription(new RegExp(`/${albumsTo}.*/${tracksTo}`));
  await scan.focus();
  await page.keyboard.press('Tab');
  await expect(extras).toBeFocused();
  await page.keyboard.press('Space');
  await expect(extras).toBeChecked();
  await page.keyboard.press('Shift+Tab');
  await expect(scan).toBeFocused();
  await page.keyboard.press('ArrowLeft');
  await expect(scope.getByRole('radio', { name: text('musicArchive.scopeMode.database'), exact: true })).toBeChecked();
  await expect(extras).toHaveCount(0);
  await page.keyboard.press('ArrowLeft');
  await expect(scope.getByRole('radio', { name: text('musicArchive.scopeMode.full'), exact: true })).toBeChecked();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);

  const before = await knownJobIds(request);
  await albums.getByRole('radio', { name: text('musicArchive.outputCopy'), exact: true }).focus();
  await page.keyboard.press('Enter');
  expect(await knownJobIds(request)).toEqual(before);
  const [submission] = await Promise.all([
    page.waitForRequest(entry => entry.method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    panel.getByRole('button', { name: text('musicArchive.submit'), exact: true }).press('Enter'),
  ]);
  expect(submission.postDataJSON().archive_music).not.toHaveProperty('include_target_extras');
  expect(submission.postDataJSON()).toMatchObject({ archive_music: {
    mode: 'full',
    albums: { destination: albumsTo, output: 'copy', conflict: 'skip', release_mode: 'copy' },
    tracks: { destination: tracksTo, include_album_tracks: false },
  } });
  const jobId = await newJobSince(request, before, 'archive_music');
  await expectJobCounts(request, jobId, { updated: 2, skipped: 0, failed: 0 });
  expect(statSync(musicPath(albumSource)).ino).toBe(albumInode);
  const copyInodes = [albumInode];
  for (const path of [albumCopy, collectionCopy]) {
    const copy = musicPath(path);
    expect(lstatSync(copy).isFile()).toBe(true);
    copyInodes.push(statSync(copy).ino);
    expect(readFileSync(copy)).toEqual(bytes);
  }
  expect(new Set(copyInodes).size).toBe(3);
  expect(pathExists(looseSource)).toBe(false);
  expect(statSync(musicPath(looseMove)).ino).toBe(looseInode);

  await page.setViewportSize({ width: 1440, height: 940 });
  await openJob(page, jobId);
  await expect(fileRow(page, albumName).getByText(`/${albumCopy}`, { exact: true })).toBeVisible();
  await page.getByRole('button', { name: text('inspector.details'), exact: true }).click();
  await expect(inspector(page).getByText(text('musicArchive.outputCopy'), { exact: true })).toBeVisible();
  await expect(inspector(page).getByText(text('musicArchive.outputMove'), { exact: true })).toBeVisible();
});

test('reports a skipped link collision then records the numbered link and lyrics when keeping both', async ({ page, request }) => {
  const input = 'Output link input';
  const shelf = 'Output link shelf';
  const file = 'song.wav';
  const occupied = `${shelf}/Artist/${file}`;
  const original = `${input}/${file}`;
  const numbered = `${shelf}/Artist/song (2).wav`;
  const lyrics = `${input}/song.lrc`;
  const linkedLyrics = `${shelf}/Artist/song (2).lrc`;
  mkdirSync(musicPath(input));
  mkdirSync(musicPath(`${shelf}/Artist`), { recursive: true });
  writeFileSync(musicPath(original), wavFile({ artist: 'Artist', title: 'Song' }));
  writeFileSync(musicPath(lyrics), '[00:00.00]Song\n');
  const occupiedBytes = wavFile({ artist: 'Artist', title: 'Already here' });
  writeFileSync(musicPath(occupied), occupiedBytes);

  for (const conflict of ['skip', 'keep_both']) {
    await openLibrary(page, input);
    const panel = await openRunPanel(page, 'archive_music');
    await archiveRule(panel, 'albums').getByRole('switch', { name: text('musicArchive.albums'), exact: true }).uncheck();
    const tracks = await openArchiveRule(panel, 'tracks');
    await tracks.getByText(text('musicArchive.outputLink'), { exact: true }).click();
    await expect(tracks.getByText(text('musicArchive.linkRisk'), { exact: true })).toBeVisible();
    const policy = tracks.getByRole('combobox', { name: text('musicArchive.outputConflict'), exact: true });
    await expect(policy).toHaveValue('skip');
    await policy.selectOption(conflict);
    await chooseArchiveDestination(tracks, page, shelf);
    const before = await knownJobIds(request);
    await submitAction(panel, 'archive_music');
    const jobId = await newJobSince(request, before, 'archive_music');
    await openJob(page, jobId);
    if (conflict === 'skip') {
      await expectJobCounts(request, jobId, { updated: 0, skipped: 1, failed: 0 });
      await expectReasonCounts(request, jobId, { destination_exists: 1 });
      await page.getByRole('combobox', { name: text('outcome.byReason') }).selectOption('destination_exists');
      await expect(fileRow(page, file).getByText(text('reasons.destination_exists'), { exact: true })).toBeVisible();
      expect(pathExists(numbered)).toBe(false);
    } else {
      await expectJobCounts(request, jobId, { updated: 1, skipped: 0, failed: 0 });
      expect(lstatSync(musicPath(numbered)).isSymbolicLink()).toBe(true);
      expect(readlinkSync(musicPath(numbered))).toBe(`../../${original}`);
      expect(lstatSync(musicPath(linkedLyrics)).isSymbolicLink()).toBe(true);
      expect(fileText(linkedLyrics)).toBe(fileText(lyrics));
      const row = fileRow(page, file);
      await expect(row.getByText(`/${numbered}`, { exact: true })).toBeVisible();
      await row.getByRole('button', { name: text('viewer.open', { name: file }), exact: true }).click();
      const diagnostics = inspector(page).getByRole('region', { name: text('diagnostics.title'), exact: true });
      await expect(diagnostics.getByText(`/${numbered}`, { exact: true })).toBeVisible();
      await expect(diagnostics.getByText(text('musicArchive.attachmentLinked'), { exact: true })).toBeVisible();
    }
    expect(readFileSync(musicPath(occupied))).toEqual(occupiedBytes);
    expect(pathExists(original)).toBe(true);
  }
});

test('archives album and loose tracks together and preserves lyrics and occupied files', async ({ page, request }) => {
  await openLibrary(page, source);
  const panel = await openRunPanel(page, 'archive_music');
  const albums = await openArchiveRule(panel, 'albums');
  const tracks = await openArchiveRule(panel, 'tracks');
  await openArchiveSection(tracks, 'edit');
  await expect(tracks.getByRole('textbox', { name: text('archive.destination'), exact: true })).toHaveValue(text('directoryPicker.root'));
  await expect(tracks.getByText(new RegExp(`^${text('musicArchive.trackScope')}`))).toBeVisible();
  await chooseArchiveDestination(albums, page, 'Archive');
  await useOfflineAlbumRule(albums);
  await chooseArchiveDestination(tracks, page, destination);
  const before = await knownJobIds(request);
  const [submission] = await Promise.all([
    page.waitForRequest(entry => entry.method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'archive_music'),
  ]);
  expect(submission.postDataJSON()).toMatchObject({
    kind: 'archive_music', directory: source,
    archive_music: { albums: { destination: 'Archive' }, tracks: { destination, include_album_tracks: false } },
  });
  expect(submission.postDataJSON()).not.toHaveProperty('selection');
  const archiveJobId = await newJobSince(request, before, 'archive_music');

  await expectJobCounts(request, archiveJobId, { updated: 5, unchanged: 0, failed: 0 });
  await expectReasonCounts(request, archiveJobId, { missing_tags: ARCHIVE_FIXTURE.missingTags });

  await openJob(page, archiveJobId);
  await showAllResults(page);
  const movedRow = fileRow(page, 'drop-a.wav');
  await expect(movedRow.getByText(`/${source}`, { exact: true })).toBeVisible();
  await expect(movedRow.getByText(`/${destination}/${artists.a}`, { exact: true })).toBeVisible();

  const archived = await readFolder(request, destination);
  for (const name of ['drop-a', 'drop-c']) {
    const moved = archived.get(`${destination}/${artists.a}/${name}.wav`);
    expect(moved?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
    expect(fileText(`${destination}/${artists.a}/${name}.lrc`)).toBe(`[00:00.00]${name}\n`);
  }
  expect(archived.has(`${destination}/${artists.b}/drop-b.wav`)).toBe(true);
  expect(archived.get(`${destination}/${artists.b}/drop-d.wav`)?.media?.title).toBe('Already Here');
  expect(archived.get(`${destination}/${artists.b}/drop-d (2).wav`)?.media?.title).toBe('Drop D');
  expect((await readFolder(request, 'Archive')).get('Archive/Various Artists/Drop Album/album-track.wav')?.media?.album).toBe('Drop Album');

  const remaining = await readFolder(request, source);
  expect([...remaining.keys()]).toEqual([`${source}/untagged.wav`]);

  await page.getByRole('combobox', { name: text('outcome.byReason') }).selectOption('missing_tags');
  const filtered = fileBrowser(page).getByRole('listitem');
  await expect(filtered).toHaveCount(1);
  await expect(filtered.first()).toContainText('untagged.wav');

  const tagPanel = await startSelectionAction(page, ['untagged.wav'], text('selection.tagFromSources'));
  await expect(tagPanel.locator('form').getByText(text('actions.scope', { count: 1 }), { exact: true })).toBeVisible();
  const beforeTag = await knownJobIds(request);
  await submitAction(tagPanel, 'tag');
  const tagJobId = await newJobSince(request, beforeTag, 'tag');
  expect(tagJobId).not.toBe(archiveJobId);
  await expectJobCounts(request, tagJobId, {});
  expect((await allItems(request, tagJobId)).map((item) => item.path)).toEqual([`${source}/untagged.wav`]);
});

test('archives only the selected files and tags them from their new folders', async ({ page, request }) => {
  await scanFolder(request, picks);
  await openLibrary(page, picks);

  const panel = await startSelectionAction(page, ['pick-a.wav', 'pick-b.wav'], text('musicArchive.title'));
  await expect(panel.locator('form').getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
  await expect(panel.getByText(text('musicArchive.selectedHint'), { exact: true })).toBeVisible();
  const albums = archiveRule(panel, 'albums');
  const tracks = await openArchiveRule(panel, 'tracks');
  await expect(panel.getByRole('radiogroup', { name: text('musicArchive.scopeLabel'), exact: true })).toHaveCount(0);
  await albums.getByRole('switch', { name: text('musicArchive.albums'), exact: true }).uncheck();
  await tracks.getByRole('combobox', { name: text('musicArchive.trackRange'), exact: true }).selectOption('all');
  await chooseArchiveDestination(tracks, page, destination);
  const before = await knownJobIds(request);
  const [submission] = await Promise.all([
    page.waitForRequest(entry => entry.method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'archive_music'),
  ]);
  const body = submission.postDataJSON();
  expectIdSelection(body);
  expect(body).toMatchObject({
    archive_music: {
      mode: 'scan',
      include_target_extras: false,
      albums: null,
      tracks: { destination, include_album_tracks: true },
    },
  });
  const archiveJobId = await newJobSince(request, before, 'archive_music');
  await expectJobCounts(request, archiveJobId, { updated: 2 });
  expect((await jobStatus(request, archiveJobId)).selected_count).toBe(2);

  const unselected = await readFolder(request, picks);
  expect([...unselected.keys()]).toEqual([`${picks}/pick-c.wav`]);
  const archived = await readFolder(request, destination);
  expect(archived.has(`${destination}/${picksArtists.one}/pick-a.wav`)).toBe(true);
  expect(archived.get(`${destination}/${picksArtists.two}/pick-b.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);

  await openJob(page, archiveJobId);
  const scope = text('actions.scope', { count: 2 });
  await expect(page.getByRole('main').getByText(new RegExp(`^${scope}`))).toBeVisible();
  await page.getByRole('button', { name: text('inspector.details'), exact: true }).click();
  const details = inspector(page);
  await expect(details.getByText(text('musicArchive.selectedScope'), { exact: true }).locator('+ dd')).toHaveText(scope);
  await details.getByRole('button', { name: text('inspector.closeLabel'), exact: true }).click();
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

test('rejects a reviewed selection if a file was replaced before submission', async ({ page, request }) => {
  const folder = 'Archive reviewed selection';
  const first = `${folder}/first.wav`;
  const second = `${folder}/second.wav`;
  const firstBytes = wavFile({ artist: 'Selected Artist', title: 'Original One' });
  const secondBytes = wavFile({ artist: 'Selected Artist', title: 'Original Two' });
  const replacement = wavFile({ artist: 'Selected Artist', title: 'Replacement' }, 2);
  mkdirSync(musicPath(folder));
  writeFileSync(musicPath(first), firstBytes);
  writeFileSync(musicPath(second), secondBytes);
  const secondInode = statSync(musicPath(second)).ino;
  const scan = await scanFolder(request, folder);
  const files = await allItems(request, scan.id);
  expect(files.map(file => file.path).sort()).toEqual([first, second]);
  const reviewedIds = files.map(file => file.fileId);
  expect(reviewedIds).not.toContain(null);

  await openLibrary(page, folder);
  const panel = await startSelectionAction(page, ['first.wav', 'second.wav'], text('musicArchive.title'));
  await expect(panel.getByText(text('actions.scope', { count: 2 }), { exact: true }).first()).toBeVisible();
  await archiveRule(panel, 'albums').getByRole('switch', { name: text('musicArchive.albums'), exact: true }).uncheck();
  const tracks = await openArchiveRule(panel, 'tracks');
  await openArchiveSection(tracks, 'edit');
  await tracks.getByRole('combobox', { name: text('musicArchive.folder'), exact: true }).selectOption('keep');
  await tracks.getByRole('combobox', { name: text('musicArchive.name'), exact: true }).selectOption('{title}');

  const stage = musicPath(`${folder}/replacement.tmp`);
  writeFileSync(stage, replacement);
  renameSync(stage, musicPath(first));
  const replacementInode = statSync(musicPath(first)).ino;
  const observation = await request.post('/api/library/scan-file', { data: { path: first } });
  expect(observation.ok()).toBe(true);
  const observed = await observation.json();
  expect(observed.change).toBe('replaced');
  expect(typeof observed.file.id).toBe('string');
  expect(reviewedIds).not.toContain(observed.file.id);

  const before = await knownJobIds(request);
  const [response] = await Promise.all([
    page.waitForResponse(entry => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'archive_music'),
  ]);
  const submitted = response.request().postDataJSON();
  expectIdSelection(submitted);
  expect([...submitted.selection.ids].sort()).toEqual(reviewedIds.sort());
  expect(response.status()).toBe(409);
  expect(await response.json()).toEqual({ code: 'selection_changed' });
  await expect(panel.getByRole('alert')).toBeVisible();
  expect(await knownJobIds(request)).toEqual(before);
  expect(statSync(musicPath(first)).ino).toBe(replacementInode);
  expect(readFileSync(musicPath(first))).toEqual(replacement);
  expect(statSync(musicPath(second)).ino).toBe(secondInode);
  expect(readFileSync(musicPath(second))).toEqual(secondBytes);
});
