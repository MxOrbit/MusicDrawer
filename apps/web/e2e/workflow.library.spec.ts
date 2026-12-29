import { test } from './support/test.ts';
import { copyFileSync, existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';
import { expect, type APIRequestContext, type Page } from '@playwright/test';
import {
  fileBrowser,
  inspector,
  knownJobIds,
  openLibrary,
  rowCheckbox,
  runSelectionAction,
  selectionBar,
  submitAction,
} from './support/console.ts';
import { FIXTURE_ALBUM, FIXTURE_ARTIST, wavFile } from './support/fixture.ts';
import { allItems, createJob, expectIdSelection, musicPath, scanFolder, waitForCompletion, type ApiJob } from './support/jobs.ts';
import { text } from './support/text.ts';
import { labelIsWhole } from './support/ui.ts';

interface LibraryRecord {
  id: string;
  path: string;
  media?: { title?: string | null } | null;
}

interface TrackSeed {
  path: string;
  title: string;
  disc: number;
  track: number;
}

const TRACK_DURATION_MS = 3000;

function writeTrack(album: string, artist: string, track: TrackSeed) {
  const target = musicPath(track.path);
  mkdirSync(dirname(target), { recursive: true });
  writeFileSync(target, wavFile({
    artist,
    albumArtist: artist,
    album,
    title: track.title,
    disc: track.disc,
    track: track.track,
    year: '2024',
  }, TRACK_DURATION_MS));
}

function writeLibraryFile(path: string, content: string) {
  const target = musicPath(path);
  mkdirSync(dirname(target), { recursive: true });
  writeFileSync(target, content);
}

function copyTrack(source: string, target: string) {
  const destination = musicPath(target);
  mkdirSync(dirname(destination), { recursive: true });
  copyFileSync(musicPath(source), destination);
}

async function albumRecords(request: APIRequestContext, directory: string, query: string): Promise<LibraryRecord[]> {
  const response = await request.get('/api/library/files', { params: { directory, q: query, offset: 0, limit: 500 } });
  expect(response.ok()).toBe(true);
  return (await response.json()) as LibraryRecord[];
}

async function idsByPath(request: APIRequestContext, directory: string, album: string): Promise<Map<string, string>> {
  await scanFolder(request, directory);
  const records = await albumRecords(request, directory, album);
  return new Map(records.map((record) => [record.path, record.id]));
}

function idOf(ids: ReadonlyMap<string, string>, path: string): string {
  const id = ids.get(path);
  expect(id, `No indexed ID for ${path}`).toBeDefined();
  return id as string;
}

async function addAlbumFilter(page: Page, album: string) {
  await page.getByRole('button', { name: text('filters.tagFilters'), exact: true }).click();
  const filter = page.getByRole('dialog', { name: text('filters.tagFilters'), exact: true });
  await filter.getByRole('combobox', { name: text('filters.field'), exact: true }).selectOption('album');
  await filter.getByRole('textbox', {
    name: text('filters.equalsField', { field: text('refinement.fields.album') }),
    exact: true,
  }).fill(album);
  const filtered = page.waitForResponse((entry) => {
    const url = new URL(entry.url());
    return url.pathname === '/api/library/files'
      && url.searchParams.get('q') === album
      && url.searchParams.get('album') === album;
  });
  await filter.getByRole('button', { name: text('filters.apply'), exact: true }).click();
  await filtered;
  await expect(filter).toBeHidden();
}

function albumLink(page: Page, title: string, album: string) {
  return fileBrowser(page).getByRole('listitem')
    .filter({ hasText: title })
    .getByRole('link', { name: album, exact: true });
}

async function submitFindDuplicates(page: Page, request: APIRequestContext, panel = inspector(page)) {
  const [response] = await Promise.all([
    page.waitForResponse((entry) => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'find_duplicates'),
  ]);
  expect(response.ok()).toBe(true);
  const body = response.request().postDataJSON();
  const job = (await response.json()) as ApiJob;
  await waitForCompletion(request, job.id);
  return body;
}

async function addedJobs(request: APIRequestContext, before: ReadonlySet<string>): Promise<ApiJob[]> {
  const jobs = (await (await request.get('/api/jobs')).json()) as ApiJob[];
  return jobs.filter((job) => !before.has(job.id));
}

test('counts missing tags across pages and selects only matches in the current artist search', async ({ page, request }) => {
  const directory = 'Library metadata filters';
  const artist = 'Fadó Band';
  mkdirSync(musicPath(directory));
  for (let index = 0; index < 103; index++) {
    writeFileSync(musicPath(`${directory}/${index}.wav`), wavFile({
      title: `Take ${index}`,
      artist: index === 102 ? 'Someone else' : artist,
      album: index === 101 ? 'Complete' : undefined,
    }));
  }
  await scanFolder(request, directory);
  await openLibrary(page, directory);
  const browser = fileBrowser(page);
  const search = browser.getByRole('searchbox');
  await search.fill('FADÓ');
  const missing = browser.getByRole('button', { name: `${text('filters.without.album')} 101`, exact: true });
  await missing.click();
  await expect(missing).toHaveAttribute('aria-pressed', 'true');
  await expect(browser.getByText(text('fileList.matching', { count: 101 }), { exact: true })).toBeVisible();
  await expect(browser.getByRole('button', {
    name: `${text('filters.without.artwork')} 102`, exact: true,
  })).toBeVisible();
  await expect(browser.getByRole('button', { name: `${text('filters.without.artist')} 0`, exact: true })).toBeDisabled();

  const selected = page.waitForResponse((response) => new URL(response.url()).pathname === '/api/library/selection'
    && !('selected_ids' in response.request().postDataJSON()));
  const selectAll = browser.getByRole('checkbox', { name: text('fileList.selectMatching'), exact: true });
  await selectAll.click();
  const snapshot = await selected;
  await expect(selectAll).toBeChecked();
  expect(snapshot.request().postDataJSON()).toEqual({ directory, q: 'FADÓ', missing: 'album' });
  const records = await albumRecords(request, directory, '');
  const expected = records.filter((file) => !file.path.endsWith('/101.wav') && !file.path.endsWith('/102.wav'));
  expect(expected).toHaveLength(101);
  expect((await snapshot.json()).ids.sort()).toEqual(expected.map((file) => file.id).sort());
  await expect(selectionBar(page).getByText(text('actions.scope', { count: 101 }))).toBeVisible();

  await page.reload();
  await expect(search).toHaveValue('FADÓ');
  await expect(missing).toHaveAttribute('aria-pressed', 'true');
  await browser.getByRole('button', { name: text('outcome.all', { formatted: '102' }) }).click();
  await expect(browser.getByText(text('fileList.matching', { count: 102 }), { exact: true })).toBeVisible();
  await expect(search).toHaveValue('FADÓ');
  await expect(selectionBar(page).getByText(text('actions.scope', { count: 101 }))).toBeVisible();
});

test('fills just the missing album and refreshes the remaining files without replacing saved options', async ({ page, request }) => {
  const directory = 'Fill one field';
  mkdirSync(musicPath(directory));
  const saved = await createJob(request, {
    directory, kind: 'tag', remember_configuration: true,
    tagging: { catalogs: ['musicbrainz'], fields: ['title', 'track'], overwrite: true, match_mode: 'strict', prefer_cache: false },
  });
  await waitForCompletion(request, saved.id);
  const preferences = async () => {
    const response = await request.post('/api/jobs/preferences', { data: { kind: 'tag', directory } });
    expect(response.ok()).toBe(true);
    return response.json();
  };
  const before = await preferences();
  expect(before.config.tagging.overwrite).toBe(true);

  for (const title of ['Alpha', 'Beta', 'Gamma', 'Unlisted']) {
    const album = title === 'Gamma' ? 'My album' : undefined;
    writeFileSync(musicPath(`${directory}/${title}.wav`), wavFile({ artist: FIXTURE_ARTIST, title, album }, TRACK_DURATION_MS));
  }
  const existing = readFileSync(musicPath(`${directory}/Gamma.wav`));
  await page.setViewportSize({ width: 390, height: 844 });
  await openLibrary(page, directory);
  const browser = fileBrowser(page);
  await browser.getByRole('button', { name: text('library.scanFolder') }).click();
  const noAlbum = text('filters.without.album');
  await browser.getByRole('button', { name: `${noAlbum} 3`, exact: true }).click();
  const fill = text('tagging.fillOnly', { field: text('refinement.fields.album') });
  await browser.getByRole('button', { name: fill, exact: true }).click();
  const panel = inspector(page);
  const submit = panel.getByRole('button', { name: fill, exact: true });
  await expect(submit).toBeEnabled();
  await expect(submit).toHaveAccessibleDescription(text('fileList.matching', { count: 3 }));
  await expect(panel.getByRole('checkbox', { name: text('tagging.overwrite') })).toHaveCount(0);
  await expect(panel.getByRole('switch', { name: text('newJob.rememberConfiguration') })).toHaveCount(0);
  await expect(panel.getByRole('checkbox', { name: text('tagging.selectAllFields') })).toHaveCount(0);
  await expect(panel.getByRole('checkbox', { name: text('sourceCache.prefer') })).not.toBeChecked();
  const [response] = await Promise.all([
    page.waitForResponse((res) => new URL(res.url()).pathname === '/api/jobs' && res.request().method() === 'POST'),
    submit.click(),
  ]);
  const body = response.request().postDataJSON();
  expectIdSelection(body);
  expect(body).toMatchObject({
    kind: 'tag', remember_configuration: false,
    tagging: { fields: ['album'], overwrite: false, prefer_cache: false },
  });
  const job: ApiJob = await response.json();
  await waitForCompletion(request, job.id);
  const items = await allItems(request, job.id);
  expect(items.map((item) => item.path)).toEqual(['Alpha', 'Beta', 'Unlisted'].map((name) => `${directory}/${name}.wav`));
  for (const item of items.slice(0, 2)) {
    expect(item.updated_fields).toEqual(['album']);
    expect(item.media?.album).toBe(FIXTURE_ALBUM);
    expect(item.media?.track).toBeNull();
  }
  expect(readFileSync(musicPath(`${directory}/Gamma.wav`)).equals(existing)).toBe(true);
  expect(await preferences()).toEqual(before);
  await expect(browser.getByRole('button', { name: `${noAlbum} 1`, exact: true })).toHaveAttribute('aria-pressed', 'true');
  await expect(browser.getByRole('listitem')).toHaveCount(1);
  await expect(browser.getByRole('listitem')).toContainText('Unlisted.wav');
  await expect(selectionBar(page)).toBeHidden();

  const summary = text('runSummary.tagged', { updated: 2, total: 3 });
  const notice = browser.getByRole('status').filter({ hasText: summary });
  await expect(notice).toContainText(text('reasons.no_match'));
  const href = `/jobs/${job.id}`;
  const results = browser.getByRole('link', { name: text('tagging.viewResults') });
  await expect(results).toHaveAttribute('href', href);
  await expect(results).toBeInViewport();
  await page.setViewportSize({ width: 1366, height: 800 });
  const queued = page.getByRole('listitem').filter({ has: page.locator(`a[href="${href}"]`) });
  await expect(queued.getByText(summary)).toBeVisible();
  await results.click();
  const main = page.getByRole('main');
  await expect(main.getByText(summary)).toBeVisible();
  await expect(main.getByText(text('jobResult.noErrors'), { exact: true })).toBeVisible();
  await expect(main.getByText(text('jobResult.succeeded'), { exact: true })).toHaveCount(0);

  await page.setViewportSize({ width: 390, height: 844 });
  const stillMissing = main.getByRole('combobox', { name: text('filters.currentMissing') });
  await stillMissing.selectOption('album');
  await expect(browser.getByRole('listitem')).toHaveCount(1);
  const remaining = main.getByRole('listitem').filter({ hasText: 'Unlisted.wav' });
  await remaining.getByRole('button', { name: text('tagging.editField', { field: text('refinement.fields.album') }) }).click();
  const albumInput = panel.getByRole('textbox', { name: text('editorCommon.fields.album'), exact: true });
  await expect(albumInput).toBeFocused();
  await expect(albumInput).toBeInViewport();
  await albumInput.fill('Hand-entered album');
  await panel.getByRole('button', { name: text('fileEdit.save'), exact: true }).click();
  await expect(panel).toBeHidden();
  await expect(remaining).toHaveCount(0);
  await expect(browser.getByText(text('filters.noMissing', { field: text('refinement.fields.album') }))).toBeVisible();
  await browser.getByRole('button', { name: text('filters.clearMissing') }).click();
  await expect(remaining).toContainText('Hand-entered album');
  await expect(remaining).toContainText(text('files.remainingFields'));
  await expect(remaining).toContainText(text('reasons.no_match'));
  await expect(main.getByText(summary)).toBeVisible();

  await page.goto('/jobs');
  const history = main.getByRole('row').filter({ has: page.locator(`a[href="${href}"]`) });
  await expect(history.getByText(summary)).toBeVisible();
  await expect(history.getByText(text('jobResult.noErrors'))).toBeVisible();
});

test('a moved file cannot be tagged from an outdated missing-field confirmation', async ({ page, request }) => {
  const directory = 'Recheck fill';
  mkdirSync(musicPath(directory));
  const original = `${directory}/one.wav`;
  const renamed = `${directory}/renamed.wav`;
  const audio = wavFile({ artist: FIXTURE_ARTIST, title: 'Alpha' }, TRACK_DURATION_MS);
  writeFileSync(musicPath(original), audio);
  await scanFolder(request, directory);
  const before = await knownJobIds(request);
  await openLibrary(page, directory);
  const browser = fileBrowser(page);
  await browser.getByRole('button', { name: `${text('filters.without.album')} 1` }).click();
  const label = text('tagging.fillOnly', { field: text('refinement.fields.album') });
  await browser.getByRole('button', { name: label, exact: true }).click();
  const submit = inspector(page).getByRole('button', { name: label, exact: true });
  await expect(submit).toBeEnabled();
  renameSync(musicPath(original), musicPath(renamed));
  const scan = await request.post('/api/library/scan-file', { data: { path: renamed } });
  const moved = await scan.json();
  expect(moved.change).toBe('moved');
  const [response] = await Promise.all([
    page.waitForResponse((res) => new URL(res.url()).pathname === '/api/jobs' && res.request().method() === 'POST'),
    submit.click(),
  ]);
  const selection = response.request().postDataJSON().selection;
  expect(selection.ids).toEqual([moved.file.id]);
  expect(selection.max_revision).toBeLessThan(moved.file.revision);
  expect(response.status()).toBe(409);
  await expect(inspector(page)).toBeHidden();
  await expect(browser.getByText(text('tagging.matchesChanged'))).toBeVisible();
  await expect(browser.getByRole('listitem')).toContainText(renamed);
  expect(await knownJobIds(request)).toEqual(before);
  expect(readFileSync(musicPath(renamed)).equals(audio)).toBe(true);
});

test('finds two-disc albums by tags, preserves the library search, and keeps selection scopes exact', async ({ page, request }) => {
  const directory = 'T08.5 album navigation';
  const album = 'Moonstone Tag Album';
  const artist = 'T08.5 Navigation Artist';
  const albumFolder = `${directory}/Plain box`;
  const firstPath = `${albumFolder}/CD1/one.wav`;
  const secondPath = `${albumFolder}/CD2/two.wav`;
  const copyPath = `${directory}/Saved elsewhere/copy.wav`;
  const firstTitle = 'Unique Opening Title';
  const secondTitle = 'Only Second Title';

  writeTrack(album, artist, { path: firstPath, title: firstTitle, disc: 1, track: 1 });
  writeTrack(album, artist, { path: secondPath, title: secondTitle, disc: 2, track: 1 });
  copyTrack(firstPath, copyPath);
  const ids = await idsByPath(request, directory, album);
  const firstId = idOf(ids, firstPath);
  const secondId = idOf(ids, secondPath);
  const copyId = idOf(ids, copyPath);

  await page.setViewportSize({ width: 1440, height: 900 });
  await openLibrary(page, directory);
  const search = page.getByRole('searchbox', { name: text('libraryFiles.search'), exact: true });
  const searched = page.waitForResponse((entry) => {
    const url = new URL(entry.url());
    return url.pathname === '/api/library/files' && url.searchParams.get('q') === album;
  });
  await search.fill(album);
  await searched;
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(3);
  await expect(fileBrowser(page).getByRole('link', { name: album, exact: true })).toHaveCount(3);

  await addAlbumFilter(page, album);
  await expect(page.getByRole('button', {
    name: text('filters.tagFiltersActive', { count: 1 }),
    exact: true,
  })).toBeVisible();
  await expect(page.getByText(`${text('refinement.fields.album')} = ${album}`, { exact: true })).toBeVisible();
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(3);

  const albumLinkForSecond = albumLink(page, secondTitle, album);
  await expect(albumLinkForSecond).toHaveAttribute('href', `/albums/${encodeURIComponent(secondId)}`);
  await albumLinkForSecond.click();
  await expect(page).toHaveURL((url) => url.pathname === `/albums/${secondId}`);
  await expect(page.getByRole('heading', { name: album, exact: true })).toBeVisible();
  await expect(page.getByRole('heading', { name: text('album.disc', { number: 1 }), exact: true })).toBeVisible();
  await expect(page.getByRole('heading', { name: text('album.disc', { number: 2 }), exact: true })).toBeVisible();

  const firstTrack = page.getByRole('link', { name: firstTitle, exact: true });
  const secondTrack = page.getByRole('link', { name: secondTitle, exact: true });
  await expect(firstTrack).toBeVisible();
  await expect(secondTrack).toHaveAttribute('aria-current', 'true');
  await expect(page.getByRole('listitem').filter({ has: secondTrack })).toContainText(text('album.origin'));

  await firstTrack.click();
  await expect(page).toHaveURL((url) =>
    url.pathname === `/albums/${secondId}` && url.searchParams.get('file') === firstId);
  await expect(inspector(page)).toBeVisible();
  await expect(inspector(page).getByRole('heading', { name: firstTitle, exact: true })).toBeVisible();

  await page.goBack();
  await expect(page).toHaveURL((url) => url.pathname === `/albums/${secondId}` && !url.searchParams.has('file'));
  await expect(inspector(page)).toBeHidden();
  await expect(page.getByRole('heading', { name: album, exact: true })).toBeVisible();
  await expect(secondTrack).toHaveAttribute('aria-current', 'true');

  await page.getByRole('link', { name: text('album.back'), exact: true }).click();
  await expect(fileBrowser(page)).toBeVisible();
  await expect(search).toHaveValue(album);
  await expect(page.getByText(`${text('refinement.fields.album')} = ${album}`, { exact: true })).toBeVisible();
  await expect(albumLink(page, secondTitle, album)).toBeFocused();

  await page.getByRole('button', { name: text('filters.clear'), exact: true }).click();
  await search.fill(secondTitle);
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(1);
  await expect(fileBrowser(page).getByRole('listitem')).toContainText(secondTitle);
  await rowCheckbox(page, 'two.wav').check();
  await expect(selectionBar(page).getByText(text('actions.scope', { count: 1 }), { exact: true })).toBeVisible();

  await runSelectionAction(page, text('selection.findDuplicates'));
  const selectedForm = inspector(page);
  await expect(selectedForm.getByRole('heading', { name: text('actionTitle.find_duplicates'), exact: true })).toBeVisible();
  await expect(selectedForm.locator('form').getByText(text('actions.scope', { count: 1 }), { exact: true })).toBeVisible();
  await expect(selectedForm.getByText(text('newJob.needPair'))).toBeVisible();
  await expect(selectedForm.getByRole('button', { name: text('newJob.submit.find_duplicates') })).toHaveCount(0);
  const parent = `/${albumFolder}/CD2`;
  await selectedForm.getByRole('button', { name: text('newJob.compareFolder', { folder: parent }) }).click();
  await expect(selectedForm.getByRole('textbox', { name: text('newJob.directory') })).toHaveValue(parent);
  await selectedForm.getByRole('button', { name: text('controls.cancel'), exact: true }).click();

  await albumLink(page, secondTitle, album).click();
  await expect(page).toHaveURL((url) => url.pathname === `/albums/${secondId}`);
  await expect(page.getByRole('heading', { name: text('album.disc', { number: 1 }), exact: true })).toBeVisible();
  await expect(page.getByRole('heading', { name: text('album.disc', { number: 2 }), exact: true })).toBeVisible();
  await page.getByRole('button', { name: text('album.run'), exact: true }).click();
  await page.getByRole('menuitem', { name: text('jobKind.find_duplicates'), exact: true }).click();
  const albumForm = inspector(page);
  await expect(albumForm.getByRole('heading', { name: text('actionTitle.find_duplicates'), exact: true })).toBeVisible();
  await expect(albumForm.locator('form').getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
  const albumBody = await submitFindDuplicates(page, request, albumForm);
  expectIdSelection(albumBody);
  expect([...albumBody.selection.ids].sort()).toEqual([firstId, secondId].sort());
  expect(albumBody.selection.ids).not.toContain(copyId);
});

test('returns to the album link on a later page of the library search', async ({ page, request }) => {
  const directory = 'T08.5 paged search';
  const album = 'Library Page Fixture';
  const artist = 'Paged Search Artist';
  for (let index = 0; index < 120; index += 1) {
    const number = String(index + 1).padStart(3, '0');
    writeTrack(album, artist, { path: `${directory}/Early tracks/${number}.wav`, title: `Track ${number}`, disc: 1, track: index + 1 });
  }
  const title = 'Last Indexed Track';
  const path = `${directory}/Final copy/anchor.wav`;
  writeTrack(album, artist, { path, title, disc: 1, track: 1 });
  const ids = await idsByPath(request, directory, album);
  const trackId = idOf(ids, path);

  await openLibrary(page, directory);
  const search = page.getByRole('searchbox', { name: text('libraryFiles.search'), exact: true });
  const response = page.waitForResponse((entry) =>
    new URL(entry.url()).searchParams.get('q') === album && new URL(entry.url()).pathname === '/api/library/files');
  await search.fill(album);
  await response;
  await expect(fileBrowser(page).getByRole('link', { name: album, exact: true }).first()).toBeVisible();
  const laterPage = page.waitForResponse((entry) => {
    const url = new URL(entry.url());
    return url.pathname === '/api/library/files' && url.searchParams.get('q') === album && Number(url.searchParams.get('offset')) > 0;
  });
  await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
  await laterPage;
  const anchor = albumLink(page, title, album);
  await expect.poll(async () => {
    await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
    return anchor.isVisible();
  }).toBe(true);
  await anchor.scrollIntoViewIfNeeded();
  await expect(anchor).toBeInViewport();
  const before = await anchor.evaluate((element) => element.getBoundingClientRect().top);
  expect(await page.evaluate(() => window.scrollY)).toBeGreaterThan(0);
  await anchor.click();
  await expect(page).toHaveURL((url) => url.pathname === `/albums/${trackId}`);
  await expect(page.getByRole('link', { name: title, exact: true })).toHaveAttribute('aria-current', 'true');

  await page.goBack();
  await expect(search).toHaveValue(album);
  await expect(anchor).toBeInViewport();
  await expect(anchor).toBeFocused();
  await expect.poll(() => anchor.evaluate((element, top) => Math.abs(element.getBoundingClientRect().top - top), before)).toBeLessThan(8);
});

test('previews and cancels album deletion, then removes only the confirmed copy and refreshes the library without rescanning', async ({ page, request }) => {
  const directory = 'T08.5 album deletion';
  const album = 'Pressing Tagged For Deletion';
  const artist = 'T08.5 Deletion Artist';
  const albumFolder = `${directory}/Box without album name`;
  const firstPath = `${albumFolder}/CD1/one.wav`;
  const secondPath = `${albumFolder}/CD2/two.wav`;
  const copyPath = `${directory}/Saved copy/copy.wav`;
  const firstTitle = 'Delete First Track';
  const secondTitle = 'Delete Second Track';

  writeTrack(album, artist, { path: firstPath, title: firstTitle, disc: 1, track: 1 });
  writeTrack(album, artist, { path: secondPath, title: secondTitle, disc: 2, track: 1 });
  copyTrack(firstPath, copyPath);

  const ownedPaths = [
    `${albumFolder}/CD1/one.zh.lrc`,
    `${albumFolder}/CD2/two.en.vtt`,
    `${albumFolder}/cover.jpg`,
    `${albumFolder}/Booklet.pdf`,
    `${albumFolder}/Artwork/Manual.pdf`,
    `${albumFolder}/rip.log`,
  ] as const;
  writeLibraryFile(ownedPaths[0], '[00:01.00]Synthetic lyric\n');
  writeLibraryFile(ownedPaths[1], 'WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nSynthetic subtitle\n');
  writeLibraryFile(ownedPaths[2], 'synthetic cover');
  writeLibraryFile(ownedPaths[3], 'synthetic booklet');
  writeLibraryFile(ownedPaths[4], 'synthetic manual');
  writeLibraryFile(ownedPaths[5], 'synthetic rip log');

  const ids = await idsByPath(request, directory, album);
  const firstId = idOf(ids, firstPath);
  const secondId = idOf(ids, secondPath);
  const copyId = idOf(ids, copyPath);
  const copyBytes = readFileSync(musicPath(copyPath));
  const expectedDeletedPaths = [
    albumFolder,
    `${albumFolder}/Artwork`,
    `${albumFolder}/Artwork/Manual.pdf`,
    `${albumFolder}/CD1`,
    firstPath,
    ownedPaths[0],
    `${albumFolder}/CD2`,
    secondPath,
    ownedPaths[1],
    ownedPaths[2],
    ownedPaths[3],
    ownedPaths[5],
  ];

  await page.setViewportSize({ width: 1440, height: 900 });
  await openLibrary(page, directory);
  const search = page.getByRole('searchbox', { name: text('libraryFiles.search'), exact: true });
  const searched = page.waitForResponse((entry) => {
    const url = new URL(entry.url());
    return url.pathname === '/api/library/files' && url.searchParams.get('q') === album;
  });
  await search.fill(album);
  await searched;
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(3);

  await albumLink(page, secondTitle, album).click();
  await expect(page).toHaveURL((url) => url.pathname === `/albums/${secondId}`);
  await expect(page.getByRole('heading', { name: album, exact: true })).toBeVisible();

  const before = await knownJobIds(request);
  const previewButton = page.getByRole('button', { name: text('libraryDeletion.preview'), exact: true });
  const albumDialog = page.getByRole('dialog', { name: text('libraryDeletion.albumTitle'), exact: true });
  const cancel = albumDialog.getByRole('button', { name: text('controls.cancel'), exact: true });
  const confirm = albumDialog.getByRole('button', { name: text('libraryDeletion.confirm'), exact: true });
  const deletedList = albumDialog.getByRole('region', { name: text('libraryDeletion.remove'), exact: true });

  await previewButton.click();
  await expect(albumDialog).toBeVisible();
  await expect(deletedList).toBeVisible();
  await expect(cancel).toBeFocused();
  await expect(confirm).toBeEnabled();
  for (const kind of ['audio', 'lyrics', 'attachment', 'directory']) {
    await expect(deletedList.getByRole('heading', { name: text(`libraryDeletion.kind.${kind}`), exact: true })).toBeVisible();
  }
  for (const path of expectedDeletedPaths) {
    await expect(deletedList.getByText(path, { exact: true })).toBeVisible();
  }
  await expect(albumDialog.getByText(copyPath, { exact: true })).toHaveCount(0);

  await page.keyboard.press('Enter');
  await expect(albumDialog).toBeHidden();
  expect(await knownJobIds(request)).toEqual(before);
  for (const path of [...expectedDeletedPaths, copyPath]) {
    expect(existsSync(musicPath(path)), path).toBe(true);
  }

  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' });
  await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'dark');
  await expect(page.getByRole('heading', { name: album, exact: true })).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);

  await previewButton.click();
  await expect(albumDialog).toBeVisible();
  await expect(deletedList).toBeVisible();
  await expect(cancel).toBeFocused();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  expect(await labelIsWhole(cancel)).toBe(true);
  expect(await labelIsWhole(confirm)).toBe(true);

  const [confirmation] = await Promise.all([
    page.waitForResponse((entry) =>
      entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/library/deletions'),
    confirm.click(),
  ]);
  expect(confirmation.status()).toBe(202);
  const job = (await confirmation.json()) as ApiJob;
  expect(job.kind).toBe('library_delete');
  expect(confirmation.request().postDataJSON()).toMatchObject({
    scope: { kind: 'album', track_id: secondId },
  });

  const queuedDialog = page.getByRole('dialog', { name: text('libraryDeletion.queuedTitle'), exact: true });
  await expect(queuedDialog).toBeVisible();
  const viewJob = queuedDialog.getByRole('link', { name: text('libraryDeletion.viewJob'), exact: true });
  await expect(viewJob).toHaveAttribute('href', `/jobs/${encodeURIComponent(job.id)}`);
  await expect(viewJob).toBeFocused();

  await waitForCompletion(request, job.id);
  expect((await addedJobs(request, before)).map(({ id, kind }) => ({ id, kind }))).toEqual([{
    id: job.id,
    kind: 'library_delete',
  }]);
  for (const path of expectedDeletedPaths) {
    expect(existsSync(musicPath(path)), path).toBe(false);
  }
  expect(existsSync(musicPath(copyPath))).toBe(true);
  expect(readFileSync(musicPath(copyPath))).toEqual(copyBytes);

  expect((await albumRecords(request, directory, album)).map(({ id, path }) => ({ id, path }))).toEqual([{
    id: copyId,
    path: copyPath,
  }]);
  expect(await albumRecords(request, directory, secondTitle)).toEqual([]);

  await queuedDialog.getByRole('button', { name: text('inspector.close'), exact: true }).click();
  await expect(queuedDialog).toBeHidden();
  await page.getByRole('link', { name: text('album.back'), exact: true }).click();
  await expect(search).toHaveValue(album);
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(1);
  await expect(fileBrowser(page).getByRole('listitem')).toContainText(firstTitle);

  await search.fill(secondTitle);
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(0);
  await expect(fileBrowser(page).getByText(text('fileList.noMatches'), { exact: true })).toBeVisible();

  await search.fill(album);
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(1);
  await albumLink(page, firstTitle, album).click();
  await expect(page).toHaveURL((url) => url.pathname === `/albums/${copyId}`);
  await expect(page.getByRole('heading', { name: album, exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: text('album.run'), exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: text('libraryDeletion.preview'), exact: true })).toBeVisible();

  expect((await addedJobs(request, before)).map((entry) => entry.kind)).toEqual(['library_delete']);
  expect(firstId).not.toBe(copyId);
});
