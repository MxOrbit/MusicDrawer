import { existsSync, mkdirSync } from 'node:fs';
import { join } from 'node:path';
import { expect, type APIRequestContext, type Locator, type Page } from '@playwright/test';
import { makeJob, makeQueueNode } from '../src/test/fakeApi.ts';
import { createFormatters } from '../src/i18n/format.ts';
import { SINGLES, SINGLES_DIRECTORY } from './support/fixture.ts';
import { fileBrowser, inspector, openJob, openLibrary, openRunPanel, queueSection, rowCheckbox } from './support/console.ts';
import { musicPath, scanFolder } from './support/jobs.ts';
import { test } from './support/test.ts';
import { text, useLocale } from './support/text.ts';

const AUDIO_FILE = SINGLES[0].file;
const TREE_ROOT = 'ZZ-MotionTree';
const TREE_FOLDER_COUNT = 4695;

function treeFolder(index: number): string {
  return `f${String(index).padStart(4, '0')}`;
}

const TREE_FIRST = `${TREE_ROOT}/${treeFolder(0)}`;
const TREE_LAST = `${TREE_ROOT}/${treeFolder(TREE_FOLDER_COUNT - 1)}`;

interface DrawerSample {
  x: number;
  opacity: number;
}

function ensureLongTree(): void {
  const root = musicPath(TREE_ROOT);
  if (existsSync(join(root, treeFolder(TREE_FOLDER_COUNT - 1)))) return;
  mkdirSync(root, { recursive: true });
  for (let index = 0; index < TREE_FOLDER_COUNT; index += 1) {
    mkdirSync(join(root, treeFolder(index)), { recursive: true });
  }
}

async function nextPaint(page: Page): Promise<void> {
  await page.evaluate(() => new Promise<void>((resolve) => {
    requestAnimationFrame(() => resolve());
  }));
}

async function mainWidth(page: Page): Promise<number> {
  return page.locator('#main').evaluate((main) => main.getBoundingClientRect().width);
}

async function mainWidthAfterClose(
  page: Page,
  event: 'click' | 'keydown',
  trigger: () => Promise<void>,
): Promise<number> {
  await page.evaluate((type) => {
    const store = window as typeof window & { __motionMainWidth?: Promise<number> };
    store.__motionMainWidth = new Promise<number>((resolve, reject) => {
      const onEvent = (input: Event) => {
        if (type === 'keydown' && (input as KeyboardEvent).key !== 'Escape') return;
        document.removeEventListener(type, onEvent);
        requestAnimationFrame(() => {
          const main = document.querySelector<HTMLElement>('#main');
          if (main === null) {
            reject(new Error('Expected #main.'));
            return;
          }
          resolve(main.getBoundingClientRect().width);
        });
      };
      document.addEventListener(type, onEvent);
    });
  }, event);
  await trigger();
  return page.evaluate(async () => {
    const store = window as typeof window & { __motionMainWidth?: Promise<number> };
    const pending = store.__motionMainWidth;
    if (pending === undefined) throw new Error('Expected an armed #main width measurement.');
    try {
      return await pending;
    } finally {
      delete store.__motionMainWidth;
    }
  });
}

async function sampleDrawerFrames(page: Page, trigger: () => Promise<void>, frameCount = 18): Promise<DrawerSample[]> {
  await page.evaluate((count) => {
    const sidebar = document.querySelector<HTMLElement>('#shell-sidebar');
    const scrim = sidebar?.nextElementSibling as HTMLElement | null;
    if (sidebar === null || scrim === null) throw new Error('Expected the drawer and its scrim.');
    const store = window as unknown as {
      __motionDrawerFrames: Array<{ x: number; opacity: number }>;
      __motionDrawerFrameCount: number;
    };
    store.__motionDrawerFrames = [];
    store.__motionDrawerFrameCount = count;
    let frames = 0;
    const tick = () => {
      store.__motionDrawerFrames.push({
        x: sidebar.getBoundingClientRect().x,
        opacity: Number.parseFloat(getComputedStyle(scrim).opacity),
      });
      frames += 1;
      if (frames < store.__motionDrawerFrameCount) requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  }, frameCount);
  await trigger();
  await page.waitForFunction((count) => {
    const store = window as unknown as { __motionDrawerFrames?: unknown[] };
    return (store.__motionDrawerFrames?.length ?? 0) >= count;
  }, frameCount, { timeout: 3_000 });
  return page.evaluate(() => {
    const store = window as unknown as { __motionDrawerFrames?: Array<{ x: number; opacity: number }> };
    return store.__motionDrawerFrames ?? [];
  });
}

function hasIntermediateDrawerFrame(samples: readonly DrawerSample[], closedX: number): boolean {
  return samples.some(({ x, opacity }) => (x > closedX + 1 && x < -1) || (opacity > 0.01 && opacity < 0.99));
}

async function activeInside(target: Locator): Promise<boolean> {
  return target.evaluate((element) => element.contains(document.activeElement));
}

async function progressFillRatio(progress: Locator): Promise<number> {
  return progress.evaluate((element) => {
    const track = element.getBoundingClientRect();
    const fill = element.firstElementChild;
    if (!(fill instanceof HTMLElement) || track.width <= 0) return -1;
    return fill.getBoundingClientRect().width / track.width;
  });
}

async function readAudio(page: Page) {
  return page.locator('audio').evaluate((element) => {
    const audio = element as HTMLAudioElement;
    return {
      currentTime: audio.currentTime,
      duration: Number.isFinite(audio.duration) ? audio.duration : 0,
      paused: audio.paused,
      readyState: audio.readyState,
    };
  });
}

async function openNavigation(page: Page): Promise<{ menu: Locator; sidebar: Locator }> {
  const menu = page.locator('#shell-menu');
  const sidebar = page.locator('#shell-sidebar');
  await expect(menu).toHaveAccessibleName(text('shell.menu'));
  await expect(menu).toHaveAttribute('aria-expanded', 'false');
  await menu.click();
  await expect(menu).toHaveAttribute('aria-expanded', 'true');
  return { menu, sidebar };
}

async function openTagPanelFromFolderMenu(page: Page, folderName: string): Promise<Locator> {
  const sidebar = page.locator('#shell-sidebar');
  const folderMenu = sidebar.getByRole('button', {
    name: text('folders.menu', { name: folderName }),
    exact: true,
  });
  await expect(folderMenu).toBeVisible();
  await folderMenu.hover();
  await folderMenu.click();
  await page.getByRole('menuitem', { name: text('folders.runJob'), exact: true }).click();
  const panel = inspector(page);
  await expect(panel.getByRole('heading', { name: text('actionTitle.tag'), exact: true })).toBeVisible();
  return panel;
}

async function verifyProgressAndAudio(page: Page, request: APIRequestContext, locale: string): Promise<void> {
  await scanFolder(request, SINGLES_DIRECTORY);
  const number = new Intl.NumberFormat(locale);
  let snapshot = makeJob({
    id: 'motion-progress',
    kind: 'tag',
    state: 'running',
    directory: SINGLES_DIRECTORY,
    stages: [
      { phase: 'enumerating', state: 'active', completed: 6_682, total: null, elapsed_ms: 1_000, units_per_second: null },
      { phase: 'executing', state: 'active', completed: 67_890, total: 90_000, elapsed_ms: 42_000, units_per_second: null },
      { phase: 'finalizing', state: 'active', completed: 0, total: 10, elapsed_ms: 0, units_per_second: null },
    ],
  });
  let queueResponses = 0;

  await page.route(/\/api\/jobs\?/, (route) => route.fulfill({ json: [snapshot] }));
  await page.route('**/api/queue', (route) => {
    queueResponses += 1;
    return route.fulfill({ json: [makeQueueNode(snapshot)] });
  });
  await page.route('**/api/listeners', (route) => route.fulfill({ json: [] }));
  await openLibrary(page, SINGLES_DIRECTORY);

  const queue = queueSection(page);
  const progress = (phase: string) => queue.getByRole('progressbar', {
    name: text(`runProgress.phase.${phase}`),
    exact: true,
  });
  const enumerating = progress('enumerating');
  const executing = progress('executing');
  const finalizing = progress('finalizing');
  await expect(enumerating).toBeVisible();
  await expect(executing).toBeVisible();
  await expect(finalizing).toBeVisible();

  expect(await enumerating.getAttribute('aria-valuenow')).toBeNull();
  expect(await enumerating.getAttribute('aria-valuemax')).toBeNull();
  await expect(enumerating.locator('xpath=..')).toContainText(
    text('runProgress.confirmed', { quantity: number.format(6_682) }),
  );
  await expect(executing).toHaveAttribute('aria-valuenow', '67890');
  await expect(executing).toHaveAttribute('aria-valuemax', '90000');
  await expect(finalizing).toHaveAttribute('aria-valuenow', '0');
  await expect(finalizing).toHaveAttribute('aria-valuemax', '10');
  await expect.poll(async () => Math.abs(await progressFillRatio(executing) - 67_890 / 90_000)).toBeLessThan(0.04);

  await enumerating.evaluate((element) => element.setAttribute('data-motion-probe', 'enumerating'));
  await executing.evaluate((element) => element.setAttribute('data-motion-probe', 'executing'));
  await finalizing.evaluate((element) => element.setAttribute('data-motion-probe', 'finalizing'));

  snapshot = {
    ...snapshot,
    revision: snapshot.revision + 1,
    stages: [
      { phase: 'executing', state: 'active', completed: 12_000, total: 90_050, elapsed_ms: 48_000, units_per_second: null },
      { phase: 'finalizing', state: 'active', completed: 0, total: 10, elapsed_ms: 0, units_per_second: null },
      { phase: 'enumerating', state: 'active', completed: 1_234_567, total: null, elapsed_ms: 1_500, units_per_second: null },
    ],
  };
  const responsesBeforeUpdate = queueResponses;
  await expect.poll(() => queueResponses, { timeout: 10_000 }).toBeGreaterThan(responsesBeforeUpdate);

  await expect(enumerating).toHaveAttribute('data-motion-probe', 'enumerating');
  await expect(executing).toHaveAttribute('data-motion-probe', 'executing');
  await expect(finalizing).toHaveAttribute('data-motion-probe', 'finalizing');
  await expect(executing).toHaveAttribute('aria-valuenow', '12000');
  await expect(executing).toHaveAttribute('aria-valuemax', '90050');
  await expect(executing).toHaveAttribute(
    'aria-valuetext',
    `${text('runProgress.confirmed', { quantity: `${number.format(12_000)} / ${number.format(90_050)}` })} · ${text('jobStatus.running')}`,
  );
  await expect(enumerating).toHaveAttribute(
    'aria-valuetext',
    `${text('runProgress.confirmed', { quantity: number.format(1_234_567) })} · ${text('jobStatus.running')}`,
  );
  expect(await enumerating.getAttribute('aria-valuenow')).toBeNull();
  await expect(finalizing).toHaveAttribute('aria-valuenow', '0');
  await expect.poll(async () => Math.abs(await progressFillRatio(executing) - 12_000 / 90_050)).toBeLessThan(0.03);
  await expect.poll(() => progressFillRatio(finalizing)).toBeLessThan(0.02);

  const row = fileBrowser(page).getByRole('button', {
    name: text('viewer.open', { name: AUDIO_FILE }),
    exact: true,
  });
  await expect(row).toBeVisible();
  await row.click();

  const panel = inspector(page);
  await expect(panel.getByRole('heading', { name: SINGLES[0].title, exact: true })).toBeVisible();
  const play = panel.getByRole('button', { name: text('player.play', { name: AUDIO_FILE }), exact: true });
  await expect(play).toBeVisible();
  const audioResponse = page.waitForResponse((response) => new URL(response.url()).pathname === '/api/viewer/audio');
  await play.click();
  expect((await audioResponse).ok()).toBe(true);
  await expect.poll(async () => {
    const state = await readAudio(page);
    return state.duration > 2.5 && state.currentTime > 0.15 && !state.paused && state.readyState >= 2;
  }, { timeout: 10_000 }).toBe(true);

  const seek = panel.getByRole('slider', { name: text('player.seek'), exact: true });
  await expect(seek).toBeEnabled();
  await seek.focus();
  await page.keyboard.press('Home');
  await expect.poll(async () => (await readAudio(page)).currentTime).toBeLessThan(0.75);
  await page.keyboard.press('ArrowRight');
  await expect.poll(async () => (await readAudio(page)).currentTime).toBeGreaterThan(0.6);
  await page.keyboard.press('ArrowRight');
  await expect.poll(async () => (await readAudio(page)).currentTime).toBeGreaterThan(1.5);

  await panel.getByRole('button', { name: text('player.pause', { name: AUDIO_FILE }), exact: true }).click();
  const audio = await readAudio(page);
  expect(audio.paused).toBe(true);
  expect(audio.currentTime).toBeGreaterThan(1.5);
  expect(audio.currentTime).toBeLessThan(2.8);
  const shownPosition = Number(await seek.getAttribute('aria-valuenow'));
  expect(Number.isFinite(shownPosition)).toBe(true);
  expect(Math.abs(shownPosition - audio.currentTime)).toBeLessThan(1.1);
  const format = createFormatters(locale);
  const expectedTime = `${format.duration(audio.currentTime * 1_000)} / ${format.duration(audio.duration * 1_000)}`;
  await expect(panel.getByText(expectedTime, { exact: true })).toBeVisible();

  await seek.press('Home');
  const track = panel.locator('.mantine-Slider-track');
  await track.evaluate((element) => {
    const box = element.getBoundingClientRect();
    const dispatch = (target: EventTarget, type: string, fraction: number, buttons: number) => {
      target.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, buttons,
        clientX: box.left + box.width * fraction, clientY: box.top + box.height / 2 }));
    };
    dispatch(element, 'mousedown', 0.2, 1);
    dispatch(document, 'mousemove', 0.72, 1);
    dispatch(document, 'mouseup', 0.72, 0);
  });
  await expect.poll(async () => (await readAudio(page)).currentTime).toBe(2);
  await expect(seek).toHaveAttribute('aria-valuenow', '2');

  await track.evaluate(async (element) => {
    const box = element.getBoundingClientRect();
    const touch = new Touch({ identifier: 1, target: element, clientX: box.left + box.width * 0.33,
      clientY: box.top + box.height / 2 });
    const dispatch = (type: string, active: boolean) => element.dispatchEvent(new TouchEvent(type, {
      bubbles: true, cancelable: true, changedTouches: [touch], touches: active ? [touch] : [],
    }));
    dispatch('touchstart', true);
    dispatch('touchmove', true);
    dispatch('touchcancel', false);
    await new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve())));
  });
  expect((await readAudio(page)).currentTime).toBe(2);
  await expect(seek).toHaveAttribute('aria-valuenow', '2');
}

async function verifyLongTree(page: Page): Promise<void> {
  ensureLongTree();
  await openLibrary(page, TREE_FIRST);
  const tree = page.locator('#shell-sidebar').getByRole('tree', {
    name: text('folders.label'),
    exact: true,
  });
  const first = tree.getByRole('link', { name: treeFolder(0), exact: true });
  const last = tree.getByRole('link', { name: treeFolder(TREE_FOLDER_COUNT - 1), exact: true });
  await expect(first).toBeVisible();
  await expect(first).toHaveAttribute('aria-current', 'page');
  expect(await tree.getByRole('treeitem').count()).toBeLessThan(TREE_FOLDER_COUNT);

  await first.focus();
  await page.keyboard.press('End');
  await expect(last).toBeFocused();
  await expect(first).toHaveCount(0);
  expect(await tree.getByRole('treeitem').count()).toBeLessThan(TREE_FOLDER_COUNT);

  await page.keyboard.press('Enter');
  await expect.poll(() => new URL(page.url()).searchParams.get('dir')).toBe(TREE_LAST);
  await expect(last).toHaveAttribute('aria-current', 'page');
  await expect(last).toBeVisible();
}

test.describe('Chinese dark at 390px', () => {
  test.use({
    locale: 'zh-CN',
    colorScheme: 'dark',
    viewport: { width: 390, height: 844 },
    reducedMotion: 'no-preference',
  });
  test.beforeEach(() => useLocale('zh-CN'));
  test.afterEach(() => useLocale('en'));

  test('opens and closes the drawer and tagging sheet quickly while keeping focus, keys and clicks usable', async ({ page }) => {
    await openLibrary(page);
    await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN');
    await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'dark');

    const { menu, sidebar } = await openNavigation(page);
    await expect(menu).toHaveAccessibleName(text('shell.menu'));
    const brand = sidebar.getByRole('link', { name: text('app.name'), exact: true });
    await expect(brand).toBeFocused();
    await page.keyboard.press('Tab');
    expect(await activeInside(sidebar)).toBe(true);
    await page.keyboard.press('Shift+Tab');
    await expect(brand).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(menu).toHaveAttribute('aria-expanded', 'false');
    await expect(menu).toHaveAccessibleName(text('shell.menu'));
    await expect(menu).toBeFocused();
    await expect(sidebar).toHaveJSProperty('inert', true);

    const run = page.getByRole('button', { name: text('library.run'), exact: true });
    const runBox = await run.boundingBox();
    expect(runBox).not.toBeNull();

    await menu.click();
    await expect(menu).toHaveAttribute('aria-expanded', 'true');
    const panel = await openTagPanelFromFolderMenu(page, 'Inbox');
    await expect(menu).toHaveAttribute('aria-expanded', 'false');
    await expect(sidebar).toHaveJSProperty('inert', true);
    const title = panel.getByRole('heading', { name: text('actionTitle.tag'), exact: true });
    await expect(title).toBeFocused();
    await expect.poll(async () => {
      const box = await panel.boundingBox();
      return box === null ? Number.POSITIVE_INFINITY : Math.abs(box.y + box.height - 844);
    }).toBeLessThan(1.5);
    const panelBox = await panel.boundingBox();
    expect(panelBox?.width).toBeGreaterThanOrEqual(389);
    expect(panelBox?.y).toBeGreaterThan(0);

    const selectAll = panel.getByRole('checkbox', { name: text('tagging.selectAllFields'), exact: true });
    await expect(selectAll).toBeChecked();
    const missingField = panel.getByText(text('tagging.selectField'), { exact: true });
    await selectAll.uncheck();
    await expect(missingField).toBeVisible();
    await selectAll.check();
    await expect(missingField).toBeHidden();
    await selectAll.uncheck();
    await expect(missingField).toBeVisible();

    const overwrite = panel.getByRole('checkbox', { name: text('tagging.overwrite') });
    await overwrite.focus();
    await page.keyboard.press('Tab');
    expect(await activeInside(panel)).toBe(true);
    await page.keyboard.press('Shift+Tab');
    expect(await activeInside(panel)).toBe(true);

    await page.keyboard.press('Escape');
    await expect(menu).toBeFocused();
    await nextPaint(page);
    await page.mouse.click(runBox!.x + runBox!.width / 2, runBox!.y + runBox!.height / 2);
    await page.getByRole('menuitem', { name: text('jobKind.tag'), exact: true }).click();
    await expect(title).toBeVisible();
    expect(await page.getByRole('complementary', {
      name: text('inspector.label'),
      exact: true,
      includeHidden: true,
    }).count()).toBe(1);

    await page.keyboard.press('Escape');
    await expect(run).toBeFocused();
    await menu.click();
    await expect(menu).toHaveAttribute('aria-expanded', 'true');
  });

  test('follows system reduced-motion changes at runtime for the drawer and inspector', async ({ page }) => {
    await openLibrary(page);
    expect(await page.evaluate(() => matchMedia('(prefers-reduced-motion: reduce)').matches)).toBe(false);

    const menu = page.locator('#shell-menu');
    const sidebar = page.locator('#shell-sidebar');
    await expect(menu).toHaveAccessibleName(text('shell.menu'));
    await expect(sidebar).toHaveJSProperty('inert', true);
    const closedX = (await sidebar.boundingBox())?.x ?? -240;
    const normalFrames = await sampleDrawerFrames(page, () => menu.click());
    expect(hasIntermediateDrawerFrame(normalFrames, closedX)).toBe(true);
    expect(Math.abs(normalFrames.at(-1)!.x)).toBeLessThan(1);
    expect(normalFrames.at(-1)!.opacity).toBeGreaterThan(0.99);
    await expect(menu).toHaveAttribute('aria-expanded', 'true');

    await page.keyboard.press('Escape');
    await page.emulateMedia({ reducedMotion: 'reduce' });
    await expect.poll(() => page.evaluate(() => matchMedia('(prefers-reduced-motion: reduce)').matches)).toBe(true);
    await nextPaint(page);
    await nextPaint(page);

    await expect(menu).toBeFocused();
    expect((await sidebar.boundingBox())?.x).toBeCloseTo(closedX, 0);
    const reducedFrames = await sampleDrawerFrames(page, () => page.keyboard.press('Enter'));
    await expect(menu).toHaveAttribute('aria-expanded', 'true');
    expect(hasIntermediateDrawerFrame(reducedFrames, closedX)).toBe(false);
    expect(Math.abs(reducedFrames.at(-1)!.x)).toBeLessThan(1);
    expect(reducedFrames.at(-1)!.opacity).toBeGreaterThan(0.99);

    const panel = await openTagPanelFromFolderMenu(page, 'Inbox');
    await expect(panel.getByRole('heading', { name: text('actionTitle.tag'), exact: true })).toBeFocused();
    await nextPaint(page);
    const panelState = await panel.evaluate((element) => {
      const rect = element.getBoundingClientRect();
      return { opacity: Number.parseFloat(getComputedStyle(element).opacity), bottom: rect.y + rect.height };
    });
    expect(panelState.opacity).toBeGreaterThan(0.99);
    expect(Math.abs(panelState.bottom - 844)).toBeLessThan(1.5);

    const selectAll = panel.getByRole('checkbox', { name: text('tagging.selectAllFields'), exact: true });
    await selectAll.uncheck();
    const missingField = panel.getByText(text('tagging.selectField'), { exact: true });
    await expect(missingField).toBeVisible();
    await nextPaint(page);
    const disclosure = await missingField.locator('xpath=..').evaluate((element) => ({
      height: element.getBoundingClientRect().height,
      opacity: Number.parseFloat(getComputedStyle(element).opacity),
    }));
    expect(disclosure.height).toBeGreaterThan(10);
    expect(disclosure.opacity).toBeGreaterThan(0.99);

    await page.keyboard.press('Escape');
    await expect(menu).toBeFocused();
    await page.emulateMedia({ reducedMotion: 'no-preference' });
    await expect.poll(() => page.evaluate(() => matchMedia('(prefers-reduced-motion: reduce)').matches)).toBe(false);
    await nextPaint(page);
    await nextPaint(page);

    const restoredFrames = await sampleDrawerFrames(page, () => page.keyboard.press('Enter'));
    await expect(menu).toHaveAttribute('aria-expanded', 'true');
    expect(hasIntermediateDrawerFrame(restoredFrames, closedX)).toBe(true);
  });
});

test.describe('German light at 1024px', () => {
  test.use({
    locale: 'de',
    colorScheme: 'light',
    viewport: { width: 1024, height: 800 },
    reducedMotion: 'no-preference',
  });
  test.beforeEach(() => useLocale('de'));
  test.afterEach(() => useLocale('en'));

  test('keeps localized progress accurate and seeks real audio', async ({ page, request }) => {
    await verifyProgressAndAudio(page, request, 'de');
  });

  test('closes the overlay inspector early without blocking list clicks or Tab, and reopens once', async ({ page, request }) => {
    await scanFolder(request, SINGLES_DIRECTORY);
    await openLibrary(page, SINGLES_DIRECTORY);
    const checkbox = rowCheckbox(page, AUDIO_FILE);
    const run = page.getByRole('button', { name: text('library.run'), exact: true });
    await expect(checkbox).toBeVisible();
    const checkboxBox = await checkbox.boundingBox();
    const runBox = await run.boundingBox();
    expect(checkboxBox).not.toBeNull();
    expect(runBox).not.toBeNull();
    const checkboxPoint = { x: checkboxBox!.x + checkboxBox!.width / 2, y: checkboxBox!.y + checkboxBox!.height / 2 };
    const runPoint = { x: runBox!.x + runBox!.width / 2, y: runBox!.y + runBox!.height / 2 };
    const openFromRun = async () => {
      await page.mouse.click(runPoint.x, runPoint.y);
      await page.getByRole('menuitem', { name: text('jobKind.tag'), exact: true }).click();
      const panel = inspector(page);
      await expect(panel.getByRole('heading', { name: text('actionTitle.tag'), exact: true })).toBeVisible();
      return panel;
    };

    await openFromRun();
    await nextPaint(page);
    await page.keyboard.press('Escape');
    await nextPaint(page);
    const hitInsideMain = await page.evaluate(({ x, y }) => {
      const hit = document.elementFromPoint(x, y);
      return Boolean(hit && document.getElementById('main')?.contains(hit));
    }, checkboxPoint);
    expect(hitInsideMain).toBe(true);
    await page.mouse.click(checkboxPoint.x, checkboxPoint.y);
    await expect(checkbox).toBeChecked();
    await checkbox.focus();
    await expect(checkbox).toBeFocused();
    await page.keyboard.press('Tab');
    await page.keyboard.press('Shift+Tab');
    expect(await page.evaluate(() => {
      const active = document.activeElement;
      return active instanceof HTMLElement
        && active.closest('#main') !== null
        && active.closest('[inert]') === null;
    })).toBe(true);

    const panels = page.getByRole('complementary', {
      name: text('inspector.label'),
      exact: true,
      includeHidden: true,
    });
    await openFromRun();
    expect(await panels.count()).toBe(1);
    await page.keyboard.press('Escape');
    await nextPaint(page);
    await openFromRun();
    expect(await panels.count()).toBe(1);
  });

  test('keeps the long virtual folder tree usable', async ({ page }) => {
    await verifyLongTree(page);
  });

  test('closes the folder picker before the archive panel and restores both openers', async ({ page }) => {
    await openLibrary(page, 'Inbox');
    const panel = await openRunPanel(page, 'archive_music');
    const browse = panel.getByRole('button', { name: text('newJob.browse'), exact: true });
    const picker = page.getByRole('dialog', { name: text('directoryPicker.title'), exact: true });

    await browse.click();
    await expect(picker.getByRole('textbox', { name: text('directoryPicker.filter'), exact: true })).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(picker).toBeHidden();
    await expect(panel).toBeVisible();
    await expect(browse).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(panel).toBeHidden();
    await expect(page.getByRole('button', { name: text('library.run'), exact: true })).toBeFocused();
  });
});

test.describe('English light at 1440px', () => {
  test.use({
    locale: 'en',
    colorScheme: 'light',
    viewport: { width: 1440, height: 900 },
    reducedMotion: 'no-preference',
  });
  test.beforeEach(() => useLocale('en'));

  test('keeps localized progress accurate and seeks real audio', async ({ page, request }) => {
    await verifyProgressAndAudio(page, request, 'en');
  });

  test('restores the main column on the first frame after closing docked tag creation and job details', async ({ page, request }) => {
    await openLibrary(page);
    const closedWidth = await mainWidth(page);
    const run = page.getByRole('button', { name: text('library.run'), exact: true });
    const createPanel = await openRunPanel(page, 'tag');
    expect(await mainWidth(page)).toBeLessThan(closedWidth);
    expect(await mainWidthAfterClose(page, 'click', () => createPanel.getByRole('button', {
      name: text('inspector.closeLabel'),
      exact: true,
    }).click())).toBeCloseTo(closedWidth, 0);
    expect(await run.evaluate((element) => document.activeElement === element)).toBe(true);

    const scan = await scanFolder(request, SINGLES_DIRECTORY);
    await openJob(page, scan.id);
    const jobClosedWidth = await mainWidth(page);
    const details = page.getByRole('button', { name: text('inspector.details'), exact: true });
    await details.click();
    const detailsPanel = inspector(page);
    await expect(detailsPanel.getByRole('heading', { name: text('inspector.jobDetails'), exact: true })).toBeVisible();
    expect(await mainWidth(page)).toBeLessThan(jobClosedWidth);
    expect(await mainWidthAfterClose(page, 'keydown', () => page.keyboard.press('Escape'))).toBeCloseTo(jobClosedWidth, 0);
    expect(await details.evaluate((element) => document.activeElement === element)).toBe(true);

    await page.setViewportSize({ width: 1439, height: 900 });
    await details.click();
    await expect(detailsPanel).toBeVisible();
    await page.keyboard.press('Escape');
    await page.setViewportSize({ width: 1440, height: 900 });
    expect(await mainWidth(page)).toBeCloseTo(jobClosedWidth, 0);
  });
});
