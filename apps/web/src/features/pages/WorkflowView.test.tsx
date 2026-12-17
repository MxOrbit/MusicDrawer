import { useQueryClient, type QueryClient } from '@tanstack/react-query';
import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it, vi } from 'vitest';
import { ApiError } from '../../api/errors';
import type { Job, WorkflowStepSummary } from '../../api/types';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { createFakeApi, makeJob, makeJobFile, type FakeApiState } from '../../test/fakeApi';
import { ViewStore, ViewStoreContext } from '../console/viewStore';
import { jobKeys } from '../jobs/queries';
import { workflowStepLabel } from '../jobs/workflow';
import { defaultTaggingOptions } from '../tagging/options';

const runId = 'run-1';
const t = appI18n.t.bind(appI18n);

beforeEach(async () => {
  await appI18n.changeLanguage('en');
});

function step(ordinal: number, kind: Job['kind'], state: Job['state'], overrides: Partial<Job> = {}): WorkflowStepSummary {
  return {
    ordinal,
    key: kind,
    job: makeJob({ id: `step-${ordinal}`, kind, state, ...overrides }),
    attempts: [],
    cancelled_with_run: false,
  };
}

function assemble(steps: WorkflowStepSummary[], run: Partial<Job> = {}, settings: Partial<FakeApiState> = {}) {
  const summary = { steps, involved_files: 1 };
  const parent = makeJob({ id: runId, kind: 'workflow', state: 'running', ...run });
  const fake = createFakeApi({ jobs: [parent], items: {}, workflows: { [runId]: summary }, ...settings });
  let queryClient: QueryClient;

  function CaptureQueries() {
    queryClient = useQueryClient();
    return null;
  }

  function start(search = '', path = `/jobs/${runId}`) {
    window.history.replaceState(null, '', `${path}${search}`);
    const store = new ViewStore(null);
    render(
      <ViewStoreContext.Provider value={store}>
        <Providers api={fake.api}>
          <CaptureQueries />
          <App />
        </Providers>
      </ViewStoreContext.Provider>,
    );
  }

  async function refresh() {
    await act(() => queryClient.invalidateQueries({ queryKey: jobKeys.detail(runId) }));
  }

  return { ...fake, parent, summary, start, refresh };
}

function results() {
  return within(screen.getByRole('region', { name: t('workflow.stepResults') }));
}

async function cancelMenu(user: ReturnType<typeof userEvent.setup>, scope: 'step' | 'run') {
  await user.click(within(screen.getByRole('main')).getByRole('button', { name: t('controls.cancel') }));
  await user.click(await screen.findByRole('menuitem', { name: t(scope === 'step' ? 'workflow.cancelStep' : 'workflow.cancelRun'), hidden: true }));
}

it('follows the current child and pins explicit keyboard and compact step selections', async () => {
  const scan = step(1, 'scan', 'finished', { unchanged: 1 });
  const tag = step(2, 'tag', 'running', { failed: 1 });
  const archive = step(3, 'archive_music', 'queued');
  const { summary, itemRequests, start, refresh } = assemble([scan, tag, archive], {}, {
    items: {
      [scan.job.id]: [makeJobFile(1, {}, { status: 'updated', reason: null })],
      [tag.job.id]: [makeJobFile(2, {}, { status: 'failed', reason: 'tag_failed' })],
      [archive.job.id]: [makeJobFile(3, {}, { status: 'failed', reason: 'file_not_found' })],
    },
  });
  const user = userEvent.setup();
  start('?context=history');

  const navigation = within(await screen.findByRole('navigation', { name: t('workflow.steps') }));
  expect(await results().findByText('Track 2')).toBeVisible();
  expect(window.location.search).toBe('?context=history');
  expect(screen.getByText(t('workflow.involvedFiles', { count: 1 }))).toBeInTheDocument();
  expect(itemRequests.every(({ jobId }) => jobId === tag.job.id)).toBe(true);

  const link = navigation.getByText(workflowStepLabel(t, tag)).closest('a')!;
  link.focus();
  await user.keyboard('{Enter}');
  expect(new URLSearchParams(window.location.search).get('step')).toBe('2');
  expect(link).toHaveAttribute('aria-current', 'step');
  const search = results().getByRole('searchbox', { name: t('files.search') });
  await user.type(search, 'track-0002');
  await waitFor(() => expect(itemRequests.at(-1)?.query.q).toBe('track-0002'));

  summary.steps = [
    scan,
    { ...tag, job: { ...tag.job, state: 'finished', result: 'succeeded' } },
    { ...archive, job: { ...archive.job, state: 'running' } },
  ];
  await refresh();
  expect(link).toHaveAttribute('aria-current', 'step');
  expect(results().getByRole('searchbox', { name: t('files.search') })).toHaveValue('track-0002');

  await user.click(navigation.getByRole('link', { name: t('workflow.followCurrent') }));
  expect(window.location.search).toBe('?context=history');
  expect(await results().findByRole('heading', { name: workflowStepLabel(t, archive) })).toBeVisible();
  expect(await results().findByText('Track 3')).toBeVisible();
  await user.selectOptions(screen.getByRole('combobox', { name: t('workflow.steps') }), '2');
  expect(new URLSearchParams(window.location.search).get('step')).toBe('2');
  expect(results().getByRole('searchbox', { name: t('files.search') })).toHaveValue('track-0002');

  await user.click(await results().findByText('Track 2'));
  const inspector = () => screen.queryByRole('complementary', { name: t('inspector.label') });
  expect(inspector()).toBeInTheDocument();
  expect(new URLSearchParams(window.location.search).get('file')).toBe('row-2');
  await user.selectOptions(screen.getByRole('combobox', { name: t('workflow.steps') }), '1');
  expect(inspector()).not.toBeInTheDocument();
  expect(new URLSearchParams(window.location.search).get('file')).toBeNull();
  act(() => window.history.back());
  await waitFor(() => expect(inspector()).toBeInTheDocument());
  expect(new URLSearchParams(window.location.search).get('step')).toBe('2');
  expect(new URLSearchParams(window.location.search).get('file')).toBe('row-2');
});

it('opens the selected child’s settings, attempts and statistics from a terminal run', async () => {
  const scan = step(1, 'scan', 'finished');
  const tag = step(2, 'tag', 'cancelled', { failed: 1, recovery: 'restart' });
  const archive = step(3, 'archive_music', 'queued');
  const { start, api } = assemble([scan, { ...tag, cancelled_with_run: true }, archive], {
    state: 'cancelled', can_resume: true, recovery: 'restart',
  }, {
    attempts: {
      [tag.job.id]: [
        { number: 1, reason: 'initial', started_at: 1000 },
        { number: 2, reason: 'service_restarted', started_at: 2000 },
        { number: 3, reason: 'task_retry', started_at: 3000 },
        { number: 4, reason: 'task_resumed', started_at: 4000 },
        { number: 5, reason: 'user_continued', started_at: null },
      ],
    },
  });
  const resumes = vi.spyOn(api, 'resumeJob');
  const attempts = vi.spyOn(api, 'getJobAttempts');
  const user = userEvent.setup();
  start();

  expect(await screen.findByText(t('workflow.notRun'))).toBeInTheDocument();
  await user.click(results().getByRole('button', { name: t('workflow.stepDetails') }));
  const panel = within(await screen.findByRole('complementary', { name: t('inspector.label') }));
  expect(await panel.findByText(t('workflow.attemptReason.service_restarted'))).toBeInTheDocument();
  expect(await panel.findByText('Automatic retry')).toBeInTheDocument();
  expect(await panel.findByText('Resumed after waiting')).toBeInTheDocument();
  expect(await panel.findByText(t('workflow.attemptReason.user_continued'))).toBeInTheDocument();
  expect(panel.getByText(t('workflow.attemptPending'))).toBeInTheDocument();
  expect(panel.getByText(t('jobControl.statistics'))).toBeInTheDocument();
  expect(attempts).toHaveBeenCalledWith(tag.job.id, expect.any(AbortSignal));

  expect(screen.getByText(t('workflow.restartStep', { step: workflowStepLabel(t, tag) }))).toBeVisible();
  await user.click(screen.getByRole('button', { name: t('workflow.continueRun') }));
  expect(resumes).toHaveBeenCalledExactlyOnceWith(runId);
});

it('rechecks a conflicted step cancellation and confirms the new scope consequences', async () => {
  const tag = step(1, 'tag', 'waiting');
  const scan = step(2, 'scan', 'queued');
  const archive = step(3, 'archive_music', 'queued');
  const { start, api, parent, summary } = assemble([tag, scan, archive]);
  const first = { scope: 'step', step_id: tag.job.id, recovery: 'resume' } as const;
  const changed = { scope: 'step', step_id: scan.job.id, recovery: 'restart' } as const;
  const preview = vi.spyOn(api, 'getCancelPreview').mockResolvedValueOnce(first).mockResolvedValue(changed);
  const cancel = vi.spyOn(api, 'cancelJob')
    .mockImplementationOnce(async () => {
      summary.steps = [
        { ...tag, job: { ...tag.job, state: 'finished', result: 'succeeded' } },
        { ...scan, job: { ...scan.job, state: 'running' } },
        archive,
      ];
      throw new ApiError(409, 'cancel_preview_changed', 'Preview changed');
    })
    .mockImplementationOnce(async () => {
      summary.steps = [
        { ...tag, job: { ...tag.job, state: 'finished', result: 'succeeded' } },
        { ...scan, job: { ...scan.job, state: 'cancelled' } },
        { ...archive, job: { ...archive.job, state: 'running' } },
      ];
      return parent;
    });
  const user = userEvent.setup();
  start();
  await screen.findByRole('navigation', { name: t('workflow.steps') });
  await cancelMenu(user, 'step');

  const dialog = within(await screen.findByRole('dialog', { name: t('workflow.cancelStep') }));
  expect(dialog.getByText(t('workflow.cancelPreviewChanged'))).toBeVisible();
  expect(dialog.getByText(t('workflow.cancelStepRestart', { step: workflowStepLabel(t, scan) }))).toBeVisible();
  expect(dialog.getByText(t('workflow.cancelStepEffect'))).toBeVisible();
  expect(preview.mock.calls).toEqual([[runId, 'step'], [runId, 'step']]);
  expect(cancel.mock.calls).toEqual([[runId, { scope: 'step', confirmation: first }]]);
  await user.click(dialog.getByRole('button', { name: t('jobControl.confirmCancel') }));

  expect(cancel.mock.calls[1]).toEqual([runId, { scope: 'step', confirmation: changed }]);
  expect(await results().findByRole('heading', { name: workflowStepLabel(t, archive) })).toBeVisible();
  const nav = within(screen.getByRole('navigation', { name: t('workflow.steps') }));
  expect(nav.getByText(workflowStepLabel(t, scan)).closest('a')).toHaveTextContent(t('jobStatus.cancelled'));
  expect(nav.getByText(workflowStepLabel(t, archive)).closest('a')).toHaveTextContent(t('jobStatus.running'));
});

it('previews a compact whole-run cancellation and names both the interrupted and unstarted steps', async () => {
  const scan = step(1, 'scan', 'running');
  const tag = step(2, 'tag', 'queued');
  const { start, api } = assemble([scan, tag]);
  const preview = { scope: 'run', step_id: scan.job.id, recovery: 'restart' } as const;
  vi.spyOn(api, 'getCancelPreview').mockResolvedValue(preview);
  const cancel = vi.spyOn(api, 'cancelJob');
  const user = userEvent.setup();
  start('', '/');
  const queue = within(await screen.findByRole('region', { name: t('jobControl.queue') }));
  await user.click(await queue.findByRole('button', { name: t('workflow.cancelRun') }));

  const dialog = within(await screen.findByRole('dialog', { name: t('workflow.cancelRun') }));
  expect(await dialog.findByText(t('workflow.cancelRestart', { step: workflowStepLabel(t, scan) }))).toBeVisible();
  expect(dialog.getByText(workflowStepLabel(t, tag))).toBeVisible();
  expect(cancel).not.toHaveBeenCalled();
  await user.click(dialog.getByRole('button', { name: t('jobControl.confirmCancel') }));
  expect(cancel).toHaveBeenCalledExactlyOnceWith(runId, { scope: 'run', confirmation: preview });
});

it('uses selected child file IDs and the current tagging preferences for a new job', async () => {
  const tag = step(1, 'tag', 'finished', {
    result: 'failed',
    failed: 1,
    tagging: { ...defaultTaggingOptions(['discogs']), overwrite: true },
  });
  const row = makeJobFile(6, {}, { status: 'failed', reason: 'tag_failed' });
  const { start, created } = assemble([tag, step(2, 'scan', 'finished')], { state: 'finished', result: 'partially_failed' }, {
    items: { [tag.job.id]: [row] },
    jobConfigurations: [{ directory: 'Inbox', config: { kind: 'tag', tagging: defaultTaggingOptions(['musicbrainz']) } }],
  });
  const user = userEvent.setup();
  start('?step=1');
  await screen.findByRole('region', { name: t('workflow.stepResults') });
  const all = await results().findByRole('checkbox', { name: t('fileList.selectMatching') });
  await waitFor(() => expect(all).toBeEnabled());
  await user.click(all);
  const bar = within(await screen.findByRole('region', { name: t('selection.barLabel') }));
  const tagFiles = bar.queryByRole('button', { name: t('selection.tagFromSources') });
  if (tagFiles) {
    await user.click(tagFiles);
  } else {
    await user.click(bar.getByRole('button', { name: t('selection.more') }));
    await user.click(await screen.findByRole('menuitem', { name: t('selection.tagFromSources'), hidden: true }));
  }
  await user.click(await screen.findByRole('button', { name: t('newJob.submit.tag') }));
  await waitFor(() => expect(created[0]).toMatchObject({
    kind: 'tag',
    selection: { mode: 'files', ids: [row.file_id] },
    remember_configuration: true,
    tagging: defaultTaggingOptions(['musicbrainz']),
  }));
});
