import { expect, test, type Page } from '@playwright/test';
import { chooseDirectory, expectCount } from './support/ui.ts';
import { EXPECTED_RENAME, EXPECTED_SCAN, FIXTURE_DIRECTORY, UNTAGGED_FILES } from './support/fixture.ts';

interface ApiJobItem {
  path: string;
  actual_path: string;
}

async function chooseFixtureDirectory(page: Page) {
  await chooseDirectory(page, FIXTURE_DIRECTORY);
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
  await page.getByRole('combobox', { name: 'Job type' }).selectOption({ label: 'Filename rename' });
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

test('opens a completed job from the global queue and restores its outcome filter after reload', async ({ page }) => {
  await page.goto('/');
  await page.getByRole('button', { name: /^Job queue/ }).click();
  const queue = page.getByRole('dialog', { name: 'Job queue' });
  await queue.getByRole('button', { name: /Filename rename/ }).filter({ hasText: `/${FIXTURE_DIRECTORY}` }).click();
  await expect(queue).toBeHidden();

  const filter = page.getByRole('combobox', { name: 'Filter by outcome' });
  await filter.selectOption({ label: 'Destination exists' });
  await expect(page).toHaveURL(/reason=destination_exists/);
  const filteredJobUrl = page.url();
  await page.reload();
  await expect(page).toHaveURL(filteredJobUrl);
  await expect(page.getByRole('heading', { level: 2, name: 'Filename rename' })).toBeVisible();
  await expect(filter).toHaveValue('destination_exists');
  await expect(page.getByRole('list', { name: 'Files in this job' }).getByRole('listitem')).not.toHaveCount(0);

  await page.getByRole('button', { name: 'Copy paths of all matching files' }).click();
  await expect(page.getByText('Copied 3 paths.')).toBeVisible();
  const copied = (await page.evaluate(() => navigator.clipboard.readText())).split('\n');
  expect(copied).toHaveLength(3);
  expect(copied.every((path) => path.startsWith(`${FIXTURE_DIRECTORY}/twin-`))).toBe(true);

  await filter.focus();
  await filter.pressSequentially('All');
  await expect(filter).toHaveValue('');
  await expect(page).not.toHaveURL(/reason=/);
  await filter.click();
  await expect(filter).toBeFocused();
  expect(await page.evaluate(() => window.getSelection()?.toString())).toBe('');
});

test('finds a missing-tag file beyond the first page and bulk-copies only the matches', async ({ page, request }) => {
  const jobs = (await (await request.get('/api/jobs')).json()) as { id: string; kind: string }[];
  const rename = jobs.find((job) => job.kind === 'rename');
  expect(rename).toBeDefined();
  await page.goto(`/?job=${rename?.id}&reason=missing_tags`);

  const name = `untagged-${String(UNTAGGED_FILES - 1).padStart(4, '0')}.wav`;
  const file = page.getByRole('checkbox', { name: `Select ${name}` });
  const results = page.getByRole('list', { name: 'Files in this job' });
  await expect(results.getByRole('listitem').first()).toBeVisible();
  await expect(file).toHaveCount(0);

  await page.getByRole('searchbox', { name: 'Search job files' }).fill(name.toUpperCase());
  await expect(file).toBeVisible();
  await expect(page.getByRole('button', { name: `Tag all ${UNTAGGED_FILES} files missing tags` })).toHaveCount(0);
  await page.getByRole('button', { name: 'Select all matching files' }).click();
  await expect(file).toBeChecked();
  await expect(page.getByText('1 file selected')).toBeVisible();
  await page.getByRole('button', { name: 'Copy paths of all matching files' }).click();
  await expect(page.getByText('Copied 1 path.')).toBeVisible();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(`${FIXTURE_DIRECTORY}/${name}`);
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
