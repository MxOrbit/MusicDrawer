import { storedValue } from './fields';
import type { EditField, FileRecord } from './types';

/** Fields the file records carry. The IDs and the lyrics text are not part of a record. */
const RECORDED_FIELDS: readonly EditField[] = ['title', 'artist', 'album', 'album_artist', 'date', 'track', 'disc'];

export type FieldSummary =
  | { kind: 'unknown' }
  | { kind: 'lyrics'; withLyrics: number; hasUnverified: boolean; total: number }
  | { kind: 'values'; total: number; empty: number; distinct: number; sample: string | null };

export function isRecordedField(field: EditField): boolean {
  return RECORDED_FIELDS.includes(field);
}

/** Describes how the records agree on one field. Missing values count as empty. */
export function summarizeField(records: readonly FileRecord[], field: EditField): FieldSummary {
  if (field === 'lyrics') {
    const withLyrics = records.filter((record) => (record.media?.lyrics_bytes ?? 0) > 0).length;
    const hasUnverified = records.some((record) => record.media?.lyrics_unknown === true);
    return { kind: 'lyrics', withLyrics, hasUnverified, total: records.length };
  }
  if (!isRecordedField(field)) {
    return { kind: 'unknown' };
  }
  const values = new Set<string>();
  let empty = 0;
  for (const record of records) {
    const value = record.media === null || record.media === undefined ? null : storedValue(record.media, field);
    if (value === null) {
      empty += 1;
    } else {
      values.add(String(value));
    }
  }
  return { kind: 'values', total: records.length, empty, distinct: values.size, sample: values.size === 1 ? ([...values][0] ?? null) : null };
}
