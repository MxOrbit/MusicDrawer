import { test } from './support/test.ts';
import { lstatSync, realpathSync } from 'node:fs';
import { expect, type Locator, type Page } from '@playwright/test';
import { expectJobCounts, fileRow, inspector, knownJobIds, newJobSince, openJob, openLibrary, openRunPanel, showAllResults, startSelectionAction, submitAction } from './support/console.ts';
import { GROUP_FIXTURE } from './support/fixture.ts';
import { allItems, expectIdSelection, musicPath, readFolder, scanFolder } from './support/jobs.ts';
import { folderText, text, useLocale } from './support/text.ts';
import { openArchiveRule, archiveRule, chooseArchiveDestination, labelIsWhole, openArchiveSection, useOfflineAlbumRule } from './support/ui.ts';

const { source, picks, destination, extraFolder, batchAlbum, picksAlbum } = GROUP_FIXTURE;

async function selectExtraFolder(albums: Locator, page: Page) {
  await albums.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true }).check();
  await albums.getByRole('button', { name: text('groupAlbums.chooseAdditional'), exact: true }).click();
  const picker = page.getByRole('dialog', { name: text('groupAlbums.additionalPickerTitle'), exact: true });
  await picker.getByRole('button', { name: text('directoryPicker.openFolder', { name: extraFolder }), exact: true }).click();
  await picker.getByRole('button', { name: text('directoryPicker.selectNamed', { name: extraFolder }), exact: true }).click();
  await expect(albums.getByRole('textbox', { name: text('groupAlbums.additional'), exact: true })).toHaveValue(`/${extraFolder}`);
}

async function configureAlbumRules(panel: Locator, page: Page) {
  const albums = await openArchiveRule(panel, 'albums');
  await archiveRule(panel, 'tracks').getByRole('switch', { name: text('musicArchive.tracks'), exact: true }).uncheck();
  await chooseArchiveDestination(albums, page, destination);
  await useOfflineAlbumRule(albums);
  await openArchiveSection(albums, 'advanced');
  const mode = albums.getByRole('combobox', { name: text('groupAlbums.releaseMode'), exact: true });
  await expect(mode).toHaveValue('link');
  await selectExtraFolder(albums, page);
  return { albums, mode };
}

test('keeps both archive rules and destination labels readable in every language on desktop and mobile', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.setViewportSize({ width: 1440, height: 940 });
  await openLibrary(page, source);
  const picker = () => page.getByRole('combobox', { name: text('language.label'), exact: true });
  const languages = await picker().evaluate((select: HTMLSelectElement) => Array.from(select.options, option => option.value));
  expect(languages.length).toBeGreaterThan(0);
  const panel = await openRunPanel(page, 'archive_music');
  const albums = await openArchiveRule(panel, 'albums');
  await openArchiveSection(albums, 'edit');
  await openArchiveSection(albums, 'advanced');
  await albums.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true }).check();
  const firstTracks = await openArchiveRule(panel, 'tracks');
  await openArchiveSection(firstTracks, 'edit');
  try {
    for (const language of languages) {
      await page.setViewportSize({ width: 1440, height: 940 });
      await picker().selectOption(language);
      useLocale(language);
      await expect(page.locator('html')).toHaveAttribute('lang', language);
      const localizedPanel = inspector(page);
      const albumRule = archiveRule(localizedPanel, 'albums');
      const trackRule = archiveRule(localizedPanel, 'tracks');
      for (const width of [1440, 1024, 390, 320]) {
        await test.step(`${language} at ${width}px`, async () => {
          await page.setViewportSize({ width, height: 940 });
          const colorScheme = width <= 390 ? 'dark' : 'light';
          await page.emulateMedia({ colorScheme });
          await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', colorScheme);
          for (const rule of [albumRule, trackRule]) {
            await expect(rule).toBeVisible();
            const path = rule.getByRole('textbox', { name: text('archive.destination'), exact: true });
            await expect(path).toHaveValue(folderText(''));
            expect(await labelIsWhole(rule.getByRole('button', { name: text('archive.chooseDestination'), exact: true }))).toBe(true);
            for (const key of ['outputMove', 'outputCopy', 'outputLink']) {
              const radio = rule.getByRole('radio', { name: text(`musicArchive.${key}`), exact: true });
              const id = await radio.getAttribute('id');
              expect(await labelIsWhole(rule.locator(`label[for=${JSON.stringify(id)}]`))).toBe(true);
            }
            expect(await rule.evaluate(element => element.scrollWidth <= element.clientWidth + 1)).toBe(true);
          }
          const linkFolder = albumRule.getByRole('textbox', { name: text('groupAlbums.additional'), exact: true });
          await expect(linkFolder).toHaveValue(folderText(''));
          expect(await labelIsWhole(albumRule.getByRole('button', { name: text('groupAlbums.chooseAdditional'), exact: true }))).toBe(true);
          for (const mode of ['first', 'link', 'copy']) {
            const key = mode === 'first' ? 'releaseFirst' : mode === 'link' ? 'releaseLink' : 'releaseCopy';
            await expect(albumRule.locator(`option[value="${mode}"]`)).toHaveText(text(`musicArchive.${key}`));
          }
          expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
        });
      }
    }
  } finally {
    useLocale('en');
  }
});

test('switches release modes, preserves the extra folder draft and discards it on cancel', async ({ page }) => {
  await openLibrary(page, source);
  const panel = await openRunPanel(page, 'archive_music');
  const { albums, mode } = await configureAlbumRules(panel, page);
  const extra = albums.getByRole('textbox', { name: text('groupAlbums.additional'), exact: true });
  for (const value of ['copy', 'first', 'link']) {
    await mode.selectOption(value);
    await expect(mode).toHaveValue(value);
    if (value === 'first') {
      await expect(albums.getByText(text('musicArchive.copyRisk'), { exact: true })).toBeHidden();
      await expect(albums.getByText(text('musicArchive.linkRisk'), { exact: true })).toBeHidden();
    } else {
      await expect(albums.getByText(text(`musicArchive.${value}Risk`), { exact: true })).toBeVisible();
    }
    if (value !== 'link') await expect(extra).toBeHidden();
  }
  await expect(extra).toHaveValue(`/${extraFolder}`);
  await panel.getByRole('button', { name: text('controls.cancel'), exact: true }).click();
  await expect(panel).toBeHidden();
  const reset = await openRunPanel(page, 'archive_music');
  const fresh = await openArchiveRule(reset, 'albums');
  await openArchiveSection(fresh, 'advanced');
  await expect(fresh.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true })).not.toBeChecked();
});

test('archives an album-only folder run and creates the requested relative links', async ({ page, request }) => {
  await openLibrary(page, source);
  const form = await openRunPanel(page, 'archive_music');
  await configureAlbumRules(form, page);
  const before = await knownJobIds(request);
  const [submitted] = await Promise.all([
    page.waitForRequest(entry => entry.method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(form, 'archive_music'),
  ]);
  expect(submitted.postDataJSON()).toMatchObject({ archive_music: { albums: { destination, release_mode: 'link', additional_directory: extraFolder }, tracks: null } });
  const jobId = await newJobSince(request, before, 'archive_music');
  await expectJobCounts(request, jobId, { updated: GROUP_FIXTURE.moved, failed: 0 });
  const groupedItems = (await allItems(request, jobId)).filter(item => item.status === 'updated');
  expect(groupedItems.map(item => item.links).sort()).toEqual([[`${extraFolder}/g-a.wav`], [`${extraFolder}/g-b.wav`]]);

  await openJob(page, jobId);
  await showAllResults(page);
  await expect(fileRow(page, 'g-a.wav').getByText(`/${destination}/${batchAlbum}`, { exact: true })).toBeVisible();
  for (const name of ['g-a.wav', 'g-b.wav']) {
    expect(lstatSync(musicPath(`${extraFolder}/${name}`)).isSymbolicLink()).toBe(true);
    expect(realpathSync(musicPath(`${extraFolder}/${name}`))).toBe(realpathSync(musicPath(`${destination}/${batchAlbum}/${name}`)));
  }
  const grouped = await readFolder(request, destination);
  expect(grouped.get(`${destination}/${batchAlbum}/g-a.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
  expect([...(await readFolder(request, source)).keys()]).toEqual([`${source}/g-loose.wav`]);
});

test('archives selected album files without bringing the third track along', async ({ page, request }) => {
  const scan = await scanFolder(request, picks);
  const selected = ['c-a.wav', 'c-b.wav'];
  const ids = (await allItems(request, scan.id)).filter(item => selected.some(name => item.path.endsWith(`/${name}`))).map(item => item.fileId);
  await openLibrary(page, picks);
  const form = await startSelectionAction(page, selected, text('musicArchive.title'));
  await expect(form.locator('form').getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
  await configureAlbumRules(form, page);
  const before = await knownJobIds(request);
  const [submitted] = await Promise.all([
    page.waitForRequest(entry => entry.method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(form, 'archive_music'),
  ]);
  const body = submitted.postDataJSON();
  expectIdSelection(body);
  expect([...body.selection.ids].sort()).toEqual(ids.sort());
  const jobId = await newJobSince(request, before, 'archive_music');
  await expectJobCounts(request, jobId, { updated: 2, failed: 0 });
  expect([...(await readFolder(request, picks)).keys()]).toEqual([`${picks}/c-c.wav`]);
  const grouped = await readFolder(request, destination);
  expect(grouped.has(`${destination}/${picksAlbum}/c-a.wav`)).toBe(true);
  expect(grouped.get(`${destination}/${picksAlbum}/c-b.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
  const items = await allItems(request, jobId);
  expect(items.map(item => item.links).sort()).toEqual([[`${extraFolder}/c-a.wav`], [`${extraFolder}/c-b.wav`]]);

  await openJob(page, jobId);
  await showAllResults(page);
  await expect(fileRow(page, 'c-a.wav').getByText(`/${extraFolder}/c-a.wav`)).toBeVisible();
});
