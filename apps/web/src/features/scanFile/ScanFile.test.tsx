import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';
import { ApiError } from '../../api/errors';
import type { FileScanResult } from '../../api/types';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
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

const inspector = () => screen.getByRole('complementary', { name: 'Inspector' });
const file = makeFile(1, { path: 'Inbox/a.flac', media: { title: 'Intro', artist: 'Band', album: 'Album', track: 1, has_cover: false } });
const viewer = { file_id: file.id, path: file.path, revision: 'view-1', format: 'FLAC', size: 180_000, media: { title: 'Intro', artist: 'Band', has_cover: false } };

async function openFile(user: ReturnType<typeof userEvent.setup>) {
  await user.click(await screen.findByRole('button', { name: 'View a.flac' }));
  return within(await screen.findByRole('complementary', { name: 'Inspector' }));
}

describe('scanning one file from its details', () => {
  beforeEach(() => window.localStorage.clear());

  it('scans the path of the open file, shows the answer in place and reloads the lists', async () => {
    const user = userEvent.setup();
    const { scanned, libraryRequests } = renderApp('/', { files: [file], viewerFiles: { [file.id]: viewer } });

    const panel = await openFile(user);
    const before = libraryRequests.length;
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));

    expect(await panel.findByText('No changes found for Inbox/a.flac.')).toBeInTheDocument();
    expect(scanned).toEqual(['Inbox/a.flac']);
    await waitFor(() => expect(libraryRequests.length).toBeGreaterThan(before));
    expect(panel.queryByRole('button', { name: 'Open current file' })).not.toBeInTheDocument();
  });

  it('still offers the scan when the viewer cannot open the file, using the path of the list row', async () => {
    const user = userEvent.setup();
    const { scanned } = renderApp('/', { files: [file] });

    const panel = await openFile(user);
    const failure = (await panel.findByText('This file is unavailable.')).closest('[role="alert"]') as HTMLElement;
    expect(within(failure).queryByRole('button', { name: 'Try again' })).not.toBeInTheDocument();
    await user.click(panel.getByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText('No changes found for Inbox/a.flac.')).toBeInTheDocument();
    expect(scanned).toEqual(['Inbox/a.flac']);
  });

  it('explains a file that changed since it was opened and offers the scan instead of a retry', async () => {
    const user = userEvent.setup();
    const { scanned } = renderApp('/', { files: [file], viewerFailures: { [file.id]: new ApiError(409, 'viewer_file_changed', 'changed') } });

    const panel = await openFile(user);
    const failure = (await panel.findByText('This file changed or was replaced since it was opened. Scan it to read its current state.')).closest('[role="alert"]') as HTMLElement;
    expect(within(failure).queryByRole('button', { name: 'Try again' })).not.toBeInTheDocument();
    await user.click(panel.getByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText('No changes found for Inbox/a.flac.')).toBeInTheDocument();
    expect(scanned).toEqual(['Inbox/a.flac']);
  });

  it('keeps Retry for other viewer failures', async () => {
    const user = userEvent.setup();
    renderApp('/', { files: [file], viewerFailures: { [file.id]: new ApiError(500, 'internal_error', 'boom') } });

    const panel = await openFile(user);
    const failure = (await panel.findByText('The file details could not be loaded.')).closest('[role="alert"]') as HTMLElement;
    expect(within(failure).getByRole('button', { name: 'Try again' })).toBeInTheDocument();
  });

  it('offers no scan when neither the viewer nor a row knows the path', async () => {
    renderApp(`/?file=${file.id}`, {});
    const panel = within(await screen.findByRole('complementary', { name: 'Inspector' }));
    const failure = (await panel.findByText('This file is unavailable.')).closest('[role="alert"]') as HTMLElement;
    expect(within(failure).getByRole('button', { name: 'Try again' })).toBeInTheDocument();
    expect(panel.queryByRole('button', { name: 'Scan file' })).not.toBeInTheDocument();
  });

  it('explains a busy file, keeps the scan button and succeeds on the next try', async () => {
    const user = userEvent.setup();
    const answers: (Error | FileScanResult)[] = [new ApiError(409, 'file_busy', 'busy'), { change: 'updated', file }];
    const { scanned } = renderApp('/', {
      files: [file],
      viewerFiles: { [file.id]: viewer },
      scans: {
        'Inbox/a.flac': async () => {
          const answer = answers.shift() as Error | FileScanResult;
          if (answer instanceof Error) throw answer;
          return answer;
        },
      },
    });

    const panel = await openFile(user);
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText(/Another task is using this file right now\./)).toBeInTheDocument();

    await user.click(panel.getByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText('Updated from the file on disk: Inbox/a.flac')).toBeInTheDocument();
    expect(panel.queryByText(/Another task is using this file/)).not.toBeInTheDocument();
    expect(scanned).toHaveLength(2);
  });

  it('reports a file that was removed without hiding the scan button', async () => {
    const user = userEvent.setup();
    renderApp('/', {
      files: [file],
      viewerFiles: { [file.id]: viewer },
      scans: { 'Inbox/a.flac': { change: 'removed', file: { ...file, availability: 'removed' } } },
    });

    const panel = await openFile(user);
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText('No file exists at Inbox/a.flac any more. Its record is marked as removed.')).toBeInTheDocument();
    expect(panel.queryByRole('button', { name: 'Open current file' })).not.toBeInTheDocument();
    expect(panel.getByRole('button', { name: 'Scan file' })).toBeEnabled();
  });

  it('stops waiting on request and lets the user scan again', async () => {
    const user = userEvent.setup();
    const slow = (signal?: AbortSignal) =>
      new Promise<FileScanResult>((_resolve, reject) => {
        signal?.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
      });
    renderApp('/', { files: [file], viewerFiles: { [file.id]: viewer }, scans: { 'Inbox/a.flac': slow } });

    const panel = await openFile(user);
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    await user.click(await panel.findByRole('button', { name: 'Stop waiting' }));

    expect(await panel.findByText(/Stopped waiting\./)).toBeInTheDocument();
    expect(panel.getByRole('button', { name: 'Scan file' })).toBeEnabled();
  });

  it('opens the replacing file in the library, and Back returns to the job row with its selection', async () => {
    const user = userEvent.setup();
    const replacement = makeFile(2, { path: 'Inbox/a.flac', media: { title: 'Other', has_cover: false } });
    const { selectionRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'rename', failed: 1 })],
      items: { 'job-1': [makeJobFile(1, { current: file }, { status: 'failed', reason: 'rename_failed', missing: [], path: file.path, actual_path: file.path })] },
      viewerFiles: { [file.id]: viewer, [replacement.id]: { ...viewer, file_id: replacement.id, format: 'MP3' } },
      scans: { 'Inbox/a.flac': { change: 'replaced', file: replacement, replaced_file_id: file.id } },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    const panel = await openFile(user);
    expect(panel.getAllByText('This run').length).toBeGreaterThan(0);
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText(/A different file now sits at Inbox\/a\.flac\./)).toBeInTheDocument();

    // The scan alone changes neither the address nor the selection.
    expect(window.location.pathname).toBe('/jobs/job-1');
    await waitFor(() => expect(selectionRequests.at(-1)?.selectedIds).toEqual([file.id]));

    await user.click(panel.getByRole('button', { name: 'Open current file' }));
    expect(await within(await screen.findByRole('complementary', { name: 'Inspector' })).findByText(/MP3/)).toBeInTheDocument();
    expect(window.location.pathname).toBe('/');
    expect(Object.fromEntries(new URLSearchParams(window.location.search))).toEqual({ dir: 'Inbox', file: replacement.id });
    expect(within(inspector()).queryByText('This run')).not.toBeInTheDocument();

    window.history.back();
    await waitFor(() => expect(window.location.pathname).toBe('/jobs/job-1'));
    expect(await screen.findByRole('checkbox', { name: 'Select a.flac' })).toBeChecked();
  });

  it('claims no record for an unreadable result or a replacement that could not be read', async () => {
    const user = userEvent.setup();
    const state = { change: 'unreadable', file: null } as FileScanResult;
    const answers: FileScanResult[] = [state, { change: 'replaced', file: null, replaced_file_id: file.id }];
    renderApp('/', {
      files: [file],
      viewerFiles: { [file.id]: viewer },
      scans: { 'Inbox/a.flac': async () => answers.shift() as FileScanResult },
    });

    const panel = await openFile(user);
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    expect(await panel.findByText('Inbox/a.flac could not be read. Check the file and scan again.')).toBeInTheDocument();

    await user.click(panel.getByRole('button', { name: 'Scan file' }));
    const text = await panel.findByText(/A different file now sits at Inbox\/a\.flac, but it could not be read\./);
    expect(text).not.toHaveTextContent('own record');
    expect(panel.queryByRole('button', { name: 'Open current file' })).not.toBeInTheDocument();
  });

  it('puts the replacing file into the address without a new history entry when opened in the library', async () => {
    const user = userEvent.setup();
    const replacement = makeFile(2, { path: 'Inbox/a.flac' });
    renderApp('/', {
      files: [file],
      viewerFiles: { [file.id]: viewer, [replacement.id]: { ...viewer, file_id: replacement.id, format: 'MP3' } },
      scans: { 'Inbox/a.flac': { change: 'replaced', file: replacement, replaced_file_id: file.id } },
    });

    const panel = await openFile(user);
    const entries = window.history.length;
    await user.click(await panel.findByRole('button', { name: 'Scan file' }));
    await user.click(await panel.findByRole('button', { name: 'Open current file' }));
    await waitFor(() => expect(new URLSearchParams(window.location.search).get('file')).toBe(replacement.id));
    expect(window.history.length).toBe(entries);
  });
});

describe('scanning a file by its path', () => {
  beforeEach(() => window.localStorage.clear());

  async function openForm(user: ReturnType<typeof userEvent.setup>, directory = '') {
    renderFolder(directory);
    await user.click(await screen.findByRole('button', { name: 'Run' }));
    await user.click(await screen.findByRole('menuitem', { name: 'Scan file…', hidden: true }));
    return within(await screen.findByRole('complementary', { name: 'Inspector' }));
  }

  let fake: ReturnType<typeof createFakeApi>;
  function renderFolder(directory: string) {
    fake = renderApp(directory === '' ? '/' : `/?dir=${encodeURIComponent(directory)}`, {
      files: [makeFile(1, { path: 'Jazz/known.flac' })],
      directories: { '': ['Jazz'] },
      scans: { 'Jazz/new.flac': { change: 'discovered', file: makeFile(7, { path: 'Jazz/new.flac' }) } },
    });
  }

  it('starts in the current folder and scans a path the list does not show yet', async () => {
    const user = userEvent.setup();
    const form = await openForm(user, 'Jazz');

    const field = form.getByRole('textbox', { name: 'File path' });
    expect(field).toHaveValue('Jazz/');
    expect(form.getByText(/Relative to the music root/)).toHaveTextContent('The current folder, /Jazz, is already filled in.');
    await user.type(field, 'new.flac');
    await user.click(form.getByRole('button', { name: 'Scan file' }));

    expect(await form.findByText('Added to the library: Jazz/new.flac')).toBeInTheDocument();
    expect(fake.scanned).toEqual(['Jazz/new.flac']);
    expect(fake.created).toEqual([]);
    await user.click(form.getByRole('button', { name: 'Open current file' }));
    await waitFor(() => expect(new URLSearchParams(window.location.search).get('file')).toBe('file-7'));
  });

  it('starts empty at the music root and refuses paths that are not relative to it', async () => {
    const user = userEvent.setup();
    const form = await openForm(user);

    const field = form.getByRole('textbox', { name: 'File path' });
    expect(field).toHaveValue('');
    await user.click(form.getByRole('button', { name: 'Scan file' }));
    expect(await form.findByText('Enter the path of a file.')).toBeInTheDocument();

    await user.type(field, '/Jazz/new.flac');
    await user.click(form.getByRole('button', { name: 'Scan file' }));
    expect(await form.findByText('Use a path relative to the music root, without a leading slash.')).toBeInTheDocument();
    expect(fake.scanned).toEqual([]);
  });

  it('shows what the server says about a path it does not know and keeps the form', async () => {
    const user = userEvent.setup();
    const form = await openForm(user);

    await user.type(form.getByRole('textbox', { name: 'File path' }), 'Jazz/missing.flac');
    await user.click(form.getByRole('button', { name: 'Scan file' }));
    expect(await form.findByRole('alert')).toHaveTextContent('No readable audio file at this path');
    expect(form.getByRole('textbox', { name: 'File path' })).toHaveValue('Jazz/missing.flac');
    expect(form.getByRole('button', { name: 'Scan file' })).toBeEnabled();
  });
});
