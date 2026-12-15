import { expect, type Locator, type Page } from '@playwright/test';
import { folderText, text } from './text.ts';

export function archiveRule(panel: Locator, branch: 'albums' | 'tracks'): Locator {
  return panel.getByRole('group', { name: text(`musicArchive.${branch}`), exact: true });
}

export async function openArchiveSection(rule: Locator, name: 'edit' | 'advanced' | 'online') {
  const section = rule.getByRole('button', { name: text(`musicArchive.${name}`), exact: true });
  await expect(section).toBeVisible();
  if (await section.getAttribute('aria-expanded') === 'false') await section.click();
}

export async function chooseArchiveDestination(rule: Locator, page: Page, directory: string) {
  await openArchiveSection(rule, 'edit');
  await rule.getByRole('button', { name: text('archive.chooseDestination'), exact: true }).click();
  const picker = page.getByRole('dialog', { name: text('archive.pickerTitle'), exact: true });
  await picker.getByRole('button', { name: text('directoryPicker.openFolder', { name: directory }), exact: true }).click();
  await expect(picker.getByRole('textbox', { name: text('directoryPicker.filter'), exact: true })).toBeFocused();
  await picker.getByRole('button', { name: text('directoryPicker.selectNamed', { name: directory }), exact: true }).click();
  await expect(rule.getByRole('textbox', { name: text('archive.destination'), exact: true })).toHaveValue(folderText(directory));
}

export async function useOfflineAlbumRule(albums: Locator) {
  await openArchiveSection(albums, 'online');
  await albums.getByRole('checkbox', { name: text('archiveAlbums.lookupReleaseDate'), exact: true }).uncheck();
}

export async function labelIsWhole(button: Locator): Promise<boolean> {
  return button.evaluate((element) => {
    const rect = element.getBoundingClientRect();
    const inWindow = rect.left >= 0 && rect.right <= window.innerWidth;
    const clipped = [element, ...element.querySelectorAll('*')].some((node) => node.scrollWidth > node.clientWidth + 1);
    return inWindow && !clipped;
  });
}

export async function chooseDirectory(page: Page, directory: string, fieldLabel = 'Folder') {
  await page.getByRole('button', { name: 'Browse…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Choose a folder' });
  await dialog.getByRole('button', { name: `Open ${directory}` }).click();
  await expect(dialog.getByRole('textbox', { name: 'Filter folders' })).toBeFocused();
  await dialog.getByRole('button', { name: `Use ${directory}` }).click();
  await expect(page.getByRole('textbox', { name: fieldLabel, exact: true })).toHaveValue(`/${directory}`);
}

/** A full path is exposed to hover and assistive tech through the `title` attribute when the visible text is shortened. */
export async function expectPathTooltip(target: Locator, path: string) {
  await expect(target).toHaveAttribute('title', path);
}
