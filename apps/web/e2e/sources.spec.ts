import { mkdirSync, writeFileSync } from 'node:fs';
import { expect, test, type APIRequestContext, type Locator, type Page } from '@playwright/test';
import type { AutomationPlan, Job, Schedule, Source, SourceView, WorkflowSummary } from '../src/api/types';
import { SOURCE_FIXTURE, wavFile } from './support/fixture.ts';
import { allItems, folderFileIds, musicPath, scanFolder, waitForCompletion } from './support/jobs.ts';
import { folderText, text, useLocale } from './support/text.ts';
import { openArchiveRule } from './support/ui.ts';

const button = (scope: Page | Locator, key: string) => scope.getByRole('button', { name: text(key), exact: true });
const dialog = (page: Page, key: string) => page.getByRole('dialog', { name: text(key), exact: true });
const folder = (page: Page, directory: string) => page.getByRole('list', { name: text('rules.directories'), exact: true })
  .getByRole('listitem').filter({ has: page.getByRole('heading', { name: folderText(directory), exact: true }) });
const stepLabel = (position: number, kind: string) => text('plans.stepPosition', { position, task: text(`jobKind.${kind}`) });
const step = (editor: Locator, position: number, kind: string) => editor.getByRole('listitem').filter({
  has: editor.page().getByRole('button', { name: stepLabel(position, kind), exact: true }),
});
const schedule = (editor: Locator, position: number) => editor.getByRole('listitem').filter({
  has: editor.page().getByText(text('plans.schedulePosition', { position }), { exact: true }),
});

async function getSource(request: APIRequestContext, directory: string): Promise<SourceView | undefined> {
  const response = await request.get('/api/sources');
  expect(response.ok()).toBe(true);
  return ((await response.json()) as SourceView[]).find((source) => source.config.directory === directory);
}

async function addFolder(page: Page, directory: string, ignore?: string): Promise<Source> {
  await button(page, 'folderAutomation.addTitle').click();
  const editor = dialog(page, 'folderAutomation.addTitle');
  await button(editor, 'newJob.browse').click();
  const picker = dialog(page, 'directoryPicker.title');
  await picker.getByRole('button', { name: text('directoryPicker.openFolder', { name: directory }), exact: true }).click();
  await picker.getByRole('button', { name: text('directoryPicker.selectNamed', { name: directory }), exact: true }).click();
  await expect(editor.getByText(folderText(directory), { exact: true })).toBeVisible();
  await editor.getByText(text('automationSetup.advanced'), { exact: true }).click();
  await editor.getByLabel(text('folderAutomation.grace'), { exact: true }).fill('0');
  if (ignore) await editor.getByLabel(text('folderAutomation.ignore'), { exact: true }).fill(ignore);
  const [response] = await Promise.all([
    page.waitForResponse((entry) => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/sources'),
    button(editor, 'folderAutomation.save').click(),
  ]);
  expect(response.status(), await response.text()).toBe(201);
  await expect(editor).toBeHidden();
  return await response.json() as Source;
}

async function addPlan(page: Page, directory: string, name: string): Promise<Locator> {
  await button(folder(page, directory), 'plans.add').click();
  const editor = dialog(page, 'plans.add');
  await editor.getByRole('textbox', { name: text('plans.name'), exact: true }).fill(name);
  return editor;
}

async function addStep(editor: Locator, kind: string) {
  await button(editor, 'plans.addStep').click();
  await editor.getByRole('menuitem', { name: text(`jobKind.${kind}`), exact: true }).click();
}

async function savePlan(page: Page, editor: Locator, sourceId: string, name: string): Promise<AutomationPlan> {
  const [response] = await Promise.all([
    page.waitForResponse((entry) => entry.request().method() === 'PUT' && new URL(entry.url()).pathname === `/api/sources/${sourceId}`),
    button(editor, 'plans.save').click(),
  ]);
  expect(response.ok(), await response.text()).toBe(true);
  await expect(editor).toBeHidden();
  const source = await response.json() as Source;
  const plan = source.config.plans?.find((plan) => plan.name === name);
  expect(plan).toBeDefined();
  return plan!;
}

async function expectNextRun(row: Locator, request: APIRequestContext, configuration: Schedule) {
  const preview = await request.post('/api/sources/preview', { data: configuration });
  expect(preview.ok(), await preview.text()).toBe(true);
  const { next_at: nextAt } = await preview.json() as { next_at: number };
  const expected = await row.evaluate((_row, { nextAt, timezone }) => {
    const clock = new Intl.DateTimeFormat(document.documentElement.lang, { dateStyle: 'medium', timeStyle: 'short', timeZone: timezone });
    return { time: clock.format(nextAt), timezone: clock.resolvedOptions().timeZone };
  }, { nextAt, timezone: configuration.timezone });
  await expect(row.getByText(text('schedules.next', expected), { exact: true })).toBeVisible();
  return nextAt;
}

async function runSchedule(page: Page, row: Locator, source: Source, plan: AutomationPlan, index: number): Promise<Job> {
  const trigger = plan.triggers![index]!;
  const [response] = await Promise.all([
    page.waitForResponse((entry) => entry.request().method() === 'POST'
      && new URL(entry.url()).pathname === `/api/sources/${source.id}/plans/${plan.id}/triggers/${trigger.id}/run`),
    button(row, 'sources.runNow').click(),
  ]);
  expect(response.status(), await response.text()).toBe(202);
  const job = await response.json() as Job;
  expect(job.origin).toMatchObject({ source_id: source.id, plan_id: plan.id, trigger_id: trigger.id, trigger: 'manual', schedule: trigger.schedule });
  await expect(page).toHaveURL(`/jobs/${job.id}`);
  return job;
}

test.use({ timezoneId: 'America/New_York' });

test('runs saved schedules and keeps the same steps and overrides after keyboard reordering', async ({ page, request }) => {
  const { directory, files } = SOURCE_FIXTURE;
  const excluded = `${directory}/Excluded`;
  const planName = 'Intake maintenance';
  mkdirSync(musicPath(excluded));
  writeFileSync(musicPath(`${excluded}/untouched.wav`), wavFile({ artist: 'Ignored artist', title: 'Ignored recording' }));
  await scanFolder(request, excluded);
  const excludedIds = await folderFileIds(request, excluded);
  expect(excludedIds).toHaveLength(1);

  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto('/automation');
  await expect(page.locator('html')).toHaveAttribute('lang', 'en');
  const source = await addFolder(page, directory, 'Excluded/**');
  expect(source.config.plans ?? []).toEqual([]);
  const create = await addPlan(page, directory, planName);
  await expect(create.getByText(text('plans.noTriggers'), { exact: true })).toBeVisible();
  await button(create, 'plans.addSchedule').click();
  const dailyRow = schedule(create, 1);
  const dailyZone = dailyRow.getByLabel(text('schedules.timezone'), { exact: true });
  await expect(dailyZone).toHaveValue('America/New_York');
  // Keep scheduled starts clear of the test window, regardless of the clock on the CI host.
  const dailyTime = new Intl.DateTimeFormat('en-GB', { timeZone: 'America/New_York', timeStyle: 'short' })
    .format(Date.now() + 2 * 60 * 60 * 1000);
  await dailyRow.getByLabel(text('schedules.time'), { exact: true }).fill(dailyTime);
  await button(create, 'plans.addSchedule').click();
  const weeklyRow = schedule(create, 2);
  await weeklyRow.getByLabel(text('schedules.frequency'), { exact: true }).selectOption('weekly');
  await weeklyRow.getByLabel(text('schedules.timezone'), { exact: true }).fill('Asia/Tokyo');
  const weeklyTime = new Intl.DateTimeFormat('en-GB', { timeZone: 'Asia/Tokyo', timeStyle: 'short' })
    .format(Date.now() + 3 * 60 * 60 * 1000);
  await weeklyRow.getByLabel(text('schedules.time'), { exact: true }).fill(weeklyTime);
  const first = await savePlan(page, create, source.id, planName);
  expect(first.steps.map(({ task }) => task)).toEqual([{ kind: 'scan' }]);
  expect(first.triggers?.map(({ schedule }) => schedule)).toEqual([
    { kind: 'daily', timezone: 'America/New_York', time: dailyTime },
    { kind: 'weekly', timezone: 'Asia/Tokyo', time: weeklyTime, weekdays: [1] },
  ]);

  const card = folder(page, directory);
  const editPlan = card.getByRole('link', { name: text('plans.edit'), exact: true });
  await editPlan.click();
  const edit = dialog(page, 'plans.edit');
  const nextDaily = await expectNextRun(schedule(edit, 1), request, first.triggers![0]!.schedule!);
  await expectNextRun(schedule(edit, 2), request, first.triggers![1]!.schedule!);
  const single = await runSchedule(page, schedule(edit, 1), source, first, 0);
  expect(single.kind).toBe('scan');
  await waitForCompletion(request, single.id);
  expect(await allItems(request, single.id)).toHaveLength(files);
  expect(await folderFileIds(request, excluded)).toEqual(excludedIds);

  await page.goto('/automation');
  const latest = card.getByRole('link', { name: text('plans.latest'), exact: true });
  await expect(card.getByText(text('jobStatus.finished'), { exact: true })).toBeVisible();
  await expect(card.getByText(text('jobResult.succeeded'), { exact: true })).toBeVisible();
  await latest.click();
  await expect(page).toHaveURL(`/jobs/${single.id}`);
  await page.goBack();
  await editPlan.click();
  expect(await expectNextRun(schedule(edit, 1), request, first.triggers![0]!.schedule!)).toBe(nextDaily);

  await addStep(edit, 'tag');
  await addStep(edit, 'tag');
  const secondStep = step(edit, 2, 'tag');
  const thirdStep = step(edit, 3, 'tag');
  await secondStep.getByText(text('tagging.matchModes.strict'), { exact: true }).click();
  await thirdStep.getByText(text('tagging.matchModes.relaxed'), { exact: true }).click();
  const override = (position: number) => schedule(edit, 2).getByLabel(text('plans.overrideLabel', { position, task: text('jobKind.tag') }), { exact: true });
  await override(3).selectOption('imported');
  const moveUp = thirdStep.getByRole('button', { name: text('plans.moveStepUp', { position: 3 }), exact: true });
  await moveUp.focus();
  await page.keyboard.press('Enter');
  await expect(secondStep.getByRole('radio', { name: text('tagging.matchModes.relaxed'), exact: true })).toBeChecked();
  await expect(thirdStep.getByRole('radio', { name: text('tagging.matchModes.strict'), exact: true })).toBeChecked();
  await expect(override(2)).toHaveValue('imported');
  const expanded = await savePlan(page, edit, source.id, planName);
  expect(expanded.steps.map(({ task }) => task)).toMatchObject([
    { kind: 'scan' },
    { kind: 'inline', config: { kind: 'tag', tagging: { match_mode: 'relaxed' } } },
    { kind: 'inline', config: { kind: 'tag', tagging: { match_mode: 'strict' } } },
  ]);
  expect(expanded.triggers?.map(({ id }) => id)).toEqual(first.triggers?.map(({ id }) => id));
  expect(expanded.triggers?.[1]?.overrides).toEqual([{ step_id: expanded.steps[1]!.id, mode: 'imported' }]);

  await editPlan.click();
  const run = await runSchedule(page, schedule(edit, 2), source, expanded, 1);
  expect(run.kind).toBe('workflow');
  await waitForCompletion(request, run.id);
  const summary = await request.get(`/api/jobs/${run.id}/workflow`);
  expect(summary.ok()).toBe(true);
  const { steps } = await summary.json() as WorkflowSummary;
  expect(steps).toMatchObject([
    { key: expanded.steps[0]!.id, job: { kind: 'scan', origin: { mode: 'whole_directory' } } },
    { key: expanded.steps[1]!.id, job: { kind: 'tag', origin: { mode: 'imported' }, tagging: { match_mode: 'relaxed' } } },
    { key: expanded.steps[2]!.id, job: { kind: 'tag', origin: { mode: 'incremental' }, tagging: { match_mode: 'strict' } } },
  ]);
  await page.goto('/automation');
  await latest.click();
  await expect(page).toHaveURL(`/jobs/${run.id}`);
  await expect(page.getByText(text('workflow.stepName', { ordinal: 2, kind: text('jobKind.tag') }), { exact: true }).first()).toBeVisible();

  await page.goBack();
  await editPlan.click();
  const firstTrigger = schedule(edit, 1);
  const secondTrigger = schedule(edit, 2);
  await secondTrigger.getByRole('switch', { name: text('plans.enableSchedule'), exact: true }).press('Space');
  await expect(secondTrigger.getByText(text('sources.status.trigger'), { exact: true })).toBeVisible();
  await expect(button(secondTrigger, 'sources.runNow')).toHaveCount(0);
  await expect(edit.getByText(text('sources.savedTriggerOnly'), { exact: true })).toBeVisible();
  await expect(button(firstTrigger, 'sources.runNow')).toHaveCount(0);
  const paused = await savePlan(page, edit, source.id, planName);
  expect(paused.triggers?.map(({ enabled }) => enabled)).toEqual([true, false]);
  await editPlan.click();
  await expect(button(firstTrigger, 'sources.runNow')).toBeVisible();
  await expect(secondTrigger.getByText(text('sources.status.trigger'), { exact: true })).toBeVisible();
  await button(edit, 'controls.cancel').click();
  await expect(edit).toBeHidden();
  await button(card, 'folderAutomation.removeTitle').click();
  const remove = dialog(page, 'folderAutomation.removeTitle');
  await button(remove, 'folderAutomation.removeTitle').click();
  await expect(remove).toBeHidden();
  await expect.poll(() => getSource(request, directory)).toBeUndefined();
});

test('follows shared rules across folders, including a paused plan, and copies current settings when detached', async ({ page, request }) => {
  const ruleName = 'T10 shared tagging';
  const locations = [
    { directory: 'T10 weekdays', name: 'Weekday tagging', enabled: true },
    { directory: 'T10 weekend', name: 'Weekend tagging', enabled: false },
  ];
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto('/automation?tab=rules');
  await button(page, 'rules.create').click();
  const ruleEditor = dialog(page, 'rules.create');
  await ruleEditor.getByRole('textbox', { name: text('rules.name'), exact: true }).fill(ruleName);
  const [created] = await Promise.all([
    page.waitForResponse((entry) => entry.request().method() === 'POST' && new URL(entry.url()).pathname === '/api/rules'),
    button(ruleEditor, 'rules.save').click(),
  ]);
  expect(created.status(), await created.text()).toBe(201);
  await expect(ruleEditor).toBeHidden();
  const { id: ruleId } = await created.json();

  for (const { directory, name, enabled } of locations) {
    mkdirSync(musicPath(directory));
    await page.goto('/automation');
    const source = await addFolder(page, directory);
    const editor = await addPlan(page, directory, name);
    await addStep(editor, 'tag');
    const tag = step(editor, 2, 'tag');
    await tag.getByLabel(text('plans.chooseRule'), { exact: true }).selectOption({ label: ruleName });
    await expect(tag.getByText(text('plans.ruleFollowing'), { exact: true })).toBeVisible();
    const planSwitch = editor.getByRole('switch', { name: text('plans.enabled') });
    if (!enabled) await planSwitch.press('Space');
    await expect(planSwitch).toBeChecked({ checked: enabled });
    await button(editor, 'plans.addSchedule').click();
    await schedule(editor, 1).getByLabel(text('schedules.frequency'), { exact: true }).selectOption('interval');
    const plan = await savePlan(page, editor, source.id, name);
    expect(plan).toMatchObject({ enabled, steps: [{ task: { kind: 'scan' } }, { task: { kind: 'rule', rule_id: ruleId, task_kind: 'tag' } }] });
  }

  await page.goto('/automation?tab=rules');
  const rule = page.getByRole('listitem').filter({ has: page.getByText(ruleName, { exact: true }) });
  await button(rule, 'rules.edit').click();
  const update = dialog(page, 'rules.edit');
  const refs = (editor: Locator) => editor.getByRole('region', { name: text('rules.references'), exact: true });
  await expect(refs(update).getByRole('link')).toHaveCount(2);
  await update.getByRole('checkbox', { name: text('tagging.overwrite'), exact: true }).check();
  await button(update, 'rules.save').click();
  await expect(update).toBeHidden();

  for (const [index, { directory, name }] of locations.entries()) {
    await button(rule, 'rules.delete').click();
    const remove = dialog(page, 'rules.delete');
    await expect(refs(remove).getByRole('link')).toHaveCount(locations.length - index);
    await expect(button(remove, 'rules.delete')).toBeDisabled();
    const reference = refs(remove).getByRole('link', { name: text('rules.referenceLink', { plan: name, step: stepLabel(2, 'tag') }), exact: true });
    await reference.click();
    const planEditor = dialog(page, 'plans.edit');
    await expect(planEditor.getByRole('textbox', { name: text('plans.name'), exact: true })).toHaveValue(name);
    const tag = step(planEditor, 2, 'tag');
    await expect(tag.getByRole('button', { name: stepLabel(2, 'tag'), exact: true })).toBeFocused();
    await button(tag, 'plans.convert').click();
    await expect(tag.getByRole('checkbox', { name: text('tagging.overwrite'), exact: true })).toBeChecked();
    const source = (await getSource(request, directory))!;
    const detached = await savePlan(page, planEditor, source.id, name);
    expect(detached.steps[1]?.task).toMatchObject({ kind: 'inline', config: { kind: 'tag', tagging: { overwrite: true } } });
    await page.goto('/automation?tab=rules');
  }
  await button(rule, 'rules.delete').click();
  const remove = dialog(page, 'rules.delete');
  await expect(refs(remove).getByText(text('rules.noReferences'), { exact: true })).toBeVisible();
  await button(remove, 'rules.delete').click();
  await expect(remove).toBeHidden();
  await expect(rule).toHaveCount(0);
});

test('keeps long paths, archive controls and Save usable at 390px in dark Chinese', async ({ page }) => {
  const directory = 'T10IncomingMusicWithLongFolderName'.repeat(5);
  const name = '每月整理新音乐并保留原始文件'.repeat(6);
  mkdirSync(musicPath(directory));
  await page.goto('/automation');
  await page.getByRole('combobox', { name: text('language.label'), exact: true }).selectOption('zh-CN');
  await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN');
  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' });
  useLocale('zh-CN');
  try {
    await expect(page.locator('html')).toHaveAttribute('data-mantine-color-scheme', 'dark');
    const source = await addFolder(page, directory);
    const editor = await addPlan(page, directory, name);
    await addStep(editor, 'archive_music');
    const archive = step(editor, 2, 'archive_music');
    const albums = await openArchiveRule(archive, 'albums');
    const albumSwitch = albums.getByRole('switch', { name: text('musicArchive.albums'), exact: true });
    await albums.getByRole('radio', { name: text('musicArchive.outputMove'), exact: true }).focus();
    await page.keyboard.press('Shift+Tab');
    await expect(albumSwitch).toBeFocused();
    await page.keyboard.press('Enter');
    await expect(editor).toBeVisible();
    await expect(albumSwitch).toBeChecked();
    await page.keyboard.press('Space');
    await expect(albumSwitch).not.toBeChecked();
    await archive.getByRole('button', { name: stepLabel(2, 'archive_music'), exact: true }).click();
    await button(editor, 'plans.addSchedule').click();
    const monthly = schedule(editor, 1);
    await monthly.getByLabel(text('schedules.frequency'), { exact: true }).selectOption('monthly');
    await monthly.getByLabel(text('schedules.monthDay'), { exact: true }).selectOption({ label: text('schedules.lastDay') });
    await monthly.getByLabel(text('schedules.timezone'), { exact: true }).fill('Pacific/Auckland');
    await expect(button(editor, 'plans.save')).toBeInViewport({ ratio: 0.99 });
    await expect.poll(() => editor.evaluate((node) => node.scrollWidth - node.clientWidth)).toBeLessThanOrEqual(1);
    const saved = await savePlan(page, editor, source.id, name);
    expect(saved.triggers?.[0]?.schedule).toMatchObject({ kind: 'monthly', day: 0, timezone: 'Pacific/Auckland' });
    await expect(page.getByText(name, { exact: true })).toBeVisible();
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth)).toBe(390);
  } finally {
    useLocale('en');
  }
});
