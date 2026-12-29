import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { ManualJobConfig, QueueNode } from '../api/types';
import { ApiError } from '../api/errors';
import { forgetEditorDrafts } from '../features/console/editor';
import { JOB_OUTCOMES } from '../features/jobs/outcomes';
import { jobView, ViewStore, ViewStoreContext } from '../features/console/viewStore';
import { defaultTaggingOptions } from '../features/tagging/options';
import { appI18n } from '../i18n';
import { createFakeApi, makeFile, makeItem, makeJob, makeJobFile, makeQueueNode, type FakeApiState, type SelectionRequest } from '../test/fakeApi';
import { App } from './App';
import { Providers } from './Providers';

type User = ReturnType<typeof userEvent.setup>;

function renderApp(path: string, state: Partial<FakeApiState> = {}, store = new ViewStore(null)) {
  window.history.replaceState(null, '', path);
  const fake = createFakeApi({ jobs: [], items: {}, ...state });
  const view = render(
    <ViewStoreContext.Provider value={store}>
      <Providers api={fake.api}>
        <App />
      </Providers>
    </ViewStoreContext.Provider>,
  );
  return { ...fake, store, ...view };
}

const writeText = vi.fn<(text: string) => Promise<void>>();

function stubClipboard() {
  writeText.mockReset().mockResolvedValue(undefined);
  Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
}

/**
 * Opens the Run menu and picks a job kind. Mantine shows the dropdown after a transition, and jsdom may
 * still report it as hidden, so the item is found by role without the visibility check.
 */
async function runMenu(user: User, kind: string) {
  await user.click(await screen.findByRole('button', { name: 'Run on folder' }));
  await user.click(await screen.findByRole('menuitem', { name: kind, hidden: true }));
}

/**
 * Clicks an action of the selection bar. jsdom measures every button as 0 px wide, so the bar moves all
 * actions but the pinned ones into "More". The helper opens that menu when the action is not in the bar.
 */
async function pillAction(user: User, name: string) {
  const bar = await screen.findByRole('region', { name: 'Actions for selected files' });
  const direct = within(bar).queryByRole('button', { name });
  if (direct !== null) {
    await user.click(direct);
    return;
  }
  await user.click(within(bar).getByRole('button', { name: 'More' }));
  const entry = await screen.findByRole('menuitem', { name, hidden: true });
  await user.click(entry);
}

function inspector() {
  return screen.getByRole('complementary', { name: 'Inspector' });
}

function archiveGroup(name: 'By album' | 'By track') {
  return within(screen.getByRole('group', { name }));
}

const library = (count: number) => Array.from({ length: count }, (_, index) => makeFile(index + 1));

/** The requests that ask the server for every matching ID. A request that carries the selected IDs is a count review. */
const fullSelectionRequests = (requests: readonly SelectionRequest[]) => requests.filter(({ selectedIds }) => selectedIds === undefined);

describe('library', () => {
  beforeEach(() => window.localStorage.clear());

  it('scans without applying or replacing automatic cleanup settings from another folder', async () => {
    const user = userEvent.setup();
    const config: ManualJobConfig = {
      kind: 'cleanup_scan',
      cleanup_scan: {
        categories: ['invalid_symlink', 'empty_directory'],
        auto_clean: ['invalid_symlink'],
        grace_hours: 24, force_invalid_symlinks: true,
      },
    };
    const { created, api } = renderApp('/?dir=Inbox', {
      jobConfigurations: [{ directory: 'Other', config }],
    });
    await runMenu(user, 'Library cleanup');
    const panel = within(inspector());
    await waitFor(() => expect(panel.getByText('Settings loaded from /Other')).toBeVisible());
    expect(panel.getByRole('button', { name: 'Scan and clean' })).toHaveAccessibleDescription('/Inbox · Categories: 1');
    await user.click(panel.getByRole('button', { name: 'Scan only' }));
    await waitFor(() => expect(created).toEqual([{
      kind: 'cleanup_scan', directory: 'Inbox', remember_configuration: false,
      cleanup_scan: { categories: ['empty_directory', 'invalid_symlink'] },
    }]));
    expect(await api.getJobConfiguration({ kind: 'cleanup_scan', directory: 'Inbox' }))
      .toMatchObject({ source_directory: 'Other', config });
  });

  it('offers one archive action and records the chosen CUE and attachment policies', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/?dir=Inbox', { directories: { '': ['Inbox'] } });
    await user.click(await screen.findByRole('button', { name: 'Run on folder' }));
    const archiveMenuItem = await screen.findByRole('menuitem', { name: 'Archive music', hidden: true });
    const menu = archiveMenuItem.closest<HTMLElement>('[role="menu"]')!;
    const commands = within(menu).getAllByRole('menuitem', { hidden: true }).map(item => item.textContent?.trim());
    expect(commands).toEqual(['Library scan', 'Tag files', 'Archive music', 'Find duplicates', 'Library cleanup']);
    await user.click(archiveMenuItem);
    const body = within(inspector());
    const cue = await body.findByRole('checkbox', { name: 'Update CUE references' });
    expect(cue).toBeChecked();
    await user.click(cue);
    const albums = archiveGroup('By album');
    await user.click(albums.getByRole('button', { name: 'By album' }));
    await user.click(albums.getByRole('button', { name: 'Album options' }));
    expect(albums.getByRole('radio', { name: 'Keep the best' })).toBeChecked();
    await user.click(albums.getByRole('radio', { name: 'Keep all' }));
    await user.click(body.getByRole('button', { name: 'Start archiving' }));
    await waitFor(() => expect(created).toMatchObject([{
      kind: 'archive_music', directory: 'Inbox', archive_music: { update_cue: false, albums: { attachment_policy: 'keep_all' } },
    }]));
    act(() => {
      window.history.pushState(null, '', '/jobs/job-1');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await user.click(await screen.findByRole('button', { name: 'Details' }));
    const details = within(inspector());
    expect((await details.findByText('Update CUE references')).nextElementSibling).toHaveTextContent('Off');
    expect(details.getByText('Same-name attachments · Keep all')).toBeInTheDocument();
  });

  it('lists the files of the current folder and counts the matches', async () => {
    renderApp('/', { files: library(3) });
    expect(await screen.findByRole('button', { name: 'View track-0001.flac' })).toBeInTheDocument();
    expect(await screen.findByText('3 files')).toBeInTheDocument();
  });

  it('uses the verified album’s resolved positions for conventional and registered discs', async () => {
    const directory = 'Artist/Record';
    const tracks = [
      makeFile(1, { path: `${directory}/CD1/z.wav`, media: { title: 'One', disc: 1, track: 1, has_cover: false } }),
      makeFile(2, { path: `${directory}/CD1/a.wav`, media: { title: 'Two', track: 2, has_cover: false } }),
      makeFile(3, { path: `${directory}/Disc 02/b.wav`, media: { title: 'Three', track: 1, has_cover: false } }),
      makeFile(4, { path: `${directory}/Set 2/Part Two/c.wav`, media: { title: 'Four', disc: 1, track: 9, has_cover: false } }),
      makeFile(5, { path: `${directory}/Unknown Disc/d.wav`, media: { title: 'Five', disc: 3, track: 8, has_cover: false } }),
    ];
    const album = {
      title: 'Record', directory, tracks,
      positions: {
        'file-1': { disc: 1, track: 1 },
        'file-2': { disc: 1, track: 2 },
        'file-3': { disc: 2, track: 1 },
        'file-4': { disc: 2, track: 2 },
        'file-5': { disc: null, track: null },
      },
    };
    renderApp('/albums/file-4', { libraryAlbums: { 'file-4': album } });

    const linksIn = async (name: RegExp) => within((await screen.findByRole('heading', { name })).closest('section')!)
      .getAllByRole('link').map((link) => link.textContent);
    expect(await linksIn(/^Disc 1$/)).toEqual(['One', 'Two']);
    expect(await linksIn(/^Disc 2$/)).toEqual(['Three', 'Four']);
    expect(await linksIn(/^Unknown disc$/)).toEqual(['Five']);
    const registered = within(screen.getByRole('link', { name: 'Four' }).closest('li')!);
    expect(registered.getByText('2', { exact: true })).toBeVisible();
    expect(registered.queryByText('9', { exact: true })).toBeNull();
    const unnumbered = within(screen.getByRole('link', { name: 'Five' }).closest('li')!);
    expect(unnumbered.queryByText('8', { exact: true })).toBeNull();
  });

  it('marks unverified lyrics without hiding the valid lyrics recorded for the same file', async () => {
    const unknown = { has_cover: false, lyrics_unknown: true };
    renderApp('/', { files: [
      makeFile(1, { media: unknown }),
      makeFile(2, { media: { ...unknown, lyrics_bytes: 256 } }),
    ] });

    const first = (await screen.findByRole('button', { name: 'View track-0001.flac' })).closest('[role="listitem"]');
    const second = (await screen.findByRole('button', { name: 'View track-0002.flac' })).closest('[role="listitem"]');
    const unverified = 'Lyrics or subtitles could not be verified';
    expect(within(first as HTMLElement).getByTitle(unverified)).toBeInTheDocument();
    expect(within(first as HTMLElement).queryByTitle(/^Lyrics \d/)).not.toBeInTheDocument();
    expect(within(second as HTMLElement).getByTitle(unverified)).toBeInTheDocument();
    expect(within(second as HTMLElement).getByTitle('Lyrics 256 byte')).toBeInTheDocument();
  });
  it('explains a folder that was never scanned and starts the first scan from the list', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/?dir=Jazz', { directories: { '': ['Jazz'] } });

    expect(await screen.findByRole('heading', { name: 'Find music in /Jazz' })).toBeVisible();
    expect(screen.getByText(appI18n.t('newJob.kindDescription.scan'))).toBeVisible();
    expect(screen.queryByRole('searchbox')).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Scan this folder' }));

    await waitFor(() => expect(created).toEqual([{ kind: 'scan', directory: 'Jazz' }]));
    const scan = await screen.findByRole('link', { name: appI18n.t('library.viewScan') });
    expect(scan).toHaveAttribute('href', '/jobs/job-1');
    expect(scan.closest('[role="status"]')).toHaveTextContent(`${appI18n.t('jobKind.scan')} · ${appI18n.t('jobStatus.queued')}`);
    expect(screen.queryByRole('button', { name: 'Scan this folder' })).not.toBeInTheDocument();
  });

  it('links an empty folder to its own previous scan', async () => {
    renderApp('/?dir=Jazz', { jobs: [makeJob({ id: 'other' }), makeJob({ id: 'jazz', directory: 'Jazz' })] });
    expect(await screen.findByRole('heading', { name: 'No music is indexed in /Jazz' })).toBeVisible();
    expect(screen.getByRole('link', { name: 'View scan' })).toHaveAttribute('href', '/jobs/jazz');
    expect(screen.getByRole('button', { name: 'Scan this folder' })).toBeEnabled();
  });

  it('shows a different message when filters match nothing', async () => {
    const user = userEvent.setup();
    renderApp('/', { files: library(2) });
    await screen.findByText('2 files');

    await user.type(screen.getByRole('searchbox', { name: 'Search the library' }), 'zzz');
    expect(await screen.findByText('No files match these filters.')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Scan this folder' })).not.toBeInTheDocument();
    await user.click(screen.getAllByRole('button', { name: 'Clear filters' })[0]!);
    expect(await screen.findByText('2 files')).toBeInTheDocument();
  });

  it('keeps showing the previous rows while a search loads and sends the literal text', async () => {
    const user = userEvent.setup();
    const { libraryRequests } = renderApp('/', { files: [makeFile(1, { path: 'Inbox/live & 50%.flac' }), makeFile(2)] });
    await screen.findByText('2 files');

    await user.type(screen.getByRole('searchbox', { name: 'Search the library' }), '  live & 50%  ');
    expect(await screen.findByText('1 file')).toBeInTheDocument();
    expect(libraryRequests.at(-1)?.query.q).toBe('live & 50%');
    expect(screen.queryByRole('button', { name: 'View track-0002.flac' })).not.toBeInTheDocument();
  });

  it('filters by tag values and names them as current values', async () => {
    const user = userEvent.setup();
    const { libraryRequests } = renderApp('/', {
      files: [
        makeFile(1, { media: { title: 'A', album: 'Blue Train', artist: 'John', track: 1, has_cover: false } }),
        makeFile(2, { media: { title: 'B', album: 'Giant Steps', artist: 'John', track: 2, has_cover: false } }),
      ],
    });
    await screen.findByText('2 files');

    const trigger = screen.getByRole('button', { name: 'Tag filters' });
    // Mantine hides a popover when its anchor has jsdom's zero-sized rectangle.
    vi.spyOn(trigger, 'getBoundingClientRect').mockReturnValue(new DOMRect(100, 100, 120, 32));
    await user.click(trigger);
    const dialog = await screen.findByRole('dialog', { name: 'Tag filters' });
    fireEvent.change(within(dialog).getByRole('combobox', { name: 'Field', hidden: true }), { target: { value: 'album' } });
    fireEvent.change(within(dialog).getByRole('textbox', { name: 'Value of Album', hidden: true }), { target: { value: 'Blue Train' } });
    await user.click(within(dialog).getByRole('button', { name: 'Apply', hidden: true }));

    expect(await screen.findByText('1 file')).toBeInTheDocument();
    expect(screen.getByText('Album = Blue Train')).toBeInTheDocument();
    expect(libraryRequests.at(-1)?.query.conditions).toEqual([{ field: 'album', value: 'Blue Train' }]);
  });

  it('opens folder automation inside the shell with the queue still in the sidebar', async () => {
    renderApp('/automation', { jobs: [makeJob({ kind: 'archive_music', state: 'running' })] });
    expect(await screen.findByRole('heading', { level: 2, name: 'Folder Automation' })).toBeInTheDocument();
    expect(await within(await screen.findByRole('region', { name: 'Job queue' })).findByRole('link', { name: /Music archive/ })).toBeInTheDocument();
  });

  it('makes the closed narrow sidebar inert and moves focus in and out of the open navigation', async () => {
    const user = userEvent.setup();
    const matchMedia = window.matchMedia;
    const viewport = vi.spyOn(window, 'matchMedia').mockImplementation((query) => ({
      ...matchMedia(query),
      matches: query === '(max-width: 63.99em)',
    }));
    try {
      renderApp('/automation');
      const menu = await screen.findByRole('button', { name: 'Open navigation' });
      const sidebar = document.getElementById(menu.getAttribute('aria-controls')!);
      expect(sidebar).toBeInstanceOf(HTMLElement);
      expect(sidebar).toHaveAttribute('inert');

      await user.click(menu);
      expect(sidebar).not.toHaveAttribute('inert');
      expect(menu).toHaveAttribute('aria-expanded', 'true');
      expect(within(sidebar!).getByRole('link', { name: 'MusicDrawer' })).toHaveFocus();
      await user.tab();
      expect(sidebar).toContainElement(document.activeElement as HTMLElement);

      await user.keyboard('{Escape}');
      expect(sidebar).toHaveAttribute('inert');
      expect(menu).toHaveAttribute('aria-expanded', 'false');
      expect(menu).toHaveFocus();
    } finally {
      viewport.mockRestore();
    }
  });
});

describe('job results', () => {
  beforeEach(() => window.localStorage.clear());

  it.each([
    ['archive_music', 'album_joined', 'Added to an existing album', 'updated'],
    ['archive_music', 'album_disambiguated', 'Album folder name adjusted', 'updated'],
    ['archive_music', 'album_dependency_cycle', 'Skipped because album moves depend on each other', 'skipped'],
    ['tag', 'lyrics_unverified', 'Lyrics or subtitles could not be verified. Existing content was kept.', 'skipped'],
  ] as const)('filters %s by %s using the normal result filter', async (kind, reason, label, status) => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind })],
      items: { 'job-1': [
        makeJobFile(1, {}, { status, reason, missing: [] }),
        makeJobFile(2, {}, { status, reason: null, missing: [] }),
      ] },
    });
    await screen.findByRole('button', { name: 'View track-0002.flac' });
    await user.selectOptions(screen.getByRole('combobox', { name: 'Filter by reason' }), reason);
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0002.flac' })).not.toBeInTheDocument());
    const results = screen.getByRole('region', { name: 'Files' });
    expect(within(results).getByText(label, { ignore: 'option' })).toBeInTheDocument();
  });

  it('finds the same archive result by either reason and shows each reason once in the row', async () => {
    const user = userEvent.setup();
    const { itemRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', updated: 2 })],
      items: { 'job-1': [
        makeJobFile(1, {}, {
          status: 'updated', reason: 'album_joined', missing: [],
          other_reasons: ['album_disambiguated', 'album_joined', 'album_disambiguated'],
        }),
        makeJobFile(2, {}, { status: 'updated', reason: null, missing: [] }),
      ] },
    });
    const filter = await screen.findByRole('combobox', { name: 'Filter by reason' });
    for (const reason of ['album_disambiguated', 'album_joined']) {
      await user.selectOptions(filter, reason);
      await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0002.flac' })).not.toBeInTheDocument());
      await waitFor(() => expect(itemRequests.at(-1)?.query.reason).toBe(reason));
      const row = within((await screen.findByRole('button', { name: 'View track-0001.flac' })).closest('[data-variant]') as HTMLElement);
      expect(row.getByText('Updated')).toBeInTheDocument();
      const primary = row.getByText('Added to an existing album');
      const secondary = row.getByText('Album folder name adjusted');
      expect(primary.nextElementSibling).toBe(secondary);
    }
  });

  it('shows the current file first and what the run recorded beside it', async () => {
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', updated: 1 })],
      items: { 'job-1': [makeItem(1, { status: 'updated', reason: null, missing: [], path: 'Inbox/01.flac', actual_path: 'Inbox/01 - Automatic.flac' })] },
    });

    expect(await screen.findByRole('button', { name: 'View 01 - Automatic.flac' })).toBeInTheDocument();
    expect(screen.getByText('Was 01.flac')).toBeInTheDocument();
    expect(screen.getAllByText('This run').length).toBeGreaterThan(0);
  });

  it('shows archive moves as old and new folders', async () => {
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', directory: 'Inbox', updated: 1 })],
      items: { 'job-1': [makeItem(1, { status: 'updated', reason: null, missing: [], path: 'Inbox/a.flac', actual_path: 'Archive/Artist A/a.flac' })] },
    });

    const row = (await screen.findByRole('button', { name: 'View a.flac' })).closest('[data-variant]') as HTMLElement;
    expect(within(row).getByText('Old folder')).toBeInTheDocument();
    expect(within(row).getByText('/Inbox')).toBeInTheDocument();
    expect(within(row).getByText('New folder')).toBeInTheDocument();
    expect(within(row).getByText('/Archive/Artist A')).toBeInTheDocument();
    expect(within(row).getByText('Updated')).toBeInTheDocument();
  });

  it('keeps the run result of a moved file when only the selected files are shown', async () => {
    const user = userEvent.setup();
    const { jobLookupRequests, lookupRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', directory: 'Inbox', updated: 2 })],
      items: {
        'job-1': [
          makeItem(1, { status: 'updated', reason: null, missing: [], path: 'Inbox/a.flac', actual_path: 'Archive/Artist A/a.flac' }),
          makeItem(2, { status: 'updated', reason: null, missing: [], path: 'Inbox/b.flac', actual_path: 'Archive/Artist B/b.flac' }),
        ],
      },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select a.flac' }));
    await user.type(screen.getByRole('searchbox', { name: 'Search job files' }), 'b.flac');
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View a.flac' })).not.toBeInTheDocument());
    await user.click(screen.getByRole('checkbox', { name: /Selected only/ }));

    await waitFor(() => expect(screen.queryByRole('button', { name: 'View b.flac' })).not.toBeInTheDocument());
    const row = (await screen.findByRole('button', { name: 'View a.flac' })).closest('[data-variant]') as HTMLElement;
    expect(within(row).getByText('Old folder')).toBeInTheDocument();
    expect(within(row).getByText('/Inbox')).toBeInTheDocument();
    expect(within(row).getByText('Updated')).toBeInTheDocument();
    expect(jobLookupRequests).toHaveLength(1);
    expect(jobLookupRequests[0]?.jobId).toBe('job-1');
    expect(lookupRequests).toHaveLength(0);

    await user.click(within(row).getByRole('button', { name: 'View a.flac' }));
    await waitFor(() => expect(new URLSearchParams(window.location.search).get('file')).toBe('row-0'));
    expect((await screen.findAllByText('This run')).length).toBeGreaterThan(0);

    await user.click(within(row).getByRole('checkbox', { name: 'Select a.flac' }));
    expect(await screen.findByRole('button', { name: 'View b.flac' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'View a.flac' })).not.toBeInTheDocument();
    expect(screen.getByRole('searchbox', { name: 'Search job files' })).toHaveValue('b.flac');
    await user.click(screen.getByRole('checkbox', { name: 'Select b.flac' }));
    expect(screen.getByRole('checkbox', { name: /Selected only/ })).not.toBeChecked();
  });

  it('labels unknown reasons generically and copies the recorded path when the file has no current location', async () => {
    const user = userEvent.setup();
    stubClipboard();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', failed: 1 })],
      items: { 'job-1': [makeJobFile(1, { current: null, file_id: null }, { status: 'failed', reason: 'future_reason', missing: [], path: 'Inbox/track-0001.flac', actual_path: '' })] },
    });

    expect(await screen.findByText('Other reason (future_reason)')).toBeInTheDocument();
    await user.click(await screen.findByRole('button', { name: 'Copy path of track-0001.flac' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('Inbox/track-0001.flac'));
  });

  it('hides unchanged results by default and shows them with the unchanged type or all results', async () => {
    const user = userEvent.setup();
    const { itemRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', skipped: 1, unchanged: 1 })],
      items: {
        'job-1': [
          makeItem(1, { reason: 'no_match', missing: [] }),
          makeItem(2, { status: 'unchanged', reason: null, missing: [] }),
        ],
      },
    });

    expect(await screen.findByRole('button', { name: 'View track-0001.flac' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'View track-0002.flac' })).not.toBeInTheDocument();
    const unchanged = await screen.findByRole('checkbox', { name: /^Unchanged/ });
    expect(unchanged).not.toBeChecked();
    expect(screen.getByRole('checkbox', { name: /^No data/ })).toBeChecked();
    expect(itemRequests.at(-1)?.query.outcomes).not.toContain('unchanged');

    await user.click(unchanged);
    expect(await screen.findByRole('button', { name: 'View track-0002.flac' })).toBeInTheDocument();
    expect(itemRequests.at(-1)?.query.outcomes).toContain('unchanged');
    expect(screen.getByRole('button', { name: /All results 2/ })).toHaveAttribute('aria-pressed', 'true');
    await user.click(unchanged);
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0002.flac' })).not.toBeInTheDocument());

    const all = screen.getByRole('button', { name: /All results 2/ });
    await user.click(all);
    expect(await screen.findByRole('button', { name: 'View track-0002.flac' })).toBeInTheDocument();
    expect(all).toHaveFocus();
  });

  it('finds partially tagged files by current metadata even when the run already wrote other fields', async () => {
    const user = userEvent.setup();
    const { itemRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', updated: 2, skipped: 1 })],
      items: { 'job-1': [
        makeJobFile(1, { current: makeFile(1, { media: { title: 'One', has_cover: false } }) },
          { status: 'updated', outcome: 'updated', updated_fields: ['title'], missing: ['album'] }),
        makeJobFile(2, {}, { status: 'updated', outcome: 'updated', updated_fields: ['title'], missing: ['album'] }),
        makeJobFile(3, { current: makeFile(3, { media: { title: 'Three', has_cover: false } }) },
          { outcome: 'no_data', missing: ['album'], reason: 'no_match' }),
      ] },
    });
    await screen.findByRole('button', { name: 'View track-0002.flac' });
    await user.selectOptions(screen.getByRole('combobox', { name: appI18n.t('filters.currentMissing') }), 'album');
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0002.flac' })).not.toBeInTheDocument());
    expect(screen.getByRole('button', { name: 'View track-0001.flac' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'View track-0003.flac' })).toBeInTheDocument();
    expect(itemRequests.at(-1)?.query.missing).toBe('album');
    await user.selectOptions(screen.getByRole('combobox', { name: 'Filter by reason' }), 'no_match');
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0001.flac' })).not.toBeInTheDocument());
    expect(itemRequests.at(-1)?.query).toMatchObject({ missing: 'album', reason: 'no_match' });
  });

  it('combines any mix of result types and keeps a type reselectable at zero results', async () => {
    const user = userEvent.setup();
    const { itemRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', updated: 1, skipped: 2, failed: 1 })],
      items: {
        'job-1': [
          makeItem(1, { status: 'updated', reason: null, missing: [] }),
          makeItem(2, { reason: 'no_match', missing: [] }),
          makeItem(3, { reason: 'provider_failed', missing: [] }),
          makeItem(4, { status: 'failed', reason: 'tag_failed', missing: [] }),
        ],
      },
    });

    await screen.findByRole('button', { name: 'View track-0001.flac' });
    for (const name of [/^Updated/, /^No data/]) await user.click(screen.getByRole('checkbox', { name }));
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0001.flac' })).not.toBeInTheDocument());
    expect(screen.queryByRole('button', { name: 'View track-0002.flac' })).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'View track-0003.flac' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'View track-0004.flac' })).toBeInTheDocument();
    expect(itemRequests.at(-1)?.query.outcomes).toEqual(['skipped', 'failed']);

    await user.click(screen.getByRole('checkbox', { name: /^Skipped/ }));
    await user.click(screen.getByRole('checkbox', { name: /^Failed/ }));
    await user.click(screen.getByRole('checkbox', { name: /^Unchanged 0/ }));
    await user.click(screen.getByRole('checkbox', { name: /^Unchanged 0/ }));
    expect(screen.getByRole('checkbox', { name: /^Unchanged 0/ })).not.toBeChecked();
  });

  it('selects only one result type on double click, or all the others when it was the only one', async () => {
    const user = userEvent.setup();
    const { itemRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', updated: 1, failed: 1 })],
      items: {
        'job-1': [
          makeItem(1, { status: 'updated', reason: null, missing: [] }),
          makeItem(2, { status: 'failed', reason: 'tag_failed', missing: [] }),
        ],
      },
    });

    await screen.findByRole('button', { name: 'View track-0001.flac' });
    const failed = screen.getByText('Failed 1');
    await user.dblClick(failed);
    await waitFor(() => expect(itemRequests.at(-1)?.query.outcomes).toEqual(['failed']));
    expect(screen.getByRole('checkbox', { name: /^Failed/ })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: /^Updated/ })).not.toBeChecked();

    await user.selectOptions(screen.getByRole('combobox', { name: 'Filter by reason' }), 'tag_failed');
    await waitFor(() => expect(itemRequests.at(-1)?.query.reason).toBe('tag_failed'));
    const beforeInverting = itemRequests.length;
    await user.dblClick(failed);
    await waitFor(() => expect(itemRequests.at(-1)?.query).toMatchObject({
      outcomes: ['updated', 'unchanged', 'skipped', 'no_data'],
      reason: 'tag_failed',
    }));
    expect(itemRequests.slice(beforeInverting).map(({ query }) => query.outcomes)).not.toContainEqual([]);
    expect(screen.getByRole('checkbox', { name: /^Failed/ })).not.toBeChecked();
    expect(screen.getByRole('checkbox', { name: /^Unchanged 0/ })).toBeChecked();

    await user.dblClick(screen.getByText(/^Skipped/));
    await waitFor(() => expect(itemRequests.at(-1)?.query.outcomes).toEqual(['skipped']));

    await user.click(screen.getByText('Updated 1'));
    await user.click(screen.getByText('No data 0'));
    await waitFor(() => expect(itemRequests.at(-1)?.query.outcomes).toEqual(['updated', 'skipped', 'no_data']));
  });

  it('says when no result type is selected and offers to show everything again', async () => {
    const user = userEvent.setup();
    const { itemRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', skipped: 1 })],
      items: { 'job-1': [makeItem(1)] },
    });

    await screen.findByRole('button', { name: 'View track-0001.flac' });
    for (const name of [/^Updated/, /^Missing tags/, /^Skipped/, /^Failed/]) await user.click(screen.getByRole('checkbox', { name }));
    expect(await screen.findByText('No result types are selected, so no results are shown.')).toBeInTheDocument();
    expect(itemRequests.at(-1)?.query.outcomes).toEqual([]);
    expect(screen.queryByRole('button', { name: 'View track-0001.flac' })).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Show all results' }));
    expect(await screen.findByRole('button', { name: 'View track-0001.flac' })).toBeInTheDocument();
  });

  it('offers only the result types that fit the job kind', async () => {
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ id: 'job-1', kind: 'scan', unchanged: 1 }), makeJob({ id: 'job-2', kind: 'tag' })],
      items: { 'job-1': [], 'job-2': [] },
    });

    for (const name of [/^New/, /^Moved/, /^File replaced/, /^Can’t read/, /^Failed/]) {
      expect(await screen.findByRole('checkbox', { name })).toBeInTheDocument();
    }
    expect(screen.queryByRole('combobox', { name: 'Filter by reason' })).not.toBeInTheDocument();
  });

  it('offers missing tags to organizers, shows them neutrally and keeps the reason line out of the badge', async () => {
    renderApp('/jobs/job-1', { jobs: [makeJob({ kind: 'archive_music', skipped: 1 })], items: { 'job-1': [makeItem(1)] } });

    await screen.findByRole('button', { name: 'View track-0001.flac' });
    expect(screen.getByRole('checkbox', { name: /^Missing tags 1/ })).toBeChecked();
    expect(screen.queryByRole('checkbox', { name: /^No data/ })).not.toBeInTheDocument();
    const item = within(screen.getByRole('list', { name: 'Files' })).getAllByRole('listitem')[0] as HTMLElement;
    const run = item.querySelector('[data-outcome]');
    expect(run).toHaveAttribute('data-outcome', 'missing_tags');
    expect(within(run as HTMLElement).getAllByText('Missing tags')).toHaveLength(1);
  });

  it('keeps informative reasons under the no data badge and hides its marker reason', async () => {
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', skipped: 2 })],
      items: { 'job-1': [makeItem(1, { reason: 'no_match', missing: [] }), makeItem(2, { reason: 'tag_no_data', missing: [] })] },
    });

    await screen.findByRole('button', { name: 'View track-0001.flac' });
    expect(screen.getAllByText('No data').length).toBeGreaterThan(0);
    expect(within(screen.getByRole('list', { name: 'Files' })).getAllByText(/No match/i)).toHaveLength(1);
    expect(screen.queryByText(/tag_no_data/)).not.toBeInTheDocument();
  });

  it('follows every result type while All results is on and detaches on the first edit', async () => {
    const user = userEvent.setup();
    const { itemRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', skipped: 1, unchanged: 1 })],
      items: { 'job-1': [makeItem(1, { reason: 'no_match', missing: [] }), makeItem(2, { status: 'unchanged', reason: null, missing: [] })] },
    });

    await screen.findByRole('button', { name: 'View track-0001.flac' });
    await user.click(screen.getByRole('button', { name: /All results/ }));
    await screen.findByRole('button', { name: 'View track-0002.flac' });
    expect(itemRequests.at(-1)?.query.outcomes).toEqual(JOB_OUTCOMES);
    expect(screen.getByRole('button', { name: /All results/ })).toHaveAttribute('aria-pressed', 'true');

    await user.click(screen.getByRole('checkbox', { name: /^Unchanged/ }));
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0002.flac' })).not.toBeInTheDocument());
    expect(screen.getByRole('checkbox', { name: /^Unchanged/ })).not.toBeChecked();
    expect(screen.getByRole('button', { name: /All results/ })).toHaveAttribute('aria-pressed', 'false');
  });

  it('does not offer scan-only types for a tag job unless the server counted them', async () => {
    renderApp('/jobs/job-1', { jobs: [makeJob({ kind: 'tag', skipped: 1 })], items: { 'job-1': [makeItem(1)] } });
    await screen.findByRole('checkbox', { name: /^No data/ });
    for (const name of [/^New/, /^Moved/, /^File replaced/, /^Can’t read/]) {
      expect(screen.queryByRole('checkbox', { name })).not.toBeInTheDocument();
    }
  });

  it('sends the chosen reason to the server and keeps the list on screen while it loads', async () => {
    const user = userEvent.setup();
    const { itemRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', skipped: 3, missing_tags: 1 })],
      items: {
        'job-1': [
          makeItem(1),
          makeItem(2, { reason: 'destination_exists', missing: [] }),
          makeItem(3, { reason: 'destination_exists', missing: [] }),
        ],
      },
    });

    await screen.findByRole('button', { name: 'View track-0001.flac' });
    const reason = screen.getByRole('combobox', { name: 'Filter by reason' });
    expect(within(reason).getByRole('option', { name: 'Destination exists (2)' })).toBeInTheDocument();
    expect(within(reason).getAllByRole('option')).toHaveLength(3);
    await user.selectOptions(reason, 'destination_exists');
    await waitFor(() => expect(screen.queryByRole('button', { name: 'View track-0001.flac' })).not.toBeInTheDocument());
    expect(screen.getByRole('button', { name: 'View track-0002.flac' })).toBeInTheDocument();
    expect(itemRequests.at(-1)?.query).toMatchObject({ reason: 'destination_exists' });
    await user.click(screen.getByRole('button', { name: /All results/ }));
    expect(await screen.findByRole('button', { name: 'View track-0001.flac' })).toBeInTheDocument();
    expect(itemRequests.at(-1)?.query.reason).toBeUndefined();
    expect(screen.getByRole('combobox', { name: 'Filter by reason' })).toHaveValue('');
  });

  it('searches the results of a job by the current title and by the recorded path', async () => {
    const user = userEvent.setup();
    const files = [makeFile(1, { media: { title: 'Intro', artist: 'Band', has_cover: false } }), makeFile(2, { media: { title: 'Outro', artist: 'Band', has_cover: false } })];
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', updated: 2 })],
      files,
      items: { 'job-1': files.map((file, index) => makeJobFile(index + 1, { current: file }, { status: 'updated', reason: null, missing: [] })) },
    });

    await screen.findByText('Intro');
    await user.type(screen.getByRole('searchbox', { name: 'Search job files' }), 'outro');
    await waitFor(() => expect(screen.queryByText('Intro')).not.toBeInTheDocument());
    expect(screen.getByText('Outro')).toBeInTheDocument();
  });

  it('keeps the queue in the sidebar while a job is open and marks the open job', async () => {
    renderApp('/jobs/job-1', { jobs: [makeJob({ kind: 'archive_music', state: 'running', skipped: 1 }), makeJob({ id: 'job-2', kind: 'tag', state: 'queued' })], items: { 'job-1': [makeItem(1)] } });

    const queue = await screen.findByRole('region', { name: 'Job queue' });
    expect(await within(queue).findByRole('link', { name: /Music archive/ })).toHaveAttribute('aria-current', 'page');
    expect(within(queue).getByRole('link', { name: /Tag files/ })).not.toHaveAttribute('aria-current');
  });
});

describe('selection', () => {
  beforeEach(() => window.localStorage.clear());

  it('selects every matching file across pages by ID and copies the paths in order', async () => {
    const user = userEvent.setup();
    stubClipboard();
    const files = library(650);
    const store = new ViewStore(null);
    store.update('console', { selected: ['file-1'] });
    const { selectionRequests, lookupRequests } = renderApp('/', { files }, store);

    const all = await screen.findByRole('checkbox', { name: 'Select all matching files' });
    await waitFor(() => expect(all).toBePartiallyChecked());
    await user.click(all);
    expect(await screen.findByText('650 selected files')).toBeInTheDocument();
    expect(fullSelectionRequests(selectionRequests)).toHaveLength(1);

    await pillAction(user, 'Copy paths');
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    expect(writeText.mock.calls[0]?.[0].split('\n')).toEqual(files.map((file) => file.path));
    expect(lookupRequests.flat()).toHaveLength(650);

    await waitFor(() => expect(selectionRequests.some(({ selectedIds }) => selectedIds?.length === 650)).toBe(true));
    await waitFor(() => expect(all).toBeChecked());
    await user.click(all);
    expect(store.read('console').selected).toEqual([]);
    expect(all).not.toBeChecked();
    expect(fullSelectionRequests(selectionRequests)).toHaveLength(1);
  }, 20_000);

  it('submits every selectable failure even when the first page contains only unavailable results', async ({ onTestFinished }) => {
    const height = vi.spyOn(HTMLElement.prototype, 'offsetHeight', 'get').mockReturnValue(84);
    onTestFinished(() => height.mockRestore());
    const user = userEvent.setup();
    const failure = { status: 'failed' as const, reason: 'tag_failed', missing: [] };
    const gone = Array.from({ length: 100 }, (_, index) => makeJobFile(index, { current: null }, failure));
    const retry = Array.from({ length: 235 }, (_, index) => makeJobFile(100 + index, {}, failure));
    const { created, itemRequests, selectionRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', failed: gone.length + retry.length, updated: 1 })],
      items: { 'job-1': [...gone, ...retry, makeJobFile(900, {}, { status: 'updated', reason: null, missing: [] })] },
    });
    await user.dblClick(await screen.findByText(`Failed ${gone.length + retry.length}`));
    await waitFor(() => expect(itemRequests.at(-1)?.query.outcomes).toEqual(['failed']));
    await screen.findByText('235 selectable files match');
    const all = screen.getByRole('checkbox', { name: 'Select all matching files' });
    await waitFor(() => expect(all).toBeEnabled());
    await user.click(all);
    expect(await screen.findByText('235 selected files')).toBeInTheDocument();
    expect(selectionRequests.filter(({ selectedIds }) => selectedIds === undefined)).toMatchObject([
      { jobId: 'job-1', query: { outcomes: ['failed'] } },
    ]);
    expect(itemRequests.every(({ offset }) => offset === 0)).toBe(true);
    await pillAction(user, 'Tag from sources');
    await user.click(await screen.findByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(created[0]).toMatchObject({
      kind: 'tag', selection: { mode: 'files', ids: retry.map(file => file.file_id) },
    }));
  });

  it('only clears matching IDs when the selection also includes hidden and unavailable files', async () => {
    const user = userEvent.setup();
    const store = new ViewStore(null);
    store.update('console', { search: 'track-000', selected: ['file-10', 'file-11', 'gone', 'file-1'] });
    const { selectionRequests } = renderApp('/', { files: library(11) }, store);
    const all = await screen.findByRole('checkbox', { name: 'Select all matching files' });
    await waitFor(() => expect(all).toBePartiallyChecked());
    await user.click(all);
    await waitFor(() => expect(all).toBeChecked());
    expect(store.read('console').selected).toHaveLength(12);
    await user.click(all);
    await waitFor(() => expect(store.read('console').selected).toEqual(['file-10', 'file-11', 'gone']));
    await waitFor(() => expect(all).not.toBeChecked());
    expect(all).not.toBePartiallyChecked();
    expect(fullSelectionRequests(selectionRequests)).toHaveLength(1);
  });

  it('keeps the hidden and unavailable files when a filter is applied after selecting everything', async () => {
    const user = userEvent.setup();
    const store = new ViewStore(null);
    store.update('console', { selected: ['gone'] });
    renderApp('/', { files: library(11) }, store);
    const all = await screen.findByRole('checkbox', { name: 'Select all matching files' });
    await screen.findByText('11 files');
    await waitFor(() => expect(all).toBeEnabled());
    await user.click(all);
    await waitFor(() => expect(store.read('console').selected).toHaveLength(12));

    await user.type(screen.getByRole('searchbox', { name: 'Search the library' }), 'track-001');
    expect(await screen.findByRole('button', { name: '9 hidden by filters' })).toBeInTheDocument();
    await waitFor(() => expect(all).toBeEnabled());
    await waitFor(() => expect(all).toBeChecked());
    await user.click(all);

    await waitFor(() =>
      expect(store.read('console').selected).toEqual(['gone', ...Array.from({ length: 9 }, (_, index) => `file-${index + 1}`)]),
    );
    await waitFor(() => expect(all).not.toBeChecked());
  });

  it('clears a selected job list in the browser without asking for its IDs again', async () => {
    const user = userEvent.setup();
    const failure = { status: 'failed' as const, reason: 'tag_failed', missing: [] };
    const rows = Array.from({ length: 150 }, (_, index) => makeJobFile(index + 1, {}, failure));
    const { selectionRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', failed: rows.length })],
      items: { 'job-1': rows },
    });
    const all = await screen.findByRole('checkbox', { name: 'Select all matching files' });
    await waitFor(() => expect(all).toBeEnabled());
    await user.click(all);
    expect(await screen.findByText('150 selected files')).toBeInTheDocument();
    await waitFor(() => expect(selectionRequests.some(({ selectedIds }) => selectedIds?.length === 150)).toBe(true));
    await waitFor(() => expect(all).toBeChecked());
    expect(fullSelectionRequests(selectionRequests)).toMatchObject([{ jobId: 'job-1' }]);

    await user.click(all);
    expect(screen.queryByRole('region', { name: 'Actions for selected files' })).not.toBeInTheDocument();
    expect(all).not.toBeChecked();
    expect(fullSelectionRequests(selectionRequests)).toHaveLength(1);
  });

  it('discards a late selection response when the search changes', async () => {
    const user = userEvent.setup();
    const { api, store } = renderApp('/', { files: library(5) });
    const select = api.selectLibraryFiles;
    let release!: () => void;
    const pending = new Promise<void>(resolve => { release = resolve; });
    let selectionSignal: AbortSignal | undefined;
    api.selectLibraryFiles = async (query, ids, signal) => {
      if (ids === undefined) {
        selectionSignal = signal;
        await pending;
      }
      return select(query, ids, signal);
    };
    await screen.findByText('5 files');
    await user.click(screen.getByRole('checkbox', { name: 'Select all matching files' }));
    await waitFor(() => expect(selectionSignal?.aborted).toBe(false));
    await user.type(screen.getByRole('searchbox', { name: 'Search the library' }), '0002');
    await waitFor(() => expect(selectionSignal?.aborted).toBe(true));
    await act(async () => { release(); });
    expect(store.read('console').selected).toEqual([]);
  });

  it('allows selecting and clearing all matches while the count for a single click is pending', async () => {
    const user = userEvent.setup();
    const { api, store, selectionRequests } = renderApp('/', { files: library(3) });
    const all = await screen.findByRole('checkbox', { name: 'Select all matching files' });
    await screen.findByText('3 files');
    const select = api.selectLibraryFiles;
    let release!: () => void;
    const pending = new Promise<void>(resolve => { release = resolve; });
    api.selectLibraryFiles = async (query, ids, signal) => {
      if (ids !== undefined) await pending;
      return select(query, ids, signal);
    };
    try {
      await user.click(screen.getByRole('checkbox', { name: 'Select track-0001.flac' }));
      expect(all).toBeEnabled();
      await user.click(all);
      await waitFor(() => expect(all).toBeChecked());
      expect(store.read('console').selected).toEqual(['file-1', 'file-2', 'file-3']);
      expect(fullSelectionRequests(selectionRequests)).toHaveLength(1);
      await user.click(all);
      expect(store.read('console').selected).toEqual([]);
      expect(fullSelectionRequests(selectionRequests)).toHaveLength(1);

      await user.click(all);
      await waitFor(() => expect(all).toBeChecked());
      await user.click(screen.getByRole('checkbox', { name: 'Select track-0002.flac' }));
      expect([...store.read('console').selected].sort()).toEqual(['file-1', 'file-3']);
      await user.click(all);
      await waitFor(() => expect([...store.read('console').selected].sort()).toEqual(['file-1', 'file-2', 'file-3']));
      expect(fullSelectionRequests(selectionRequests)).toHaveLength(3);
    } finally {
      release();
    }
  });

  it('keeps the selection when the filters hide files and says how many are hidden', async () => {
    const user = userEvent.setup();
    const { selectionRequests } = renderApp('/', {
      files: [makeFile(1, { path: 'Inbox/alpha.flac' }), makeFile(2, { path: 'Inbox/beta.flac' }), makeFile(3, { path: 'Inbox/gamma.flac' })],
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select alpha.flac' }));
    await user.click(screen.getByRole('checkbox', { name: 'Select beta.flac' }));
    await user.type(screen.getByRole('searchbox', { name: 'Search the library' }), 'gamma');

    expect(await screen.findByRole('button', { name: '2 hidden by filters' })).toBeInTheDocument();
    expect(screen.getByText('2 selected files')).toBeInTheDocument();
    expect(selectionRequests.at(-1)?.selectedIds).toEqual(['file-1', 'file-2']);

    await user.click(screen.getByRole('button', { name: '2 hidden by filters' }));
    expect(await screen.findByRole('button', { name: 'View alpha.flac' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'View gamma.flac' })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: '2 hidden by filters' })).not.toBeInTheDocument();
    expect(screen.queryByRole('searchbox', { name: 'Search the library' })).not.toBeInTheDocument();
    expect(within(screen.getByRole('region', { name: 'Actions for selected files' })).getByText('2 selected files')).toBeVisible();
    await user.click(screen.getByRole('button', { name: 'Back to results · gamma (1)' }));
    expect(await screen.findByRole('button', { name: 'View gamma.flac' })).toBeInTheDocument();
    expect(screen.getByRole('searchbox', { name: 'Search the library' })).toHaveValue('gamma');
    await user.click(await screen.findByRole('button', { name: '2 hidden by filters' }));
    const clear = screen.getByRole('checkbox', { name: 'Clear selection' });
    expect(clear).toBeChecked();
    await user.click(clear);
    expect(await screen.findByRole('button', { name: 'View gamma.flac' })).toBeInTheDocument();
    expect(screen.queryByRole('region', { name: 'Actions for selected files' })).not.toBeInTheDocument();
  });

  it('removes selected files that no longer exist', async () => {
    const user = userEvent.setup();
    const store = new ViewStore(null);
    store.update('console', { selected: ['file-1', 'file-gone'] });
    renderApp('/', { files: library(2) }, store);

    expect(await screen.findByText('1 no longer available')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Remove them' }));
    expect(await screen.findByText('1 selected file')).toBeInTheDocument();
    await waitFor(() => expect(screen.queryByText('1 no longer available')).not.toBeInTheDocument());
  });

  it('restores the folder, the search and the selection after a visit to a job', async () => {
    const user = userEvent.setup();
    const { store } = renderApp('/?dir=Inbox', {
      jobs: [makeJob({ kind: 'archive_music', updated: 1 })],
      files: library(3),
      items: { 'job-1': [makeItem(1, { status: 'updated', reason: null, missing: [] })] },
    });

    await user.type(await screen.findByRole('searchbox', { name: 'Search the library' }), 'track');
    await waitFor(() => expect(store.read('console').search).toBe('track'));
    await user.click(await screen.findByRole('checkbox', { name: 'Select track-0002.flac' }));
    const queue = await screen.findByRole('region', { name: 'Job queue' });
    await user.click(await within(queue).findByRole('link', { name: /Music archive/ }));
    expect(await screen.findByRole('heading', { level: 2, name: 'Music archive' })).toBeInTheDocument();

    await user.click(within(document.getElementById('main')!).getByRole('link', { name: 'Back to the library' }));
    expect(await screen.findByText('1 selected file')).toBeInTheDocument();
    expect(screen.getByRole('searchbox', { name: 'Search the library' })).toHaveValue('track');
    expect(screen.getByRole('checkbox', { name: 'Select track-0002.flac' })).toBeChecked();
  });

  it('keeps the selection of each job apart from the library', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', skipped: 2 })],
      files: library(2),
      items: { 'job-1': [makeItem(1), makeItem(2)] },
    });

    await user.click(await screen.findByRole('checkbox', { name: 'Select track-0001.flac' }));
    expect(await screen.findByText('1 selected file')).toBeInTheDocument();
    await user.click(within(document.getElementById('main')!).getByRole('link', { name: 'Back to the library' }));
    expect(await screen.findByRole('button', { name: 'View track-0002.flac' })).toBeInTheDocument();
    expect(screen.queryByText('1 selected file')).not.toBeInTheDocument();
  });

  it('does not let a file that was deleted or replaced be selected', async () => {
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', failed: 2 })],
      items: {
        'job-1': [
          makeJobFile(1, { current: makeFile(1, { availability: 'removed' }) }, { status: 'failed', reason: 'archive_failed', missing: [] }),
          makeJobFile(2, { current: makeFile(2, { availability: 'replaced' }) }, { status: 'failed', reason: 'archive_failed', missing: [] }),
        ],
      },
    });

    expect(await screen.findByRole('checkbox', { name: 'track-0001.flac is no longer available' })).toBeDisabled();
    expect(screen.getByRole('checkbox', { name: 'track-0002.flac is no longer available' })).toBeDisabled();
    expect(screen.getByText('Deleted')).toBeInTheDocument();
    expect(screen.getByText('Replaced')).toBeInTheDocument();
  });
});

describe('jobs started from the inspector', () => {
  beforeEach(() => window.localStorage.clear());

  it('renames in place under both independent rules and hides folder-only options', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/?dir=Inbox', { files: library(1) });

    await runMenu(user, 'Archive music');
    expect(within(inspector()).getByRole('heading', { level: 2, name: 'Archive music' })).toBeInTheDocument();
    expect(within(inspector()).getByText('Entire folder, including subfolders')).toBeInTheDocument();
    expect(within(inspector()).getByRole('textbox', { name: 'Source folder' })).toHaveValue('/Inbox');
    for (const label of ['By album', 'By track'] as const) {
      const rule = archiveGroup(label);
      await user.click(rule.getByRole('button', { name: label }));
      await user.click(rule.getByRole('button', { name: 'Edit paths' }));
      await user.selectOptions(rule.getByRole('combobox', { name: 'Folder layout' }), 'keep');
      await user.selectOptions(rule.getByRole('combobox', { name: 'Filename' }), '{title}');
      expect(rule.queryByRole('textbox', { name: 'Destination folder' })).not.toBeInTheDocument();
      expect(rule.queryByRole('button', { name: 'Album options' })).not.toBeInTheDocument();
      expect(rule.queryByRole('combobox', { name: 'Disc folders' })).not.toBeInTheDocument();
    }
    await user.click(screen.getByRole('button', { name: 'Start archiving' }));
    await waitFor(() => expect(created).toEqual([{
      kind: 'archive_music', directory: 'Inbox', remember_configuration: true, archive_music: {
        mode: 'scan',
        albums: { destination: null, filename_template: '{title}' },
        tracks: { destination: null, filename_template: '{title}', include_album_tracks: false },
        update_cue: true,
      },
    }]));
    await waitFor(() => expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument());
    const queue = await screen.findByRole('region', { name: 'Job queue' });
    expect(within(queue).getByRole('link', { name: /Music archive/ })).toBeInTheDocument();
    expect(screen.getByText('Music archive job started')).toBeInTheDocument();
  });

  it('blocks both disabled rules and reports an invalid custom filename before creating a job', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/');
    await runMenu(user, 'Archive music');
    const albums = archiveGroup('By album');
    const tracks = archiveGroup('By track');
    const start = screen.getByRole('button', { name: 'Start archiving' });
    await user.click(albums.getByRole('switch', { name: 'By album' }));
    await user.click(tracks.getByRole('switch', { name: 'By track' }));
    expect(screen.getByRole('alert')).toHaveTextContent('Turn on at least one rule');
    expect(start).toBeDisabled();
    await user.click(tracks.getByRole('switch', { name: 'By track' }));
    await user.click(tracks.getByRole('button', { name: 'By track' }));
    await user.click(tracks.getByRole('button', { name: 'Edit paths' }));
    await user.selectOptions(tracks.getByRole('combobox', { name: 'Filename' }), 'custom');
    const filename = tracks.getByRole('textbox', { name: 'File name template' });
    fireEvent.change(filename, { target: { value: '{no_such_field}' } });
    await waitFor(() => expect(start).toBeEnabled());
    await user.click(start);
    expect(await screen.findByRole('alert')).toHaveTextContent('Check the highlighted archive settings');
    expect(filename).toHaveAttribute('aria-invalid', 'true');
    expect(created).toEqual([]);
    expect(inspector()).toBeInTheDocument();
  });

  it('browses server directories to choose another source folder for an archive', async () => {
    const user = userEvent.setup();
    renderApp('/', { directories: { '': ['Albums', 'Inbox'], Inbox: ['Inbox/2026'] } });

    await runMenu(user, 'Archive music');
    await user.click(await screen.findByRole('button', { name: 'Browse…' }));
    const dialog = await screen.findByRole('dialog', { name: 'Choose a folder' });
    await user.click(await within(dialog).findByRole('button', { name: 'Open Inbox' }));
    expect(within(dialog).getByRole('textbox', { name: 'Filter folders' })).toHaveFocus();
    await user.click(await within(dialog).findByRole('button', { name: 'Use Inbox' }));

    expect(await screen.findByRole('textbox', { name: 'Source folder' })).toHaveValue('/Inbox');
  });

  it('keeps the panel open and shows why when the server refuses the job', async () => {
    const user = userEvent.setup();
    renderApp('/', { createFailure: new ApiError(400, 'invalid_selection', 'invalid_selection') });

    await runMenu(user, 'Tag files');
    await user.click(await screen.findByRole('button', { name: 'Start tagging' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('The job could not be started (The selection is not valid. Select files from a finished job and try again.).');
    expect(screen.getByRole('button', { name: 'Start tagging' })).toBeEnabled();
  });

  it('starts a folder tag job with the chosen match mode and overwrite setting', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/');

    await runMenu(user, 'Tag files');
    expect(await screen.findByRole('checkbox', { name: 'Overwrite existing tags' })).not.toBeChecked();
    await user.click(screen.getByRole('radio', { name: 'Relaxed' }));
    await user.click(screen.getByRole('checkbox', { name: 'Overwrite existing tags' }));
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() =>
      expect(created).toEqual([{ kind: 'tag', directory: '', remember_configuration: true, tagging: { ...defaultTaggingOptions(), match_mode: 'relaxed', overwrite: true } }]),
    );
  });

  it('keeps the new draft when the same folder action is opened again before acceptance', async ({ onTestFinished }) => {
    const user = userEvent.setup();
    const { api, created } = renderApp('/?dir=Inbox');
    const createJob = api.createJob;
    let release!: () => void;
    const pending = new Promise<void>(resolve => { release = resolve; });
    onTestFinished(release);
    vi.spyOn(api, 'createJob').mockImplementationOnce(async (request) => {
      const job = await createJob(request);
      await pending;
      return job;
    });

    await runMenu(user, 'Tag files');
    await user.click(await within(inspector()).findByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(created).toHaveLength(1));

    await runMenu(user, 'Tag files');
    await user.click(await within(inspector()).findByRole('checkbox', { name: 'Overwrite existing tags' }));
    release();

    expect(await screen.findByText('Tag files job started', { selector: '[aria-live="polite"]' })).toBeInTheDocument();
    expect(within(inspector()).getByRole('checkbox', { name: 'Overwrite existing tags' })).toBeChecked();
    expect(new URLSearchParams(window.location.search).get('dir')).toBe('Inbox');
    const queue = await screen.findByRole('region', { name: 'Job queue' });
    expect(await within(queue).findByRole('link', { name: /Tag files/ })).toBeInTheDocument();

    await user.click(within(inspector()).getByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument());
    expect(created[1]).toMatchObject({ kind: 'tag', directory: 'Inbox', tagging: { overwrite: true } });
  });

  it('shows the final tagging folder and keeps the options initialized from the opening folder', async () => {
    const user = userEvent.setup();
    const tagging = { ...defaultTaggingOptions(), overwrite: true };
    const { api, created, configurationRequests } = renderApp('/?dir=A', {
      directories: { '': ['A', 'B'] },
      jobConfigurations: [
        { directory: 'A', config: { kind: 'tag', tagging } },
        { directory: 'B', config: { kind: 'tag', tagging: defaultTaggingOptions() } },
      ],
    });
    await runMenu(user, 'Tag files');
    const panel = within(inspector());
    const folder = panel.getByRole('textbox', { name: 'Folder' });
    expect(folder).toHaveValue('/A');
    expect(await panel.findByRole('checkbox', { name: 'Overwrite existing tags' })).toBeChecked();
    await user.click(panel.getByRole('radio', { name: 'Relaxed' }));
    await user.click(panel.getByRole('button', { name: 'Browse…' }));
    const dialog = within(await screen.findByRole('dialog', { name: 'Choose a folder' }));
    await user.click(dialog.getByRole('button', { name: 'Music root' }));
    await user.click(await dialog.findByRole('button', { name: 'Open B' }));
    await user.click(await dialog.findByRole('button', { name: 'Use B' }));

    expect(folder).toHaveValue('/B');
    expect(panel.queryByText('Folder /A')).not.toBeInTheDocument();
    expect(panel.getByRole('checkbox', { name: 'Overwrite existing tags' })).toBeChecked();
    expect(panel.getByRole('radio', { name: 'Relaxed' })).toBeChecked();
    await user.click(panel.getByRole('button', { name: 'Start tagging' }));
    const submitted = { ...tagging, match_mode: 'relaxed' };
    await waitFor(() => expect(created).toEqual([{ kind: 'tag', directory: 'B', remember_configuration: true, tagging: submitted }]));
    expect(configurationRequests).toEqual([{ kind: 'tag', directory: 'A' }]);
    expect(await api.getJobConfiguration({ kind: 'tag', directory: 'A' })).toEqual({ source_directory: 'A', config: { kind: 'tag', tagging } });
    expect(await api.getJobConfiguration({ kind: 'tag', directory: 'B' })).toEqual({ source_directory: 'B', config: { kind: 'tag', tagging: submitted } });
  });

  it('keeps hidden selections out of a focused fill and honors a checked subset', async () => {
    const user = userEvent.setup();
    const { created, store } = renderApp('/', { files: [
      makeFile(1),
      makeFile(2, { media: { title: 'Second', has_cover: false } }),
      makeFile(3, { media: { title: 'Third', has_cover: false } }),
    ] });
    await user.click(await screen.findByRole('checkbox', { name: 'Select track-0001.flac' }));
    await user.click(screen.getByRole('button', { name: 'No album 2' }));
    await screen.findByText('1 hidden by filters');
    expect(screen.queryByRole('button', { name: /Fill Album/ })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Clear selection' }));
    await user.click(screen.getByRole('checkbox', { name: 'Select track-0003.flac' }));
    await user.click(await screen.findByRole('button', { name: 'Fill Album online · 1 file selected' }));
    const submit = within(inspector()).getByRole('button', { name: 'Fill Album online' });
    await waitFor(() => expect(submit).toBeEnabled());
    await user.click(submit);
    await waitFor(() => expect(created).toMatchObject([{
      selection: { mode: 'files', ids: ['file-3'], max_revision: 1 }, tagging: { fields: ['album'], overwrite: false },
    }]));
    expect(store.read('console').selected).toEqual(['file-3']);
  });

  it.each(['removed', 'replaced'])('asks for another look if a visible match is %s while capturing IDs', async (change) => {
    const user = userEvent.setup();
    const files = library(2);
    const { api, created } = renderApp('/', { files });
    await user.click(await screen.findByRole('button', { name: 'No lyrics 2' }));
    const capture = api.selectLibraryFiles;
    api.selectLibraryFiles = (query, selected, signal) => {
      if (change === 'removed') files.pop();
      else files[1] = makeFile(3);
      return capture(query, selected, signal);
    };
    const fill = await screen.findByRole('button', { name: 'Fill Lyrics online' });
    await waitFor(() => expect(fill).toBeEnabled());
    await user.click(fill);
    expect(await screen.findByText(appI18n.t('tagging.matchesChanged'))).toBeVisible();
    expect(await screen.findByRole('button', { name: `No lyrics ${files.length}` })).toHaveAttribute('aria-pressed', 'true');
    if (change === 'replaced') expect(await screen.findByRole('button', { name: 'View track-0003.flac' })).toBeVisible();
    expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument();
    expect(created).toHaveLength(0);
  });

  it('tags the selected files by ID, keeps them selected and links to the new job', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { files: library(3), refinement: { catalogs: ['musicbrainz', 'netease'] }, jobConfigurations: [{ directory: 'Inbox', config: { kind: 'tag', tagging: { ...defaultTaggingOptions(), catalogs: ['netease', 'musicbrainz'] } } }] });

    await user.click(await screen.findByRole('checkbox', { name: 'Select track-0001.flac' }));
    await user.click(screen.getByRole('checkbox', { name: 'Select track-0003.flac' }));
    await pillAction(user, 'Tag from sources');
    expect((await within(inspector()).findAllByText('2 selected files')).length).toBeGreaterThan(0);
    await user.click(screen.getByRole('checkbox', { name: 'Select all fields' }));
    await user.click(screen.getByRole('checkbox', { name: 'Lyrics' }));
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() =>
      expect(created).toEqual([
        {
          kind: 'tag',
          directory: '',
          tagging: { ...defaultTaggingOptions(), catalogs: ['netease', 'musicbrainz'], fields: ['lyrics'] },
          remember_configuration: true,
          selection: { mode: 'files', ids: ['file-1', 'file-3'] },
        },
      ]),
    );
    expect(await screen.findByText('2 selected files')).toBeInTheDocument();
    const bar = await screen.findByRole('region', { name: 'Actions for selected files' });
    expect(await within(bar).findByText(/Tag files job started/)).toBeInTheDocument();
    await user.click(within(bar).getByRole('button', { name: 'View' }));
    expect(await within(inspector()).findByRole('heading', { level: 2, name: 'Job details' })).toBeInTheDocument();
  });

  it('says how many selected files the job leaves out because they are gone', async () => {
    const user = userEvent.setup();
    const store = new ViewStore(null);
    store.update('console', { selected: ['file-1', 'file-gone'] });
    const { created } = renderApp('/', { files: library(2) }, store);

    await screen.findByText('1 no longer available');
    await pillAction(user, 'Tag from sources');
    expect((await within(inspector()).findAllByText('1 selected file')).length).toBeGreaterThan(0);
    expect(within(inspector()).getByText('1 file is no longer available and will be skipped.')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));
    await waitFor(() => expect(created[0]).toMatchObject({ selection: { mode: 'files', ids: ['file-1'] } }));
  });

  it('tags every file a finished job could not complete through a server-side reference to that job', async () => {
    const user = userEvent.setup();
    const count = 120;
    const missing = Array.from({ length: count }, (_, index) => makeItem(index));
    const { api, created, itemRequests } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', directory: 'Inbox', skipped: count, missing_tags: count })],
      items: { 'job-1': missing },
    });

    await user.click(await screen.findByRole('button', { name: `Tag all ${count} files missing tags` }));
    expect(await within(inspector()).findByText(`Tag the ${count} files missing tags in /Inbox.`)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() =>
      expect(created).toEqual([
        { kind: 'tag', directory: '', remember_configuration: true, tagging: defaultTaggingOptions(), selection: { mode: 'missing_tags', job_id: 'job-1' } },
      ]),
    );
    expect(itemRequests.every((request) => request.offset < count)).toBe(true);
    await expect(api.getJobConfiguration({ kind: 'tag', directory: 'Inbox' })).resolves.toEqual({
      source_directory: 'Inbox', config: { kind: 'tag', tagging: defaultTaggingOptions() },
    });
  });

  it('offers the missing-tags shortcut only after the job has finished', async () => {
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', state: 'running', skipped: 2, missing_tags: 2 })],
      items: { 'job-1': [makeItem(1), makeItem(2)] },
    });

    await screen.findByRole('button', { name: 'View track-0001.flac' });
    expect(screen.queryByRole('button', { name: /files missing tags/ })).not.toBeInTheDocument();
  });

  it('archives into the music root and keeps root distinct from the original folder', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/?dir=Inbox');

    await runMenu(user, 'Archive music');
    const tracks = archiveGroup('By track');
    await user.click(tracks.getByRole('button', { name: 'By track' }));
    await user.click(tracks.getByRole('button', { name: 'Edit paths' }));
    expect(tracks.getByRole('textbox', { name: 'Destination folder' })).toHaveValue('Music root');
    await user.click(screen.getByRole('button', { name: 'Start archiving' }));
    await waitFor(() => expect(created).toMatchObject([{
      kind: 'archive_music', directory: 'Inbox', archive_music: {
        albums: { destination: '', merge_albums: true },
        tracks: { destination: '', directory_template: '{artist}', filename_template: null, include_album_tracks: false },
      },
    }]));
  });

  it('uses exact archive directory configurations before the latest successful save', async () => {
    const user = userEvent.setup();
    const configured = (directory: string, template: string) => ({
      directory,
      config: {
        kind: 'archive_music' as const,
        archive_music: { mode: 'scan' as const, albums: null, tracks: {
          destination: '', directory_template: template, custom_directory: true, filename_template: '{title}',
        } },
      },
    });
    const a = configured('A', 'A tracks/{artist}');
    const ab = configured('AB', 'AB tracks/{artist}');
    const { api, created, configurationRequests } = renderApp('/?dir=A', {
      directories: { '': ['A', 'AB', 'New'] },
      jobConfigurations: [a, ab],
    });
    await runMenu(user, 'Archive music');
    const tracks = archiveGroup('By track');
    await user.click(tracks.getByRole('button', { name: 'By track' }));
    await user.click(tracks.getByRole('button', { name: 'Edit paths' }));
    const template = tracks.getByRole('textbox', { name: 'Folder template' });
    expect(template).toHaveValue('A tracks/{artist}');
    await user.click(await screen.findByRole('button', { name: 'Browse…' }));
    const dialog = within(await screen.findByRole('dialog', { name: 'Choose a folder' }));
    await user.click(dialog.getByRole('button', { name: 'Music root' }));
    await user.click(await dialog.findByRole('button', { name: 'Open AB' }));
    await user.click(await dialog.findByRole('button', { name: 'Use AB' }));
    expect(template).toHaveValue('A tracks/{artist}');
    expect(configurationRequests).toEqual([{ kind: 'archive_music', directory: 'A' }]);

    fireEvent.change(template, { target: { value: 'Revised/{artist}' } });
    await user.click(screen.getByRole('button', { name: 'Start archiving' }));
    await waitFor(() => expect(created[0]).toMatchObject({
      directory: 'AB', remember_configuration: true,
      archive_music: { tracks: { directory_template: 'Revised/{artist}', filename_template: '{title}' } },
    }));
    const read = (directory: string) => api.getJobConfiguration({ kind: 'archive_music', directory });
    expect(await read('A')).toEqual({ source_directory: 'A', config: a.config });
    expect(await read('AB')).toMatchObject({ config: configured('AB', 'Revised/{artist}').config });
    expect(await read('New')).toEqual(await read('AB'));
  });

  it('uses defaults when the archive configuration cannot be read', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobConfigurationFailure: new Error('Unavailable') });
    await runMenu(user, 'Archive music');
    const start = screen.getByRole('button', { name: 'Start archiving' });
    await waitFor(() => expect(start).toBeEnabled());
    await user.click(start);
    await waitFor(() => expect(created[0]).toMatchObject({
      remember_configuration: true,
      archive_music: { tracks: { directory_template: '{artist}', filename_template: null } },
    }));
  });

  it('starts a new archive from history with only the chosen IDs and current preferences', async () => {
    const user = userEvent.setup();
    const original = makeJob({
      kind: 'archive_music', directory: 'Old Inbox', updated: 2,
      archive_music: {
        mode: 'scan',
        albums: null,
        tracks: { destination: 'Historical Shelf', output: 'move', filename_template: 'Old - {title}', custom_filename: true },
        update_cue: false,
      },
    });
    const files = [makeFile(1, { path: 'Archive/Artist B/c.flac' }), makeFile(2, { path: 'Inbox/d.flac' })];
    const { created } = renderApp('/jobs/job-1', {
      jobs: [original], files,
      items: { 'job-1': files.map((current, index) => makeJobFile(index + 1, { current }, { status: 'updated', reason: null })) },
      jobConfigurations: [{ directory: 'Archive/Artist B', config: {
        kind: 'archive_music',
        archive_music: { mode: 'scan', albums: { destination: '' }, tracks: {
          destination: '', filename_template: 'Current - {title}', custom_filename: true,
        }, update_cue: true },
      } }],
    });
    await user.click(await screen.findByRole('button', { name: 'Details' }));
    const historicalTracks = within(inspector()).getByText('By track', { selector: 'dt' }).nextElementSibling;
    expect(historicalTracks).toHaveTextContent('Destination · /Historical Shelf');
    expect(within(inspector()).getByText('Filename · Old - {title}')).toBeInTheDocument();
    await user.click(within(inspector()).getByRole('button', { name: 'Close panel' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Select c.flac' }));
    await pillAction(user, 'Archive music');
    expect(within(inspector()).getByText('Selected files only')).toBeInTheDocument();
    expect(archiveGroup('By album').getByRole('switch', { name: 'By album' })).toBeChecked();
    const tracks = archiveGroup('By track');
    await user.click(tracks.getByRole('button', { name: 'By track' }));
    await user.click(tracks.getByRole('button', { name: 'Edit paths' }));
    expect(tracks.getByRole('textbox', { name: 'Destination folder' })).toHaveValue('Music root');
    expect(tracks.getByRole('combobox', { name: 'Filename' })).toHaveValue('custom');
    expect(tracks.getByRole('textbox', { name: 'File name template' })).toHaveValue('Current - {title}');
    await user.click(screen.getByRole('button', { name: 'Start archiving' }));
    await waitFor(() => expect(created).toMatchObject([{
      kind: 'archive_music', directory: '',
      archive_music: { update_cue: true, tracks: { destination: '', filename_template: 'Current - {title}' } },
      selection: { mode: 'files', ids: ['file-1'] },
    }]));
    expect(screen.getByRole('checkbox', { name: 'Select c.flac' })).toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Select d.flac' })).not.toBeChecked();
  });

  it('starts a duplicate scan of a folder without weak matches unless asked', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/?dir=Music');

    await runMenu(user, 'Find duplicates');
    await user.click(await screen.findByRole('button', { name: 'Start duplicate scan' }));
    await waitFor(() => expect(created).toEqual([{ kind: 'find_duplicates', directory: 'Music', remember_configuration: true, duplicates: { include_weak: false } }]));
  });
});

describe('queue, resume and history', () => {
  beforeEach(() => window.localStorage.clear());

  it('keeps a waiting run subscribed and refreshes its stages when the stream reconnects', async () => {
    let stream: JobEventSource | undefined;
    class JobEventSource extends EventTarget {
      close = vi.fn();
      constructor(readonly url: string) {
        super();
        stream = this;
      }
    }
    vi.stubGlobal('EventSource', JobEventSource);
    try {
      const job = makeJob({
        state: 'waiting',
        stages: [{ phase: 'executing', state: 'waiting', completed: 0, total: 10, elapsed_ms: 2_000, units_per_second: null }],
        retry: { attempt: 2, max_attempts: 3, reason: 'network', next_at: 50_000 },
      });
      const { api, unmount } = renderApp('/jobs/job-1', { jobs: [job] });
      const main = within(screen.getByRole('main'));
      const progress = await main.findByRole('progressbar', { name: appI18n.t('runProgress.phase.executing') });
      expect(progress).toHaveAttribute('aria-valuenow', '0');
      expect(stream?.url).toBe('/api/jobs/job-1/events');
      expect(main.getByText(appI18n.t('runRetry.attempt', { attempt: 2, max: 3 }), { exact: false })).toBeVisible();
      const waiting = makeJob({
        ...job, retry: null, wait: { reason: 'unavailable', detail: 'Storage is full', next_at: 60_000 },
      });
      act(() => stream!.dispatchEvent(new MessageEvent('job', { data: JSON.stringify(waiting) })));
      expect(await main.findByText('Storage is full', { exact: false })).toBeVisible();
      const running = makeJob({
        ...job, state: 'running', retry: null, revision: job.revision + 1,
        stages: [{ phase: 'executing', state: 'active', completed: 2, total: 10, elapsed_ms: 3_000, units_per_second: 1 }],
      });
      const detail = vi.spyOn(api, 'getJob').mockResolvedValue(running);
      const queue = vi.spyOn(api, 'getQueue').mockResolvedValue([makeQueueNode(running)]);
      act(() => {
        stream!.dispatchEvent(new Event('open'));
        stream!.dispatchEvent(new Event('open'));
      });
      await waitFor(() => expect(progress).toHaveAttribute('aria-valuenow', '2'));
      expect(main.getByRole('progressbar')).toBe(progress);
      expect(detail).toHaveBeenCalled();
      expect(queue).toHaveBeenCalled();

      const older = makeJob({ ...job, state: 'finished', result: 'failed' });
      act(() => stream!.dispatchEvent(new MessageEvent('job', { data: JSON.stringify(older) })));
      expect(main.getByRole('progressbar')).toBe(progress);
      const subscribed = stream;
      unmount();
      expect(subscribed!.close).toHaveBeenCalledOnce();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('lists active jobs before finished ones and cancels from the queue row', async () => {
    const user = userEvent.setup();
    const { cancelled, api } = renderApp('/', {
      jobs: [
        makeJob({ id: 'job-old', kind: 'archive_music', created_at: 1_000, updated: 3 }),
        makeJob({ id: 'job-run', kind: 'tag', state: 'running', created_at: 500 }),
      ],
      files: library(1),
    });
    const preview = vi.spyOn(api, 'getCancelPreview');
    const cancel = vi.spyOn(api, 'cancelJob');

    const queue = await screen.findByRole('region', { name: 'Job queue' });
    const links = await within(queue).findAllByRole('link');
    expect(links.map((link) => link.getAttribute('href'))).toEqual(['/jobs/job-run', '/jobs/job-old']);
    await user.click(within(queue).getByRole('button', { name: 'Cancel Tag files' }));
    expect(await within(queue).findByText('Cancelled')).toBeInTheDocument();
    expect(within(queue).queryByText('Cancelling…')).not.toBeInTheDocument();
    expect(cancelled).toEqual(['job-run']);
    expect(preview).toHaveBeenCalledExactlyOnceWith('job-run', 'run');
    expect(cancel).toHaveBeenCalledExactlyOnceWith('job-run', {
      scope: 'run',
      confirmation: { scope: 'run', step_id: 'job-run', recovery: 'resume' },
    });
  });

  it('expands all direct blockers, follows upstream waits and removes cancelled dependencies', async () => {
    const user = userEvent.setup();
    const libraryScan = makeJob({ id: 'library', kind: 'scan', directory: 'Music & Audio', state: 'queued' });
    const first = makeJob({ id: 'tags', kind: 'tag', directory: 'Inbox', state: 'running' });
    const middle = makeJob({ id: 'archive', kind: 'archive_music', directory: 'Inbox', state: 'queued' });
    const extra = makeJob({ id: 'organize', kind: 'archive_music', directory: 'Music & Audio', state: 'running' });
    const independent = makeJob({ id: 'podcasts', kind: 'tag', directory: 'Podcasts', state: 'running' });

    const { cancelled } = renderApp('/jobs/library', {
      jobs: [libraryScan, independent, extra, middle, first],
      queue: (jobs) => {
        const has = (id: string) => jobs.some((job) => job.id === id && job.state !== 'cancelled');
        return [
          makeQueueNode(first, {
            provider_waiting: [{ provider: 'netease', count: 3, paths: ['Inbox/a.wav'], resume_at: Date.now() + 480_000 }],
            file_waiting: 2,
            work_waiting: [{ reason: 'write_grace', count: 1, paths: [{ path: 'Inbox/b.wav', missing_fields: [] }] }],
          }),
          ...(has(middle.id) ? [makeQueueNode(middle, { blockers: [{ id: 'tags', path: 'Inbox', blocking_path: '' }] })] : []),
          ...(has(extra.id) ? [makeQueueNode(extra)] : []),
          makeQueueNode(libraryScan, {
            state: has(middle.id) || has(extra.id) ? 'queued' : 'running',
            blockers: [middle.id, extra.id].filter(has).map((id) => ({ id, path: 'Music & Audio', blocking_path: 'Music & Audio' })),
          }),
          makeQueueNode(independent),
        ];
      },
    });

    const main = within(screen.getByRole('main'));
    const sidebar = within(screen.getByRole('region', { name: 'Job queue' }));
    const direct = await sidebar.findByText('Waiting for 2 other jobs');
    const queueRow = within(direct.closest('li')!);
    const expand = queueRow.getByRole('button', { name: 'Wait chain' });
    expect(expand).toHaveAttribute('aria-expanded', 'false');
    await user.click(expand);
    expect(expand).toHaveAttribute('aria-expanded', 'true');
    expect(queueRow.getByRole('link', { name: /Music archive #archive/i })).toHaveAttribute('href', '/jobs/archive');
    expect(queueRow.getByRole('link', { name: /Music archive #organize/i })).toHaveAttribute('href', '/jobs/organize');

    expect(await main.findByText(/NetEase Cloud Music is rate limited.*waiting files \(3\)/i)).toBeInTheDocument();
    expect(main.getByRole('link', { name: /Music archive #archive/i })).toBeInTheDocument();
    expect(main.getByRole('link', { name: /Tag files #tags/i })).toBeInTheDocument();
    expect(main.getByText('Waiting for files to become available (2)')).toBeInTheDocument();
    expect(main.getByText('Waiting for the write grace period (1)')).toBeInTheDocument();
    expect(main.getByRole('link', { name: 'Music root' })).toHaveAttribute('href', '/?dir=');
    expect(main.getAllByRole('link', { name: '/Music & Audio' })[0]).toHaveAttribute('href', '/?dir=Music%20%26%20Audio');
    expect(sidebar.getByRole('link', { name: /Tag files.*Podcasts/ })).toBeInTheDocument();

    await user.click(within(sidebar.getByRole('link', { name: /Music archive.*Inbox/ }).closest('li')!).getByRole('button', { name: 'Cancel Music archive' }));
    expect(await main.findByText('Waiting for 1 other job')).toBeInTheDocument();
    expect(main.queryByText(/NetEase Cloud Music is rate limited/i)).not.toBeInTheDocument();
    expect(main.queryByRole('link', { name: /Music archive #archive/ })).not.toBeInTheDocument();
    await user.click(sidebar.getByRole('button', { name: 'Cancel Music archive' }));
    await waitFor(() => expect(main.queryByText(/Waiting for \d other job/)).not.toBeInTheDocument());
    const scanRow = sidebar.getByRole('link', { name: /Library scan/ }).closest('li');
    expect(scanRow).toHaveTextContent('Running');
    expect(main.queryByRole('region', { name: 'Wait chain' })).not.toBeInTheDocument();
    expect(cancelled).toEqual(['archive', 'organize']);
  });

  it('shows unresolved cleanup evidence separately from the wait chain', async () => {
    const parent = makeJob({ id: 'old-scan', kind: 'cleanup_scan', state: 'finished', result: 'failed' });
    const scan = makeJob({ id: 'new-scan', kind: 'cleanup_scan', state: 'running' });
    const operation = makeQueueNode(parent, {
      id: 'old-cleanup', cleanup_operation: true, reminders: { needs_review: 1, related_incomplete: 0 },
    });
    renderApp('/jobs/new-scan', {
      jobs: [scan, parent],
      queue: [
        operation,
        makeQueueNode(scan, { recovery_conflicts: [{ id: operation.id, path: '', blocking_path: 'Album' }] }),
      ],
    });
    const main = within(screen.getByRole('main'));
    expect(await main.findByRole('link', { name: /Manual cleanup.*Needs review/ })).toHaveAttribute('href', '/jobs/old-scan');
    expect(main.getByText('/Album')).toBeVisible();
    expect(main.queryByText(/Waiting for other jobs/)).not.toBeInTheDocument();
    expect(main.queryByRole('button', { name: 'Settle cleanup checkpoint' })).not.toBeInTheDocument();
  });

  it('opens the recorded paths behind a running cleanup scan’s review reminder', async () => {
    const user = userEvent.setup();
    const scan = makeJob({
      id: 'cleanup-scan', kind: 'cleanup_scan', state: 'running',
      reminders: { needs_review: 1, related_incomplete: 0 },
    });
    const blocked = makeJobFile(1, { current: null, file_id: null }, {
      path: 'Album/CD1', actual_path: 'Album/CD1', status: 'failed', reason: 'recovery_unavailable',
    });
    const message = 'Unresolved file changes at "Album/CD1" from task old-cleanup';
    renderApp('/jobs/cleanup-scan', {
      jobs: [scan],
      queue: [makeQueueNode(scan)],
      items: { [scan.id]: [blocked, makeJobFile(2)] },
      fileDetails: { [`${scan.id}/${blocked.id}`]: { file_errors: [{ stage: 'verify', message }], sources: [] } },
    });

    const main = within(screen.getByRole('main'));
    const reminder = await main.findByRole('button', { name: appI18n.t('jobReminders.needsReview', { count: 1 }) });
    reminder.focus();
    await user.keyboard('{Enter}');
    const dialog = within(await screen.findByRole('dialog', { name: appI18n.t('outcome.needsReview') }));
    expect(await dialog.findByText('/Album/CD1')).toBeVisible();
    expect(dialog.getByText(message).closest('details')).not.toHaveAttribute('open');
    await user.click(dialog.getByText(appI18n.t('cleanup.recoveryGuide.technical')));
    expect(dialog.getByText(message)).toBeVisible();
    expect(dialog.queryByText(/track-0002/)).not.toBeInTheDocument();
    await user.keyboard('{Escape}');
    await waitFor(() => expect(reminder).toHaveFocus());
  });

  it('opens the exact workflow step from a cleanup protection report', async () => {
    const user = userEvent.setup();
    const scan = makeJob({
      id: 'cleanup-scan', kind: 'cleanup_scan', state: 'finished',
      reminders: { needs_review: 1, related_incomplete: 0 },
    });
    const run = makeJob({ id: 'source-run', kind: 'workflow', state: 'finished' });
    const archive = makeJob({ id: 'archive-step', kind: 'archive_music', state: 'finished' });
    const tag = makeJob({ id: 'tag-step', kind: 'tag', state: 'finished' });
    const file = makeJobFile(1, {}, { path: 'Album/CD1', reason: 'recovery_unavailable', status: 'failed' });
    const { api } = renderApp('/jobs/cleanup-scan', {
      jobs: [scan, run],
      items: { [scan.id]: [file] },
      fileDetails: { [`${scan.id}/${file.id}`]: { file_errors: [], sources: [], recovery_sources: [archive.id] } },
      workflows: { [run.id]: { involved_files: 0, steps: [
        { ordinal: 1, key: 'archive', job: archive, attempts: [], cancelled_with_run: false },
        { ordinal: 2, key: 'tag', job: tag, attempts: [], cancelled_with_run: false },
      ] } },
    });
    vi.spyOn(api, 'getCleanupRecoverySource').mockResolvedValue({
      kind: 'task', job_id: archive.id, state: 'unavailable', workflow_step: { run_id: run.id, ordinal: 1 },
    });

    await user.click(await screen.findByRole('button', { name: appI18n.t('jobReminders.needsReview', { count: 1 }) }));
    const dialog = within(await screen.findByRole('dialog'));
    const link = await dialog.findByRole('link', { name: appI18n.t('cleanup.recoveryGuide.relatedTask') });
    expect(link).toHaveAttribute('href', '/jobs/source-run?step=1');
    await user.click(link);
    const navigation = await screen.findByRole('navigation', { name: appI18n.t('workflow.steps') });
    expect(navigation.querySelector('[aria-current="step"]')).toHaveAttribute('href', '/jobs/source-run?step=1');
  });

  it('renders scheduled runs as separate history rows at their server positions', async () => {
    const common = { kind: 'scan' as const, directory: 'Inbox', trigger: 'automatic' as const, state: 'queued' as const };
    const first = makeJob({ ...common, id: 'first', created_at: 3000 });
    const manual = makeJob({ id: 'manual', kind: 'archive_music', directory: 'Inbox', state: 'queued', created_at: 2000 });
    const later = makeJob({ ...common, id: 'later', created_at: 1000 });
    renderApp('/jobs', {
      jobs: [later, manual, first],
      queue: [makeQueueNode(first), makeQueueNode(manual), makeQueueNode(later)],
    });
    const active = within(await screen.findByRole('table', { name: 'Active' }));
    expect(active.getAllByRole('link').map((link) => link.getAttribute('href'))).toEqual(['/jobs/first', '/jobs/manual', '/jobs/later']);
  });

  it('shows a queued duplicate deletion in its parent scan and cancels by queue ID', async () => {
    const user = userEvent.setup();
    const scan = makeJob({ id: 'scan-parent', kind: 'find_duplicates' });
    const blocker = makeJob({ id: 'holder', kind: 'tag', state: 'running' });
    const deletion = makeQueueNode(scan, {
      id: 'deletion-99', deletion: true, state: 'queued', blockers: [{ id: 'holder', path: 'Inbox/song.lrc', blocking_path: 'Inbox' }],
    });
    const cancelQueuedDeletion = vi.fn((id: string) => {
      expect(id).toBe(deletion.id);
      nodes = nodes.filter((node) => node.id !== id);
    });
    let nodes: QueueNode[] = [makeQueueNode(blocker), deletion];
    const { cancelled } = renderApp('/jobs/scan-parent', {
      jobs: [scan, blocker], queue: () => nodes, cancelQueuedDeletion,
    });
    const sidebar = within(screen.getByRole('region', { name: 'Job queue' }));
    const main = within(screen.getByRole('main'));
    expect(await sidebar.findByRole('link', { name: /^Delete duplicate files/ })).toHaveAttribute('href', '/jobs/scan-parent');
    expect(await main.findByText('Delete duplicate files', { exact: true })).toBeInTheDocument();
    expect(main.getByText('Queued', { exact: true })).toBeInTheDocument();
    expect(main.getByRole('link', { name: /Tag files #holder/ })).toHaveAttribute('href', '/jobs/holder');
    expect(main.getByText('/Inbox/song.lrc')).toBeInTheDocument();
    expect(main.queryByRole('link', { name: '/Inbox/song.lrc' })).not.toBeInTheDocument();
    await user.click(sidebar.getByRole('button', { name: 'Cancel Delete duplicate files' }));
    await waitFor(() => expect(main.queryByText('Delete duplicate files', { exact: true })).not.toBeInTheDocument());
    expect(cancelQueuedDeletion).toHaveBeenCalledExactlyOnceWith('deletion-99');
    expect(cancelled).toEqual([]);
  });

  it('filters busy timeouts as skipped and starts a new action on the matching stable IDs', async () => {
    const user = userEvent.setup();
    const store = new ViewStore(null);
    store.update(jobView('job-1'), { search: 'Only another file', conditions: [{ field: 'artist', value: 'Someone else' }] });
    const { selectionRequests, created } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', skipped: 2 })],
      items: { 'job-1': [
        makeJobFile(1, {}, { reason: 'file_busy_timeout', missing: [] }),
        makeJobFile(2, {}, { reason: 'destination_exists', missing: [] }),
      ] },
    }, store);
    await user.click(await screen.findByRole('button', { name: 'Show files skipped while busy (1)' }));
    const reason = screen.getByRole('combobox', { name: 'Filter by reason' });
    expect(reason).toHaveValue('file_busy_timeout');
    expect(reason).toHaveFocus();
    expect(await screen.findByRole('button', { name: 'View track-0001.flac' })).toBeInTheDocument();
    const matches = await screen.findByRole('checkbox', { name: 'Select all matching files' });
    await waitFor(() => expect(matches).toBeEnabled());
    await user.click(matches);
    expect(selectionRequests).toContainEqual(expect.objectContaining({
      jobId: 'job-1', query: expect.objectContaining({ reason: 'file_busy_timeout', outcomes: ['skipped'] }), selectedIds: undefined,
    }));
    await pillAction(user, 'Archive music');
    await user.click(await screen.findByRole('button', { name: 'Start archiving' }));
    await waitFor(() => expect(created).toEqual([expect.objectContaining({ kind: 'archive_music', selection: { mode: 'files', ids: ['file-1'] } })]));
  });

  it('quick scans a timed-out result without a file ID and opens the identified file', async () => {
    const user = userEvent.setup();
    const path = 'Inbox/new.wav';
    const found = makeFile(3, { path });
    const scan = vi.fn(async () => ({ change: 'discovered' as const, file: found }));
    const { created } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'scan', directory: 'Inbox', skipped: 1 })],
      items: { 'job-1': [makeJobFile(1, { current: null, file_id: null }, { path, actual_path: path, reason: 'file_busy_timeout', missing: [] })] },
      scans: { [path]: scan },
    });
    await user.click(await screen.findByRole('button', { name: 'Show files skipped while busy (1)' }));
    await user.click(await screen.findByRole('button', { name: 'Show what the job recorded for new.wav' }));
    await user.click(await within(inspector()).findByRole('button', { name: 'Scan file' }));
    expect(scan).toHaveBeenCalledOnce();
    await user.click(await within(inspector()).findByRole('button', { name: 'Open current file' }));
    expect(window.location.search).toBe('?dir=Inbox&file=file-3');
    expect(created).toEqual([]);
  });

  it('uses the server’s resume order even when all jobs have the same creation time', async () => {
    const user = userEvent.setup();
    const tied = { kind: 'tag' as const, state: 'queued' as const, created_at: 1_000 };
    const a = makeJob({ ...tied, id: 'a' });
    const b = makeJob({ ...tied, id: 'b' });
    const resumedJob = makeJob({ ...tied, id: 'resume', state: 'finished', result: 'failed', reason: 'recovery_unavailable', can_resume: true, recovery: 'resume' });
    renderApp('/jobs', {
      jobs: [resumedJob, a, b],
      queue: (jobs) => [b, a, ...jobs.filter((job) => job.id === resumedJob.id && job.state === 'queued')].map((job) => makeQueueNode(job)),
    });
    await user.click(await screen.findByRole('button', { name: 'Continue unfinished files in the original job' }));
    const active = within(await screen.findByRole('table', { name: 'Active' }));
    await waitFor(() => expect(active.getAllByRole('link').map((link) => link.getAttribute('href'))).toEqual(['/jobs/b', '/jobs/a', '/jobs/resume']));
    const sidebar = within(screen.getByRole('region', { name: 'Job queue' }));
    expect(sidebar.getAllByRole('link').map((link) => link.getAttribute('href'))).toEqual(['/jobs/b', '/jobs/a', '/jobs/resume']);
  });

  it('offers to resume a cancelled job that can continue and shows the queued job afterwards', async () => {
    const user = userEvent.setup();
    const { resumed } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', state: 'cancelled', can_resume: true, recovery: 'resume', updated: 2 })],
      items: { 'job-1': [makeItem(1, { status: 'updated', reason: null, missing: [] })] },
    });

    expect(await screen.findByText('Cancelled. Results so far are kept.')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Continue unfinished files in the original job' }));
    await waitFor(() => expect(resumed).toEqual(['job-1']));
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Continue unfinished files in the original job' })).not.toBeInTheDocument());
    const queue = within(screen.getByRole('region', { name: 'Job queue' }));
    expect((await queue.findByRole('link', { name: /Tag files/ })).closest('li')).toHaveTextContent('Queued');
  });

  it('explains that a cancelled scan cannot resume and offers to scan again', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/jobs/job-1', { jobs: [makeJob({ kind: 'scan', state: 'cancelled', can_resume: false, recovery: 'unavailable', directory: 'Inbox' })], items: { 'job-1': [] } });

    expect(await screen.findByText(/This job can't be resumed\./)).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Continue unfinished files in the original job' })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Scan /Inbox again' }));
    expect(await within(inspector()).findByRole('textbox', { name: 'Folder' })).toHaveValue('/Inbox');
    await user.click(screen.getByRole('button', { name: 'Start scan' }));
    await waitFor(() => expect(created).toEqual([{ kind: 'scan', directory: 'Inbox', remember_configuration: true }]));
  });

  it('offers to continue a job after it exhausts its retry budget', async () => {
    const user = userEvent.setup();
    const { resumed } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', state: 'finished', result: 'failed', reason: 'retry_exhausted', can_resume: true, recovery: 'resume' })],
    });
    expect(await screen.findByText('The retry limit was reached.')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Continue unfinished files in the original job' }));
    await waitFor(() => expect(resumed).toEqual(['job-1']));
  });

  it('restarts an eligible cancelled scan using its original run', async () => {
    const user = userEvent.setup();
    const { created, resumed } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'scan', state: 'cancelled', can_resume: true, recovery: 'restart', directory: 'Inbox' })],
    });
    const restart = await screen.findByRole('button', { name: appI18n.t('workflow.restartScan') });
    expect(restart).toHaveAccessibleDescription(appI18n.t('workflow.restartScanHint'));
    await user.click(restart);
    await waitFor(() => expect(resumed).toEqual(['job-1']));
    expect(created).toEqual([]);
  });

  it('keeps the service-restart notice and the resume button for an interrupted job', async () => {
    const user = userEvent.setup();
    const { resumed } = renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', state: 'finished', result: 'failed', reason: 'recovery_unavailable', can_resume: true, recovery: 'resume' })],
      items: { 'job-1': [] },
    });

    expect(await screen.findByText('The service restarted during this job. Results so far are kept.')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Continue unfinished files in the original job' }));
    await waitFor(() => expect(resumed).toEqual(['job-1']));
  });

  it('shows why a resume failed and keeps the button', async () => {
    const user = userEvent.setup();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'tag', state: 'cancelled', can_resume: true, recovery: 'resume' })],
      items: { 'job-1': [] },
      resumeFailure: new ApiError(500, 'internal', 'internal'),
    });

    await user.click(await screen.findByRole('button', { name: 'Continue unfinished files in the original job' }));
    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Continue unfinished files in the original job' })).toBeInTheDocument();
  });

  it('pins active jobs and filters history by lifecycle, result and trigger while retaining reminders', async () => {
    const user = userEvent.setup();
    renderApp('/jobs', {
      jobs: [
        makeJob({ id: 'job-a', kind: 'archive_music', created_at: 3_000 }),
        makeJob({
          id: 'job-b', kind: 'tag', state: 'finished', result: 'partially_failed', created_at: 2_000, trigger: 'automatic',
          updated: 9_950, skipped: 38, failed: 12, reminders: { needs_review: 2, related_incomplete: 8 },
        }),
        makeJob({ id: 'job-c', kind: 'scan', state: 'waiting', created_at: 1_000 }),
      ],
    });

    const active = await screen.findByRole('table', { name: 'Active' });
    expect(within(active).getByRole('link', { name: 'Library scan' })).toHaveAttribute('href', '/jobs/job-c');
    const finished = screen.getByRole('table', { name: 'Finished' });
    expect(within(finished).getAllByRole('link').map((link) => link.getAttribute('href'))).toEqual(['/jobs/job-a', '/jobs/job-b']);
    const affected = within(finished).getByRole('link', { name: 'Tag files' }).closest('tr');
    expect(affected).toHaveTextContent(appI18n.t('jobStatus.finished'));
    expect(affected).toHaveTextContent(appI18n.t('jobStatus.partially_failed'));
    expect(affected).toHaveTextContent(appI18n.t('jobReminders.needsReview', { count: 2 }));
    expect(affected).toHaveTextContent(appI18n.t('jobReminders.relatedIncomplete', { count: 8 }));
    expect(within(screen.getByRole('combobox', { name: 'Job' })).getAllByRole('option').map((option) => (option as HTMLOptionElement).value))
      .toEqual(['', 'scan', 'tag', 'archive_music', 'find_duplicates', 'cleanup_scan', 'library_delete', 'refine', 'workflow']);

    await user.selectOptions(screen.getByRole('combobox', { name: 'Started by' }), 'Scheduled');
    expect(within(await screen.findByRole('table', { name: 'Finished' })).getAllByRole('link')).toHaveLength(1);
    expect(screen.queryByRole('table', { name: 'Active' })).not.toBeInTheDocument();
    await user.selectOptions(screen.getByRole('combobox', { name: 'Status' }), 'finished');
    await user.selectOptions(screen.getByRole('combobox', { name: appI18n.t('history.result') }), 'succeeded');
    expect(await screen.findByText('No jobs match.')).toBeInTheDocument();
  });

  it('opens the queue page from the mobile tab and from the history link', async () => {
    const user = userEvent.setup();
    renderApp('/', { jobs: [makeJob({ state: 'running' })], files: library(1) });
    const tabs = await screen.findByRole('navigation', { name: 'Sections' });
    await user.click(within(tabs).getByRole('link', { name: /Queue/ }));
    expect(await screen.findByRole('heading', { level: 2, name: 'Job history' })).toBeInTheDocument();
    expect(window.location.pathname).toBe('/jobs');
  });
});

describe('file inspector', () => {
  beforeEach(() => {
    window.localStorage.clear();
    forgetEditorDrafts();
  });

  const file = makeFile(1, { path: 'Inbox/a.flac', media: { title: 'Intro', artist: 'Band', album: 'Album', track: 1, has_cover: false } });
  const viewer = { file_id: file.id, path: file.path, revision: 'view-1', format: 'FLAC', size: 180_000, media: { title: 'Intro', artist: 'Band', has_cover: false } };
  const editable = { file_id: file.id, path: file.path, revision: 'rev-1', tags: { title: 'Intro', artist: 'Band', album: 'Album', track: 1 }, has_cover: false };

  it('opens a file in the inspector next to the list and puts the file in the address', async () => {
    const user = userEvent.setup();
    renderApp('/', { files: [file], viewerFiles: { [file.id]: viewer }, refinement: { files: { [file.id]: editable } } });

    await user.click(await screen.findByRole('button', { name: 'View a.flac' }));
    expect(await within(inspector()).findByRole('textbox', { name: 'Title' })).toHaveValue('Intro');
    expect(within(inspector()).getByRole('heading', { level: 2, name: 'Intro' })).toBeInTheDocument();
    expect(new URLSearchParams(window.location.search).get('file')).toBe(file.id);
    expect(screen.getByRole('button', { name: 'View a.flac' })).toBeInTheDocument();

    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument());
    expect(new URLSearchParams(window.location.search).get('file')).toBeNull();
  });

  it('reopens the file named in the address after a reload', async () => {
    renderApp(`/?file=${file.id}`, { files: [file], viewerFiles: { [file.id]: viewer }, refinement: { files: { [file.id]: editable } } });
    expect(await within(await screen.findByRole('complementary', { name: 'Inspector' })).findByRole('textbox', { name: 'Title' })).toHaveValue('Intro');
  });

  it('keeps unsaved tag edits of a file when its inspector is closed and opened again', async () => {
    const user = userEvent.setup();
    const { refinementPreviews } = renderApp('/', { files: [file], viewerFiles: { [file.id]: viewer }, refinement: { files: { [file.id]: editable } } });

    await user.click(await screen.findByRole('button', { name: 'View a.flac' }));
    await user.type(await within(inspector()).findByRole('textbox', { name: 'Title' }), '!');
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument());

    await user.click(screen.getByRole('button', { name: 'View a.flac' }));
    expect(await within(inspector()).findByRole('textbox', { name: 'Title' })).toHaveValue('Intro!');
    expect(within(inspector()).getByRole('button', { name: 'Undo changes to Title' })).toBeInTheDocument();
    expect(refinementPreviews).toEqual([]);
  });

  it('saves a single-file edit as a job and keeps the list in place', async () => {
    const user = userEvent.setup();
    const { refinementPreviews, refinementJobs } = renderApp('/', {
      files: [file],
      viewerFiles: { [file.id]: viewer },
      refinement: { files: { [file.id]: editable } },
    });

    await user.click(await screen.findByRole('button', { name: 'View a.flac' }));
    const title = await within(inspector()).findByRole('textbox', { name: 'Title' });
    await user.clear(title);
    await user.type(title, 'Outro');
    await user.click(screen.getByRole('button', { name: 'Save changes' }));

    await waitFor(() => expect(refinementJobs).toHaveLength(1));
    expect(refinementPreviews[0]).toEqual({ kind: 'single_file', file_id: file.id, revision: 'rev-1', patch: { set: { title: 'Outro' }, clear: [] } });
  });

  it('keeps and restores the current draft after an earlier save is accepted for the same file', async ({ onTestFinished }) => {
    const user = userEvent.setup();
    const { api, refinementJobs } = renderApp('/', {
      files: [file],
      viewerFiles: { [file.id]: viewer },
      refinement: { files: { [file.id]: editable } },
    });
    const confirmRefinement = api.confirmRefinement;
    let release!: () => void;
    const pending = new Promise<void>(resolve => { release = resolve; });
    onTestFinished(release);
    vi.spyOn(api, 'confirmRefinement').mockImplementationOnce(async (id) => {
      const job = await confirmRefinement(id);
      await pending;
      return job;
    });

    const openFile = await screen.findByRole('button', { name: 'View a.flac' });
    await user.click(openFile);
    await user.type(await within(inspector()).findByRole('textbox', { name: 'Title' }), ' first');
    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(refinementJobs).toHaveLength(1));
    await user.click(openFile);
    const title = await within(inspector()).findByRole('textbox', { name: 'Title' });
    expect(title).toBeEnabled();
    await user.clear(title);
    await user.type(title, 'Current draft');
    release();

    expect(await screen.findByText('Manual tag edit job started', { selector: '[aria-live="polite"]' })).toBeInTheDocument();
    expect(within(inspector()).getByRole('textbox', { name: 'Title' })).toHaveValue('Current draft');
    expect(new URLSearchParams(window.location.search).get('file')).toBe(file.id);

    await user.click(within(inspector()).getByRole('button', { name: 'Close panel' }));
    await waitFor(() => expect(new URLSearchParams(window.location.search).get('file')).toBeNull());
    await user.click(openFile);
    expect(await within(inspector()).findByRole('textbox', { name: 'Title' })).toHaveValue('Current draft');
  });

  it('shows a deleted file as a record of the run with a copyable path', async () => {
    const user = userEvent.setup();
    stubClipboard();
    renderApp('/jobs/job-1', {
      jobs: [makeJob({ kind: 'archive_music', failed: 1 })],
      items: { 'job-1': [makeJobFile(1, { current: makeFile(1, { availability: 'removed', path: 'Inbox/gone.flac', media: null }) }, { status: 'failed', reason: 'archive_failed', missing: [], path: 'Inbox/gone.flac', actual_path: 'Inbox/gone.flac' })] },
    });

    await user.click(await screen.findByRole('button', { name: 'Show what the job recorded for gone.flac' }));
    expect(await within(inspector()).findByText('This file was deleted. Only what the job recorded is shown.')).toBeInTheDocument();
    expect(within(inspector()).getByRole('heading', { level: 2, name: 'gone.flac' })).toBeInTheDocument();
    await user.click(within(inspector()).getByRole('button', { name: 'Copy path' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('Inbox/gone.flac'));
  });

  it('shows a file that cannot be read now with the tags of the last read', async () => {
    renderApp('/', { files: [makeFile(1, { availability: 'unreadable', path: 'Inbox/flaky.flac' })] });
    expect(await screen.findByText('Can’t open now · tags from the last read')).toBeInTheDocument();
    expect(screen.getByRole('checkbox', { name: 'Select flaky.flac' })).toBeEnabled();
  });
});

describe('tag editing of several files', () => {
  beforeEach(() => window.localStorage.clear());

  it('edits the same fields of the selected files after a review and starts one job', async () => {
    const user = userEvent.setup();
    const files = [makeFile(1, { media: { album: 'Old', artist: 'Band', has_cover: false } }), makeFile(2, { media: { album: 'Old', artist: 'Band', has_cover: false } })];
    const { refinementPreviews, refinementJobs } = renderApp('/', { files });

    await user.click(await screen.findByRole('checkbox', { name: 'Select track-0001.flac' }));
    await user.click(screen.getByRole('checkbox', { name: 'Select track-0002.flac' }));
    await pillAction(user, 'Edit tags');
    expect(await within(inspector()).findByText('2 files')).toBeInTheDocument();

    const album = within(inspector()).getByText('Album').closest('li')!;
    await user.click(within(album).getByText('Set'));
    await user.type(within(album).getByRole('textbox'), 'Blue Train');
    await user.click(screen.getByRole('button', { name: 'Review 1 change' }));

    expect(await within(inspector()).findByText('2 files will be edited')).toBeInTheDocument();
    expect(within(inspector()).getByText('→ 2 files · existing value changed or removed in 2 files')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start edit job' }));

    await waitFor(() => expect(refinementJobs).toHaveLength(1));
    expect(refinementPreviews).toEqual([{ kind: 'bulk_patch', file_ids: ['file-1', 'file-2'], patch: { set: { album: 'Blue Train' }, clear: [] } }]);
    await waitFor(() => expect(screen.queryByRole('complementary', { name: 'Inspector' })).not.toBeInTheDocument());
    expect(await screen.findByText('2 selected files')).toBeInTheDocument();
  });

  it('reviews the release scope and keeps a new tagging panel open when the release edit is accepted', async ({ onTestFinished }) => {
    const user = userEvent.setup();
    const release = { source: 'musicbrainz' as const, id: '3b8a4c1e-9f0d-4e2a-8b6c-1d2e3f4a5b6c', title: 'Blue Train', artist: 'John Coltrane', date: '1958' };
    const files = [
      makeFile(1, { media: { title: 'Blue Train', track: 1, album: 'Blue Train', has_cover: false } }),
      makeFile(2, { media: { title: 'Moments Notice', track: 2, album: 'Blue Train', has_cover: false } }),
      makeFile(3, { media: { title: 'Mystery', track: 9, has_cover: false } }),
    ];
    const { api, refinementJobs, refinementPreviews } = renderApp('/', {
      files,
      refinement: {
        releases: { 'Blue Train': [release] },
        details: {
          [`musicbrainz:${release.id}`]: {
            release,
            revision: 'rel-1',
            track_urls: [null, null],
            tracks: [{ title: 'Blue Train', track: 1, disc: 1 }, { title: 'Moments Notice', track: 2, disc: 1 }],
          },
        },
      },
    });
    const confirmRefinement = api.confirmRefinement;
    let releaseResponse!: () => void;
    const pending = new Promise<void>(resolve => { releaseResponse = resolve; });
    onTestFinished(releaseResponse);
    vi.spyOn(api, 'confirmRefinement').mockImplementationOnce(async (id, remember) => {
      const job = await confirmRefinement(id, remember);
      await pending;
      return job;
    });

    for (const name of ['track-0001.flac', 'track-0002.flac', 'track-0003.flac']) {
      await user.click(await screen.findByRole('checkbox', { name: `Select ${name}` }));
    }
    await pillAction(user, 'Match release');
    expect(inspector()).toHaveAttribute('data-wide');
    await user.click(await within(inspector()).findByRole('button', { name: 'Search' }));
    await user.click(await within(inspector()).findByRole('button', { name: 'Use Blue Train' }));
    const next = within(inspector()).getByRole('button', { name: 'Next' });
    await waitFor(() => expect(next).toBeEnabled());
    await user.click(next);
    await user.click(await within(inspector()).findByRole('button', { name: 'Accept all suggestions' }));
    await user.click(within(inspector()).getByRole('button', { name: 'Next' }));

    expect(await within(inspector()).findByRole('button', { name: 'Apply to 2 matched files' })).toBeInTheDocument();
    expect(within(inspector()).getByRole('button', { name: 'Apply to all 3 selected files' })).toBeInTheDocument();
    expect(within(inspector()).getByText('1 unmatched file receives release fields only')).toBeInTheDocument();

    await user.click(within(inspector()).getByRole('button', { name: 'Apply to all 3 selected files' }));
    await waitFor(() => expect(refinementPreviews).toHaveLength(1));
    expect(refinementPreviews[0]).toMatchObject({ kind: 'release', scope: 'all', file_ids: ['file-1', 'file-2', 'file-3'] });

    await user.click(await within(inspector()).findByRole('button', { name: 'Start edit job' }));
    await waitFor(() => expect(refinementJobs).toHaveLength(1));
    await user.click(within(inspector()).getByRole('button', { name: 'Close panel' }));
    await runMenu(user, 'Tag files');
    await user.click(await within(inspector()).findByRole('checkbox', { name: 'Overwrite existing tags' }));
    releaseResponse();

    expect(await screen.findByText('Manual tag edit job started', { selector: '[aria-live="polite"]' })).toBeInTheDocument();
    expect(within(inspector()).getByRole('checkbox', { name: 'Overwrite existing tags' })).toBeChecked();
    expect(screen.getByText('3 selected files')).toBeInTheDocument();
    expect(window.location.pathname).toBe('/');
  });
});
