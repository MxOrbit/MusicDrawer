import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { expect, it } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import type { Job, JobFile, JobFileDetails } from '../../api/types';
import { createFakeApi, makeJob, makeJobFile } from '../../test/fakeApi';
import { jobView, ViewStore, ViewStoreContext } from '../console/viewStore';
import { archiveSelectionReasons, musicArchive } from './en';

function results(options: Partial<Job>, rows: JobFile[], details: Record<string, JobFileDetails> = {}) {
  const job = makeJob({ kind: 'archive_music', directory: '', ...options });
  const store = new ViewStore(null);
  window.history.replaceState(null, '', `/jobs/${job.id}`);
  const fileDetails = Object.fromEntries(Object.entries(details).map(([row, value]) => [`${job.id}/${row}`, value]));
  const fake = createFakeApi({ jobs: [job], items: { [job.id]: rows }, fileDetails });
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

it('includes unchanged comparisons when filtering for fingerprint fallback and shows recorded contributions', async () => {
  const row = makeJobFile(1, {}, {
    status: 'unchanged', reason: 'archive_fingerprint_unavailable', missing: [],
  });
  const { user } = results({ unchanged: 1 }, [row], {
    [row.id]: {
      file_errors: [], sources: [],
      archive_selection: {
        winner: row.result.path,
        quality: 'lossless',
        fingerprint_unavailable: true,
        candidates: [{ path: 'Inbox/older.flac', evidence: 'identical_pcm' }],
        contributions: { cover: 'Inbox/older.flac' },
      },
    },
  });
  await user.selectOptions(await screen.findByRole('combobox', { name: 'Filter by reason' }), 'archive_fingerprint_unavailable');
  await user.click(await screen.findByRole('button', { name: 'View track-0001.flac' }));
  const report = within(await screen.findByRole('region', { name: musicArchive.comparison.title }));
  expect(report.getByText(`/${row.result.path}`)).toBeVisible();
  expect(report.getByText('lossless audio')).toBeVisible();
  expect(report.getByText(musicArchive.comparison.fingerprintFallback)).toBeVisible();
  expect(report.getByText(musicArchive.comparison.contributions)).toBeVisible();
  expect(report.getByText('Inbox/older.flac', { selector: 'dd' })).toBeVisible();
  expect(report.queryByRole('heading', { name: musicArchive.comparison.rejected })).toBeNull();
  expect(report.queryByRole('heading', { name: musicArchive.comparison.unapplied })).toBeNull();
});

it('shows rejected candidates and unapplied link differences with a fallback for unfamiliar codes', async () => {
  const row = makeJobFile(1, {}, {
    status: 'updated', missing: [], reason: null, links: ['Links/track-0001.flac'],
  });
  const { user } = results({ updated: 1 }, [row], {
    [row.id]: {
      file_errors: [], sources: [],
      archive_selection: {
        winner: row.result.path,
        candidates: [],
        rejected: [
          { path: 'Inbox/other-release.flac', reason: 'different_release' },
          { path: 'Inbox/unfamiliar.flac', reason: 'constructor' },
        ],
        unapplied: [
          { path: 'Inbox/other-copy.flac', difference: 'cover' },
          { path: 'Inbox/other-copy.flac', difference: 'lyrics' },
        ],
      },
    },
  });
  await user.click(await screen.findByRole('button', { name: 'View track-0001.flac' }));
  const report = within(await screen.findByRole('region', { name: musicArchive.comparison.title }));
  expect(report.getByRole('heading', { name: musicArchive.comparison.rejected })).toBeVisible();
  expect(report.getByText(musicArchive.comparison.rejectedReason.different_release)).toBeVisible();
  expect(report.getByText(musicArchive.comparison.detailsUnavailable)).toBeVisible();
  expect(report.getByRole('heading', { name: musicArchive.comparison.unapplied })).toBeVisible();
  expect(report.getByText(musicArchive.comparison.unappliedDifference.cover)).toBeVisible();
  expect(report.getByText(musicArchive.comparison.unappliedDifference.lyrics)).toBeVisible();
  expect(report.getAllByText('/Inbox/other-copy.flac')).toHaveLength(2);
});

it('offers a localized filter for an archive disposition folder conflict', async () => {
  const row = makeJobFile(1, {}, {
    status: 'failed', missing: [], reason: 'archive_disposition_directory',
  });
  const { user } = results({ failed: 1 }, [row]);
  const reason = await screen.findByRole('combobox', { name: 'Filter by reason' });
  await user.selectOptions(reason, 'archive_disposition_directory');
  expect(reason).toHaveDisplayValue(archiveSelectionReasons.archive_disposition_directory + ' (1)');
  expect(await screen.findByText(archiveSelectionReasons.archive_disposition_directory)).toBeVisible();
});

it('rechecks the selected archive rows and leaves out a copy that disappeared before duplicate handoff', async () => {
  const rows = [1, 2].map((index) => makeJobFile(index, {}, { status: 'updated', missing: [], reason: null }));
  const { user, api, created } = results({ updated: 2 }, rows);
  await user.click(await screen.findByRole('checkbox', { name: 'Select track-0001.flac' }));
  await user.click(screen.getByRole('checkbox', { name: 'Select track-0002.flac' }));
  const bar = within(await screen.findByRole('region', { name: 'Actions for selected files' }));
  const button = bar.queryByRole('button', { name: 'Find duplicates' });
  if (!button) await user.click(bar.getByRole('button', { name: 'More' }));
  const select = api.selectJobFiles;
  api.selectJobFiles = async (...args) => {
    const snapshot = await select(...args);
    return snapshot.review === null ? snapshot : {
      ...snapshot, review: { ...snapshot.review, unavailable: 1, unavailable_ids: ['file-2'] },
    };
  };
  await user.click(button ?? await screen.findByRole('menuitem', { name: 'Find duplicates', hidden: true }));
  expect(await screen.findByText(/Select at least two files/)).toBeVisible();
  expect(screen.queryByRole('button', { name: 'Start duplicate scan' })).toBeNull();
  await user.click(await screen.findByRole('button', { name: 'Compare files in /Inbox…' }));
  const start = await screen.findByRole('button', { name: 'Start duplicate scan', description: '/Inbox' });
  expect(created).toEqual([]);
  await user.click(start);
  await waitFor(() => expect(created).toMatchObject([{ kind: 'find_duplicates', directory: 'Inbox' }]));
  expect(created[0]).toMatchObject({ selection: undefined });
});
