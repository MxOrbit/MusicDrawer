import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it, vi } from 'vitest';
import { ApiError } from '../../api/errors';
import type { AutomationPlan, ListenerView, PlanStep, PlanTrigger, TaskRule } from '../../api/types';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { createFakeApi, makeJob, makeSource } from '../../test/fakeApi';
import { defaultTaggingOptions } from '../tagging/options';
import { SourcesPanel } from './SourcesPanel';

const t = appI18n.t;
const listenerStatus = (source: 'scan' | 'files', state: 'ready' | 'inactive' | 'issue') => t('fileEvents.listener.sourceStatus', {
  source: t(source === 'scan' ? 'fileEvents.listener.scan' : 'fileEvents.title'),
  status: t(`fileEvents.listener.${state}`),
});
const plan: AutomationPlan = {
  id: 'nightly', name: 'Nightly', enabled: true,
  steps: [{ id: 'scan', task: { kind: 'scan' }, mode: 'whole_directory' }],
  triggers: [{ id: 'timer', enabled: true, schedule: { kind: 'daily', time: '03:00', timezone: 'UTC' } }],
};
const tagRule: TaskRule = { id: 'tagging', version: 2, name: 'Tagging', config: { kind: 'tag', tagging: defaultTaggingOptions() } };

beforeEach(async () => {
  await appI18n.changeLanguage('en');
  window.history.replaceState({}, '', '/automation');
});

it('creates a folder and a single-step plan, previews the schedule and runs it with its saved revision', async () => {
  const { api, sourceRequests } = createFakeApi({ jobs: [], items: {}, directories: { '': ['Inbox'] } });
  const run = vi.spyOn(api, 'runPlanTrigger');
  const preview = vi.spyOn(api, 'previewSchedule');
  const started = vi.fn();
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={started} /></Providers>);

  const addFolder = screen.getByRole('button', { name: t('folderAutomation.addTitle') });
  await waitFor(() => expect(addFolder).toBeEnabled());
  expect(screen.getByText(t('automationSetup.start'))).toBeVisible();
  await user.click(addFolder);
  const folder = within(await screen.findByRole('dialog', { name: t('folderAutomation.addTitle') }));
  await user.click(folder.getByRole('button', { name: t('newJob.browse') }));
  const picker = within(await screen.findByRole('dialog', { name: t('directoryPicker.title') }));
  await user.click(await picker.findByRole('button', { name: t('directoryPicker.openFolder', { name: 'Inbox' }) }));
  await user.click(await picker.findByRole('button', { name: t('directoryPicker.selectNamed', { name: 'Inbox' }) }));
  expect(folder.getByText(t('automationSetup.next', { plan: t('plans.add') }))).toBeVisible();
  const advanced = folder.getByText(t('automationSetup.advanced'));
  expect(advanced.closest('details')).not.toHaveAttribute('open');
  await user.click(advanced);
  fireEvent.change(folder.getByRole('textbox', { name: t('folderAutomation.ignore') }), { target: { value: '#recycle/**\n.cache/**' } });
  await user.click(advanced);
  await user.click(folder.getByRole('button', { name: t('folderAutomation.save') }));
  await screen.findByText(t('folderAutomation.saved'));
  expect(sourceRequests[0]).toMatchObject({ method: 'create', config: { directory: 'Inbox', grace_seconds: 300, ignore: ['#recycle/**', '.cache/**'], plans: [] } });

  await user.click(screen.getByRole('button', { name: t('plans.add') }));
  const editor = within(await screen.findByRole('dialog', { name: t('plans.add') }));
  fireEvent.change(editor.getByRole('textbox', { name: t('plans.name') }), { target: { value: 'Morning scan' } });
  await user.click(editor.getByRole('button', { name: t('plans.addSchedule') }));
  const zone = editor.getByRole('textbox', { name: t('schedules.timezone') });
  fireEvent.change(zone, { target: { value: 'Europe/Berlin' } });
  await waitFor(() => expect(preview).toHaveBeenCalledWith({ kind: 'daily', time: '03:00', timezone: 'Europe/Berlin' }, expect.any(AbortSignal)));
  expect(await editor.findByText(/Next run.*Europe\/Berlin/)).toBeVisible();
  expect(editor.queryByRole('button', { name: t('sources.runNow') })).not.toBeInTheDocument();
  await user.click(editor.getByRole('button', { name: t('plans.save') }));
  await screen.findByText(t('plans.saved'));
  const request = sourceRequests[1];
  const saved = request?.config?.plans?.[0];
  expect(request?.method).toBe('update');
  expect(saved).toMatchObject({ name: 'Morning scan', steps: [{ task: { kind: 'scan' }, mode: 'whole_directory' }] });
  expect(saved?.triggers?.[0]?.schedule).toEqual({ kind: 'daily', time: '03:00', timezone: 'Europe/Berlin' });

  await user.click(screen.getByRole('link', { name: t('plans.edit') }));
  const savedEditor = within(await screen.findByRole('dialog', { name: t('plans.edit') }));
  await user.click(savedEditor.getByRole('button', { name: t('sources.runNow') }));
  await waitFor(() => expect(started).toHaveBeenCalledWith(expect.objectContaining({ kind: 'scan' })));
  expect(run).toHaveBeenCalledWith('source-1', saved?.id, saved?.triggers?.[0]?.id, 2);
});

it('shows the overriding folder pause and keeps the trigger choice when pausing a plan', async () => {
  const source = makeSource({ enabled: false, plans: [plan] });
  const { api, sourceRequests } = createFakeApi({ jobs: [], items: {}, sources: [source] });
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  expect(editor.getAllByText(t('sources.status.directory'))).toHaveLength(2);
  const triggerEnabled = editor.getByRole('switch', { name: t('plans.enableSchedule') });
  expect(triggerEnabled).toBeChecked();
  await user.click(editor.getByRole('switch', { name: t('plans.enabled') }));
  expect(triggerEnabled).toBeChecked();
  expect(editor.queryByRole('button', { name: t('sources.runNow') })).not.toBeInTheDocument();
  await user.click(editor.getByRole('button', { name: t('plans.save') }));
  await screen.findByText(t('plans.saved'));
  expect(sourceRequests[0]).toMatchObject({ config: { enabled: false, plans: [{ enabled: false, triggers: [{ enabled: true }] }] } });
});

it('saves a scan discovery trigger alongside a schedule and refreshes the folder listener', async () => {
  const timer: PlanTrigger = { ...plan.triggers![0]!, overrides: [{ step_id: 'archive', mode: 'scan' }] };
  const source = makeSource({ grace_seconds: 42, plans: [{ ...plan, steps: [
    ...plan.steps,
    { id: 'archive', mode: 'full', task: { kind: 'inline', config: {
      kind: 'archive_music', archive_music: { tracks: { destination: 'Library' } },
    } } },
    { id: 'cleanup', mode: 'whole_directory', task: { kind: 'inline', config: {
      kind: 'cleanup_scan', cleanup_scan: { auto_clean: ['empty_directory'] },
    } } },
  ], triggers: [timer] }] });
  const listener: ListenerView = { source_id: source.id, directory: source.config.directory, enabled: true,
    scan_enabled: true, files_enabled: false,
    incident: null, current: null, backlog: 0, latest: null, visible_until: null };
  const { api, sourceRequests } = createFakeApi({ jobs: [], items: {}, sources: [source], listeners: [listener] });
  const listeners = vi.spyOn(api, 'listListeners').mockResolvedValueOnce([]);
  const preview = vi.spyOn(api, 'previewSchedule');
  const run = vi.spyOn(api, 'runPlanTrigger');
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  const add = editor.getByRole('button', { name: t('plans.scanAdded.add') });
  await user.click(add);
  expect(add).toBeDisabled();
  const eventCard = within(editor.getByText(t('plans.scanAdded.title')).closest('li')!);
  expect(eventCard.getByRole('switch', { name: t('plans.scanAdded.enable') })).toBeChecked();
  for (const key of ['description', 'archive', 'scan', 'cleanup']) {
    expect(eventCard.getByText(t(`plans.scanAdded.${key}`))).toBeVisible();
  }
  expect(eventCard.queryByRole('combobox')).not.toBeInTheDocument();
  expect(eventCard.queryByRole('button', { name: t('sources.runNow') })).not.toBeInTheDocument();
  await user.click(editor.getByRole('button', { name: t('plans.save') }));
  await screen.findByText(t('plans.saved'));
  expect(sourceRequests[0]?.config?.grace_seconds).toBe(42);
  expect(sourceRequests[0]?.config?.plans?.[0]?.triggers).toEqual([
    timer, { id: expect.any(String), event: 'scan_added', enabled: true, overrides: [] },
  ]);

  expect(await screen.findByText(listenerStatus('scan', 'ready'))).toBeVisible();
  expect(screen.getByText(listenerStatus('files', 'inactive'))).toBeVisible();
  expect(listeners.mock.calls.length).toBeGreaterThanOrEqual(2);
  await user.click(screen.getByRole('link', { name: t('plans.edit') }));
  const reopened = within(await screen.findByRole('dialog'));
  expect(reopened.getAllByRole('button', { name: t('sources.runNow') })).toHaveLength(1);
  expect(reopened.getByRole('combobox', { name: t('plans.overrideLabel', { position: 2, task: t('jobKind.archive_music') }) })).toHaveValue('scan');
  await waitFor(() => expect(preview).toHaveBeenCalled());
  for (const [schedule] of preview.mock.calls) expect(schedule).toEqual(timer.schedule);
  await user.click(reopened.getByRole('button', { name: t('sources.runNow') }));
  await waitFor(() => expect(run).toHaveBeenCalledWith(source.id, plan.id, timer.id, 2));
});

it('reports the pause source at all three levels and saves or removes a paused event', async () => {
  const trigger: PlanTrigger = { id: 'discover', enabled: true, event: 'scan_added', overrides: [] };
  const source = makeSource({ plans: [{ ...plan, triggers: [trigger] }] });
  const { api, sourceRequests } = createFakeApi({ jobs: [], items: {}, sources: [source] });
  const preview = vi.spyOn(api, 'previewSchedule');
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  const eventSwitch = { name: t('plans.scanAdded.enable') };
  const planSwitch = editor.getByRole('switch', { name: t('plans.enabled') });
  const eventCard = within(editor.getByText(t('plans.scanAdded.title')).closest('li')!);
  const enabled = eventCard.getByRole('switch', eventSwitch);
  await user.click(planSwitch);
  expect(eventCard.getByText(t('sources.status.plan'))).toBeVisible();
  expect(enabled).toBeChecked();
  await user.click(planSwitch);
  await user.click(enabled);
  expect(eventCard.getByText(t('sources.status.trigger'))).toBeVisible();
  expect(editor.queryByRole('button', { name: t('sources.runNow') })).not.toBeInTheDocument();
  expect(editor.queryByText(t('sources.savedTriggerOnly'))).not.toBeInTheDocument();
  await user.click(editor.getByRole('button', { name: t('plans.save') }));
  await screen.findByText(t('plans.saved'));
  expect(sourceRequests[0]?.config?.plans?.[0]).toMatchObject({ enabled: true, triggers: [{ ...trigger, enabled: false }] });

  await user.click(screen.getByRole('button', { name: t('folderAutomation.editTitle') }));
  const settings = within(await screen.findByRole('dialog'));
  expect(settings.queryByLabelText(t('fileEvents.quiet.seconds'))).not.toBeInTheDocument();
  await user.click(settings.getByRole('switch', { name: t('folderAutomation.enable') }));
  await user.click(settings.getByRole('button', { name: t('folderAutomation.save') }));
  await screen.findByText(t('folderAutomation.saved'));
  expect(sourceRequests[1]?.config).toMatchObject({ enabled: false, plans: [{ enabled: true, triggers: [{ ...trigger, enabled: false }] }] });

  await user.click(screen.getByRole('link', { name: t('plans.edit') }));
  const reopened = within(await screen.findByRole('dialog'));
  expect(reopened.getByRole('switch', eventSwitch)).not.toBeChecked();
  const pausedCard = within(reopened.getByText(t('plans.scanAdded.title')).closest('li')!);
  expect(pausedCard.getByText(t('sources.status.directory'))).toBeVisible();
  await user.click(reopened.getByRole('button', { name: t('plans.scanAdded.remove', { position: 1 }) }));
  expect(reopened.getByRole('button', { name: t('plans.scanAdded.add') })).toBeEnabled();
  await user.click(reopened.getByRole('button', { name: t('plans.save') }));
  await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
  expect(sourceRequests[2]?.config?.plans?.[0]?.triggers).toEqual([]);
  expect(preview).not.toHaveBeenCalled();
});

it('keeps scan discovery ready during a file listener incident and preserves batch links', async () => {
  const paused = makeSource({ directory: 'Paused', enabled: false }, 'paused-source');
  const failed = makeSource({ directory: 'Offline' }, 'offline-source');
  const current = { job: makeJob({ id: 'current-batch', state: 'running' }), scan_id: 'scan-1', input_count: 12, ended_at: null };
  const latest = { job: makeJob({ id: 'latest-batch', state: 'finished', result: 'failed' }), scan_id: 'scan-2', input_count: 4, ended_at: 500 };
  const { api } = createFakeApi({ jobs: [], items: {}, sources: [paused, failed], listeners: [
    { source_id: failed.id, directory: failed.config.directory, enabled: true, scan_enabled: true, files_enabled: true,
      incident: { id: 'incident-1', message: 'Filesystem notifications failed' },
      current: null, backlog: 0, latest, visible_until: null },
    { source_id: paused.id, directory: paused.config.directory, enabled: false, scan_enabled: false, files_enabled: false, incident: null,
      current, backlog: 2, latest: current, visible_until: null },
  ] });
  const listeners = vi.spyOn(api, 'listListeners');
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  const pausedFolder = within((await screen.findByRole('heading', { name: '/Paused' })).closest('li')!);
  expect(await pausedFolder.findByText(listenerStatus('scan', 'inactive'))).toBeVisible();
  expect(pausedFolder.getByText(listenerStatus('files', 'inactive'))).toBeVisible();
  expect(pausedFolder.getByText(t('sources.listener.backlog', { count: 2 }))).toBeVisible();
  expect(pausedFolder.getByRole('link', { name: t('sources.listener.history') })).toHaveAttribute('href', '/automation/listeners/paused-source');
  expect(pausedFolder.getByRole('link', { name: t('sources.listener.currentBatch', { status: t('jobStatus.running') }) }))
    .toHaveAttribute('href', '/jobs/current-batch');
  const offlineFolder = within(screen.getByRole('heading', { name: '/Offline' }).closest('li')!);
  expect(offlineFolder.getByText(listenerStatus('scan', 'ready'))).toBeVisible();
  expect(offlineFolder.getByText(listenerStatus('files', 'issue'))).toBeVisible();
  expect(offlineFolder.getByText('Filesystem notifications failed')).toBeVisible();
  expect(offlineFolder.getByRole('link', { name: t('sources.listener.latestBatch', { status: `${t('jobStatus.finished')} · ${t('jobResult.failed')}` }) }))
    .toHaveAttribute('href', '/jobs/latest-batch');

  await user.click(pausedFolder.getByRole('button', { name: t('folderAutomation.removeTitle') }));
  const dialog = within(await screen.findByRole('dialog'));
  await user.click(dialog.getByRole('button', { name: t('folderAutomation.removeTitle') }));
  await screen.findByText(t('folderAutomation.deleted'));
  expect(listeners.mock.calls.length).toBeGreaterThanOrEqual(2);
  expect(screen.queryByRole('heading', { name: '/Paused' })).not.toBeInTheDocument();
});

it('edits file match groups and reorders file triggers independently of the steps and other triggers', async () => {
  const marker: PlanTrigger = { id: 'marker', enabled: true, files: {
    groups: [{ events: ['created'], include: ['*.done'] }], scope: 'tree',
  } };
  const scan: PlanTrigger = { id: 'discover', enabled: true, event: 'scan_added' };
  const source = makeSource({ plans: [{ ...plan, steps: [
    ...plan.steps, { id: 'tag', task: { kind: 'rule', rule_id: tagRule.id, task_kind: 'tag' }, mode: 'incremental' },
  ], triggers: [marker, plan.triggers![0]!, scan] }] });
  const { api, sourceRequests } = createFakeApi({ jobs: [], items: {}, sources: [source], rules: [tagRule] });
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  const toggle = (position: number) => editor.getByRole('button', { name: t('fileEvents.position', { position }) });
  const first = within(toggle(1).closest('li')!);
  expect(toggle(1)).toHaveAttribute('aria-expanded', 'false');
  expect(first.getByText(t('fileEvents.scopeRisk'))).toBeVisible();

  await user.click(editor.getByRole('button', { name: t('fileEvents.add') }));
  const added = toggle(2).closest('li')!;
  const card = within(added);
  expect(toggle(2)).toHaveFocus();
  expect(card.getByRole('switch', { name: t('fileEvents.includeUnmatched') })).toBeChecked();
  await user.click(card.getByRole('button', { name: t('fileEvents.conditions.add') }));
  const save = editor.getByRole('button', { name: t('plans.save') });
  await user.click(toggle(2));
  await user.click(save);
  expect(sourceRequests).toHaveLength(0);
  expect(toggle(2)).toHaveAttribute('aria-expanded', 'true');

  const group = within(card.getByRole('group', { name: t('fileEvents.conditions.group', { position: 2 }) }));
  expect(group.getByText(t('fileEvents.conditions.eventRequired'))).toBeVisible();
  expect(group.getByText(t('fileEvents.conditions.typeRequired'))).toBeVisible();
  const events = group.getByRole('combobox', { name: t('fileEvents.conditions.event') });
  await user.type(events, t('fileEvents.kind.modified'));
  await user.keyboard('{ArrowDown}{Enter}{Escape}');
  expect(group.queryByText(t('fileEvents.conditions.eventRequired'))).not.toBeInTheDocument();
  fireEvent.change(group.getByRole('textbox', { name: t('fileEvents.conditions.include') }), { target: { value: 'cover.jpg\n*.png' } });
  fireEvent.change(group.getByRole('textbox', { name: t('fileEvents.conditions.location') }), { target: { value: 'Downloads/**' } });
  fireEvent.change(card.getByRole('textbox', { name: t('fileEvents.conditions.exclude') }), { target: { value: 'Temp/**' } });
  await user.click(card.getByRole('radio', { name: t('fileEvents.scope.folder') }));
  await user.click(card.getByRole('switch', { name: t('fileEvents.includeUnmatched') }));
  await user.selectOptions(card.getByRole('combobox', {
    name: t('plans.overrideLabel', { position: 2, task: t('jobKind.tag') }),
  }), 'imported');
  expect(card.queryByRole('button', { name: t('sources.runNow') })).not.toBeInTheDocument();

  card.getByRole('button', { name: t('fileEvents.moveUp', { position: 2 }) }).focus();
  await user.keyboard('{Enter}');
  expect(toggle(1).closest('li')).toBe(added);
  const down = card.getByRole('button', { name: t('fileEvents.moveDown', { position: 1 }) });
  expect(down).toHaveFocus();
  await user.keyboard('{Enter}');
  expect(toggle(2).closest('li')).toBe(added);
  const dataTransfer = { setData: vi.fn(), effectAllowed: 'none', dropEffect: 'none' };
  fireEvent.dragStart(editor.getByRole('img', { name: t('plans.dragStep', { position: 1 }) }), { dataTransfer });
  fireEvent.drop(added, { dataTransfer });
  expect(toggle(2).closest('li')).toBe(added);
  fireEvent.dragEnd(editor.getByRole('img', { name: t('plans.dragStep', { position: 1 }) }), { dataTransfer });
  fireEvent.dragStart(card.getByRole('img', { name: t('fileEvents.drag', { position: 2 }) }), { dataTransfer });
  fireEvent.drop(toggle(1).closest('li')!, { dataTransfer });
  expect(toggle(1).closest('li')).toBe(added);

  await user.click(save);
  await screen.findByText(t('plans.saved'));
  const config = sourceRequests[0]?.config?.plans?.[0];
  expect(config?.steps.map(({ id }) => id)).toEqual(['scan', 'tag']);
  expect(config?.triggers).toMatchObject([
    {
      files: { groups: [
        { events: ['created', 'moved'], categories: ['music'], include: [], paths: [] },
        { events: ['modified'], categories: [], include: ['cover.jpg', '*.png'], paths: ['Downloads/**'] },
      ], exclude: ['Temp/**'], scope: 'folder', include_unmatched: false },
      overrides: [{ step_id: 'tag', mode: 'imported' }],
    },
    plan.triggers![0]!,
    scan,
    marker,
  ]);
});

it('shows quiet settings for a configured paused file trigger and saves them independently of write grace', async () => {
  const source = makeSource({ grace_seconds: 42, plans: [{
    ...plan, enabled: false, triggers: [{ id: 'files', enabled: false, files: { groups: [{ events: ['created'], categories: ['music'] }] } }],
  }] });
  const { api, sourceRequests } = createFakeApi({ jobs: [], items: {}, sources: [source] });
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('button', { name: t('folderAutomation.editTitle') }));
  const settings = within(await screen.findByRole('dialog'));
  const seconds = settings.getByLabelText(t('fileEvents.quiet.seconds'));
  const mode = settings.getByRole('combobox', { name: t('fileEvents.quiet.modeLabel') });
  const ignored = settings.getByRole('switch', { name: t('fileEvents.quiet.includeIgnored') });
  expect(seconds).toHaveValue('10');
  expect(mode).toHaveValue('source');
  expect(ignored).not.toBeChecked();
  await user.clear(seconds);
  await user.type(seconds, '0');
  await user.selectOptions(mode, 'scope');
  await user.click(ignored);
  await user.click(settings.getByRole('button', { name: t('folderAutomation.save') }));
  await screen.findByText(t('folderAutomation.saved'));
  expect(sourceRequests[0]?.config).toMatchObject({
    grace_seconds: 42, quiet: { seconds: 0, mode: 'scope', include_ignored: true }, plans: source.config.plans,
  });
});

it('reorders steps with both controls and drag while keeping overrides on the same step', async () => {
  const source = makeSource({ plans: [{ ...plan, steps: [
    ...plan.steps, { id: 'tag', task: { kind: 'rule', rule_id: tagRule.id, task_kind: 'tag' }, mode: 'incremental' },
  ] }] });
  const { api, sourceRequests } = createFakeApi({ jobs: [], items: {}, sources: [source], rules: [tagRule] });
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  const task = t('jobKind.tag');
  const position = (number: number) => t('plans.stepPosition', { position: number, task });
  const override = (number: number) => t('plans.overrideLabel', { position: number, task });
  await user.selectOptions(editor.getByRole('combobox', { name: override(2) }), 'imported');
  await user.click(editor.getByRole('button', { name: t('plans.moveStepUp', { position: 2 }) }));
  expect(editor.getByRole('combobox', { name: override(1) })).toHaveValue('imported');
  expect(editor.queryByRole('button', { name: t('sources.runNow') })).not.toBeInTheDocument();

  const scan = editor.getByRole('button', { name: t('plans.stepPosition', { position: 2, task: t('jobKind.scan') }) });
  const dataTransfer = { setData: vi.fn(), effectAllowed: 'none', dropEffect: 'none' };
  fireEvent.dragStart(editor.getByRole('img', { name: t('plans.dragStep', { position: 2 }) }), { dataTransfer });
  fireEvent.drop(editor.getByRole('button', { name: position(1) }).closest('li')!, { dataTransfer });
  expect(scan).toHaveAccessibleName(t('plans.stepPosition', { position: 1, task: t('jobKind.scan') }));
  expect(editor.getByRole('combobox', { name: override(2) })).toHaveValue('imported');
  await user.click(editor.getByRole('button', { name: t('plans.save') }));
  await screen.findByText(t('plans.saved'));
  expect(sourceRequests[0]?.config?.plans?.[0]?.triggers?.[0]?.overrides).toEqual([{ step_id: 'tag', mode: 'imported' }]);
});

it('keeps keyboard focus on the moved step at both reorder boundaries', async () => {
  const source = makeSource({ plans: [{ ...plan, steps: [
    ...plan.steps,
    { id: 'scan-again', task: { kind: 'scan' }, mode: 'whole_directory' },
    { id: 'tag', task: { kind: 'rule', rule_id: tagRule.id, task_kind: 'tag' }, mode: 'whole_directory' },
  ] }] });
  const { api } = createFakeApi({ jobs: [], items: {}, sources: [source], rules: [tagRule] });
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  const move = (direction: 'Up' | 'Down', position: number) => editor.getByRole('button', { name: t(`plans.moveStep${direction}`, { position }) });
  const tag = (position: number) => editor.getByRole('button', { name: t('plans.stepPosition', { position, task: t('jobKind.tag') }) });

  move('Up', 3).focus();
  await user.keyboard('{Enter}');
  expect(move('Up', 2)).toHaveFocus();
  await user.keyboard('{Enter}');
  expect(tag(1).closest('li')).toContainElement(move('Down', 1));
  expect(move('Down', 1)).toHaveFocus();
  await user.keyboard('{Enter}{Enter}');
  expect(tag(3).closest('li')).toContainElement(move('Up', 3));
  expect(move('Up', 3)).toHaveFocus();
});

it('blocks every immediate run while another schedule has edits, removals or a new Cron draft', async () => {
  const source = makeSource({ plans: [{ ...plan, triggers: [
    ...plan.triggers!, { id: 'second', schedule: { kind: 'daily', time: '04:00', timezone: 'UTC' } },
  ] }] });
  const { api } = createFakeApi({ jobs: [], items: {}, sources: [source] });
  const run = vi.spyOn(api, 'runPlanTrigger');
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  const runButtons = () => editor.queryAllByRole('button', { name: t('sources.runNow') });
  const secondZone = editor.getAllByRole('textbox', { name: t('schedules.timezone') })[1]!;
  const hint = t('sources.savedTriggerOnly');
  expect(runButtons()).toHaveLength(2);
  fireEvent.change(secondZone, { target: { value: '' } });
  expect(runButtons()).toHaveLength(0);
  expect(editor.getByText(hint)).toBeVisible();
  fireEvent.change(secondZone, { target: { value: 'UTC' } });
  expect(runButtons()).toHaveLength(2);

  await user.click(editor.getByRole('button', { name: t('plans.addSchedule') }));
  await user.selectOptions(editor.getAllByRole('combobox', { name: t('schedules.frequency') })[2]!, 'cron');
  const expression = editor.getByRole('textbox', { name: t('schedules.expression') });
  fireEvent.change(expression, { target: { value: '0 3 * * 1-5' } });
  expect(runButtons()).toHaveLength(0);
  expect(editor.getByText(hint)).toBeVisible();
  expect(expression).toHaveValue('0 3 * * 1-5');
  expect(run).not.toHaveBeenCalled();
  await user.click(editor.getByRole('button', { name: t('plans.removeSchedule', { position: 3 }) }));
  expect(runButtons()).toHaveLength(2);
  await user.click(editor.getByRole('button', { name: t('plans.removeSchedule', { position: 2 }) }));
  expect(runButtons()).toHaveLength(0);
  expect(editor.getByText(hint)).toBeVisible();
});

it('saves and restores target extras for a scan override on a database archive step, then clears the last scan', async () => {
  const source = makeSource({ plans: [{ ...plan, steps: [{ id: 'archive', mode: 'database', task: {
    kind: 'inline', config: { kind: 'archive_music', archive_music: { tracks: { destination: 'Library' } } },
  } }], triggers: [...plan.triggers!, { id: 'weekly', schedule: { kind: 'weekly', time: '03:00', timezone: 'UTC', weekdays: [7] } }] }] });
  const { api, sourceRequests } = createFakeApi({ jobs: [], items: {}, sources: [source] });
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  const openPlan = async () => {
    await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
    const editor = within(await screen.findByRole('dialog'));
    await user.click(editor.getByRole('button', { name: t('plans.stepPosition', { position: 1, task: t('jobKind.archive_music') }) }));
    return editor;
  };
  const extras = { name: t('plans.targetExtras') };
  const override = { name: t('plans.overrideLabel', { position: 1, task: t('jobKind.archive_music') }) };
  let editor = await openPlan();
  expect(editor.queryByRole('switch', extras)).not.toBeInTheDocument();
  await user.selectOptions(editor.getAllByRole('combobox', override)[1]!, 'scan');
  await user.click(editor.getByRole('switch', extras));
  await user.click(editor.getByRole('button', { name: t('plans.save') }));
  await screen.findByText(t('plans.saved'));
  expect(sourceRequests[0]?.config?.plans?.[0]).toMatchObject({
    steps: [{ id: 'archive', mode: 'database', include_target_extras: true }],
    triggers: [{ overrides: [] }, { overrides: [{ step_id: 'archive', mode: 'scan' }] }],
  });

  editor = await openPlan();
  expect(editor.getByRole('switch', extras)).toBeChecked();
  await user.selectOptions(editor.getAllByRole('combobox', override)[0]!, 'scan');
  await user.click(editor.getByRole('button', { name: t('plans.removeSchedule', { position: 2 }) }));
  expect(editor.getByRole('switch', extras)).toBeChecked();
  const lastOverride = editor.getByRole('combobox', override);
  await user.selectOptions(lastOverride, '');
  expect(editor.queryByRole('switch', extras)).not.toBeInTheDocument();
  await user.selectOptions(lastOverride, 'scan');
  expect(editor.getByRole('switch', extras)).not.toBeChecked();
  await user.selectOptions(lastOverride, '');
  await user.click(editor.getByRole('button', { name: t('plans.save') }));
  await waitFor(() => expect(screen.queryByRole('dialog', { name: t('plans.edit') })).not.toBeInTheDocument());
  expect(sourceRequests[1]?.config?.plans?.[0]).toMatchObject({
    steps: [{ id: 'archive', mode: 'database', include_target_extras: false }], triggers: [{ overrides: [] }],
  });
});

it('keeps a failed draft and shows one dismissible notice linking to the affected runs after retry', async () => {
  const source = makeSource({ plans: [plan] });
  const { api } = createFakeApi({ jobs: [], items: {}, sources: [source] });
  const update = api.updateSource;
  vi.spyOn(api, 'updateSource').mockRejectedValueOnce(new Error('temporary write failure')).mockImplementation(async (...args) => ({
    ...await update(...args), affected_runs: ['run-2', 'run-3'],
  }));
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  const name = editor.getByRole('textbox', { name: t('plans.name') });
  const save = editor.getByRole('button', { name: t('plans.save') });
  fireEvent.change(name, { target: { value: 'Edited plan' } });
  await user.click(save);
  expect(await editor.findByText(t('sources.form.saveFailed'))).toBeVisible();
  expect(name).toHaveValue('Edited plan');
  await user.click(save);

  const notice = await screen.findByText(t('sources.notice.affected', { count: 2 }));
  expect(notice).toBeVisible();
  expect(screen.getByRole('link', { name: t('sources.notice.viewIndexed', { index: 2 }) })).toHaveAttribute('href', '/jobs/run-3');
  await user.click(screen.getByRole('button', { name: t('rules.dismiss') }));
  expect(notice).not.toBeInTheDocument();
  expect(screen.getByRole('heading', { name: 'Edited plan' })).toBeVisible();
});

it('preserves the plan and its original settings when running a saved timer loses a revision race', async () => {
  const source = makeSource({ plans: [plan] });
  const { api } = createFakeApi({ jobs: [], items: {}, sources: [source] });
  const run = vi.spyOn(api, 'runPlanTrigger').mockRejectedValueOnce(new ApiError(409, 'source_conflict', 'stale'));
  const started = vi.fn();
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={started} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  await user.click(editor.getByRole('button', { name: t('sources.runNow') }));
  expect(await editor.findByText(t('errors.source_conflict'))).toBeVisible();
  expect(editor.getByRole('textbox', { name: t('plans.name') })).toHaveValue(plan.name);
  expect(run).toHaveBeenCalledOnce();
  expect(started).not.toHaveBeenCalled();
});

it('shows every removal and overwrite category beside Save with details collapsed on the third Chinese schedule', async () => {
  await appI18n.changeLanguage('zh-CN');
  const destination = 'Library/Collections/A-very-long-destination-folder';
  const archive: PlanStep = { id: 'archive', mode: 'database', task: {
    kind: 'inline', config: { kind: 'archive_music', archive_music: {
      albums: { destination, attachment_policy: 'best', merge_albums: true, unify_album_metadata: true,
        unit_selection: { strategy: 'merge', disposition: 'delete' } },
      tracks: { destination, output: 'link', unit_selection: { strategy: 'best' } },
    } },
  } };
  const source = makeSource({ plans: [{ ...plan,
    steps: [archive, { ...archive, id: 'archive-again' },
      { id: 'tag', mode: 'whole_directory', task: { kind: 'inline', config: { kind: 'tag', tagging: { ...defaultTaggingOptions(), overwrite: true } } } },
      { id: 'cleanup', mode: 'whole_directory', task: { kind: 'inline', config: { kind: 'cleanup_scan', cleanup_scan: {
        auto_clean: ['empty_directory', 'invalid_symlink', 'empty_embedded_lyrics'], force_invalid_symlinks: true,
      } } } },
    ],
    triggers: ['03:00', '06:00', '09:00'].map((time, index) => ({
      id: `timer-${index + 1}`, schedule: { kind: 'daily', time, timezone: 'UTC' },
    })),
  }] });
  const { api } = createFakeApi({ jobs: [], items: {}, sources: [source] });
  vi.spyOn(api, 'listSources').mockResolvedValue([{ ...source, latest_runs: [{
    plan_id: plan.id, job_id: 'latest', state: 'finished', result: 'partially_failed',
    reminders: { needs_review: 2, related_incomplete: 0 }, retry: null, wait: null, stages: [],
  }] }]);
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  const latest = t('plans.latest');
  expect(await screen.findByRole('link', { name: latest })).toHaveAttribute('href', '/jobs/latest');
  expect(screen.getByText(t('jobStatus.finished'), { exact: true })).toBeInTheDocument();
  expect(screen.getByText(t('jobStatus.partially_failed'), { exact: true })).toBeInTheDocument();
  expect(screen.getByText(t('jobReminders.needsReview', { count: 2 }), { exact: true })).toBeInTheDocument();
  await user.click(screen.getByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog'));
  const step = editor.getByRole('button', { name: t('plans.stepPosition', { position: 1, task: t('jobKind.archive_music') }) });
  expect(step).toHaveAttribute('aria-expanded', 'false');
  const targets = within(step.closest('li')!).getAllByText(`/${destination}`);
  expect(targets).toHaveLength(2);
  for (const target of targets) expect(target).toBeVisible();

  const trigger = within(editor.getByText(t('plans.schedulePosition', { position: 3 })).closest('li')!);
  const run = trigger.getByRole('button', { name: t('sources.runNow') });
  run.focus();
  expect(run).toHaveFocus();

  const save = editor.getByRole('button', { name: t('plans.save') });
  const footer = save.closest('footer');
  const note = editor.getByRole('note', { name: t('automaticDecision.warning') });
  expect(footer).toContainElement(note);
  expect(footer).not.toContainElement(run);
  const removals = within(note).getByText(t('plans.risks.remove')).parentElement;
  const overwrites = within(note).getByText(t('plans.risks.overwrite')).parentElement;
  for (const key of ['plans.risks.verifiedCopies', 'plans.risks.attachments', 'cleanup.category.empty_directory',
    'cleanup.category.invalid_symlink', 'cleanup.category.empty_embedded_lyrics']) expect(removals).toHaveTextContent(t(key));
  for (const key of ['detail.existingTags', 'plans.risks.trackMetadata', 'plans.risks.albumMetadata']) expect(overwrites).toHaveTextContent(t(key));
  expect(removals).toBeVisible();
  expect(overwrites).toBeVisible();
  const details = within(note).getByText(t('plans.risks.details'));
  const attachmentWarning = within(note).getByText(t('automaticDecision.attachments'));
  expect(attachmentWarning).not.toBeVisible();
  await user.click(details);
  for (const key of ['automaticDecision.attachments', 'musicArchive.selection.risk.delete', 'musicArchive.selection.risk.link',
    'automaticDecision.tags', 'cleanup.irreversible', 'cleanup.forceInvalidSymlinksWarning']) expect(within(note).getByText(t(key))).toBeVisible();
  expect(footer).toContainElement(save);
  expect(removals).toBeVisible();
  expect(overwrites).toBeVisible();
});

it('edits a referenced rule, converts its current settings to an independent step and saves a separate rule copy', async () => {
  const source = makeSource({ plans: [{ ...plan, steps: [{
    id: 'tag', task: { kind: 'rule', rule_id: tagRule.id, task_kind: 'tag' }, mode: 'whole_directory',
  }] }] });
  const { api, sourceRequests } = createFakeApi({ jobs: [], items: {}, sources: [source], rules: [tagRule] });
  const read = vi.spyOn(api, 'getRule');
  const create = vi.spyOn(api, 'createRule');
  const updateRule = api.updateRule;
  const update = vi.spyOn(api, 'updateRule').mockImplementation(async (...args) => ({
    ...await updateRule(...args), affected_runs: ['run-1'],
  }));
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog', { name: t('plans.edit') }));
  await user.click(editor.getByRole('button', { name: t('plans.stepPosition', { position: 1, task: t('jobKind.tag') }) }));
  const editOriginal = await editor.findByRole('button', { name: t('plans.editOriginal') });
  const planName = editor.getByRole('textbox', { name: t('plans.name') });
  fireEvent.change(planName, { target: { value: 'Pending edit' } });
  await user.click(editOriginal);
  const ruleEditor = within(await screen.findByRole('dialog', { name: t('rules.edit') }));
  const ruleName = ruleEditor.getByRole('textbox', { name: t('rules.name') });
  fireEvent.change(ruleName, { target: { value: 'Updated shared rule' } });
  await user.click(ruleEditor.getByRole('button', { name: t('rules.save') }));
  await editor.findByText(t('rules.saved'));
  const affected = editor.getByRole('link', { name: t('sources.notice.view') });
  expect(affected).toHaveAttribute('href', '/jobs/run-1');
  expect(affected).toHaveAttribute('target', '_blank');
  expect(planName).toHaveValue('Pending edit');
  expect(editOriginal).toHaveFocus();
  expect(update).toHaveBeenCalledWith(tagRule.id, expect.objectContaining({ version: tagRule.version, name: 'Updated shared rule' }));

  await user.click(editor.getByRole('button', { name: t('plans.convert') }));
  const saveAs = await editor.findByRole('button', { name: t('rules.saveAs') });
  await user.click(saveAs);
  expect(read).toHaveBeenCalledWith(tagRule.id);
  const copy = within(await screen.findByRole('dialog', { name: t('rules.saveAs') }));
  fireEvent.change(copy.getByRole('textbox', { name: t('rules.name') }), { target: { value: 'Independent copy' } });
  await user.click(copy.getByRole('button', { name: t('rules.save') }));
  await waitFor(() => expect(create).toHaveBeenCalledWith({ name: 'Independent copy', config: tagRule.config }));
  await waitFor(() => expect(saveAs).toHaveFocus());
  await user.click(editor.getByRole('button', { name: t('plans.save') }));
  await screen.findByText(t('plans.saved'));
  expect(sourceRequests[0]?.config?.plans?.[0]?.steps[0]).toMatchObject({ id: 'tag', task: { kind: 'inline', config: tagRule.config } });
});

it('returns keyboard focus to the exact opener after Escape closes either nested rule dialog', async () => {
  const source = makeSource({ plans: [{ ...plan, steps: [
    { id: 'tag-reference', task: { kind: 'rule', rule_id: tagRule.id, task_kind: 'tag' }, mode: 'whole_directory' },
    { id: 'tag-inline', task: { kind: 'inline', config: tagRule.config }, mode: 'whole_directory' },
  ] }] });
  const { api } = createFakeApi({ jobs: [], items: {}, sources: [source], rules: [tagRule] });
  const user = userEvent.setup();
  render(<Providers api={api}><SourcesPanel onJobStarted={vi.fn()} /></Providers>);

  await user.click(await screen.findByRole('link', { name: t('plans.edit') }));
  const editor = within(await screen.findByRole('dialog', { name: t('plans.edit') }));
  const name = editor.getByRole('textbox', { name: t('plans.name') });
  fireEvent.change(name, { target: { value: 'Unsaved name' } });
  for (const [position, openerKey, titleKey] of [[1, 'plans.editOriginal', 'rules.edit'], [2, 'rules.saveAs', 'rules.saveAs']] as const) {
    await user.click(editor.getByRole('button', { name: t('plans.stepPosition', { position, task: t('jobKind.tag') }) }));
    const opener = await editor.findByRole('button', { name: t(openerKey) });
    opener.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: t(titleKey) });
    const nestedName = within(dialog).getByRole('textbox', { name: t('rules.name') });
    await waitFor(() => expect(nestedName).toHaveFocus());
    await user.keyboard('{Escape}');
    expect(dialog).not.toBeInTheDocument();
    expect(opener).toHaveFocus();
    expect(name).toHaveValue('Unsaved name');
  }
});
