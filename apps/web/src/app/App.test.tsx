import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError } from '../api/errors';
import { createApi, MAX_ITEMS_PER_REQUEST } from '../api/client';
import { FilesPanel } from '../features/jobs/FilesPanel';
import { defaultTaggingOptions, TAGGING_CATALOGS_STORAGE_KEY } from '../features/tagging/options';
import { createFakeApi, makeItem, makeJob } from '../test/fakeApi';
import { App } from './App';
import { Providers } from './Providers';

function renderApp(path: string, state: Parameters<typeof createFakeApi>[0]) {
  window.history.replaceState(null, '', path);
  const fake = createFakeApi(state);
  render(
    <Providers api={fake.api}>
      <App />
    </Providers>,
  );
  return fake;
}

describe('batch workflow', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('selects every missing-tag file across pages and copies their actual paths', async () => {
    const user = userEvent.setup();
    const count = MAX_ITEMS_PER_REQUEST + 1;
    const missing = Array.from({ length: count }, (_, i) => makeItem(i, { actual_path: `Library/${i}.flac` }));
    const other = makeItem(count, { status: 'unchanged', reason: null, missing: [] });
    const job = makeJob({ kind: 'rename', skipped: count, unchanged: 1, missing_tags: count });
    const { api, itemRequests } = createFakeApi({ jobs: [job], items: { [job.id]: [...missing, other] } });
    const client = createApi();
    client.listJobItems = api.listJobItems;
    window.history.replaceState(null, '', '/?job=job-1');
    render(
      <Providers api={{ ...api, fetchAllJobItems: client.fetchAllJobItems }}>
        <FilesPanel job={job} onJobCreated={vi.fn()} onEditFiles={vi.fn()} />
      </Providers>,
    );
    await user.click(screen.getByText(`Select all ${count} files missing tags`));
    expect(await screen.findByText(`${count} files selected`)).toBeInTheDocument();
    const pages = itemRequests.filter((request) => request.limit === MAX_ITEMS_PER_REQUEST && request.reason === 'missing_tags');
    expect(pages.map((request) => request.offset)).toEqual([0, MAX_ITEMS_PER_REQUEST]);
    expect(new URLSearchParams(window.location.search).get('reason')).toBe('missing_tags');

    await user.click(screen.getByText('Copy selected paths'));
    expect((await navigator.clipboard.readText()).split('\n')).toEqual(missing.map((item) => item.actual_path));
  }, 15_000);

  it('copies all matching paths for a filter without selecting', async () => {
    const user = userEvent.setup();
    const items = [
      makeItem(1, { status: 'updated', reason: null, missing: [], path: 'a/old.flac', actual_path: 'a/new.flac' }),
      makeItem(2),
    ];
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
    renderApp('/?job=job-1', { jobs: [makeJob({ kind: 'rename', updated: 1, skipped: 1, missing_tags: 1 })], items: { 'job-1': items } });

    await user.click(await screen.findByRole('button', { name: 'Copy paths of all matching files' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('a/new.flac\nInbox/track-0002.flac'));
    expect(await screen.findByText('Copied 2 paths.')).toBeInTheDocument();
  });

  it('starts a rename job with the configured templates', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {} });

    await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Filename rename');
    const album = screen.getByRole('textbox', { name: 'Files with album tags' });
    await user.clear(album);
    await user.type(album, '{{track} {{title}');
    await user.click(screen.getByRole('button', { name: 'Start renaming' }));

    await waitFor(() =>
      expect(created).toEqual([
        { kind: 'rename', directory: '', options: { album_template: '{track} {title}', loose_template: '{artist} - {title}' } },
      ]),
    );
    await waitFor(() => expect(screen.getByRole('heading', { level: 2, name: 'Filename rename' })).toHaveFocus());
    await user.click(screen.getByRole('button', { name: /Job queue/ }));
    const queue = await screen.findByRole('dialog', { name: 'Job queue' });
    expect(within(queue).getByText('Filename rename')).toBeInTheDocument();
  });

  it('blocks a rename with an invalid template', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {} });

    await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Filename rename');
    const loose = screen.getByRole('textbox', { name: 'Files without album tags' });
    await user.clear(loose);
    await user.type(loose, 'no fields');
    await user.click(screen.getByRole('button', { name: 'Start renaming' }));

    expect(await screen.findByText('Use at least one field such as {title}.')).toBeInTheDocument();
    expect(created).toEqual([]);
  });

  it('browses server directories to choose a folder', async () => {
    const user = userEvent.setup();
    renderApp('/', {
      jobs: [],
      items: {},
      directories: { '': ['Albums', 'Inbox'], Inbox: ['Inbox/2026'] },
    });

    await user.click(await screen.findByRole('button', { name: 'Browse…' }));
    const dialog = await screen.findByRole('dialog', { name: 'Choose a folder' });
    await user.click(await within(dialog).findByRole('button', { name: 'Open Inbox' }));
    await user.click(await within(dialog).findByRole('button', { name: 'Use Inbox' }));

    expect(await screen.findByDisplayValue('/Inbox')).toBeInTheDocument();
  });

  it('keeps keyboard focus in the folder picker after opening a folder', async () => {
    const user = userEvent.setup();
    renderApp('/', { jobs: [], items: {}, directories: { '': ['Inbox'], Inbox: ['Inbox/2026'] } });

    await user.click(await screen.findByRole('button', { name: 'Browse…' }));
    const dialog = await screen.findByRole('dialog', { name: 'Choose a folder' });
    await user.click(await within(dialog).findByRole('button', { name: 'Open Inbox' }));

    expect(await within(dialog).findByRole('button', { name: 'Open 2026' })).toBeInTheDocument();
    expect(within(dialog).getByRole('textbox', { name: 'Filter folders' })).toHaveFocus();
  });

  it('shows the current file name first and the previous name second', async () => {
    renderApp('/?job=job-1', {
      jobs: [makeJob({ kind: 'rename', updated: 1 })],
      items: {
        'job-1': [makeItem(1, { status: 'updated', reason: null, missing: [], path: 'Inbox/01.flac', actual_path: 'Inbox/01 - Automatic.flac' })],
      },
    });

    expect(await screen.findByText('01 - Automatic.flac')).toBeInTheDocument();
    expect(screen.getByText('Was 01.flac')).toBeInTheDocument();
  });

  it('offers only relevant outcome filters for each job kind', async () => {
    const user = userEvent.setup();
    renderApp('/?job=job-1', { jobs: [makeJob({ kind: 'scan', unchanged: 1 })], items: { 'job-1': [] } });

    await screen.findByText('Filter by outcome');
    await user.click(screen.getAllByLabelText('Filter by outcome')[0]!);
    expect(await screen.findByRole('option', { name: 'Could not read file', hidden: true })).toBeInTheDocument();
    expect(screen.queryByRole('option', { name: 'Missing tags', hidden: true })).not.toBeInTheDocument();
    expect(screen.queryByRole('option', { name: 'Destination exists', hidden: true })).not.toBeInTheDocument();
  });

  it('reports absent metadata and read counts for a scan', async () => {
    renderApp('/?job=job-1', {
      jobs: [makeJob({ kind: 'scan', unchanged: 2, failed: 1 })],
      items: {
        'job-1': [
          makeItem(1, { status: 'unchanged', reason: null, missing: [], media: { has_cover: false, title: null, artist: null, album: null, track: null, lyrics_bytes: null } }),
          makeItem(2, { status: 'unchanged', reason: null, missing: [], media: { has_cover: false, title: 'Song', artist: 'Band', album: null, track: null, lyrics_bytes: null } }),
          makeItem(3, { status: 'failed', reason: 'read_failed', missing: [], media: null }),
        ],
      },
    });

    expect(await screen.findByText('Files read')).toBeInTheDocument();
    expect(screen.queryByText('Missing tags')).not.toBeInTheDocument();
    expect(await screen.findAllByText('No tags or cover found')).toHaveLength(2);
    expect(screen.getByText('Band — Song')).toBeInTheDocument();
  });

  it('labels unknown reasons generically and copies the source path when the actual path is blank', async () => {
    const user = userEvent.setup();
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
    renderApp('/?job=job-1', {
      jobs: [makeJob({ kind: 'rename', failed: 1 })],
      items: { 'job-1': [makeItem(1, { status: 'failed', reason: 'future_reason', missing: [], actual_path: '' })] },
    });

    expect(await screen.findByText('Other reason (future_reason)')).toBeInTheDocument();
    expect(screen.queryByText('Renamed to')).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Copy paths of all matching files' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('Inbox/track-0001.flac'));
  });

  it('replaces a prior selection with exactly the missing-tag files', async () => {
    const user = userEvent.setup();
    const missing = Array.from({ length: 12 }, (_, index) => makeItem(index));
    const moved = Array.from({ length: 85 }, (_, index) =>
      makeItem(100 + index, { status: 'updated', reason: null, missing: [], actual_path: `Library/song-${index}.flac` }),
    );
    const collisions = Array.from({ length: 3 }, (_, index) => makeItem(200 + index, { reason: 'destination_exists', missing: [] }));
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
    renderApp('/?job=job-1&reason=destination_exists', {
      jobs: [makeJob({ kind: 'rename', updated: 85, skipped: 15, missing_tags: 12 })],
      items: { 'job-1': [...missing, ...moved, ...collisions] },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select track-0200.flac' }));
    expect(await screen.findByText('1 file selected')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Select all 12 files missing tags' }));
    expect(await screen.findByText('12 files selected')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Copy selected paths' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    expect((writeText.mock.calls[0]?.[0] as string).split('\n')).toEqual(missing.map((item) => item.path));
  });

  it('disables bulk actions while the job is still writing results', async () => {
    renderApp('/?job=job-1', {
      jobs: [makeJob({ kind: 'rename', status: 'running', skipped: 2, missing_tags: 2 })],
      items: { 'job-1': [makeItem(1), makeItem(2)] },
    });

    expect(await screen.findByRole('button', { name: 'Select all 2 files missing tags' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Copy paths of all matching files' })).toBeDisabled();
  });

  describe('tagging', () => {
    it('starts a folder tag job with the chosen match mode and overwrite setting', async () => {
      const user = userEvent.setup();
      const { created } = renderApp('/', { jobs: [], items: {} });

      await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Tag files');
      expect(screen.getByRole('checkbox', { name: 'Overwrite existing tags' })).not.toBeChecked();
      await user.click(screen.getByRole('radio', { name: 'Relaxed' }));
      await user.click(screen.getByRole('checkbox', { name: 'Overwrite existing tags' }));
      await user.click(screen.getByRole('button', { name: 'Start tagging' }));

      await waitFor(() =>
        expect(created).toEqual([{ kind: 'tag', directory: '', tagging: { ...defaultTaggingOptions(), match_mode: 'relaxed', overwrite: true } }]),
      );
      const summary = await screen.findByRole('region', { name: 'Tag files' });
      expect(within(summary).getByText('Relaxed')).toBeInTheDocument();
      expect(within(summary).getByText('Overwritten')).toBeInTheDocument();
      expect(within(summary).queryByText('Missing tags')).not.toBeInTheDocument();
    });

    it('tags every missing-tag file through a server-side reference to the job', async () => {
      const user = userEvent.setup();
      window.localStorage.setItem(TAGGING_CATALOGS_STORAGE_KEY, JSON.stringify(['netease', 'musicbrainz']));
      const count = MAX_ITEMS_PER_REQUEST + 1;
      const missing = Array.from({ length: count }, (_, index) => makeItem(index));
      const { created, itemRequests } = renderApp('/?job=job-1&reason=destination_exists', {
        jobs: [makeJob({ kind: 'rename', directory: 'Inbox', skipped: count, missing_tags: count })],
        items: { 'job-1': missing },
        refinement: { catalogs: ['musicbrainz', 'netease'] },
      });

      const files = within(await screen.findByRole('region', { name: 'Files' }));
      expect(await files.findByText('No files match this filter.')).toBeInTheDocument();
      await user.click(files.getByRole('button', { name: `Tag all ${count} files missing tags` }));
      const dialog = await screen.findByRole('dialog', { name: 'Tag files' });
      expect(within(dialog).getByText(`Tag the ${count} files missing tags in /Inbox.`)).toBeInTheDocument();
      expect(within(dialog).getByRole('checkbox', { name: 'Remember sources and order' })).toBeChecked();
      await user.click(within(dialog).getByRole('checkbox', { name: 'Select all fields' }));
      await user.click(within(dialog).getByRole('checkbox', { name: 'Lyrics' }));
      await user.click(within(dialog).getByRole('radio', { name: 'Relaxed' }));
      await user.click(within(dialog).getByRole('button', { name: 'Start tagging' }));

      await waitFor(() =>
        expect(created).toEqual([
          {
            kind: 'tag',
            directory: 'Inbox',
            tagging: { ...defaultTaggingOptions(), catalogs: ['netease', 'musicbrainz'], fields: ['lyrics'], match_mode: 'relaxed' },
            selection: { mode: 'missing_tags', job_id: 'job-1' },
          },
        ]),
      );
      await waitFor(() => expect(dialog).not.toBeInTheDocument());
      expect(await screen.findByRole('heading', { level: 2, name: 'Tag files' })).toBeInTheDocument();
      expect(itemRequests).not.toContainEqual(expect.objectContaining({ reason: 'missing_tags' }));
      expect(itemRequests).not.toContainEqual(expect.objectContaining({ limit: MAX_ITEMS_PER_REQUEST }));
    });

    it('tags the selected subset by actual path and leaves out files at an unknown location', async () => {
      const user = userEvent.setup();
      const { created } = renderApp('/?job=job-1', {
        jobs: [makeJob({ kind: 'rename', directory: 'Inbox', updated: 1, failed: 2 })],
        items: {
          'job-1': [
            makeItem(1, { status: 'updated', reason: null, missing: [], path: 'Inbox/a.flac', actual_path: 'Inbox/A - Song.flac' }),
            makeItem(2, { status: 'failed', reason: 'rename_unverified', missing: [], path: 'Inbox/b.flac', actual_path: '' }),
            makeItem(3, { status: 'failed', reason: 'rename_failed', missing: [], path: 'Inbox/c.flac', actual_path: 'Inbox/c.flac' }),
          ],
        },
      });

      const firstFile = await screen.findByRole('checkbox', { name: 'Select A - Song.flac' });
      expect(screen.queryByRole('button', { name: 'Tag 0 selected files' })).not.toBeInTheDocument();
      await user.click(firstFile);
      await user.click(screen.getByRole('checkbox', { name: 'Select b.flac' }));
      await user.click(screen.getByRole('checkbox', { name: 'Select c.flac' }));
      await user.click(screen.getByRole('button', { name: 'Tag 3 selected files' }));

      const dialog = await screen.findByRole('dialog', { name: 'Tag files' });
      expect(within(dialog).getByText('Tag 2 selected files in /Inbox.')).toBeInTheDocument();
      expect(within(dialog).getByText('1 selected file is left out because its current location is unknown.')).toBeInTheDocument();
      await user.click(within(dialog).getByRole('button', { name: 'Start tagging' }));

      await waitFor(() =>
        expect(created).toEqual([
          {
            kind: 'tag',
            directory: 'Inbox',
            tagging: defaultTaggingOptions(),
            selection: { mode: 'paths', paths: ['Inbox/A - Song.flac', 'Inbox/c.flac'] },
          },
        ]),
      );
    });

    it('shows a translated message when the server rejects the selection', async () => {
      const user = userEvent.setup();
      renderApp('/?job=job-1', {
        jobs: [makeJob({ kind: 'rename', directory: 'Inbox', skipped: 1, missing_tags: 1 })],
        items: { 'job-1': [makeItem(1)] },
        createFailure: new ApiError(400, 'invalid_selection', 'invalid_selection'),
      });

      await user.click(await screen.findByRole('button', { name: 'Tag the file missing tags' }));
      const dialog = await screen.findByRole('dialog', { name: 'Tag files' });
      await user.click(within(dialog).getByRole('button', { name: 'Start tagging' }));

      expect(await within(dialog).findByRole('alert')).toHaveTextContent(
        'The selection is not valid. Select files from a finished job and try again.',
      );
      expect(within(dialog).getByRole('button', { name: 'Start tagging' })).toBeEnabled();
    });

    it('offers tagging only after the job has finished', async () => {
      renderApp('/?job=job-1', {
        jobs: [makeJob({ kind: 'rename', status: 'running', skipped: 2, missing_tags: 2 })],
        items: { 'job-1': [makeItem(1), makeItem(2)] },
      });

      expect(await screen.findByRole('button', { name: 'Tag all 2 files missing tags' })).toBeDisabled();
    });

    it('labels tag results and offers matching outcome filters', async () => {
      const user = userEvent.setup();
      renderApp('/?job=job-1', {
        jobs: [makeJob({ kind: 'tag', tagging: defaultTaggingOptions(), skipped: 1 })],
        items: { 'job-1': [makeItem(1, { reason: 'no_match', missing: [] })] },
      });

      const files = within(await screen.findByRole('list', { name: 'Files in this job' }));
      expect(await files.findByText('No match found')).toBeInTheDocument();
      expect(screen.getByText('Strict', { selector: 'dd' })).toBeInTheDocument();
      expect(screen.getByText('Kept, missing tags filled in')).toBeInTheDocument();
      await user.click(screen.getAllByLabelText('Filter by outcome')[0]!);
      expect(await screen.findByRole('option', { name: 'Several matches found', hidden: true })).toBeInTheDocument();
      expect(screen.getByRole('option', { name: 'Filesystem cannot safely replace files', hidden: true })).toBeInTheDocument();
      expect(screen.queryByRole('option', { name: 'Destination exists', hidden: true })).not.toBeInTheDocument();
    });
  });

  describe('archiving', () => {
    const movedItems = [
      makeItem(1, { status: 'updated', reason: null, missing: [], path: 'Inbox/a.flac', actual_path: 'Archive/Artist A/a.flac' }),
      makeItem(2, { status: 'updated', reason: null, missing: [], path: 'Inbox/b.flac', actual_path: 'Archive/Artist A/b.flac' }),
      makeItem(3, { status: 'updated', reason: null, missing: [], path: 'Inbox/c.flac', actual_path: 'Archive/Artist B/c.flac' }),
      makeItem(4, { status: 'unchanged', reason: null, missing: [], path: 'Inbox/d.flac', actual_path: 'Inbox/d.flac' }),
    ];
    const archiveJob = () =>
      makeJob({
        kind: 'archive_tracks',
        directory: 'Inbox',
        updated: 3,
        unchanged: 1,
        archive: { destination: 'Archive', directory_template: '{artist}', filename_template: null, include_album_tracks: false },
      });

    it('starts an archive job with an explicitly chosen music root destination', async () => {
      const user = userEvent.setup();
      const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Archive'] } });

      await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Archive loose tracks');
      await user.click(screen.getByRole('button', { name: 'Start archiving' }));
      expect(await screen.findByText('Choose a destination folder.')).toBeInTheDocument();
      expect(created).toEqual([]);

      await user.click(screen.getByRole('button', { name: 'Choose destination…' }));
      const dialog = await screen.findByRole('dialog', { name: 'Choose the destination folder' });
      await user.click(await within(dialog).findByRole('button', { name: 'Use this folder' }));
      expect(screen.getByRole('textbox', { name: /Destination folder/ })).toHaveValue('Music root');
      expect(screen.getByText('Example: track01.flac is moved to /Example Artist/track01.flac.')).toBeInTheDocument();

      await user.click(screen.getByRole('button', { name: 'Start archiving' }));
      await waitFor(() =>
        expect(created).toEqual([
          {
            kind: 'archive_tracks',
            directory: '',
            archive: { destination: '', directory_template: '{artist}', filename_template: null, include_album_tracks: false },
          },
        ]),
      );
      expect(await screen.findByRole('heading', { level: 2, name: 'Archive loose tracks' })).toBeInTheDocument();
    });

    it('offers every template field for folder and file names and accepts a literal file name', async () => {
      const user = userEvent.setup();
      const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Archive'] } });

      await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Archive loose tracks');
      await user.click(screen.getByRole('radio', { name: /Custom folders/ }));
      await user.click(screen.getByRole('checkbox', { name: 'Rename files while archiving' }));
      for (const label of ['Folder template', 'File name template']) {
        for (const field of ['artist', 'album_artist', 'album', 'date', 'disc', 'track', 'title']) {
          expect(screen.getByRole('button', { name: `${label}: Insert ${field}` })).toBeInTheDocument();
        }
      }
      const filename = screen.getByRole('textbox', { name: 'File name template' });
      await user.clear(filename);
      await user.type(filename, 'Archived');
      await user.click(screen.getByRole('button', { name: 'Choose destination…' }));
      const dialog = await screen.findByRole('dialog', { name: 'Choose the destination folder' });
      await user.click(await within(dialog).findByRole('button', { name: 'Open Archive' }));
      await user.click(await within(dialog).findByRole('button', { name: 'Use Archive' }));
      await user.click(screen.getByRole('button', { name: 'Start archiving' }));

      await waitFor(() =>
        expect(created).toEqual([
          {
            kind: 'archive_tracks',
            directory: '',
            archive: {
              destination: 'Archive',
              directory_template: '{artist}/Singles',
              filename_template: 'Archived',
              include_album_tracks: false,
            },
          },
        ]),
      );
    });

    it('shows old and new folders and the archive counts of a finished job', async () => {
      const { itemRequests, reasonCountRequests } = renderApp('/?job=job-1', {
        jobs: [{ ...archiveJob(), skipped: 14, missing_tags: 7, failed: 1 }],
        items: {
          'job-1': [
            ...movedItems,
            ...Array.from({ length: 5 }, (_, index) => makeItem(10 + index, { reason: 'album_track_excluded', missing: [] })),
            ...Array.from({ length: 2 }, (_, index) => makeItem(20 + index, { reason: 'destination_exists', missing: [] })),
          ],
        },
      });

      const first = (await screen.findByRole('checkbox', { name: 'Select a.flac' })).closest('[role="listitem"]') as HTMLElement;
      expect(within(first).getByText('Old folder')).toBeInTheDocument();
      expect(within(first).getByText('/Inbox')).toBeInTheDocument();
      expect(within(first).getByText('New folder')).toBeInTheDocument();
      expect(within(first).getByText('/Archive/Artist A')).toBeInTheDocument();
      expect(within(first).getByText('Moved')).toBeInTheDocument();
      for (const [label, value] of [
        ['Moved', '3'],
        ['Unchanged', '1'],
        ['Album tracks left out', '5'],
        ['Missing tags', '7'],
        ['Name collisions', '2'],
        ['Errors', '1'],
      ] as const) {
        const tile = screen.getByText(label, { selector: 'dt' }).parentElement;
        await waitFor(() => expect(tile?.querySelector('dd')).toHaveTextContent(new RegExp(`^${value}$`)));
      }
      expect(reasonCountRequests).toEqual(['job-1']);
      expect(itemRequests.every((request) => request.reason === undefined)).toBe(true);
    });

    it('tags and archives files moved out of the source folder with a scope that contains them', async () => {
      const user = userEvent.setup();
      const { created } = renderApp('/?job=job-1', { jobs: [archiveJob()], items: { 'job-1': movedItems } });

      await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
      await user.click(screen.getByRole('checkbox', { name: 'Select b.flac' }));
      await user.click(screen.getByRole('button', { name: 'Tag 2 selected files' }));
      let dialog = await screen.findByRole('dialog', { name: 'Tag files' });
      expect(within(dialog).getByText('Tag 2 selected files in /Archive/Artist A.')).toBeInTheDocument();
      await user.click(within(dialog).getByRole('button', { name: 'Start tagging' }));
      await waitFor(() =>
        expect(created.at(-1)).toMatchObject({
          kind: 'tag',
          directory: 'Archive/Artist A',
          selection: { mode: 'paths', paths: ['Archive/Artist A/a.flac', 'Archive/Artist A/b.flac'] },
        }),
      );
    });

    it('widens the scope to the music root for a mixed selection and keeps the archive options', async () => {
      const user = userEvent.setup();
      window.localStorage.setItem(
        'musicdrawer.archive-options',
        JSON.stringify({ destination: 'Archive', layout: 'artist' }),
      );
      const { created } = renderApp('/?job=job-1', { jobs: [archiveJob()], items: { 'job-1': movedItems } });

      await user.click(await screen.findByRole('checkbox', { name: 'Select c.flac' }));
      await user.click(screen.getByRole('checkbox', { name: 'Select d.flac' }));
      await user.click(screen.getByRole('button', { name: 'Archive selected files' }));
      const dialog = await screen.findByRole('dialog', { name: 'Archive files' });
      expect(within(dialog).getByText('Archive 2 selected files from Music root.')).toBeInTheDocument();
      await user.click(within(dialog).getByRole('button', { name: 'Start archiving' }));

      await waitFor(() =>
        expect(created).toEqual([
          {
            kind: 'archive_tracks',
            directory: '',
            archive: { destination: 'Archive', directory_template: '{artist}', filename_template: null, include_album_tracks: false },
            selection: { mode: 'paths', paths: ['Archive/Artist B/c.flac', 'Inbox/d.flac'] },
          },
        ]),
      );
    });

    it('keeps the source folder when every selected file is still inside it', async () => {
      const user = userEvent.setup();
      window.localStorage.setItem('musicdrawer.archive-options', JSON.stringify({ destination: 'Archive' }));
      const { created } = renderApp('/?job=job-1', { jobs: [archiveJob()], items: { 'job-1': movedItems } });

      await user.click(await screen.findByRole('checkbox', { name: 'Select d.flac' }));
      await user.click(screen.getByRole('button', { name: 'Archive selected files' }));
      const dialog = await screen.findByRole('dialog', { name: 'Archive files' });
      expect(within(dialog).getByText('Archive 1 selected file from /Inbox.')).toBeInTheDocument();
      await user.click(within(dialog).getByRole('button', { name: 'Start archiving' }));

      await waitFor(() => expect(created.at(-1)).toMatchObject({ directory: 'Inbox', selection: { paths: ['Inbox/d.flac'] } }));
    });

    it('labels the cross-device outcome, offers it as a filter and counts it without listing files', async () => {
      const user = userEvent.setup();
      const items = Array.from({ length: 3 }, (_, index) => makeItem(index, { reason: 'cross_device', missing: [] }));
      const { itemRequests } = renderApp('/?job=job-1&reason=cross_device', {
        jobs: [{ ...archiveJob(), skipped: 3 }],
        items: { 'job-1': items },
      });

      const files = within(await screen.findByRole('list', { name: 'Files in this job' }));
      expect(await files.findAllByText('Destination is on another filesystem')).toHaveLength(3);
      expect(await screen.findByRole('button', { name: 'Select all 3 matching files' })).toBeInTheDocument();
      await user.click(screen.getAllByLabelText('Filter by outcome')[0]!);
      expect(await screen.findByRole('option', { name: 'Destination is on another filesystem', hidden: true })).toBeInTheDocument();
      expect(itemRequests.every((request) => request.reason === 'cross_device')).toBe(true);
    });

    it('tags the missing-tag files of an archive job with the job folder, not a path scope', async () => {
      const user = userEvent.setup();
      const { created } = renderApp('/?job=job-1', {
        jobs: [{ ...archiveJob(), skipped: 4, missing_tags: 4 }],
        items: { 'job-1': movedItems },
      });

      await user.click(await screen.findByRole('button', { name: 'Tag all 4 files missing tags' }));
      const dialog = await screen.findByRole('dialog', { name: 'Tag files' });
      expect(within(dialog).getByText('Tag the 4 files missing tags in /Inbox.')).toBeInTheDocument();
      await user.click(within(dialog).getByRole('button', { name: 'Start tagging' }));

      await waitFor(() =>
        expect(created.at(-1)).toMatchObject({ kind: 'tag', directory: 'Inbox', selection: { mode: 'missing_tags', job_id: 'job-1' } }),
      );
    });
  });
});
