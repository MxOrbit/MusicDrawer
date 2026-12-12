import { expect, type Locator, type Page } from '@playwright/test';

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

export async function chooseDestination(scope: Page | Locator, page: Page, directory: string) {
  await scope.getByRole('button', { name: 'Choose destination…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Choose the destination folder' });
  await dialog.getByRole('button', { name: `Open ${directory}` }).click();
  await expect(dialog.getByRole('textbox', { name: 'Filter folders' })).toBeFocused();
  await dialog.getByRole('button', { name: `Use ${directory}` }).click();
  await expect(scope.getByRole('textbox', { name: 'Destination folder' })).toHaveValue(`/${directory}`);
}

async function chooseFolderIn(scope: Page | Locator, page: Page, options: { opener: string; dialog: string; field: string; directory: string }) {
  await scope.getByRole('button', { name: options.opener }).click();
  const dialog = page.getByRole('dialog', { name: options.dialog });
  await dialog.getByRole('button', { name: `Open ${options.directory}` }).click();
  await expect(dialog.getByRole('textbox', { name: 'Filter folders' })).toBeFocused();
  await dialog.getByRole('button', { name: `Use ${options.directory}` }).click();
  await expect(scope.getByRole('textbox', { name: options.field })).toHaveValue(`/${options.directory}`);
}

export async function chooseAlbumsFolder(scope: Page | Locator, page: Page, directory: string) {
  await chooseFolderIn(scope, page, {
    opener: 'Choose albums folder…',
    dialog: 'Choose the albums folder',
    field: 'Albums folder',
    directory,
  });
}

export async function chooseExtraAlbumFolder(scope: Page | Locator, page: Page, directory: string) {
  await chooseFolderIn(scope, page, {
    opener: 'Choose link folder…',
    dialog: 'Choose the folder to link tracks into',
    field: 'Also link these tracks into',
    directory,
  });
}

/** A full path is exposed to hover and assistive tech through the `title` attribute when the visible text is shortened. */
export async function expectPathTooltip(target: Locator, path: string) {
  await expect(target).toHaveAttribute('title', path);
}
