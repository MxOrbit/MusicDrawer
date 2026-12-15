import { mkdirSync, readFileSync, utimesSync, writeFileSync } from 'node:fs';
import { expect, test, type Page } from '@playwright/test';
import {
  expectJobCounts, expectReasonCounts, fileBrowser, fileRow, inspector, openJob, openLibrary, openRunPanel, startSelectionAction,
  submitAction,
} from './support/console.ts';
import { wavFile } from './support/fixture.ts';
import { allItems, musicPath, pathExists } from './support/jobs.ts';
import { text, useLocale } from './support/text.ts';
import { archiveRule, chooseArchiveDestination, labelIsWhole, openArchiveSection } from './support/ui.ts';

const selectionLabel = (key: string) => text(`musicArchive.selection.${key}`);

async function chooseOtherCopiesFolder(page: Page, segments: readonly string[]) {
  await page.getByRole('button', { name: selectionLabel('chooseDirectory'), exact: true }).click();
  const picker = page.getByRole('dialog', { name: selectionLabel('chooseDirectory'), exact: true });
  await picker.getByRole('button', { name: text('directoryPicker.root'), exact: true }).click();
  for (const name of segments) {
    await picker.getByRole('button', { name: text('directoryPicker.openFolder', { name }), exact: true }).click();
  }
  await picker.getByRole('button', { name: text('directoryPicker.selectNamed', { name: segments.at(-1)! }), exact: true }).click();
}

test('moves an unselected copy into an excluded subfolder and hands off live result IDs', async ({ page, request }) => {
  const input = 'T05 loose tracks';
  const output = 'T05 archive destination';
  const parked = 'Other copies';
  const chosen = 'newer.wav';
  const other = 'older.wav';
  const parkedPath = `${input}/${parked}/${other}`;
  const formerCopy = `${input}/${other}`;
  const currentWinner = `${output}/Artist/${chosen}`;
  const winnerSource = `${input}/${chosen}`;
  const preexisting = `${input}/${parked}/already parked.wav`;
  const bytes = wavFile({ artist: 'Artist', title: 'T05 track' }, 3000);
  mkdirSync(musicPath(`${input}/${parked}`), { recursive: true });
  mkdirSync(musicPath(output));
  for (const path of [winnerSource, formerCopy, preexisting]) writeFileSync(musicPath(path), bytes);
  utimesSync(musicPath(formerCopy), new Date('2020-01-01'), new Date('2020-01-01'));
  utimesSync(musicPath(winnerSource), new Date('2021-01-01'), new Date('2021-01-01'));

  await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' });
  await openLibrary(page, input);
  await page.getByRole('combobox', { name: text('language.label'), exact: true }).selectOption('zh-CN');
  await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN');
  await page.setViewportSize({ width: 390, height: 844 });
  useLocale('zh-CN');
  try {
    const panel = await openRunPanel(page, 'archive_music');
    await archiveRule(panel, 'albums').getByRole('switch').uncheck();
    const tracks = archiveRule(panel, 'tracks');
    const keep = tracks.getByRole('radio', { name: selectionLabel('disposition.keep'), exact: true });
    const remove = tracks.getByRole('radio', { name: selectionLabel('disposition.delete'), exact: true });
    const best = tracks.getByRole('radio', { name: selectionLabel('strategy.best'), exact: true });
    const independent = tracks.getByRole('radio', { name: selectionLabel('strategy.independent'), exact: true });
    const paths = tracks.getByRole('button', { name: text('musicArchive.edit'), exact: true });
    const warning = panel.getByRole('note', { name: text('automaticDecision.warning'), exact: true });
    await expect(independent).toBeChecked();
    expect((await independent.boundingBox())!.x).toBe((await best.boundingBox())!.x);
    expect((await independent.boundingBox())!.y).toBeLessThan((await best.boundingBox())!.y);
    await paths.click();
    const layout = tracks.getByLabel(text('musicArchive.folder'), { exact: true });
    await layout.selectOption('keep');
    await expect(best).toHaveCount(0);
    await layout.selectOption('{artist}');
    await expect(best).toBeVisible();
    await chooseArchiveDestination(tracks, page, output);
    await paths.click();
    await independent.focus();
    await page.keyboard.press('ArrowDown');
    await expect(best).toBeChecked();
    await expect(keep).toBeChecked();
    await expect(paths).toHaveAttribute('aria-expanded', 'false');
    await tracks.getByText(text('musicArchive.outputLink'), { exact: true }).click();
    await expect(best).toBeChecked();
    await expect(tracks.getByRole('radio', { name: selectionLabel('strategy.merge'), exact: true })).toHaveCount(0);
    await expect(warning).toContainText(selectionLabel('risk.link'));
    await tracks.getByText(text('musicArchive.outputMove'), { exact: true }).click();
    await remove.check();
    await expect(warning).toContainText(selectionLabel('risk.delete'));
    await expect(warning).toBeInViewport({ ratio: 0.99 });
    await tracks.getByText(text('musicArchive.outputCopy'), { exact: true }).click();
    await expect(remove).toHaveCount(0);
    await expect(warning).not.toContainText(selectionLabel('risk.delete'));
    await tracks.getByText(text('musicArchive.outputMove'), { exact: true }).click();
    await expect(keep).toBeChecked();
    await tracks.getByRole('radio', { name: selectionLabel('disposition.move_to_directory'), exact: true }).check();
    await chooseOtherCopiesFolder(page, [input]);
    await expect(panel.getByText(selectionLabel('directorySource'), { exact: true })).toBeVisible();
    await chooseOtherCopiesFolder(page, [output]);
    await expect(panel.getByText(selectionLabel('directoryOutput'), { exact: true })).toBeVisible();
    await chooseOtherCopiesFolder(page, [input, parked]);
    await expect(panel.getByText(selectionLabel('directoryOutput'), { exact: true })).toHaveCount(0);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);

    const [submitted] = await Promise.all([
      page.waitForResponse((entry) => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
      submitAction(panel, 'archive_music'),
    ]);
    expect(submitted.request().postDataJSON()).toMatchObject({ archive_music: {
      albums: null, tracks: { destination: output, unit_selection: {
        strategy: 'best', disposition: 'move_to_directory', directory: `${input}/${parked}`,
      } },
    } });
    expect(submitted.ok(), `Archive request returned ${submitted.status()}`).toBe(true);
    const { id: jobId } = await submitted.json();
    await expectJobCounts(request, jobId, { updated: 2, skipped: 0, failed: 0 });
    await expectReasonCounts(request, jobId, { archive_copy_moved: 1 });
    expect(pathExists(formerCopy)).toBe(false);
    expect(readFileSync(musicPath(parkedPath))).toEqual(bytes);
    expect(readFileSync(musicPath(currentWinner))).toEqual(bytes);
    expect(readFileSync(musicPath(preexisting))).toEqual(bytes);
    const rows = await allItems(request, jobId);
    expect(rows).toHaveLength(2);

    await page.setViewportSize({ width: 1440, height: 940 });
    await openJob(page, jobId);
    await page.getByRole('button', { name: text('inspector.details'), exact: true }).click();
    await expect(inspector(page)).toContainText(selectionLabel('strategy.best'));
    await expect(inspector(page)).toContainText(`/${input}/${parked}`);
    await page.keyboard.press('Escape');
    await page.getByRole('button', { name: text('musicArchive.comparison.review'), exact: true }).click();
    const byReason = fileBrowser(page).getByRole('combobox', { name: text('outcome.byReason'), exact: true });
    await expect(byReason).toHaveValue('archive_copy_moved');
    const result = fileRow(page, other);
    await result.getByRole('button', { name: text('viewer.open', { name: other }), exact: true }).click();
    const evidence = inspector(page).getByRole('region', { name: text('musicArchive.comparison.title'), exact: true });
    await expect(evidence).toContainText(`/${winnerSource}`);
    await expect(evidence).toContainText(text('duplicates.evidence.identical_file'));
    await page.keyboard.press('Escape');
    await byReason.selectOption('');
    const duplicate = await startSelectionAction(page, [other, chosen], text('selection.findDuplicates'));
    await expect(duplicate.getByRole('paragraph').filter({ hasText: text('actions.scope', { count: 2 }) })).toBeVisible();
    const [dedupResponse] = await Promise.all([
      page.waitForResponse((entry) => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
      submitAction(duplicate, 'find_duplicates'),
    ]);
    expect(dedupResponse.ok()).toBe(true);
    const dedupRequest = dedupResponse.request().postDataJSON();
    expect(dedupRequest).toMatchObject({ selection: { mode: 'files', ids: expect.any(Array) } });
    expect(dedupRequest.selection.ids.sort()).toEqual(rows.map(({ fileId }) => fileId).sort());
  } finally {
    useLocale('en');
  }
});

test('records a permanently deleted copy without a live selection action', async ({ page, request }) => {
  const input = 'T05 delete input';
  const output = 'T05 delete output';
  const winner = `${input}/winner.wav`;
  const removed = `${input}/other.wav`;
  const bytes = wavFile({ artist: 'Artist', title: 'T05 delete track' }, 3000);
  mkdirSync(musicPath(input));
  mkdirSync(musicPath(output));
  writeFileSync(musicPath(winner), bytes);
  writeFileSync(musicPath(removed), bytes);
  utimesSync(musicPath(removed), new Date('2020-01-01'), new Date('2020-01-01'));

  await openLibrary(page, input);
  const panel = await openRunPanel(page, 'archive_music');
  await archiveRule(panel, 'albums').getByRole('switch').uncheck();
  const tracks = archiveRule(panel, 'tracks');
  await chooseArchiveDestination(tracks, page, output);
  await tracks.getByRole('radio', { name: selectionLabel('strategy.best'), exact: true }).check();
  await tracks.getByRole('radio', { name: selectionLabel('disposition.delete'), exact: true }).check();
  const [submitted] = await Promise.all([
    page.waitForResponse((entry) => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'archive_music'),
  ]);
  expect(submitted.ok(), `Archive request returned ${submitted.status()}`).toBe(true);
  const { id: jobId } = await submitted.json();
  await expectJobCounts(request, jobId, { updated: 2, skipped: 0, failed: 0 });
  await expectReasonCounts(request, jobId, { archive_copy_deleted: 1 });
  expect(pathExists(removed)).toBe(false);
  expect(readFileSync(musicPath(`${output}/Artist/winner.wav`))).toEqual(bytes);
  expect((await allItems(request, jobId)).find((row) => row.path === removed)).toMatchObject({ reason: 'archive_copy_deleted' });
  const matching = await request.post(`/api/jobs/${jobId}/selection`, { data: { reason: 'archive_copy_deleted' } });
  expect(matching.ok()).toBe(true);
  expect(await matching.json()).toMatchObject({ ids: [] });

  await openJob(page, jobId);
  const reason = fileBrowser(page).getByRole('combobox', { name: text('outcome.byReason'), exact: true });
  await reason.selectOption('archive_copy_deleted');
  const deleted = fileRow(page, 'other.wav');
  await expect(deleted).toContainText(text('reasons.archive_copy_deleted'));
  await expect(deleted.getByRole('checkbox', {
    name: text('fileList.noLongerAvailable', { name: 'other.wav' }), exact: true,
  })).toBeDisabled();
});

test('explains which differences linked output keeps and which candidate was rejected', async ({ page, request }) => {
  const input = 'T05 link comparison input';
  const output = 'T05 link comparison output';
  const winner = `${input}/winner.wav`;
  const peer = `${input}/peer.wav`;
  const rejected = `${input}/different.wav`;
  const tags = { artist: 'Artist', title: 'T05 linked track' };
  const winnerBytes = wavFile(tags, 3000);
  const peerBytes = wavFile({ ...tags, title: tags.title.toUpperCase() }, 3000);
  mkdirSync(musicPath(input));
  mkdirSync(musicPath(output));
  writeFileSync(musicPath(winner), winnerBytes);
  writeFileSync(musicPath(peer), peerBytes);
  writeFileSync(musicPath(rejected), wavFile(tags, 6500));
  for (const path of [peer, rejected]) utimesSync(musicPath(path), new Date('2020-01-01'), new Date('2020-01-01'));
  utimesSync(musicPath(winner), new Date('2021-01-01'), new Date('2021-01-01'));

  await openLibrary(page, input);
  const panel = await openRunPanel(page, 'archive_music');
  await archiveRule(panel, 'albums').getByRole('switch').uncheck();
  const tracks = archiveRule(panel, 'tracks');
  await chooseArchiveDestination(tracks, page, output);
  await tracks.getByText(text('musicArchive.outputLink'), { exact: true }).click();
  await tracks.getByRole('radio', { name: selectionLabel('strategy.best'), exact: true }).check();
  const [submitted] = await Promise.all([
    page.waitForResponse((entry) => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'archive_music'),
  ]);
  expect(submitted.ok(), `Archive request returned ${submitted.status()}`).toBe(true);
  const { id: jobId } = await submitted.json();
  await expectJobCounts(request, jobId, { failed: 0 });
  expect(readFileSync(musicPath(`${output}/Artist/winner.wav`))).toEqual(winnerBytes);
  expect(readFileSync(musicPath(winner))).toEqual(winnerBytes);
  expect(readFileSync(musicPath(peer))).toEqual(peerBytes);

  await openJob(page, jobId);
  await fileRow(page, 'winner.wav').getByRole('button', { name: text('viewer.open', { name: 'winner.wav' }), exact: true }).click();
  const comparison = inspector(page).getByRole('region', { name: text('musicArchive.comparison.title'), exact: true });
  const rejectedEntry = comparison.getByRole('listitem').filter({ hasText: `/${rejected}` });
  await expect(comparison.getByRole('heading', { name: text('musicArchive.comparison.rejected'), exact: true })).toBeVisible();
  await expect(rejectedEntry).toBeVisible();
  await expect(comparison.getByRole('heading', { name: text('musicArchive.comparison.unapplied'), exact: true })).toBeVisible();
  await expect(comparison.getByRole('listitem').filter({ hasText: text('musicArchive.comparison.unappliedDifference.tags') }))
    .toContainText(`/${peer}`);
});

test('saves strict online album metadata and keeps automation risk visible with the rule closed', async ({ page }) => {
  const input = 'T05 automation';
  mkdirSync(musicPath(input));
  await page.setViewportSize({ width: 1024, height: 870 });
  await page.emulateMedia({ colorScheme: 'light', reducedMotion: 'reduce' });
  await page.goto('/automation');
  await page.getByRole('combobox', { name: text('language.label'), exact: true }).selectOption('de');
  await expect(page.locator('html')).toHaveAttribute('lang', 'de');
  useLocale('de');
  try {
    const title = text('folderAutomation.addTitle');
    await page.getByRole('button', { name: title, exact: true }).click();
    const dialog = page.getByRole('dialog', { name: title, exact: true });
    await dialog.getByRole('button', { name: text('newJob.browse'), exact: true }).click();
    const picker = page.getByRole('dialog', { name: text('directoryPicker.title'), exact: true });
    await picker.getByRole('button', { name: text('directoryPicker.openFolder', { name: input }), exact: true }).click();
    await picker.getByRole('button', { name: text('directoryPicker.selectNamed', { name: input }), exact: true }).click();

    const rule = dialog.getByRole('button', { name: `${text('musicArchive.title')} ${text('sources.scheduleNone')}`, exact: true });
    await rule.click();
    const albums = archiveRule(dialog, 'albums');
    const tracks = archiveRule(dialog, 'tracks');
    await openArchiveSection(albums, 'online');
    const online = albums.getByRole('checkbox', { name: text('archiveAlbums.lookupReleaseDate'), exact: true });
    const relaxed = albums.getByText(text('tagging.matchModes.relaxed'), { exact: true });
    await relaxed.click();
    await albums.getByRole('radio', { name: selectionLabel('strategy.merge'), exact: true }).check();
    await albums.getByRole('checkbox', { name: selectionLabel('unify'), exact: true }).check();
    const preference = albums.getByRole('radiogroup', { name: selectionLabel('preferenceLabel'), exact: true });
    const target = preference.getByRole('radio', { name: selectionLabel('preference.target'), exact: true });
    const preferOnline = preference.getByRole('radio', { name: selectionLabel('preference.online'), exact: true });
    await expect(target).toBeChecked();
    await expect(online).toHaveAccessibleDescription(selectionLabel('lookupForNamingAndMetadata'));
    await preferOnline.check();
    await expect(relaxed).toHaveCount(0);
    await expect(preference).toHaveAccessibleDescription(selectionLabel('strictOnline'));
    await online.uncheck();
    await expect(target).toBeChecked();
    await expect(preferOnline).toHaveCount(0);
    await online.check();
    await preferOnline.check();
    await tracks.getByRole('radio', { name: selectionLabel('strategy.best'), exact: true }).check();
    await tracks.getByRole('radio', { name: selectionLabel('disposition.delete'), exact: true }).check();
    await rule.click();
    const warning = dialog.getByRole('note', { name: text('automaticDecision.warning'), exact: true });
    await expect(warning).toHaveCount(1);
    await expect(warning).toContainText(selectionLabel('risk.unify'));
    await expect(warning).toContainText(selectionLabel('risk.delete'));
    await expect(warning).toBeInViewport({ ratio: 0.99 });

    const [saved] = await Promise.all([
      page.waitForResponse((response) => response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/sources'),
      dialog.getByRole('button', { name: text('folderAutomation.save'), exact: true }).click(),
    ]);
    expect(saved.ok()).toBe(true);
    expect(saved.request().postDataJSON().actions).toContainEqual(expect.objectContaining({
      action: { kind: 'archive_music', archive_music: expect.objectContaining({
        albums: expect.objectContaining({
          unify_album_metadata: true, album_metadata_preference: 'online', match_mode: 'strict',
          unit_selection: { strategy: 'merge', disposition: 'keep' },
        }),
        tracks: expect.objectContaining({ unit_selection: { strategy: 'best', disposition: 'delete' } }),
      }) },
    }));
  } finally {
    useLocale('en');
  }
});

for (const locale of ['de', 'ru']) {
  test(`keeps the album metadata preference readable at 390px in ${locale}`, async ({ page }) => {
    await openLibrary(page);
    await page.getByRole('combobox', { name: text('language.label'), exact: true }).selectOption(locale);
    await expect(page.locator('html')).toHaveAttribute('lang', locale);
    await page.setViewportSize({ width: 390, height: 844 });
    useLocale(locale);
    try {
      const panel = await openRunPanel(page, 'archive_music');
      const albums = archiveRule(panel, 'albums');
      await albums.getByRole('radio', { name: selectionLabel('strategy.merge'), exact: true }).check();
      await albums.getByRole('checkbox', { name: selectionLabel('unify'), exact: true }).check();
      const preference = albums.getByRole('radiogroup', { name: selectionLabel('preferenceLabel'), exact: true });
      const target = preference.getByRole('radio', { name: selectionLabel('preference.target'), exact: true });
      const online = preference.getByRole('radio', { name: selectionLabel('preference.online'), exact: true });
      await target.focus();
      await page.keyboard.press('ArrowDown');
      await page.keyboard.press('ArrowDown');
      await expect(online).toBeChecked();
      const targetBox = await target.boundingBox();
      const onlineBox = await online.boundingBox();
      expect(onlineBox?.x).toEqual(targetBox?.x);
      expect(onlineBox!.y).toBeGreaterThan(targetBox!.y);
      expect(await labelIsWhole(preference.getByText(selectionLabel('preference.online'), { exact: true }))).toBe(true);
    } finally {
      useLocale('en');
    }
  });
}
