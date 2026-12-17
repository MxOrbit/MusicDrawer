import { test } from './support/test.ts';
import { mkdirSync, unlinkSync, writeFileSync } from 'node:fs';
import { expect, type APIRequestContext } from '@playwright/test';
import { expectJobCounts, inspector, knownJobIds, newJobSince, openJob, openLibrary, queueSection, rowCheckbox, runSelectionAction, startFolderJob, startSelectionAction, submitAction } from './support/console.ts';
import { EXPECTED_RENAME, FIXTURE_ALBUM, FIXTURE_DIRECTORY, SINGLES, SINGLES_DIRECTORY, wavFile } from './support/fixture.ts';
import { allItems, createJob, jobStatus, musicPath, scanFolder, type ApiItem, type ApiJob } from './support/jobs.ts';
import { text } from './support/text.ts';

async function readSingles(request: APIRequestContext): Promise<Map<string, ApiItem>> {
  const { id } = await scanFolder(request, SINGLES_DIRECTORY);
  const items = await allItems(request, id);
  return new Map(items.map((item) => [item.actual_path.split('/').pop() ?? item.actual_path, item]));
}

function single(name: string) {
  const found = SINGLES.find((candidate) => candidate.title === name);
  expect(found).toBeDefined();
  return found as (typeof SINGLES)[number];
}

function archiveInPlace(request: APIRequestContext, directory: string) {
  return createJob(request, {
    kind: 'archive_music',
    directory,
    archive_music: {
      mode: 'full',
      albums: { destination: null, filename_template: '{track} - {title}' },
      tracks: { destination: null, filename_template: '{artist} - {title}' },
    },
  });
}

test.describe.configure({ mode: 'serial' });

test('tags only the files selected in the library', async ({ page, request }) => {
  await scanFolder(request, SINGLES_DIRECTORY);
  await openLibrary(page, SINGLES_DIRECTORY);

  const panel = await startSelectionAction(page, [single('Alpha').file, single('Beta').file], text('selection.tagFromSources'));
  await expect(panel.locator('form').getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
  await panel.getByRole('switch', { name: text('newJob.rememberConfiguration') }).uncheck();
  const before = await knownJobIds(request);
  await submitAction(panel, 'tag');
  const tagJobId = await newJobSince(request, before, 'tag');
  await expectJobCounts(request, tagJobId, { updated: 2, failed: 0 });

  const tagged = await readSingles(request);
  for (const title of ['Alpha', 'Beta']) {
    const { file, track } = single(title);
    expect(tagged.get(file)?.media).toMatchObject({ album: FIXTURE_ALBUM, track });
  }
  expect(tagged.get(single('Gamma').file)?.media?.album ?? null).toBeNull();
});

test('tags a whole folder with the chosen match mode', async ({ page, request }) => {
  const readPreferences = () => request.post('/api/jobs/preferences', { data: { kind: 'tag', directory: SINGLES_DIRECTORY } });
  const previous = await readPreferences();
  await expect(previous).toBeOK();
  const saved = await previous.json();
  const submitted = page.waitForRequest((entry) => entry.method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'
    && entry.postDataJSON().kind === 'tag');
  const tagJobId = await startFolderJob(page, request, SINGLES_DIRECTORY, 'tag', async (panel) => {
    await expect(panel.getByRole('checkbox', { name: text('tagging.overwrite') })).not.toBeChecked();
    const remember = panel.getByRole('switch', { name: text('newJob.rememberConfiguration'), exact: true });
    await expect(remember).toBeEnabled();
    await expect(remember).toBeChecked();
    await remember.uncheck();
    await panel.getByRole('radiogroup', { name: text('tagging.matchMode') }).getByText(text('tagging.matchModes.relaxed'), { exact: true }).click();
    const cache = panel.getByRole('checkbox', { name: text('sourceCache.prefer'), exact: true });
    await expect(cache).toBeChecked();
    await cache.uncheck();
  });
  const payload = (await submitted).postDataJSON();
  expect(payload).toMatchObject({ remember_configuration: false, tagging: { match_mode: 'relaxed', prefer_cache: false } });
  await expectJobCounts(request, tagJobId, { failed: 0 });
  const preferences = await readPreferences();
  await expect(preferences).toBeOK();
  expect(await preferences.json()).toEqual(saved);

  await openJob(page, tagJobId);
  await page.getByRole('button', { name: text('inspector.details') }).click();
  await expect(inspector(page).locator('dd', { hasText: text('tagging.matchModes.relaxed') })).toBeVisible();
  await expect(inspector(page).locator('dd', { hasText: text('sourceCache.bypassed') })).toBeVisible();
  const stats = await (await request.get(`/api/jobs/${tagJobId}/stats`)).json();
  expect(stats.network_requests).toBeGreaterThan(0);
  const section = inspector(page).getByRole('region', { name: text('jobControl.statistics') });
  await section.getByRole('button', { name: text('jobControl.statistics') }).click();
  const service = section.getByRole('region', { name: 'MusicBrainz', exact: true });
  const provider = stats.providers.find((entry: { provider: string }) => entry.provider === 'musicbrainz');
  await expect(service.getByText(text('jobControl.networkRequests'), { exact: true }).locator('+ dd')).toHaveText(String(provider.requests));
  await expect(service.getByText(text('jobControl.cacheHits'), { exact: true }).locator('+ dd')).toHaveText('0');

  const items = await allItems(request, tagJobId);
  const statusOf = (title: string) => items.find((item) => item.path.endsWith(single(title).file))?.status;
  expect(statusOf('Gamma')).toBe('updated');
  expect(statusOf('Unlisted')).not.toBe('updated');

  const tagged = await readSingles(request);
  expect(tagged.get(single('Gamma').file)?.media).toMatchObject({ album: FIXTURE_ALBUM, track: 3 });
  expect(tagged.get(single('Unlisted').file)?.media?.album ?? null).toBeNull();
});

test('tags every missing-tag file of an in-place archive job from the job page', async ({ page, request }) => {
  const jobs = (await (await request.get('/api/jobs')).json()) as ApiJob[];
  const existing = jobs.find((job) => job.kind === 'archive_music' && job.directory === FIXTURE_DIRECTORY && job.result === 'partially_failed');
  const archive = existing ?? await archiveInPlace(request, FIXTURE_DIRECTORY);
  await expectJobCounts(request, archive.id, { missing_tags: EXPECTED_RENAME.missingTags }, 'partially_failed');
  await openJob(page, archive.id);

  await page.getByRole('button', { name: text('tagging.tagMissingCount', { count: EXPECTED_RENAME.missingTags }) }).click();
  const panel = inspector(page);
  await expect(panel.getByText(text('tagging.scopeMissing', { count: EXPECTED_RENAME.missingTags, folder: `/${FIXTURE_DIRECTORY}` }))).toBeVisible();
  const before = await knownJobIds(request);
  await panel.getByRole('switch', { name: text('newJob.rememberConfiguration') }).uncheck();
  await submitAction(panel, 'tag');
  const tagJobId = await newJobSince(request, before, 'tag');
  expect(tagJobId).not.toBe(archive.id);
  const queueLink = queueSection(page).getByRole('link').and(page.locator(`a[href="/jobs/${tagJobId}"]`));
  await expect(queueLink.getByText(text('actions.scope', { count: EXPECTED_RENAME.missingTags }), { exact: true })).toBeVisible();
  await expectJobCounts(request, tagJobId, {});
  expect((await jobStatus(request, tagJobId)).selected_count).toBe(EXPECTED_RENAME.missingTags);

  const missing = await allItems(request, archive.id, { reason: 'missing_tags' });
  const processed = await allItems(request, tagJobId);
  expect(missing).toHaveLength(EXPECTED_RENAME.missingTags);
  expect(processed.map((item) => item.path).sort()).toEqual(missing.map((item) => item.actual_path).sort());
});

test('rejects a missing-tag follow-up after its last matching file has been removed', async ({ page, request }) => {
  const directory = 'Stale tagging selection';
  const path = `${directory}/untagged.wav`;
  mkdirSync(musicPath(directory));
  writeFileSync(musicPath(path), wavFile());
  const archive = await archiveInPlace(request, directory);
  await expectJobCounts(request, archive.id, { missing_tags: 1 });
  await openJob(page, archive.id);
  await page.getByRole('button', { name: text('tagging.tagMissingCount', { count: 1 }), exact: true }).click();
  const panel = inspector(page);
  await expect(panel.getByText(text('tagging.scopeMissing', { count: 1, folder: `/${directory}` }), { exact: true })).toBeVisible();

  await expect(panel.getByRole('button', { name: text('newJob.submit.tag'), exact: true })).toBeEnabled();
  unlinkSync(musicPath(path));
  const observation = await request.post('/api/library/scan-file', { data: { path } });
  expect(observation.ok()).toBe(true);
  expect(await observation.json()).toMatchObject({ change: 'removed' });

  const before = await knownJobIds(request);
  const [response] = await Promise.all([
    page.waitForResponse(entry => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'tag'),
  ]);
  expect(response.request().postDataJSON()).toMatchObject({ selection: { mode: 'missing_tags', job_id: archive.id } });
  expect(response.status()).toBe(409);
  expect(await response.json()).toEqual({ code: 'selection_changed' });
  await expect(panel.getByRole('alert')).toBeVisible();
  expect(await knownJobIds(request)).toEqual(before);
});

test('uses the complete selection for configuration and submission across library pages', async ({ page, request }) => {
  const directory = 'Paged Tag Configuration';
  mkdirSync(musicPath(`${directory}/A`), { recursive: true });
  mkdirSync(musicPath(`${directory}/B`), { recursive: true });
  const first = 'first.wav';
  const last = 'last.wav';
  const wav = wavFile();
  writeFileSync(musicPath(`${directory}/A/${first}`), wav);
  for (let index = 0; index < 99; index += 1) {
    writeFileSync(musicPath(`${directory}/A/middle-${String(index).padStart(2, '0')}.wav`), wav);
  }
  writeFileSync(musicPath(`${directory}/B/${last}`), wav);
  const scan = await scanFolder(request, directory);
  const selected = (await allItems(request, scan.id)).filter(({ path }) => path.endsWith(`/${first}`) || path.endsWith(`/${last}`));
  const ids = selected.map(({ fileId }) => fileId).sort();
  expect(ids).toHaveLength(2);

  await openLibrary(page, directory);
  await rowCheckbox(page, first).check();
  await expect(rowCheckbox(page, last)).toHaveCount(0);
  const [nextPage] = await Promise.all([
    page.waitForResponse((entry) => {
      const url = new URL(entry.url());
      return url.pathname === '/api/library/files' && url.searchParams.get('offset') === '100';
    }),
    page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight)),
  ]);
  expect(nextPage.ok()).toBe(true);
  await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
  await rowCheckbox(page, last).check();

  const [configuration] = await Promise.all([
    page.waitForResponse(entry => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs/preferences'),
    runSelectionAction(page, text('selection.tagFromSources')),
  ]);
  expect(configuration.ok()).toBe(true);
  const scope = configuration.request().postDataJSON();
  expect({ ...scope, selection: { ...scope.selection, ids: [...scope.selection.ids].sort() } }).toEqual({
    kind: 'tag', selection: { mode: 'files', ids },
  });
  const panel = inspector(page);
  await expect(panel.locator('form').getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
  await panel.getByRole('switch', { name: text('newJob.rememberConfiguration') }).uncheck();

  const before = await knownJobIds(request);
  const [submitted] = await Promise.all([
    page.waitForRequest(entry => entry.method() === 'POST' && new URL(entry.url()).pathname === '/api/jobs'),
    submitAction(panel, 'tag'),
  ]);
  const body = submitted.postDataJSON();
  expect(body).toMatchObject({ remember_configuration: false, selection: { mode: 'files' } });
  expect([...body.selection.ids].sort()).toEqual(ids);
  const id = await newJobSince(request, before, 'tag');
  await expect.poll(async () => (await jobStatus(request, id)).state).toBe('finished');
  expect((await allItems(request, id)).map(({ path }) => path).sort()).toEqual(selected.map(({ path }) => path).sort());
});
