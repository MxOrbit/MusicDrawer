import { test } from './support/test.ts';
import { mkdirSync, writeFileSync } from 'node:fs';
import { expect } from '@playwright/test';
import {
  expectReasonCounts, fileRow, inspector, knownJobIds, newJobSince, openJob, openLibrary, openRunPanel, submitAction,
} from './support/console.ts';
import { wavFile } from './support/fixture.ts';
import { allItems, fileText, musicPath, pathExists, waitForCompletion } from './support/jobs.ts';
import { text } from './support/text.ts';
import { openArchiveRule, chooseArchiveDestination, openArchiveSection, useOfflineAlbumRule } from './support/ui.ts';

test('keeps both tracks when album folders merge and opens a duplicate scan for the target', async ({ page, request }) => {
  const source = 'Merge incoming';
  const destination = 'Merge library';
  const artist = 'Merge Artist';
  const album = 'Merge Record';
  const target = `${destination}/${artist}/${album}`;
  const file = '01 Intro.wav';
  const tags = { artist, album, albumArtist: artist, title: 'Intro', track: 1 };
  const cue = `FILE "${file}" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n`;
  for (const folder of [source, target]) {
    mkdirSync(musicPath(folder), { recursive: true });
    writeFileSync(musicPath(`${folder}/${file}`), wavFile(tags));
    writeFileSync(musicPath(`${folder}/booklet.txt`), folder === source ? 'Incoming booklet' : 'Existing booklet');
    writeFileSync(musicPath(`${folder}/01 Intro.lrc`), folder === source ? '[00:00.00]Incoming' : '[00:00.00]Existing');
  }
  writeFileSync(musicPath(`${source}/album.cue`), cue);

  await openLibrary(page, source);
  const form = await openRunPanel(page, 'archive_music');
  const albums = await openArchiveRule(form, 'albums');
  await chooseArchiveDestination(albums, page, destination);
  await useOfflineAlbumRule(albums);
  await openArchiveSection(albums, 'advanced');
  await expect(albums.getByRole('checkbox', { name: text('musicArchive.merge'), exact: true })).toBeChecked();
  await expect(form.getByText(text('fileOrganization.policyHint.best'), { exact: true })).toBeVisible();
  await expect(form.getByRole('radio', { name: text('fileOrganization.policy.best'), exact: true })).toBeChecked();
  const updateCue = form.getByRole('checkbox', { name: text('fileOrganization.updateCue'), exact: true });
  await expect(updateCue).toBeChecked();
  await updateCue.uncheck();
  await form.getByRole('radio', { name: text('fileOrganization.policy.keep_all'), exact: true }).check();
  const before = await knownJobIds(request);
  await submitAction(form, 'archive_music');
  const jobId = await newJobSince(request, before, 'archive_music');
  await waitForCompletion(request, jobId);
  await expectReasonCounts(request, jobId, { album_collision_kept: 1, album_joined: 1 });
  const [kept] = await allItems(request, jobId, { reason: 'album_collision_kept' });
  expect(kept?.actual_path).toBe(`${target}/01 Intro (2).wav`);
  expect(pathExists(`${target}/${file}`)).toBe(true);
  expect(fileText(`${target}/01 Intro (2).lrc`)).toBe('[00:00.00]Incoming');
  expect(fileText(`${target}/01 Intro.lrc`)).toBe('[00:00.00]Existing');
  expect(fileText(`${target}/booklet (2).txt`)).toBe('Incoming booklet');
  expect(fileText(`${target}/booklet.txt`)).toBe('Existing booklet');
  expect(fileText(`${target}/album.cue`)).toBe(cue);

  await openJob(page, jobId);
  await page.getByRole('button', { name: text('inspector.details'), exact: true }).click();
  const panel = inspector(page);
  await expect(panel.getByText(text('fileOrganization.cueOff'), { exact: true })).toBeVisible();
  await expect(panel.getByText(`${text('fileOrganization.attachmentPolicy')} · ${text('fileOrganization.policy.keep_all')}`, { exact: true })).toBeVisible();
  await panel.getByRole('button', { name: text('inspector.close'), exact: true }).click();

  await page.setViewportSize({ width: 390, height: 844 });
  const reason = page.getByRole('combobox', { name: text('outcome.byReason'), exact: true });
  await expect(reason.locator('option[value="album_collision_kept"]')).toHaveText(
    text('fileOrganization.reasonCount', { reason: text('reasons.album_collision_kept'), value: 1 }),
  );
  const name = '01 Intro (2).wav';
  const row = fileRow(page, name);
  for (const code of ['album_joined', 'album_collision_kept']) {
    await reason.selectOption(code);
    await expect(row.getByText(text(`reasons.${code}`), { exact: true })).toBeVisible();
  }
  await row.getByRole('button', { name: text('viewer.open', { name }), exact: true }).click();
  const attachments = panel.getByRole('region', { name: text('fileOrganization.attachments') });
  await expect(attachments.getByText(`${target}/booklet (2).txt`, { exact: true })).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  const scanBefore = await knownJobIds(request);
  await panel.getByRole('button', { name: text('fileOrganization.findDuplicatesHere'), exact: true }).click();
  await expect(panel.getByRole('heading', { name: text('actionTitle.find_duplicates'), exact: true })).toBeVisible();
  await expect(panel.getByRole('textbox', { name: text('newJob.directory'), exact: true })).toHaveValue(`/${target}`);
  expect(await knownJobIds(request)).toEqual(scanBefore);
  await submitAction(panel, 'find_duplicates');
  const scan = await newJobSince(request, scanBefore, 'find_duplicates');
  expect((await (await request.get(`/api/jobs/${scan}`)).json()).directory).toBe(target);
});
