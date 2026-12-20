import { describe, expect, it } from 'vitest';
import { bulkErrors, bulkPatch, changedFields as bulkChanged, emptyBulkDraft, withRow } from './bulkDraft';
import {
  applyPatch,
  changeCount,
  clearValue,
  coverMime,
  draftErrors,
  draftPatch,
  isDirty,
  removeCover,
  setCover,
  shownText,
  typeValue,
  undoCover,
  undoValue,
  withLyricEdits,
} from './fileDraft';
import { parseValue } from './fields';
import {
  confirmAll,
  confirmedMatches,
  duplicateTracks,
  fillInOrder,
  localAlbum,
  localTrack,
  releaseEvidence,
  releaseTrack,
  suggestMatches,
  suggestionCount,
  withMatch,
} from './matching';
import { fieldReach, providedFields } from './reach';
import { summarizeField } from './summary';
import type { EditorFile, EditorRelease, FileRecord } from './types';

const RECORDING = '3b8a4c1e-9f0d-4e2a-8b6c-1d2e3f4a5b6c';

function file(overrides: Partial<EditorFile> = {}): EditorFile {
  return {
    file_id: 'f1',
    path: 'Inbox/a.flac',
    revision: 'rev-1',
    tags: { title: 'Intro', artist: 'Band', album: 'Album', track: 1 },
    has_cover: false,
    ...overrides,
  };
}

function record(id: string, media: Partial<NonNullable<FileRecord['media']>> = {}, availability: FileRecord['availability'] = 'available'): FileRecord {
  return { id, path: `Inbox/${id}.flac`, revision: 1, availability, media: { has_cover: false, ...media } };
}

describe('parsing typed values', () => {
  it('accepts whole positive numbers and valid non-nil IDs only', () => {
    expect(parseValue('track', ' 7 ')).toEqual({ value: 7 });
    for (const bad of ['0', '-1', '1.5', 'abc', '4294967296']) expect(parseValue('disc', bad).error).toBe('number');
    expect(parseValue('recording_id', RECORDING.toUpperCase())).toEqual({ value: RECORDING });
    expect(parseValue('release_id', 'not-an-id').error).toBe('id');
    expect(parseValue('recording_id', '00000000-0000-0000-0000-000000000000').error).toBe('id');
    expect(parseValue('title', '   ').error).toBe('required');
  });

  it('keeps lyrics as typed, including surrounding spaces', () => {
    expect(parseValue('lyrics', ' line\n')).toEqual({ value: ' line\n' });
    expect(parseValue('title', ' Intro ')).toEqual({ value: 'Intro' });
  });
});

describe('single file draft', () => {
  it('sends only changed fields and drops edits that restore the stored value', () => {
    const f = file();
    let draft = typeValue(f, {}, 'title', 'Outro');
    draft = typeValue(f, draft, 'album', 'Album');
    draft = typeValue(f, draft, 'track', '2');
    expect(draftPatch(draft)).toEqual({ set: { title: 'Outro', track: 2 }, clear: [] });
    expect(shownText(f, draft, 'title')).toBe('Outro');
    expect(draftPatch(typeValue(f, draft, 'title', 'Intro'))).toEqual({ set: { track: 2 }, clear: [] });
    expect(draftPatch(undoValue(typeValue(f, {}, 'title', 'Outro'), 'title'))).toBeNull();
  });

  it('turns blank text into a clear only when the file stores a value', () => {
    const f = file();
    expect(draftPatch(typeValue(f, {}, 'title', ''))).toEqual({ set: {}, clear: ['title'] });
    expect(draftPatch(typeValue(f, {}, 'date', ''))).toBeNull();
    expect(draftPatch(clearValue(f, {}, 'artist'))).toEqual({ set: {}, clear: ['artist'] });
    expect(draftPatch(clearValue(f, {}, 'date'))).toBeNull();
  });

  it('sends a new cover as base64, an empty string to remove it, and nothing to keep it', () => {
    const withCover = file({ has_cover: true });
    const replaced = setCover({}, 'iVBORw0KGgoAAA');
    expect(draftPatch(replaced)).toEqual({ set: {}, clear: [], cover: 'iVBORw0KGgoAAA' });
    expect(draftPatch(removeCover(withCover, replaced))).toEqual({ set: {}, clear: [], cover: '' });
    expect(draftPatch(undoCover(replaced))).toBeNull();
    expect(draftPatch(typeValue(withCover, {}, 'title', 'Outro'))).not.toHaveProperty('cover');
  });

  it('drops a pending cover instead of removing one the file does not have', () => {
    const bare = file({ has_cover: false });
    expect(removeCover(bare, setCover({}, '/9j/AAA'))).toEqual({});
    expect(isDirty(removeCover(bare, {}))).toBe(false);
  });

  it('reads the image type from the base64 bytes', () => {
    expect(coverMime('/9j/4AAQ')).toBe('image/jpeg');
    expect(coverMime('iVBORw0KGgoAAAANS')).toBe('image/png');
    expect(coverMime('R0lGODlh')).toBeNull();
  });

  it('sends lyric edits with the patch and counts every change once', () => {
    const edit = { kind: 'lyrics', language: 'eng', text: 'line' };
    let draft = typeValue(file(), {}, 'title', 'Outro');
    draft = setCover(withLyricEdits(draft, [edit, { id: 'v1', kind: 'lyrics' }]), '/9j/AAA');
    expect(changeCount(draft)).toBe(4);
    expect(draftPatch(draft)).toEqual({ set: { title: 'Outro' }, clear: [], cover: '/9j/AAA', lyric_edits: [edit, { id: 'v1', kind: 'lyrics' }] });
    expect(withLyricEdits({ lyric_edits: [edit] }, [])).toEqual({});
  });

  it('blocks saving while a typed value is invalid and keeps the half-typed text visible', () => {
    const f = file();
    const draft = typeValue(f, {}, 'recording_id', '3b8a');
    expect(draftErrors(draft)).toEqual({ recording_id: 'id' });
    expect(draftPatch(draft)).toBeNull();
    expect(shownText(f, draft, 'recording_id')).toBe('3b8a');
  });

  it('shows the saved values while the job writes them', () => {
    const patch = { set: { title: 'Outro' }, clear: ['track' as const] };
    expect(applyPatch(file().tags, patch)).toMatchObject({ title: 'Outro', track: null, artist: 'Band' });
  });
});

describe('bulk draft', () => {
  it('keeps every field by default and produces no patch', () => {
    const draft = emptyBulkDraft();
    expect(bulkChanged(draft)).toEqual([]);
    expect(bulkPatch(draft)).toBeNull();
  });

  it('keeps unchosen fields out of the patch and requires a value for Set', () => {
    let draft = withRow(emptyBulkDraft(), 'album', { mode: 'set', text: 'Blue Train' });
    draft = withRow(draft, 'date', { mode: 'clear' });
    draft = withRow(draft, 'disc', { mode: 'set', text: '' });
    expect(bulkErrors(draft)).toEqual({ disc: 'required' });
    expect(bulkPatch(draft)).toBeNull();
    draft = withRow(draft, 'disc', { mode: 'keep' });
    expect(bulkPatch(draft)).toEqual({ set: { album: 'Blue Train' }, clear: ['date'] });
  });

  it('forgets a typed value while the field is back on Keep', () => {
    const draft = withRow(withRow(emptyBulkDraft(), 'album', { mode: 'set', text: 'X' }), 'album', { mode: 'keep' });
    expect(bulkPatch(draft)).toBeNull();
  });
});

describe('selection summaries', () => {
  const records = [record('a', { album: 'Blue Train', track: 1 }), record('b', { album: 'Blue Train' }), record('c', { album: 'Other' })];

  it('counts different and empty values', () => {
    expect(summarizeField(records, 'album')).toMatchObject({ kind: 'values', distinct: 2, empty: 0 });
    expect(summarizeField(records, 'track')).toMatchObject({ distinct: 1, empty: 2, sample: '1' });
    expect(summarizeField([records[0]!, records[1]!], 'album')).toMatchObject({ distinct: 1, sample: 'Blue Train' });
  });

  it('does not summarize fields a record does not carry', () => {
    expect(summarizeField(records, 'recording_id')).toEqual({ kind: 'unknown' });
    expect(summarizeField([record('a', { lyrics_bytes: 5 }), record('b')], 'lyrics')).toEqual({ kind: 'lyrics', withLyrics: 1, hasUnverified: false, total: 2 });
  });

  it('retains both valid lyric counts and unresolved lyric evidence', () => {
    const unknown = { lyrics_unknown: true, has_cover: false };
    expect(summarizeField([{ ...record('a'), media: unknown }], 'lyrics')).toEqual({
      kind: 'lyrics', withLyrics: 0, hasUnverified: true, total: 1,
    });
    expect(summarizeField([{ ...record('a'), media: { ...unknown, lyrics_bytes: 5 } }], 'lyrics')).toEqual({
      kind: 'lyrics', withLyrics: 1, hasUnverified: true, total: 1,
    });
  });
});

describe('release matching', () => {
  const release: EditorRelease = {
    revision: 'r1',
    release: { source: 'musicbrainz', id: RECORDING, title: 'Blue Train', artist: 'John Coltrane', date: '1958' },
    tracks: [
      { title: 'Blue Train', track: 1, disc: 1, recording_id: RECORDING },
      { title: 'Moment’s Notice', track: 2, disc: 1 },
      { title: 'Locomotion', track: 3, disc: 1 },
    ],
  };
  const records = [
    record('a', { title: 'blue train', track: 1, album: 'Blue Train', artist: 'John Coltrane' }),
    record('b', { title: 'Moments Notice', track: 2 }),
    record('c', { title: 'Unknown', track: 9 }),
  ];
  const locals = records.map(localTrack);
  const remotes = release.tracks.map(releaseTrack);

  it('suggests unique matches by evidence and leaves the rest unmatched', () => {
    const matches = suggestMatches(locals, remotes);
    expect(matches).toEqual({ a: { track: 0, confirmed: false }, b: { track: 1, confirmed: false } });
    expect(confirmedMatches(matches)).toEqual([]);
    expect(suggestionCount(matches)).toBe(2);
  });

  it('never matches two files to one track on its own', () => {
    const twin = [...locals, localTrack(record('d', { title: 'Blue Train' }))];
    expect(Object.keys(suggestMatches(twin, remotes))).toEqual(['b']);
  });

  it('counts a pairing only after the user confirms it', () => {
    let matches = suggestMatches(locals, remotes);
    matches = withMatch(matches, 'c', 2);
    expect(confirmedMatches(matches)).toEqual([['c', 2]]);
    matches = confirmAll(matches);
    expect(confirmedMatches(matches)).toHaveLength(3);
    expect(withMatch(matches, 'c', null).c).toBeUndefined();
  });

  it('detects tracks used twice and fills the rest in order as suggestions', () => {
    expect(duplicateTracks({ a: { track: 1, confirmed: true }, b: { track: 1, confirmed: false } })).toEqual(new Set([1]));
    const filled = fillInOrder(locals, { a: { track: 0, confirmed: true } }, 3);
    expect(filled).toEqual({ a: { track: 0, confirmed: true }, b: { track: 1, confirmed: false }, c: { track: 2, confirmed: false } });
  });

  it('explains why a release may fit', () => {
    expect(releaseEvidence(release.release, localAlbum(records), 3)).toEqual(['album', 'artist', 'track_count']);
  });
});

describe('release field reach', () => {
  const release: EditorRelease = {
    revision: 'r1',
    release: { source: 'musicbrainz', id: RECORDING, title: 'Blue Train', artist: 'John Coltrane', date: '1958' },
    tracks: [{ title: 'Blue Train', track: 1, disc: 1 }, { title: 'Locomotion', track: 3 }],
  };
  const records = [
    record('a', { album: 'Blue Train', title: 'Old' }),
    record('b', { album: 'Other' }),
    record('c', {}),
    record('d', { album: 'Other' }),
  ];
  const matches = { a: { track: 0, confirmed: true }, b: { track: 1, confirmed: true }, c: { track: 1, confirmed: false } };

  it('lists the fields the release and the matched tracks provide', () => {
    expect(providedFields(release, matches)).toEqual({ common: ['album', 'album_artist', 'date', 'release_id'], track: ['title', 'track', 'disc'] });
    expect(providedFields({ ...release, release: { ...release.release, source: 'discogs', artist: null } }, {}).common).toEqual(['album', 'date']);
  });

  it('counts release fields over matched files or over all files, and track fields over matched files only', () => {
    expect(fieldReach('album', 'matched', release, matches, records)).toEqual({ files: 2, replaces: 1 });
    expect(fieldReach('album', 'all', release, matches, records)).toEqual({ files: 4, replaces: 2 });
    expect(fieldReach('title', 'all', release, matches, records)).toEqual({ files: 2, replaces: 1 });
    expect(fieldReach('disc', 'all', release, matches, records)).toEqual({ files: 1, replaces: 0 });
  });
});
