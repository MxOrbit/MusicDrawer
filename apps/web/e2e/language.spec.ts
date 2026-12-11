import { expect, test } from '@playwright/test';
import { SINGLES_DIRECTORY } from './support/fixture';
import { fileBrowser } from './support/console.ts';
import { scanFolder } from './support/jobs.ts';
import { text } from './support/text.ts';

test.use({ locale: 'zh-CN' });

test('can switch to every language offered by the production bundle', async ({ page }) => {
  await page.goto('/');
  const picker = page.getByRole('combobox').filter({ has: page.locator('option[value="zh-TW"]') });
  await expect(picker.locator('option[value="zh-TW"]')).toBeAttached();
  const languages = await picker.evaluate((select: HTMLSelectElement) => Array.from(select.options, option => option.value));
  expect(languages).toHaveLength(13);
  for (const language of languages) {
    await picker.selectOption(language);
    await expect(page.locator('html')).toHaveAttribute('lang', language);
    await expect(picker).toHaveValue(language);
    await expect(page.locator('body')).not.toContainText(/\b(?:shell|folders|queue|fileList|filters|inspector|jobState|history)\.[a-zA-Z]+/);
  }
});

test('uses the browser language, switches the current job in place and remembers the choice', async ({ page, request }) => {
  const job = await scanFolder(request, SINGLES_DIRECTORY);
  await page.goto(`/jobs/${job.id}`);
  const url = page.url();
  await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN');
  await expect(page.getByRole('heading', { level: 2, name: '扫描音乐库' })).toBeVisible();
  await page.getByRole('combobox', { name: '语言', exact: true }).selectOption('en');
  await expect(page.getByRole('heading', { level: 2, name: text('jobKind.scan') })).toBeVisible();
  await expect(fileBrowser(page)).toBeVisible();
  await expect(page).toHaveURL(url);
  await page.reload();
  await expect(page.locator('html')).toHaveAttribute('lang', 'en');
  await expect(page.getByRole('combobox', { name: text('language.label') })).toHaveValue('en');
});
