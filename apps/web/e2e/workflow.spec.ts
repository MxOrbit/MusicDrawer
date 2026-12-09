import { expect, test, type Page } from '@playwright/test';
import { EXPECTED_RENAME, EXPECTED_SCAN, FIXTURE_DIRECTORY } from './support/fixture.ts';

interface ApiJobItem {
  path: string;
  actual_path: string;
}

async function chooseFixtureDirectory(page: Page) {
  await page.getByRole('button', { name: 'Browse…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Choose a folder' });
  await dialog.getByRole('button', { name: `Open ${FIXTURE_DIRECTORY}` }).click();
  await expect(dialog.getByRole('textbox', { name: 'Filter folders' })).toBeFocused();
  await dialog.getByRole('button', { name: `Use ${FIXTURE_DIRECTORY}` }).click();
  await expect(page.getByRole('textbox', { name: 'Folder' })).toHaveValue(`/${FIXTURE_DIRECTORY}`);
}

async function expectCount(page: Page, label: string, value: number) {
  const tile = page.locator('dt', { hasText: new RegExp(`^${label}$`) }).locator('xpath=..');
  await expect(tile.locator('dd')).toHaveText(value.toLocaleString('en'));
}

test.describe.configure({ mode: 'serial' });

test('scans the library and reports read counts', async ({ page }) => {
  await page.goto('/');
  await chooseFixtureDirectory(page);
  await page.getByRole('button', { name: 'Start scan' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Library scan' })).toBeVisible();
  await expect(page.getByText('Completed').first()).toBeVisible();
  await expectCount(page, 'Files read', EXPECTED_SCAN.read);
  await expectCount(page, 'Could not read', EXPECTED_SCAN.failed);
  await expect(page.getByText('Missing tags')).toHaveCount(0);
  await expect(page.getByText('No tags or cover found').first()).toBeVisible();
});

test('renames from existing tags and selects exactly the missing-tag files across pages', async ({ page, request }) => {
  await page.goto('/');
  await page.getByText('Filename rename', { exact: true }).click();
  await chooseFixtureDirectory(page);
  await page.getByRole('button', { name: 'Start renaming' }).click();

  await expect(page.getByRole('heading', { level: 2, name: 'Filename rename' })).toBeFocused();
  await expectCount(page, 'Missing tags', EXPECTED_RENAME.missingTags);
  await expectCount(page, 'Updated', EXPECTED_RENAME.updated);
  await expectCount(page, 'Skipped', EXPECTED_RENAME.skipped);
  await expectCount(page, 'Failed', EXPECTED_RENAME.failed);

  const jobId = new URL(page.url()).searchParams.get('job');
  expect(jobId).not.toBeNull();

  const firstRowCheckbox = page.getByRole('list', { name: 'Files in this job' }).getByRole('checkbox').first();
  await firstRowCheckbox.check();
  await expect(page.getByText('1 file selected')).toBeVisible();

  const selectMissing = page.getByRole('button', { name: `Select all ${EXPECTED_RENAME.missingTags} files missing tags` });
  await expect(selectMissing).toBeEnabled();
  await selectMissing.click();
  await expect(page.getByText(`${EXPECTED_RENAME.missingTags} files selected`)).toBeVisible();
  await expect(page).toHaveURL(/reason=missing_tags/);

  await page.getByRole('button', { name: 'Copy selected paths' }).click();
  await expect(page.getByText(`Copied ${EXPECTED_RENAME.missingTags} paths.`)).toBeVisible();
  const copied = (await page.evaluate(() => navigator.clipboard.readText())).split('\n');

  const expected: string[] = [];
  for (let offset = 0; ; offset += 500) {
    const response = await request.get(`/api/jobs/${jobId}/items`, { params: { reason: 'missing_tags', offset, limit: 500 } });
    expect(response.ok()).toBe(true);
    const page_ = (await response.json()) as ApiJobItem[];
    expected.push(...page_.map((item) => item.actual_path));
    if (page_.length < 500) {
      break;
    }
  }
  expect(copied).toHaveLength(EXPECTED_RENAME.missingTags);
  expect(new Set(copied).size).toBe(EXPECTED_RENAME.missingTags);
  expect([...copied].sort()).toEqual([...expected].sort());
});

test('restores the opened job after a reload and copies all matching paths', async ({ page, request }) => {
  const jobs = (await (await request.get('/api/jobs')).json()) as { id: string; kind: string }[];
  const rename = jobs.find((job) => job.kind === 'rename');
  expect(rename).toBeDefined();

  await page.goto(`/?job=${rename?.id}&reason=destination_exists`);
  await expect(page.getByRole('heading', { level: 2, name: 'Filename rename' })).toBeVisible();
  await expect(page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem')).not.toHaveCount(0);

  await page.getByRole('button', { name: 'Copy paths of all matching files' }).click();
  await expect(page.getByText('Copied 3 paths.')).toBeVisible();
  const copied = (await page.evaluate(() => navigator.clipboard.readText())).split('\n');
  expect(copied).toHaveLength(3);
  expect(copied.every((path) => path.startsWith(`${FIXTURE_DIRECTORY}/twin-`))).toBe(true);
});

test('switches the color theme from the keyboard', async ({ page }) => {
  await page.goto('/');
  await page.getByRole('radio', { name: 'Dark' }).focus();
  await page.keyboard.press('Space');
  await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'dark');
  await page.getByRole('radio', { name: 'Light' }).focus();
  await page.keyboard.press('Space');
  await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'light');
  // Delay hydration indefinitely to check the saved preference on the first paint.
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.route('**/assets/*.js', (route) => route.abort());
  await page.reload();
  await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'light');
});
