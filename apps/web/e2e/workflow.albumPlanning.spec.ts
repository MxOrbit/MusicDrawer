import { test } from './support/test.ts';
import { mkdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { expect } from '@playwright/test';
import { expectJobCounts, expectReasonCounts, fileBrowser, fileRow, inspector, knownJobIds, newJobSince, openJob, openLibrary, openRunPanel, rowCheckbox, runSelectionAction, selectionBar, showAllResults, submitAction } from './support/console.ts';
import { wavFile } from './support/fixture.ts';
import { allItems, createJob, expectIdSelection, fileText, musicPath, pathExists, scanFolder, waitForCompletion } from './support/jobs.ts';
import { text } from './support/text.ts';
import { openArchiveRule, archiveRule, chooseArchiveDestination, openArchiveSection, useOfflineAlbumRule } from './support/ui.ts';

function taggedTrack(folder: string, name: string, album: string, artist: string) {
  mkdirSync(musicPath(folder), { recursive: true });
  writeFileSync(musicPath(`${folder}/${name}.wav`), wavFile({ title: name, album, artist, albumArtist: artist }));
}

test('reports a renamed album as a filterable update with source, proposed and actual paths', async ({ page, request }) => {
  const source = 'Planning names/Incoming';
  const destination = 'Planning names/Library';
  const proposed = `${destination}/Shared Name`;
  taggedTrack(source, 'Incoming Track', 'Shared Name', 'Different Artist');
  taggedTrack(proposed, 'Existing Track', 'Shared Name', 'Existing Artist');

  const job = await createJob(request, {
    kind: 'archive_music', directory: source,
    archive_music: {
      albums: { destination, directory_template: '{album}', custom_directory: true, lookup_release_date: false },
      tracks: null,
    },
  });
  await waitForCompletion(request, job.id);
  await expectReasonCounts(request, job.id, { album_disambiguated: 1 });
  const [record] = await allItems(request, job.id);
  expect(record?.status).toBe('updated');
  expect(pathExists(`${proposed}/Existing Track.wav`)).toBe(true);
  const actual = record!.actual_path.slice(0, record!.actual_path.lastIndexOf('/'));
  expect(actual).not.toBe(proposed);

  await openJob(page, job.id);
  await page.getByRole('combobox', { name: text('outcome.byReason') }).selectOption('album_disambiguated');
  const row = fileRow(page, 'Incoming Track.wav');
  await expect(row.getByText(text('reasons.album_disambiguated'), { exact: true })).toBeVisible();
  await expect(row.getByText(`/${actual}`, { exact: true })).toBeVisible();
  await row.getByRole('button', { name: text('viewer.open', { name: 'Incoming Track.wav' }), exact: true }).click();
  const details = inspector(page).getByRole('region', { name: text('diagnostics.title') });
  await expect(details.getByRole('heading', { name: text('albumPlanning.decision') })).toBeVisible();
  await expect(details.getByText(`/${source}`, { exact: true })).toBeVisible();
  await expect(details.getByText(`/${proposed}`, { exact: true })).toBeVisible();
  await expect(details.getByText(`/${actual}`, { exact: true })).toBeVisible();
  await expect(details.getByText(text('albumPlanning.causes.different_release'), { exact: true })).toBeVisible();
});

test('archives exactly 102 matching tracks from mixed folders across result pages', async ({ page, request }) => {
  const source = 'Planning mixed';
  const destination = 'Planning archived';
  mkdirSync(musicPath(destination));
  const mixedFolders = [`${source}/Mixed One`, `${source}/Mixed Two`] as const;
  const tracksPerFolder = 51;
  const expected = new Map<string, { target: string; inode: number; bytes: Buffer }>();
  for (const [folderIndex, folder] of mixedFolders.entries()) {
    for (let index = 0; index < tracksPerFolder; index++) {
      const name = `Track ${folderIndex}-${String(index).padStart(2, '0')}`;
      const release = index % 2 ? 'Release One' : 'Release Two';
      taggedTrack(folder, name, release, 'Artist');
      const path = `${folder}/${name}.wav`;
      expected.set(path, {
        target: `${destination}/Artist/${release}/${name}.wav`,
        inode: statSync(musicPath(path)).ino,
        bytes: readFileSync(musicPath(path)),
      });
    }
    writeFileSync(musicPath(`${folder}/notes.txt`), 'Keep with the source folder');
  }
  taggedTrack(mixedFolders[0], 'Unselected Peer', 'Release Two', 'Artist');
  taggedTrack(`${source}/Complete`, 'Clean Record', 'Complete Release', 'Artist');
  const unselected = [`${mixedFolders[0]}/Unselected Peer.wav`, `${source}/Complete/Clean Record.wav`];
  const untouched = unselected.map(path => ({ path, inode: statSync(musicPath(path)).ino, bytes: readFileSync(musicPath(path)) }));

  const scan = await scanFolder(request, source);
  const rows = await allItems(request, scan.id);
  const ids = new Map(rows.filter(row => expected.has(row.path)).map(row => [row.path, row.fileId]));
  expect(ids.size).toBe(102);
  expect([...ids.values()]).not.toContain(null);

  await openJob(page, scan.id);
  await showAllResults(page);
  const search = fileBrowser(page).getByRole('searchbox');
  const firstPage = page.waitForResponse(response => {
    const url = new URL(response.url());
    return url.pathname === `/api/jobs/${scan.id}/items` && url.searchParams.get('q') === 'Track'
      && url.searchParams.get('offset') === '0';
  });
  await search.fill('Track ');
  const pageResponse = await firstPage;
  expect(pageResponse.ok()).toBe(true);
  expect(await pageResponse.json()).toHaveLength(100);
  await expect(fileBrowser(page).getByText(text('fileList.selectableMatching', { count: ids.size }), { exact: true })).toBeVisible();
  await expect(rowCheckbox(page, 'Track 1-50.wav')).toHaveCount(0);
  const selectAll = fileBrowser(page).getByRole('checkbox', { name: text('fileList.selectMatching'), exact: true });
  await selectAll.click();
  await expect(selectionBar(page).getByText(text('actions.scope', { count: ids.size }), { exact: true })).toBeVisible();
  const before = await knownJobIds(request);

  await runSelectionAction(page, text('musicArchive.title'));
  const panel = inspector(page);
  await expect(panel.getByText(text('actions.scope', { count: ids.size }), { exact: true }).first()).toBeVisible();
  await chooseArchiveDestination(await openArchiveRule(panel, 'albums'), page, destination);
  await panel.getByRole('button', { name: text('controls.cancel'), exact: true }).click();
  await expect(panel).toBeHidden();
  await expect(search).toHaveValue('Track ');
  await expect(selectAll).toBeChecked();
  expect(await knownJobIds(request)).toEqual(before);

  await runSelectionAction(page, text('musicArchive.title'));
  const albums = await openArchiveRule(panel, 'albums');
  await chooseArchiveDestination(albums, page, destination);
  await useOfflineAlbumRule(albums);
  const [submission] = await Promise.all([
    page.waitForRequest(event => event.method() === 'POST' && new URL(event.url()).pathname === '/api/jobs'),
    submitAction(panel, 'archive_music'),
  ]);
  const body = submission.postDataJSON();
  expectIdSelection(body);
  expect(body).toMatchObject({ kind: 'archive_music', archive_music: { albums: { destination, lookup_release_date: false } } });
  expect([...body.selection.ids].sort()).toEqual([...ids.values()].sort());

  const jobId = await newJobSince(request, before, 'archive_music');
  await waitForCompletion(request, jobId);
  await expectJobCounts(request, jobId, { updated: ids.size, unchanged: 0, skipped: 0, failed: 0 });
  const moved = await allItems(request, jobId);
  expect(moved).toHaveLength(ids.size);
  for (const row of moved) {
    const original = expected.get(row.path)!;
    expect(row).toMatchObject({ actual_path: original.target, fileId: ids.get(row.path), status: 'updated' });
    expect(pathExists(row.path), row.path).toBe(false);
    expect(statSync(musicPath(original.target)).ino).toBe(original.inode);
    expect(readFileSync(musicPath(original.target))).toEqual(original.bytes);
  }
  for (const { path, bytes, inode } of untouched) {
    expect(statSync(musicPath(path)).ino).toBe(inode);
    expect(readFileSync(musicPath(path))).toEqual(bytes);
  }
  for (const folder of mixedFolders) expect(fileText(`${folder}/notes.txt`)).toBe('Keep with the source folder');
  for (const release of ['Release One', 'Release Two']) expect(pathExists(`${destination}/Artist/${release}/notes.txt`)).toBe(false);

  await openJob(page, jobId);
  await showAllResults(page);
  const chosen = 'Track 0-00.wav';
  await fileBrowser(page).getByRole('searchbox').fill(chosen);
  await rowCheckbox(page, chosen).check();
  await runSelectionAction(page, text('musicArchive.title'));
  await expect(panel.getByText(text('musicArchive.selectedScope'), { exact: true })).toBeVisible();
  await openArchiveSection(await openArchiveRule(panel, 'albums'), 'edit');
  await expect(archiveRule(panel, 'albums').getByRole('textbox', { name: text('archive.destination'), exact: true })).toHaveValue(`/${destination}`);
  await panel.getByRole('button', { name: text('controls.cancel'), exact: true }).click();
  await expect(rowCheckbox(page, chosen)).toBeChecked();
  expect(await knownJobIds(request)).toEqual(new Set([...before, jobId]));
});

test('keeps separate album sets and filters an unassigned track without stopping an unrelated release', async ({ page, request }) => {
  const source = 'Independent sets';
  const destination = 'Independent destination';
  mkdirSync(musicPath(destination));
  const release = 'Same Edition';
  for (const set of ['Set A', 'Set B']) {
    const folder = `${source}/${set}`;
    taggedTrack(folder, 'One', release, 'Artist');
    taggedTrack(folder, 'Two', release, 'Artist');
    writeFileSync(musicPath(`${folder}/booklet.txt`), `Booklet ${set}`);
  }
  taggedTrack(source, 'Ambiguous', release, 'Artist');
  taggedTrack(`${source}/Unaffected`, 'Other', 'Other Edition', 'Other Artist');
  const ambiguous = `${source}/Ambiguous.wav`;
  const ambiguousInode = statSync(musicPath(ambiguous)).ino;
  const ambiguousBytes = readFileSync(musicPath(ambiguous));

  await openLibrary(page, source);
  const panel = await openRunPanel(page, 'archive_music');
  const albums = await openArchiveRule(panel, 'albums');
  await chooseArchiveDestination(albums, page, destination);
  await useOfflineAlbumRule(albums);
  await openArchiveSection(albums, 'advanced');
  const merge = albums.getByRole('checkbox', { name: text('musicArchive.merge'), exact: true });
  await expect(merge).toBeChecked();
  await merge.uncheck();
  await expect(albums.getByText(text('musicArchive.separateHint'), { exact: true })).toBeVisible();

  const before = await knownJobIds(request);
  await submitAction(panel, 'archive_music');
  const jobId = await newJobSince(request, before, 'archive_music');
  await expectJobCounts(request, jobId, { updated: 5, failed: 1 }, 'partially_failed');
  await expectReasonCounts(request, jobId, { album_assignment_ambiguous: 1 });
  const rows = await allItems(request, jobId);
  const targets = new Set<string>();
  for (const set of ['Set A', 'Set B']) {
    const members = rows.filter(row => row.path.startsWith(`${source}/${set}/`));
    expect(members.map(row => row.status)).toEqual(['updated', 'updated']);
    const distinct = new Set(members.map(row => row.actual_path.slice(0, row.actual_path.lastIndexOf('/'))));
    expect(distinct.size).toBe(1);
    const [target] = distinct;
    expect(target).toMatch(`${destination}/Artist/${release}`);
    expect(fileText(`${target}/booklet.txt`)).toBe(`Booklet ${set}`);
    targets.add(target!);
  }
  expect(targets.size).toBe(2);
  expect(pathExists(`${destination}/Other Artist/Other Edition/Other.wav`)).toBe(true);
  expect(statSync(musicPath(ambiguous)).ino).toBe(ambiguousInode);
  expect(readFileSync(musicPath(ambiguous))).toEqual(ambiguousBytes);

  await openJob(page, jobId);
  await page.getByRole('combobox', { name: text('outcome.byReason'), exact: true }).selectOption('album_assignment_ambiguous');
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(1);
  await expect(fileRow(page, 'Ambiguous.wav').getByText(text('musicArchive.ambiguous'), { exact: true })).toBeVisible();
});

test('keeps an incomplete custom filename after a folder fallback, and skips when the fallback also lacks tags', async ({ page, request }) => {
  const source = 'Fallback source';
  const destination = 'Fallback destination';
  mkdirSync(musicPath(source));
  mkdirSync(musicPath(destination));
  const keep = `${source}/keep.wav`;
  const skip = `${source}/skip.wav`;
  const keepBytes = wavFile({ artist: 'Fallback Artist', title: 'Has no track number' });
  const skipBytes = wavFile();
  writeFileSync(musicPath(keep), keepBytes);
  writeFileSync(musicPath(skip), skipBytes);
  const keepInode = statSync(musicPath(keep)).ino;
  const skipInode = statSync(musicPath(skip)).ino;

  await openLibrary(page, source);
  const panel = await openRunPanel(page, 'archive_music');
  await archiveRule(panel, 'albums').getByRole('switch', { name: text('musicArchive.albums'), exact: true }).uncheck();
  const tracks = await openArchiveRule(panel, 'tracks');
  await chooseArchiveDestination(tracks, page, destination);
  await tracks.getByRole('combobox', { name: text('musicArchive.folder'), exact: true }).selectOption('custom');
  await tracks.getByRole('textbox', { name: text('archive.folderTemplate'), exact: true }).fill('{album}');
  await tracks.getByRole('combobox', { name: text('musicArchive.folderMissing'), exact: true }).selectOption('fallback');
  await tracks.getByRole('textbox', { name: text('musicArchive.fallbackFolder'), exact: true }).fill('{artist}');
  await expect(tracks.getByText(text('musicArchive.fallbackHint'), { exact: true })).toBeVisible();
  await tracks.getByRole('combobox', { name: text('musicArchive.name'), exact: true }).selectOption('custom');
  await tracks.getByRole('textbox', { name: text('archive.filenameTemplate'), exact: true }).fill('{track} - {title}');
  await tracks.getByRole('combobox', { name: text('musicArchive.nameMissing'), exact: true }).selectOption('keep');
  const before = await knownJobIds(request);
  await submitAction(panel, 'archive_music');
  const jobId = await newJobSince(request, before, 'archive_music');
  await expectJobCounts(request, jobId, { updated: 1, skipped: 1, failed: 0, missing_tags: 2 });
  await expectReasonCounts(request, jobId, { filename_preserved: 1, missing_tags: 2 });
  const outcomes = new Map((await allItems(request, jobId)).map(row => [row.path, row]));
  expect(outcomes.get(keep)).toMatchObject({ reason: 'filename_preserved', missing: ['track'] });
  expect(outcomes.get(skip)).toMatchObject({ reason: 'missing_tags', missing: ['album', 'artist'] });
  const target = `${destination}/Fallback Artist/keep.wav`;
  expect(pathExists(keep)).toBe(false);
  expect(readFileSync(musicPath(target))).toEqual(keepBytes);
  expect(statSync(musicPath(target)).ino).toBe(keepInode);
  expect(readFileSync(musicPath(skip))).toEqual(skipBytes);
  expect(statSync(musicPath(skip)).ino).toBe(skipInode);

  await openJob(page, jobId);
  const reason = page.getByRole('combobox', { name: text('outcome.byReason'), exact: true });
  await reason.selectOption('filename_preserved');
  await expect(fileRow(page, 'keep.wav').getByText(text('musicArchive.keptName'), { exact: true })).toBeVisible();
  await reason.selectOption('missing_tags');
  await expect(fileRow(page, 'keep.wav').getByText(text('musicArchive.keptName'), { exact: true })).toBeVisible();
  await expect(fileRow(page, 'skip.wav').getByText(text('reasons.missing_tags'), { exact: true })).toBeVisible();
});
