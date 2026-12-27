import { mkdtempSync, writeFileSync } from 'node:fs';
import { basename, join } from 'node:path';
import { expect, test, type Page } from '@playwright/test';
import { fileBrowser, openJob, openLibrary, rowCheckbox, selectionBar, showAllResults } from './support/console.ts';
import { SINGLES, SINGLES_DIRECTORY, wavFile } from './support/fixture';
import { musicPath, scanFolder } from './support/jobs.ts';
import { text, useLocale } from './support/text.ts';
import { labelIsWhole } from './support/ui.ts';

let singlesScanId: string;

test.beforeAll(async ({ request }) => {
  singlesScanId = (await scanFolder(request, SINGLES_DIRECTORY)).id;
});

async function selectOneFile(page: Page) {
  await openLibrary(page, SINGLES_DIRECTORY);
  await rowCheckbox(page, SINGLES[0].file).check();
  await expect(selectionBar(page)).toBeVisible();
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

const ACTIONS = ['selection.editTags', 'selection.matchRelease', 'selection.tagFromSources', 'musicArchive.title', 'selection.copyPaths'];

async function expectDockedAtBottom(page: Page) {
  await expect(selectionBar(page)).toBeInViewport({ ratio: 1 });
  await expect.poll(async () => selectionBar(page).evaluate((bar) => {
    const gap = window.innerHeight - bar.getBoundingClientRect().bottom;
    return gap >= 0 && gap <= 32;
  }), { message: 'selection bar ends within 32px of the viewport bottom' }).toBe(true);
}

test.describe('desktop selection dock', () => {
  test.use({ viewport: { width: 1440, height: 1000 }, reducedMotion: 'reduce' });

  test('docks at the bottom when filtering two selected files down to one visible row', async ({ page }) => {
    await openLibrary(page, SINGLES_DIRECTORY);
    const [first, second] = SINGLES;
    await rowCheckbox(page, first.file).check();
    await rowCheckbox(page, second.file).check();

    await page.getByRole('searchbox', { name: text('libraryFiles.search'), exact: true }).fill(first.file);
    const rows = fileBrowser(page).getByRole('listitem');
    await expect(rows).toHaveCount(1);
    await expect(rowCheckbox(page, first.file)).toBeChecked();
    const bar = selectionBar(page);
    await expect(bar.getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
    await expect(bar.getByRole('button', { name: text('selection.hidden', { count: 1 }), exact: true })).toBeVisible();
    await expectDockedAtBottom(page);
    const clear = fileBrowser(page).getByRole('button', { name: text('selection.clear') });
    await expect(clear).toBeInViewport({ ratio: 1 });
    await clear.click();
    await expect(selectionBar(page)).toBeHidden();
  });

  test('docks below the results of a short job', async ({ page }) => {
    await openJob(page, singlesScanId);
    await showAllResults(page);
    await rowCheckbox(page, SINGLES[0].file).check();
    await expect(selectionBar(page).getByText(text('actions.scope', { count: 1 }), { exact: true })).toBeInViewport({ ratio: 1 });
    await expectDockedAtBottom(page);
  });

  test('stays sticky while scrolling and leaves the final file selectable', async ({ page, request }) => {
    const folder = mkdtempSync(musicPath('Selection Dock '));
    const directory = basename(folder);
    const fileName = (index: number) => `track-${String(index).padStart(3, '0')}.wav`;
    // The library fetches 100 rows at a time.
    const fileCount = 125;
    const audio = wavFile();
    for (let index = 0; index < fileCount; index += 1) {
      writeFileSync(join(folder, fileName(index)), audio);
    }
    await scanFolder(request, directory);
    await openLibrary(page, directory);
    await rowCheckbox(page, fileName(0)).check();
    await expectDockedAtBottom(page);

    await page.evaluate(() => window.scrollBy(0, window.innerHeight));
    await expect(fileBrowser(page).getByRole('button', { name: text('selection.clear') })).toBeInViewport({ ratio: 1 });
    await expectDockedAtBottom(page);

    const last = rowCheckbox(page, fileName(fileCount - 1));
    await expect(async () => {
      await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
      await expect(last).toBeInViewport({ timeout: 500 });
    }).toPass({ timeout: 15_000 });
    await last.check();
    await expect(last).toBeChecked();
    await expect(selectionBar(page).getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
    await expectDockedAtBottom(page);
  });
});

test('names every action in the selection bar without hovering', async ({ page }) => {
  await selectOneFile(page);
  await expectWholeLabels(page);
  for (const key of ACTIONS) {
    await expectActionReachable(page, text(key));
  }
  const archive = selectionBar(page).getByRole('button', { name: text('musicArchive.title'), exact: true });
  if (await archive.isVisible()) {
    await archive.focus();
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
    await expect(selectionBar(page).getByText(text('actions.scope', { count: 1 }), { exact: true })).toBeInViewport({ ratio: 1 });
    await expectWholeLabels(page);
    await expect(fileBrowser(page).getByRole('button', { name: text('selection.clear') })).toBeInViewport({ ratio: 1 });
    for (const key of ACTIONS) {
      await expectActionReachable(page, text(key));
    }
  });
});
