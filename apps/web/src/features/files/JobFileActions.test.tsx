import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { expect, it, vi } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { createFakeApi, makeJob, makeJobFile } from '../../test/fakeApi';
import { jobView, ViewStore, ViewStoreContext } from '../console/viewStore';

const rows = [
  makeJobFile(1, {}, { status: 'failed', reason: 'read_failed', missing: [] }),
  makeJobFile(2, {}, { reason: 'archive_dependency_failed', missing: [] }),
  makeJobFile(3, {}, { reason: 'recovery_unavailable', missing: [] }),
];

function renderJob(kind: 'archive_music' | 'tag' | 'find_duplicates' = 'archive_music', items = [...rows]) {
  const store = new ViewStore(null);
  const fake = createFakeApi({
    jobs: [makeJob({ kind, result: 'partially_failed' })],
    items: { 'job-1': items },
  });
  window.history.replaceState(null, '', '/jobs/job-1');
  render(
    <ViewStoreContext.Provider value={store}>
      <Providers api={fake.api}><App /></Providers>
    </ViewStoreContext.Provider>,
  );
  return { ...fake, store };
}

async function selectFile(user: ReturnType<typeof userEvent.setup>, index: number) {
  await user.click(await screen.findByRole('checkbox', { name: `Select track-000${index}.flac` }));
}

async function openRetry(user: ReturnType<typeof userEvent.setup>) {
  const bar = await screen.findByRole('region', { name: 'Actions for selected files' });
  const button = within(bar).queryByRole('button', { name: /^Retry selected files \(\d+\)$/ });
  if (button) {
    await user.click(button);
    return;
  }
  await user.click(within(bar).getByRole('button', { name: 'More' }));
  await user.click(await screen.findByRole('menuitem', { name: /^Retry selected files \(\d+\)$/, hidden: true }));
}

it('switches issues exclusively using server counts and retains search and checked IDs', async () => {
  const user = userEvent.setup();
  const { itemRequests, store } = renderJob();
  const search = await screen.findByRole('searchbox');
  await user.type(search, 'track');
  expect(screen.queryByRole('combobox', { name: 'Filter by issue' })).not.toBeInTheDocument();
  await user.dblClick(await screen.findByRole('checkbox', { name: /^Failed 1/ }));
  await waitFor(() => expect(itemRequests.at(-1)?.query).toMatchObject({ outcomes: ['failed'], q: 'track' }));
  await selectFile(user, 1);
  await user.dblClick(screen.getByRole('checkbox', { name: /^Blocked by related files 1/ }));
  await waitFor(() => expect(itemRequests.at(-1)?.query).toMatchObject({ outcomes: ['blocked'], q: 'track' }));
  await selectFile(user, 2);
  await user.dblClick(screen.getByRole('checkbox', { name: /^Needs manual review 1/ }));
  await waitFor(() => expect(itemRequests.at(-1)?.query).toMatchObject({ outcomes: ['needs_review'], q: 'track' }));
  await selectFile(user, 3);
  expect(await screen.findByRole('checkbox', { name: 'Select track-0003.flac' })).toBeChecked();
  expect(store.read(jobView('job-1')).selected).toEqual(['file-1', 'file-2', 'file-3']);
  expect(screen.queryByRole('button', { name: /^Retry selected files \(\d+\)$/ })).not.toBeInTheDocument();
});

it('removes only the outcome restriction when a reason conflicts with it', async () => {
  const user = userEvent.setup();
  const { store, itemRequests, api } = renderJob();
  const reasonRequests = vi.spyOn(api, 'getReasonCounts');
  const view = jobView('job-1');
  await user.type(await screen.findByRole('searchbox'), 'track');
  await waitFor(() => expect(itemRequests.at(-1)?.query.q).toBe('track'));
  reasonRequests.mockClear();
  await user.dblClick(await screen.findByRole('checkbox', { name: /^Failed 1/ }));
  await waitFor(() => expect(itemRequests.at(-1)?.query).toMatchObject({ outcomes: ['failed'], q: 'track' }));
  await selectFile(user, 1);
  const picker = screen.getByRole('combobox', { name: 'Filter by reason' }) as HTMLSelectElement;
  await waitFor(() => expect(picker.querySelector('option[value="archive_dependency_failed"]')?.textContent).toMatch(/\(0\)$/));
  expect(picker.querySelector('option[value="read_failed"]')?.textContent).toMatch(/\(1\)$/);
  await user.selectOptions(picker, 'archive_dependency_failed');
  const expand = await screen.findByRole('button', { name: appI18n.t('outcome.removeRestriction') });
  expect(reasonRequests.mock.calls.map(([, , query]) => query)).toEqual([
    { outcomes: ['failed'], q: 'track', conditions: [] },
  ]);
  expect(picker.selectedOptions[0]?.textContent).toMatch(/\(0\)$/);
  await user.click(expand);
  expect(await screen.findByRole('button', { name: 'View track-0002.flac' })).toBeVisible();
  expect(store.read(view)).toMatchObject({
    outcomes: 'all', reason: 'archive_dependency_failed', search: 'track', selected: ['file-1'],
  });
});

it('shows read files on the duplicate files tab without changing an explicit filter', async () => {
  const user = userEvent.setup();
  const { itemRequests } = renderJob('find_duplicates', [
    makeJobFile(1, {}, { status: 'unchanged', reason: null, missing: [] }),
    makeJobFile(2, {}, { status: 'failed', reason: 'read_failed', missing: [] }),
  ]);
  await user.click(await screen.findByRole('radio', { name: appI18n.t('inspector.files') }));
  expect(await screen.findByRole('button', { name: 'View track-0001.flac' })).toBeVisible();
  expect(itemRequests.at(-1)?.query.outcomes).toContain('unchanged');
  await user.dblClick(await screen.findByRole('checkbox', { name: /^Failed 1/ }));
  await waitFor(() => expect(itemRequests.at(-1)?.query.outcomes).toEqual(['failed']));
  await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0001.flac' })).not.toBeInTheDocument());
});

it.each(['archive_music', 'tag', 'find_duplicates'] as const)('submits the standard %s form with the exact validated IDs', async (kind) => {
  const user = userEvent.setup();
  const retryRows = kind === 'find_duplicates'
    ? [rows[0]!, makeJobFile(2, {}, { status: 'failed', reason: 'read_failed', missing: [] })]
    : [...rows];
  const { api, created, store } = renderJob(kind, retryRows);
  const preflight = vi.spyOn(api, 'validateRetrySelection');
  if (kind === 'find_duplicates') await user.click(await screen.findByRole('radio', { name: appI18n.t('inspector.files') }));
  await selectFile(user, 1);
  const ids = kind === 'find_duplicates' ? ['file-1', 'file-2'] : ['file-1'];
  if (kind === 'find_duplicates') await selectFile(user, 2);
  await openRetry(user);
  const panel = within(await screen.findByRole('complementary', { name: 'Inspector' }));
  await waitFor(() => expect(panel.getByText('Review selected files')).toBeVisible());
  await user.click(panel.getByText('Review selected files'));
  expect(panel.getByText('Inbox/track-0001.flac')).toBeVisible();
  expect(created).toEqual([]);
  expect(preflight).toHaveBeenCalledWith('job-1', ids, expect.any(AbortSignal));

  // A closed scope is not replaced when the original view's selection changes.
  const changed = kind === 'find_duplicates' ? ['file-1'] : ['file-1', 'file-2'];
  act(() => store.update(jobView('job-1'), { selected: changed }));
  await user.click(panel.getByRole('button', {
    name: appI18n.t(kind === 'archive_music' ? 'musicArchive.submit' : `newJob.submit.${kind}`),
  }));
  await waitFor(() => expect(created).toMatchObject([{
    kind, directory: '', selection: { mode: 'retry_items', job_id: 'job-1', ids },
  }]));
  expect(created[0]).not.toHaveProperty('remember_configuration');
  await expect(api.getJobConfiguration({ kind, directory: 'Inbox' })).resolves.toEqual({ config: null });
  expect(store.read(jobView('job-1')).selected).toEqual(changed);
  expect(window.location.pathname).toBe('/jobs/job-1');
});

it('keeps the original selection when the server reports a different scope', async () => {
  const user = userEvent.setup();
  const { api, created, store } = renderJob();
  vi.spyOn(api, 'validateRetrySelection').mockResolvedValue({ ids: ['file-1', 'file-2'] });
  await selectFile(user, 1);
  await openRetry(user);
  expect(await screen.findByText('The retry scope changed. Review the selected files and try again.')).toBeVisible();
  expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument();
  expect(store.read(jobView('job-1')).selected).toEqual(['file-1']);
  expect(created).toEqual([]);
});

it('drops a preflight response if the selection changed while it was in flight', async () => {
  const user = userEvent.setup();
  const { api, created, store } = renderJob();
  let finishPreflight: ((value: { ids: string[] }) => void) | undefined;
  const pending = new Promise<{ ids: string[] }>((resolve) => { finishPreflight = resolve; });
  const preflight = vi.spyOn(api, 'validateRetrySelection').mockReturnValue(pending);
  await selectFile(user, 1);
  await openRetry(user);
  expect(await screen.findByText('Checking the selected files…')).toBeVisible();
  await selectFile(user, 2);
  expect(preflight.mock.calls[0]?.[2]?.aborted).toBe(true);
  await act(async () => finishPreflight?.({ ids: ['file-1'] }));
  expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument();
  expect(store.read(jobView('job-1')).selected).toEqual(['file-1', 'file-2']);
  expect(created).toEqual([]);
});
