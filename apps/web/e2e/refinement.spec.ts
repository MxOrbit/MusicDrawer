import { expect, test, type Page } from '@playwright/test';
import { EDITOR_FIXTURE, FIXTURE_ALBUM, FIXTURE_ARTIST } from './support/fixture.ts';
import { openedJobId, readFolder, waitForCompletion } from './support/jobs.ts';
import { chooseDirectory, expectCount } from './support/ui.ts';

const { studio, studioFiles, bench, benchFiles, benchArtist, benchAlbum } = EDITOR_FIXTURE;

async function openFolderInEditor(page: Page, folder: string, fileCount: number) {
  await page.getByRole('navigation', { name: 'Main' }).getByRole('button', { name: 'Edit tags' }).click();
  await expect(page.getByRole('heading', { level: 2, name: 'Choose files to edit' })).toBeVisible();
  await page.getByRole('button', { name: `Open ${folder}` }).click();
  await page.getByRole('checkbox', { name: `Select all ${fileCount} files in this folder` }).check();
  await page.getByRole('button', { name: `Edit tags of ${fileCount} files` }).click();
  await expect(page.getByRole('heading', { level: 2, name: 'Edit tags' })).toBeFocused();
}

test('opens the editor without a prior scan and offers the folder picker after a reload', async ({ page }) => {
  await page.goto('/?view=edit');
  await expect(page.getByRole('heading', { level: 2, name: 'Choose files to edit' })).toBeVisible();
  await expect(page.getByRole('button', { name: `Open ${studio}` })).toBeVisible();
});

test('looks a release up, maps files by evidence only and writes just the mapped files', async ({ page, request }) => {
  await page.goto('/');
  await openFolderInEditor(page, studio, studioFiles.length);

  await page.getByRole('tab', { name: 'Find release' }).click();
  await expect(page.getByRole('textbox', { name: 'Search terms' })).toHaveValue(FIXTURE_ALBUM);
  await page.getByRole('button', { name: 'Search' }).click();
  const results = page.getByRole('list', { name: 'Search results' });
  await expect(results.getByText(FIXTURE_ALBUM, { exact: true })).toBeVisible();
  await expect(results.getByText('Album title matches')).toBeVisible();
  await page.getByRole('button', { name: `Use ${FIXTURE_ALBUM}` }).click();

  const mapping = page.getByRole('list', { name: 'File to track mapping' });
  await expect(mapping.getByRole('combobox', { name: 'Track for studio-1.wav' })).toHaveValue(/Alpha/);
  await expect(mapping.getByRole('combobox', { name: 'Track for studio-2.wav' })).toHaveValue(/Beta/);
  await expect(mapping.getByRole('combobox', { name: 'Track for studio-3.wav' })).toHaveValue(/Gamma/);
  await expect(mapping.getByRole('combobox', { name: 'Track for studio-4.wav' })).toHaveValue('Not mapped');
  await expect(page.getByText('3 of 4 files mapped.')).toBeVisible();

  await page.getByRole('button', { name: 'Apply to 3 mapped files' }).click();
  await expect(page.getByText('Applied to 3 files. Review and save to write the tags.')).toBeVisible();

  await page.getByRole('button', { name: /^Review \d+ changed files?$/ }).click();
  const dialog = page.getByRole('dialog', { name: 'Review changes' });
  await expect(dialog.getByRole('checkbox', { name: 'Save studio-4.wav' })).toHaveCount(0);
  await dialog.getByRole('button', { name: /^Save \d+ files?$/ }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Manual tag edit' })).toBeFocused();
  await waitForCompletion(request, openedJobId(page));

  const folder = await readFolder(request, studio);
  const tags = (file: string) => folder.get(`${studio}/${file}`)?.media;
  expect(tags('studio-1.wav')).toMatchObject({ title: 'Alpha', album: FIXTURE_ALBUM, track: 1, artist: FIXTURE_ARTIST });
  expect(tags('studio-2.wav')).toMatchObject({ title: 'Beta', album: FIXTURE_ALBUM, track: 2 });
  expect(tags('studio-3.wav')).toMatchObject({ title: 'Gamma', album: FIXTURE_ALBUM, track: 3 });
  expect(tags('studio-4.wav')).toMatchObject({ title: 'Unlisted' });
  expect(tags('studio-4.wav')?.album ?? null).toBeNull();
});

test('edits and clears single tags from a job result and leaves everything else alone', async ({ page, request }) => {
  await page.goto('/');
  await chooseDirectory(page, bench);
  await page.getByRole('button', { name: 'Start scan' }).click();
  await expectCount(page, 'Files read', benchFiles.length);

  await page.getByRole('button', { name: `Edit tags of ${benchFiles[0]}` }).click();
  const title = page.getByRole('textbox', { name: 'Title', exact: true });
  await expect(title).toHaveValue('Bench 1');
  await title.fill('Bench One');
  await page.getByRole('button', { name: 'Clear Album', exact: true }).click();
  await expect(page.getByText(`Will be removed · was ${benchAlbum}`)).toBeVisible();

  await page.getByRole('button', { name: 'Review 1 changed file' }).click();
  const dialog = page.getByRole('dialog', { name: 'Review changes' });
  await expect(dialog.getByText('Bench 1 → Bench One')).toBeVisible();
  await expect(dialog.getByText(`${benchAlbum} → Removed`)).toBeVisible();
  await dialog.getByRole('button', { name: 'Save 1 file' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Manual tag edit' })).toBeFocused();
  await waitForCompletion(request, openedJobId(page));
  await expectCount(page, 'Updated', 1);

  const folder = await readFolder(request, bench);
  expect(folder.get(`${bench}/${benchFiles[0]}`)?.media).toMatchObject({ title: 'Bench One', artist: benchArtist, track: 1 });
  expect(folder.get(`${bench}/${benchFiles[0]}`)?.media?.album ?? null).toBeNull();
  expect(folder.get(`${bench}/${benchFiles[1]}`)?.media).toMatchObject({ title: 'Bench 2', album: benchAlbum, track: 2 });
});
