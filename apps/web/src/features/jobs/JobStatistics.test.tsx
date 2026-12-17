import { act, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import { Providers } from '../../app/Providers';
import { createFormatters } from '../../i18n/format';
import { appI18n } from '../../i18n';
import { createFakeApi, makeJob } from '../../test/fakeApi';
import { JobStatisticsPanel } from './JobStatistics';

afterEach(async () => {
  await act(() => appI18n.changeLanguage('en'));
});

it('refreshes a cancelled sender until its last shared response is recorded', async () => {
  const job = makeJob({ kind: 'tag', state: 'cancelled' });
  const { api } = createFakeApi({ jobs: [job], items: {} });
  const stats = await api.getJobStats(job.id);
  const getStats = vi.spyOn(api, 'getJobStats')
    .mockResolvedValueOnce({ ...stats, stats_pending: true })
    .mockResolvedValue({ ...stats, stats_pending: false });
  vi.useFakeTimers();
  try {
    const { unmount } = render(<Providers api={api}><JobStatisticsPanel job={job} /></Providers>);
    const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
    await advance(100);
    expect(getStats).toHaveBeenCalledTimes(1);
    await advance(4_000);
    expect(getStats).toHaveBeenCalledTimes(2);
    await advance(10_000);
    expect(getStats).toHaveBeenCalledTimes(2);
    unmount();
  } finally {
    vi.useRealTimers();
  }
});

it('gives the localized sample count its own element and preserves keyboard toggling', async () => {
  await appI18n.changeLanguage('zh-CN');
  const user = userEvent.setup();
  const started = Date.UTC(2026, 11, 11, 2, 14);
  const finished = started + 243_000;
  const job = makeJob({ kind: 'scan', unchanged: 6686 });
  const { api } = createFakeApi({ jobs: [job], items: {} });
  const stats = await api.getJobStats(job.id);
  vi.spyOn(api, 'getJobStats').mockResolvedValue({
    ...stats,
    started_at: started,
    finished_at: finished,
    queued_ms: 150,
    duration_ms: 243_000,
    average_file_ms: 460,
    timed_files: 6686,
    stages: { ...stats.stages, read_ms: 2_170_000 },
  });
  render(<Providers api={api}><JobStatisticsPanel job={job} /></Providers>);
  const toggle = screen.getByRole('button', { name: appI18n.t('jobControl.statistics') });
  const details = document.getElementById(toggle.getAttribute('aria-controls')!);
  const expanded = within(details!);
  const cumulative = appI18n.t('jobControl.cumulativeTime');
  expect(toggle).toHaveAttribute('aria-expanded', 'false');
  expect(expanded.queryByRole('heading', { name: cumulative })).not.toBeInTheDocument();
  expect(await screen.findByText('04:03')).toBeVisible();

  toggle.focus();
  await user.keyboard('{Enter}');
  expect(toggle).toHaveAttribute('aria-expanded', 'true');
  expect(expanded.getByRole('heading', { name: cumulative })).toBeVisible();
  const sample = expanded.getByText('统计 6,686 个文件');
  expect(sample.parentElement).toBe(expanded.getByText('0.46秒').closest('dd'));
  expect(expanded.getByText('04:03')).toBeVisible();
  expect(expanded.getByText('36:10')).toBeVisible();
  const format = createFormatters('zh-CN');
  expect(expanded.getByText(format.dateTime(started))).toHaveAttribute('datetime', new Date(started).toISOString());
  expect(expanded.getByText(format.dateTime(finished))).toHaveAttribute('datetime', new Date(finished).toISOString());

  await user.keyboard(' ');
  expect(toggle).toHaveAttribute('aria-expanded', 'false');
  expect(toggle).toHaveFocus();
  expect(expanded.queryByRole('heading', { name: cumulative })).not.toBeInTheDocument();
  expect(screen.queryByText('统计 6,686 个文件')).not.toBeInTheDocument();
});

it('omits the sample note when no files were timed and shows only available timestamps', async () => {
  const job = makeJob({ kind: 'scan', state: 'running' });
  const { api } = createFakeApi({ jobs: [job], items: {} });
  const stats = await api.getJobStats(job.id);
  vi.spyOn(api, 'getJobStats').mockResolvedValue({ ...stats, started_at: job.created_at });
  render(<Providers api={api}><JobStatisticsPanel job={job} /></Providers>);

  expect(await screen.findByText('Started')).toBeVisible();
  expect(screen.queryByText('Finished')).not.toBeInTheDocument();
  expect(screen.getByText('Files processed')).toBeVisible();
  expect(screen.queryByText('Albums processed')).not.toBeInTheDocument();
  expect(screen.queryByText('Network requests')).not.toBeInTheDocument();
  expect(screen.queryByText('Cache hits')).not.toBeInTheDocument();
  expect(screen.getByText('Average time per file').nextElementSibling).toHaveTextContent(/^—$/);
});

it('labels a single measured file without plural wording tied to the count', async () => {
  const job = makeJob({ kind: 'scan', state: 'running' });
  const { api } = createFakeApi({ jobs: [job], items: {} });
  const stats = await api.getJobStats(job.id);
  vi.spyOn(api, 'getJobStats').mockResolvedValue({ ...stats, average_file_ms: 400, timed_files: 1 });
  render(<Providers api={api}><JobStatisticsPanel job={job} /></Providers>);

  expect(await screen.findByText('Files measured: 1')).toBeVisible();
});

it('shows the recorded cause of a file stuck checking an earlier operation, inside the affected paths, once', async () => {
  const job = makeJob({ kind: 'archive_music', state: 'running' });
  const { api } = createFakeApi({ jobs: [job], items: {} });
  const stats = await api.getJobStats(job.id);
  vi.spyOn(api, 'getJobStats').mockResolvedValue({
    ...stats,
    work_waiting: [{
      reason: 'reconciling',
      count: 1,
      paths: [{ path: 'Inbox/a.flac', missing_fields: [], diagnostic: { stage: 'verify', message: 'stat Library/a.flac: Input/output error (os error 5)' } }],
    }],
  });
  const { unmount } = render(<Providers api={api}><JobStatisticsPanel job={job} /></Providers>);
  expect(await screen.findByText('Checking the result of an earlier operation (1)')).toBeInTheDocument();
  expect(screen.queryByText('Waiting for files held by another operation (1)')).not.toBeInTheDocument();
  expect(screen.getByText(/Verifying/)).toBeInTheDocument();
  expect(screen.getAllByText('stat Library/a.flac: Input/output error (os error 5)')).toHaveLength(1);
  unmount();
});

it('shows archive work units and usage with the request service breakdown', async () => {
  const user = userEvent.setup();
  const job = makeJob({ kind: 'archive_music' });
  const { api } = createFakeApi({ jobs: [job], items: {} });
  const stats = await api.getJobStats(job.id);
  vi.spyOn(api, 'getJobStats').mockResolvedValue({
    ...stats,
    processed_files: 12,
    processed_albums: 1,
    network_requests: 2,
    cache_hits: 4,
    shared_requests: 11,
    associations: 5,
    providers: [
      {
        provider: 'musicbrainz', requests: 1, cache_hits: 3, shared_requests: 11, associations: 5,
        failures: 0, average_request_ms: 32, request_ms: 32, rate_wait_ms: 42, rate_limited: 0,
        consecutive_failures: 0, failure_path_count: 0, failure_paths: [],
      },
      {
        provider: 'cover_art', requests: 1, cache_hits: 1, shared_requests: 0, associations: 0,
        failures: 1, average_request_ms: 80, request_ms: 80, rate_wait_ms: 0, rate_limited: 0,
        consecutive_failures: 1, failure_path_count: 1, failure_paths: ['Inbox/Track.flac'],
        last_failure: { at: job.created_at, path: 'Inbox/Track.flac', reason: 'http_503' },
      },
    ],
  });
  render(<Providers api={api}><JobStatisticsPanel job={job} /></Providers>);

  expect(await screen.findByText('Files processed')).toBeVisible();
  await user.click(screen.getByRole('button', { name: 'Run statistics' }));
  expect(screen.getByText('Files processed').nextElementSibling).toHaveTextContent(/^12$/);
  expect(screen.getByText('Albums processed').nextElementSibling).toHaveTextContent(/^1$/);
  expect(screen.getByText('Distinct verified physical output album folders.')).toBeVisible();
  expect(screen.getAllByText('Network requests')[0]!.nextElementSibling).toHaveTextContent(/^2$/);
  expect(screen.getAllByText('In-flight requests shared')[0]!.nextElementSibling).toHaveTextContent(/^11$/);

  const mb = within(screen.getByRole('region', { name: 'MusicBrainz' }));
  expect(mb.getByText('Network requests').nextElementSibling).toHaveTextContent(/^1$/);
  expect(mb.getByText('Cache hits').nextElementSibling).toHaveTextContent(/^3$/);
  expect(mb.getByText('Average request time').nextElementSibling).toBeVisible();
  const cover = within(screen.getByRole('region', { name: 'Cover Art Archive' }));
  expect(cover.getByText('Request failures').nextElementSibling).toHaveTextContent(/^1$/);
  expect(cover.getByText(/HTTP error 503/)).not.toBeVisible();
  await user.click(cover.getByText('Request and failure details'));
  expect(cover.getByText(/HTTP error 503/)).toBeVisible();
});

it.each([23, 0])('keeps %i known network requests when other counters are incomplete', async (requests) => {
  const job = makeJob({ kind: 'archive_music', state: 'running' });
  const { api } = createFakeApi({ jobs: [job], items: {} });
  const stats = await api.getJobStats(job.id);
  vi.spyOn(api, 'getJobStats').mockResolvedValue({
    ...stats, usage_complete: false, processed_files: 12, processed_albums: 0, network_requests: requests, cache_hits: 1,
  });
  render(<Providers api={api}><JobStatisticsPanel job={job} /></Providers>);

  expect(await screen.findByText(/Usage data is incomplete for this run/)).toBeVisible();
  expect(screen.getByText('Network requests').nextElementSibling).toHaveTextContent(new RegExp(`^${requests}$`));
  expect(screen.getByText('Cache hits').nextElementSibling).toHaveTextContent(/^1$/);
  expect(screen.getByText('In-flight requests shared').nextElementSibling).toHaveTextContent(/^—$/);
  expect(screen.getByText('Albums processed').nextElementSibling).toHaveTextContent(/^—$/);
  expect(screen.getByText('Album count was not recorded.')).toBeVisible();
});
