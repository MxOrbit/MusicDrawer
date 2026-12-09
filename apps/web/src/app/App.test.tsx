import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { createFakeApi, makeItem, makeJob } from '../test/fakeApi';
import { App } from './App';
import { Providers } from './Providers';

const MISSING_COUNT = 450;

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
    const items = [
      ...Array.from({ length: MISSING_COUNT }, (_, index) => makeItem(index)),
      ...Array.from({ length: 30 }, (_, index) => makeItem(1000 + index, { status: 'unchanged', reason: null, missing: [] })),
    ];
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
    const { itemRequests } = renderApp('/?job=job-1', {
      jobs: [makeJob({ kind: 'rename', skipped: MISSING_COUNT, unchanged: 30, missing_tags: MISSING_COUNT })],
      items: { 'job-1': items },
    });

    const selectMissing = await screen.findByRole('button', { name: `Select all ${MISSING_COUNT} files missing tags` });
    await user.click(selectMissing);

    expect(await screen.findByText(`${MISSING_COUNT} files selected`)).toBeInTheDocument();
    expect(itemRequests.some((request) => request.limit === 500 && request.offset === 0 && request.reason === 'missing_tags')).toBe(true);
    expect(new URLSearchParams(window.location.search).get('reason')).toBe('missing_tags');

    await user.click(screen.getByRole('button', { name: 'Copy selected paths' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    const copied = writeText.mock.calls[0]?.[0] as string;
    expect(copied.split('\n')).toEqual(items.slice(0, MISSING_COUNT).map((item) => item.actual_path));
  });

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

    await user.click(await screen.findByRole('radio', { name: 'Filename rename' }));
    const album = screen.getByRole('textbox', { name: 'Files with album tags' });
    await user.clear(album);
    await user.type(album, '{{track} {{title}');
    await user.click(screen.getByRole('button', { name: 'Start renaming' }));

    await waitFor(() =>
      expect(created).toEqual([
        { kind: 'rename', directory: '', options: { album_template: '{track} {title}', loose_template: '{artist} - {title}' } },
      ]),
    );
    const recent = await screen.findByRole('region', { name: 'Recent jobs' });
    expect(within(recent).getByText('Filename rename')).toBeInTheDocument();
    await waitFor(() => expect(screen.getByRole('heading', { level: 2, name: 'Filename rename' })).toHaveFocus());
  });

  it('blocks a rename with an invalid template', async () => {
    const user = userEvent.setup();
    const { created } = renderApp('/', { jobs: [], items: {} });

    await user.click(await screen.findByRole('radio', { name: 'Filename rename' }));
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
});
