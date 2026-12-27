import { test } from './support/test.ts';
import { expect } from '@playwright/test';
import { copiedPaths, expectJobCounts, fileBrowser, fileRow, jobIdFromUrl, knownJobIds, newJobSince, openJob, openLibrary, queueRow, queueSection, rowCheckbox, runSelectionAction, selectionBar, showAllResults, showOnlyOutcome, startFolderJob } from './support/console.ts';
import { COLLISION_PAIRS, EXPECTED_RENAME, EXPECTED_SCAN, FIXTURE_DIRECTORY, UNTAGGED_FILES } from './support/fixture.ts';
import { allItems, pathExists } from './support/jobs.ts';
import { text } from './support/text.ts';
import { openArchiveRule, openArchiveSection } from './support/ui.ts';

test.describe.configure({ mode: 'serial' });

test('scans a folder that was never scanned and lists what the scan read', async ({ page, request }) => {
  await openLibrary(page, FIXTURE_DIRECTORY);
  await expect(page.getByText(text('library.neverScanned', { folder: `/${FIXTURE_DIRECTORY}` }))).toBeVisible();

  const before = await knownJobIds(request);
  await fileBrowser(page).getByRole('button', { name: text('library.scanFolder'), exact: true }).click();
  const scanId = await newJobSince(request, before, 'scan');
  await expectJobCounts(request, scanId, { updated: EXPECTED_SCAN.read, failed: EXPECTED_SCAN.failed }, 'partially_failed');
  await expect(queueRow(page, 'scan', FIXTURE_DIRECTORY)).toBeVisible();
  await expect(fileBrowser(page).getByText(text('fileList.matching', { count: EXPECTED_SCAN.read }), { exact: true })).toBeVisible();

  await openJob(page, scanId);
  await expect(page.getByRole('heading', { level: 2, name: text('jobKind.scan') })).toBeVisible();
  await showAllResults(page);
  await expect(fileBrowser(page).getByText(text('fileList.selectableMatching', { count: EXPECTED_SCAN.read }), { exact: true })).toBeVisible();
});

test('renames from existing tags and selects exactly the missing-tag files across pages', async ({ page, request }) => {
  const renameId = await startFolderJob(page, request, FIXTURE_DIRECTORY, 'archive_music', async panel => {
    for (const branch of ['albums', 'tracks'] as const) {
      const rule = await openArchiveRule(panel, branch);
      await openArchiveSection(rule, 'edit');
      await rule.getByRole('combobox', { name: text('musicArchive.folder'), exact: true }).selectOption('keep');
      await rule.getByRole('combobox', { name: text('musicArchive.name'), exact: true }).selectOption(branch === 'albums' ? '{track} - {title}' : '{artist} - {title}');
      await expect(rule.getByRole('textbox', { name: text('archive.destination'), exact: true })).toBeHidden();
    }
  });
  await expectJobCounts(request, renameId, {
    updated: EXPECTED_RENAME.updated,
    skipped: EXPECTED_RENAME.skipped,
    failed: EXPECTED_RENAME.failed,
    missing_tags: EXPECTED_RENAME.missingTags,
  }, 'partially_failed');
  for (let index = 0; index < COLLISION_PAIRS; index++) {
    expect(pathExists(`${FIXTURE_DIRECTORY}/Twin Band - Twin ${index}.wav`)).toBe(true);
    expect(pathExists(`${FIXTURE_DIRECTORY}/Twin Band - Twin ${index} (2).wav`)).toBe(true);
  }

  await openJob(page, renameId);
  await showOnlyOutcome(page, text('reasons.missing_tags'));
  await expect(fileBrowser(page).getByText(text('fileList.selectableMatching', { count: EXPECTED_RENAME.missingTags }), { exact: true })).toBeVisible();

  const allMatches = fileBrowser(page).getByRole('checkbox', { name: text('fileList.selectMatching'), exact: true });
  const listRequests: string[] = [];
  page.on('request', (query) => {
    const url = new URL(query.url());
    if (url.pathname === `/api/jobs/${renameId}/items` && Number(url.searchParams.get('offset')) > 0) {
      listRequests.push(url.search);
    }
  });
  const idRequests: string[] = [];
  page.on('request', (query) => {
    const body = query.postData();
    if (query.method() === 'POST' && new URL(query.url()).pathname === `/api/jobs/${renameId}/selection` && body !== null && !('selected_ids' in JSON.parse(body))) {
      idRequests.push(body);
    }
  });
  await allMatches.click();
  await expect(fileBrowser(page).getByText(text('selection.summary', { count: EXPECTED_RENAME.missingTags }))).toBeVisible();
  await expect(allMatches).toBeChecked();
  expect(listRequests).toEqual([]);
  expect(idRequests).toHaveLength(1);
  expect(await fileBrowser(page).getByRole('listitem').count()).toBeLessThan(EXPECTED_RENAME.missingTags);

  const expected = (await allItems(request, renameId, { reason: 'missing_tags' })).map((item) => item.actual_path).sort();
  expect(expected).toHaveLength(EXPECTED_RENAME.missingTags);
  expect(new Set(expected).size).toBe(EXPECTED_RENAME.missingTags);
  await runSelectionAction(page, text('selection.copyPaths'));
  await expect.poll(async () => (await copiedPaths(page)).sort()).toEqual(expected);

  await page.setViewportSize({ width: 390, height: 844 });
  await allMatches.click();
  await expect(selectionBar(page)).toBeHidden();
  await expect(allMatches).not.toBeChecked();
  expect(idRequests).toHaveLength(1);
  await allMatches.click();
  await expect(fileBrowser(page).getByText(text('selection.summary', { count: EXPECTED_RENAME.missingTags }))).toBeVisible();
  expect(idRequests).toHaveLength(2);
});

test('restores the library selection and job outcome filter when switching views', async ({ page }) => {
  await openLibrary(page, FIXTURE_DIRECTORY);
  const librarySearch = page.getByRole('searchbox', { name: text('libraryFiles.search') });
  const selectedFile = 'untagged-0000.wav';
  await librarySearch.fill(selectedFile);
  await expect(fileBrowser(page).getByRole('listitem')).toHaveCount(1);
  await rowCheckbox(page, selectedFile).check();
  await queueRow(page, 'archive_music', FIXTURE_DIRECTORY).getByRole('link').click();
  const jobId = jobIdFromUrl(page);
  await expect(page.getByRole('heading', { level: 2, name: text('jobKind.archive_music') })).toBeVisible();

  const outcome = page.getByRole('combobox', { name: text('outcome.byReason') });
  await outcome.selectOption('missing_tags');
  await expect(fileBrowser(page).getByText(text('fileList.selectableMatching', { count: EXPECTED_RENAME.missingTags }), { exact: true })).toBeVisible();
  await page.getByRole('link', { name: text('library.backLabel') }).click();
  await expect(page).toHaveURL((url) => url.pathname === '/' && url.searchParams.get('dir') === FIXTURE_DIRECTORY);
  await expect(librarySearch).toHaveValue(selectedFile);
  await expect(rowCheckbox(page, selectedFile)).toBeChecked();
  await queueRow(page, 'archive_music', FIXTURE_DIRECTORY).getByRole('link').click();
  expect(jobIdFromUrl(page)).toBe(jobId);
  await expect(outcome).toHaveValue('missing_tags');
  await page.reload();
  await expect(outcome).toHaveValue('missing_tags');

  await rowCheckbox(page, selectedFile).check();
  await expect(selectionBar(page)).toBeVisible();
  await fileBrowser(page).getByRole('button', { name: text('selection.clear') }).click();
  await expect(selectionBar(page)).toBeHidden();
  await expect(queueSection(page)).toBeVisible();
});

test('finds a missing-tag file beyond the first page and copies only the match', async ({ page, request }) => {
  const jobs = (await (await request.get('/api/jobs')).json()) as { id: string; kind: string }[];
  const rename = jobs.find((job) => job.kind === 'archive_music');
  expect(rename).toBeDefined();
  await openJob(page, (rename as { id: string }).id);
  await showOnlyOutcome(page, text('reasons.missing_tags'));

  const name = `untagged-${String(UNTAGGED_FILES - 1).padStart(4, '0')}.wav`;
  await expect(fileBrowser(page).getByRole('listitem').first()).toBeVisible();
  await expect(rowCheckbox(page, name)).toHaveCount(0);

  await page.getByRole('searchbox', { name: text('files.search') }).fill(name.toUpperCase());
  await expect(fileRow(page, name)).toBeVisible();
  await rowCheckbox(page, name).check();
  await expect(fileBrowser(page).getByText(text('selection.summary', { count: 1 }))).toBeVisible();
  await runSelectionAction(page, text('selection.copyPaths'));
  await expect(page.getByText(text('selection.copied', { count: 1 }))).toBeVisible();
  expect(await copiedPaths(page)).toEqual([`${FIXTURE_DIRECTORY}/${name}`]);
});

test('switches the color theme from the keyboard', async ({ page }) => {
  await page.goto('/');
  await page.getByRole('radio', { name: text('theme.dark') }).focus();
  await page.keyboard.press('Space');
  await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'dark');
  await page.getByRole('radio', { name: text('theme.light') }).focus();
  await page.keyboard.press('Space');
  await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'light');
  // Delay hydration indefinitely to check the saved preference on the first paint.
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.route('**/assets/*.js', (route) => route.abort());
  await page.reload();
  await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'light');
});
