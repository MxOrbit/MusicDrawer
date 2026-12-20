import type { EditableTags, EditField } from './types';

export type FieldKind = 'text' | 'number' | 'id' | 'multiline';

/** The fields of a single file in the order the editor shows them. */
export const FILE_FIELDS: readonly EditField[] = [
  'title',
  'artist',
  'album',
  'album_artist',
  'date',
  'track',
  'disc',
  'genre',
  'composer',
  'lyricist',
  'conductor',
  'isrc',
  'publisher',
  'copyright',
  'recording_id',
  'release_id',
  'lyrics',
];

/** Fields that belong to one track. Bulk edit keeps them behind a disclosure. */
export const TRACK_FIELDS: readonly EditField[] = ['title', 'track', 'recording_id', 'release_id', 'lyrics'];

/** Release-level fields. A release applies them to every file, matched or not. */
export const RELEASE_COMMON_FIELDS: readonly EditField[] = ['album', 'album_artist', 'date', 'release_id'];

/** Fields a release track supplies. They only reach files that are matched to that track. */
export const RELEASE_TRACK_FIELDS: readonly EditField[] = ['title', 'artist', 'track', 'disc', 'recording_id', 'lyrics'];

const KINDS: Record<EditField, FieldKind> = {
  title: 'text',
  artist: 'text',
  album: 'text',
  album_artist: 'text',
  date: 'text',
  track: 'number',
  disc: 'number',
  genre: 'text',
  composer: 'text',
  lyricist: 'text',
  conductor: 'text',
  isrc: 'text',
  publisher: 'text',
  copyright: 'text',
  recording_id: 'id',
  release_id: 'id',
  lyrics: 'multiline',
};

export function fieldKind(field: EditField): FieldKind {
  return KINDS[field];
}

export type FieldValue = string | number;

/** Why a typed value cannot be saved. */
export type FieldError = 'required' | 'number' | 'id';

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const NIL_UUID = '00000000-0000-0000-0000-000000000000';

/** Reads a stored tag. Blank text and a missing number both mean the tag is empty. */
export function storedValue(tags: EditableTags, field: EditField): FieldValue | null {
  const value = tags[field];
  if (value === null || value === undefined) {
    return null;
  }
  if (typeof value === 'string' && value.trim() === '') {
    return null;
  }
  return value;
}

/** Text a tag is shown as in an input. */
export function displayText(value: FieldValue | null): string {
  return value === null ? '' : String(value);
}

export type ParsedValue = { value: FieldValue; error?: undefined } | { value?: undefined; error: FieldError };

/** Turns typed text into the value the server accepts, or says why it cannot. */
export function parseValue(field: EditField, text: string): ParsedValue {
  const trimmed = text.trim();
  if (trimmed === '') {
    return { error: 'required' };
  }
  switch (fieldKind(field)) {
    case 'number': {
      const value = Number(trimmed);
      const valid = /^\d+$/.test(trimmed) && Number.isSafeInteger(value) && value > 0 && value <= 0xffffffff;
      return valid ? { value } : { error: 'number' };
    }
    case 'id':
      return UUID.test(trimmed) && trimmed !== NIL_UUID ? { value: trimmed.toLowerCase() } : { error: 'id' };
    case 'multiline':
      return { value: text };
    default:
      return { value: trimmed };
  }
}

/** A sparse tag set holding one more value. */
export function withValue(tags: EditableTags, field: EditField, value: FieldValue): EditableTags {
  return { ...tags, [field]: value };
}
