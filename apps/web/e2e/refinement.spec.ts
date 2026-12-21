import { test } from './support/test.ts';
import { expect, type Page } from '@playwright/test';
import { fileBrowser, inspector, knownJobIds, newJobSince, openLibrary, rowCheckbox, runSelectionAction } from './support/console.ts';
import { EDITOR_FIXTURE, FIXTURE_ALBUM, FIXTURE_ARTIST } from './support/fixture.ts';
import { allItems, readFolder, scanFolder, waitForCompletion } from './support/jobs.ts';
import { text, useLocale } from './support/text.ts';

const { studio, studioFiles, bench, benchFiles, benchArtist, benchAlbum } = EDITOR_FIXTURE;

const coverPng = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAABIAAAAaCAIAAAA1/5ttAAAACXBIWXMAAAABAAAAAQBPJcTWAAAAHElEQVR4nGP8w0AOYCFL16i2UW2j2ka1jWojAAChfgFiXdbFvAAAAABJRU5ErkJggg==', 'base64');

const fieldLabel = (field: string) => text(`editorCommon.fields.${field}`);

/** Opens a file of the library in the inspector through its name, the way a user does. */
async function openFile(page: Page, name: string) {
  await fileBrowser(page).getByRole('button', { name: text('viewer.open', { name }) }).click();
  const panel = inspector(page);
  await expect(panel.getByRole('textbox', { name: fieldLabel('title'), exact: true })).toBeVisible();
  return panel;
}

test('opens the editor of a scanned folder and keeps a draft while the inspector is closed', async ({ page, request }) => {
  await scanFolder(request, bench);
  await openLibrary(page, bench);
  const name = benchFiles[0];
  const panel = await openFile(page, name);
  const title = panel.getByRole('textbox', { name: fieldLabel('title'), exact: true });
  await expect(title).toHaveValue('Bench 1');
  await title.fill('Bench draft');
  await page.keyboard.press('Escape');
  await expect(panel).toBeHidden();
  await expect(fileBrowser(page).getByRole('button', { name: text('viewer.open', { name }) })).toBeFocused();

  const reopened = await openFile(page, name);
  await expect(reopened.getByRole('textbox', { name: fieldLabel('title'), exact: true })).toHaveValue('Bench draft');
});

test('edits and clears tags of one file and leaves the other files alone', async ({ page, request }) => {
  await scanFolder(request, bench);
  await openLibrary(page, bench);
  const panel = await openFile(page, benchFiles[0]);
  const title = panel.getByRole('textbox', { name: fieldLabel('title'), exact: true });
  await expect(title).toHaveValue('Bench 1');
  await title.fill('Bench One');
  await panel.getByRole('button', { name: text('fileEdit.clearField', { field: fieldLabel('album') }), exact: true }).click();
  await expect(panel.getByText(text('fileEdit.willBeRemoved'), { exact: false })).toBeVisible();

  const before = await knownJobIds(request);
  await panel.getByRole('button', { name: text('fileEdit.save'), exact: true }).click();
  const editJob = await newJobSince(request, before, 'refine');
  await waitForCompletion(request, editJob);
  expect(await allItems(request, editJob)).toMatchObject([{ path: `${bench}/${benchFiles[0]}`, status: 'updated' }]);

  const folder = await readFolder(request, bench);
  expect(folder.get(`${bench}/${benchFiles[0]}`)?.media).toMatchObject({ title: 'Bench One', artist: benchArtist, track: 1 });
  expect(folder.get(`${bench}/${benchFiles[0]}`)?.media?.album ?? null).toBeNull();
  expect(folder.get(`${bench}/${benchFiles[1]}`)?.media).toMatchObject({ title: 'Bench 2', album: benchAlbum, track: 2 });
});

test('looks a release up, maps files by evidence only and writes just the mapped files', async ({ page, request }) => {
  await scanFolder(request, studio);
  await openLibrary(page, studio);
  for (const file of studioFiles) {
    await rowCheckbox(page, file).check();
  }
  await runSelectionAction(page, text('selection.matchRelease'));
  const panel = inspector(page);

  await panel.getByRole('textbox', { name: text('releaseMatch.searchTerms') }).fill(FIXTURE_ALBUM);
  const search = panel.getByRole('button', { name: text('releaseMatch.search'), exact: true });
  const choose = panel.getByRole('button', { name: text('releaseMatch.useRelease', { title: FIXTURE_ALBUM }) });
  for (let attempt = 0; attempt < 2; attempt += 1) {
    const [result] = await Promise.all([
      page.waitForResponse((response) => new URL(response.url()).pathname === '/api/refinement/releases'),
      search.click(),
    ]);
    expect(result.ok()).toBe(true);
    expect(new URL(result.url()).searchParams.get('q')).toBe(FIXTURE_ALBUM);
    await expect(choose).toBeVisible();
  }

  const preferCache = panel.getByRole('checkbox', { name: text('sourceCache.prefer'), exact: true });
  const detailResponse = (value: boolean) => page.waitForResponse((response) => {
    const url = new URL(response.url());
    return url.pathname.startsWith('/api/refinement/releases/') && url.searchParams.get('prefer_cache') === String(value);
  });
  await expect(preferCache).toBeChecked();
  const [cachedDetail] = await Promise.all([detailResponse(true), choose.click()]);
  expect(cachedDetail.ok()).toBe(true);
  const [freshDetail] = await Promise.all([detailResponse(false), preferCache.uncheck()]);
  expect(freshDetail.ok()).toBe(true);
  const { revision } = await freshDetail.json();

  await panel.getByRole('button', { name: text('releaseMatch.next'), exact: true }).click();

  const track = (file: string) => panel.getByRole('combobox', { name: text('releaseMatch.trackFor', { name: file }) });
  await expect(track(studioFiles[0])).toHaveValue(/Alpha/);
  await expect(track(studioFiles[1])).toHaveValue(/Beta/);
  await expect(track(studioFiles[2])).toHaveValue(/Gamma/);
  await expect(track(studioFiles[3])).toHaveValue(text('releaseMatch.notMatched'));

  await panel.getByRole('button', { name: text('releaseMatch.acceptAll'), exact: true }).click();
  await expect(panel.getByRole('status').filter({ hasText: text('releaseMatch.matchedSummary', { matched: 3, total: 4 }) })).toBeVisible();
  await panel.getByRole('button', { name: text('releaseMatch.next'), exact: true }).click();
  await expect(panel.getByRole('button', { name: text('releaseMatch.applyAll', { count: 4 }) })).toBeVisible();
  const releaseFields = panel.getByRole('list', { name: text('releaseMatch.releaseFields') });
  const trackFields = panel.getByRole('list', { name: text('releaseMatch.trackFields') });
  await expect(releaseFields.getByRole('checkbox').first()).toBeChecked();
  await expect(trackFields.getByRole('checkbox', { checked: true })).toHaveCount(0);
  await trackFields.getByRole('checkbox', { name: fieldLabel('track'), exact: true }).check();
  await trackFields.getByRole('checkbox', { name: fieldLabel('title'), exact: true }).check();
  const before = await knownJobIds(request);
  const [preview] = await Promise.all([
    page.waitForResponse((response) => new URL(response.url()).pathname === '/api/refinement/preview'),
    panel.getByRole('button', { name: text('releaseMatch.applyMatched', { count: 3 }) }).click(),
  ]);
  expect(preview.ok()).toBe(true);
  expect(preview.request().postDataJSON()).toMatchObject({ kind: 'release', prefer_cache: false, release: { revision } });
  await expect(panel.getByText(text('editorCommon.willEdit', { count: 3 }))).toBeVisible();
  await panel.getByRole('button', { name: text('releaseMatch.start'), exact: true }).click();
  const editJob = await newJobSince(request, before, 'refine');
  await waitForCompletion(request, editJob);

  const folder = await readFolder(request, studio);
  const tags = (file: string) => folder.get(`${studio}/${file}`)?.media;
  expect(tags('studio-1.wav')).toMatchObject({ title: 'Alpha', album: FIXTURE_ALBUM, track: 1, artist: FIXTURE_ARTIST });
  expect(tags('studio-2.wav')).toMatchObject({ title: 'Beta', album: FIXTURE_ALBUM, track: 2 });
  expect(tags('studio-3.wav')).toMatchObject({ title: 'Gamma', album: FIXTURE_ALBUM, track: 3 });
  expect(tags('studio-4.wav')).toMatchObject({ title: 'Unlisted' });
  expect(tags('studio-4.wav')?.album ?? null).toBeNull();
});

test.describe('on a phone', () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true });

  test('shows the file inspector as a sheet and returns to the same row', async ({ page, request }) => {
    await scanFolder(request, studio);
    await openLibrary(page, studio);
    const name = studioFiles[0];
    const opener = fileBrowser(page).getByRole('button', { name: text('viewer.open', { name }) });
    await opener.tap();
    const panel = inspector(page);
    await expect(panel.getByRole('textbox', { name: fieldLabel('title'), exact: true })).toBeVisible();
    await panel.getByRole('button', { name: text('inspector.closeLabel') }).tap();
    await expect(panel).toBeHidden();
    await expect(opener).toBeFocused();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  });
});

test('combines a catalog field with a local cover and translation while respecting a title lock', async ({ page, request }) => {
  await scanFolder(request, bench);
  await openLibrary(page, bench);
  const panel = await openFile(page, benchFiles[1]);
  const button = (name: string) => panel.getByRole('button', { name, exact: true });
  const title = { field: fieldLabel('title') };
  await button(text('fileEdit.lockField', title)).click();
  await expect(button(text('fileEdit.unlockField', title))).toBeVisible();
  await button(text('fileEdit.online')).click();
  await panel.getByRole('search').getByText(text('releaseMatch.kindAlbum'), { exact: true }).click();
  await panel.getByRole('textbox', { name: text('releaseMatch.searchTerms') }).fill(FIXTURE_ALBUM);
  await button(text('releaseMatch.search')).click();
  await panel.getByRole('button', { name: text('releaseMatch.useRelease', { title: FIXTURE_ALBUM }) }).click();
  await panel.getByRole('combobox', { name: text('releaseMatch.kindTrack') }).selectOption('0');
  await expect(panel.locator('a[href*="musicbrainz.org/recording/"]')).toHaveAttribute('target', '_blank');
  await expect(panel.getByRole('checkbox', { name: fieldLabel('title'), exact: true })).toBeDisabled();
  await panel.getByRole('checkbox', { name: fieldLabel('album'), exact: true }).check();
  await button(text('onlineMatch.merge')).click();
  await button(text('fileEdit.online')).click();
  await panel.locator('input[accept="image/jpeg,image/png"]').setInputFiles({
    name: 'front.png',
    mimeType: 'image/png',
    buffer: coverPng,
  });
  await expect(button(text('fileEdit.coverRestore'))).toBeVisible();
  await button(text('lyricVersions.add')).click();
  await panel.locator('input[accept=".lrc,.txt"]').setInputFiles({
    name: 'zh.lrc', mimeType: 'text/plain', buffer: Buffer.from('[00:02.00]中文歌词'),
  });
  await panel.getByLabel(text('lyricVersions.language'), { exact: true }).fill('zho');
  await panel.getByLabel(text('lyricVersions.kind'), { exact: true }).selectOption('translation');
  await button(text('lyricVersions.stage')).click();
  const before = await knownJobIds(request);
  await button(text('fileEdit.save')).click();
  await waitForCompletion(request, await newJobSince(request, before, 'refine'));
  await page.reload();
  await openLibrary(page, bench);
  await openFile(page, benchFiles[1]);
  await expect(button(text('fileEdit.unlockField', title))).toBeVisible();
  await expect(panel.getByRole('textbox', { name: title.field, exact: true })).toHaveValue('Bench 2');
  await expect(panel.getByRole('textbox', { name: fieldLabel('album'), exact: true })).toHaveValue(FIXTURE_ALBUM);
  await expect(panel.getByRole('img', { name: text('fileEdit.coverOf', { name: benchFiles[1] }) })).toBeVisible();
  await panel.getByText(text('lyricVersions.preview'), { exact: true }).click();
  await expect(panel.getByText('[00:02.00]中文歌词')).toBeVisible();
});

test('keeps long release titles and cover selection inside narrow inspectors, including after a source outage', async ({ page, request }) => {
  await scanFolder(request, bench);
  const title = 'VeryLongUnbrokenReleaseTitle'.repeat(16);
  await page.addInitScript(() => localStorage.setItem('musicdrawer.language', 'zh-CN'));
  useLocale('zh-CN');
  let paused = true;
  await page.route('**/api/refinement/releases?*', route => {
    if (paused) {
      paused = false;
      return route.fulfill({ status: 503, headers: { 'Retry-After': '60' }, json: { code: 'catalog_paused' } });
    }
    return route.fulfill({ json: [{
      source: 'musicbrainz', id: '2b3c4d5e-6f70-4a81-9b92-a3b4c5d6e7f8', title, artist: FIXTURE_ARTIST, date: '2020', format: 'CD',
    }] });
  });
  await page.route('**/api/refinement/releases/*/*/cover', route => route.fulfill({
    contentType: 'image/png',
    body: coverPng,
  }));
  try {
    for (const width of [1280, 360]) {
      await page.setViewportSize({ width, height: 820 });
      await openLibrary(page, bench);
      const panel = await openFile(page, benchFiles[0]);
      const button = (name: string) => panel.getByRole('button', { name, exact: true });
      const songTitle = await panel.getByRole('textbox', { name: fieldLabel('title'), exact: true }).inputValue();
      for (const mode of ['fileEdit.online', 'onlineMatch.findCover']) {
        await button(text(mode)).click();
        const search = button(text('releaseMatch.search'));
        await expect(panel.getByRole('textbox', { name: text('releaseMatch.searchTerms') })).toHaveValue(songTitle);
        await search.click();
        if (width === 1280 && mode === 'fileEdit.online') {
          const alert = panel.getByRole('alert');
          await expect(alert).toContainText('MusicBrainz');
          await expect(alert).toContainText(text('editorCommon.errors.catalog_paused'));
          await expect(alert).toContainText(/\d+:\d+/);
          await expect(alert.getByRole('button')).toHaveCount(0);
          await search.click();
        }
        const list = panel.getByRole('list', { name: text('releaseMatch.results') });
        await expect(list.getByRole('link')).toHaveAttribute('href', 'https://musicbrainz.org/release/2b3c4d5e-6f70-4a81-9b92-a3b4c5d6e7f8');
        const pick = list.getByRole('button');
        await expect(pick).toBeVisible();
        await list.scrollIntoViewIfNeeded();
        await expect.poll(() => list.locator('img').evaluateAll(images => images.some(image =>
          image instanceof HTMLImageElement && image.naturalWidth > 0))).toBe(true);
        expect(await list.evaluate(node => node.scrollWidth - node.clientWidth)).toBeLessThanOrEqual(1);
        // Keep the button clear of the inspector's sticky edges after the thumbnail loads.
        await pick.evaluate(node => node.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'instant' }));
        await expect(pick).toBeInViewport({ ratio: 1 });
        await pick.click();
        await expect(button(text('fileEdit.save'))).toBeDisabled();
        if (mode === 'onlineMatch.findCover') {
          await button(text('onlineMatch.useCover')).click();
          await expect(button(text('fileEdit.save'))).toBeEnabled();
          await button(text('fileEdit.discard')).click();
        } else {
          await expect(panel.getByRole('combobox', { name: text('releaseMatch.kindTrack') })).toBeVisible();
        }
        await button(text(mode)).click();
      }
    }
  } finally {
    useLocale('en');
  }
});

test('filters lyrics independently and downloads a new language through the job queue', async ({ page, request }) => {
  await scanFolder(request, bench);
  await openLibrary(page, bench);
  const panel = await openFile(page, benchFiles[1]);
  const button = (name: string) => panel.getByRole('button', { name, exact: true });
  await button(text('lyricSearch.open')).click();
  const search = panel.getByRole('search', { name: text('lyricSearch.open') });
  const language = search.getByRole('combobox');
  await language.selectOption('zho');
  await search.getByRole('button', { name: text('releaseMatch.search') }).click();
  const results = panel.getByRole('list', { name: text('releaseMatch.results') });
  await expect(results.getByRole('button')).toHaveCount(1);
  await expect(results).toContainText('微风吹过');
  await expect(results.getByRole('link')).toHaveAttribute('href', 'https://lrclib.net/tracks/124');
  await results.getByRole('button').click();
  await button(text('lyricVersions.stage')).click();
  await expect(button(text('lyricSearch.queue'))).toBeDisabled();
  await button(text('fileEdit.discard')).click();
  await language.selectOption('jpn');
  await expect(results).toHaveCount(0);
  const before = await knownJobIds(request);
  await button(text('lyricSearch.queue')).click();
  await waitForCompletion(request, await newJobSince(request, before, 'refine'));
  await openLibrary(page, bench);
  await openFile(page, benchFiles[1]);
  await expect(panel.getByText(/あしたもここで/)).toHaveCount(1);
  await expect(panel.getByText(/微风吹过/)).toHaveCount(0);
});

test('keeps the cover search and draft while comparing releases and visiting the source', async ({ page, context, request }) => {
  await scanFolder(request, bench);
  const results = Array.from({ length: 12 }, (_, index) => ({
    source: 'netease', id: String(index + 1), title: 'Edition ' + (index + 1), artist: benchArtist,
  }));
  const requests = new Map<string, number>();
  await page.route('**/api/refinement/releases?*', route => route.fulfill({ json: results }));
  await page.route('**/api/refinement/releases/*/*/cover', route => {
    const id = route.request().url().split('/').at(-2)!;
    requests.set(id, (requests.get(id) ?? 0) + 1);
    return route.fulfill({ contentType: 'image/png', body: coverPng });
  });
  const source = 'https://music.163.com/album?id=1';
  await context.route(source, route => route.fulfill({ contentType: 'text/html', body: '<title>Edition 1</title>' }));
  await openLibrary(page, bench);
  const panel = await openFile(page, benchFiles[0]);
  const button = (key: string) => panel.getByRole('button', { name: text(key), exact: true });
  const title = panel.getByRole('textbox', { name: fieldLabel('title'), exact: true });
  await title.fill('Draft song');
  await button('onlineMatch.findCover').click();
  const query = panel.getByRole('textbox', { name: text('releaseMatch.searchTerms') });
  await expect(query).toHaveValue('Draft song');
  await query.fill('Alternate edition');
  await button('releaseMatch.search').click();
  const list = panel.getByRole('list', { name: text('releaseMatch.results') });
  const rows = list.getByRole('listitem');
  const first = rows.first();
  for (const row of [first, rows.last(), first]) {
    await row.scrollIntoViewIfNeeded();
    await expect(row.locator('img')).toBeInViewport();
  }
  const popup = page.waitForEvent('popup');
  await first.getByRole('link').click();
  const tab = await popup;
  await expect(tab).toHaveTitle('Edition 1');
  await tab.close();
  await expect(query).toHaveValue('Alternate edition');
  await expect(first).toBeInViewport();
  await first.getByRole('button').click();
  await expect(query).toBeVisible();
  await button('onlineMatch.useCover').click();
  await expect(first.getByRole('button')).toBeVisible();
  await button('fileEdit.coverRestore').click();
  await expect(title).toHaveValue('Draft song');
  await expect(query).toHaveValue('Alternate edition');
  expect(requests.get('1')).toBe(1);
  await button('fileEdit.discard').click();
});
