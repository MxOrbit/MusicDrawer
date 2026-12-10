import { describe, expect, it } from 'vitest';
import { normalizeFile } from '../../api/refinement';
import { makeRefinementFile } from '../../test/fakeApi';
import { editMany, effectiveValue, sharedChange, sharedValue, toRefinementEdit, withEdit, withFileEdits, type EditsByPath } from './edits';

const file = normalizeFile(
  makeRefinementFile('Inbox/a.flac', { title: 'Old title', artist: 'Band', album: null, track: 3, disc: null }, { lyrics_bytes: 120 }),
);

describe('normalizeFile', () => {
  it('turns tags the API leaves out or sends as null into empty values', () => {
    expect(file.tags).toEqual({
      title: 'Old title',
      artist: 'Band',
      album: '',
      album_artist: '',
      date: '',
      recording_id: '',
      release_id: '',
      lyrics: null,
      track: 3,
      disc: null,
    });
  });
});

describe('withEdit', () => {
  it('drops an edit that restores the stored value and one that clears an empty field', () => {
    expect(withEdit(file, {}, 'title', { kind: 'set', value: 'Old title' })).toEqual({});
    const typing = withEdit(file, {}, 'title', { kind: 'set', value: 'Old title ' });
    expect(effectiveValue(file, typing, 'title')).toBe('Old title ');
    expect(toRefinementEdit(file, typing)).toBeNull();
    expect(withEdit(file, {}, 'album', { kind: 'clear' })).toEqual({});
    expect(withEdit(file, { title: { kind: 'set', value: 'New' } }, 'title', null)).toEqual({});
  });

  it('turns blank text into a removal only when the file stores something', () => {
    expect(withEdit(file, {}, 'title', { kind: 'set', value: '   ' })).toEqual({ title: { kind: 'clear' } });
    expect(withEdit(file, {}, 'album', { kind: 'set', value: '' })).toEqual({});
  });

  it('can remove lyrics that exist only as a size', () => {
    expect(withEdit(file, {}, 'lyrics', { kind: 'clear' })).toEqual({ lyrics: { kind: 'clear' } });
  });
});

describe('toRefinementEdit', () => {
  it('sends only the changed non-empty values and lists removals separately', () => {
    const edits = withFileEdits({}, file.path, {
      title: { kind: 'set', value: '  New title ' },
      track: { kind: 'set', value: 4 },
      artist: { kind: 'clear' },
    });
    expect(toRefinementEdit(file, edits[file.path] ?? {})).toEqual({
      path: 'Inbox/a.flac',
      revision: 'rev-Inbox/a.flac',
      set: { title: 'New title', track: 4 },
      clear: ['artist'],
    });
  });

  it('omits set and clear when they are empty and returns null without changes', () => {
    const removal = toRefinementEdit(file, { artist: { kind: 'clear' } });
    expect(removal).toEqual({ path: file.path, revision: file.revision, clear: ['artist'] });
    expect(removal).not.toHaveProperty('set');
    expect(toRefinementEdit(file, {})).toBeNull();
  });
});

describe('shared edits', () => {
  const other = normalizeFile(makeRefinementFile('Inbox/b.flac', { title: 'B', album: 'Same', artist: 'Band' }));
  const third = normalizeFile(makeRefinementFile('Inbox/c.flac', { title: 'C', album: 'Same', artist: 'Other' }));

  it('reports a value only when every file agrees', () => {
    expect(sharedValue([other, third], {}, 'album')).toBe('Same');
    expect(sharedValue([other, third], {}, 'artist')).toBeUndefined();
    expect(sharedValue([file, other], {}, 'album')).toBeUndefined();
    expect(sharedValue([], {}, 'album')).toBeNull();
  });

  it('applies one edit to all files and keeps the other files untouched', () => {
    const edits = editMany([other, third], {}, 'artist', { kind: 'set', value: 'Band' });
    expect(Object.keys(edits)).toEqual([third.path]);
    expect(sharedValue([other, third], edits, 'artist')).toBe('Band');
    expect(effectiveValue(third, edits[third.path] ?? {}, 'artist')).toBe('Band');
    expect(sharedChange([other, third], edits, 'artist')).toBe('mixed');
    expect(sharedChange([third], edits, 'artist')).toBe('set');
    expect(editMany([other, third], edits, 'artist', null)).toEqual({});
  });

  it('keeps removals as one change across files', () => {
    const edits: EditsByPath = editMany([other, third], {}, 'album', { kind: 'clear' });
    expect(sharedChange([other, third], edits, 'album')).toBe('clear');
  });
});
