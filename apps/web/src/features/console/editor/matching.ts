import { storedValue } from './fields';
import type { EditableTags, FileRecord, ReleaseSummary } from './types';

/** Lowercases and drops accents, punctuation and spacing so that "Don't Stop" equals "dont stop". */
export function normalizeText(text: string): string {
  return text
    .normalize('NFKD')
    .replace(/\p{M}/gu, '')
    .toLowerCase()
    .replace(/[^\p{L}\p{N}]+/gu, '');
}

function comparable(text: string): string {
  const normalized = normalizeText(text);
  return normalized === '' ? text.normalize('NFKC').trim().toLowerCase() : normalized;
}

/** Two names match when both are present and equal after normalizing. */
export function sameName(left: string, right: string): boolean {
  const comparableLeft = comparable(left);
  return comparableLeft !== '' && comparableLeft === comparable(right);
}

/** What a release track says, with blanks normalized. */
export interface ReleaseTrack {
  title: string;
  artist: string;
  track: number | null;
  disc: number | null;
}

export function releaseTrack(tags: EditableTags): ReleaseTrack {
  return {
    title: String(storedValue(tags, 'title') ?? ''),
    artist: String(storedValue(tags, 'artist') ?? ''),
    track: typeof tags.track === 'number' ? tags.track : null,
    disc: typeof tags.disc === 'number' ? tags.disc : null,
  };
}

/** What a selected file currently says about itself. */
export interface LocalTrack {
  id: string;
  path: string;
  title: string;
  artist: string;
  track: number | null;
  disc: number | null;
}

export function localTrack(record: FileRecord): LocalTrack {
  const media = record.media;
  return {
    id: record.id,
    path: record.path,
    title: String(media === null || media === undefined ? '' : (storedValue(media, 'title') ?? '')),
    artist: String(media === null || media === undefined ? '' : (storedValue(media, 'artist') ?? '')),
    track: media?.track ?? null,
    disc: media?.disc ?? null,
  };
}

/** A missing disc number counts as disc 1, because single-disc releases rarely tag it. */
function samePosition(local: LocalTrack, remote: ReleaseTrack): boolean {
  return local.track !== null && local.track === remote.track && (local.disc ?? 1) === (remote.disc ?? 1);
}

export type TrackEvidence = 'title' | 'artist' | 'track' | 'disc';

export function trackEvidence(local: LocalTrack, remote: ReleaseTrack): TrackEvidence[] {
  const evidence: TrackEvidence[] = [];
  if (sameName(local.title, remote.title)) evidence.push('title');
  if (sameName(local.artist, remote.artist)) evidence.push('artist');
  if (samePosition(local, remote)) {
    evidence.push('track');
    if (local.disc !== null && local.disc === remote.disc) evidence.push('disc');
  }
  return evidence;
}

/**
 * The release track a file is paired with. A pairing starts as a suggestion made from evidence and counts
 * for the apply buttons only after the user confirms it, by choosing the track or accepting the suggestion.
 */
export interface Match {
  track: number;
  confirmed: boolean;
}

/** Pairings by file ID. A file without an entry is not matched. */
export type Matches = Readonly<Record<string, Match>>;

function uniqueCandidate(local: LocalTrack, remotes: readonly ReleaseTrack[]): number | null {
  const sameTitle = remotes.flatMap((remote, index) => (sameName(local.title, remote.title) ? [index] : []));
  if (sameTitle.length === 1) return sameTitle[0] ?? null;
  if (sameTitle.length > 1) {
    const samePlace = sameTitle.filter((index) => {
      const remote = remotes[index];
      return remote !== undefined && samePosition(local, remote);
    });
    return samePlace.length === 1 ? (samePlace[0] ?? null) : null;
  }
  if (comparable(local.title) !== '') return null;
  const byPosition = remotes.flatMap((remote, index) => (samePosition(local, remote) ? [index] : []));
  return byPosition.length === 1 ? (byPosition[0] ?? null) : null;
}

/**
 * Proposes pairings from evidence only. A file pairs by its title, or by disc and track position when it
 * has no title. Files that several release tracks fit, and tracks claimed by two files, stay unmatched.
 */
export function suggestMatches(locals: readonly LocalTrack[], remotes: readonly ReleaseTrack[]): Matches {
  const candidates = locals.map((local) => uniqueCandidate(local, remotes));
  const claims = new Map<number, number>();
  for (const candidate of candidates) {
    if (candidate !== null) claims.set(candidate, (claims.get(candidate) ?? 0) + 1);
  }
  const matches: Record<string, Match> = {};
  locals.forEach((local, index) => {
    const candidate = candidates[index];
    if (candidate !== null && candidate !== undefined && claims.get(candidate) === 1) {
      matches[local.id] = { track: candidate, confirmed: false };
    }
  });
  return matches;
}

/** Pairs the files without a match with the release tracks nobody uses, in list order. The result is a suggestion. */
export function fillInOrder(locals: readonly LocalTrack[], matches: Matches, trackCount: number): Matches {
  const used = new Set(Object.values(matches).map((match) => match.track));
  const unused = Array.from({ length: trackCount }, (_, index) => index).filter((index) => !used.has(index));
  const next: Record<string, Match> = { ...matches };
  let cursor = 0;
  for (const local of locals) {
    const track = unused[cursor];
    if (next[local.id] === undefined && track !== undefined) {
      next[local.id] = { track, confirmed: false };
      cursor += 1;
    }
  }
  return next;
}

export function confirmAll(matches: Matches): Matches {
  return Object.fromEntries(Object.entries(matches).map(([id, match]) => [id, { ...match, confirmed: true }]));
}

export function withMatch(matches: Matches, fileId: string, track: number | null): Matches {
  const next = { ...matches };
  if (track === null) {
    delete next[fileId];
  } else {
    next[fileId] = { track, confirmed: true };
  }
  return next;
}

export function confirmedMatches(matches: Matches): [string, number][] {
  return Object.entries(matches).flatMap(([id, match]) => (match.confirmed ? [[id, match.track] as [string, number]] : []));
}

export function suggestionCount(matches: Matches): number {
  return Object.values(matches).filter((match) => !match.confirmed).length;
}

/** Release tracks that more than one file is paired with. */
export function duplicateTracks(matches: Matches): Set<number> {
  const seen = new Set<number>();
  const duplicates = new Set<number>();
  for (const { track } of Object.values(matches)) {
    (seen.has(track) ? duplicates : seen).add(track);
  }
  return duplicates;
}

export type ReleaseEvidence = 'album' | 'artist' | 'year' | 'track_count';

export interface LocalAlbum {
  album: string;
  artist: string;
  year: string;
  fileCount: number;
}

/** The album the selected files agree on. A field the files disagree on stays blank. */
export function localAlbum(records: readonly FileRecord[]): LocalAlbum {
  function shared(read: (record: FileRecord) => string): string {
    const values = new Set(records.map(read).filter((value) => value !== ''));
    return values.size === 1 ? ([...values][0] ?? '') : '';
  }
  const text = (record: FileRecord, field: 'album' | 'album_artist' | 'artist' | 'date') =>
    record.media === null || record.media === undefined ? '' : String(storedValue(record.media, field) ?? '');
  return {
    album: shared((record) => text(record, 'album')),
    artist: shared((record) => text(record, 'album_artist')) || shared((record) => text(record, 'artist')),
    year: shared((record) => text(record, 'date').slice(0, 4)),
    fileCount: records.length,
  };
}

/** Explains why a search result may be the release of the local files. */
export function releaseEvidence(release: ReleaseSummary, local: LocalAlbum, trackCount: number | null): ReleaseEvidence[] {
  const evidence: ReleaseEvidence[] = [];
  if (sameName(local.album, release.title)) evidence.push('album');
  if (!!release.artist && sameName(local.artist, release.artist)) evidence.push('artist');
  if (local.year !== '' && !!release.date && release.date.startsWith(local.year)) evidence.push('year');
  if (trackCount !== null && trackCount === local.fileCount) evidence.push('track_count');
  return evidence;
}
