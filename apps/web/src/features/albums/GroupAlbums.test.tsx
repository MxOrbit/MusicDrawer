import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';
import type { FileResult } from '../../api/types';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { ViewStore, ViewStoreContext } from '../console/viewStore';
import { createFakeApi, makeFile, makeItem, makeJob, makeJobFile, pathId } from '../../test/fakeApi';

function renderApp(path: string, state: Parameters<typeof createFakeApi>[0]) {
  window.history.replaceState(null, '', path);
  const fake = createFakeApi(state);
  render(
    <ViewStoreContext.Provider value={new ViewStore(null)}>
      <Providers api={fake.api}>
        <App />
      </Providers>
    </ViewStoreContext.Provider>,
  );
  return fake;
}

const groupedItems = [
  makeItem(1, {
    status: 'updated',
    reason: null,
    missing: [],
    path: 'Inbox/a.flac',
    actual_path: 'Albums/Album One/a.flac',
    links: ['Albums/Best Of/a.flac'],
  }),
  makeItem(2, { status: 'updated', reason: null, missing: [], path: 'Inbox/b.flac', actual_path: 'Albums/Album One/b.flac' }),
  makeItem(3, { status: 'skipped', reason: 'album_link_conflict', missing: [], path: 'Inbox/c.flac', actual_path: 'Albums/Album Two/c.flac' }),
];

const groupJob = () =>
  makeJob({
    kind: 'group_albums',
    directory: 'Inbox',
    updated: 2,
    skipped: 1,
    group_albums: { destination: 'Albums', release_mode: 'link', additional_directory: 'Best Of' },
  });

type User = ReturnType<typeof userEvent.setup>;

async function openAlbumOptions(user: User, selected = false) {
  if (selected) {
    const bar = within(await screen.findByRole('region', { name: 'Actions for selected files' }));
    const archive = bar.queryByRole('button', { name: 'Archive music' });
    if (archive) await user.click(archive);
    else {
      await user.click(bar.getByRole('button', { name: 'More' }));
      await user.click(await screen.findByRole('menuitem', { name: 'Archive music', hidden: true }));
    }
  } else {
    await user.click(await screen.findByRole('button', { name: 'Run' }));
    await user.click(await screen.findByRole('menuitem', { name: 'Archive music', hidden: true }));
  }
  const albums = within(await screen.findByRole('group', { name: 'By album' }));
  await user.click(albums.getByRole('button', { name: 'Album options' }));
  return albums;
}

async function chooseFolder(user: User, scope: ReturnType<typeof within>, folder: string, additional = false) {
  await user.click(scope.getByRole('button', { name: additional ? 'Choose link folder…' : 'Choose destination…' }));
  const picker = within(await screen.findByRole('dialog', { name: additional ? 'Choose the folder to link tracks into' : 'Choose the destination folder' }));
  await user.click(await picker.findByRole('button', { name: `Open ${folder}` }));
  await user.click(await picker.findByRole('button', { name: `Use ${folder}` }));
}

describe('album organization in Music Archive', () => {
  beforeEach(() => window.localStorage.clear());

  it('defaults to merging and linking other releases, with the extra folder opt-in', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Albums'] } });
    const albums = await openAlbumOptions(user);
    expect(albums.getByRole('checkbox', { name: 'Merge albums from the same release' })).toBeChecked();
    expect(albums.getByRole('combobox', { name: 'When a song has several album tags' })).toHaveValue('link');
    expect(albums.getByText(new RegExp(appI18n.t('musicArchive.link').slice(0, 30)))).toBeInTheDocument();
    expect(albums.getByRole('checkbox', { name: 'Also link every track into one more folder' })).not.toBeChecked();
    expect(albums.queryByRole('textbox', { name: 'Also link these tracks into' })).not.toBeInTheDocument();
    expect(albums.getByRole('note', { name: appI18n.t('automaticDecision.warning') })).toHaveTextContent(appI18n.t('automaticDecision.attachments'));
    await user.click(albums.getByRole('button', { name: 'Edit paths' }));
    expect(albums.getByRole('textbox', { name: 'Destination folder' })).toHaveValue('Music root');
    await chooseFolder(user, albums, 'Albums');
    await user.click(screen.getByRole('button', { name: 'Start archiving' }));
    await waitFor(() => expect(created).toMatchObject([{
      kind: 'archive_music', directory: '', archive_music: { albums: { destination: 'Albums', release_mode: 'link', additional_directory: null } },
    }]));
  });

  it.each(['link', 'copy', 'first'] as const)('preserves the draft link folder and serializes it only in %s mode when applicable', async (releaseMode) => {
    const user = userEvent.setup();
    const { created } = renderApp('/jobs/job-1', {
      jobs: [groupJob()], items: { 'job-1': groupedItems }, directories: { '': ['Best Of'] },
    });
    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    const albums = await openAlbumOptions(user, true);
    const mode = albums.getByRole('combobox', { name: 'When a song has several album tags' });
    const add = albums.getByRole('checkbox', { name: 'Also link every track into one more folder' });
    await user.click(add);
    expect(albums.getByRole('textbox', { name: 'Also link these tracks into' })).toHaveValue('Music root');
    await chooseFolder(user, albums, 'Best Of', true);
    await user.selectOptions(mode, 'copy');
    expect(albums.getByText(new RegExp(appI18n.t('musicArchive.copy').slice(0, 25)))).toBeInTheDocument();
    expect(albums.queryByRole('checkbox', { name: 'Also link every track into one more folder' })).not.toBeInTheDocument();
    await user.selectOptions(mode, 'link');
    expect(albums.getByRole('textbox', { name: 'Also link these tracks into' })).toHaveValue('/Best Of');
    await user.selectOptions(mode, releaseMode);
    await user.click(screen.getByRole('button', { name: 'Start archiving' }));
    await waitFor(() => expect(created).toMatchObject([{
      kind: 'archive_music', directory: '', archive_music: { albums: { release_mode: releaseMode } },
      selection: { mode: 'files', ids: [pathId(groupedItems[0]!.actual_path)] },
    }]));
    const { archive_music: { albums: submitted } } = created[0] as { archive_music: { albums: { additional_directory?: string } } };
    expect(submitted.additional_directory).toBe(releaseMode === 'link' ? 'Best Of' : undefined);
    const fresh = await openAlbumOptions(user, true);
    expect(fresh.queryByRole('textbox', { name: 'Also link these tracks into' })).not.toBeInTheDocument();
  });

  it('keeps same-release albums separate without carrying a merging-only attachment choice', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {} });
    const albums = await openAlbumOptions(user);
    await user.click(albums.getByRole('radio', { name: 'Keep all' }));
    await user.click(albums.getByRole('checkbox', { name: 'Merge albums from the same release' }));
    expect(albums.getByText('If a track could belong to several albums, it stays in place for review.')).toBeInTheDocument();
    expect(albums.queryByRole('radio', { name: 'Keep all' })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start archiving' }));
    await waitFor(() => expect(created).toMatchObject([{ archive_music: { albums: { merge_albums: false } } }]));
    const { archive_music: { albums: submitted } } = created[0] as { archive_music: { albums: object } };
    expect(submitted).toHaveProperty('attachment_policy', 'keep_all');
  });
});

describe('historical group into albums runs', () => {
  beforeEach(() => window.localStorage.clear());

  it('shows the options, counts, outcome filters and link paths of a finished job', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', { jobs: [groupJob()], items: { 'job-1': groupedItems } });

    expect(await screen.findByText('Grouped 2')).toBeInTheDocument();
    expect(await screen.findByText('Also linked at')).toBeInTheDocument();
    expect(screen.getByText('/Albums/Best Of/a.flac')).toBeInTheDocument();
    const files = within(screen.getByRole('list', { name: 'Files' }));
    expect(files.getByText('Album link path is already taken')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Details' }));
    const inspector = await screen.findByRole('complementary', { name: 'Inspector' });
    expect(within(inspector).getByText('/Best Of', { selector: 'dd' })).toBeInTheDocument();
    expect(within(inspector).getByText('Linked to the moved file')).toBeInTheDocument();

    for (const name of [
      'Album tags are ambiguous',
      'Album link path is already taken (1)',
      'Album link could not be created',
      'Album copy path is already taken',
      'Album copy could not be created',
      'Link update interrupted; will retry',
      'Filesystem cannot safely update album links',
      'Archiving failed',
      'Archive conflict',
      'Archiving did not finish',
      'Grouping failed',
      'Grouping could not be verified',
    ]) {
      expect(await within(screen.getByRole('combobox', { name: 'Filter by reason' })).findByRole('option', { name })).toBeInTheDocument();
    }
    expect(within(screen.getByRole('combobox', { name: 'Filter by reason' })).queryByRole('option', { name: 'Several matches found' })).not.toBeInTheDocument();
  });

  it('describes a first-album-only job without any link folder', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'group_albums', directory: 'Inbox', updated: 1, group_albums: { destination: 'Albums', release_mode: 'first' } })],
      items: { 'job-1': [groupedItems[1]!] },
    });

    await user.click(await screen.findByRole('button', { name: 'Details' }));
    const inspector = await screen.findByRole('complementary', { name: 'Inspector' });
    expect(within(inspector).getByText('First album only', { selector: 'dd' })).toBeInTheDocument();
    expect(within(inspector).queryByText('Link folder')).not.toBeInTheDocument();
  });

  it('lists the copies of a track in its result row and in the file panel, apart from links', async () => {
    const user = userEvent.setup();
    const file = makeFile(1, { path: 'Albums/Album One/a.flac', media: { title: 'Intro', has_cover: false } });
    const copied: Partial<FileResult> = { status: 'updated', reason: null, missing: [], path: 'Inbox/a.flac', actual_path: file.path };
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'group_albums', directory: 'Inbox', updated: 1, group_albums: { destination: 'Albums', release_mode: 'copy' } })],
      files: [file],
      items: { 'job-1': [makeJobFile(1, { current: file }, { ...copied, copies: ['Albums/Album Two/a.flac', 'Albums/Album Three/a.flac'] })] },
    });

    const row = within(await screen.findByRole('list', { name: 'Files' }));
    expect(await row.findByText('/Albums/Album Two/a.flac')).toBeInTheDocument();
    expect(row.getByText('/Albums/Album Three/a.flac')).toBeInTheDocument();
    expect(row.getAllByText('Copies')).toHaveLength(2);
    expect(row.queryByText('Also linked at')).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'View a.flac' }));
    const panel = within(await screen.findByRole('complementary', { name: 'Inspector' }));
    expect(await panel.findByText('/Albums/Album Two/a.flac')).toBeInTheDocument();
    expect(panel.getByText('/Albums/Album Three/a.flac')).toBeInTheDocument();
    expect(panel.getAllByText('Copies')).toHaveLength(2);
    expect(panel.queryByText('Also linked at')).not.toBeInTheDocument();
  });

  it('shows links and copies of one result side by side under their own captions', async () => {
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'group_albums', directory: 'Inbox', updated: 1, group_albums: { destination: 'Albums', release_mode: 'link' } })],
      items: {
        'job-1': [
          makeItem(1, {
            status: 'updated',
            reason: null,
            missing: [],
            path: 'Inbox/a.flac',
            actual_path: 'Albums/Album One/a.flac',
            links: ['Albums/Best Of/a.flac'],
            copies: ['Albums/Album Two/a.flac'],
          }),
        ],
      },
    });

    const row = within(await screen.findByRole('list', { name: 'Files' }));
    expect(await row.findByText('Also linked at')).toBeInTheDocument();
    expect(row.getByText('/Albums/Best Of/a.flac')).toBeInTheDocument();
    expect(row.getByText('Copies')).toBeInTheDocument();
    expect(row.getByText('/Albums/Album Two/a.flac')).toBeInTheDocument();
  });

  it('still names the copy stage of a failed copy', async () => {
    const user = userEvent.setup();
    const file = makeFile(1, { path: 'Inbox/a.flac', media: { title: 'Intro', has_cover: false } });
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'group_albums', directory: 'Inbox', failed: 1, group_albums: { destination: 'Albums', release_mode: 'copy' } })],
      files: [file],
      items: {
        'job-1': [makeJobFile(1, { current: file }, { status: 'failed', reason: 'album_copy_failed', missing: [], path: file.path, actual_path: 'Albums/Album One/a.flac' })],
      },
      fileDetails: {
        'job-1/row-1': {
          file_errors: [{ stage: 'copy', message: 'copy Albums/Album One/a.flac: No space left on device (os error 28)' }],
          sources: [],
        },
      },
    });

    expect(await within(await screen.findByRole('list', { name: 'Files' })).findByText('Album copy could not be created')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'View a.flac' }));
    const panel = within(await screen.findByRole('complementary', { name: 'Inspector' }));
    expect(await panel.findByText('Creating the copy')).toBeInTheDocument();
    expect(panel.getByText('copy Albums/Album One/a.flac: No space left on device (os error 28)')).toBeInTheDocument();
  });

  it('names the tag a file lacks for grouping', async () => {
    renderApp('/jobs/job-1', {
      jobs: [{ ...groupJob(), skipped: 2, missing_tags: 2 }],
      items: {
        'job-1': [
          makeItem(1, { missing: ['album'] }),
          makeItem(2, { missing: ['album_artist'] }),
        ],
      },
    });

    expect(await screen.findByText('Missing album')).toBeInTheDocument();
    expect(screen.getByText('Missing album artist')).toBeInTheDocument();
  });

  it('offers the missing-tags retag flow with the job folder', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/jobs/job-1', {
      jobs: [{ ...groupJob(), skipped: 2, missing_tags: 2 }],
      items: { 'job-1': [makeItem(1), makeItem(2)] },
    });

    await user.click(await screen.findByRole('button', { name: 'Tag all 2 files missing tags' }));
    const dialog = await screen.findByRole('complementary', { name: 'Inspector' });
    expect(within(dialog).getByText('Tag the 2 files missing tags in /Inbox.')).toBeInTheDocument();
    await user.click(within(dialog).getByRole('button', { name: 'Start tagging' }));

    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ kind: 'tag', directory: 'Inbox', selection: { mode: 'missing_tags', job_id: 'job-1' } }),
    );
  });
});
