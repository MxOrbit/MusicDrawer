import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { Providers } from '../../app/Providers';
import { createFakeApi } from '../../test/fakeApi';
import { LibraryFiles } from './LibraryFiles';

const song = 'Music/Live/Encore.wav';
const extra = 'Music/Studio/Encore.wav';
const other = 'Music Box/Collision.wav';

describe('home library file list', () => {
  it('searches recursively by path and keeps selections across search, parent and sibling scopes until cleared', async () => {
    const user = userEvent.setup();
    const fake = createFakeApi({ jobs: [], items: {}, libraryFiles: [song, extra, other] });
    const onEditFiles = vi.fn();
    const view = (directory: string) => (
      <Providers api={fake.api}><LibraryFiles directory={directory} onEditFiles={onEditFiles} /></Providers>
    );
    const { rerender } = render(view('Music'));

    await user.click(await screen.findByRole('checkbox', { name: `Select ${song}` }));
    const search = screen.getByRole('searchbox', { name: 'Search filenames or paths' });
    await user.type(search, 'studio/encore');
    await user.click(await screen.findByRole('checkbox', { name: `Select ${extra}` }));
    await waitFor(() => expect(fake.libraryRequests.at(-1)).toMatchObject({ directory: 'Music', q: 'studio/encore' }));
    expect(screen.queryByRole('checkbox', { name: `Select ${song}` })).not.toBeInTheDocument();
    expect(screen.queryByRole('checkbox', { name: `Select ${other}` })).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Edit tags of 2 files' }));
    expect(onEditFiles).toHaveBeenLastCalledWith([song, extra]);

    await user.clear(search);
    rerender(view('Music/Live'));
    expect(await screen.findByRole('checkbox', { name: `Select ${song}` })).toBeChecked();
    rerender(view('Music/Studio'));
    expect(await screen.findByRole('checkbox', { name: `Select ${extra}` })).toBeChecked();
    await user.click(screen.getByRole('button', { name: 'Edit tags of 2 files' }));
    expect(onEditFiles).toHaveBeenLastCalledWith([song, extra]);
    await user.click(screen.getByRole('button', { name: 'Clear selection' }));
    rerender(view('Music/Live'));
    expect(await screen.findByRole('checkbox', { name: `Select ${song}` })).not.toBeChecked();
  });

  it('loads another page from the cursor and opens an accessible viewer without toggling selection', async () => {
    const user = userEvent.setup();
    const paths = Array.from({ length: 101 }, (_, index) => `Music/Track-${String(index).padStart(3, '0')}.wav`);
    const last = paths[100]!;
    const fake = createFakeApi({
      jobs: [],
      items: {},
      libraryFiles: paths,
      viewerFiles: {
        [last]: { path: last, revision: 'test', format: 'WAV', size: 32, media: { title: 'Latest title', has_cover: false } },
      },
    });
    render(<Providers api={fake.api}><LibraryFiles directory="Music" onEditFiles={vi.fn()} /></Providers>);
    const loadMore = await screen.findByRole('button', { name: 'Load more' });
    expect(screen.queryByRole('button', { name: `View ${last}` })).not.toBeInTheDocument();
    await user.click(loadMore);
    const viewFile = await screen.findByRole('button', { name: `View ${last}` });
    expect(fake.libraryRequests.at(-1)).toMatchObject({ directory: 'Music', after: paths[99] });
    expect(screen.queryByRole('button', { name: 'Load more' })).not.toBeInTheDocument();
    expect(screen.getAllByText('Music')).toHaveLength(101);

    await user.click(viewFile);
    const details = within(await screen.findByRole('dialog', { name: 'Track-100.wav' }));
    expect(await details.findByText('Latest title')).toBeVisible();
    expect(details.getByRole('button', { name: 'Edit tags' })).toBeInTheDocument();
    await user.keyboard('{Escape}');
    await waitFor(() => expect(viewFile).toHaveFocus());
    expect(screen.getByRole('checkbox', { name: `Select ${last}` })).not.toBeChecked();
  });

  it('aborts an outdated request when the selected directory changes', async () => {
    const fake = createFakeApi({ jobs: [], items: {}, libraryFiles: [other] });
    const list = fake.api.libraryFiles;
    const abort = vi.fn();
    vi.spyOn(fake.api, 'libraryFiles').mockImplementation((directory, query, signal) => (
      directory === 'Music'
        ? new Promise((_resolve, reject) => signal?.addEventListener('abort', () => {
            abort();
            reject(new DOMException('Aborted', 'AbortError'));
          }, { once: true }))
        : list(directory, query, signal)
    ));
    const view = (directory: string) => (
      <Providers api={fake.api}><LibraryFiles directory={directory} onEditFiles={vi.fn()} /></Providers>
    );
    const { rerender } = render(view('Music'));
    await waitFor(() => expect(fake.api.libraryFiles).toHaveBeenCalledWith('Music', expect.anything(), expect.any(AbortSignal)));
    rerender(view('Music Box'));
    expect(await screen.findByRole('button', { name: `View ${other}` })).toBeVisible();
    expect(abort).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('selects all 6,686 matching files in bounded pages without rendering their rows', async () => {
    const user = userEvent.setup();
    const paths = Array.from({ length: 6_686 }, (_, index) => `Music/Track-${String(index).padStart(4, '0')}.wav`);
    const fake = createFakeApi({ jobs: [], items: {}, libraryFiles: [other, ...paths] });
    const onEditFiles = vi.fn();
    render(<Providers api={fake.api}><LibraryFiles directory="" onEditFiles={onEditFiles} /></Providers>);
    await user.type(screen.getByRole('searchbox'), 'track-');
    const selectAll = await screen.findByRole('button', { name: 'Select all matching files' });
    await user.click(selectAll);

    const edit = await screen.findByRole('button', { name: 'Edit tags of 6686 files' });
    expect(screen.getAllByRole('checkbox')).toHaveLength(100);
    const pageRequests = fake.libraryRequests.filter(({ limit }) => limit === 200);
    expect(pageRequests).toHaveLength(34);
    expect(pageRequests.every(({ q }) => q === 'track-')).toBe(true);
    await user.click(edit);
    expect(onEditFiles).toHaveBeenCalledWith(paths);
  });

  it('discards partial bulk results when canceled, even if a page resolves after the abort', async () => {
    const user = userEvent.setup();
    const fake = createFakeApi({ jobs: [], items: {}, libraryFiles: [song, extra] });
    const list = fake.api.libraryFiles;
    let completePage: (() => void) | undefined;
    let pendingSignal: AbortSignal | undefined;
    vi.spyOn(fake.api, 'libraryFiles').mockImplementation((directory, query, signal) => {
      if (query.limit !== 200) return list(directory, query, signal);
      if (!query.after) return Promise.resolve({ files: [extra], has_more: true, next_cursor: extra });
      pendingSignal = signal;
      return new Promise((resolve) => {
        completePage = () => resolve({ files: ['Music/Last.wav'], has_more: false, next_cursor: null });
      });
    });
    const onEditFiles = vi.fn();
    render(<Providers api={fake.api}><LibraryFiles directory="Music" onEditFiles={onEditFiles} /></Providers>);
    await user.click(await screen.findByRole('checkbox', { name: `Select ${song}` }));
    await user.click(screen.getByRole('button', { name: 'Select all matching files' }));
    await waitFor(() => expect(completePage).toBeDefined());
    expect(screen.getByRole('button', { name: 'Edit tags of 1 file' })).toBeDisabled();
    await user.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(pendingSignal?.aborted).toBe(true);
    completePage?.();
    await user.click(screen.getByRole('button', { name: 'Edit tags of 1 file' }));
    expect(onEditFiles).toHaveBeenCalledWith([song]);
    expect(screen.getByRole('checkbox', { name: `Select ${extra}` })).not.toBeChecked();
  });
});
