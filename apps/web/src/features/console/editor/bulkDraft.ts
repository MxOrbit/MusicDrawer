import { parseValue, withValue, type FieldError } from './fields';
import type { EditableTags, EditField, TagPatch } from './types';

export type BulkMode = 'keep' | 'set' | 'clear';

export interface BulkRow {
  mode: BulkMode;
  /** The value typed for Set. */
  text: string;
}

/** One row per field. Every field starts at Keep, so nothing changes unless the user chooses it. */
export type BulkDraft = Readonly<Record<EditField, BulkRow>>;

export const BULK_FIELDS: readonly EditField[] = [
  'album',
  'album_artist',
  'artist',
  'date',
  'disc',
  'title',
  'track',
  'recording_id',
  'release_id',
  'lyrics',
];

const KEEP: BulkRow = { mode: 'keep', text: '' };

export function emptyBulkDraft(): BulkDraft {
  return Object.fromEntries(BULK_FIELDS.map((field) => [field, KEEP])) as Record<EditField, BulkRow>;
}

export function withRow(draft: BulkDraft, field: EditField, row: Partial<BulkRow>): BulkDraft {
  return { ...draft, [field]: { ...draft[field], ...row } };
}

/** Fields the user chose to set or clear, in display order. */
export function changedFields(draft: BulkDraft): EditField[] {
  return BULK_FIELDS.filter((field) => draft[field].mode !== 'keep');
}

/** An empty Set is invalid. Clearing needs the explicit Clear choice. */
export function bulkErrors(draft: BulkDraft): Partial<Record<EditField, FieldError>> {
  const errors: Partial<Record<EditField, FieldError>> = {};
  for (const field of changedFields(draft)) {
    const row = draft[field];
    if (row.mode === 'set') {
      const { error } = parseValue(field, row.text);
      if (error !== undefined) {
        errors[field] = error;
      }
    }
  }
  return errors;
}

/** The patch of the chosen fields, or null when none is chosen or one of them is invalid. */
export function bulkPatch(draft: BulkDraft): TagPatch | null {
  let set: EditableTags = {};
  const clear: EditField[] = [];
  for (const field of changedFields(draft)) {
    const row = draft[field];
    if (row.mode === 'clear') {
      clear.push(field);
      continue;
    }
    const parsed = parseValue(field, row.text);
    if (parsed.error !== undefined) {
      return null;
    }
    set = withValue(set, field, parsed.value);
  }
  return Object.keys(set).length === 0 && clear.length === 0 ? null : { set, clear };
}
