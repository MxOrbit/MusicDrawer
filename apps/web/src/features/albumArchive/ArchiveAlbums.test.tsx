import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import type { ArchiveAlbumsOptions } from '../../api/types';
import { appI18n } from '../../i18n';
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

async function runFromMenu(user: ReturnType<typeof userEvent.setup>, name: string) {
  await user.click(await screen.findByRole('button', { name: 'Run' }));
  await user.click(await screen.findByRole('menuitem', { name, hidden: true }));
}

async function organizeSelected(user: ReturnType<typeof userEvent.setup>, name: string) {
  const bar = await screen.findByRole('region', { name: 'Actions for selected files' });
  const organize = within(bar).queryByRole('button', { name: 'Organize' });
  await user.click(organize ?? within(bar).getByRole('button', { name: 'More' }));
  await user.click(await screen.findByRole('menuitem', { name, hidden: true }));
  return screen.findByRole('complementary', { name: 'Inspector' });
}

describe('archive albums', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('starts a batch job in the music root by default and sends no selection', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Shelf'] } });

    await runFromMenu(user, 'Archive albums');
    expect(screen.getByLabelText('Album artist / Album')).toBeChecked();
    expect(screen.getByRole('textbox', { name: 'Destination folder' })).toHaveValue('Music root');
    expect(screen.getByText('Example destination folder · /Example Artist/Example Album')).toBeInTheDocument();

    await chooseDestination(user, null, 'Shelf');
    await user.click(screen.getByRole('radio', { name: 'Album (Release date)' }));
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));

    await waitFor(() =>
      expect(created).toEqual([
        {
          kind: 'archive_albums',
          directory: '',
          archive_albums: { destination: 'Shelf', directory_template: '{album} ({date})', lookup_release_date: true, prefer_cache: true, catalogs: ['musicbrainz'], match_mode: 'strict' },
        },
      ]),
    );
    await waitFor(() => expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument());
  });

  it('shows online settings for artist or date templates and the date hint only where relevant', async () => {
    const user = userEvent.setup();
    renderApp('/', { jobs: [], items: {}, directories: {} });
    const hint = (key: string) => screen.queryAllByText(appI18n.t(key)).length;
    const lookup = () => screen.queryByRole('checkbox', { name: appI18n.t('archiveAlbums.lookupReleaseDate') });
    const cache = () => screen.queryByRole('checkbox', { name: 'Prefer cached source data' });
    const template = () => screen.getByRole('textbox', { name: 'Album folder template' });

    await runFromMenu(user, 'Archive albums');
    expect(lookup()).toBeChecked();
    expect(hint('archiveAlbums.dateHint')).toBe(0);
    expect(cache()).toBeChecked();
    expect(screen.getByLabelText('Strict', { exact: true })).toBeChecked();
    expect(screen.getByText(appI18n.t('archiveAlbums.matchModeDescription.strict'))).toBeInTheDocument();
    for (const preset of ['Album artist / Album (Date)', 'Album (Release date) - Album artist', 'Album (Release date)']) {
      await user.click(screen.getByRole('radio', { name: preset }));
      expect(lookup()).toBeChecked();
      expect([hint('archiveAlbums.dateHint'), hint('archiveAlbums.offlineDateHint')]).toEqual([1, 0]);
    }
    expect(await screen.findByRole('combobox', { name: 'Metadata sources' })).toBeInTheDocument();
    expect(screen.getByText(appI18n.t('archiveAlbums.catalogOrder'))).toBeInTheDocument();

    expect(cache()).toBeChecked();
    await user.click(cache()!);
    await user.click(lookup()!);
    expect([hint('archiveAlbums.dateHint'), hint('archiveAlbums.offlineDateHint')]).toEqual([0, 1]);
    expect(screen.queryByRole('combobox', { name: 'Metadata sources' })).not.toBeInTheDocument();
    expect(screen.queryByLabelText('Strict', { exact: true })).not.toBeInTheDocument();
    expect(cache()).toBeNull();
    await user.click(lookup()!);
    expect(cache()).not.toBeChecked();
    await user.click(lookup()!);

    await user.click(screen.getByRole('radio', { name: 'Custom' }));
    fireEvent.change(template(), { target: { value: '{date}/{album}' } });
    expect([lookup(), hint('archiveAlbums.offlineDateHint')]).toEqual([expect.anything(), 0]);
    fireEvent.change(template(), { target: { value: '{album}' } });
    expect(lookup()).toBeNull();
  });

  it('starts from the sources tagging remembers and saves a new order the way tagging does', async () => {
    const user = userEvent.setup();
    const { created, taggingPreference } = renderApp('/', {
      jobs: [], items: {}, directories: {},
      refinement: { catalogs: ['musicbrainz', 'discogs'] },
      taggingPreference: ['discogs', 'musicbrainz'],
    });

    await runFromMenu(user, 'Archive albums');
    await user.click(screen.getByRole('radio', { name: 'Album (Release date)' }));
    expect(await screen.findByRole('checkbox', { name: appI18n.t('archiveAlbums.rememberSources') })).toBeChecked();
    await user.click(screen.getByRole('checkbox', { name: 'Prefer cached source data' }));
    await user.click(screen.getByRole('button', { name: 'Move MusicBrainz earlier' }));
    await user.click(screen.getByRole('radio', { name: 'Relaxed' }));
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));

    await waitFor(() =>
      expect(created).toEqual([{
        kind: 'archive_albums',
        directory: '',
        archive_albums: { destination: '', directory_template: '{album} ({date})', lookup_release_date: true, prefer_cache: false, catalogs: ['musicbrainz', 'discogs'], match_mode: 'relaxed' },
        remember_sources: true,
      }]),
    );
    expect(taggingPreference()).toEqual(['musicbrainz', 'discogs']);
    await runFromMenu(user, 'Archive albums');
    expect(screen.getByRole('checkbox', { name: 'Prefer cached source data' })).toBeChecked();
    await waitFor(() => expect(screen.getByRole('radio', { name: 'Relaxed' })).toBeChecked());
  });

  it('leaves shared sources and the last archive mode alone when submitted offline', async () => {
    const user = userEvent.setup();
    const { created, taggingPreference, archivePreferences } = renderApp('/', {
      jobs: [], items: {}, directories: {},
      refinement: { catalogs: ['musicbrainz', 'discogs'] },
      taggingPreference: ['discogs'],
      archivePreferences: { match_mode: 'relaxed' },
    });

    await runFromMenu(user, 'Archive albums');
    await user.click(screen.getByRole('radio', { name: 'Album (Release date)' }));
    await user.click(await screen.findByRole('checkbox', { name: appI18n.t('archiveAlbums.lookupReleaseDate') }));
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    await waitFor(() => expect(created).toHaveLength(1));
    expect(JSON.parse(window.localStorage.getItem('musicdrawer.archive-albums-options') ?? '{}')).toEqual({
      destination: '',
      preset: 'album',
      lookupReleaseDate: false,
    });

    await runFromMenu(user, 'Archive albums');
    expect(await screen.findByRole('checkbox', { name: appI18n.t('archiveAlbums.lookupReleaseDate') })).not.toBeChecked();
    expect(screen.queryByRole('combobox', { name: 'Metadata sources' })).not.toBeInTheDocument();
    await user.click(screen.getByRole('radio', { name: 'Album artist / Album' }));
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    await waitFor(() => expect(created).toHaveLength(2));

    expect(created).toEqual([
      { kind: 'archive_albums', directory: '', archive_albums: { destination: '', directory_template: '{album} ({date})', lookup_release_date: false } },
      { kind: 'archive_albums', directory: '', archive_albums: { destination: '', directory_template: '{album_artist}/{album}', lookup_release_date: false } },
    ]);
    expect(taggingPreference()).toEqual(['discogs']);
    expect(archivePreferences().match_mode).toBe('relaxed');
  });

  it('remembers each accepted manual mode independently of the source opt-in', async () => {
    const user = userEvent.setup();
    const { created, taggingPreference } = renderApp('/', { jobs: [], items: {}, directories: {} });

    await runFromMenu(user, 'Tag files');
    await user.click(screen.getByRole('radio', { name: 'Relaxed' }));
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    const inspector = () => screen.queryByRole('complementary', { name: 'Inspector' });
    await waitFor(() => expect(inspector()).not.toBeInTheDocument());

    await runFromMenu(user, 'Archive albums');
    expect(screen.getByLabelText('Strict', { exact: true })).toBeChecked();
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    await waitFor(() => expect(inspector()).not.toBeInTheDocument());

    await runFromMenu(user, 'Tag files');
    await waitFor(() => expect(screen.getByLabelText('Relaxed', { exact: true })).toBeChecked());
    expect(screen.getByRole('checkbox', { name: appI18n.t('tagging.rememberSources') })).not.toBeChecked();
    await user.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(created).toMatchObject([
      { kind: 'tag', tagging: { match_mode: 'relaxed' } },
      { kind: 'archive_albums', archive_albums: { match_mode: 'strict', lookup_release_date: true } },
    ]);
    expect(taggingPreference()).toBeNull();
  });

  it('blocks an artist-only template that has no source to ask', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: {} });

    await runFromMenu(user, 'Archive albums');
    await user.click(await screen.findByRole('button', { name: 'Remove MusicBrainz' }));
    expect(await screen.findByText(appI18n.t('tagging.selectCatalog'))).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    expect(created).toEqual([]);
  });

  it('blocks a custom template that uses a tag an album folder cannot use', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem('musicdrawer.archive-albums-options', JSON.stringify({ destination: 'Shelf' }));
    const { created } = renderApp('/', { jobs: [], items: {} });

    await runFromMenu(user, 'Archive albums');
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

  it('saves a custom album template on submission and discards cancelled edits', async () => {
    const user = userEvent.setup();
    const key = 'musicdrawer.archive-albums-options';
    window.localStorage.setItem(key, JSON.stringify({ destination: 'Shelf', preset: 'custom', customTemplate: 'Old local draft' }));
    const { api, created, archivePreferences } = renderApp('/', {
      jobs: [], items: {}, archivePreferences: { album_directory_template: '{date}/{album}' },
    });
    let finishRead!: () => void;
    const pending = new Promise<void>((resolve) => { finishRead = resolve; });
    api.getArchivePreferences = async () => {
      await pending;
      return archivePreferences();
    };
    await runFromMenu(user, 'Archive albums');
    const remember = screen.getByLabelText('Remember album folder template');
    expect(remember).toBeDisabled();
    expect(screen.getByLabelText('Album folder template')).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Album folder template: Insert album' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Start archiving albums' })).toBeDisabled();
    finishRead();
    await waitFor(() => expect(remember).toBeChecked());
    expect(screen.getByLabelText('Album folder template')).toHaveValue('{date}/{album}');
    fireEvent.change(screen.getByLabelText('Album folder template'), { target: { value: 'Discard me' } });
    await user.click(remember);
    await user.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(created).toHaveLength(0);

    await runFromMenu(user, 'Archive albums');
    await waitFor(() => expect(screen.getByLabelText('Album folder template')).toHaveValue('{date}/{album}'));
    fireEvent.change(screen.getByLabelText('Album folder template'), { target: { value: 'Releases/{album}' } });
    expect(archivePreferences().album_directory_template).toBe('{date}/{album}');
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    await waitFor(() => expect(archivePreferences().album_directory_template).toBe('Releases/{album}'));
    expect(created[0]).toMatchObject({ remember_directory_template: true, archive_albums: { directory_template: 'Releases/{album}' } });
    expect(window.localStorage.getItem(key)).not.toContain('Releases/{album}');
  });

  it('leaves a saved album template alone when switching to a preset', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem('musicdrawer.archive-albums-options', JSON.stringify({ destination: 'Shelf', preset: 'custom' }));
    const { created, archivePreferences } = renderApp('/', {
      jobs: [], items: {}, archivePreferences: { album_directory_template: 'Albums/{album}' },
    });
    await runFromMenu(user, 'Archive albums');
    const remember = screen.getByLabelText('Remember album folder template');
    await waitFor(() => expect(remember).toBeChecked());
    await user.click(remember);
    await user.click(screen.getByLabelText('Album (Release date)'));
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    await waitFor(() => expect(created).toHaveLength(1));
    expect(created[0]).not.toHaveProperty('remember_directory_template');
    expect(archivePreferences().album_directory_template).toBe('Albums/{album}');
  });

  it('archives the albums of the selected files from their folder and remembers the choices', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'scan', directory: 'Inbox', unchanged: 3 })],
      items: { 'job-1': scanItems },
      directories: { '': ['Shelf'] },
    });

    await user.click(await screen.findByRole('button', { name: /^All results/ }));
    const boxes = await screen.findAllByRole('checkbox', { name: /^Select 0/ });
    await user.click(boxes[0]!);
    await user.click(boxes[1]!);
    const dialog = await organizeSelected(user, 'Archive albums');
    expect(within(dialog).getAllByText('2 selected files').length).toBeGreaterThan(0);
    await chooseDestination(user, dialog, 'Shelf');
    await user.click(within(dialog).getByRole('button', { name: 'Start archiving albums' }));

    await waitFor(() =>
      expect(created).toEqual([
        {
          kind: 'archive_albums',
          directory: '',
          archive_albums: {
            destination: 'Shelf', directory_template: '{album_artist}/{album}',
            lookup_release_date: true, prefer_cache: true, catalogs: ['musicbrainz'], match_mode: 'strict',
          },
          selection: { mode: 'files', ids: expect.any(Array) },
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

    await runFromMenu(user, 'Archive albums');
    expect(screen.getByRole('textbox', { name: 'Destination folder' })).toHaveValue('/Shelf');
    await user.click(screen.getByRole('button', { name: 'Start archiving albums' }));
    await waitFor(() => expect(created.at(-1)).toMatchObject({ kind: 'archive_albums', archive_albums: { destination: 'Shelf' } }));
    const request = created.at(-1) as { archive?: unknown; group_albums?: unknown };
    expect(request.archive).toBeUndefined();
    expect(request.group_albums).toBeUndefined();
  });

  it('shows the options, counts, reasons and new folders of a finished job', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', { jobs: [archiveJob()], items: { 'job-1': archivedItems } });

    await user.click(await screen.findByRole('button', { name: /^All results/ }));
    expect(await screen.findByText('Moved 1')).toBeInTheDocument();
    expect(screen.getByText('Skipped 3')).toBeInTheDocument();
    expect(await screen.findByText('Shelf/Artist/Album One/CD1/01.flac')).toBeInTheDocument();
    const files = within(screen.getByRole('list', { name: 'Files' }));
    expect(files.getByText('Not every file of the album was selected')).toBeInTheDocument();
    expect(files.getByText('Folder holds more than one release')).toBeInTheDocument();
    expect(files.getByText('Folder has unknown files or links, or is not safe to move')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Details' }));
    const inspector = await screen.findByRole('complementary', { name: 'Inspector' });
    expect(within(inspector).getByText('/Shelf', { selector: 'dd' })).toBeInTheDocument();
    expect(within(inspector).getByText('{album_artist}/{album}', { selector: 'dd' })).toBeInTheDocument();
    expect(within(inspector).getByText(appI18n.t('archiveAlbums.lookupReleaseDate'))).toBeInTheDocument();

    for (const name of [
      'Not every file of the album was selected (1)',
      'Album tags are incomplete',
      'Folder holds more than one release (1)',
      'Album tags are ambiguous',
      'Folder has unknown files or links, or is not safe to move (1)',
      'Destination exists',
      'Destination is on another filesystem',
      'Album archive conflict',
      'Filesystem cannot safely move album folders',
      'Archiving could not be verified; will retry after a restart',
      'Album archiving failed',
      appI18n.t('reasons.album_date_conflict'),
      'Could not confirm the original file',
      'Template produced an invalid file name',
    ]) {
      expect(await within(screen.getByRole('combobox', { name: 'Filter by reason' })).findByRole('option', { name })).toBeInTheDocument();
    }
  });

  it.each<[Partial<ArchiveAlbumsOptions>, string, string | null, string | null]>([
    [{ lookup_release_date: true, catalogs: ['discogs', 'musicbrainz'], prefer_cache: false, match_mode: 'relaxed' }, 'Discogs and MusicBrainz', 'Bypassed', 'Relaxed'],
    [{ lookup_release_date: false }, 'Disabled', null, null],
    [{}, 'MusicBrainz', 'Preferred', 'Strict'],
  ])('shows the artist-only job’s lookup, source order, cache and mode (%j)', async (lookup, expected, cache, mode) => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [{ ...archiveJob(), archive_albums: { destination: 'Shelf', directory_template: '{album_artist}/{album}', ...lookup } }],
      items: { 'job-1': archivedItems },
    });

    await user.click(await screen.findByRole('button', { name: 'Details' }));
    const inspector = await screen.findByRole('complementary', { name: 'Inspector' });
    const row = within(inspector).getByText(appI18n.t('archiveAlbums.lookupReleaseDate')).parentElement as HTMLElement;
    expect(within(row).getByText(expected, { selector: 'dd' })).toBeInTheDocument();
    const cacheSetting = within(inspector).queryByText(appI18n.t('sourceCache.prefer'));
    if (cache === null) expect(cacheSetting).toBeNull();
    else expect(cacheSetting?.nextElementSibling).toHaveTextContent(cache);
    const modeSetting = within(inspector).queryByText(appI18n.t('detail.matchMode'), { selector: 'dt' });
    if (mode === null) expect(modeSetting).toBeNull();
    else expect(modeSetting?.nextElementSibling).toHaveTextContent(mode);
  });

  it('offers the missing-tags follow-up with the job folder', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/jobs/job-1', {
      jobs: [{ ...archiveJob(), skipped: 2, missing_tags: 2 }],
      items: {
        'job-1': [
          makeItem(1, { missing: ['album_artist'], reason: 'missing_tags' }),
          makeItem(2, { missing: ['album', 'date'], reason: 'missing_tags' }),
        ],
      },
    });

    expect(await screen.findByText('Missing album artist')).toBeInTheDocument();
    expect(screen.getByText('Missing album')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Tag all 2 files missing tags' }));
    const dialog = await screen.findByRole('complementary', { name: 'Inspector' });
    expect(within(dialog).getByText('Tag the 2 files missing tags in /Inbox.')).toBeInTheDocument();
    await user.click(within(dialog).getByRole('button', { name: 'Start tagging' }));
    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ kind: 'tag', directory: 'Inbox', selection: { mode: 'missing_tags', job_id: 'job-1' } }),
    );
  });
});
