import type { TagValues, ReleaseSummary } from '../../api/refinement';

/** Lowercases and drops accents, punctuation and spacing so that "Don't Stop" equals "dont stop". */
export function normalizeText(text: string): string {
  return text
    .normalize('NFKD')
    .replace(/\p{M}/gu, '')
    .toLowerCase()
    .replace(/[^\p{L}\p{N}]+/gu, '');
}

/** Text compared by the matching below. Names made only of symbols are compared as written. */
function comparable(text: string): string {
  const normalized = normalizeText(text);
  return normalized === '' ? text.normalize('NFKC').trim().toLowerCase() : normalized;
}

/** Two names match when both are present and equal after normalizing. Blank names never match. */
export function sameName(left: string, right: string): boolean {
  const comparableLeft = comparable(left);
  return comparableLeft !== '' && comparableLeft === comparable(right);
}

/** What a local file currently says about itself, after pending edits. */
export interface LocalTrack {
  path: string;
  title: string;
  artist: string;
  track: number | null;
  disc: number | null;
}

export type TrackEvidence = 'title' | 'artist' | 'track' | 'disc';

/** A missing disc number counts as disc 1, because single-disc releases rarely tag it. */
function samePosition(local: LocalTrack, remote: TagValues): boolean {
  return local.track !== null && local.track === remote.track && (local.disc ?? 1) === (remote.disc ?? 1);
}

export function trackEvidence(local: LocalTrack, remote: TagValues): TrackEvidence[] {
  const evidence: TrackEvidence[] = [];
  if (sameName(local.title, remote.title)) {
    evidence.push('title');
  }
  if (sameName(local.artist, remote.artist)) {
    evidence.push('artist');
  }
  if (samePosition(local, remote)) {
    evidence.push('track');
    if (local.disc !== null && local.disc === remote.disc) {
      evidence.push('disc');
    }
  }
  return evidence;
}

/** Maps each local file to the index of a release track, or null when it cannot be told safely. */
export type Assignment = readonly (number | null)[];

function uniqueCandidate(local: LocalTrack, remotes: readonly TagValues[]): number | null {
  const sameTitle = remotes.flatMap((remote, index) => (sameName(local.title, remote.title) ? [index] : []));
  if (sameTitle.length === 1) {
    return sameTitle[0] ?? null;
  }
  if (sameTitle.length > 1) {
    const samePlace = sameTitle.filter((index) => {
      const remote = remotes[index];
      return remote !== undefined && samePosition(local, remote);
    });
    return samePlace.length === 1 ? (samePlace[0] ?? null) : null;
  }
  if (comparable(local.title) !== '') {
    return null;
  }
  const byPosition = remotes.flatMap((remote, index) => (samePosition(local, remote) ? [index] : []));
  return byPosition.length === 1 ? (byPosition[0] ?? null) : null;
}

/**
 * Proposes a mapping from evidence only. A file is matched by its title, or by disc and track position
 * when it has no title. Files that several release tracks could fit, and tracks claimed twice, stay unmapped.
 */
export function suggestAssignment(locals: readonly LocalTrack[], remotes: readonly TagValues[]): Assignment {
  const candidates = locals.map((local) => uniqueCandidate(local, remotes));
  return candidates.map((candidate) =>
    candidate !== null && candidates.filter((other) => other === candidate).length === 1 ? candidate : null,
  );
}

/** Pairs files without a track with the release tracks nobody uses, strictly in list order. */
export function fillInOrder(assignment: Assignment, remoteCount: number): Assignment {
  const unused = Array.from({ length: remoteCount }, (_, index) => index).filter((index) => !assignment.includes(index));
  let next = 0;
  return assignment.map((assigned) => {
    if (assigned !== null) {
      return assigned;
    }
    const index = unused[next];
    next += 1;
    return index ?? null;
  });
}

/** The release tracks that more than one file is mapped to. */
export function duplicateTracks(assignment: Assignment): Set<number> {
  const seen = new Set<number>();
  const duplicates = new Set<number>();
  for (const index of assignment) {
    if (index !== null) {
      (seen.has(index) ? duplicates : seen).add(index);
    }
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

/** Explains why a search result may be the release of the local files. */
export function releaseEvidence(release: ReleaseSummary, local: LocalAlbum, trackCount: number | null): ReleaseEvidence[] {
  const evidence: ReleaseEvidence[] = [];
  if (sameName(local.album, release.title)) {
    evidence.push('album');
  }
  if (!!release.artist && sameName(local.artist, release.artist)) {
    evidence.push('artist');
  }
  if (local.year !== '' && !!release.date && release.date.startsWith(local.year)) {
    evidence.push('year');
  }
  if (trackCount !== null && trackCount === local.fileCount) {
    evidence.push('track_count');
  }
  return evidence;
}
