import { render, screen } from '@testing-library/react';
import { expect, it } from 'vitest';
import type { Job } from '../../api/types';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { createFakeApi, makeJob, makeQueueNode } from '../../test/fakeApi';
import { JobStateLine } from './JobStateLine';

const { api } = createFakeApi({ jobs: [], items: {} });
const view = (job: Job, compact = true) => <Providers api={api}><JobStateLine job={job} compact={compact} /></Providers>;

it('keeps the original result count in the page and highlights failures only in the queue', () => {
  const job = makeJob({ kind: 'archive_music', failed: 1, result: 'partially_failed' });
  const { rerender } = render(view(job, false));
  expect(screen.getByText('1 result')).toBeVisible();
  rerender(view(job));
  expect(screen.getByText(/1 result · 1 failure/)).toBeVisible();
});

it.each(['cleanup_operation', 'deletion'] as const)('never borrows parent results or recovery for %s', (operation) => {
  const job = makeJob({ state: 'cancelled', can_resume: true, recovery: 'resume', failed: 4 });
  const node = makeQueueNode(job, { [operation]: true, state: 'finished', result: 'succeeded' });
  render(
    <Providers api={api}>
      <section aria-label="Operation"><JobStateLine job={job} node={node} compact /></section>
    </Providers>,
  );
  expect(screen.getByRole('region', { name: 'Operation' })).toBeEmptyDOMElement();
});

it('distinguishes restarting a cancelled scan from continuing unfinished work and reporting a failure', () => {
  const cancelled = makeJob({ kind: 'scan', state: 'cancelled', can_resume: true, recovery: 'restart' });
  const { rerender } = render(view(cancelled));
  expect(screen.getByText(appI18n.t('workflow.restartScanHint'))).toBeVisible();
  rerender(view(makeJob({ kind: 'tag', state: 'cancelled', can_resume: true, recovery: 'resume' })));
  expect(screen.getByText(appI18n.t('jobState.resume'))).toBeVisible();
  rerender(view(makeJob({ kind: 'tag', result: 'failed', reason: 'read_failed' })));
  expect(screen.getByText(appI18n.t('reasons.read_failed'))).toBeVisible();
});
