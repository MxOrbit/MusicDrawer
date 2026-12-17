import { test } from './support/test.ts';
import { mkdirSync } from 'node:fs';
import { expect } from '@playwright/test';
import { openLibrary, openRunPanel, submitAction } from './support/console.ts';
import { musicPath, waitForCompletion } from './support/jobs.ts';
import { text } from './support/text.ts';
import { archiveRule, chooseArchiveDestination } from './support/ui.ts';

test('loads an archive copy, saves a new target and runs it independently of the original', async ({ page, request }) => {
  const directory = 'Rule source';
  const destination = 'Temporary destination';
  for (const folder of [directory, destination]) mkdirSync(musicPath(folder));
  const name = 'Collection';
  const created = await request.post('/api/rules', {
    data: { name, config: { kind: 'archive_music', archive_music: { albums: { destination: '', lookup_release_date: false } } } },
  });
  expect(created.status()).toBe(201);
  const original = await created.json();
  await openLibrary(page, directory);
  const panel = await openRunPanel(page, 'archive_music');
  const select = panel.getByLabel(text('rules.load'), { exact: true });
  await select.click();
  await page.getByRole('option', { name, exact: true }).click();
  await expect(panel.getByText(text('rules.copied', { name, version: 1 }))).toBeVisible();
  await chooseArchiveDestination(archiveRule(panel, 'albums'), page, destination);
  const jobPosts: string[] = [];
  page.on('request', (request) => {
    if (request.method() === 'POST' && new URL(request.url()).pathname === '/api/jobs') jobPosts.push(request.url());
  });
  await panel.getByRole('button', { name: text('rules.saveAs') }).click();
  const dialog = page.getByRole('dialog', { name: text('rules.saveAs') });
  const input = dialog.getByRole('textbox', { name: text('rules.name') });
  await input.fill('Test copy');
  const saved = page.waitForResponse((response) => response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/rules');
  await input.press('Enter');
  const copy = await (await saved).json();
  await expect(dialog).toBeHidden();
  expect(jobPosts).toHaveLength(0);
  expect(copy.config.archive_music.albums.destination).toBe(destination);
  expect(await (await request.get(`/api/rules/${original.id}`)).json()).toEqual(original);
  expect((await request.delete(`/api/rules/${original.id}?version=1`)).status()).toBe(204);
  const response = page.waitForResponse((res) => res.request().method() === 'POST' && new URL(res.url()).pathname === '/api/jobs');
  await submitAction(panel, 'archive_music');
  const job = await (await response).json();
  expect(job.directory).toBe(directory);
  expect(job.archive_music.albums.destination).toBe(destination);
  await waitForCompletion(request, job.id);
  expect(jobPosts).toHaveLength(1);
});

test('keeps cleanup authorization explicit when copying and resetting a rule', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.goto('/automation');
  await page.getByRole('tab', { name: text('rules.title') }).click();
  await page.getByRole('button', { name: text('rules.create') }).click();
  const dialog = page.getByRole('dialog', { name: text('rules.create') });
  const name = 'Empty folders';
  await dialog.getByRole('textbox', { name: text('rules.name') }).fill(name);
  await dialog.getByRole('combobox', { name: text('rules.kind') }).selectOption('cleanup_scan');
  const auto = text('cleanup.autoCleanCategory', { category: text('cleanup.category.empty_directory') });
  await dialog.getByRole('switch', { name: auto }).check();
  await expect(dialog.getByText(text('cleanup.irreversible'))).toBeVisible();
  await dialog.getByRole('button', { name: text('rules.save') }).click();
  await expect(page.getByText(text('rules.saved'))).toBeVisible();
  await openLibrary(page);
  const panel = await openRunPanel(page, 'cleanup_scan');
  await expect(panel.getByRole('switch', { name: auto })).not.toBeChecked();
  const select = panel.getByLabel(text('rules.load'), { exact: true });
  await select.fill(name);
  await select.press('ArrowDown');
  await select.press('Enter');
  await expect(panel.getByRole('switch', { name: auto })).toBeChecked();
  await expect(panel.getByRole('button', { name: text('cleanup.scanAndClean') })).toBeVisible();
  await panel.getByRole('button', { name: text('rules.reset') }).click();
  await expect(panel.getByRole('switch', { name: auto })).not.toBeChecked();
  await expect(panel.getByRole('button', { name: text('newJob.submit.cleanup_scan') })).toBeVisible();
});
