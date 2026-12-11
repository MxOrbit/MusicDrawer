import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';
import { ApiError } from '../../api/errors';
import type { FileResult, FileScanResult } from '../../api/types';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { ViewStore, ViewStoreContext } from '../console/viewStore';
import { createFakeApi, makeFile, makeJob, makeJobFile, type FakeApiState } from '../../test/fakeApi';

function renderApp(path: string, state: Partial<FakeApiState> = {}) {
  window.history.replaceState(null, '', path);
  const fake = createFakeApi({ jobs: [], items: {}, ...state });
  render(
    <ViewStoreContext.Provider value={new ViewStore(null)}>
      <Providers api={fake.api}>
        <App />
      </Providers>
    </ViewStoreContext.Provider>,
  );
  return fake;
}

const file = makeFile(1, { path: 'Inbox/a.flac', media: { title: 'Intro', artist: 'Band', album: 'Album', track: 1, has_cover: false } });
const viewer = { file_id: file.id, path: file.path, revision: 'view-1', format: 'FLAC', size: 180_000, media: { title: 'Intro', artist: 'Band', has_cover: false } };

const outcome = (status: FileResult['status'], reason: string | null): Partial<FileResult> => ({ status, reason, missing: [], path: file.path, actual_path: file.path });
const conflict = outcome('failed', 'tag_conflict');

async function openRow(user: ReturnType<typeof userEvent.setup>, name = 'View a.flac') {
  await user.click(await screen.findByRole('button', { name }));
  return within(await screen.findByRole('complementary', { name: 'Inspector' }));
}

function renderJob(result: Partial<FileResult>, extra: Partial<FakeApiState> = {}) {
  return renderApp('/jobs/job-1', {
    jobs: [makeJob({ kind: 'tag', failed: 1 })],
    files: [file],
    viewerFiles: { [file.id]: viewer },
    items: { 'job-1': [makeJobFile(1, { current: file }, result)] },
    ...extra,
  });
}

describe('scanning a file a job could not change', () => {
  beforeEach(() => window.localStorage.clear());

  it('scans the current path of the row, shows the answer in place and keeps the recorded result', async () => {
    const user = userEvent.setup();
    const { scanned, itemRequests, created } = renderJob(conflict);

    const panel = await openRow(user);
    const thisRun = panel.getAllByText('This run').length;
    const before = itemRequests.length;
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));

    expect(await panel.findByText('No changes found for Inbox/a.flac.')).toBeInTheDocument();
    expect(scanned).toEqual(['Inbox/a.flac']);
    await waitFor(() => expect(itemRequests.length).toBeGreaterThan(before));
    expect(created).toEqual([]);
    expect(panel.getAllByText('This run')).toHaveLength(thisRun);
    expect(panel.queryByRole('button', { name: 'Open current file' })).not.toBeInTheDocument();
    expect(window.location.pathname).toBe('/jobs/job-1');
  });

  it.each([
    ['failed', 'tag_conflict'],
    ['failed', 'refinement_changed'],
    ['failed', 'source_changed'],
    ['failed', 'source_file_changed'],
    ['failed', 'rename_conflict'],
    ['failed', 'archive_conflict'],
    ['failed', 'album_archive_conflict'],
    ['skipped', 'source_file_changed'],
  ] as const)('offers the scan for a %s result with reason %s', async (status, reason) => {
    const user = userEvent.setup();
    renderJob(outcome(status, reason));
    const panel = await openRow(user);
    expect(await panel.findByRole('button', { name: 'Scan file' })).toBeInTheDocument();
  });

  it.each([
    ['failed', 'read_failed'],
    ['failed', 'tag_write_failed'],
    ['failed', 'permission_denied'],
    ['skipped', 'no_match'],
    ['skipped', 'tag_conflict'],
    ['skipped', 'file_busy'],
    ['updated', null],
  ] as const)('offers no scan for a %s result with reason %s', async (status, reason) => {
    const user = userEvent.setup();
    renderJob(outcome(status, reason));
    const panel = await openRow(user);
    await screen.findByRole('complementary', { name: 'Inspector' });
    await waitFor(() => expect(panel.queryByRole('status', { name: 'Loading details' })).not.toBeInTheDocument());
    expect(panel.queryByRole('button', { name: 'Scan file' })).not.toBeInTheDocument();
  });

  it('offers no scan for a result that carries a link', async () => {
    const user = userEvent.setup();
    renderJob({ ...outcome('updated', 'album_link_pending'), links: ['Albums/a.flac'] });
    const panel = await openRow(user);
    await waitFor(() => expect(panel.queryByRole('status', { name: 'Loading details' })).not.toBeInTheDocument());
    expect(panel.queryByRole('button', { name: 'Scan file' })).not.toBeInTheDocument();
  });

  it('places the scan below the diagnostics', async () => {
    const user = userEvent.setup();
    renderJob(conflict, { fileDetails: { 'job-1/row-1': { file_errors: [{ stage: 'write', message: 'changed on disk' }], sources: [] } } });
    const panel = await openRow(user);
    const diagnostics = await panel.findByRole('region', { name: 'Why this result' });
    const scan = panel.getByRole('button', { name: 'Scan file' });
    expect(Boolean(diagnostics.compareDocumentPosition(scan) & Node.DOCUMENT_POSITION_FOLLOWING)).toBe(true);
  });

  it('prefers the path the viewer verified over the recorded one', async () => {
    const user = userEvent.setup();
    const { scanned } = renderJob(
      { ...conflict, path: 'Inbox/old.flac', actual_path: 'Inbox/old.flac' },
      { viewerFiles: { [file.id]: { ...viewer, path: 'Library/a.flac' } } },
    );
    const panel = await openRow(user);
    await panel.findByText('Intro');
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    await waitFor(() => expect(scanned).toEqual(['Library/a.flac']));
  });

  it('scans the recorded path of a tombstone and of an unidentified row, each with its own state', async () => {
    const user = userEvent.setup();
    const gone = makeFile(2, { path: 'Inbox/b.flac', availability: 'removed' });
    const second = { ...conflict, path: 'Inbox/b.flac', actual_path: 'Inbox/b2.flac' };
    const { scanned } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', failed: 2 })],
      files: [gone],
      items: {
        'job-1': [
          makeJobFile(1, { current: null, file_id: null }, conflict),
          makeJobFile(2, { current: gone, file_id: gone.id }, second),
        ],
      },
      scans: { 'Inbox/a.flac': { change: 'unreadable', file: null } },
    });

    let panel = await openRow(user, 'Show what the job recorded for a.flac');
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText('Inbox/a.flac could not be read. Check the file and scan again.')).toBeInTheDocument();
    expect(scanned).toEqual(['Inbox/a.flac']);

    panel = await openRow(user, 'Show what the job recorded for b2.flac');
    expect(panel.queryByText(/could not be read/)).not.toBeInTheDocument();
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    await waitFor(() => expect(scanned).toEqual(['Inbox/a.flac', 'Inbox/b2.flac']));
  });

  it('explains a busy file, keeps the scan button and succeeds on the next try', async () => {
    const user = userEvent.setup();
    const answers: (Error | FileScanResult)[] = [new ApiError(409, 'file_busy', 'busy'), { change: 'updated', file }];
    const { scanned } = renderJob(conflict, {
      scans: {
        'Inbox/a.flac': async () => {
          const answer = answers.shift() as Error | FileScanResult;
          if (answer instanceof Error) throw answer;
          return answer;
        },
      },
    });

    const panel = await openRow(user);
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText(/Another task is using this file right now\./)).toBeInTheDocument();

    await user.click(panel.getByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText('Updated from the file on disk: Inbox/a.flac')).toBeInTheDocument();
    expect(panel.queryByText(/Another task is using this file/)).not.toBeInTheDocument();
    expect(scanned).toHaveLength(2);
  });

  it('stops waiting on request and lets the user scan again', async () => {
    const user = userEvent.setup();
    const slow = (signal?: AbortSignal) =>
      new Promise<FileScanResult>((_resolve, reject) => {
        signal?.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
      });
    renderJob(conflict, { scans: { 'Inbox/a.flac': slow } });

    const panel = await openRow(user);
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    await user.click(await panel.findByRole('button', { name: 'Stop waiting' }));

    expect(await panel.findByText(/Stopped waiting\./)).toBeInTheDocument();
    expect(panel.getByRole('button', { name: 'Scan file' })).toBeEnabled();
  });

  it('opens the replacing file in the library, and Back returns to the job row with its selection', async () => {
    const user = userEvent.setup();
    const replacement = makeFile(2, { path: 'Inbox/a.flac', media: { title: 'Other', has_cover: false } });
    const { selectionRequests } = renderJob(outcome('failed', 'rename_conflict'), {
      viewerFiles: { [file.id]: viewer, [replacement.id]: { ...viewer, file_id: replacement.id, format: 'MP3' } },
      scans: { 'Inbox/a.flac': { change: 'replaced', file: replacement, replaced_file_id: file.id } },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    const panel = await openRow(user);
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText(/A different file now sits at Inbox\/a\.flac\./)).toBeInTheDocument();

    expect(window.location.pathname).toBe('/jobs/job-1');
    await waitFor(() => expect(selectionRequests.at(-1)?.selectedIds).toEqual([file.id]));

    await user.click(panel.getByRole('button', { name: 'Open current file' }));
    expect(await within(await screen.findByRole('complementary', { name: 'Inspector' })).findByText(/MP3/)).toBeInTheDocument();
    expect(window.location.pathname).toBe('/');
    expect(Object.fromEntries(new URLSearchParams(window.location.search))).toEqual({ dir: 'Inbox', file: replacement.id });
    expect(within(screen.getByRole('complementary', { name: 'Inspector' })).queryByText('This run')).not.toBeInTheDocument();

    window.history.back();
    await waitFor(() => expect(window.location.pathname).toBe('/jobs/job-1'));
    // The address changes before the router renders the job. Until then the library row for the replacement has the
    // same accessible name and is not checked, so the job page and its checked row are awaited together.
    await waitFor(() => {
      expect(screen.getByRole('heading', { level: 2, name: 'Tag files' })).toBeInTheDocument();
      expect(screen.getByRole('checkbox', { name: 'Select a.flac' })).toBeChecked();
    });
  });

  it('offers to open a record the scan discovered, but not one it could not read', async () => {
    const user = userEvent.setup();
    const found = makeFile(3, { path: 'Inbox/a.flac' });
    const answers: FileScanResult[] = [
      { change: 'replaced', file: null, replaced_file_id: file.id },
      { change: 'discovered', file: found },
    ];
    renderJob(conflict, { scans: { 'Inbox/a.flac': async () => answers.shift() as FileScanResult } });

    const panel = await openRow(user);
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    const text = await panel.findByText(/A different file now sits at Inbox\/a\.flac, but it could not be read\./);
    expect(text).not.toHaveTextContent('own record');
    expect(panel.queryByRole('button', { name: 'Open current file' })).not.toBeInTheDocument();

    await user.click(panel.getByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText('Added to the library: Inbox/a.flac')).toBeInTheDocument();
    expect(panel.getByRole('button', { name: 'Open current file' })).toBeInTheDocument();
  });
});

describe('the file viewer outside a conflict', () => {
  beforeEach(() => window.localStorage.clear());

  it('offers no scan for a library file', async () => {
    const user = userEvent.setup();
    renderApp('/', { files: [file], viewerFiles: { [file.id]: viewer } });
    const panel = await openRow(user);
    await panel.findByText('Intro');
    expect(panel.queryByRole('button', { name: 'Scan file' })).not.toBeInTheDocument();
  });

  it('says a missing file is unavailable without a retry or a scan instruction', async () => {
    const user = userEvent.setup();
    renderApp('/', { files: [file] });
    const panel = await openRow(user);
    const failure = (await panel.findByText('This file is unavailable.')).closest('[role="alert"]') as HTMLElement;
    expect(within(failure).queryByRole('button', { name: 'Try again' })).not.toBeInTheDocument();
    expect(panel.queryByText(/Scan/)).not.toBeInTheDocument();
  });

  it('keeps Retry for a changed file and other failures, with no scan instruction', async () => {
    const user = userEvent.setup();
    renderApp('/', { files: [file], viewerFailures: { [file.id]: new ApiError(409, 'viewer_file_changed', 'changed') } });
    const panel = await openRow(user);
    const failure = (await panel.findByText(appI18n.t('viewer.changed'))).closest('[role="alert"]') as HTMLElement;
    expect(within(failure).getByRole('button', { name: 'Try again' })).toBeInTheDocument();
    expect(panel.queryByText(/Scan/)).not.toBeInTheDocument();
  });

  it('has no Scan file entry in the Run menu', async () => {
    const user = userEvent.setup();
    renderApp('/', { files: [file] });
    await user.click(await screen.findByRole('button', { name: 'Run' }));
    await screen.findAllByRole('menuitem', { hidden: true });
    expect(screen.queryByRole('menuitem', { name: 'Scan file…', hidden: true })).not.toBeInTheDocument();
  });
});
