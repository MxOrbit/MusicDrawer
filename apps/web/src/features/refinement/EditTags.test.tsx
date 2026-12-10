import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { createFakeApi, makeItem, makeJob, makeRefinementFile, type FakeApiState } from '../../test/fakeApi';

function renderApp(path: string, state: FakeApiState) {
  window.history.replaceState(null, '', path);
  const fake = createFakeApi(state);
  render(
    <Providers api={fake.api}>
      <App />
    </Providers>,
  );
  return fake;
}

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

const folders = {
  '': { directories: ['Inbox'], files: [] },
  Inbox: { directories: [], files: Object.keys(files) },
};

describe('standalone tag editor', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('opens files without a prior job, edits one tag, removes another and saves only the changes', async () => {
    const user = userEvent.setup();
    const { refinementJobs } = renderApp('/', { jobs: [], items: {}, refinement: { folders, files } });

    await user.click(await screen.findByRole('button', { name: 'Edit tags' }));
    await user.click(await screen.findByRole('button', { name: 'Open Inbox' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Select all 3 files in this folder' }));
    expect(screen.getByText('3 files selected')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Edit tags of 3 files' }));

    expect(await screen.findByRole('heading', { level: 2, name: 'Edit tags' })).toHaveFocus();
    const title = await screen.findByRole('textbox', { name: 'Title' });
    expect(title).toHaveValue('Intro');
    await user.clear(title);
    await user.type(title, 'Opening');
    await user.click(screen.getByRole('button', { name: 'Clear Artist' }));
    expect(screen.getByText('Will be removed · was Band')).toBeInTheDocument();
    expect(screen.getByText('2 changes')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Review 1 changed file' }));
    const dialog = await screen.findByRole('dialog', { name: 'Review changes' });
    expect(within(dialog).getByText('Intro → Opening')).toBeInTheDocument();
    expect(within(dialog).getByText('Band → Removed')).toBeInTheDocument();
    await user.click(within(dialog).getByRole('button', { name: 'Save 1 file' }));

    await waitFor(() =>
      expect(refinementJobs).toEqual([
        [{ path: 'Inbox/a.flac', revision: 'rev-Inbox/a.flac', set: { title: 'Opening' }, clear: ['artist'] }],
      ]),
    );
    expect(await screen.findByRole('heading', { level: 2, name: 'Manual tag edit' })).toBeInTheDocument();
    expect(new URLSearchParams(window.location.search).get('job')).toBe('job-1');
  });

  it('shows missing tags as empty fields, keeps hidden lyrics and shows the embedded cover', async () => {
    const user = userEvent.setup();
    renderApp('/', { jobs: [], items: {}, refinement: { folders, files } });

    await user.click(await screen.findByRole('button', { name: 'Edit tags' }));
    await user.click(await screen.findByRole('button', { name: 'Open Inbox' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Select b.flac' }));
    await user.click(screen.getByRole('button', { name: 'Edit tags of 1 file' }));

    expect(await screen.findByRole('textbox', { name: 'Title' })).toHaveValue('');
    expect(screen.getByRole('textbox', { name: 'Album artist' })).toHaveValue('');
    expect(screen.getByRole('textbox', { name: 'Track number' })).toHaveValue('');
    expect(screen.getByPlaceholderText(/^Lyrics of .*80.* are kept\. Type to replace them\.$/)).toBeInTheDocument();
    const cover = screen.getByRole('img', { name: 'Embedded cover of b.flac' });
    expect(cover).toHaveAttribute('src', expect.stringContaining('/api/refinement/cover?path=Inbox%2Fb.flac&revision=rev-Inbox%2Fb.flac'));
    expect(screen.getByRole('button', { name: 'Review changes' })).toBeDisabled();
  });

  it('rejects a track number that is not a positive whole number', async () => {
    const user = userEvent.setup();
    renderApp('/', { jobs: [], items: {}, refinement: { folders, files } });
    await user.click(await screen.findByRole('button', { name: 'Edit tags' }));
    await user.click(await screen.findByRole('button', { name: 'Open Inbox' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    await user.click(screen.getByRole('button', { name: 'Edit tags of 1 file' }));

    const track = await screen.findByRole('textbox', { name: 'Track number' });
    await user.type(track, 'x');
    expect(track).toHaveValue('1');
    await user.clear(track);
    await user.type(track, '12');
    expect(track).toHaveValue('12');
  });

  it('reports files that are gone and keeps editing the others', async () => {
    const user = userEvent.setup();
    const { api } = renderApp('/', {
      jobs: [],
      items: {},
      refinement: { folders: { '': { directories: [], files: ['gone.flac', 'Inbox/a.flac'] } }, files },
    });
    expect(api).toBeDefined();

    await user.click(await screen.findByRole('button', { name: 'Edit tags' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Select all 2 files in this folder' }));
    await user.click(screen.getByRole('button', { name: 'Edit tags of 2 files' }));

    expect(await screen.findByText('1 file could not be opened')).toBeInTheDocument();
    expect(screen.getByText('/gone.flac')).toBeInTheDocument();
    expect(await screen.findByRole('textbox', { name: 'Title' })).toHaveValue('Intro');
    await user.click(screen.getByRole('button', { name: 'Remove them from the editor' }));
    expect(screen.queryByText('1 file could not be opened')).not.toBeInTheDocument();
  });

  it('keeps unsaved edits when going back to jobs and returning', async () => {
    const user = userEvent.setup();
    renderApp('/', { jobs: [], items: {}, refinement: { folders, files } });
    await user.click(await screen.findByRole('button', { name: 'Edit tags' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Select all 0 files in this folder' }).catch(() => screen.getByRole('button', { name: 'Open Inbox' })));
    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    await user.click(screen.getByRole('button', { name: 'Edit tags of 1 file' }));
    const title = await screen.findByRole('textbox', { name: 'Title' });
    await user.type(title, '!');

    await user.click(screen.getByRole('button', { name: 'Back to jobs' }));
    expect(await screen.findByRole('heading', { level: 2, name: 'New job' })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Edit tags' }));
    expect(await screen.findByRole('textbox', { name: 'Title' })).toHaveValue('Intro!');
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

  it('opens one file from its row with a fresh revision', async () => {
    const user = userEvent.setup();
    renderApp('/?job=job-1', { jobs: [job()], items: { 'job-1': items }, refinement: { files: library } });

    await user.click(await screen.findByRole('button', { name: 'Edit tags of a.flac' }));
    expect(await screen.findByRole('textbox', { name: 'Title' })).toHaveValue('Intro');
    expect(screen.getByText('1 file, 0 changed')).toBeInTheDocument();
  });

  it('opens the selected files at their current paths', async () => {
    const user = userEvent.setup();
    renderApp('/?job=job-1', { jobs: [job()], items: { 'job-1': items }, refinement: { files: library } });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    await user.click(screen.getByRole('checkbox', { name: 'Select b.flac' }));
    await user.click(screen.getByRole('button', { name: 'Edit tags of 2 files' }));

    expect(await screen.findByText('2 files, 0 changed')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Edit b.flac' })).toBeInTheDocument();
    expect(screen.getByText('/Library')).toBeInTheDocument();
  });

  it('labels files skipped because they changed', async () => {
    renderApp('/?job=job-1', { jobs: [job()], items: { 'job-1': items }, refinement: { files: library } });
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
    await user.click(await screen.findByRole('button', { name: 'Edit tags' }));
    await user.click(await screen.findByRole('button', { name: 'Open Inbox' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Select all 3 files in this folder' }));
    await user.click(screen.getByRole('button', { name: 'Edit tags of 3 files' }));
    await user.click(await screen.findByRole('tab', { name: 'Find release' }));
  }

  it('suggests tracks only from titles, shows evidence and applies only mapped files after review', async () => {
    const user = userEvent.setup();
    const { refinementJobs, releaseSearches } = renderApp('/', {
      jobs: [],
      items: {},
      refinement: { folders, files, releases: { 'Album': [summary] }, details },
    });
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
    expect(await screen.findByText('Applied to 2 files. Review and save to write the tags.')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Review 2 changed files' }));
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
    renderApp('/', { jobs: [], items: {}, refinement: { folders, files, releases: { 'Album': [summary] }, details } });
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
    renderApp('/', { jobs: [], items: {}, refinement: { folders, files, releases: { 'Album': [summary] }, details } });
    await openEditor(user);
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Album' }));
    expect(await screen.findByText('1 of 3 files mapped. 2 release tracks have no file.')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Pair the rest in list order' }));
    expect(screen.getByText('3 of 3 files mapped. 0 release tracks have no file.')).toBeInTheDocument();
  });

  it('shows why a catalog search failed', async () => {
    const user = userEvent.setup();
    const fake = createFakeApi({ jobs: [], items: {}, refinement: { folders, files } });
    const { ApiError } = await import('../../api/errors');
    fake.api.searchReleases = async () => {
      throw new ApiError(503, 'catalog_verification_required', 'verify');
    };
    window.history.replaceState(null, '', '/');
    render(
      <Providers api={fake.api}>
        <App />
      </Providers>,
    );
    await openEditor(user);
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    expect(
      await screen.findByText('The catalog asked for verification before it answers. Use another catalog, or try again later.'),
    ).toBeInTheDocument();
  });
});

describe('editor lifecycle', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('opens the file picker when the page is loaded directly at the edit view', async () => {
    renderApp('/?view=edit', { jobs: [], items: {}, refinement: { folders, files } });

    expect(await screen.findByRole('heading', { level: 2, name: 'Choose files to edit' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Edit tags' })).toHaveAttribute('aria-current', 'page');
    expect(await screen.findByRole('button', { name: 'Open Inbox' })).toBeInTheDocument();
  });

  it('stops loading files when the editor goes away', async () => {
    const user = userEvent.setup();
    const manyFiles = Array.from({ length: 20 }, (_, index) => `Inbox/${String(index).padStart(2, '0')}.flac`);
    window.history.replaceState(null, '', '/');
    const fake = createFakeApi({
      jobs: [],
      items: {},
      refinement: { folders: { '': { directories: [], files: manyFiles } }, files },
    });
    const requests: { path: string; signal: AbortSignal | undefined }[] = [];
    fake.api.getRefinementFile = (path, signal) => {
      requests.push({ path, signal });
      return new Promise(() => undefined);
    };
    const { unmount } = render(
      <Providers api={fake.api}>
        <App />
      </Providers>,
    );

    await user.click(await screen.findByRole('button', { name: 'Edit tags' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Select all 20 files in this folder' }));
    await user.click(screen.getByRole('button', { name: 'Edit tags of 20 files' }));
    await waitFor(() => expect(requests.length).toBeGreaterThan(0));
    expect(requests.length).toBeLessThan(20);

    const startedBeforeLeaving = requests.length;
    unmount();
    expect(requests.every((request) => request.signal?.aborted)).toBe(true);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(requests).toHaveLength(startedBeforeLeaving);
  });
});
