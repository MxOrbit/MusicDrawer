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

const archiveJob = () =>
  makeJob({
    kind: 'archive_albums',
    directory: 'Inbox',
    updated: 1,
    skipped: 3,
    archive_albums: { destination: 'Shelf', directory_template: '{album_artist}/{album}' },
  });

type User = ReturnType<typeof userEvent.setup>;

async function openArchive(user: User) {
  await user.click(await screen.findByRole('button', { name: 'Run' }));
  await user.click(await screen.findByRole('menuitem', { name: 'Archive music', hidden: true }));
  return within(await screen.findByRole('group', { name: 'By album' }));
}

const submit = () => screen.getByRole('button', { name: 'Start archiving' });

describe('album rule in Music Archive', () => {
  beforeEach(() => window.localStorage.clear());

  it('shows online settings only for templates that use album artist or release date', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {} });
    const albums = await openArchive(user);
    await user.click(albums.getByRole('button', { name: 'Edit paths' }));
    const layout = albums.getByRole('combobox', { name: 'Folder layout' });
    expect(layout).toHaveValue('{album_artist}/{album}');
    expect(albums.getByRole('textbox', { name: 'Destination folder' })).toHaveValue('Music root');
    expect(albums.getByText('/Mira Lane/Night Train/CD2/take03.flac')).toBeInTheDocument();
    await user.click(albums.getByRole('button', { name: 'Online sources' }));
    const lookup = albums.getByRole('checkbox', { name: appI18n.t('archiveAlbums.lookupReleaseDate') });
    const cache = albums.getByRole('checkbox', { name: 'Prefer cached source data' });
    expect(lookup).toBeChecked();
    expect(cache).toBeChecked();
    expect(albums.getByRole('radio', { name: 'Strict' })).toBeChecked();
    await user.click(cache);
    await user.click(lookup);
    expect(albums.queryByRole('combobox', { name: 'Metadata sources' })).not.toBeInTheDocument();
    expect(albums.queryByRole('radiogroup', { name: 'Match mode' })).not.toBeInTheDocument();
    await user.click(lookup);
    expect(albums.getByRole('checkbox', { name: 'Prefer cached source data' })).not.toBeChecked();
    await user.click(albums.getByRole('radio', { name: 'Relaxed' }));
    await user.selectOptions(layout, '{album} ({date})');
    await user.click(submit());
    await waitFor(() => expect(created).toMatchObject([{
      kind: 'archive_music', directory: '', archive_music: { albums: {
        destination: '', directory_template: '{album} ({date})', lookup_release_date: true,
        catalogs: ['musicbrainz'], match_mode: 'relaxed', prefer_cache: false,
      } },
    }]));
    expect(created[0]).toHaveProperty('selection', undefined);
  });

  it('shares remembered source order while leaving online preferences unchanged for an offline run', async () => {
    const user = userEvent.setup();
    const { created, archivePreferences, taggingPreference } = renderApp('/', {
      jobs: [], items: {}, refinement: { catalogs: ['discogs', 'musicbrainz'] },
      taggingPreference: ['discogs', 'musicbrainz'], archivePreferences: { match_mode: 'relaxed' },
    });
    const albums = await openArchive(user);
    await user.click(albums.getByRole('button', { name: 'Online sources' }));
    const remember = albums.getByRole('checkbox', { name: appI18n.t('archiveAlbums.rememberSources') });
    expect(remember).toBeChecked();
    expect(albums.getByRole('radio', { name: 'Relaxed' })).toBeChecked();
    await user.click(albums.getByRole('button', { name: 'Move MusicBrainz earlier' }));
    await user.click(submit());
    await waitFor(() => expect(created).toMatchObject([{
      remember_sources: true, archive_music: { albums: { catalogs: ['musicbrainz', 'discogs'], match_mode: 'relaxed' } },
    }]));
    expect(taggingPreference()).toEqual(['musicbrainz', 'discogs']);

    const second = await openArchive(user);
    await user.click(second.getByRole('button', { name: 'Edit paths' }));
    await user.selectOptions(second.getByRole('combobox', { name: 'Folder layout' }), 'custom');
    fireEvent.change(second.getByRole('textbox', { name: 'Folder template' }), { target: { value: '{album}' } });
    expect(second.queryByRole('button', { name: 'Online sources' })).not.toBeInTheDocument();
    await user.click(submit());
    await waitFor(() => expect(created[1]).toMatchObject({ archive_music: { albums: { lookup_release_date: false } } }));
    expect(created[1]).not.toHaveProperty('remember_sources');
    expect(archivePreferences().match_mode).toBe('relaxed');
    expect(taggingPreference()).toEqual(['musicbrainz', 'discogs']);
  });

  it('blocks online lookup without a configured selection and accepts the same rule offline', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, refinement: { catalogs: ['musicbrainz'] } });
    const albums = await openArchive(user);
    await user.click(albums.getByRole('button', { name: 'Online sources' }));
    await user.click(albums.getByRole('button', { name: 'Remove MusicBrainz' }));
    await user.click(submit());
    expect(albums.getByText('Choose at least one source.')).toBeInTheDocument();
    expect(created).toEqual([]);
    await user.click(albums.getByRole('checkbox', { name: appI18n.t('archiveAlbums.lookupReleaseDate') }));
    await user.click(submit());
    await waitFor(() => expect(created).toMatchObject([{ archive_music: { albums: { lookup_release_date: false } } }]));
  });

  it('reviews independent folder, disc and filename fallbacks before starting', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {} });
    const albums = await openArchive(user);
    await user.click(albums.getByRole('button', { name: 'Edit paths' }));
    await user.selectOptions(albums.getByRole('combobox', { name: 'Folder layout' }), 'custom');
    const folder = albums.getByRole('textbox', { name: 'Folder template' });
    fireEvent.change(folder, { target: { value: '{title}' } });
    await waitFor(() => expect(submit()).toBeEnabled());
    await user.click(submit());
    expect(await screen.findByRole('alert')).toHaveTextContent('Check the highlighted archive settings');
    expect(folder).toHaveAttribute('aria-invalid', 'true');
    expect(created).toEqual([]);
    fireEvent.change(folder, { target: { value: '{album} - {date}' } });
    await user.selectOptions(albums.getByRole('combobox', { name: 'When a folder field is missing' }), 'fallback');
    fireEvent.change(albums.getByRole('textbox', { name: 'Fallback folder template' }), { target: { value: '{album}' } });
    await user.selectOptions(albums.getByRole('combobox', { name: 'Disc folders' }), 'custom');
    fireEvent.change(albums.getByRole('textbox', { name: 'Disc folder template' }), { target: { value: 'Disc {disc}' } });
    await user.selectOptions(albums.getByRole('combobox', { name: 'When a disc field is missing' }), 'fallback');
    fireEvent.change(albums.getByRole('textbox', { name: 'Fallback disc template' }), { target: { value: 'Extra' } });
    await user.selectOptions(albums.getByRole('combobox', { name: 'Filename' }), 'custom');
    fireEvent.change(albums.getByRole('textbox', { name: 'File name template' }), { target: { value: '{disc}-{track} - {title}' } });
    await user.selectOptions(albums.getByRole('combobox', { name: 'When a filename field is missing' }), 'skip');
    await user.click(albums.getByRole('button', { name: 'Online sources' }));
    await user.click(albums.getByRole('checkbox', { name: appI18n.t('archiveAlbums.lookupReleaseDate') }));
    await user.click(submit());
    await waitFor(() => expect(created).toMatchObject([{ archive_music: { albums: {
      directory_template: '{album} - {date}', custom_directory: true, fallback_directory: '{album}',
      disc_mode: 'custom', disc_template: 'Disc {disc}', fallback_disc: 'Extra',
      filename_template: '{disc}-{track} - {title}', custom_filename: true, skip_missing_filename: true,
      lookup_release_date: false,
    } } }]));
  });

  it('discards cancelled album edits and only remembers explicitly selected custom templates on submission', async () => {
    const user = userEvent.setup();
    const { created, archivePreferences } = renderApp('/', {
      jobs: [], items: {}, archivePreferences: { album_directory_template: 'Saved/{album}', track_directory_template: 'Singles/{artist}' },
    });
    for (const accept of [false, true]) {
      const albums = await openArchive(user);
      await user.click(albums.getByRole('button', { name: 'Edit paths' }));
      await user.selectOptions(albums.getByRole('combobox', { name: 'Folder layout' }), 'custom');
      const folder = albums.getByRole('textbox', { name: 'Folder template' });
      expect(folder).toHaveValue('Saved/{album}');
      expect(albums.getByRole('checkbox', { name: 'Remember folder template' })).toBeChecked();
      fireEvent.change(folder, { target: { value: 'Releases/{album}' } });
      expect(archivePreferences().album_directory_template).toBe('Saved/{album}');
      if (!accept) {
        await user.click(screen.getByRole('button', { name: 'Cancel' }));
        expect(created).toEqual([]);
      } else {
        await user.click(submit());
        await waitFor(() => expect(created).toMatchObject([{
          remember_album_directory_template: true, archive_music: { albums: { directory_template: 'Releases/{album}' } },
        }]));
      }
    }
    expect(archivePreferences()).toMatchObject({ album_directory_template: 'Releases/{album}', track_directory_template: 'Singles/{artist}' });
    await openArchive(user);
    await user.click(submit());
    await waitFor(() => expect(created).toHaveLength(2));
    expect(created[1]).not.toHaveProperty('remember_album_directory_template');
    expect(archivePreferences().album_directory_template).toBe('Releases/{album}');
  });
});

describe('historical archive albums runs', () => {
  beforeEach(() => window.localStorage.clear());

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
