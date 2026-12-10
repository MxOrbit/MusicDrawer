import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { createFakeApi, makeJob, type FakeApiState } from '../../test/fakeApi';

function mount(state: FakeApiState, path = '/') {
  window.history.replaceState(null, '', path);
  const { api } = createFakeApi(state);
  return {
    api,
    renderApp: () => render(<Providers api={api}><App /></Providers>),
  };
}

describe('global job queue', () => {
  it('opens on Folder Automation and takes a scheduled job to the shared results', async () => {
    const user = userEvent.setup();
    const { renderApp } = mount({
      jobs: [
        makeJob({ id: 'scheduled', directory: 'Incoming', unchanged: 4, origin: { source_id: 'source-1', trigger: 'schedule' } }),
        makeJob({ id: 'manual', kind: 'rename', updated: 2 }),
      ],
      items: {},
    }, '/?view=sources&reason=read_failed');
    renderApp();
    expect(screen.getByRole('button', { name: 'Folder Automation' })).toHaveAttribute('aria-current', 'page');
    await user.click(screen.getByRole('button', { name: 'Job queue' }));

    const queue = await screen.findByRole('dialog', { name: 'Job queue' });
    expect(await within(queue).findByText(/Daily schedule/)).toBeInTheDocument();
    expect(within(queue).getByText(/Manual run/)).toBeInTheDocument();
    expect(within(queue).getByText('4 files processed')).toBeInTheDocument();
    await user.click(within(queue).getByRole('button', { name: /Incoming/ }));

    await waitFor(() => expect(queue).not.toBeInTheDocument());
    const params = new URLSearchParams(window.location.search);
    expect(params.get('job')).toBe('scheduled');
    expect(params.get('view')).toBeNull();
    expect(params.get('reason')).toBeNull();
    expect(screen.getByText('Daily schedule on source /Incoming')).toBeInTheDocument();
    expect(screen.getByRole('heading', { name: 'Library scan' })).toHaveFocus();
  });

  it('shows immediate cancellation of a queued job without a draining message', async () => {
    const user = userEvent.setup();
    const { renderApp } = mount({ jobs: [makeJob({ status: 'queued' })], items: {} });
    renderApp();

    await user.click(await screen.findByRole('button', { name: 'Job queue (1 active)' }));
    const queue = within(await screen.findByRole('dialog', { name: 'Job queue' }));
    await user.click(queue.getByRole('button', { name: 'Cancel job' }));
    await user.click(queue.getByRole('button', { name: 'Confirm cancellation' }));
    expect(await queue.findByText('Cancelled')).toBeInTheDocument();
    expect(queue.queryByText('Cancellation requested')).not.toBeInTheDocument();
  });

  it('keeps a draining run active after confirmation and preserves the acknowledgement across navigation', async () => {
    const user = userEvent.setup();
    const running = makeJob({ status: 'running', kind: 'tag', updated: 2 });
    const state: FakeApiState = { jobs: [running], items: {} };
    const { api, renderApp } = mount(state);
    const cancel = vi.spyOn(api, 'cancelJob').mockResolvedValue(running);
    renderApp();

    await user.click(await screen.findByRole('button', { name: 'Job queue (1 active)' }));
    const queue = await screen.findByRole('dialog', { name: 'Job queue' });
    await user.click(within(queue).getByRole('button', { name: 'Cancel job' }));
    expect(cancel).not.toHaveBeenCalled();
    await user.click(within(queue).getByRole('button', { name: 'Confirm cancellation' }));
    expect(cancel).toHaveBeenCalledExactlyOnceWith(running.id);
    expect(await within(queue).findByText('Cancellation requested')).toBeInTheDocument();
    expect(within(queue).getByText('Running')).toBeInTheDocument();
    expect(within(queue).queryByText('Cancelled')).not.toBeInTheDocument();

    await user.click(within(queue).getByRole('button', { name: /Tag files/ }));
    await waitFor(() => expect(queue).not.toBeInTheDocument());
    expect(await screen.findByText('Cancellation requested')).toBeInTheDocument();

    state.jobs = [{ ...running, status: 'cancelled' }];
    expect(await screen.findByText('Cancelled', {}, { timeout: 4500 })).toBeInTheDocument();
    expect(screen.queryByText('Cancellation requested')).not.toBeInTheDocument();
    expect(await screen.findByRole('button', { name: 'Job queue' })).toBeInTheDocument();
  }, 10_000);

  it('shows provider waits, file waits, request failures and partial tag fields in the run', async () => {
    const user = userEvent.setup();
    const job = makeJob({ kind: 'tag', status: 'running', updated: 1 });
    const { api, renderApp } = mount({ jobs: [job], items: {} }, `/?job=${job.id}`);
    const stats = await api.getJobStats(job.id);
    vi.spyOn(api, 'getJobStats').mockResolvedValue({
      ...stats,
      provider_waiting: [{ provider: 'musicbrainz', resume_at: job.created_at + 600_000, count: 1, paths: ['Inbox/wait.flac'] }],
      file_waiting: { count: 2, paths: ['Inbox/writing.flac'] },
      providers: [{
        provider: 'discogs', requests: 4, failures: 3, consecutive_failures: 2, rate_limited: 1,
        request_ms: 200, rate_wait_ms: 500, average_request_ms: 50,
        last_failure: { reason: 'timeout', at: job.created_at, path: 'Inbox/timeout.flac' },
        failure_path_count: 1, failure_paths: ['Inbox/timeout.flac'],
      }],
      partial_tag_files: 1,
      updated_fields: { title: 1 },
      remaining_fields: { artwork: 1 },
    });
    renderApp();

    const region = within(await screen.findByRole('region', { name: 'Run statistics' }));
    expect(await region.findByText(/MusicBrainz is rate limited/)).toHaveTextContent('waiting files (1)');
    expect(region.getByText('Waiting for files to become available (2)')).toBeInTheDocument();
    const [providerPaths, filePaths] = region.getAllByText('Affected paths');
    await user.click(providerPaths!);
    await user.click(filePaths!);
    expect(region.getByText('Inbox/wait.flac')).toBeVisible();
    expect(region.getByText('Inbox/writing.flac')).toBeVisible();
    expect(region.getByText('More paths (1)')).toBeInTheDocument();

    await user.click(region.getByText('Discogs'));
    expect(region.getByText(/Last failure Request timed out/)).toHaveTextContent('Inbox/timeout.flac');
    expect(region.getByText('Consecutive failures')).toBeVisible();
    expect(region.getByText('Partially updated files (1)')).toBeInTheDocument();
    expect(region.getByText('Fields updated')).toBeInTheDocument();
    expect(region.getByText('Fields still missing')).toBeInTheDocument();
  });

  it('labels work waits and exposes the affected paths in the global queue', async () => {
    const user = userEvent.setup();
    const job = makeJob({ kind: 'rename', status: 'running' });
    const blocker = makeJob({ id: 'tag', kind: 'tag', status: 'running' });
    const { api, renderApp } = mount({ jobs: [job, blocker], items: {} });
    const stats = await api.getJobStats(job.id);
    const blockerStats = await api.getJobStats(blocker.id);
    vi.spyOn(api, 'getJobStats').mockImplementation(async id => id === blocker.id ? blockerStats : ({
      ...stats,
      work_waiting: [
        { reason: 'waiting_for_tags', count: 1, paths: [{ path: 'Inbox/tags.flac', missing_fields: ['album', 'track'] }] },
        { reason: 'write_grace', count: 1, paths: [{ path: 'Inbox/grace.flac', missing_fields: [] }] },
        { reason: 'waiting_for_task', count: 1, paths: [{ path: 'Inbox/Release folder', missing_fields: [] }] },
      ],
    }));
    renderApp();

    await user.click(await screen.findByRole('button', { name: 'Job queue (2 active)' }));
    const queue = within(await screen.findByRole('dialog', { name: 'Job queue' }));
    expect(await queue.findByText('Waiting for Album and Track number (1)')).toBeInTheDocument();
    expect(queue.getByText('Waiting for the write grace period (1)')).toBeInTheDocument();
    expect(queue.getByText('Waiting for files held by another operation (1)')).toBeInTheDocument();
    for (const summary of queue.getAllByText('Affected paths')) await user.click(summary);
    expect(queue.getByText('Inbox/tags.flac')).toBeVisible();
    expect(queue.getByText('Inbox/grace.flac')).toBeVisible();
    expect(queue.getByText('Inbox/Release folder')).toBeVisible();
  });
});
