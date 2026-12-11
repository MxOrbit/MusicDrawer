import { RELEASE_COMMON_FIELDS, RELEASE_TRACK_FIELDS, storedValue } from './fields';
import { isRecordedField } from './summary';
import type { Matches } from './matching';
import type { EditableTags, EditField, EditorRelease, FileRecord, ReleaseScope } from './types';

/** The value a release supplies for a field of one file. Null when the release has none for it. */
export function releaseValue(release: EditorRelease, field: EditField, trackIndex: number | null): string | number | null {
  if (RELEASE_COMMON_FIELDS.includes(field)) {
    switch (field) {
      case 'album':
        return release.release.title.trim() === '' ? null : release.release.title;
      case 'album_artist':
        return release.release.artist?.trim() ? release.release.artist : null;
      case 'date':
        return release.release.date?.trim() ? release.release.date : null;
      default:
        return release.release.source === 'musicbrainz' ? release.release.id : null;
    }
  }
  const track = trackIndex === null ? undefined : release.tracks[trackIndex];
  return track === undefined ? null : storedValue(track, field);
}

/** Fields that only apply to matched files, and which of them the matched release tracks provide. */
export function providedFields(release: EditorRelease, matches: Matches): { common: EditField[]; track: EditField[] } {
  const common = RELEASE_COMMON_FIELDS.filter((field) => releaseValue(release, field, null) !== null);
  const matched = Object.values(matches).filter((match) => match.confirmed);
  const track = RELEASE_TRACK_FIELDS.filter((field) =>
    matched.some((match) => releaseValue(release, field, match.track) !== null),
  );
  return { common, track };
}

export interface Reach {
  /** Files that receive a value for the field. */
  files: number;
  /** Files whose stored value differs and is replaced, or null when the records do not show the field. */
  replaces: number | null;
}

function current(record: FileRecord | undefined, field: EditField): string | number | null {
  return record?.media === null || record?.media === undefined ? null : storedValue(record.media as EditableTags, field);
}

/**
 * How many files one field reaches under a scope. Release-level fields reach every available file when the
 * scope is all, and track fields only reach the confirmed matches. The count uses the records, so IDs and
 * lyrics show no replacement count and the review shows the exact numbers.
 */
export function fieldReach(
  field: EditField,
  scope: ReleaseScope,
  release: EditorRelease,
  matches: Matches,
  records: readonly FileRecord[],
): Reach {
  const commonField = RELEASE_COMMON_FIELDS.includes(field);
  let files = 0;
  let replaces = 0;
  for (const record of records) {
    const match = matches[record.id];
    const matched = match?.confirmed === true;
    if (!matched && !(commonField && scope === 'all')) continue;
    const value = releaseValue(release, field, matched ? match.track : null);
    if (value === null) continue;
    files += 1;
    const existing = current(record, field);
    if (existing !== null && existing !== value) replaces += 1;
  }
  return { files, replaces: isRecordedField(field) ? replaces : null };
}
