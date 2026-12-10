import { expect, test, type Locator } from '@playwright/test';
import { SINGLES_DIRECTORY } from './support/fixture';
import { waitForCompletion } from './support/jobs';

test.beforeEach(async ({ page, request }) => {
  const response = await request.post('/api/jobs', { data: { kind: 'scan', directory: SINGLES_DIRECTORY } });
  expect(response.ok()).toBe(true);
  const { id } = await response.json();
  await waitForCompletion(request, id);
  await page.goto(`/?job=${id}`);
  await page.getByRole('list', { name: 'Files in this job' }).getByRole('checkbox').first().check();
});

function showsLabel(button: Locator) {
  return button.evaluate((element) => {
    const label = element.querySelector('span')!.getBoundingClientRect();
    return label.right <= element.getBoundingClientRect().right;
  });
}

test('reveals the action inside its button on hover and keyboard focus', async ({ page }) => {
  const archive = page.getByRole('button', { name: 'Archive selected files', exact: true });
  const group = page.getByRole('button', { name: 'Group selected files into albums' });
  await expect.poll(() => showsLabel(archive)).toBe(false);
  await archive.hover();
  await expect.poll(() => showsLabel(archive)).toBe(true);
  await group.hover();
  await expect.poll(() => showsLabel(group)).toBe(true);
  await expect.poll(() => showsLabel(archive)).toBe(false);

  await page.getByRole('button', { name: 'Tag 1 selected file' }).focus();
  await page.keyboard.press('Tab');
  await expect(archive).toBeFocused();
  await expect.poll(() => showsLabel(archive)).toBe(true);
  await page.keyboard.press('Enter');
  await expect(page.getByRole('dialog', { name: 'Archive files' })).toBeVisible();
});

test.describe('touch selection actions', () => {
  test.use({ hasTouch: true, viewport: { width: 390, height: 844 }, reducedMotion: 'reduce' });

  test('shows action names before the first tap', async ({ page }) => {
    const archive = page.getByRole('button', { name: 'Archive selected files', exact: true });
    const clear = page.getByRole('button', { name: 'Clear selection' });
    await expect.poll(() => showsLabel(archive)).toBe(true);
    await expect.poll(() => showsLabel(clear)).toBe(true);
    await archive.tap();
    await expect(page.getByRole('dialog', { name: 'Archive files' })).toBeVisible();
  });
});
