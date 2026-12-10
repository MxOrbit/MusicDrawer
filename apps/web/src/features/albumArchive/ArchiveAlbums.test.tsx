import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { createFakeApi, makeItem, makeJob } from '../../test/fakeApi';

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

const archivedItems = [
  makeItem(1, {
    status: 'updated',
    reason: null,
    missing: [],
    path: 'Inbox/Album One/CD1/01.flac',
    actual_path: 'Shelf/Artist/Album One/CD1/01.flac',
  }),
  makeItem(2, { status: 'skipped', reason: 'album_partial_selection', missing: [], path: 'Inbox/Album Two/01.flac', actual_path: 'Inbox/Album Two/01.flac' }),
  makeItem(3, { status: 'skipped', reason: 'album_mixed_releases', missing: [], path: 'Inbox/Mixed/01.flac', actual_path: 'Inbox/Mixed/01.flac' }),
  makeItem(4, { status: 'skipped', reason: 'album_archive_unsafe', missing: [], path: 'Inbox/Linked/01.flac', actual_path: 'Inbox/Linked/01.flac' }),
];

const scanItems = [
  makeItem(1, { status: 'unchanged', reason: null, missing: [], path: 'Inbox/Album One/01.flac', actual_path: 'Inbox/Album One/01.flac' }),
  makeItem(2, { status: 'unchanged', reason: null, missing: [], path: 'Inbox/Album One/02.flac', actual_path: 'Inbox/Album One/02.flac' }),
  makeItem(3, { status: 'unchanged', reason: null, missing: [], path: 'Inbox/Album Two/01.flac', actual_path: 'Inbox/Album Two/01.flac' }),
];

const archiveJob = () =>
  makeJob({
    kind: 'archive_albums',
    directory: 'Inbox',
    updated: 1,
    skipped: 3,
    archive_albums: { destination: 'Shelf', directory_template: '{album_artist}/{album}' },
  });

async function chooseDestination(user: ReturnType<typeof userEvent.setup>, scope: HTMLElement | null, folder: string) {
  const opener = scope === null ? screen.getByRole('button', { name: 'Choose destination…' }) : within(scope).getByRole('button', { name: 'Choose destination…' });
  await user.click(opener);
  const picker = await screen.findByRole('dialog', { name: 'Choose the destination folder' });
  await user.click(await within(picker).findByRole('button', { name: `Open ${folder}` }));
  await user.click(await within(picker).findByRole('button', { name: `Use ${folder}` }));
}

describe('archive albums', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('starts a batch job only after a destination is chosen and sends no selection', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Shelf'] } });

    await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Archive albums');
    expect(screen.getByLabelText('Album artist / Album')).toBeChecked();
    expect(screen.getByText('Example: the album folder is moved to /[destination]/Example Artist/Example Album. Its files, disc folders, lyrics, covers and booklets keep their names.')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    expect(await screen.findByText('Choose a destination folder.')).toBeInTheDocument();
    expect(created).toEqual([]);

    await chooseDestination(user, null, 'Shelf');
    await user.click(screen.getByRole('radio', { name: 'Album only' }));
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));

    await waitFor(() =>
      expect(created).toEqual([
        { kind: 'archive_albums', directory: '', archive_albums: { destination: 'Shelf', directory_template: '{album}' } },
      ]),
    );
    expect(await screen.findByRole('heading', { level: 2, name: 'Archive albums' })).toBeInTheDocument();
  });

  it('blocks a custom template that uses a tag an album folder cannot use', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem('musicdrawer.archive-albums-options', JSON.stringify({ destination: 'Shelf' }));
    const { created } = renderApp('/', { jobs: [], items: {} });

    await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Archive albums');
    await user.click(screen.getByRole('radio', { name: 'Custom' }));
    const template = screen.getByRole('textbox', { name: 'Album folder template' });
    await user.clear(template);
    await user.type(template, '{{title}');
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    expect(await screen.findByText(/Unknown field \{title\}/)).toBeInTheDocument();
    expect(screen.getByText('Fix the template to see an example.')).toBeInTheDocument();
    expect(created).toEqual([]);

    await user.clear(template);
    await user.click(screen.getByRole('button', { name: 'Album folder template: Insert album_artist' }));
    expect(template).toHaveValue('{album_artist}');
    await waitFor(() => expect(template).toHaveFocus());
    await user.type(template, '/{{album}');
    expect(template).toHaveValue('{album_artist}/{album}');
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ archive_albums: { destination: 'Shelf', directory_template: '{album_artist}/{album}' } }),
    );
  });

  it('archives the albums of the selected files from their folder and remembers the choices', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/?job=job-1', {
      jobs: [makeJob({ kind: 'scan', directory: 'Inbox', unchanged: 3 })],
      items: { 'job-1': scanItems },
      directories: { '': ['Shelf'] },
    });

    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    const boxes = await screen.findAllByRole('checkbox');
    await user.click(boxes[0]!);
    await user.click(boxes[1]!);
    await user.click(screen.getByRole('button', { name: 'Archive selected albums' }));

    const dialog = await screen.findByRole('dialog', { name: 'Archive albums' });
    expect(within(dialog).getByText('Archive the albums of 2 selected files from /Inbox.')).toBeInTheDocument();
    expect(within(dialog).getByText(/moved only when every file in it is selected/)).toBeInTheDocument();
    await chooseDestination(user, dialog, 'Shelf');
    await user.click(within(dialog).getByRole('button', { name: 'Start archiving albums' }));

    await waitFor(() =>
      expect(created).toEqual([
        {
          kind: 'archive_albums',
          directory: 'Inbox',
          archive_albums: { destination: 'Shelf', directory_template: '{album_artist}/{album}' },
          selection: { mode: 'paths', paths: ['Inbox/Album One/01.flac', 'Inbox/Album One/02.flac'] },
        },
      ]),
    );
    expect(JSON.parse(window.localStorage.getItem('musicdrawer.archive-albums-options') ?? '{}')).toMatchObject({ destination: 'Shelf' });
  });

  it('keeps its options apart from the loose-track archive and grouping options', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem('musicdrawer.archive-options', JSON.stringify({ destination: 'Archive' }));
    window.localStorage.setItem('musicdrawer.group-albums-options', JSON.stringify({ destination: 'Albums' }));
    window.localStorage.setItem('musicdrawer.archive-albums-options', JSON.stringify({ destination: 'Shelf' }));
    const { created } = renderApp('/', { jobs: [], items: {} });

    await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Archive albums');
    expect(screen.getByRole('textbox', { name: 'Destination folder' })).toHaveValue('/Shelf');
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    await waitFor(() => expect(created.at(-1)).toMatchObject({ kind: 'archive_albums', archive_albums: { destination: 'Shelf' } }));
    const request = created.at(-1) as { archive?: unknown; group_albums?: unknown };
    expect(request.archive).toBeUndefined();
    expect(request.group_albums).toBeUndefined();
  });

  it('shows the options, counts, reasons and new folders of a finished job', async () => {
    const user = userEvent.setup();
    renderApp('/?job=job-1', { jobs: [archiveJob()], items: { 'job-1': archivedItems } });

    expect(await screen.findByRole('heading', { level: 2, name: 'Archive albums' })).toBeInTheDocument();
    expect(screen.getByText('/Shelf', { selector: 'dd' })).toBeInTheDocument();
    expect(screen.getByText('{album_artist}/{album}', { selector: 'dd' })).toBeInTheDocument();
    for (const [label, value] of [
      ['Moved', '1'],
      ['Tracks in partial selections', '1'],
      ['Tracks in mixed-release folders', '1'],
      ['Tracks in unsafe folders', '1'],
    ] as const) {
      const tile = (await screen.findAllByText(label, { selector: 'dt' }))[0]!.parentElement!;
      await waitFor(() => expect(within(tile).getByText(value, { selector: 'dd' })).toBeInTheDocument());
    }
    expect(screen.getByText('/Shelf/Artist/Album One/CD1')).toBeInTheDocument();
    const files = within(screen.getByRole('list', { name: 'Files in this job' }));
    expect(files.getByText('Not every file of the album was selected')).toBeInTheDocument();
    expect(files.getByText('Folder holds more than one release')).toBeInTheDocument();
    expect(files.getByText('Folder has unknown files or links, or is not safe to move')).toBeInTheDocument();

    await user.click(screen.getAllByLabelText('Filter by outcome')[0]!);
    for (const name of [
      'Not every file of the album was selected',
      'Album tags are incomplete',
      'Missing tags (0)',
      'Folder holds more than one release',
      'Album tags are ambiguous',
      'Folder has unknown files or links, or is not safe to move',
      'Destination exists',
      'Destination is on another filesystem',
      'Album archive conflict',
      'Filesystem cannot safely move album folders',
      'Archiving could not be verified; will retry after a restart',
      'Album archiving failed',
      'File changed during the job',
      'Template produced an invalid file name',
    ]) {
      expect(await screen.findByRole('option', { name, hidden: true })).toBeInTheDocument();
    }
  });

  it('offers the missing-tags follow-up with the job folder', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/?job=job-1', {
      jobs: [{ ...archiveJob(), skipped: 2, missing_tags: 2 }],
      items: {
        'job-1': [
          makeItem(1, { missing: ['album_artist'], reason: 'album_incomplete_metadata' }),
          makeItem(2, { missing: ['album', 'date'], reason: 'album_incomplete_metadata' }),
        ],
      },
    });

    expect(await screen.findByText('Missing album artist')).toBeInTheDocument();
    expect(screen.getByText('Missing album')).toBeInTheDocument();
    expect(screen.getAllByText('Album tags are incomplete').length).toBeGreaterThan(0);
    expect(screen.getByRole('button', { name: 'Select all 2 files missing tags' })).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Tag all 2 files missing tags' }));
    const dialog = await screen.findByRole('dialog', { name: 'Tag files' });
    expect(within(dialog).getByText('Tag the 2 files missing tags in /Inbox.')).toBeInTheDocument();
    await user.click(within(dialog).getByRole('button', { name: 'Start tagging' }));
    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ kind: 'tag', directory: 'Inbox', selection: { mode: 'missing_tags', job_id: 'job-1' } }),
    );
  });
});
