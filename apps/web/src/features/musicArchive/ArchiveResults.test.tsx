import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { expect, it } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import type { Job, JobFile } from '../../api/types';
import { createFakeApi, makeJob, makeJobFile } from '../../test/fakeApi';
import { jobView, ViewStore, ViewStoreContext } from '../console/viewStore';
import { musicArchive } from './en';

function results(options: Partial<Job>, rows: JobFile[]) {
  const job = makeJob({ kind: 'archive_music', directory: '', ...options });
  const store = new ViewStore(null);
  window.history.replaceState(null, '', `/jobs/${job.id}`);
  const fake = createFakeApi({ jobs: [job], items: { [job.id]: rows } });
  render(
    <ViewStoreContext.Provider value={store}>
      <Providers api={fake.api}><App /></Providers>
    </ViewStoreContext.Provider>,
  );
  return { ...fake, user: userEvent.setup(), store, view: jobView(job.id) };
}

it('filters and selects all 53 missing-tag updates even when another reason is primary', async () => {
  const rows = Array.from({ length: 105 }, (_, index) => makeJobFile(index + 1, {}, {
    status: 'updated', missing: index % 2 === 0 ? ['track'] : [], reason: index < 98 ? 'album_joined' : null,
  }));
  const { user, store, view, selectionRequests } = results({ updated: 105, missing_tags: 53 }, rows);
  const chip = await screen.findByRole('checkbox', { name: 'Missing tags 53' });
  expect(await screen.findByRole('checkbox', { name: 'Updated 105' })).toBeChecked();
  expect(screen.getByRole('button', { name: 'All results 105' })).toBeVisible();
  await user.dblClick(chip);
  await waitFor(() => expect(store.read(view).outcomes).toEqual(['missing_tags']));
  await user.click(await screen.findByRole('checkbox', { name: 'Select all matching files' }));
  await waitFor(() => expect(store.read(view).selected).toEqual(rows.filter((row) => row.result.missing.length).map((row) => row.file_id)));
  expect(selectionRequests.filter((request) => request.selectedIds === undefined)).toMatchObject([{ query: { outcomes: ['missing_tags'] } }]);
});

it('includes unchanged rows in the archive missing-tag reason and restores selected scope in details', async () => {
  const rows = [
    makeJobFile(1, {}, { status: 'unchanged', missing: ['track'], reason: 'filename_preserved' }),
    makeJobFile(2, {}, { status: 'updated', missing: [], reason: 'album_joined' }),
  ];
  const { user, store, view } = results({ selected_count: 2, unchanged: 1, updated: 1, missing_tags: 1 }, rows);
  const reason = await screen.findByRole('combobox', { name: 'Filter by reason' });
  await user.selectOptions(reason, 'missing_tags');
  expect(await screen.findByText(musicArchive.keptName)).toBeVisible();
  await user.click(screen.getByRole('checkbox', { name: 'Select all matching files' }));
  await waitFor(() => expect(store.read(view).selected).toEqual([rows[0]!.file_id]));
  await user.click(screen.getByRole('button', { name: 'Details' }));
  const details = within(await screen.findByRole('complementary', { name: 'Inspector' }));
  expect(details.getByText('2 selected files', { selector: 'dd' })).toBeVisible();
  expect(details.queryByText('Music root')).toBeNull();
});

it('offers the actual unchanged results when the default outcomes hide all files', async () => {
  const { user } = results({ unchanged: 1 }, [makeJobFile(1, {}, { status: 'unchanged', missing: [], reason: null })]);
  expect(await screen.findByText(musicArchive.onlyUnchanged)).toBeVisible();
  await user.click(screen.getByRole('button', { name: 'Show all results' }));
  expect(await screen.findByRole('button', { name: 'View track-0001.flac' })).toBeVisible();
});

it('dismisses an open selection action on a same-size swap and on clearing the list', async () => {
  const rows = [1, 2].map((index) => makeJobFile(index, {}, { status: 'updated', missing: [], reason: null }));
  const { user, store, view, created } = results({ updated: 2 }, rows);
  await user.click(await screen.findByRole('checkbox', { name: 'Select track-0001.flac' }));
  for (const selected of [['file-2'], []]) {
    const bar = within(await screen.findByRole('region', { name: 'Actions for selected files' }));
    const button = bar.queryByRole('button', { name: musicArchive.title });
    if (!button) await user.click(bar.getByRole('button', { name: 'More' }));
    await user.click(button ?? await screen.findByRole('menuitem', { name: musicArchive.title, hidden: true }));
    expect(await screen.findByText(musicArchive.selectedScope)).toBeVisible();
    act(() => store.update(view, { selected }));
    expect(screen.queryByText(musicArchive.selectedScope)).toBeNull();
  }
  expect(created).toHaveLength(0);
});
