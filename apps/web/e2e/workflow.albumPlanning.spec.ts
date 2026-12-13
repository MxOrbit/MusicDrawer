import { mkdirSync, writeFileSync } from 'node:fs';
import { expect, test } from '@playwright/test';
import { expectReasonCounts, fileBrowser, fileRow, inspector, knownJobIds, newJobSince, openJob, rowCheckbox, submitAction } from './support/console.ts';
import { wavFile } from './support/fixture.ts';
import { allItems, createJob, musicPath, pathExists, waitForCompletion } from './support/jobs.ts';
import { text } from './support/text.ts';
import { chooseAlbumsFolder } from './support/ui.ts';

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
    kind: 'archive_albums', directory: source,
    archive_albums: { destination, directory_template: '{album}', lookup_release_date: false },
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

test('opens grouping for every mixed-folder track across result pages with another file selected', async ({ page, request }) => {
  const source = 'Planning mixed';
  const destination = 'Planning archived';
  const groups = 'Planning grouped';
  mkdirSync(musicPath(destination));
  mkdirSync(musicPath(groups));
  const mixedFolders = [`${source}/Mixed One`, `${source}/Mixed Two`];
  const tracksPerFolder = 51;
  for (const [folderIndex, folder] of mixedFolders.entries()) {
    for (let index = 0; index < tracksPerFolder; index++) {
      taggedTrack(folder, `Track ${folderIndex}-${index}`, index % 2 ? 'Release One' : 'Release Two', 'Artist');
    }
    writeFileSync(musicPath(`${folder}/notes.txt`), 'Keep with the source folder');
  }
  taggedTrack(`${source}/Complete`, 'Clean Track', 'Complete Release', 'Artist');

  const job = await createJob(request, {
    kind: 'archive_albums', directory: source,
    archive_albums: { destination, directory_template: '{album}', lookup_release_date: false },
  });
  await waitForCompletion(request, job.id);
  const affected = mixedFolders.length * tracksPerFolder;
  await expectReasonCounts(request, job.id, { album_mixed_directories: mixedFolders.length, album_mixed_releases: affected });
  const mixed = await allItems(request, job.id, { reason: 'album_mixed_releases' });
  expect(mixed).toHaveLength(affected);
  expect(mixed.every(({ fileId }) => fileId !== null)).toBe(true);

  await openJob(page, job.id);
  const search = fileBrowser(page).getByRole('searchbox');
  await search.fill('Clean Track');
  await rowCheckbox(page, 'Clean Track.wav').check();
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(1);
  const summary = page.getByRole('region', { name: text('albumPlanning.mixedTitle') });
  await expect(summary).toContainText(text('albumPlanning.mixedDirectories', { value: mixedFolders.length }));
  await expect(summary).toContainText(text('albumPlanning.mixedTracks', { value: affected }));
  const shortcut = summary.getByRole('button', { name: text('albumPlanning.groupMixedTracks'), exact: true });
  const before = await knownJobIds(request);
  await shortcut.click();
  const panel = inspector(page);
  await expect(panel.getByText(text('actions.scope', { count: affected }), { exact: true })).toBeVisible();
  await panel.getByRole('button', { name: text('controls.cancel'), exact: true }).click();
  await expect(panel).toBeHidden();
  await expect(shortcut).toBeFocused();
  await expect(search).toHaveValue('Clean Track');
  await expect(rowCheckbox(page, 'Clean Track.wav')).toBeChecked();
  expect(await knownJobIds(request)).toEqual(before);
  for (const folder of mixedFolders) expect(pathExists(`${folder}/notes.txt`)).toBe(true);

  await shortcut.click();
  await chooseAlbumsFolder(panel, page, groups);
  const submission = page.waitForRequest((event) => event.method() === 'POST' && new URL(event.url()).pathname === '/api/jobs');
  await submitAction(panel, 'group_albums');
  const body = (await submission).postDataJSON();
  expect(body).toMatchObject({ kind: 'group_albums', selection: { mode: 'files' }, group_albums: { destination: groups } });
  expect([...body.selection.ids].sort()).toEqual(mixed.map(({ fileId }) => fileId).sort());
  await waitForCompletion(request, await newJobSince(request, before, 'group_albums'));
});
