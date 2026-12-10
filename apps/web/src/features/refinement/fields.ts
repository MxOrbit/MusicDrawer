import type { EditableTags, EditField } from '../../api/refinement';

export type FieldKind = 'text' | 'number' | 'multiline';

export interface FieldSpec {
  field: EditField;
  kind: FieldKind;
}

/** The fields of a single file, in the order the editor shows them. */
export const FILE_FIELDS: readonly FieldSpec[] = [
  { field: 'title', kind: 'text' },
  { field: 'artist', kind: 'text' },
  { field: 'album', kind: 'text' },
  { field: 'album_artist', kind: 'text' },
  { field: 'date', kind: 'text' },
  { field: 'track', kind: 'number' },
  { field: 'disc', kind: 'number' },
  { field: 'recording_id', kind: 'text' },
  { field: 'release_id', kind: 'text' },
  { field: 'lyrics', kind: 'multiline' },
];

/** Fields that usually hold the same value for every track of an album. */
export const ALBUM_FIELDS: readonly FieldSpec[] = [
  { field: 'album', kind: 'text' },
  { field: 'album_artist', kind: 'text' },
  { field: 'artist', kind: 'text' },
  { field: 'date', kind: 'text' },
  { field: 'disc', kind: 'number' },
  { field: 'release_id', kind: 'text' },
];

/** Fields a chosen release can supply. Lyrics are never taken from a catalog. */
export const RELEASE_FIELDS: readonly EditField[] = [
  'title',
  'artist',
  'album',
  'album_artist',
  'date',
  'track',
  'disc',
  'recording_id',
  'release_id',
];

export function fieldKind(field: EditField): FieldKind {
  return FILE_FIELDS.find((spec) => spec.field === field)?.kind ?? 'text';
}

export type TagValue = string | number;

/** Reads a tag, treating blank text and a missing number alike as no value. */
export function tagValue(tags: EditableTags, field: EditField): TagValue | null {
  const value = tags[field];
  return value === null || value === undefined || value === '' ? null : value;
}

/** Adds one value to a sparse patch. */
export function withTagValue(tags: EditableTags, field: EditField, value: TagValue): EditableTags {
  return { ...tags, [field]: fieldKind(field) === 'number' ? Number(value) : String(value) };
}

export function parsePositiveInteger(text: string): number | null {
  const trimmed = text.trim();
  if (!/^\d+$/.test(trimmed)) {
    return null;
  }
  const value = Number(trimmed);
  return Number.isSafeInteger(value) && value > 0 && value <= 0xffffffff ? value : null;
}
