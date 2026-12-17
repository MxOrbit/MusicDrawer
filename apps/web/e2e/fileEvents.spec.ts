import { mkdirSync, writeFileSync } from 'node:fs';
import { expect, test, type Locator, type Page } from '@playwright/test';
import type { ListenerBatch, Source } from '../src/api/types';
import { rowCheckbox } from './support/console.ts';
import { wavFile } from './support/fixture.ts';
import { allItems, musicPath } from './support/jobs.ts';
import { folderText, text } from './support/text.ts';

const button = (scope: Page | Locator, key: string) => scope.getByRole('button', { name: text(key), exact: true });
const dialog = (page: Page, key: string) => page.getByRole('dialog', { name: text(key), exact: true });
const triggerHeader = (editor: Locator, position: number) => editor.getByRole('button', {
  name: text('fileEvents.position', { position }), exact: true,
});

async function saveSource(editor: Locator, key: string, method: 'POST' | 'PUT', path: string) {
  const [response] = await Promise.all([
    editor.page().waitForResponse((entry) => entry.request().method() === method && new URL(entry.url()).pathname === path),
    button(editor, key).click(),
  ]);
  expect(response.ok(), await response.text()).toBe(true);
  await expect(editor).toBeHidden();
  return await response.json() as Source;
}

test('runs the first matching file trigger after quiet and opens its listener batch', async ({ page, request }) => {
  const directory = 'File event inbox';
  const album = `${directory}/Album`;
  const track = `${album}/Disc/Incoming.wav`;
  const marker = `${album}/download.done`;
  const planName = 'Scan completed downloads';
  mkdirSync(musicPath(`${album}/Disc`), { recursive: true });
  writeFileSync(musicPath(track), wavFile({ artist: 'Fixture Artist', title: 'Incoming' }));
  writeFileSync(musicPath(`${directory}/Outside.wav`), wavFile({ artist: 'Fixture Artist', title: 'Outside' }));

  await page.goto('/automation');
  await button(page, 'folderAutomation.addTitle').click();
  const addFolder = dialog(page, 'folderAutomation.addTitle');
  await button(addFolder, 'newJob.browse').click();
  const picker = dialog(page, 'directoryPicker.title');
  await picker.getByRole('button', { name: text('directoryPicker.openFolder', { name: directory }), exact: true }).click();
  await picker.getByRole('button', { name: text('directoryPicker.selectNamed', { name: directory }), exact: true }).click();
  const source = await saveSource(addFolder, 'folderAutomation.save', 'POST', '/api/sources');
  const sourcePath = `/api/sources/${source.id}`;
  const card = page.getByRole('list', { name: text('rules.directories'), exact: true }).getByRole('listitem').filter({
    has: page.getByRole('heading', { name: folderText(directory), exact: true }),
  });

  await button(card, 'plans.add').click();
  const editor = dialog(page, 'plans.add');
  await editor.getByRole('textbox', { name: text('plans.name'), exact: true }).fill(planName);
  const triggers = editor.getByRole('region', { name: text('fileEvents.title'), exact: true });
  const patterns = text('fileEvents.conditions.include');

  // Both triggers match the marker. Move the narrower trigger above the fallback.
  await button(triggers, 'fileEvents.add').click();
  await triggers.getByLabel(patterns, { exact: true }).fill('*.done');
  await triggers.getByRole('radio', { name: text('fileEvents.scope.source'), exact: true }).check();
  await triggerHeader(editor, 1).click();
  await button(triggers, 'fileEvents.add').click();
  await expect(triggerHeader(editor, 2)).toBeFocused();
  await triggers.getByLabel(patterns, { exact: true }).fill('*.done');
  await triggers.getByLabel(text('fileEvents.conditions.location'), { exact: true }).fill('Album/**');
  await triggers.getByRole('radio', { name: text('fileEvents.scope.tree'), exact: true }).check();
  await triggerHeader(editor, 2).click();
  const moveUp = triggers.getByRole('button', { name: text('fileEvents.moveUp', { position: 2 }), exact: true });
  await moveUp.focus();
  await page.keyboard.press('Enter');
  await expect(triggers.getByRole('button', { name: text('fileEvents.moveDown', { position: 1 }), exact: true })).toBeFocused();
  const saved = await saveSource(editor, 'plans.save', 'PUT', sourcePath);
  const plan = saved.config.plans![0]!;
  expect(plan.triggers).toMatchObject([{ files: { scope: 'tree' } }, { files: { scope: 'source' } }]);
  const winner = plan.triggers![0]!;

  await button(card, 'folderAutomation.editTitle').click();
  const settings = dialog(page, 'folderAutomation.editTitle');
  const delay = settings.getByLabel(text('fileEvents.quiet.seconds'), { exact: true });
  await expect(delay).toHaveValue('10');
  const seconds = 2;
  await delay.fill(String(seconds));
  await settings.getByLabel(text('folderAutomation.grace'), { exact: true }).fill('0');
  await settings.getByLabel(text('fileEvents.quiet.modeLabel'), { exact: true }).selectOption('folder');
  await saveSource(settings, 'folderAutomation.save', 'PUT', sourcePath);
  const ready = text('fileEvents.listener.sourceStatus', {
    source: text('fileEvents.title'), status: text('fileEvents.listener.ready'),
  });
  await expect(card.getByText(ready, { exact: true })).toBeVisible();

  const readBatches = async () => {
    const response = await request.get(`/api/listeners/${source.id}/batches`);
    await expect(response).toBeOK();
    return await response.json() as ListenerBatch[];
  };
  expect(await readBatches()).toEqual([]);
  writeFileSync(musicPath(marker), 'download complete\n');
  await expect.poll(async () => (await readBatches())[0]?.job).toMatchObject({ state: 'finished', result: 'succeeded' });

  await card.getByRole('link', { name: text('sources.listener.history'), exact: true }).click();
  await expect(page).toHaveURL(`/automation/listeners/${source.id}`);
  const list = page.getByRole('list', { name: text('listenerDetail.title'), exact: true });
  const row = list.locator(':scope > li');
  await expect(row).toHaveCount(1);
  await expect(row.getByText(text('jobStatus.finished'), { exact: true }).first()).toBeVisible();
  await expect(row.getByText(text('jobResult.succeeded'), { exact: true })).toBeVisible();
  await expect(row.getByText(marker, { exact: true })).toBeVisible();
  await expect(row.getByText(text('listenerDetail.trigger', { id: winner.id }), { exact: true })).toBeVisible();

  const batches = await readBatches();
  expect(batches).toMatchObject([{ job: { origin: {
    trigger: 'filesystem', trigger_id: winner.id,
    file_event: { path: marker, scope: 'tree', quiet: { seconds, mode: 'folder' } },
  } } }]);
  const { job } = batches[0]!;
  expect(job.created_at - job.origin!.file_event!.last_at).toBeGreaterThanOrEqual(seconds * 1_000);
  expect((await allItems(request, job.id)).map(({ path }) => path)).toEqual([track]);

  const run = row.locator(`a[href="/jobs/${job.id}"]`);
  await expect(run).toContainText(planName);
  await run.focus();
  await page.keyboard.press('Enter');
  await expect(page).toHaveURL(`/jobs/${job.id}`);
  await page.getByRole('button', { name: text('outcome.all', { count: 1, formatted: '1' }), exact: true }).click();
  await expect(rowCheckbox(page, 'Incoming.wav')).toBeVisible();
  await button(page, 'inspector.details').click();
  const grace = page.getByText(text('folderAutomation.grace'), { exact: true });
  await expect(grace.locator('+ dd')).toHaveText('0');
});
