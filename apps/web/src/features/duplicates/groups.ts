import type { DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicateMatchLevel, DuplicatePair } from '../../api/types';

export type MatchLevel = 'strict' | 'weak';

export function isUnresolvedTimeout(group: DuplicateGroup): boolean {
  return group.state === 'open' && group.deletion_timed_out === true;
}

export const MATCH_FILTERS: readonly DuplicateMatchLevel[] = ['all', 'strict', 'weak'];

export function parseMatchFilter(value: string | null): DuplicateMatchLevel {
  return MATCH_FILTERS.find((filter) => filter === value) ?? 'all';
}

export function levelOf(evidence: DuplicateEvidence): MatchLevel {
  return evidence === 'identical_file' || evidence === 'identical_pcm' ? 'strict' : 'weak';
}

export function pairQualifies(pair: DuplicatePair, filter: DuplicateMatchLevel): boolean {
  return filter === 'all' || levelOf(pair.evidence) === filter;
}

export function visiblePairs(group: DuplicateGroup, filter: DuplicateMatchLevel): DuplicatePair[] {
  return group.pairs.filter((pair) => pairQualifies(pair, filter));
}

/** Files that take part in at least one pair of the filter, in the order of the group. */
export function visibleFiles(group: DuplicateGroup, filter: DuplicateMatchLevel): DuplicateFile[] {
  const paths = new Set(visiblePairs(group, filter).flatMap((pair) => [pair.left, pair.right]));
  return group.files.filter((file) => paths.has(file.path));
}

/** Visible files that are still on disk. Only these can be chosen for deletion or serve as survivors. */
export function activeFiles(group: DuplicateGroup, filter: DuplicateMatchLevel): DuplicateFile[] {
  const deleted = new Set(group.deleted);
  return visibleFiles(group, filter).filter((file) => !deleted.has(file.path));
}

function adjacency(group: DuplicateGroup, filter: DuplicateMatchLevel): Map<string, string[]> {
  const active = new Set(activeFiles(group, filter).map((file) => file.path));
  const neighbours = new Map<string, string[]>([...active].map((path) => [path, []]));
  for (const pair of visiblePairs(group, filter)) {
    if (active.has(pair.left) && active.has(pair.right)) {
      neighbours.get(pair.left)?.push(pair.right);
      neighbours.get(pair.right)?.push(pair.left);
    }
  }
  return neighbours;
}

export function defaultDeletion(group: DuplicateGroup, filter: DuplicateMatchLevel): Set<string> {
  if (group.state !== 'open' || filter === 'weak' || group.recommendation_reason == null) return new Set();
  const active = activeFiles(group, 'strict');
  if (!active.some((file) => file.path === group.recommended)) return new Set();
  const direct = new Set(matchesOf(group, 'strict', group.recommended).map(({ other }) => other));
  return new Set(active.filter(({ path }) => path !== group.recommended && direct.has(path)).map(({ path }) => path));
}

/** Returns the chosen copies that have no directly matching copy left after the deletion. */
export function unprotectedCopies(group: DuplicateGroup, filter: DuplicateMatchLevel, chosen: ReadonlySet<string>): string[] {
  const neighbours = adjacency(group, filter);
  return [...chosen].filter((path) => !(neighbours.get(path) ?? []).some((partner) => !chosen.has(partner)));
}

/** The visible pairs that involve a file, with the path of the other file. */
export function matchesOf(
  group: DuplicateGroup,
  filter: DuplicateMatchLevel,
  path: string,
): { other: string; evidence: DuplicateEvidence }[] {
  return visiblePairs(group, filter).flatMap((pair) => {
    if (pair.left === path) {
      return [{ other: pair.right, evidence: pair.evidence }];
    }
    return pair.right === path ? [{ other: pair.left, evidence: pair.evidence }] : [];
  });
}
