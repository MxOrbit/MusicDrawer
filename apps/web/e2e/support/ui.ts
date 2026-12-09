import { expect, type Locator, type Page } from '@playwright/test';

export async function chooseDirectory(page: Page, directory: string, fieldLabel = 'Folder') {
  await page.getByRole('button', { name: 'Browse…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Choose a folder' });
  await dialog.getByRole('button', { name: `Open ${directory}` }).click();
  await expect(dialog.getByRole('textbox', { name: 'Filter folders' })).toBeFocused();
  await dialog.getByRole('button', { name: `Use ${directory}` }).click();
  await expect(page.getByRole('textbox', { name: fieldLabel, exact: true })).toHaveValue(`/${directory}`);
}

export async function expectCount(page: Page, label: string, value: number) {
  const tile = page.locator('dt', { hasText: new RegExp(`^${label}$`) }).locator('xpath=..');
  await expect(tile.locator('dd')).toHaveText(value.toLocaleString('en'));
}

export async function chooseDestination(scope: Page | Locator, page: Page, directory: string) {
  await scope.getByRole('button', { name: 'Choose destination…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Choose the destination folder' });
  await dialog.getByRole('button', { name: `Open ${directory}` }).click();
  await expect(dialog.getByRole('textbox', { name: 'Filter folders' })).toBeFocused();
  await dialog.getByRole('button', { name: `Use ${directory}` }).click();
  await expect(scope.getByRole('textbox', { name: 'Destination folder' })).toHaveValue(`/${directory}`);
}
