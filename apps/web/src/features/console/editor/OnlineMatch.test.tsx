import { fireEvent, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { useState } from 'react';
import { beforeAll, describe, expect, it, vi } from 'vitest';
import { appI18n } from '../../../i18n';
import { MAX_COVER_BYTES, type FileDraft } from './fileDraft';
import { OnlineMatch } from './OnlineMatch';
import { onlineMatchMessages } from './onlineMatchMessages';
import { createFakeEditor, loadEditorMessages, RELEASE_ID, renderEditor } from './testing';
import type { EditorFile, EditorRelease, TagField } from './types';

beforeAll(() => {
  loadEditorMessages();
  appI18n.addResourceBundle('en', 'translation', onlineMatchMessages.en, true, true);
});

const detail: EditorRelease = {
  release: { source: 'musicbrainz', id: RELEASE_ID, title: 'Live album', artist: 'Quartet' },
  revision: 'release-1',
  tracks: [
    { title: 'Intro', track: 1 },
    { title: 'Finale', track: 2, artist: 'Soloist', composer: 'Bach', lyrics: 'Raw lyrics' },
  ],
};

const initial: FileDraft = {
  title: { kind: 'set', text: 'Draft title' },
  artist: { kind: 'clear' },
  lyric_edits: [{ kind: 'translation', language: 'eng', text: 'English' }],
};

function setup(locks: TagField[] = [], cover: Blob | null = null) {
  const file: EditorFile = {
    file_id: 'file-1', path: 'file.flac', revision: 'file-rev', has_cover: false, locked_fields: locks,
    tags: { title: 'Intro', album: 'Local album', artist: 'Local artist' },
  };
  const fake = createFakeEditor({ releases: { [`musicbrainz:${RELEASE_ID}`]: detail } });
  const getReleaseCover = vi.fn(async () => cover);
  const getReleaseLyrics = vi.fn(async () => '[00:02.00]歌詞');
  Object.assign(fake.api, { getReleaseCover, getReleaseLyrics });
  const search = vi.spyOn(fake.api, 'searchReleases');
  const onChange = vi.fn<(draft: FileDraft) => void>();
  function Harness() {
    const [draft, setDraft] = useState(initial);
    return (
      <OnlineMatch file={file} draft={draft} disabled={false}
        onChange={(next) => { onChange(next); setDraft(next); }}
      />
    );
  }
  renderEditor(<Harness />, fake);
  const user = userEvent.setup();
  async function chooseRelease() {
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Live album' }));
    return screen.findByRole('combobox', { name: 'Track' });
  }
  return { user, chooseRelease, onChange, search, getReleaseCover, getReleaseLyrics, fake };
}

describe('OnlineMatch', () => {
  it('searches with draft text and merges only checked differences into the unsaved draft', async () => {
    const { user, chooseRelease, search, onChange, fake } = setup();
    await user.click(await screen.findByText('Track'));
    expect(screen.getByLabelText('Search terms')).toHaveValue('Draft title');
    const picker = await chooseRelease();
    expect(search).toHaveBeenCalledWith({ source: 'musicbrainz', q: 'Draft title', kind: 'track' }, expect.any(AbortSignal));
    await user.selectOptions(picker, '1');
    expect(screen.getByText('Draft title')).toBeVisible();
    expect(screen.getByText('Finale')).toBeVisible();
    expect(screen.queryByText('Local artist')).toBeNull();
    expect(screen.queryByText('Raw lyrics')).toBeNull();
    const merge = screen.getByRole('button', { name: 'Merge selected fields' });
    expect(merge).toBeDisabled();
    await user.click(screen.getByRole('checkbox', { name: 'Title' }));
    await user.click(screen.getByRole('checkbox', { name: 'Composer' }));
    await user.click(screen.getByRole('checkbox', { name: 'Track number' }));
    expect(screen.getByText(/Fields to merge/)).toHaveTextContent('Title');
    expect(screen.getByText(/Fields to merge/)).not.toHaveTextContent('Artist');
    expect(onChange).not.toHaveBeenCalled();
    await user.click(merge);
    expect(onChange).toHaveBeenCalledWith({
      ...initial, title: { kind: 'set', text: 'Finale' }, composer: { kind: 'set', text: 'Bach' }, track: { kind: 'set', text: '2' },
    });
    expect(merge).toBeDisabled();
    expect(fake.previews).toEqual([]);
    expect(fake.confirmations).toEqual([]);
  });

  it('skips locked fields, artwork and lyrics even when selecting all differences', async () => {
    const { user, chooseRelease, getReleaseCover, onChange } = setup(['album', 'artist', 'artwork', 'lyrics']);
    await user.selectOptions(await chooseRelease(), '1');
    expect(getReleaseCover).not.toHaveBeenCalled();
    expect(screen.getByRole('button', { name: 'Find lyrics' })).toBeDisabled();
    expect(screen.getByRole('checkbox', { name: 'Album' })).toBeDisabled();
    await user.click(screen.getByRole('checkbox', { name: 'Select all fields' }));
    await user.click(screen.getByRole('button', { name: 'Merge selected fields' }));
    expect(onChange).toHaveBeenCalledWith({
      ...initial, title: { kind: 'set', text: 'Finale' }, track: { kind: 'set', text: '2' },
      album_artist: { kind: 'set', text: 'Quartet' }, release_id: { kind: 'set', text: RELEASE_ID },
      composer: { kind: 'set', text: 'Bach' },
    });
  });

  it('resets the selection on track change and drops a draft edit when restoring the stored value', async () => {
    const { user, chooseRelease, onChange } = setup();
    const picker = await chooseRelease();
    await user.selectOptions(picker, '1');
    await user.click(screen.getByRole('checkbox', { name: 'Select all fields' }));
    await user.selectOptions(picker, '0');
    expect(screen.getByRole('button', { name: 'Merge selected fields' })).toBeDisabled();
    await user.click(screen.getByRole('checkbox', { name: 'Title' }));
    await user.click(screen.getByRole('button', { name: 'Merge selected fields' }));
    expect(onChange).toHaveBeenCalledWith({ artist: initial.artist, lyric_edits: initial.lyric_edits });
  });

  it('previews the cover and imports raw base64, then immediately appends the selected lyric version', async () => {
    const base64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=';
    const image = new Blob([Uint8Array.from(atob(base64), (ch) => ch.charCodeAt(0))], { type: 'image/png' });
    const { user, chooseRelease, getReleaseCover, getReleaseLyrics, onChange } = setup([], image);
    const picker = await chooseRelease();
    const preview = await screen.findByRole('img', { name: 'Cover art' });
    expect(preview).toHaveAttribute('src', `data:image/png;base64,${base64}`);
    fireEvent.load(preview);
    expect(getReleaseCover).toHaveBeenCalledWith('musicbrainz', RELEASE_ID, expect.any(AbortSignal));
    expect(onChange).not.toHaveBeenCalled();
    await user.click(screen.getByRole('button', { name: 'Use cover' }));
    expect(onChange).toHaveBeenLastCalledWith({ ...initial, cover: base64 });
    await user.selectOptions(picker, '1');
    await user.click(screen.getByRole('button', { name: 'Find lyrics' }));
    await user.type(await screen.findByRole('combobox', { name: 'Language code' }), 'jpn');
    expect(getReleaseLyrics).toHaveBeenCalledWith('musicbrainz', RELEASE_ID, {
      file_id: 'file-1', revision: 'release-1', track_index: 1,
    }, expect.any(AbortSignal));
    await user.click(screen.getByRole('button', { name: 'Keep change' }));
    expect(onChange).toHaveBeenLastCalledWith({
      ...initial, cover: base64,
      lyric_edits: [...initial.lyric_edits!, { kind: 'lyrics', language: 'jpn', text: '[00:02.00]歌詞' }],
    });
  });

  it('rejects oversized cover blobs without blocking track selection', async () => {
    const { chooseRelease, onChange } = setup([], new Blob([new Uint8Array(MAX_COVER_BYTES + 1)]));
    expect(await chooseRelease()).toBeEnabled();
    expect(await screen.findByRole('alert')).toHaveTextContent('Cover exceeds 5 MiB.');
    expect(screen.queryByRole('button', { name: 'Use cover' })).toBeNull();
    expect(onChange).not.toHaveBeenCalled();
  });
});
