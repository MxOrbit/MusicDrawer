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
  return evidence === 'similar_audio' ? 'weak' : 'strict';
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

function collectComponent(start: string, neighbours: Map<string, string[]>): string[] {
  const seen = new Set([start]);
  const queue = [start];
  for (const current of queue) {
    for (const next of neighbours.get(current) ?? []) {
      if (!seen.has(next)) {
        seen.add(next);
        queue.push(next);
      }
    }
  }
  return [...seen];
}

/**
 * Proposes the copies to delete. Each connected set of copies keeps the recommended one, or its first copy when
 * the recommendation lies elsewhere. Copies one step from a kept copy are deleted, so each of them has a direct
 * match that survives. A copy two steps away is kept and can in turn anchor the copies behind it.
 */
export function defaultDeletion(group: DuplicateGroup, filter: DuplicateMatchLevel): Set<string> {
  const neighbours = adjacency(group, filter);
  const depth = new Map<string, number>();
  const deletion = new Set<string>();

  for (const { path: start } of activeFiles(group, filter)) {
    if (depth.has(start)) {
      continue;
    }
    const component = collectComponent(start, neighbours);
    const keeper = component.includes(group.recommended) ? group.recommended : start;
    depth.set(keeper, 0);
    const queue = [keeper];
    for (const current of queue) {
      for (const next of neighbours.get(current) ?? []) {
        if (!depth.has(next)) {
          depth.set(next, (depth.get(current) ?? 0) + 1);
          queue.push(next);
        }
      }
    }
    for (const path of component) {
      if ((depth.get(path) ?? 0) % 2 === 1) {
        deletion.add(path);
      }
    }
  }
  return deletion;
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
