import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { MAX_ITEMS_PER_REQUEST } from '../../api/client';
import { Providers } from '../../app/Providers';
import { createFakeApi, makeItem, makeJob } from '../../test/fakeApi';
import { FilesPanel } from './FilesPanel';
import { ITEMS_PAGE_SIZE } from './queries';

describe('searching job files', () => {
  it('debounces a server-side metadata search and preserves a selection outside its results', async () => {
    const user = userEvent.setup();
    const filler = Array.from({ length: ITEMS_PAGE_SIZE + 1 }, (_, index) => makeItem(index));
    const match = makeItem(filler.length, {
      path: 'Inbox/late-result.flac',
      actual_path: 'Library/late-result.flac',
      media: { title: 'Rare Title', has_cover: false },
    });
    const job = makeJob({ unchanged: filler.length + 1 });
    const { api, itemRequests } = createFakeApi({ jobs: [job], items: { [job.id]: [...filler, match] } });
    window.history.replaceState(null, '', '/');
    render(<Providers api={api}><FilesPanel job={job} onJobCreated={vi.fn()} onEditFiles={vi.fn()} /></Providers>);
    const initialList = within(await screen.findByRole('list', { name: 'Files in this job' }));
    const [initialFile] = await initialList.findAllByLabelText(/^Select track-/);
    const selectedName = initialFile!.getAttribute('aria-label')!;
    await user.click(initialFile!);

    const search = screen.getByRole('searchbox', { name: 'Search job files' });
    fireEvent.change(search, { target: { value: 'Rare' } });
    fireEvent.change(search, { target: { value: '  Rare Title  ' } });
    expect(itemRequests.every((request) => request.q === undefined)).toBe(true);
    expect(screen.getByRole('button', { name: 'Copy paths of all matching files' })).toBeDisabled();

    await waitFor(() => {
      expect(itemRequests.some((request) => request.q === 'Rare Title')).toBe(true);
      expect(screen.getByLabelText('Select late-result.flac')).not.toBeChecked();
      expect(screen.queryByLabelText(selectedName)).not.toBeInTheDocument();
    });
    expect(screen.getByText('1 file selected')).toBeInTheDocument();
    expect(itemRequests.filter((request) => request.q !== undefined)).toEqual([
      { q: 'Rare Title', offset: 0, limit: ITEMS_PAGE_SIZE, reason: undefined },
    ]);

    await user.click(screen.getByRole('button', { name: 'Clear file search' }));
    expect(search).toHaveValue('');
    expect(await screen.findByRole('button', { name: `Select all ${filler.length + 1} matching files` })).toBeEnabled();
    expect(screen.getByText('1 file selected')).toBeInTheDocument();
  });

  it('copies and tags only the search/outcome intersection across bulk pages', async () => {
    const user = userEvent.setup();
    const count = MAX_ITEMS_PER_REQUEST + 1;
    const matches = Array.from({ length: count }, (_, index) =>
      makeItem(index, { media: { album: 'Rare Album', has_cover: false } }),
    );
    const hidden = makeItem(count, { media: { album: 'Other Album', has_cover: false } });
    const differentOutcome = makeItem(count + 1, {
      media: { album: 'Rare Album', has_cover: false },
      status: 'failed',
      reason: 'destination_exists',
    });
    const job = makeJob({ kind: 'rename', directory: 'Inbox', skipped: count + 1, failed: 1, missing_tags: count + 1 });
    const { api, created, itemRequests } = createFakeApi({
      jobs: [job],
      items: { [job.id]: [...matches, hidden, differentOutcome] },
    });
    const clipboard = vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValue();
    window.history.replaceState(null, '', '/?reason=missing_tags');
    render(<Providers api={api}><FilesPanel job={job} onJobCreated={vi.fn()} onEditFiles={vi.fn()} /></Providers>);

    const search = screen.getByRole('searchbox', { name: 'Search job files' });
    fireEvent.change(search, { target: { value: 'Rare Album' } });
    const copy = screen.getByRole('button', { name: 'Copy paths of all matching files' });
    await waitFor(() => expect(copy).toBeEnabled());
    expect(screen.queryByRole('button', { name: `Tag all ${count + 1} files missing tags` })).not.toBeInTheDocument();
    await user.click(copy);
    const paths = matches.map((item) => item.actual_path);
    await waitFor(() => expect(clipboard).toHaveBeenCalledWith(paths.join('\n')));
    await user.click(screen.getByRole('button', { name: 'Select all matching files' }));
    await user.click(await screen.findByRole('button', { name: `Tag ${count} selected files` }));
    const modal = within(await screen.findByRole('dialog', { name: 'Tag files' }));
    await user.click(modal.getByRole('checkbox', { name: 'Select all fields' }));
    await user.click(modal.getByRole('checkbox', { name: 'Lyrics' }));
    await user.click(modal.getByRole('checkbox', { name: 'Cover art' }));
    await user.click(modal.getByRole('button', { name: 'Start tagging' }));

    await waitFor(() => expect(created).toEqual([expect.objectContaining({
      kind: 'tag',
      directory: 'Inbox',
      tagging: expect.objectContaining({ fields: ['lyrics', 'artwork'] }),
      selection: { mode: 'paths', paths },
    })]));
    expect(itemRequests.filter((request) => request.limit === MAX_ITEMS_PER_REQUEST)).toEqual(
      [0, MAX_ITEMS_PER_REQUEST, 0, MAX_ITEMS_PER_REQUEST].map((offset) => ({
        offset, limit: MAX_ITEMS_PER_REQUEST, reason: 'missing_tags', q: 'Rare Album',
      })),
    );
  }, 15_000);
});
