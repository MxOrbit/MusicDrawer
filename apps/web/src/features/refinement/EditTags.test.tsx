import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';
import type { ViewerFile } from '../../api/client';
import { ApiError } from '../../api/errors';
import type { ApiRefinementFile } from '../../api/refinement';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { createFakeApi, makeItem, makeJob, makeRefinementFile, type FakeApiState } from '../../test/fakeApi';

const files = {
  'Inbox/a.flac': makeRefinementFile('Inbox/a.flac', { title: 'Intro', artist: 'Band', album: 'Album', track: 1 }),
  'Inbox/b.flac': makeRefinementFile('Inbox/b.flac', {
    title: null,
    artist: 'Band',
    album: 'Album',
    album_artist: null,
    track: null,
    lyrics: null,
  }, { has_cover: true, lyrics_bytes: 80 }),
  'Inbox/c.flac': makeRefinementFile('Inbox/c.flac', { title: 'Unrelated', artist: 'Band', album: 'Album' }),
};


const libraryPaths = Object.keys(files);
const viewerFiles: Record<string, ViewerFile> = Object.fromEntries(
  Object.values(files).map(file => [file.path, preview(file)]),
);

function preview(file: ApiRefinementFile): ViewerFile {
  return {
    path: file.path,
    revision: `view-${file.path}`,
    format: 'FLAC',
    size: 180_000,
    media: { ...file.tags, has_cover: file.has_cover },
  };
}

type User = ReturnType<typeof userEvent.setup>;

function createFixture({ refinement, ...state }: Partial<FakeApiState> = {}) {
  return createFakeApi({
    jobs: [],
    items: {},
    libraryFiles: libraryPaths,
    viewerFiles,
    ...state,
    refinement: { files, ...refinement },
  });
}

function renderApp(state: Partial<FakeApiState> = {}, url = '/') {
  window.history.replaceState(null, '', url);
  const fake = createFixture(state);
  const rendered = render(<Providers api={fake.api}><App /></Providers>);
  return { ...fake, ...rendered };
}

async function editFromViewer(user: User, path: string, trigger = path) {
  await user.click(await screen.findByRole('button', { name: `View ${trigger}` }));
  const viewer = await screen.findByRole('dialog', { name: path.split('/').at(-1) });
  await user.click(await within(viewer).findByRole('button', { name: 'Edit tags' }));
  const title = await within(viewer).findByRole('textbox', { name: 'Title' });
  expect(screen.getAllByRole('dialog')).toEqual([viewer]);
  return { viewer, title };
}

async function selectFiles(user: User, paths: readonly string[]) {
  for (const path of paths) {
    await user.click(await screen.findByRole('checkbox', { name: `Select ${path}` }));
  }
}

async function openBulk(user: User, count: number) {
  const name = `Edit tags of ${count} files`;
  await user.click(await screen.findByRole('button', { name }));
  return screen.findByRole('dialog', { name });
}

describe('contextual tag editor', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('edits a library file in its viewer and saves only changed fields without opening a job', async () => {
    const user = userEvent.setup();
    const { refinementJobs } = renderApp();
    const { viewer, title } = await editFromViewer(user, 'Inbox/a.flac');
    expect(title).toHaveValue('Intro');
    await user.clear(title);
    await user.type(title, 'Opening');
    await user.click(within(viewer).getByRole('button', { name: 'Clear Artist' }));
    expect(within(viewer).getByText('Will be removed · was Band')).toBeInTheDocument();
    await user.click(within(viewer).getByRole('button', { name: 'Save 1 file' }));

    await waitFor(() => expect(refinementJobs).toEqual([
      [{ path: 'Inbox/a.flac', revision: 'rev-Inbox/a.flac', set: { title: 'Opening' }, clear: ['artist'] }],
    ]));
    await waitFor(() => expect(viewer).not.toBeVisible());
    expect(await screen.findByRole('button', { name: 'View Inbox/a.flac' })).toHaveFocus();
    expect(new URLSearchParams(window.location.search).get('job')).toBeNull();
    await user.click(screen.getByRole('button', { name: /Job queue/ }));
    expect(await within(await screen.findByRole('dialog', { name: 'Job queue' })).findByText('Manual tag edit')).toBeInTheDocument();
  });

  it('shows missing tags as empty fields, keeps hidden lyrics and shows the embedded cover', async () => {
    const user = userEvent.setup();
    renderApp();
    const { viewer, title } = await editFromViewer(user, 'Inbox/b.flac');
    const editor = within(viewer);
    expect(title).toHaveValue('');
    expect(editor.getByRole('textbox', { name: 'Album artist' })).toHaveValue('');
    expect(editor.getByRole('textbox', { name: 'Track number' })).toHaveValue('');
    expect(editor.getByPlaceholderText(/^Lyrics of .*80.* are kept\. Type to replace them\.$/)).toBeInTheDocument();
    expect(editor.getByRole('img', { name: 'Embedded cover of b.flac' })).toHaveAttribute(
      'src', expect.stringContaining('/api/refinement/cover?path=Inbox%2Fb.flac&revision=rev-Inbox%2Fb.flac'),
    );
    expect(editor.getByRole('button', { name: 'Save 1 file' })).toBeDisabled();
  });

  it('rejects a track number that is not a positive whole number', async () => {
    const user = userEvent.setup();
    renderApp();
    const { viewer } = await editFromViewer(user, 'Inbox/a.flac');
    const track = within(viewer).getByRole('textbox', { name: 'Track number' });
    await user.type(track, 'x');
    expect(track).toHaveValue('1');
    await user.clear(track);
    await user.type(track, '12');
    expect(track).toHaveValue('12');
  });

  it('reports an unavailable selection and keeps editing the remaining files', async () => {
    const user = userEvent.setup();
    const paths = ['gone.flac', 'Inbox/a.flac'];
    renderApp({ libraryFiles: paths });
    await selectFiles(user, paths);
    const editor = within(await openBulk(user, paths.length));
    expect(await editor.findByText('1 file could not be opened')).toBeInTheDocument();
    expect(editor.getByText('/gone.flac')).toBeInTheDocument();
    await user.click(editor.getByRole('tab', { name: 'This file' }));
    expect(editor.getByRole('textbox', { name: 'Title' })).toHaveValue('Intro');
    await user.click(editor.getByRole('button', { name: 'Remove them from the editor' }));
    expect(editor.queryByText('1 file could not be opened')).not.toBeInTheDocument();
  });

  it('restores an unsaved draft when the same file is reopened and clears it after save', async () => {
    const user = userEvent.setup();
    const { refinementJobs } = renderApp();
    const first = await editFromViewer(user, 'Inbox/a.flac');
    await user.type(first.title, ' draft');
    await user.click(within(first.viewer).getByRole('button', { name: 'Close file viewer' }));
    await waitFor(() => expect(first.viewer).not.toBeVisible());

    const reopened = await editFromViewer(user, 'Inbox/a.flac');
    expect(reopened.title).toHaveValue('Intro draft');
    await user.click(within(reopened.viewer).getByRole('button', { name: 'Save 1 file' }));
    await waitFor(() => expect(reopened.viewer).not.toBeVisible());
    expect(refinementJobs).toHaveLength(1);

    // The fixture's disk read remains the original revision, so an old cached draft would show here.
    expect((await editFromViewer(user, 'Inbox/a.flac')).title).toHaveValue('Intro');
  });

  it('does not restore a draft over a new disk revision', async () => {
    const user = userEvent.setup();
    const current = { ...files };
    const { refinementJobs } = renderApp({ refinement: { files: current } });
    const first = await editFromViewer(user, 'Inbox/a.flac');
    await user.type(first.title, ' stale draft');
    await user.keyboard('{Escape}');
    await waitFor(() => expect(first.viewer).not.toBeVisible());
    current['Inbox/a.flac'] = makeRefinementFile('Inbox/a.flac', { title: 'Replaced' }, { revision: 'second-revision' });

    const reopened = await editFromViewer(user, 'Inbox/a.flac');
    expect(reopened.title).toHaveValue('Replaced');
    const save = within(reopened.viewer).getByRole('button', { name: 'Save 1 file' });
    expect(save).toBeDisabled();
    await user.type(reopened.title, ' manually');
    await user.click(save);
    await waitFor(() => expect(refinementJobs[0]).toEqual([
      { path: 'Inbox/a.flac', revision: 'second-revision', set: { title: 'Replaced manually' } },
    ]));
  });

  it('opens bulk edits on shared fields and saves directly without requiring review', async () => {
    const user = userEvent.setup();
    const { refinementJobs } = renderApp();
    await selectFiles(user, libraryPaths.slice(0, 2));
    const bulk = await openBulk(user, 2);
    const editor = within(bulk);
    expect(editor.getByRole('tab', { name: 'Album edits', selected: true })).toBeInTheDocument();
    const album = await editor.findByRole('textbox', { name: 'Album' });
    await user.type(album, ' (Edited)');
    await user.click(editor.getByRole('button', { name: 'Save 2 files' }));

    await waitFor(() => expect(refinementJobs[0]).toEqual([
      { path: 'Inbox/a.flac', revision: 'rev-Inbox/a.flac', set: { album: 'Album (Edited)' } },
      { path: 'Inbox/b.flac', revision: 'rev-Inbox/b.flac', set: { album: 'Album (Edited)' } },
    ]));
    await waitFor(() => expect(bulk).not.toBeVisible());
    expect(screen.getByRole('checkbox', { name: 'Select Inbox/a.flac' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Select Inbox/b.flac' })).toBeChecked();
    expect(new URLSearchParams(window.location.search).get('job')).toBeNull();
  });
});

describe('editing from job results', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  const items = [
    makeItem(1, { path: 'Inbox/a.flac', actual_path: 'Inbox/a.flac', status: 'skipped', reason: 'refinement_changed', missing: [] }),
    makeItem(2, { path: 'Inbox/b.flac', actual_path: 'Library/b.flac', status: 'updated', reason: null, missing: [] }),
  ];
  const job = () => makeJob({ kind: 'refine', skipped: 1, updated: 1 });
  const library = { ...files, 'Library/b.flac': makeRefinementFile('Library/b.flac', { title: 'Moved' }) };

  it('opens the current file from its job row and edits its fresh tags', async () => {
    const user = userEvent.setup();
    renderApp({
      jobs: [job()], items: { 'job-1': items }, refinement: { files: library },
      viewerFiles: { ...viewerFiles, 'Library/b.flac': preview(library['Library/b.flac']) },
    }, '/?job=job-1');
    const { title } = await editFromViewer(user, 'Library/b.flac', 'b.flac');
    expect(title).toHaveValue('Moved');
  });

  it('opens the selected files at their current paths', async () => {
    const user = userEvent.setup();
    renderApp({ jobs: [job()], items: { 'job-1': items }, refinement: { files: library } }, '/?job=job-1');
    await selectFiles(user, ['a.flac', 'b.flac']);
    const editor = within(await openBulk(user, 2));
    expect(await editor.findByText('2 files, 0 changed')).toBeInTheDocument();
    expect(editor.getByRole('button', { name: 'Edit b.flac' })).toBeInTheDocument();
    expect(editor.getByText('/Library')).toBeInTheDocument();
  });

  it('labels files skipped because they changed', async () => {
    renderApp({ jobs: [job()], items: { 'job-1': items }, refinement: { files: library } }, '/?job=job-1');
    expect(await screen.findByText('File changed after it was opened in the editor')).toBeInTheDocument();
  });
});

describe('catalog lookup', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  const summary = { source: 'musicbrainz' as const, id: 'rel-1', title: 'Album', artist: 'Band', date: '2020-05-01' };
  const details = {
    'musicbrainz:rel-1': {
      release: summary,
      tracks: [
        { title: 'Intro', artist: 'Band', album: 'Album', album_artist: 'Band', track: 1, disc: 1, release_id: 'rel-1', recording_id: 'rec-1' },
        { title: 'Opening Song', artist: 'Band', album: 'Album', album_artist: 'Band', track: 2, disc: 1, release_id: 'rel-1', recording_id: 'rec-2' },
        { title: 'Closer', artist: 'Band', album: 'Album', album_artist: 'Band', track: 3, disc: 1, release_id: 'rel-1', recording_id: 'rec-3' },
      ],
    },
  };

  async function chooseTrack(user: ReturnType<typeof userEvent.setup>, file: string, option: string) {
    const select = screen.getByRole('combobox', { name: `Track for ${file}` });
    await user.click(select);
    const listbox = document.getElementById(select.getAttribute('aria-controls') ?? '') as HTMLElement;
    await user.click(within(listbox).getByRole('option', { name: option, hidden: true }));
  }

  async function openEditor(user: ReturnType<typeof userEvent.setup>) {
    await selectFiles(user, libraryPaths);
    await openBulk(user, libraryPaths.length);
    await user.click(await screen.findByRole('tab', { name: 'Find release' }));
  }

  it('suggests the title match, leaves other files unmapped and saves only the reviewed selection', async () => {
    const user = userEvent.setup();
    const { refinementJobs, releaseSearches } = renderApp({ refinement: { releases: { Album: [summary] }, details } });
    await openEditor(user);

    expect(await screen.findByRole('textbox', { name: 'Search terms' })).toHaveValue('Album');
    await user.click(screen.getByRole('button', { name: 'Search' }));
    expect(releaseSearches).toEqual([{ source: 'musicbrainz', q: 'Album', kind: 'album' }]);
    expect(await screen.findByText('Album title matches')).toBeInTheDocument();
    expect(screen.getByText('Artist matches')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Use Album' }));

    const mapping = await screen.findByRole('list', { name: 'File to track mapping' });
    expect(within(mapping).getByRole('combobox', { name: 'Track for a.flac' })).toHaveValue('1-1  Intro');
    expect(within(mapping).getByRole('combobox', { name: 'Track for b.flac' })).toHaveValue('Not mapped');
    expect(within(mapping).getByRole('combobox', { name: 'Track for c.flac' })).toHaveValue('Not mapped');
    expect(screen.getByText('1 of 3 files mapped. 2 release tracks have no file.')).toBeInTheDocument();

    await chooseTrack(user, 'b.flac', '1-2 Opening Song');
    expect(screen.getByText('2 of 3 files mapped. 1 release tracks have no file.')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Apply to 2 mapped files' }));
    expect(await screen.findByText('Changes prepared for 2 files.')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Review changes' }));
    const dialog = await screen.findByRole('dialog', { name: 'Review changes' });
    await user.click(within(dialog).getByRole('checkbox', { name: 'Save a.flac' }));
    await user.click(within(dialog).getByRole('button', { name: 'Save 1 file' }));

    await waitFor(() => expect(refinementJobs).toHaveLength(1));
    expect(refinementJobs[0]).toEqual([
      {
        path: 'Inbox/b.flac',
        revision: 'rev-Inbox/b.flac',
        set: {
          title: 'Opening Song',
          track: 2,
          disc: 1,
          album_artist: 'Band',
          release_id: 'rel-1',
          recording_id: 'rec-2',
        },
      },
    ]);
  });

  it('blocks applying while two files share a release track', async () => {
    const user = userEvent.setup();
    renderApp({ refinement: { releases: { Album: [summary] }, details } });
    await openEditor(user);
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Album' }));

    await screen.findByRole('list', { name: 'File to track mapping' });
    await chooseTrack(user, 'c.flac', '1-1 Intro');

    expect(await screen.findByText(/assigned to more than one file/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Apply to 2 mapped files' })).toBeDisabled();
  });

  it('pairs the rest in list order only on request', async () => {
    const user = userEvent.setup();
    renderApp({ refinement: { releases: { Album: [summary] }, details } });
    await openEditor(user);
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Album' }));
    expect(await screen.findByText('1 of 3 files mapped. 2 release tracks have no file.')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Pair the rest in list order' }));
    expect(screen.getByText('3 of 3 files mapped. 0 release tracks have no file.')).toBeInTheDocument();
  });

  it('shows why a catalog search failed', async () => {
    const user = userEvent.setup();
    const fake = renderApp();
    fake.api.searchReleases = async () => {
      throw new ApiError(503, 'catalog_verification_required', 'verify');
    };
    await openEditor(user);
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    expect(
      await screen.findByText('The catalog asked for verification before it answers. Use another catalog, or try again later.'),
    ).toBeInTheDocument();
  });
});


describe('editor lifecycle', () => {
  it('aborts in-flight reads and drops queued ones when the bulk editor closes', async () => {
    const user = userEvent.setup();
    const manyFiles = Array.from({ length: 8 }, (_, index) => `Inbox/${String(index).padStart(2, '0')}.flac`);
    const { api } = renderApp({ libraryFiles: manyFiles });
    const requests: { path: string; signal: AbortSignal | undefined }[] = [];
    api.getRefinementFile = (path, signal) => {
      requests.push({ path, signal });
      return new Promise(() => undefined);
    };
    await selectFiles(user, manyFiles);
    const bulk = await openBulk(user, manyFiles.length);
    await waitFor(() => expect(requests.length).toBeGreaterThan(0));
    expect(requests.length).toBeLessThan(manyFiles.length);

    const startedBeforeClose = requests.length;
    await user.keyboard('{Escape}');
    await waitFor(() => expect(bulk).not.toBeVisible());
    expect(requests.every((request) => request.signal?.aborted)).toBe(true);
    expect(requests).toHaveLength(startedBeforeClose);
  });
});
