import { render, screen } from '@testing-library/react';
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
  expect(await screen.findByText(automatic.error)).toBeVisible();
  expect(screen.getByText(en.cleanup.reviewPathsUnavailable)).toBeVisible();
});
