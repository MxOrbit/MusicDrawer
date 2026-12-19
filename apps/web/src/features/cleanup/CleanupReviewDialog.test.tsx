import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { Providers } from '../../app/Providers';
import { en } from '../../i18n/en';
import { createFakeApi, makeJob, makeJobFile } from '../../test/fakeApi';
import { CleanupReviewDialog } from './CleanupReviewDialog';

const job = makeJob({
  kind: 'cleanup_scan',
  state: 'running',
  cleanup_scan: { categories: ['empty_directory'], auto_clean: ['empty_directory'] },
  reminders: { needs_review: 2, related_incomplete: 0 },
});

async function automaticReviewFixture() {
  const protectedPath = makeJobFile(1, { current: null, file_id: null }, {
    path: 'Album/Protected', actual_path: 'Album/Protected', status: 'failed', reason: 'recovery_unavailable',
  });
  const { api } = createFakeApi({ jobs: [job], items: { [job.id]: [protectedPath] } });
  const { summary } = await api.listCleanupCandidates(job.id, { limit: 1, offset: 0 });
  const automatic = {
    id: job.id, status: 'running' as const, cancel_requested: false, total: 100, processed: 3,
    cleaned: 0, failed: 1, deferred: 2, invalidated: 0, freed_bytes: 0, created_at: job.created_at,
    finished_at: null, error: 'Could not reconcile cleanup evidence',
  };
  return { api, summary, automatic };
}

it('shows automatic cleanup failures alongside protected scan paths', async () => {
  const { api, summary, automatic } = await automaticReviewFixture();
  const list = vi.spyOn(api, 'listCleanupCandidates').mockResolvedValue({
    summary: { ...summary, automatic },
    total: 1,
    items: [{
      id: 'directory', path: 'Album/Empty', kind: 'directory', status: 'failed', selectable: false,
      categories: ['empty_directory'], findings: [], member_count: 0, bytes: 0,
      modified_at: null, preview: null, link: null,
      result: { operation_id: job.id, trigger: 'automatic', outcome: 'failed', reason: 'interrupted', at: job.created_at },
    }],
  });

  render(<Providers api={api}><CleanupReviewDialog job={job} onClose={() => {}} /></Providers>);
  expect(await screen.findByText('/Album/Protected')).toBeVisible();
  expect(await screen.findByText('/Album/Empty')).toBeVisible();
  expect(list).toHaveBeenCalledWith(job.id, expect.objectContaining({ status: 'failed', reason: 'interrupted' }), expect.any(AbortSignal));
});

it('shows the available evidence when an interrupted automatic cleanup has no published item paths', async () => {
  const { api, summary, automatic } = await automaticReviewFixture();
  vi.spyOn(api, 'listJobDiagnostics').mockResolvedValue({ rows: [], snapshot: '1' });
  vi.spyOn(api, 'listCleanupCandidates').mockResolvedValue({
    summary: { ...summary, automatic: { ...automatic, status: 'interrupted', failed: 0 } },
    total: 0,
    items: [],
  });

  render(<Providers api={api}><CleanupReviewDialog job={job} onClose={() => {}} /></Providers>);
  expect((await screen.findByText(automatic.error)).closest('details')).not.toHaveAttribute('open');
  expect(screen.getByText(en.cleanup.reviewPathsUnavailable)).toBeVisible();
});

it('refreshes every path from a queued operation and allows confirmation again after another interruption', async () => {
  const scan = makeJob({ kind: 'cleanup_scan', reminders: { needs_review: 2, related_incomplete: 0 } });
  const paths = ['Album/First', 'Album/Second'];
  const rows = paths.map((path, index) => makeJobFile(index + 1, { current: null, file_id: null }, {
    path, actual_path: path, reason: 'recovery_unavailable', status: 'failed',
  }));
  const { api } = createFakeApi({
    jobs: [scan],
    items: { [scan.id]: rows },
    fileDetails: Object.fromEntries(rows.map(({ id }) =>
      [`${scan.id}/${id}`, { file_errors: [], sources: [], recovery_sources: ['manual-op'] }])),
  });
  let state: 'needs_review' | 'pending' | 'resolved' = 'needs_review';
  vi.spyOn(api, 'getCleanupRecoverySource').mockImplementation(async () => ({
    kind: 'manual_cleanup', job_id: 'original-scan', operation_id: 'manual-op', state,
  }));
  vi.spyOn(api, 'inspectCleanupOperation').mockResolvedValue([{ path: paths[0]!, workspace: null, state: 'ready' }]);
  const submit = vi.spyOn(api, 'reviewCleanupOperation').mockImplementation(async () => { state = 'pending'; });
  const rescan = vi.fn();
  render(<Providers api={api}><CleanupReviewDialog job={scan} onClose={() => {}} onRescan={rescan} /></Providers>);

  const open = () => screen.getAllByRole('button', { name: en.cleanup.recoveryGuide.handle });
  await waitFor(() => expect(open()).toHaveLength(2));
  open().forEach((button) => fireEvent.click(button));
  const confirms = await waitFor(() => {
    const buttons = screen.getAllByRole('button', { name: en.cleanup.reviewOperation });
    expect(buttons).toHaveLength(2);
    return buttons;
  });
  fireEvent.click(confirms[0]!);
  await waitFor(() => expect(screen.getAllByText(en.cleanup.recoveryGuide.pending)).toHaveLength(2));
  expect(screen.queryByRole('button', { name: en.cleanup.reviewOperation })).toBeNull();
  expect(screen.queryByRole('button', { name: en.cleanup.scanAgain })).toBeNull();
  expect(submit).toHaveBeenCalledExactlyOnceWith('original-scan', 'manual-op');

  state = 'needs_review';
  await waitFor(() => expect(screen.getAllByRole('button', { name: en.cleanup.reviewOperation })).toHaveLength(2), { timeout: 4_000 });
}, 7_000);

it('offers a rescan only after every source for the path has cleared', async () => {
  const scan = makeJob({ kind: 'cleanup_scan', reminders: { needs_review: 1, related_incomplete: 0 } });
  const item = makeJobFile(1, {}, { path: 'Album/CD1', reason: 'recovery_unavailable', status: 'failed' });
  const { api } = createFakeApi({
    jobs: [scan],
    items: { [scan.id]: [item] },
    fileDetails: { [`${scan.id}/${item.id}`]: { file_errors: [], sources: [], recovery_sources: ['first', 'second'] } },
  });
  let cleared = false;
  vi.spyOn(api, 'getCleanupRecoverySource').mockImplementation(async (_scan, operation_id) => ({
    kind: 'manual_cleanup', job_id: 'original-scan', operation_id,
    state: operation_id === 'first' || cleared ? 'resolved' : 'pending',
  }));
  const rescan = vi.fn();
  render(<Providers api={api}><CleanupReviewDialog job={scan} onClose={() => {}} onRescan={rescan} /></Providers>);
  const dialog = within(screen.getByRole('dialog'));
  expect(await dialog.findByText(en.cleanup.recoveryGuide.pending)).toBeVisible();
  expect(dialog.queryByText(en.cleanup.recoveryGuide.resolved)).toBeNull();
  expect(dialog.queryByRole('button', { name: en.cleanup.scanAgain })).toBeNull();
  cleared = true;
  const button = await dialog.findByRole('button', { name: en.cleanup.scanAgain }, { timeout: 4_000 });
  fireEvent.click(button);
  expect(rescan).toHaveBeenCalledOnce();
}, 7_000);
