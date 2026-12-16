import { describe, expect, it } from 'vitest';
import type { AutomationPlan, PlanTrigger, Schedule } from '../../api/types';
import { makeSource } from '../../test/fakeApi';
import { defaultTaggingOptions } from '../tagging/options';
import { clearUnusedTargetExtras, hasPlanDraftChanges, moveFileTrigger, moveItem, newFileTrigger, newScheduleTrigger, newStep, pauseReason,
  planConfig, planDraft, triggerConfig, withoutStep } from './form';
import { changeScheduleKind, newSchedule, scheduleDraft, toSchedule } from './scheduleForm';
import { folderScope } from './scope';

const timezone = 'Europe/Berlin';
const schedules: Schedule[] = [
  { kind: 'interval', timezone, minutes: 60, anchor_ms: 0 },
  { kind: 'hourly', timezone, minute: 0 },
  { kind: 'daily', timezone, time: '03:00' },
  { kind: 'weekly', timezone, weekdays: [1, 3, 5], time: '02:00' },
  { kind: 'monthly', timezone, day: 0, time: '21:15' },
  { kind: 'cron', timezone, expression: '0 3 * * 1-5' },
];

describe('schedule form', () => {
  it.each(schedules)('round-trips $kind scheduling in the saved time zone', (schedule) => {
    expect(toSchedule(scheduleDraft(schedule))).toEqual(schedule);
  });

  it('retains the time zone across period changes and rejects incomplete fields', () => {
    const daily = newSchedule('daily', timezone);
    expect(toSchedule(changeScheduleKind(daily, 'hourly'))).toEqual({ kind: 'hourly', timezone, minute: 0 });
    expect(toSchedule({ ...daily, time: '24:00' })).toBeNull();
    expect(toSchedule({ ...daily, kind: 'weekly', weekdays: [] })).toBeNull();
    expect(toSchedule({ ...daily, kind: 'interval', numericValue: 0 })).toBeNull();
    expect(toSchedule({ ...daily, kind: 'cron', expression: '0 0 3 * * *' })).toBeNull();
  });
});

describe('plan form', () => {
  const initial: AutomationPlan = {
    id: 'nightly', name: 'Nightly', enabled: true,
    steps: [
      { id: 'strict', task: { kind: 'inline', config: { kind: 'tag', tagging: defaultTaggingOptions() } }, mode: 'incremental' },
      { id: 'relaxed', task: { kind: 'rule', rule_id: 'loose', task_kind: 'tag' }, mode: 'whole_directory' },
    ],
    triggers: [{ id: 'weekly', enabled: true, schedule: schedules[3]!, overrides: [{ step_id: 'relaxed', mode: 'imported' }] }],
  };

  it('allows steps of the same kind and keys overrides by step ID through reordering and removal', () => {
    const draft = planDraft(initial);
    const reversed = { ...draft, steps: moveItem(draft.steps, 1, 0) };
    const config = planConfig(reversed, undefined, 'Inbox');
    expect(config?.steps.map(({ id }) => id)).toEqual(['relaxed', 'strict']);
    expect(config?.triggers?.[0]?.overrides).toEqual(initial.triggers?.[0]?.overrides);
    expect(planConfig(withoutStep(reversed, 'relaxed'), undefined, 'Inbox')?.triggers?.[0]?.overrides).toEqual([]);
  });

  it('sets valid task-specific modes and stable IDs for a new single-step plan', () => {
    const draft = planDraft();
    const plan = planConfig({ ...draft, name: '  Scan overnight  ', triggers: [newScheduleTrigger()] }, undefined, '');
    expect(plan).toMatchObject({ name: 'Scan overnight', enabled: true, steps: [{ task: { kind: 'scan' }, mode: 'whole_directory' }] });
    for (const id of [plan?.id, plan?.steps[0]?.id, plan?.triggers?.[0]?.id]) expect(id).toMatch(/^[a-zA-Z0-9_-]+$/);
    expect(newStep('tag').mode).toBe('incremental');
    expect(newStep('archive_music').mode).toBe('database');
    expect(newStep('cleanup_scan').mode).toBe('whole_directory');
  });

  it('detects edits to the whole plan, including incomplete schedule drafts', () => {
    const saved = planDraft(initial);
    const trigger = saved.triggers.find((entry) => entry.kind === 'schedule')!;
    expect(hasPlanDraftChanges(planDraft(initial), saved)).toBe(false);
    expect(hasPlanDraftChanges({ ...saved, name: 'Another plan' }, saved)).toBe(true);
    expect(hasPlanDraftChanges({ ...saved, enabled: false }, saved)).toBe(true);
    expect(hasPlanDraftChanges({ ...saved, steps: moveItem(saved.steps, 0, 1) }, saved)).toBe(true);
    expect(hasPlanDraftChanges({ ...saved, triggers: [...saved.triggers, newScheduleTrigger()] }, saved)).toBe(true);
    expect(hasPlanDraftChanges({ ...saved, triggers: [] }, saved)).toBe(true);
    expect(hasPlanDraftChanges({ ...saved, triggers: [{ ...trigger, overrides: [] }] }, saved)).toBe(true);
    expect(hasPlanDraftChanges({ ...saved, triggers: [{ ...trigger, schedule: { ...trigger.schedule, weekdays: [] } }] }, saved)).toBe(true);
    const [step, ...remaining] = saved.steps;
    if (step?.task.kind !== 'inline') throw new Error('Expected an independent tagging step');
    expect(hasPlanDraftChanges({ ...saved, steps: [{ ...step, task: { kind: 'inline', form: step.task.form } }, ...remaining] }, saved)).toBe(false);
  });

  it('preserves all saved scan event triggers and their order when editing a mixed plan', () => {
    const first: PlanTrigger = { id: 'first-scan', enabled: true, event: 'scan_added', overrides: [] };
    const second: PlanTrigger = { id: 'second-scan', enabled: true, event: 'scan_added', overrides: [] };
    const paused: PlanTrigger = { id: 'paused-scan', enabled: false, event: 'scan_added', overrides: [] };
    const timer = initial.triggers![0]!;
    const plan = { ...initial, triggers: [first, timer, second, paused] };
    const saved = planDraft(plan);

    expect(hasPlanDraftChanges(planDraft(plan), saved)).toBe(false);
    const edited = withoutStep({ ...saved, name: 'Keep both subscriptions' }, 'relaxed');
    expect(planConfig(edited, undefined, 'Inbox')?.triggers).toEqual([first, { ...timer, overrides: [] }, second, paused]);
  });

  it('preserves independently paused settings and reports the outermost pause', () => {
    expect(pauseReason(false, false, false)).toBe('directory');
    expect(pauseReason(true, false, false)).toBe('plan');
    expect(pauseReason(true, true, false)).toBe('trigger');
  });

  it('serializes file priority alone and retains step overrides and explicit file settings', () => {
    const first: PlanTrigger = { id: 'first-files', enabled: true, files: {
      groups: [{ events: ['created'], categories: [], include: ['.flac'], paths: ['Downloads/**'] }],
      exclude: ['Temp/**'], scope: 'tree', include_unmatched: false,
    }, overrides: [{ step_id: 'relaxed', mode: 'imported' }] };
    const second = { ...triggerConfig(newFileTrigger())!, id: 'second-files', enabled: false };
    const scan: PlanTrigger = { id: 'discover', enabled: true, event: 'scan_added', overrides: [] };
    const timer = initial.triggers![0]!;
    const saved = planDraft({ ...initial, triggers: [first, timer, second, scan] });
    expect(planConfig(saved, undefined, 'Inbox')?.triggers).toEqual([first, timer, second, scan]);

    const edited = { ...saved, triggers: moveFileTrigger(saved.triggers, second.id, 0) };
    expect(hasPlanDraftChanges(edited, saved)).toBe(true);
    const config = planConfig(edited, undefined, 'Inbox');
    expect(config?.steps.map(({ id }) => id)).toEqual(['strict', 'relaxed']);
    expect(config?.triggers).toEqual([second, timer, first, scan]);
    expect(planConfig(withoutStep(edited, 'relaxed'), undefined, 'Inbox')?.triggers?.[2]?.overrides).toEqual([]);
  });

  it('requires an event and a category or a nonblank include pattern in every condition group', () => {
    const draft = newFileTrigger();
    expect(triggerConfig(draft)?.files).toMatchObject({
      groups: [{ events: ['created', 'moved'], categories: ['music'] }],
      scope: 'unit', include_unmatched: true,
    });
    const group = { ...draft.files.groups[0]!, key: 1, categories: [], include: ' \n ', paths: 'Downloads/**' };
    expect(triggerConfig({ ...draft, files: { ...draft.files, groups: [...draft.files.groups, group] } })).toBeNull();
    expect(triggerConfig({ ...draft, files: { ...draft.files, groups: [{ ...group, events: [], include: '*.done' }] } })).toBeNull();
    expect(triggerConfig({ ...draft, files: { ...draft.files, groups: [{ ...group, include: '*.done\r\n\r\ncover.jpg' }] } })?.files?.groups)
      .toEqual([{ events: ['created', 'moved'], categories: [], include: ['*.done', 'cover.jpg'], paths: ['Downloads/**'] }]);
  });

  it('serializes extras for a database step with a scan override and clears them when no scan remains', () => {
    const archive = {
      id: 'archive', mode: 'database', include_target_extras: true,
      task: { kind: 'inline', config: { kind: 'archive_music', archive_music: { tracks: { destination: 'Library' } } } },
    } as const;
    const saved = planDraft({ ...initial, steps: [archive], triggers: [{
      id: 'scan', enabled: false, schedule: schedules[2]!, overrides: [{ step_id: archive.id, mode: 'scan' }],
    }] });
    expect(saved.steps[0]?.include_target_extras).toBe(true);
    expect(planConfig(saved, undefined, 'Inbox')?.steps[0]).toMatchObject({ mode: 'database', include_target_extras: true });

    const noScan = { ...saved, triggers: [] };
    expect(clearUnusedTargetExtras(noScan).steps[0]?.include_target_extras).toBe(false);
    expect(planConfig(noScan, undefined, 'Inbox')?.steps[0]?.include_target_extras).toBe(false);
    const defaultScan = clearUnusedTargetExtras({ ...noScan, steps: saved.steps.map((step) => ({ ...step, mode: 'scan' })) });
    expect(planConfig(defaultScan, undefined, 'Inbox')?.steps[0]?.include_target_extras).toBe(true);
  });
});

it('shows the closest managed parent and separates descendant folders by path component', () => {
  const root = makeSource({ directory: '' }, 'root');
  const parent = makeSource({ directory: 'Inbox' }, 'inbox');
  const child = makeSource({ directory: 'Inbox/Jazz/Night' }, 'night');
  const sibling = makeSource({ directory: 'Inbox/Jazz Live' }, 'sibling');
  expect(folderScope('Inbox/Jazz', [root, parent, child, sibling])).toEqual({ parent, children: [child] });
});
