import { expect, type Locator, type Page } from '@playwright/test';
import { folderText, text } from './text.ts';

export function archiveRule(panel: Locator, branch: 'albums' | 'tracks'): Locator {
  return panel.getByRole('group', { name: text(`musicArchive.${branch}`), exact: true });
}

export async function openArchiveRule(panel: Locator, branch: 'albums' | 'tracks') {
  const rule = archiveRule(panel, branch);
  const toggle = rule.getByRole('button', { name: text(`musicArchive.${branch}`), exact: true });
  await expect(toggle).toBeVisible();
  if (await toggle.getAttribute('aria-expanded') === 'false') await toggle.click();
  return rule;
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
  await picker.getByRole('button', { name: text('directoryPicker.root'), exact: true }).click();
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
