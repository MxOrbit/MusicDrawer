import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import { Providers } from '../../app/Providers';
import { createFormatters } from '../../i18n/format';
import { appI18n } from '../../i18n';
import { createFakeApi, makeJob } from '../../test/fakeApi';
import { JobStatisticsPanel } from './JobStatistics';

afterEach(async () => {
  await appI18n.changeLanguage('en');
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
  expect(details).not.toBeVisible();
  expect(await screen.findByText('04:03')).toBeVisible();

  toggle.focus();
  await user.keyboard('{Enter}');
  expect(toggle).toHaveAttribute('aria-expanded', 'true');
  expect(details).toBeVisible();
  const expanded = within(details!);
  const sample = expanded.getByText('统计 6,686 个文件');
  expect(sample.parentElement).toBe(expanded.getByText('0.46秒'));
  expect(expanded.getByText('04:03')).toBeVisible();
  expect(expanded.getByText('36:10')).toBeVisible();
  const format = createFormatters('zh-CN');
  expect(expanded.getByText(format.dateTime(started))).toHaveAttribute('datetime', new Date(started).toISOString());
  expect(expanded.getByText(format.dateTime(finished))).toHaveAttribute('datetime', new Date(finished).toISOString());

  await user.keyboard(' ');
  expect(toggle).toHaveAttribute('aria-expanded', 'false');
  expect(toggle).toHaveFocus();
  expect(details).not.toBeVisible();
  expect(screen.queryByText('统计 6,686 个文件')).not.toBeInTheDocument();
});

it('omits the sample note when no files were timed and shows only available timestamps', async () => {
  const job = makeJob({ kind: 'scan', status: 'running' });
  const { api } = createFakeApi({ jobs: [job], items: {} });
  const stats = await api.getJobStats(job.id);
  vi.spyOn(api, 'getJobStats').mockResolvedValue({ ...stats, started_at: job.created_at });
  render(<Providers api={api}><JobStatisticsPanel job={job} /></Providers>);

  expect(await screen.findByText('Started')).toBeVisible();
  expect(screen.queryByText('Finished')).not.toBeInTheDocument();
  expect(screen.getByText('Average time per file').nextElementSibling).toHaveTextContent(/^—$/);
});

it('labels a single measured file without plural wording tied to the count', async () => {
  const job = makeJob({ kind: 'scan', status: 'running' });
  const { api } = createFakeApi({ jobs: [job], items: {} });
  const stats = await api.getJobStats(job.id);
  vi.spyOn(api, 'getJobStats').mockResolvedValue({ ...stats, average_file_ms: 400, timed_files: 1 });
  render(<Providers api={api}><JobStatisticsPanel job={job} /></Providers>);

  expect(await screen.findByText('Files measured: 1')).toBeVisible();
});

it('shows the recorded cause of a file stuck checking an earlier operation, inside the affected paths, once', async () => {
  const job = makeJob({ kind: 'archive_albums', status: 'running' });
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
