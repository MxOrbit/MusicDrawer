import { expect, test, type Locator, type Page } from '@playwright/test';
import { fileBrowser, openLibrary, rowCheckbox, selectionBar } from './support/console.ts';
import { SINGLES, SINGLES_DIRECTORY } from './support/fixture';
import { scanFolder } from './support/jobs.ts';
import { text, useLocale } from './support/text.ts';

test.beforeAll(async ({ request }) => {
  await scanFolder(request, SINGLES_DIRECTORY);
});

async function selectOneFile(page: Page) {
  await openLibrary(page, SINGLES_DIRECTORY);
  await rowCheckbox(page, SINGLES[0].file).check();
  await expect(selectionBar(page)).toBeVisible();
}

/** Whether a button shows its whole label inside the window. */
async function labelIsWhole(button: Locator): Promise<boolean> {
  return button.evaluate((element) => {
    const rect = element.getBoundingClientRect();
    const inWindow = rect.left >= 0 && rect.right <= window.innerWidth;
    const clipped = [element, ...element.querySelectorAll('*')].some((node) => node.scrollWidth > node.clientWidth + 1);
    return inWindow && !clipped;
  });
}

async function expectWholeLabels(page: Page) {
  for (const button of await selectionBar(page).getByRole('button').all()) {
    expect(await labelIsWhole(button), (await button.innerText()) || 'button without text').toBe(true);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
}

/** Every action is a labelled button of the bar or an entry of its More menu. */
async function expectActionReachable(page: Page, label: string) {
  const bar = selectionBar(page);
  if (await bar.getByRole('button', { name: label, exact: true }).isVisible()) {
    return;
  }
  await bar.getByRole('button', { name: text('selection.more'), exact: true }).click();
  const menu = page.getByRole('menu');
  await expect(menu.getByRole('menuitem', { name: label, exact: true }).or(menu.getByText(label, { exact: true })).first()).toBeVisible();
  await page.keyboard.press('Escape');
}

const ACTIONS = ['selection.editTags', 'selection.matchRelease', 'selection.tagFromSources', 'selection.organize', 'selection.copyPaths', 'selection.clear'];

test('names every action in the selection bar without hovering', async ({ page }) => {
  await selectOneFile(page);
  await expectWholeLabels(page);
  for (const key of ACTIONS) {
    await expectActionReachable(page, text(key));
  }
  const organize = selectionBar(page).getByRole('button', { name: text('selection.organize'), exact: true });
  if (await organize.isVisible()) {
    await organize.focus();
  }
  await expectWholeLabels(page);
});

for (const [locale, width] of [['de', 1280], ['ru', 1280], ['hi', 1280], ['de', 1024], ['ru', 820]] as const) {
  test.describe(`${locale} at ${width}px`, () => {
    test.use({ locale, viewport: { width, height: 800 } });
    test.beforeEach(() => useLocale(locale));
    test.afterEach(() => useLocale('en'));

    test('keeps labels whole and moves what does not fit into the More menu', async ({ page }) => {
      await selectOneFile(page);
      await expectWholeLabels(page);
      await expect(fileBrowser(page)).toBeVisible();
    });
  });
}

test.describe('touch selection actions', () => {
  test.use({ hasTouch: true, viewport: { width: 390, height: 844 }, reducedMotion: 'reduce' });

  test('keeps whole labels and reaches every action', async ({ page }) => {
    await selectOneFile(page);
    await expectWholeLabels(page);
    for (const key of ACTIONS) {
      await expectActionReachable(page, text(key));
    }
  });
});
