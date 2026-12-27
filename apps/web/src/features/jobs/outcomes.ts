import type { TFunction } from 'i18next';
import type { JobKind, JobOutcome, JobOutcomeCount } from '../../api/types';
import { itemStatusLabelKey } from './StatusBadge';

/** Every result type of a job, in the order the filter lists them. */
export const JOB_OUTCOMES: readonly JobOutcome[] = [
  'discovered',
  'updated',
  'moved',
  'removed',
  'replaced',
  'unchanged',
  'unreadable',
  'skipped',
  'failed',
  'blocked',
  'needs_review',
  'no_data',
  'missing_tags',
];

/** What a job shows until the user chooses result types. Unchanged results need no attention. */
export const DEFAULT_OUTCOMES: readonly JobOutcome[] = JOB_OUTCOMES.filter((outcome) => outcome !== 'unchanged');

export function defaultOutcomes(kind: JobKind): readonly JobOutcome[] {
  return kind === 'find_duplicates' ? JOB_OUTCOMES : DEFAULT_OUTCOMES;
}

const SCAN_OUTCOMES: readonly JobOutcome[] = [
  'discovered',
  'updated',
  'moved',
  'removed',
  'replaced',
  'unchanged',
  'unreadable',
  'skipped',
  'failed',
];
const TAG_OUTCOMES: readonly JobOutcome[] = ['updated', 'no_data', 'skipped', 'failed', 'unchanged'];
const ORGANIZER_OUTCOMES: readonly JobOutcome[] = ['updated', 'missing_tags', 'skipped', 'failed', 'unchanged'];
const OTHER_OUTCOMES: readonly JobOutcome[] = ['updated', 'skipped', 'failed', 'unchanged'];

function ownOutcomes(kind: JobKind): readonly JobOutcome[] {
  switch (kind) {
    case 'scan':
      return SCAN_OUTCOMES;
    case 'tag':
      return TAG_OUTCOMES;
    case 'archive_music':
      return ORGANIZER_OUTCOMES;
    default:
      return OTHER_OUTCOMES;
  }
}

/** The result types of a job view. `'all'` follows every type the server can record, `null` is the default. */
export type OutcomeChoice = readonly JobOutcome[] | 'all' | null;

/**
 * The result types the filter offers for a job. They are the ones the kind can record. A type the
 * server counted anyway is added, so no recorded result can hide behind a missing checkbox.
 */
export function applicableOutcomes(kind: JobKind, counts: readonly JobOutcomeCount[] | undefined): JobOutcome[] {
  const own = ownOutcomes(kind);
  const counted = counts?.filter(({ count }) => count > 0).map(({ outcome }) => outcome) ?? [];
  return orderedOutcomes([...own, ...counted]);
}

export const OUTCOME_COLORS: Record<JobOutcome, string> = {
  discovered: 'green',
  updated: 'green',
  moved: 'blue',
  removed: 'gray',
  replaced: 'violet',
  unchanged: 'gray',
  unreadable: 'orange',
  skipped: 'yellow',
  failed: 'red',
  blocked: 'orange',
  needs_review: 'yellow',
  no_data: 'gray',
  missing_tags: 'gray',
};

/** The chosen types in list order, without repeats. */
export function orderedOutcomes(chosen: Iterable<JobOutcome>): JobOutcome[] {
  const set = new Set(chosen);
  return JOB_OUTCOMES.filter((outcome) => set.has(outcome));
}

/** The types a choice stands for. Every type the client knows for `'all'`, the default for none. */
export function resolveOutcomes(choice: OutcomeChoice): readonly JobOutcome[] {
  if (choice === 'all') return JOB_OUTCOMES;
  return choice ?? DEFAULT_OUTCOMES;
}

export function sameOutcomes(left: readonly JobOutcome[], right: readonly JobOutcome[]): boolean {
  return left.length === right.length && left.every((outcome) => right.includes(outcome));
}

/** The label of a result type. Updated and unchanged read as what the job kind does with a file. */
export function outcomeLabel(t: TFunction, kind: JobKind, outcome: JobOutcome): string {
  switch (outcome) {
    case 'updated':
    case 'unchanged':
    case 'skipped':
    case 'failed':
      return t(`itemStatus.${itemStatusLabelKey(kind, outcome)}`);
    case 'no_data':
      return t('outcome.noData');
    case 'blocked':
      return t('outcome.blocked', { defaultValue: 'Blocked by related files' });
    case 'needs_review':
      return t('outcome.needsReview', { defaultValue: 'Needs manual review' });
    case 'missing_tags':
      return t('reasons.missing_tags');
    default:
      return t(`observation.${outcome}`);
  }
}
