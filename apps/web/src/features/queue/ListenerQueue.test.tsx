import { useQueryClient, type QueryClient } from '@tanstack/react-query';
import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it } from 'vitest';
import type { Job, ListenerBatch, ListenerView, QueueNode } from '../../api/types';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { createFakeApi, makeJob, makeQueueNode, type FakeApiState } from '../../test/fakeApi';
import { HistoryPage } from '../pages/HistoryPage';
import { QueueSection } from '../shell/QueueSection';
import { indexQueue } from './graph';
import { projectQueue } from './listenerQueue';
import { QueueProvider, useQueue } from './QueueProvider';

const directory = 'Downloads/Albums';
const sourceId = 'downloads-source';
const path = `/${directory}`;
const t = appI18n.t.bind(appI18n);

function makeBatch(id: string, state: Job['state'], endedAt: number | null = null, overrides: Partial<Job> = {}): ListenerBatch {
  return {
    job: makeJob({
      id, directory, state, kind: 'workflow',
      origin: {
        source_id: sourceId, plan_id: 'plan', plan_name: 'Music intake', trigger: 'scan_added', trigger_id: 'scan-added',
        mode: 'full', grace_seconds: 0, excluded_directories: [], ignore: [],
      },
      ...overrides,
    }),
    scan_id: 'scan-id',
    input_count: 12,
    ended_at: endedAt,
  };
}

function view(overrides: Partial<ListenerView>): ListenerView {
  return { source_id: sourceId, directory, enabled: true, scan_enabled: true, files_enabled: false, current: null, backlog: 0, latest: null, incident: null, visible_until: null, ...overrides };
}

function listenerNode(batch: ListenerBatch, overrides: Partial<QueueNode> = {}) {
  return makeQueueNode(batch.job, { listener_source_id: sourceId, listener_directory: directory, ...overrides });
}

function renderQueues(state: FakeApiState) {
  const fake = createFakeApi(state);
  let client: QueryClient;
  function Count() {
    client = useQueryClient();
    return <output aria-label="Active queue count">{useQueue().activeCount}</output>;
  }
  const rendered = render(
    <Providers api={fake.api}>
      <QueueProvider>
        <Count />
        <QueueSection selectedId={null} onNavigate={() => undefined} />
        <main><HistoryPage /></main>
      </QueueProvider>
    </Providers>,
  );
  return {
    ...fake,
    ...rendered,
    async pollListeners(listeners: ListenerView[]) {
      state.listeners = listeners;
      await act(() => client.invalidateQueries({ queryKey: ['listeners'] }));
    },
  };
}

beforeEach(async () => {
  window.localStorage.clear();
  window.history.replaceState({}, '', '/jobs');
  await appI18n.changeLanguage('en');
});

it.each([
  ['finished', 'succeeded'], ['finished', 'partially_completed'], ['cancelled', null],
] as const)('keeps a %s / %s batch for exactly five minutes from the end', (state, result) => {
  const endedAt = 45_000;
  const deadline = endedAt + 300_000;
  const graph = indexQueue([]);
  const listeners = [view({ latest: makeBatch('finished', state, endedAt, { result }), visible_until: deadline })];
  expect(projectQueue(graph, listeners, {}, deadline - 1)).toMatchObject({
    entries: [{ kind: 'listener', listener: { batch: { job: { id: 'finished' } } } }], activeCount: 0, expiresAt: deadline,
  });
  expect(projectQueue(graph, listeners, {}, deadline)).toEqual({ entries: [], activeCount: 0, expiresAt: null });
});

it('keeps manual cleanup visible after the batch expires and the folder spelling changes', () => {
  const latest = makeBatch('finished', 'finished', 1);
  const operation = listenerNode(latest, {
    cleanup_operation: true, id: 'cleanup', state: 'running', listener_directory: directory.toUpperCase(),
  });
  expect(projectQueue(indexQueue([operation]), [view({ latest, visible_until: 300_001 })], {}, 400_000)).toMatchObject({
    activeCount: 1,
    entries: [{ listener: { cleanup: [operation], batch: null, active: true } }],
  });
});

it('keeps one active directory entry across source recreation and leaves all blocker nodes in the graph', () => {
  const running = makeBatch('old-running', 'running');
  const queued = makeBatch('new-queued', 'queued');
  const holding = listenerNode(running, { listener_source_id: 'deleted-source' });
  const pending = listenerNode(queued, { blockers: [{ id: holding.id, path: directory, blocking_path: directory }] });
  const graph = indexQueue([holding, pending]);
  const incident = { id: 'service-incident', message: 'Directory unavailable' };
  const listeners = [
    view({ source_id: 'deleted-source', enabled: false, current: running, latest: running, backlog: 1 }),
    view({ current: queued, latest: queued, incident }),
  ];
  expect(projectQueue(graph, listeners, {}, 0)).toMatchObject({
    activeCount: 1,
    entries: [{ listener: { node: holding, sourceId, batch: running, incident, backlog: 2 } }],
  });
  expect(graph.blockers.get(pending.id)?.[0]?.node).toBe(holding);
});

it('shares the active projection across views, links to a blocking backlog batch and cancels only the current batch', async () => {
  const current = makeBatch('current-batch', 'running');
  const next = makeBatch('next-batch', 'queued');
  const ordinary = makeJob({ id: 'waiting-job', state: 'queued' });
  const finished = makeJob({ id: 'ordinary-finished', state: 'finished' });
  const oldListener = makeBatch('old-listener', 'finished', Date.now() - 600_000, { result: 'failed' });
  const currentNode = listenerNode(current, { step: { kind: 'tag', ordinal: 2, total: 3 } });
  const nextNode = listenerNode(next, {
    step: { kind: 'archive_music', ordinal: 1, total: 1 },
    blockers: [{ id: currentNode.id, path: directory, blocking_path: directory }],
  });
  const state = {
    jobs: [current.job, next.job, ordinary, finished, oldListener.job], items: {},
    queue: [currentNode, nextNode, makeQueueNode(ordinary, { blockers: [{ id: nextNode.id, path: directory, blocking_path: directory }] })],
    listeners: [view({ current, latest: next, backlog: 1, enabled: false })],
  };
  const { cancelled } = renderQueues(state);
  const sidebar = within(screen.getByRole('region', { name: t('jobControl.queue') }));
  const history = within(screen.getByRole('main'));
  const pinned = within(await history.findByRole('region', { name: t('history.active') }));
  const label = `${t('queue.listener.label')} ${path}`;
  for (const section of [sidebar, pinned]) {
    expect(section.getByRole('link', { name: label })).toHaveAttribute('href', '/jobs/current-batch');
    expect(section.getByText(t('runProgress.step', { kind: t('jobKind.tag'), ordinal: 2, total: 3 }))).toBeVisible();
    expect(section.getByText(t('queue.listener.backlog', { count: 1 }))).toBeVisible();
    expect(section.getByRole('link', { name: new RegExp(`Music archive #${nextNode.id.slice(0, 8)}`) })).toHaveAttribute('href', '/jobs/next-batch');
  }
  expect(screen.getByLabelText('Active queue count')).toHaveTextContent('2');
  expect(document.querySelector('a[href="/jobs/old-listener"]')).toBeNull();
  expect(within(await history.findByRole('table', { name: t('history.finished') })).getByRole('link')).toHaveAttribute('href', '/jobs/ordinary-finished');
  const keyboard = userEvent.setup();
  const expand = pinned.getByRole('button', { name: t('queue.waitChain') });
  expand.focus();
  await keyboard.keyboard('{Enter}');
  const chain = within(pinned.getByRole('region', { name: t('queue.waitChain') }));
  expect(chain.getAllByRole('link').filter((link) => link.getAttribute('href')?.startsWith('/jobs')).map((link) => link.getAttribute('href')))
    .toEqual(['/jobs/next-batch', '/jobs/current-batch']);
  const cancel = pinned.getByRole('button', { name: t('queue.listener.cancelBatch', { directory: path }) });
  cancel.focus();
  await keyboard.keyboard('{Enter}');
  await waitFor(() => expect(cancelled).toEqual(['current-batch']));
});

it('dismisses coincident reminders independently, preserves them across refresh and shows new event IDs', async () => {
  const oldest = makeBatch('failed-batch', 'finished', Date.now() - 600_000, { result: 'partially_failed' });
  const latest = makeBatch('interrupted-batch', 'finished', Date.now() - 600_000, { result: 'failed', reason: 'recovery_unavailable' });
  const incident = { id: 'outage-1', message: 'Mount unavailable' };
  const state = { jobs: [], items: {}, listeners: [view({ latest: oldest, incident })] };
  const keyboard = userEvent.setup();
  const first = renderQueues(state);
  const sidebar = () => within(screen.getByRole('region', { name: t('jobControl.queue') }));
  const dismissBatch = t('queue.listener.dismissBatch', { directory: path });
  const dismissIncident = t('queue.listener.dismissIncident', { directory: path });
  const batchButton = await sidebar().findByRole('button', { name: dismissBatch });
  const row = batchButton.closest('li')!;
  expect(within(row).getByRole('link', { name: t('queue.listener.serviceIssue') })).toHaveAttribute('href', `/automation/listeners/${sourceId}`);
  batchButton.focus();
  await keyboard.keyboard('{Enter}');
  expect(sidebar().queryByRole('button', { name: dismissBatch })).toBeNull();
  expect(within(row).getByRole('link')).toHaveFocus();
  expect(within(row).getByRole('link')).toHaveAttribute('href', `/automation/listeners/${sourceId}`);
  await keyboard.click(within(row).getByRole('button', { name: dismissIncident }));
  await waitFor(() => expect(sidebar().getByRole('heading', { name: t('queue.heading') })).toHaveFocus());
  expect(screen.getByLabelText('Active queue count')).toHaveTextContent('0');
  first.unmount();
  const refreshed = renderQueues(state);
  expect(await within(screen.getByRole('main')).findByText(t('history.empty'))).toBeVisible();
  expect(sidebar().queryByRole('button', { name: dismissBatch })).toBeNull();
  await refreshed.pollListeners([view({ latest, incident: { id: 'outage-2', message: incident.message } })]);
  expect(await sidebar().findByRole('button', { name: dismissBatch })).toBeVisible();
  expect(sidebar().getByRole('button', { name: dismissIncident })).toBeVisible();
  await refreshed.pollListeners([view({ current: makeBatch('new-batch', 'queued'), latest, incident: null })]);
  await waitFor(() => expect(sidebar().queryByRole('button', { name: dismissBatch })).toBeNull());
  expect(sidebar().queryByRole('button', { name: dismissIncident })).toBeNull();
});
