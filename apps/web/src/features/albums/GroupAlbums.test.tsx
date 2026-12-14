import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it } from 'vitest';
import type { FileResult } from '../../api/types';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { ViewStore, ViewStoreContext } from '../console/viewStore';
import { createFakeApi, makeFile, makeItem, makeJob, makeJobFile } from '../../test/fakeApi';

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

const linkChoice = 'Create symbolic links';
const copyChoice = 'Copy files';
const firstChoice = 'First album only';
const extraFolderChoice = 'Also link every track into one more folder';

async function chooseAlbumsFolder(user: ReturnType<typeof userEvent.setup>, folder: string) {
  await user.click(screen.getByRole('button', { name: 'Choose albums folder…' }));
  const picker = await screen.findByRole('dialog', { name: 'Choose the albums folder' });
  await user.click(await within(picker).findByRole('button', { name: `Open ${folder}` }));
  await user.click(await within(picker).findByRole('button', { name: `Use ${folder}` }));
}

async function chooseExtraFolder(user: ReturnType<typeof userEvent.setup>, scope: ReturnType<typeof within>, folder: string) {
  await user.click(scope.getByRole('button', { name: 'Choose link folder…' }));
  const picker = await screen.findByRole('dialog', { name: 'Choose the folder to link tracks into' });
  await user.click(await within(picker).findByRole('button', { name: `Open ${folder}` }));
  await user.click(await within(picker).findByRole('button', { name: `Use ${folder}` }));
}

describe('group into albums', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('starts in the music root with only the first album chosen and offers no extra folder', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Albums'] } });

    await runFromMenu(user, 'Group into albums');
    expect(screen.getByText(/Tracks can join an existing folder for the same release/)).toBeInTheDocument();
    expect(screen.getByRole('radio', { name: firstChoice })).toBeChecked();
    expect(screen.getByRole('radio', { name: linkChoice })).not.toBeChecked();
    expect(screen.getByRole('radio', { name: copyChoice })).not.toBeChecked();
    expect(screen.queryByRole('checkbox', { name: extraFolderChoice })).not.toBeInTheDocument();
    expect(screen.getByRole('note', { name: appI18n.t('automaticDecision.warning') }))
      .toHaveTextContent(appI18n.t('automaticDecision.attachments'));
    expect(screen.getByRole('textbox', { name: /Albums folder/ })).toHaveValue('Music root');

    await chooseAlbumsFolder(user, 'Albums');
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created).toEqual([
        { kind: 'group_albums', directory: '', group_albums: { destination: 'Albums', release_mode: 'first', additional_directory: null } },
      ]),
    );
    expect(window.localStorage.getItem('musicdrawer.group-albums-options')).toBe(
      JSON.stringify({ destination: 'Albums', releaseMode: 'first' }),
    );
    await waitFor(() => expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument());
  });

  it('warns about links without creating any link folder until it is switched on', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Albums'] } });

    await runFromMenu(user, 'Group into albums');
    await chooseAlbumsFolder(user, 'Albums');
    await user.click(screen.getByRole('radio', { name: linkChoice }));
    expect(screen.getByRole('radio', { name: linkChoice })).toHaveFocus();
    expect(screen.getByText(appI18n.t('groupAlbums.releaseModeNotes.link'))).toBeVisible();
    expect(screen.getByRole('checkbox', { name: extraFolderChoice })).not.toBeChecked();
    expect(screen.queryByRole('textbox', { name: /Also link these tracks into/ })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created).toEqual([
        { kind: 'group_albums', directory: '', group_albums: { destination: 'Albums', release_mode: 'link', additional_directory: null } },
      ]),
    );
  });

  it('starts the extra link folder at the music root and can send it unchanged', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Albums'] } });

    await runFromMenu(user, 'Group into albums');
    await user.click(screen.getByRole('radio', { name: linkChoice }));
    await user.click(screen.getByRole('checkbox', { name: extraFolderChoice }));
    expect(screen.getByRole('textbox', { name: /Also link these tracks into/ })).toHaveValue('Music root');
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ group_albums: { release_mode: 'link', additional_directory: '' } }),
    );

    await user.click(await screen.findByRole('button', { name: 'Run' }));
    await user.click(await screen.findByRole('menuitem', { name: 'Group into albums', hidden: true }));
    expect(screen.getByRole('radio', { name: linkChoice })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: extraFolderChoice })).not.toBeChecked();
  });

  it('adds an explicit link folder to one directory batch and forgets it for the next job', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Albums', 'Mixes'] } });
    const form = () => within(screen.getByRole('complementary', { name: 'Inspector' }));

    await runFromMenu(user, 'Group into albums');
    await chooseAlbumsFolder(user, 'Albums');
    await user.click(screen.getByRole('radio', { name: linkChoice }));
    await user.click(screen.getByRole('checkbox', { name: extraFolderChoice }));
    await chooseExtraFolder(user, form(), 'Mixes');
    expect(screen.getByText('Starts as the music root.')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created).toEqual([
        { kind: 'group_albums', directory: '', group_albums: { destination: 'Albums', release_mode: 'link', additional_directory: 'Mixes' } },
      ]),
    );
    expect(window.localStorage.getItem('musicdrawer.group-albums-options')).toBe(
      JSON.stringify({ destination: 'Albums', releaseMode: 'link' }),
    );
    await runFromMenu(user, 'Group into albums');
    expect(await screen.findByRole('radio', { name: linkChoice })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: extraFolderChoice })).not.toBeChecked();
    expect(screen.queryByRole('textbox', { name: /Also link these tracks into/ })).not.toBeInTheDocument();
  });

  it('warns that copies take space and never offers the extra folder', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: {} });

    await runFromMenu(user, 'Group into albums');
    await user.click(screen.getByRole('radio', { name: copyChoice }));
    expect(screen.getByRole('radio', { name: copyChoice })).toHaveFocus();
    expect(screen.getByText(appI18n.t('groupAlbums.releaseModeNotes.copy'))).toBeVisible();
    expect(screen.queryByRole('checkbox', { name: extraFolderChoice })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ group_albums: { release_mode: 'copy', additional_directory: null } }),
    );
  });

  it('keeps its options apart from the loose-track archive options', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem('musicdrawer.archive-options', JSON.stringify({ destination: 'Archive' }));
    window.localStorage.setItem('musicdrawer.group-albums-options', JSON.stringify({ destination: 'Albums', releaseMode: 'copy' }));
    const { created } = renderApp('/', { jobs: [], items: {}, directories: {} });

    await runFromMenu(user, 'Group into albums');
    expect(screen.getByRole('textbox', { name: /Albums folder/ })).toHaveValue('/Albums');
    expect(screen.getByRole('radio', { name: copyChoice })).toBeChecked();
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));
    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ kind: 'group_albums', group_albums: { destination: 'Albums', release_mode: 'copy' } }),
    );
    expect((created.at(-1) as { archive?: unknown }).archive).toBeUndefined();
  });

  it('restores a link choice remembered before the three-way setting existed', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem(
      'musicdrawer.group-albums-options',
      JSON.stringify({ destination: 'Albums', linkOtherReleases: true }),
    );
    renderApp('/', { jobs: [], items: {}, directories: {} });

    await runFromMenu(user, 'Group into albums');
    expect(screen.getByRole('radio', { name: linkChoice })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: extraFolderChoice })).not.toBeChecked();
  });

  it('groups the selected physical paths and adds an extra album folder for that job only', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem('musicdrawer.group-albums-options', JSON.stringify({ destination: 'Albums', releaseMode: 'link' }));
    const { created } = renderApp('/jobs/job-1', {
      jobs: [groupJob()],
      items: { 'job-1': groupedItems },
      directories: { '': ['Albums', 'Best Of'] },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    await user.click(screen.getByRole('checkbox', { name: 'Select b.flac' }));
    const dialog = await organizeSelected(user, 'Group into albums');
    expect(within(dialog).getAllByText('2 selected files').length).toBeGreaterThan(0);
    expect(within(dialog).queryByRole('button', { name: 'Choose link folder…' })).not.toBeInTheDocument();

    await user.click(within(dialog).getByRole('checkbox', { name: extraFolderChoice }));
    await chooseExtraFolder(user, within(dialog), 'Best Of');
    expect(within(dialog).getByRole('textbox', { name: /Also link these tracks into/ })).toHaveValue('/Best Of');
    await user.click(within(dialog).getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created).toEqual([
        {
          kind: 'group_albums',
          directory: '',
          group_albums: { destination: 'Albums', release_mode: 'link', additional_directory: 'Best Of' },
          selection: { mode: 'files', ids: expect.any(Array) },
        },
      ]),
    );

    expect(window.localStorage.getItem('musicdrawer.group-albums-options')).toBe(
      JSON.stringify({ destination: 'Albums', releaseMode: 'link' }),
    );
  });

  it('keeps the chosen extra album folder while another mode is tried and sends it again in link mode', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/jobs/job-1', {
      jobs: [groupJob()],
      items: { 'job-1': groupedItems },
      directories: { '': ['Best Of'] },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    const dialog = await organizeSelected(user, 'Group into albums');
    await user.click(within(dialog).getByRole('radio', { name: linkChoice }));
    await user.click(within(dialog).getByRole('checkbox', { name: extraFolderChoice }));
    await chooseExtraFolder(user, within(dialog), 'Best Of');
    for (const mode of [copyChoice, firstChoice, copyChoice]) {
      await user.click(within(dialog).getByRole('radio', { name: mode }));
      expect(within(dialog).queryByRole('checkbox', { name: extraFolderChoice })).not.toBeInTheDocument();
    }
    expect(created).toEqual([]);
    await user.click(within(dialog).getByRole('radio', { name: linkChoice }));
    expect(within(dialog).getByRole('checkbox', { name: extraFolderChoice })).toBeChecked();
    expect(within(dialog).getByRole('textbox', { name: /Also link these tracks into/ })).toHaveValue('/Best Of');
    await user.click(within(dialog).getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ group_albums: { release_mode: 'link', additional_directory: 'Best Of' } }),
    );
  });

  it.each([
    [firstChoice, 'first'],
    [copyChoice, 'copy'],
  ])('sends no extra album folder in %s mode even after one was chosen', async (choice, releaseMode) => {
    const user = userEvent.setup();
    const { created } = renderApp('/jobs/job-1', {
      jobs: [groupJob()],
      items: { 'job-1': groupedItems },
      directories: { '': ['Best Of'] },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    const dialog = await organizeSelected(user, 'Group into albums');
    await user.click(within(dialog).getByRole('radio', { name: linkChoice }));
    await user.click(within(dialog).getByRole('checkbox', { name: extraFolderChoice }));
    await chooseExtraFolder(user, within(dialog), 'Best Of');
    await user.click(within(dialog).getByRole('radio', { name: choice }));
    await user.click(within(dialog).getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ group_albums: { release_mode: releaseMode, additional_directory: null } }),
    );
  });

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
