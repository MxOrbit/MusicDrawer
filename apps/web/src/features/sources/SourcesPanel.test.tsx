import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError } from '../../api/errors';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { createFakeApi, makeJob, makeSource } from '../../test/fakeApi';

function renderSources(state: Parameters<typeof createFakeApi>[0]) {
  window.history.replaceState(null, '', '/?view=sources');
  const fake = createFakeApi(state);
  render(
    <Providers api={fake.api}>
      <App />
    </Providers>,
  );
  return fake;
}

async function chooseFolder(user: ReturnType<typeof userEvent.setup>, folder: string) {
  await user.click(screen.getByRole('button', { name: 'Browse…' }));
  const picker = await screen.findByRole('dialog', { name: 'Choose a folder' });
  await user.click(await within(picker).findByRole('button', { name: `Open ${folder}` }));
  await user.click(await within(picker).findByRole('button', { name: `Use ${folder}` }));
  await waitFor(() => expect(screen.getByRole('textbox', { name: 'Source folder' })).toHaveValue(`/${folder}`));
}

describe('source folders', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('shows an empty list and adds a source with no watch and no schedule by default', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({ jobs: [], items: {}, directories: { '': ['Inbox'] } });

    expect(await screen.findByText(/No source folders yet/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Add source' }));
    const dialog = await screen.findByRole('dialog', { name: 'Add source' });

    expect(within(dialog).getByRole('button', { name: 'Close dialog' })).toBeInTheDocument();
    expect(within(dialog).getByRole('checkbox', { name: /Watch for new and changed files/ })).not.toBeChecked();
    expect(within(dialog).getByRole('checkbox', { name: /Run on a daily schedule/ })).not.toBeChecked();
    expect(within(dialog).queryByLabelText('Time')).not.toBeInTheDocument();
    expect(within(dialog).getByRole('radio', { name: 'Library scan' })).toBeChecked();

    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));
    expect(await within(dialog).findByText('Choose a source folder.')).toBeInTheDocument();
    expect(sourceRequests).toEqual([]);

    await chooseFolder(user, 'Inbox');
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    await waitFor(() =>
      expect(sourceRequests).toEqual([
        { method: 'create', config: { directory: 'Inbox', watch: false, schedule: null, action: { kind: 'scan' } } },
      ]),
    );
    expect(await screen.findByText('/Inbox')).toBeInTheDocument();
    expect(screen.getByText('Not watching')).toBeInTheDocument();
    expect(screen.getByText('No schedule')).toBeInTheDocument();
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add source' })).not.toBeInTheDocument());
  });

  it('saves a separate watch, a daily schedule and the chosen action settings', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({ jobs: [], items: {}, directories: { '': ['Inbox'] } });

    await user.click(await screen.findByRole('button', { name: 'Add source' }));
    const dialog = await screen.findByRole('dialog', { name: 'Add source' });
    await chooseFolder(user, 'Inbox');
    await user.click(within(dialog).getByRole('checkbox', { name: /Watch for new and changed files/ }));
    await user.click(within(dialog).getByRole('checkbox', { name: /Run on a daily schedule/ }));
    fireEvent.change(within(dialog).getByLabelText('Time'), { target: { value: '04:30' } });
    const timezone = within(dialog).getByRole('combobox', { name: 'Time zone' });
    await user.clear(timezone);
    await user.type(timezone, 'Asia/Tokyo');
    await user.click(await screen.findByRole('option', { name: 'Asia/Tokyo', hidden: true }));
    await user.click(within(dialog).getByRole('radio', { name: 'Tag files' }));
    await user.click(within(dialog).getByRole('radio', { name: 'Relaxed' }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    await waitFor(() =>
      expect(sourceRequests).toEqual([
        {
          method: 'create',
          config: {
            directory: 'Inbox',
            watch: true,
            schedule: { enabled: true, time: '04:30', timezone: 'Asia/Tokyo' },
            action: { kind: 'tag', tagging: { match_mode: 'relaxed', overwrite: false } },
          },
        },
      ]),
    );
    expect(await screen.findByText('Watching for changes')).toBeInTheDocument();
    expect(screen.getByText('Daily at 04:30 (Asia/Tokyo)')).toBeInTheDocument();
  });

  it('blocks an archive source without a destination', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({ jobs: [], items: {}, directories: { '': ['Inbox'] } });

    await user.click(await screen.findByRole('button', { name: 'Add source' }));
    const dialog = await screen.findByRole('dialog', { name: 'Add source' });
    await chooseFolder(user, 'Inbox');
    await user.click(within(dialog).getByRole('radio', { name: 'Archive loose tracks' }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    expect(await within(dialog).findByText('Choose a destination folder.')).toBeInTheDocument();
    expect(sourceRequests).toEqual([]);
  });

  it('saves an archive-albums rule with a destination and an album folder preset', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({ jobs: [], items: {}, directories: { '': ['Inbox', 'Shelf'] } });

    await user.click(await screen.findByRole('button', { name: 'Add source' }));
    const dialog = await screen.findByRole('dialog', { name: 'Add source' });
    await chooseFolder(user, 'Inbox');
    await user.click(within(dialog).getByRole('radio', { name: 'Archive albums' }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));
    expect(await within(dialog).findByText('Choose a destination folder.')).toBeInTheDocument();
    expect(sourceRequests).toEqual([]);

    await user.click(within(dialog).getByRole('button', { name: 'Choose destination…' }));
    const picker = await screen.findByRole('dialog', { name: 'Choose the destination folder' });
    await user.click(await within(picker).findByRole('button', { name: 'Open Shelf' }));
    await user.click(await within(picker).findByRole('button', { name: 'Use Shelf' }));
    await user.click(within(dialog).getByRole('radio', { name: 'Album only' }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    await waitFor(() =>
      expect(sourceRequests).toEqual([
        {
          method: 'create',
          config: {
            directory: 'Inbox',
            watch: false,
            schedule: null,
            action: { kind: 'archive_albums', archive_albums: { destination: 'Shelf', directory_template: '{album}' } },
          },
        },
      ]),
    );
  });

  it('runs a saved archive-albums source now', async () => {
    const user = userEvent.setup();
    const source = makeSource({
      action: { kind: 'archive_albums', archive_albums: { destination: 'Shelf', directory_template: '{album_artist}/{album}' } },
    });
    const { sourceRequests } = renderSources({ jobs: [], items: {}, sources: [source] });

    await user.click(await screen.findByRole('button', { name: 'Archive albums now: /Inbox' }));
    await waitFor(() => expect(sourceRequests).toEqual([{ method: 'scan', id: 'source-1' }]));
  });

  it('saves a group-into-albums rule with an optional link folder', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({ jobs: [], items: {}, directories: { '': ['Inbox', 'Albums'] } });

    await user.click(await screen.findByRole('button', { name: 'Add source' }));
    const dialog = await screen.findByRole('dialog', { name: 'Add source' });
    await chooseFolder(user, 'Inbox');
    await user.click(within(dialog).getByRole('radio', { name: 'Group into albums' }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));
    expect(await within(dialog).findByText('Choose an albums folder.')).toBeInTheDocument();
    expect(sourceRequests).toEqual([]);

    await user.click(within(dialog).getByRole('button', { name: 'Choose albums folder…' }));
    const picker = await screen.findByRole('dialog', { name: 'Choose the albums folder' });
    await user.click(await within(picker).findByRole('button', { name: 'Open Albums' }));
    await user.click(await within(picker).findByRole('button', { name: 'Use Albums' }));
    await user.click(within(dialog).getByRole('checkbox', { name: /Also link tracks into their other releases/ }));
    await user.click(within(dialog).getByRole('button', { name: 'Choose link folder…' }));
    const linkPicker = await screen.findByRole('dialog', { name: 'Choose the folder to link tracks into' });
    await user.click(await within(linkPicker).findByRole('button', { name: 'Use this folder' }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    await waitFor(() =>
      expect(sourceRequests).toEqual([
        {
          method: 'create',
          config: {
            directory: 'Inbox',
            watch: false,
            schedule: null,
            action: { kind: 'group_albums', group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: '' } },
          },
        },
      ]),
    );
  });

  it.each([
    ['the music root', ''],
    ['no folder', null],
    ['a folder', 'Mixes'],
  ])('keeps %s as the link folder of a group-into-albums source when it is edited and saved', async (_label, additionalDirectory) => {
    const user = userEvent.setup();
    const source = makeSource({
      action: {
        kind: 'group_albums',
        group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: additionalDirectory },
      },
    });
    const { sourceRequests } = renderSources({ jobs: [], items: {}, sources: [source] });

    await user.click(await screen.findByRole('button', { name: 'Edit: /Inbox' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit source' });
    const expectedText = additionalDirectory === null ? '' : additionalDirectory === '' ? 'Music root' : `/${additionalDirectory}`;
    expect(within(dialog).getByRole('textbox', { name: /Also link these tracks into/ })).toHaveValue(expectedText);
    await user.click(within(dialog).getByRole('checkbox', { name: /Run on a daily schedule/ }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    await waitFor(() =>
      expect(sourceRequests).toEqual([
        {
          method: 'update',
          id: 'source-1',
          config: {
            directory: 'Inbox',
            watch: false,
            schedule: { enabled: true, time: '03:00', timezone: expect.any(String) },
            action: {
              kind: 'group_albums',
              group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: additionalDirectory },
            },
          },
        },
      ]),
    );
  });

  it('drops the link folder of a source when links are turned off', async () => {
    const user = userEvent.setup();
    const source = makeSource({
      action: {
        kind: 'group_albums',
        group_albums: { destination: 'Albums', link_other_releases: true, additional_directory: '' },
      },
    });
    const { sourceRequests } = renderSources({ jobs: [], items: {}, sources: [source] });

    await user.click(await screen.findByRole('button', { name: 'Edit: /Inbox' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit source' });
    await user.click(within(dialog).getByRole('checkbox', { name: /Also link tracks into their other releases/ }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    await waitFor(() =>
      expect(sourceRequests.at(-1)?.config?.action).toEqual({
        kind: 'group_albums',
        group_albums: { destination: 'Albums', link_other_releases: false, additional_directory: null },
      }),
    );
  });

  it('edits a source without changing its folder and keeps a turned-off schedule', async () => {
    const user = userEvent.setup();
    const source = makeSource({
      watch: true,
      schedule: { enabled: true, time: '02:00', timezone: 'Europe/Paris' },
      action: { kind: 'tag', tagging: { match_mode: 'strict', overwrite: false } },
    });
    const { sourceRequests } = renderSources({ jobs: [], items: {}, sources: [source] });

    expect(await screen.findByText('Daily at 02:00 (Europe/Paris)')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Edit: /Inbox' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit source' });
    expect(within(dialog).getByRole('textbox', { name: /Source folder/ })).toHaveValue('/Inbox');
    expect(within(dialog).getByText('The folder cannot be changed after the source is created.')).toBeInTheDocument();
    expect(within(dialog).queryByRole('button', { name: 'Browse…' })).not.toBeInTheDocument();
    expect(within(dialog).getByRole('radio', { name: 'Strict' })).toBeChecked();

    await user.click(within(dialog).getByRole('radio', { name: 'Relaxed' }));
    await user.click(within(dialog).getByRole('checkbox', { name: /Run on a daily schedule/ }));
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    await waitFor(() =>
      expect(sourceRequests).toEqual([
        {
          method: 'update',
          id: 'source-1',
          config: {
            directory: 'Inbox',
            watch: true,
            schedule: { enabled: false, time: '02:00', timezone: 'Europe/Paris' },
            action: { kind: 'tag', tagging: { match_mode: 'relaxed', overwrite: false } },
          },
        },
      ]),
    );
    expect(await screen.findByText('Daily at 02:00 (Europe/Paris), paused')).toBeInTheDocument();
  });

  it('shows a translated message when the server rejects the settings', async () => {
    const user = userEvent.setup();
    renderSources({
      jobs: [],
      items: {},
      sources: [makeSource()],
      sourceSaveFailure: new ApiError(400, 'invalid_schedule', 'invalid_schedule'),
    });

    await user.click(await screen.findByRole('button', { name: 'Edit: /Inbox' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit source' });
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    expect(await within(dialog).findByRole('alert')).toHaveTextContent(
      'The source could not be saved (The schedule is not valid. Check the time and time zone.).',
    );
  });

  it('names the saved action on the run button of every source', async () => {
    renderSources({
      jobs: [],
      items: {},
      sources: [
        makeSource({ directory: 'A' }, 'source-1'),
        makeSource({ directory: 'B', action: { kind: 'tag', tagging: { match_mode: 'strict', overwrite: false } } }, 'source-2'),
        makeSource({ directory: 'C', action: { kind: 'rename', options: { album_template: '{title}', loose_template: '{title}' } } }, 'source-3'),
        makeSource(
          {
            directory: 'D',
            action: { kind: 'archive_tracks', archive: { destination: 'Shelf', directory_template: '{artist}', filename_template: null, include_album_tracks: false } },
          },
          'source-4',
        ),
        makeSource(
          { directory: 'E', action: { kind: 'group_albums', group_albums: { destination: 'Albums', link_other_releases: false } } },
          'source-5',
        ),
      ],
    });

    expect(await screen.findByRole('button', { name: 'Scan now: /A' })).toHaveTextContent('Scan now');
    expect(screen.getByRole('button', { name: 'Tag files now: /B' })).toHaveTextContent('Tag files now');
    expect(screen.getByRole('button', { name: 'Rename files now: /C' })).toHaveTextContent('Rename files now');
    expect(screen.getByRole('button', { name: 'Archive tracks now: /D' })).toHaveTextContent('Archive tracks now');
    expect(screen.getByRole('button', { name: 'Group into albums now: /E' })).toHaveTextContent('Group into albums now');
    expect(screen.queryByRole('button', { name: /^Scan now: \/(B|C|D|E)$/ })).not.toBeInTheDocument();
  });

  it('shows the message for a source folder that cannot be changed', async () => {
    const user = userEvent.setup();
    renderSources({
      jobs: [],
      items: {},
      sources: [makeSource()],
      sourceSaveFailure: new ApiError(409, 'source_directory_locked', 'source_directory_locked'),
    });

    await user.click(await screen.findByRole('button', { name: 'Edit: /Inbox' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit source' });
    await user.click(within(dialog).getByRole('button', { name: 'Save source' }));

    expect(await within(dialog).findByRole('alert')).toHaveTextContent(
      'The source could not be saved (The folder of a source cannot be changed after it is created.).',
    );
  });

  it('deletes a source after confirmation', async () => {
    const user = userEvent.setup();
    const { sourceRequests } = renderSources({ jobs: [], items: {}, sources: [makeSource()] });

    await user.click(await screen.findByRole('button', { name: 'Delete: /Inbox' }));
    const dialog = await screen.findByRole('dialog', { name: 'Delete source' });
    expect(sourceRequests).toEqual([]);
    await user.click(within(dialog).getByRole('button', { name: 'Delete source' }));

    await waitFor(() => expect(sourceRequests).toEqual([{ method: 'delete', id: 'source-1' }]));
    expect(await screen.findByText(/No source folders yet/)).toBeInTheDocument();
  });

  it('runs the saved action once and opens the job with its origin', async () => {
    const user = userEvent.setup();
    const source = makeSource({ action: { kind: 'tag', tagging: { match_mode: 'relaxed', overwrite: true } } });
    const { sourceRequests, created } = renderSources({ jobs: [], items: {}, sources: [source] });

    await user.click(await screen.findByRole('button', { name: 'Tag files now: /Inbox' }));

    await waitFor(() => expect(sourceRequests).toEqual([{ method: 'scan', id: 'source-1' }]));
    expect(created).toEqual([]);
    expect(await screen.findByRole('heading', { level: 2, name: 'Tag files' })).toBeInTheDocument();
    expect(await screen.findByText('Manual run on source /Inbox')).toBeInTheDocument();
    expect(new URLSearchParams(window.location.search).get('job')).toBe('job-1');
    expect(new URLSearchParams(window.location.search).has('view')).toBe(false);
    expect(screen.getByRole('heading', { level: 2, name: 'New job' })).toBeInTheDocument();
  });

  it('labels the origin of watch and schedule jobs from the job folder without loading sources', async () => {
    const user = userEvent.setup();
    window.history.replaceState(null, '', '/?job=job-2');
    const fake = createFakeApi({
      jobs: [
        makeJob({ id: 'job-2', directory: 'Inbox', origin: { source_id: 'source-1', trigger: 'watch' } }),
        makeJob({ id: 'job-3', directory: 'Gone/Album', origin: { source_id: 'deleted-source', trigger: 'schedule' } }),
        makeJob({ id: 'job-4', directory: '', origin: { source_id: 'source-3', trigger: 'manual' } }),
      ],
      items: { 'job-2': [], 'job-3': [], 'job-4': [] },
      sources: [],
    });
    const listSources = vi.spyOn(fake.api, 'listSources');
    render(
      <Providers api={fake.api}>
        <App />
      </Providers>,
    );

    expect(await screen.findByText('Folder watch on source /Inbox')).toBeInTheDocument();
    const recent = screen.getByRole('region', { name: 'Recent jobs' });
    expect(within(recent).getByText(/Daily schedule/)).toBeInTheDocument();
    await user.click(within(recent).getAllByRole('button')[1]!);
    expect(await screen.findByText('Daily schedule on source /Gone/Album')).toBeInTheDocument();
    await user.click(within(recent).getAllByRole('button')[2]!);
    expect(await screen.findByText('Manual run on source Music root')).toBeInTheDocument();
    expect(listSources).not.toHaveBeenCalled();
  });

  it('reports why a source could not be run', async () => {
    const user = userEvent.setup();
    renderSources({
      jobs: [],
      items: {},
      sources: [makeSource()],
      scanFailure: new ApiError(404, 'source_not_found', 'source_not_found'),
    });

    await user.click(await screen.findByRole('button', { name: 'Scan now: /Inbox' }));

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The source could not be run (This source could not be found. It may have been deleted.).',
    );
    expect(screen.getByRole('heading', { level: 2, name: 'Source folders' })).toBeInTheDocument();
  });
});
