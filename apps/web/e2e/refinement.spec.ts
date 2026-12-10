import { expect, test, type Locator, type Page } from '@playwright/test';
import { EDITOR_FIXTURE, FIXTURE_ALBUM, FIXTURE_ARTIST } from './support/fixture.ts';
import { allItems, openedJobId, readFolder, waitForCompletion, type ApiJob } from './support/jobs.ts';
import { chooseDirectory, expectCount } from './support/ui.ts';

const { studio, studioFiles, bench, benchFiles, benchArtist, benchAlbum } = EDITOR_FIXTURE;

async function openBulkFromLibrary(page: Page, directory: string, names: readonly string[]) {
  await chooseDirectory(page, directory);
  const files = page.getByRole('region', { name: 'Files', exact: true });
  for (const name of names) {
    await files.getByRole('checkbox', { name: `Select ${directory}/${name}`, exact: true }).check();
  }
  const label = `Edit tags of ${names.length} files`;
  await files.getByRole('button', { name: label, exact: true }).click();
  return page.getByRole('dialog', { name: label, exact: true });
}

async function openSingleInViewer(page: Page, triggerName: string, basename: string) {
  await page.getByRole('button', { name: `View ${triggerName}`, exact: true }).click();
  const viewer = page.getByRole('dialog', { name: basename, exact: true });
  await viewer.getByRole('button', { name: 'Edit tags', exact: true }).click();
  return viewer;
}

async function submitRefinement(page: Page, button: Locator) {
  const [response] = await Promise.all([
    page.waitForResponse((response) =>
      new URL(response.url()).pathname === '/api/refinement/jobs' && response.request().method() === 'POST',
    ),
    button.click(),
  ]);
  expect(response.ok()).toBe(true);
  const accepted = (await response.json()) as ApiJob;
  await expect(page.getByText('Tag edits queued', { exact: true })).toBeVisible();
  return accepted.id;
}

test('opens the library editor without a prior scan and restores a draft after closing the viewer', async ({ page }) => {
  await page.goto('/');
  await chooseDirectory(page, studio);
  const name = studioFiles[0];
  const path = `${studio}/${name}`;
  const viewer = await openSingleInViewer(page, path, name);
  const title = viewer.getByRole('textbox', { name: 'Title', exact: true });
  await expect(title).toHaveValue('Alpha');
  await title.fill('Alpha draft');
  await viewer.getByRole('button', { name: 'Close file viewer' }).click();
  await expect(viewer).toBeHidden();
  await expect(page.getByRole('button', { name: `View ${path}`, exact: true })).toBeFocused();

  await openSingleInViewer(page, path, name);
  await expect(title).toHaveValue('Alpha draft');
  await viewer.getByRole('button', { name: 'Close file viewer' }).click();
  await page.reload();
  await expect(page.getByRole('region', { name: 'Files', exact: true })).toBeVisible();
  expect(new URL(page.url()).searchParams.get('job')).toBeNull();
});

test('looks a release up, maps files by evidence only and writes just the mapped files', async ({ page, request }) => {
  await page.goto('/');
  const bulk = await openBulkFromLibrary(page, studio, studioFiles);
  await expect(bulk.getByRole('tab', { name: 'Album edits', selected: true })).toBeVisible();

  await bulk.getByRole('tab', { name: 'Find release' }).click();
  await expect(bulk.getByRole('textbox', { name: 'Search terms' })).toHaveValue(FIXTURE_ALBUM);
  await bulk.getByRole('button', { name: 'Search', exact: true }).click();
  const results = bulk.getByRole('list', { name: 'Search results' });
  await expect(results.getByText(FIXTURE_ALBUM, { exact: true })).toBeVisible();
  await expect(results.getByText('Album title matches')).toBeVisible();
  await bulk.getByRole('button', { name: `Use ${FIXTURE_ALBUM}` }).click();

  const mapping = bulk.getByRole('list', { name: 'File to track mapping' });
  await expect(mapping.getByRole('combobox', { name: 'Track for studio-1.wav' })).toHaveValue(/Alpha/);
  await expect(mapping.getByRole('combobox', { name: 'Track for studio-2.wav' })).toHaveValue(/Beta/);
  await expect(mapping.getByRole('combobox', { name: 'Track for studio-3.wav' })).toHaveValue(/Gamma/);
  await expect(mapping.getByRole('combobox', { name: 'Track for studio-4.wav' })).toHaveValue('Not mapped');
  await expect(bulk.getByText('3 of 4 files mapped.')).toBeVisible();

  await bulk.getByRole('button', { name: 'Apply to 3 mapped files' }).click();
  await expect(bulk.getByText('Changes prepared for 3 files.')).toBeVisible();

  await bulk.getByRole('button', { name: 'Review changes', exact: true }).click();
  const review = page.getByRole('dialog', { name: 'Review changes', exact: true });
  await expect(review.getByRole('checkbox', { name: 'Save studio-4.wav' })).toHaveCount(0);
  const editJob = await submitRefinement(page, review.getByRole('button', { name: /^Save \d+ files?$/ }));

  await expect(review).toBeHidden();
  await expect(bulk).toBeHidden();
  expect(new URL(page.url()).searchParams.get('job')).toBeNull();
  await waitForCompletion(request, editJob);

  const folder = await readFolder(request, studio);
  const tags = (file: string) => folder.get(`${studio}/${file}`)?.media;
  expect(tags('studio-1.wav')).toMatchObject({ title: 'Alpha', album: FIXTURE_ALBUM, track: 1, artist: FIXTURE_ARTIST });
  expect(tags('studio-2.wav')).toMatchObject({ title: 'Beta', album: FIXTURE_ALBUM, track: 2 });
  expect(tags('studio-3.wav')).toMatchObject({ title: 'Gamma', album: FIXTURE_ALBUM, track: 3 });
  expect(tags('studio-4.wav')).toMatchObject({ title: 'Unlisted' });
  expect(tags('studio-4.wav')?.album ?? null).toBeNull();
});

test('edits and clears tags inside a job result viewer and leaves other files alone', async ({ page, request }) => {
  await page.goto('/');
  await chooseDirectory(page, bench);
  await page.getByRole('button', { name: 'Start scan' }).click();
  await expectCount(page, 'Files read', benchFiles.length);
  const scanJob = openedJobId(page);

  const viewer = await openSingleInViewer(page, benchFiles[0], benchFiles[0]);
  const title = viewer.getByRole('textbox', { name: 'Title', exact: true });
  await expect(title).toHaveValue('Bench 1');
  await title.fill('Bench One');
  await viewer.getByRole('button', { name: 'Clear Album', exact: true }).click();
  await expect(viewer.getByText(`Will be removed · was ${benchAlbum}`)).toBeVisible();

  const editJob = await submitRefinement(page, viewer.getByRole('button', { name: 'Save 1 file', exact: true }));
  await expect(viewer).toBeHidden();
  expect(openedJobId(page)).toBe(scanJob);
  await waitForCompletion(request, editJob);
  expect(await allItems(request, editJob)).toMatchObject([{ path: `${bench}/${benchFiles[0]}`, status: 'updated' }]);

  const folder = await readFolder(request, bench);
  expect(folder.get(`${bench}/${benchFiles[0]}`)?.media).toMatchObject({ title: 'Bench One', artist: benchArtist, track: 1 });
  expect(folder.get(`${bench}/${benchFiles[0]}`)?.media?.album ?? null).toBeNull();
  expect(folder.get(`${bench}/${benchFiles[1]}`)?.media).toMatchObject({ title: 'Bench 2', album: benchAlbum, track: 2 });
});

test('keeps the mobile job form collapsible and restores the filtered list after editing', async ({ page, request }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const response = await request.post('/api/jobs', { data: { kind: 'scan', directory: studio } });
  expect(response.ok()).toBe(true);
  const job = await response.json() as ApiJob;
  await waitForCompletion(request, job.id);
  await page.goto('/?job=' + job.id);
  const composer = page.getByRole('button', { name: 'New job', exact: true });
  await expect(composer).toHaveAttribute('aria-expanded', 'false');
  await expect(page.getByRole('combobox', { name: 'Job type' })).toBeHidden();
  await composer.click();
  await expect(page.getByRole('combobox', { name: 'Job type' })).toBeVisible();
  await composer.click();

  const search = page.getByRole('searchbox', { name: 'Search job files' });
  await search.fill(studioFiles[0]);
  const file = page.getByRole('button', { name: 'View ' + studioFiles[0], exact: true });
  await expect(file).toBeVisible();
  await file.click();
  const viewer = page.getByRole('dialog', { name: studioFiles[0], exact: true });
  await viewer.getByRole('button', { name: 'Edit tags', exact: true }).click();
  await expect(viewer.getByRole('textbox', { name: 'Title', exact: true })).toBeVisible();
  await viewer.getByRole('button', { name: 'Close file viewer' }).click();
  await expect(search).toHaveValue(studioFiles[0]);
  await expect(file).toBeFocused();
});
