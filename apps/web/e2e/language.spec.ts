import { expect, test } from '@playwright/test';
import { SINGLES_DIRECTORY } from './support/fixture';

test.use({ locale: 'zh-CN' });

test('can switch to every language offered by the production bundle', async ({ page }) => {
  await page.goto('/');
  const picker = page.getByRole('banner').getByRole('combobox');
  await expect(picker.locator('option[value="zh-TW"]')).toBeAttached();
  const languages = await picker.evaluate((select: HTMLSelectElement) => Array.from(select.options, option => option.value));
  for (const language of languages) {
    await picker.selectOption(language);
    await expect(page.locator('html')).toHaveAttribute('lang', language);
    await expect(picker).toHaveValue(language);
  }
});

test('uses the browser language, switches the current job in place and remembers the choice', async ({ page, request }) => {
  const response = await request.post('/api/jobs', { data: { kind: 'scan', directory: SINGLES_DIRECTORY } });
  expect(response.ok()).toBeTruthy();
  const job = await response.json() as { id: string };
  await page.goto(`/?job=${job.id}&reason=read_failed`);
  const url = page.url();
  await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN');
  await expect(page.getByRole('heading', { name: '扫描音乐库' })).toBeVisible();
  const filter = page.getByRole('combobox', { name: '按处理结果筛选' });
  await expect(filter.locator('option:checked')).toHaveText('无法读取文件');
  await page.getByRole('combobox', { name: '语言', exact: true }).selectOption('en');
  await expect(page.getByRole('heading', { name: 'Library scan' })).toBeVisible();
  await expect(page.getByRole('combobox', { name: 'Filter by outcome' }).locator('option:checked')).toHaveText('Could not read file');
  await expect(page).toHaveURL(url);
  await page.reload();
  await expect(page.locator('html')).toHaveAttribute('lang', 'en');
  await expect(page.getByRole('combobox', { name: 'Language' })).toHaveValue('en');
});
