import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError } from '../../../api/errors';
import { forgetAllDrafts, recallDraft, rememberDraft } from './draftCache';
import { FileTagsEditor } from './FileTagsEditor';
import { createFakeEditor, RELEASE_ID, renderEditor } from './testing';
import type { EditorFile, ReleaseSummary } from './types';

const file: EditorFile = {
  file_id: 'a', path: 'a.flac', revision: '1', has_cover: true,
  tags: { album: 'Original', title: 'Song', artist: 'Quartet' },
};
const release: ReleaseSummary = {
  source: 'musicbrainz', id: RELEASE_ID, title: 'Live', artist: 'Quartet',
  date: '2001-06', country: 'DE', format: 'CD', catalog_number: 'ABC-01',
};
const base64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=';
const image = new Blob([Uint8Array.from(atob(base64), (ch) => ch.charCodeAt(0))], { type: 'image/png' });

function setup(locked = false) {
  const fake = createFakeEditor({ files: { a: { ...file, locked_fields: locked ? ['artwork'] : [] } } });
  const search = vi.spyOn(fake.api, 'searchReleases').mockResolvedValue([release]);
  const getCover = vi.spyOn(fake.api, 'getReleaseCover').mockResolvedValue(image);
  const getRelease = vi.spyOn(fake.api, 'getRelease');
  const user = userEvent.setup();
  renderEditor(<FileTagsEditor fileId="a" onJobCreated={vi.fn()} />, fake);

  async function find(entry = 'Find cover online') {
    await user.click(await screen.findByRole('button', { name: entry }));
    await user.click(await screen.findByRole('button', { name: 'Search' }));
  }
  return { user, fake, find, search, getCover, getRelease };
}

beforeEach(forgetAllDrafts);
afterEach(() => vi.unstubAllGlobals());

describe('cover search', () => {
  it('previews without track details, replaces just the cover and writes the draft only on save', async () => {
    const draft = { album: { kind: 'set', text: 'Revised' } } as const;
    rememberDraft('a', '1', draft);
    const { user, fake, find, search, getRelease } = setup();
    await find();
    expect(search).toHaveBeenCalledWith({ source: 'musicbrainz', kind: 'track', q: 'Song' }, expect.any(AbortSignal));
    const link = await screen.findByRole('link', { name: 'View MusicBrainz · Live' });
    expect(link).toHaveAttribute('href', 'https://musicbrainz.org/release/' + RELEASE_ID);
    expect(link).toHaveAttribute('target', '_blank');
    expect(await screen.findByText(/only the cover in your draft/)).toBeVisible();
    await user.click(screen.getByRole('button', { name: 'Preview cover for Live' }));
    const preview = await screen.findByRole('img', { name: 'Cover art' });
    const use = screen.getByRole('button', { name: 'Use cover' });
    expect(use).toBeDisabled();
    expect(recallDraft('a')?.draft).toEqual(draft);
    fireEvent.load(preview);
    await user.click(use);
    expect(getRelease).not.toHaveBeenCalled();
    expect(recallDraft('a')?.draft).toEqual({ ...draft, cover: base64 });
    expect(screen.getByRole('img', { name: 'New cover of a.flac' })).toHaveAttribute('src', `data:image/png;base64,${base64}`);
    expect(fake.previews).toEqual([]);
    expect(fake.confirmations).toEqual([]);
    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(fake.confirmations).toHaveLength(1));
    expect(fake.previews).toEqual([{
      kind: 'single_file', file_id: 'a', revision: '1', patch: { set: { album: 'Revised' }, clear: [], cover: base64 },
    }]);
  });

  it('explains the artwork lock and keeps manual changes available', async () => {
    const { user, getCover } = setup(true);
    const find = await screen.findByRole('button', { name: 'Find cover online' });
    expect(find).toBeDisabled();
    expect(screen.getByText(/Unlock the cover/)).toBeVisible();
    expect(screen.getByRole('button', { name: 'Choose image' })).toBeEnabled();
    await user.click(screen.getByRole('button', { name: 'Unlock Cover' }));
    await waitFor(() => expect(find).toBeEnabled());
    expect(getCover).not.toHaveBeenCalled();
    expect(screen.getByRole('button', { name: 'Save changes' })).toBeDisabled();
  });

  it('preserves the embedded image when the catalog has no cover or the preview fails to decode', async () => {
    const { user, find, getCover } = setup();
    getCover.mockResolvedValueOnce(null);
    await find();
    await user.click(await screen.findByRole('button', { name: 'Preview cover for Live' }));
    expect(await screen.findByText(/No cover for this release/)).toBeVisible();
    await user.click(screen.getByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Preview cover for Live' }));
    fireEvent.error(await screen.findByRole('img', { name: 'Cover art' }));
    expect(screen.getByRole('alert')).toHaveTextContent('Choose a valid JPEG or PNG cover.');
    expect(screen.queryByRole('button', { name: 'Use cover' })).toBeNull();
    expect(screen.getByRole('img', { name: 'Embedded cover of a.flac' })).toBeVisible();
    expect(recallDraft('a')).toBeUndefined();
  });

  it.each(['Find cover online', 'Find online metadata'])('shows the failed source and guidance in %s', async (entry) => {
    const { find, search } = setup();
    search.mockRejectedValueOnce(new ApiError(502, 'catalog_failed', 'failed'));
    await find(entry);
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('MusicBrainz');
    expect(alert).toHaveTextContent(/select another source above/);
    expect(within(alert).queryByRole('button')).toBeNull();
  });

  it('keeps the edited track and album searches separate and shows a single loading indicator', async () => {
    const { user, search } = setup();
    search.mockReturnValue(new Promise(() => {}));
    await user.click(await screen.findByRole('button', { name: 'Find cover online' }));
    const form = within(await screen.findByRole('search'));
    const input = form.getByLabelText('Search terms');
    expect(input).toHaveValue('Song');
    await user.type(input, ' Live');
    await user.click(form.getByText('Album'));
    expect(input).toHaveValue('Original');
    await user.click(form.getByText('Track'));
    expect(input).toHaveValue('Song Live');
    await user.click(form.getByRole('button', { name: 'Search' }));
    expect(form.getByRole('button', { name: 'Search' })).toHaveAttribute('aria-busy', 'true');
    expect(screen.queryByRole('status', { name: /Searching/ })).toBeNull();
  });

  it('limits visible thumbnails to two concurrent requests and reuses them after scrolling and for preview', async () => {
    const visible: Array<(inView: boolean) => void> = [];
    vi.stubGlobal('IntersectionObserver', class {
      constructor(private callback: (entries: { isIntersecting: boolean }[]) => void) {}
      observe() { visible.push(inView => this.callback([{ isIntersecting: inView }])); }
      disconnect() {}
    });
    const { user, getCover, search, find } = setup();
    const title = 'LongTitle'.repeat(50);
    search.mockResolvedValue([release, { ...release, id: 'b', title }, { ...release, id: 'c', title: 'Studio' }]);
    let finish!: (value: Blob) => void;
    const pending = new Promise<Blob>((resolve) => { finish = resolve; });
    getCover.mockReturnValue(pending);
    await find();
    const list = await screen.findByRole('list', { name: 'Search results' });
    const choose = within(list).getByRole('button', { name: `Preview cover for ${title}` });
    expect(choose).toBeEnabled();
    expect(choose).toHaveAccessibleDescription(/Quartet.*ABC-01/);
    expect(list).toHaveTextContent('MusicBrainz · 2001-06 · DE · CD · ABC-01');
    expect(list).toHaveTextContent('Artist matches');
    expect(getCover).not.toHaveBeenCalled();
    act(() => visible.forEach(show => show(true)));
    await waitFor(() => expect(getCover).toHaveBeenCalledTimes(2));
    finish(image);
    await waitFor(() => expect(within(list).getAllByAltText('')).toHaveLength(3));
    expect(within(list).getAllByAltText('')[0]).toHaveAttribute('src', `data:image/png;base64,${base64}`);
    const first = within(list).getAllByAltText('')[0];
    act(() => visible.forEach(show => show(false)));
    act(() => visible.forEach(show => show(true)));
    expect(within(list).getAllByAltText('')[0]).toBe(first);
    await user.click(screen.getByRole('button', { name: 'Preview cover for Live' }));
    expect(await screen.findByRole('img', { name: 'Cover art' })).toBeVisible();
    expect(getCover).toHaveBeenCalledTimes(3);
  });
});
