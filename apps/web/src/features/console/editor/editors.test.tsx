import { act, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError } from '../../../api/errors';
import { appI18n } from '../../../i18n';
import { forgetAllDrafts, MAX_REMEMBERED_DRAFTS, recallDraft, rememberDraft } from './draftCache';
import { EditorInspector } from './EditorInspector';
import { createFakeEditor, loadEditorMessages, makeJob, makeRecord, RELEASE_ID, renderEditor } from './testing';
import type { FakeEditor, FakeEditorState } from './testing';
import type { EditorFile, EditorRelease } from './types';

beforeAll(loadEditorMessages);
beforeEach(forgetAllDrafts);

const file: EditorFile = {
  file_id: 'f1',
  path: 'Inbox/a.flac',
  revision: 'rev-1',
  tags: { title: 'Intro', artist: 'Band', album: 'Album', track: 1 },
  has_cover: false,
};

describe('single file editor', () => {
  it('previews against the opened revision, queues one job and shows the saved values while it runs', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: file }, jobs: [makeJob({ state: 'queued' }), makeJob({ state: 'finished', updated: 1 })] });
    const onSubmitted = vi.fn();
    renderEditor(<EditorInspector request={{ mode: 'single', fileId: 'f1' }} onClose={() => undefined} onSubmitted={onSubmitted} />, fake);

    const title = await screen.findByRole('textbox', { name: 'Title' });
    expect(title).toHaveValue('Intro');
    const save = screen.getByRole('button', { name: 'Save changes' });
    expect(save).toBeDisabled();

    await user.clear(title);
    await user.type(title, 'Outro');
    await user.click(screen.getByRole('button', { name: 'Clear Artist' }));
    expect(screen.getByText('Will be removed · was Band')).toBeInTheDocument();
    await user.click(save);

    await waitFor(() => expect(onSubmitted).toHaveBeenCalledTimes(1));
    expect(fake.previews).toEqual([
      { kind: 'single_file', file_id: 'f1', revision: 'rev-1', patch: { set: { title: 'Outro' }, clear: ['artist'] } },
    ]);
    expect(fake.confirmations).toEqual(['11111111-1111-4111-8111-111111111111']);
    expect(screen.getByRole('textbox', { name: 'Title' })).toHaveValue('Outro');
    expect(screen.getByRole('textbox', { name: 'Title' })).toBeDisabled();
    expect(await screen.findByText('Saved', undefined, { timeout: 3000 })).toBeInTheDocument();
  });

  it('keeps the draft and offers a reload when the file changed meanwhile', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: file }, previewError: new ApiError(409, 'refinement_changed', 'changed') });
    renderEditor(<EditorInspector request={{ mode: 'single', fileId: 'f1' }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);
    const title = await screen.findByRole('textbox', { name: 'Title' });
    await user.type(title, '!');
    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('The file changed after it was opened');
    expect(screen.getByRole('textbox', { name: 'Title' })).toHaveValue('Intro!');
    expect(screen.getByRole('button', { name: 'Reload file' })).toBeInTheDocument();
  });

  it('refuses a malformed ID and tells the user why', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: file } });
    renderEditor(<EditorInspector request={{ mode: 'single', fileId: 'f1' }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);
    await user.type(await screen.findByRole('textbox', { name: 'MusicBrainz recording ID' }), 'abc');
    expect(screen.getByText(/Enter a valid ID/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Save changes' })).toBeDisabled();
  });

  it('hosts its actions in the footer element the shell provides', async () => {
    const fake = createFakeEditor({ files: { f1: file } });
    const host = document.createElement('div');
    document.body.append(host);
    renderEditor(<EditorInspector request={{ mode: 'single', fileId: 'f1' }} onClose={() => undefined} onSubmitted={() => undefined} footerHost={host} />, fake);
    await screen.findByRole('textbox', { name: 'Title' });
    expect(within(host).getByRole('button', { name: 'Save changes' })).toBeInTheDocument();
  });

  it('keeps lyrics out of the text fields and offers a lyrics lock next to the lyric versions', async () => {
    const fake = createFakeEditor({ files: { f1: { ...file, tags: { ...file.tags, lyrics: 'old words' } } } });
    renderEditor(<EditorInspector request={{ mode: 'single', fileId: 'f1' }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);
    await screen.findByRole('textbox', { name: 'Title' });
    expect(screen.queryByRole('textbox', { name: 'Lyrics' })).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Lock Lyrics' })).toHaveAttribute('aria-pressed', 'false');
    expect(screen.getByRole('heading', { name: 'Lyric versions' })).toBeInTheDocument();
  });
});

describe('single file cover', () => {
  const png = () => new File([new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3])], 'front.png', { type: 'image/png' });
  const open = (fake: FakeEditor) =>
    renderEditor(<EditorInspector request={{ mode: 'single', fileId: 'f1' }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);
  const chooser = () => document.querySelector<HTMLInputElement>('input[type="file"][accept="image/jpeg,image/png"]')!;

  it('previews a local PNG and sends it as base64 without a prefix', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: file } });
    open(fake);
    await screen.findByRole('textbox', { name: 'Title' });
    expect(screen.getByRole('img', { name: 'No embedded cover' })).toBeInTheDocument();

    await user.upload(chooser(), png());
    const preview = await screen.findByRole('img', { name: 'New cover of a.flac' });
    expect(preview).toHaveAttribute('src', 'data:image/png;base64,iVBORw0KGgoBAgM=');
    expect(screen.getByText('Will be replaced')).toBeInTheDocument();
    expect(screen.getByText('1 change')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(fake.previews).toEqual([
      { kind: 'single_file', file_id: 'f1', revision: 'rev-1', patch: { set: {}, clear: [], cover: 'iVBORw0KGgoBAgM=' } },
    ]));
  });

  it('removes the stored cover, restores it, and keeps the cover when nothing is chosen', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: { ...file, has_cover: true } } });
    open(fake);
    expect(await screen.findByRole('img', { name: 'Embedded cover of a.flac' })).toHaveAttribute('src', '/api/refinement/cover?file_id=f1&revision=rev-1');

    await user.click(screen.getByRole('button', { name: 'Remove' }));
    expect(screen.getByRole('img', { name: 'No embedded cover' })).toBeInTheDocument();
    expect(screen.getByText('Will be removed')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Restore' }));
    expect(screen.getByRole('img', { name: 'Embedded cover of a.flac' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Save changes' })).toBeDisabled();

    await user.click(screen.getByRole('button', { name: 'Remove' }));
    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(fake.previews).toEqual([
      { kind: 'single_file', file_id: 'f1', revision: 'rev-1', patch: { set: {}, clear: [], cover: '' } },
    ]));
  });

  it('refuses images that are not JPEG or PNG and keeps the cover unchanged', async () => {
    const user = userEvent.setup({ applyAccept: false });
    const fake = createFakeEditor({ files: { f1: file } });
    open(fake);
    await screen.findByRole('textbox', { name: 'Title' });
    await user.upload(chooser(), new File(['GIF89a'], 'front.gif', { type: 'image/gif' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('Choose a JPEG or PNG image.');
    expect(screen.getByText('No changes yet')).toBeInTheDocument();
  });
});

describe('single file locks', () => {
  const open = (fake: FakeEditor) =>
    renderEditor(<EditorInspector request={{ mode: 'single', fileId: 'f1' }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);

  it('saves a lock at once with the locks the user saw, apart from the draft', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: { ...file, locked_fields: ['artwork'] } } });
    const update = vi.spyOn(fake.api, 'updateTagLocks');
    open(fake);
    await user.type(await screen.findByRole('textbox', { name: 'Title' }), '!');
    expect(screen.getByRole('button', { name: 'Unlock Cover' })).toHaveAttribute('aria-pressed', 'true');

    await user.click(screen.getByRole('button', { name: 'Lock Title' }));
    expect(await screen.findByRole('button', { name: 'Unlock Title' })).toHaveAttribute('aria-pressed', 'true');
    expect(update).toHaveBeenCalledWith({ file_id: 'f1', revision: 'rev-1', expected: ['artwork'], locked_fields: ['artwork', 'title'] });
    expect(screen.getByRole('textbox', { name: 'Title' })).toHaveValue('Intro!');
    expect(screen.getByRole('textbox', { name: 'Title' })).toBeEnabled();
    expect(fake.previews).toEqual([]);

    await user.click(screen.getByRole('button', { name: 'Unlock Cover' }));
    expect(await screen.findByRole('button', { name: 'Lock Cover' })).toHaveAttribute('aria-pressed', 'false');
    expect(update).toHaveBeenLastCalledWith({ file_id: 'f1', revision: 'rev-1', expected: ['artwork', 'title'], locked_fields: ['title'] });
  });

  it('keeps the shown locks and offers a reload when the locks changed elsewhere', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: file } });
    vi.spyOn(fake.api, 'updateTagLocks').mockRejectedValueOnce(new ApiError(409, 'refinement_changed', 'changed'));
    open(fake);
    await user.click(await screen.findByRole('button', { name: 'Lock Album' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('The file or its locks changed elsewhere.');
    expect(screen.getByRole('button', { name: 'Lock Album' })).toHaveAttribute('aria-pressed', 'false');
    await user.click(screen.getByRole('button', { name: 'Reload file' }));
    await waitFor(() => expect(screen.queryByRole('alert')).not.toBeInTheDocument());
  });
});

describe('single file draft memory', () => {
  const open = (fake: ReturnType<typeof createFakeEditor>) =>
    renderEditor(<EditorInspector request={{ mode: 'single', fileId: 'f1' }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);

  it('brings unsaved edits back when the same file is opened again and sends nothing while it is closed', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: file } });
    const first = open(fake);
    await user.type(await screen.findByRole('textbox', { name: 'Title' }), '!');
    await user.click(screen.getByRole('button', { name: 'Clear Artist' }));
    first.unmount();
    expect(fake.previews).toEqual([]);

    open(fake);
    expect(await screen.findByRole('textbox', { name: 'Title' })).toHaveValue('Intro!');
    expect(screen.getByRole('textbox', { name: 'Artist' })).toHaveValue('');
    expect(screen.getByText('Will be removed · was Band')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Save changes' })).toBeEnabled();
    expect(screen.getByText('2 changes')).toBeInTheDocument();
    expect(fake.previews).toEqual([]);

    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(fake.previews).toEqual([
      { kind: 'single_file', file_id: 'f1', revision: 'rev-1', patch: { set: { title: 'Intro!' }, clear: ['artist'] } },
    ]));
  });

  it('keeps the drafts of different files apart', async () => {
    const user = userEvent.setup();
    const other: EditorFile = { ...file, file_id: 'f2', path: 'Inbox/b.flac', tags: { title: 'Second' } };
    const fake = createFakeEditor({ files: { f1: file, f2: other } });
    const first = open(fake);
    await user.type(await screen.findByRole('textbox', { name: 'Title' }), '!');
    first.unmount();

    renderEditor(<EditorInspector request={{ mode: 'single', fileId: 'f2' }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);
    expect(await screen.findByRole('textbox', { name: 'Title' })).toHaveValue('Second');
    expect(screen.getByRole('button', { name: 'Save changes' })).toBeDisabled();
  });

  it('forgets the draft when the user discards it', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: file } });
    const first = open(fake);
    await user.type(await screen.findByRole('textbox', { name: 'Title' }), '!');
    await user.click(screen.getByRole('button', { name: 'Discard' }));
    expect(recallDraft('f1')).toBeUndefined();
    first.unmount();

    open(fake);
    expect(await screen.findByRole('textbox', { name: 'Title' })).toHaveValue('Intro');
    expect(screen.getByText('No changes yet')).toBeInTheDocument();
  });

  it('forgets the draft once the save is accepted', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: file } });
    const first = open(fake);
    await user.type(await screen.findByRole('textbox', { name: 'Title' }), '!');
    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(fake.confirmations).toHaveLength(1));
    expect(recallDraft('f1')).toBeUndefined();
    first.unmount();

    open(fake);
    expect(await screen.findByRole('textbox', { name: 'Title' })).toHaveValue('Intro');
  });

  it('keeps the draft when the save fails so the user can try again', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ files: { f1: file }, previewError: new ApiError(500, 'internal', 'internal') });
    const first = open(fake);
    await user.type(await screen.findByRole('textbox', { name: 'Title' }), '!');
    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    await screen.findByRole('alert');
    first.unmount();

    open(fake);
    expect(await screen.findByRole('textbox', { name: 'Title' })).toHaveValue('Intro!');
  });

  it('does not replay a draft typed against an older revision and says the file changed', async () => {
    const user = userEvent.setup();
    const first = open(createFakeEditor({ files: { f1: file } }));
    await user.type(await screen.findByRole('textbox', { name: 'Title' }), '!');
    first.unmount();

    const changed = createFakeEditor({ files: { f1: { ...file, revision: 'rev-2', tags: { ...file.tags, title: 'Renamed outside' } } } });
    open(changed);
    expect(await screen.findByRole('alert')).toHaveTextContent('The file changed after it was opened');
    expect(screen.getByRole('textbox', { name: 'Title' })).toHaveValue('Renamed outside');
    expect(screen.getByRole('button', { name: 'Save changes' })).toBeDisabled();
    expect(recallDraft('f1')).toBeUndefined();

    await user.type(screen.getByRole('textbox', { name: 'Title' }), '?');
    await user.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(changed.previews).toEqual([
      { kind: 'single_file', file_id: 'f1', revision: 'rev-2', patch: { set: { title: 'Renamed outside?' }, clear: [] } },
    ]));
  });

  it('shows a revert button on changed fields only', async () => {
    const user = userEvent.setup();
    open(createFakeEditor({ files: { f1: file } }));
    const title = await screen.findByRole('textbox', { name: 'Title' });
    expect(screen.queryAllByRole('button', { name: /^Undo changes to/ })).toHaveLength(0);

    await user.type(title, '!');
    expect(screen.getAllByRole('button', { name: /^Undo changes to/ })).toHaveLength(1);
    await user.click(screen.getByRole('button', { name: 'Undo changes to Title' }));
    expect(title).toHaveValue('Intro');
    expect(screen.queryAllByRole('button', { name: /^Undo changes to/ })).toHaveLength(0);
    expect(recallDraft('f1')).toBeUndefined();
  });

  it('remembers a bounded number of files and drops the least recently edited one first', () => {
    for (let index = 0; index <= MAX_REMEMBERED_DRAFTS; index += 1) {
      rememberDraft(`file-${index}`, 'rev', { title: { kind: 'set', text: 'x' } });
    }
    expect(recallDraft('file-0')).toBeUndefined();
    expect(recallDraft('file-1')).toBeDefined();
    expect(recallDraft(`file-${MAX_REMEMBERED_DRAFTS}`)).toBeDefined();
    rememberDraft('file-1', 'rev', {});
    expect(recallDraft('file-1')).toBeUndefined();
  });
});

describe('bulk editor', () => {
  const records = [
    makeRecord('a', { album: 'Blue Train', artist: 'Coltrane', track: 1 }),
    makeRecord('b', { album: 'Blue Train', artist: 'Coltrane' }),
    makeRecord('c', { album: 'Other', artist: 'Coltrane' }),
    makeRecord('gone', {}, 'removed'),
  ];

  it('sends only the fields set to Set or Clear after a review with the server counts', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({
      records,
      preview: () => ({
        confirmation_id: '22222222-2222-4222-8222-222222222222',
        selected_count: 4,
        target_count: 3,
        matched_count: 0,
        unavailable_file_ids: ['gone'],
        field_counts: [
          { field: 'album', count: 3, replaced_count: 3 },
          { field: 'date', count: 3, replaced_count: 0 },
        ],
      }),
    });
    const onSubmitted = vi.fn();
    renderEditor(<EditorInspector request={{ mode: 'bulk', fileIds: ['a', 'b', 'c', 'gone'] }} onClose={() => undefined} onSubmitted={onSubmitted} />, fake);

    expect(await screen.findByText('4 files · 1 unavailable will be skipped')).toBeInTheDocument();
    expect(await screen.findByText('2 different values')).toBeInTheDocument();
    const review = screen.getByRole('button', { name: /Review/ });
    expect(review).toBeDisabled();
    expect(screen.getByText('Fields set to Keep stay as they are in each file.')).toBeInTheDocument();

    const album = screen.getByText('Album').closest('li')!;
    await user.click(within(album).getByText('Set'));
    expect(review).toBeDisabled();
    await user.type(within(album).getByRole('textbox', { name: 'New value for Album' }), 'Blue Train');
    const date = screen.getByText('Date').closest('li')!;
    await user.click(within(date).getByText('Clear'));
    await user.click(screen.getByRole('button', { name: 'Review 2 changes' }));

    expect(await screen.findByText('3 files will be edited')).toBeInTheDocument();
    expect(screen.getByText('1 unavailable file is skipped')).toBeInTheDocument();
    expect(screen.getByText('Set to “Blue Train”')).toBeInTheDocument();
    expect(screen.getByText('→ 3 files · existing value changed or removed in 3 files')).toBeInTheDocument();
    expect(fake.previews).toEqual([{ kind: 'bulk_patch', file_ids: ['a', 'b', 'c', 'gone'], patch: { set: { album: 'Blue Train' }, clear: ['date'] } }]);

    await user.click(screen.getByRole('button', { name: 'Start edit job' }));
    await waitFor(() => expect(onSubmitted).toHaveBeenCalled());
    expect(fake.confirmations).toEqual(['22222222-2222-4222-8222-222222222222']);
  });

  it('returns from the review to the form without losing the choices', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ records });
    renderEditor(<EditorInspector request={{ mode: 'bulk', fileIds: ['a', 'b'] }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);
    const album = (await screen.findByText('Album')).closest('li')!;
    await user.click(within(album).getByText('Set'));
    await user.type(within(album).getByRole('textbox'), 'X');
    await user.click(screen.getByRole('button', { name: 'Review 1 change' }));
    await user.click(await screen.findByRole('button', { name: 'Back' }));
    expect(within(screen.getByText('Album').closest('li')!).getByRole('textbox')).toHaveValue('X');
  });
});

describe('release match', () => {
  const rememberKey = 'musicdrawer:remember-job-configuration:refine';
  beforeEach(() => localStorage.removeItem(rememberKey));

  const release: EditorRelease = {
    revision: 'rel-1',
    release: { source: 'musicbrainz', id: RELEASE_ID, title: 'Blue Train', artist: 'John Coltrane', date: '1958' },
    tracks: [
      { title: 'Blue Train', track: 1, disc: 1 },
      { title: 'Locomotion', track: 3, disc: 1 },
    ],
  };
  const records = [
    makeRecord('a', { title: 'Blue Train', track: 1, album: 'Old Album' }),
    makeRecord('b', { title: 'Locomotion', track: 3, album: 'Old Album' }),
    makeRecord('c', { title: 'Mystery', track: 7 }),
  ];

  function open(fake: FakeEditor, onSubmitted = vi.fn(), fileIds = ['a', 'b', 'c']) {
    return renderEditor(<EditorInspector request={{ mode: 'release', fileIds }} onClose={() => undefined} onSubmitted={onSubmitted} />, fake);
  }

  async function reachFieldsStep(user: ReturnType<typeof userEvent.setup>, onSubmitted = vi.fn()) {
    const fake = createFakeEditor({
      records,
      releases: { [`musicbrainz:${RELEASE_ID}`]: release },
      preview: (request) => ({
        confirmation_id: '33333333-3333-4333-8333-333333333333',
        selected_count: request.kind === 'release' ? request.file_ids.length : 0,
        target_count: request.kind === 'release' ? request.file_ids.length : 0,
        matched_count: 2,
        unavailable_file_ids: [],
        field_counts: [{ field: 'album', count: request.kind === 'release' ? request.file_ids.length : 0, replaced_count: 2 }],
      }),
    });
    open(fake, onSubmitted);
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Blue Train' }));
    const next = screen.getByRole('button', { name: 'Next' });
    await waitFor(() => expect(next).toBeEnabled());
    await user.click(next);
    return fake;
  }

  it('counts a suggested matching only after it is confirmed, while release-level fields stay available', async () => {
    const user = userEvent.setup();
    await reachFieldsStep(user);
    expect(await screen.findByText('0 of 3 files matched')).toBeInTheDocument();
    expect(screen.getByText('2 suggested matches need your confirmation.')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Next' })).toBeEnabled();
    await user.click(screen.getByRole('button', { name: 'Accept all suggestions' }));
    expect(screen.getByText('2 of 3 files matched')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Next' })).toBeEnabled();
  });

  it('repeats keyword searches and reviews only the release fetched with the current cache choice', async () => {
    const user = userEvent.setup();
    const fake = createFakeEditor({ records, releases: { [`musicbrainz:${RELEASE_ID}`]: release } });
    const search = vi.spyOn(fake.api, 'searchReleases');
    const detail = vi.spyOn(fake.api, 'getRelease').mockImplementation(async (_source, _id, preferCache) => ({
      ...release,
      revision: preferCache ? release.revision : `fresh-${detail.mock.calls.length}`,
    }));
    renderEditor(<EditorInspector request={{ mode: 'release', fileIds: ['a', 'b', 'c'] }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);

    const cache = await screen.findByRole('checkbox', { name: 'Prefer cached source data' });
    expect(cache).toBeChecked();
    const searchButton = screen.getByRole('button', { name: 'Search' });
    await user.click(searchButton);
    await screen.findByRole('button', { name: 'Use Blue Train' });
    await user.click(searchButton);
    await user.click(await screen.findByRole('button', { name: 'Use Blue Train' }));
    expect(search).toHaveBeenCalledTimes(2);
    expect(search.mock.calls.map(([params]) => params)).toEqual([
      { source: 'musicbrainz', kind: 'album', q: 'Old Album' },
      { source: 'musicbrainz', kind: 'album', q: 'Old Album' },
    ]);

    const next = screen.getByRole('button', { name: 'Next' });
    await waitFor(() => expect(next).toBeEnabled());
    for (const count of [2, 3, 4]) {
      await user.click(cache);
      await waitFor(() => expect(detail).toHaveBeenCalledTimes(count));
      await waitFor(() => expect(next).toBeEnabled());
    }
    expect(detail.mock.calls.map(([, , preferCache]) => preferCache)).toEqual([true, false, true, false]);
    await user.click(next);
    await user.click(screen.getByRole('button', { name: 'Next' }));
    await user.click(screen.getByRole('button', { name: 'Apply to all 3 selected files' }));
    await waitFor(() => expect(fake.previews[0]).toMatchObject({
      kind: 'release', prefer_cache: false, release: { revision: 'fresh-4' },
    }));
  });

  it('loads the full opening selection and keeps the remember switch off after reopening', async () => {
    const user = userEvent.setup();
    const getJobConfiguration = vi.fn<NonNullable<FakeEditorState['getJobConfiguration']>>(
      async () => ({ config: { kind: 'refine', prefer_cache: false } }),
    );
    const fake = createFakeEditor({ records, releases: { [`musicbrainz:${RELEASE_ID}`]: release }, getJobConfiguration });
    const detail = vi.spyOn(fake.api, 'getRelease');
    const confirm = vi.spyOn(fake.api, 'confirmRefinement');
    const rememberLabel = appI18n.t('newJob.rememberConfiguration');
    const onSubmitted = vi.fn();
    const opened = open(fake, onSubmitted);

    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Blue Train' }));
    const next = screen.getByRole('button', { name: 'Next' });
    await waitFor(() => expect(next).toBeEnabled());
    expect(detail.mock.calls.map(([, , preferCache]) => preferCache)).toEqual([false]);
    await user.click(next);
    await user.click(await screen.findByRole('button', { name: 'Accept all suggestions' }));
    await user.click(screen.getByRole('button', { name: 'Next' }));
    await user.click(screen.getByRole('button', { name: 'Apply to 2 matched files' }));
    expect(fake.previews[0]).toMatchObject({ prefer_cache: false, file_ids: ['a', 'b'] });
    const remember = await screen.findByRole('switch', { name: rememberLabel });
    expect(remember).toBeChecked();
    await user.click(remember);
    expect(localStorage.getItem(rememberKey)).toBe('false');
    await user.click(screen.getByRole('button', { name: 'Start edit job' }));
    await waitFor(() => expect(onSubmitted).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledExactlyOnceWith('11111111-1111-4111-8111-111111111111', false);

    opened.unmount();
    open(fake);
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Blue Train' }));
    const reopenedNext = screen.getByRole('button', { name: 'Next' });
    await waitFor(() => expect(reopenedNext).toBeEnabled());
    expect(detail.mock.calls.map(([, , preferCache]) => preferCache)).toEqual([false, false]);
    await user.click(reopenedNext);
    await user.click(screen.getByRole('button', { name: 'Next' }));
    await user.click(screen.getByRole('button', { name: 'Apply to all 3 selected files' }));
    expect(await screen.findByRole('switch', { name: rememberLabel })).not.toBeChecked();
    expect(getJobConfiguration.mock.calls.map(([request]) => request)).toEqual([
      { kind: 'refine', selection: { mode: 'files', ids: ['a', 'b', 'c'] } },
      { kind: 'refine', selection: { mode: 'files', ids: ['a', 'b', 'c'] } },
    ]);
  });

  it('keeps the chosen cache value and release when the saved preference arrives late', async () => {
    const user = userEvent.setup();
    let finishLoading: (response: { config: { kind: 'refine'; prefer_cache: boolean } }) => void = () => undefined;
    const getJobConfiguration: NonNullable<FakeEditorState['getJobConfiguration']> = () =>
      new Promise((resolve) => { finishLoading = resolve; });
    const fake = createFakeEditor({ records, releases: { [`musicbrainz:${RELEASE_ID}`]: release }, getJobConfiguration });
    const detail = vi.spyOn(fake.api, 'getRelease');
    open(fake);

    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Blue Train' }));
    expect(detail).not.toHaveBeenCalled();
    const cache = screen.getByRole('checkbox', { name: 'Prefer cached source data' });
    await user.click(cache);
    const next = screen.getByRole('button', { name: 'Next' });
    await waitFor(() => expect(next).toBeEnabled());
    await act(async () => finishLoading({ config: { kind: 'refine', prefer_cache: true } }));
    expect(cache).not.toBeChecked();
    expect(detail.mock.calls.map(([, , preferCache]) => preferCache)).toEqual([false]);
    expect(next).toBeEnabled();
  });

  it('reports a changed selection and falls back to the default cache choice', async () => {
    const user = userEvent.setup();
    const getJobConfiguration = vi.fn<NonNullable<FakeEditorState['getJobConfiguration']>>(async () => {
      throw new ApiError(409, 'selection_changed', 'changed');
    });
    const fake = createFakeEditor({ records, releases: { [`musicbrainz:${RELEASE_ID}`]: release }, getJobConfiguration });
    const detail = vi.spyOn(fake.api, 'getRelease');
    open(fake, undefined, ['a', 'b', 'missing']);

    expect(await screen.findByRole('alert')).toHaveTextContent(appI18n.t('newJob.configurationLoadFailed'));
    expect(getJobConfiguration.mock.calls[0]?.[0]).toEqual({
      kind: 'refine', selection: { mode: 'files', ids: ['a', 'b', 'missing'] },
    });
    expect(screen.getByRole('checkbox', { name: 'Prefer cached source data' })).toBeChecked();
    await user.click(screen.getByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Blue Train' }));
    await waitFor(() => expect(screen.getByRole('button', { name: 'Next' })).toBeEnabled());
    expect(detail.mock.calls.map(([, , preferCache]) => preferCache)).toEqual([true]);
  });

  it('offers two explicit scopes with per-field reach and sends the chosen one', async () => {
    const user = userEvent.setup();
    const onSubmitted = vi.fn();
    const fake = await reachFieldsStep(user, onSubmitted);
    const confirm = vi.spyOn(fake.api, 'confirmRefinement');
    await user.click(await screen.findByRole('button', { name: 'Accept all suggestions' }));
    await user.click(screen.getByRole('button', { name: 'Next' }));

    const album = (await screen.findByRole('checkbox', { name: 'Album: Blue Train' })).closest('li')!;
    expect(within(album).getByText('Apply to matched files: → 2 files · replaces 2 values')).toBeInTheDocument();
    expect(within(album).getByText('Apply to all selected files: → 3 files · replaces 2 values')).toBeInTheDocument();
    expect(screen.getByText('1 unmatched file receives release fields only')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Apply to 2 matched files' })).toBeEnabled();
    expect(screen.getByRole('button', { name: 'Apply to all 3 selected files' })).toBeEnabled();

    await user.click(screen.getByRole('button', { name: 'Apply to 2 matched files' }));
    expect(await screen.findByText('Applies to 2 matched files.')).toBeInTheDocument();
    expect(screen.getByText('2 files will be edited')).toBeInTheDocument();
    expect(screen.getByText('→ 2 files · existing value changed or removed in 2 files')).toBeInTheDocument();
    const request = fake.previews[0]!;
    expect(request).toMatchObject({
      kind: 'release',
      prefer_cache: true,
      file_ids: ['a', 'b'],
      scope: 'matched',
      release: { source: 'musicbrainz', id: RELEASE_ID, revision: 'rel-1' },
      matches: [
        { file_id: 'a', track_index: 0 },
        { file_id: 'b', track_index: 1 },
      ],
    });
    expect(request.kind === 'release' && request.fields).toEqual(['album', 'album_artist', 'date', 'release_id']);

    await user.click(screen.getByRole('button', { name: 'Start edit job' }));
    await waitFor(() => expect(onSubmitted).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledExactlyOnceWith('33333333-3333-4333-8333-333333333333', true);
  });

  it('applies the release fields to every selected file when no track matches', async () => {
    const user = userEvent.setup();
    const onSubmitted = vi.fn();
    const unmatched = [
      makeRecord('a', { title: 'Mystery', track: 7, album: 'Old Album', album_artist: 'Old Artist' }),
      makeRecord('b', { title: 'Unknown', track: 8, album: 'Old Album' }),
      makeRecord('c', { title: 'Other', track: 9 }),
    ];
    const fake = createFakeEditor({
      records: unmatched,
      releases: { [`musicbrainz:${RELEASE_ID}`]: release },
      preview: (request) => ({
        confirmation_id: '44444444-4444-4444-8444-444444444444',
        selected_count: request.kind === 'release' ? request.file_ids.length : 0,
        target_count: request.kind === 'release' ? request.file_ids.length : 0,
        matched_count: 0,
        unavailable_file_ids: [],
        field_counts: [
          { field: 'album', count: 3, replaced_count: 2 },
          { field: 'album_artist', count: 3, replaced_count: 1 },
          { field: 'date', count: 3, replaced_count: 0 },
          { field: 'release_id', count: 3, replaced_count: 0 },
        ],
      }),
    });
    renderEditor(<EditorInspector request={{ mode: 'release', fileIds: ['a', 'b', 'c'] }} onClose={() => undefined} onSubmitted={onSubmitted} />, fake);
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: 'Use Blue Train' }));
    const next = screen.getByRole('button', { name: 'Next' });
    await waitFor(() => expect(next).toBeEnabled());
    await user.click(next);

    expect(await screen.findByText('0 of 3 files matched')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Next' })).toBeEnabled();
    await user.click(screen.getByRole('button', { name: 'Next' }));

    const album = (await screen.findByRole('checkbox', { name: 'Album: Blue Train' })).closest('li')!;
    expect(within(album).getByText('Apply to all selected files: → 3 files · replaces 2 values')).toBeInTheDocument();
    expect(within(album).queryByText(/Apply to matched files/)).not.toBeInTheDocument();
    expect(screen.queryByRole('heading', { name: 'Track fields' })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /matched file/ })).not.toBeInTheDocument();
    expect(screen.getByText('3 unmatched files receive release fields only')).toBeInTheDocument();
    const applyAll = screen.getByRole('button', { name: 'Apply to all 3 selected files' });
    expect(applyAll).toBeEnabled();

    for (const name of ['Album: Blue Train', 'Album artist: John Coltrane', 'Date: 1958', 'MusicBrainz release ID: ' + RELEASE_ID]) {
      await user.click(screen.getByRole('checkbox', { name }));
    }
    expect(applyAll).toBeDisabled();
    await user.click(screen.getByRole('checkbox', { name: 'Date: 1958' }));
    expect(applyAll).toBeEnabled();

    await user.click(applyAll);
    expect(await screen.findByText('3 files will be edited')).toBeInTheDocument();
    expect(fake.previews).toEqual([
      {
        kind: 'release',
        prefer_cache: true,
        file_ids: ['a', 'b', 'c'],
        release: { source: 'musicbrainz', id: RELEASE_ID, revision: 'rel-1' },
        matches: [],
        scope: 'all',
        fields: ['date'],
      },
    ]);
    expect(screen.getByText('Applies to all 3 selected files. Unmatched files receive release fields only.')).toBeInTheDocument();
    expect(screen.getByText('→ 3 files · existing value changed or removed in 2 files')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Start edit job' }));
    await waitFor(() => expect(onSubmitted).toHaveBeenCalled());
    expect(fake.confirmations).toEqual(['44444444-4444-4444-8444-444444444444']);
  });

  it('keeps Next disabled with no match when the release provides no release-level field', async () => {
    const user = userEvent.setup();
    const bare: EditorRelease = { ...release, release: { ...release.release, title: '', artist: null, date: null, source: 'discogs' } };
    const fake = createFakeEditor({
      records,
      releases: { [`discogs:${RELEASE_ID}`]: bare },
      catalogs: ['discogs'],
    });
    renderEditor(<EditorInspector request={{ mode: 'release', fileIds: ['a'] }} onClose={() => undefined} onSubmitted={() => undefined} />, fake);
    await user.click(await screen.findByRole('button', { name: 'Search' }));
    await user.click(await screen.findByRole('button', { name: /^Use/ }));
    const next = screen.getByRole('button', { name: 'Next' });
    await waitFor(() => expect(next).toBeEnabled());
    await user.click(next);
    expect(await screen.findByText('0 of 1 files matched')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Next' })).toBeDisabled();
  });

  it('sends every selected file with the all scope and only the checked fields', async () => {
    const user = userEvent.setup();
    const fake = await reachFieldsStep(user);
    await user.click(await screen.findByRole('button', { name: 'Accept all suggestions' }));
    await user.click(screen.getByRole('button', { name: 'Next' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Date: 1958' }));
    await user.click(screen.getByRole('button', { name: 'Apply to all 3 selected files' }));
    await screen.findByText(/Applies to all 3 selected files/);
    const request = fake.previews[0]!;
    expect(request).toMatchObject({ kind: 'release', scope: 'all', file_ids: ['a', 'b', 'c'] });
    expect(request.kind === 'release' && request.fields).toEqual(['album', 'album_artist', 'release_id']);
  });
});
