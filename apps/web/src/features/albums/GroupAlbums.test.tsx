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
    group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: 'Best Of' },
  });

describe('group into albums', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('starts a batch job only after an albums folder is chosen and sends no selection', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Albums'] } });

    await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Group into albums');
    expect(screen.queryByRole('button', { name: 'Choose link folder…' })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));
    expect(await screen.findByText('Choose an albums folder.')).toBeInTheDocument();
    expect(created).toEqual([]);

    await user.click(screen.getByRole('button', { name: 'Choose albums folder…' }));
    const picker = await screen.findByRole('dialog', { name: 'Choose the albums folder' });
    await user.click(await within(picker).findByRole('button', { name: 'Open Albums' }));
    await user.click(await within(picker).findByRole('button', { name: 'Use Albums' }));
    await user.click(screen.getByRole('checkbox', { name: /Also link tracks into their other releases/ }));
    expect(screen.getByRole('button', { name: 'Choose link folder…' })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created).toEqual([
        {
          kind: 'group_albums',
          directory: '',
          group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: null },
        },
      ]),
    );
    expect(await screen.findByRole('heading', { level: 2, name: 'Group into albums' })).toBeInTheDocument();
  });

  it('adds an explicit link folder to a directory batch and forgets it for the next job', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {}, directories: { '': ['Albums', 'Mixes'] } });

    await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Group into albums');
    expect(screen.queryByRole('button', { name: 'Choose link folder…' })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Choose albums folder…' }));
    const destination = await screen.findByRole('dialog', { name: 'Choose the albums folder' });
    await user.click(await within(destination).findByRole('button', { name: 'Open Albums' }));
    await user.click(await within(destination).findByRole('button', { name: 'Use Albums' }));
    await user.click(screen.getByRole('checkbox', { name: /Also link tracks into their other releases/ }));
    await user.click(screen.getByRole('button', { name: 'Choose link folder…' }));
    const picker = await screen.findByRole('dialog', { name: 'Choose the folder to link tracks into' });
    await user.click(await within(picker).findByRole('button', { name: 'Open Mixes' }));
    await user.click(await within(picker).findByRole('button', { name: 'Use Mixes' }));
    expect(screen.getByText(/Every track this job groups also gets a link in this existing folder/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created).toEqual([
        {
          kind: 'group_albums',
          directory: '',
          group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: 'Mixes' },
        },
      ]),
    );
    expect(window.localStorage.getItem('musicdrawer.group-albums-options')).toBe(
      JSON.stringify({ destination: 'Albums', linkOtherReleases: true }),
    );
    await waitFor(() => expect(screen.getByRole('textbox', { name: /Also link these tracks into/ })).toHaveValue(''));
  });

  it('keeps its options apart from the loose-track archive options', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem('musicdrawer.archive-options', JSON.stringify({ destination: 'Archive' }));
    window.localStorage.setItem('musicdrawer.group-albums-options', JSON.stringify({ destination: 'Albums' }));
    const { created } = renderApp('/', { jobs: [], items: {}, directories: {} });

    await user.selectOptions(await screen.findByRole('combobox', { name: 'Job type' }), 'Group into albums');
    expect(screen.getByRole('textbox', { name: /Albums folder/ })).toHaveValue('/Albums');
    await user.click(screen.getByRole('button', { name: 'Start grouping' }));
    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ kind: 'group_albums', group_albums: { destination: 'Albums' } }),
    );
    expect((created.at(-1) as { archive?: unknown }).archive).toBeUndefined();
  });

  it('groups the selected physical paths and adds an extra album folder for that job only', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem('musicdrawer.group-albums-options', JSON.stringify({ destination: 'Albums' }));
    const { created } = renderApp('/?job=job-1', {
      jobs: [groupJob()],
      items: { 'job-1': groupedItems },
      directories: { '': ['Albums', 'Best Of'] },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    await user.click(screen.getByRole('checkbox', { name: 'Select b.flac' }));
    await user.click(screen.getByRole('button', { name: 'Group selected files into albums' }));
    const dialog = await screen.findByRole('dialog', { name: 'Group into albums' });
    expect(within(dialog).getByText('Group 2 selected files from /Albums/Album One into albums.')).toBeInTheDocument();
    expect(within(dialog).queryByRole('button', { name: 'Choose link folder…' })).not.toBeInTheDocument();

    await user.click(within(dialog).getByRole('checkbox', { name: /Also link tracks into their other releases/ }));
    await user.click(within(dialog).getByRole('button', { name: 'Choose link folder…' }));
    const picker = await screen.findByRole('dialog', { name: 'Choose the folder to link tracks into' });
    await user.click(await within(picker).findByRole('button', { name: 'Open Best Of' }));
    await user.click(await within(picker).findByRole('button', { name: 'Use Best Of' }));
    expect(within(dialog).getByRole('textbox', { name: /Also link these tracks into/ })).toHaveValue('/Best Of');
    await user.click(within(dialog).getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created).toEqual([
        {
          kind: 'group_albums',
          directory: 'Albums/Album One',
          group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: 'Best Of' },
          selection: { mode: 'paths', paths: ['Albums/Album One/a.flac', 'Albums/Album One/b.flac'] },
        },
      ]),
    );

    expect(window.localStorage.getItem('musicdrawer.group-albums-options')).toBe(
      JSON.stringify({ destination: 'Albums', linkOtherReleases: true }),
    );
  });

  it('drops the extra album folder when links are turned off again', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem(
      'musicdrawer.group-albums-options',
      JSON.stringify({ destination: 'Albums', linkOtherReleases: true }),
    );
    const { created } = renderApp('/?job=job-1', {
      jobs: [groupJob()],
      items: { 'job-1': groupedItems },
      directories: { '': ['Best Of'] },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    await user.click(screen.getByRole('button', { name: 'Group selected files into albums' }));
    const dialog = await screen.findByRole('dialog', { name: 'Group into albums' });
    await user.click(within(dialog).getByRole('button', { name: 'Choose link folder…' }));
    const picker = await screen.findByRole('dialog', { name: 'Choose the folder to link tracks into' });
    await user.click(await within(picker).findByRole('button', { name: 'Open Best Of' }));
    await user.click(await within(picker).findByRole('button', { name: 'Use Best Of' }));
    await user.click(within(dialog).getByRole('checkbox', { name: /Also link tracks into their other releases/ }));
    await user.click(within(dialog).getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({
        group_albums: { destination: 'Albums', link_other_releases: false, additional_directory: null },
      }),
    );
  });

  it('shows the options, counts, outcome filters and link paths of a finished job', async () => {
    const user = userEvent.setup();
    renderApp('/?job=job-1', { jobs: [groupJob()], items: { 'job-1': groupedItems } });

    expect(await screen.findByRole('heading', { level: 2, name: 'Group into albums' })).toBeInTheDocument();
    expect(screen.getByText('Linked to the moved file')).toBeInTheDocument();
    expect(screen.getByText('/Best Of', { selector: 'dd' })).toBeInTheDocument();
    expect(screen.getAllByText('Grouped').length).toBeGreaterThan(0);
    expect(await screen.findByText('Also linked at')).toBeInTheDocument();
    expect(screen.getByText('/Albums/Best Of/a.flac')).toBeInTheDocument();
    const files = within(screen.getByRole('list', { name: 'Files in this job' }));
    expect(files.getByText('Album link path is already taken')).toBeInTheDocument();

    await user.click(screen.getAllByLabelText('Filter by outcome')[0]!);
    for (const name of [
      'Album tags are ambiguous',
      'Album link path is already taken',
      'Album link could not be created',
      'Link update interrupted; will retry',
      'Filesystem cannot safely update album links',
      'Archiving failed',
      'Archive conflict',
      'Archiving did not finish',
      'Grouping failed',
      'Grouping could not be verified',
    ]) {
      expect(await screen.findByRole('option', { name, hidden: true })).toBeInTheDocument();
    }
    expect(screen.queryByRole('option', { name: 'Several matches found', hidden: true })).not.toBeInTheDocument();
  });

  it('sends the music root as an explicitly chosen extra album folder', async () => {
    const user = userEvent.setup();
    window.localStorage.setItem(
      'musicdrawer.group-albums-options',
      JSON.stringify({ destination: 'Albums', linkOtherReleases: true }),
    );
    const { created } = renderApp('/?job=job-1', { jobs: [groupJob()], items: { 'job-1': groupedItems } });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    await user.click(screen.getByRole('button', { name: 'Group selected files into albums' }));
    const dialog = await screen.findByRole('dialog', { name: 'Group into albums' });
    await user.click(within(dialog).getByRole('button', { name: 'Choose link folder…' }));
    const picker = await screen.findByRole('dialog', { name: 'Choose the folder to link tracks into' });
    await user.click(await within(picker).findByRole('button', { name: 'Use this folder' }));
    expect(within(dialog).getByRole('textbox', { name: /Also link these tracks into/ })).toHaveValue('Music root');
    await user.click(within(dialog).getByRole('button', { name: 'Start grouping' }));

    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({
        group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: '' },
      }),
    );
  });

  it('names the tag a file lacks for grouping', async () => {
    renderApp('/?job=job-1', {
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
    const { created } = renderApp('/?job=job-1', {
      jobs: [{ ...groupJob(), skipped: 2, missing_tags: 2 }],
      items: { 'job-1': groupedItems },
    });

    await user.click(await screen.findByRole('button', { name: 'Tag all 2 files missing tags' }));
    const dialog = await screen.findByRole('dialog', { name: 'Tag files' });
    expect(within(dialog).getByText('Tag the 2 files missing tags in /Inbox.')).toBeInTheDocument();
    await user.click(within(dialog).getByRole('button', { name: 'Start tagging' }));

    await waitFor(() =>
      expect(created.at(-1)).toMatchObject({ kind: 'tag', directory: 'Inbox', selection: { mode: 'missing_tags', job_id: 'job-1' } }),
    );
  });
});
