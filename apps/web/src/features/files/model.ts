import type { ListQuery } from '../../api/query';
import type { FileRecord, FileResult, ItemStatus, JobFile } from '../../api/types';
import type { ViewState } from '../console/viewStore';

/** One row of the shared list. The console shows current files only, a job adds the result of its run. */
export interface ListRow {
  /** Stable key of the row, the file ID on the console and the result row ID in a job. */
  key: string;
  fileId: string | null;
  current: FileRecord | null;
  result: FileResult | null;
}

export const consoleRow = (record: FileRecord): ListRow => ({ key: record.id, fileId: record.id, current: record, result: null });

export const jobRow = (file: JobFile): ListRow => ({
  key: file.id,
  fileId: file.file_id ?? null,
  current: file.current ?? null,
  result: file.result,
});

/** `unidentified` is a run result whose file could not be identified, such as a first read failure. */
export type RowState = 'available' | 'unreadable' | 'deleted' | 'replaced' | 'unidentified';

export function rowState(row: ListRow): RowState {
  const availability = row.current?.availability;
  if (availability === 'replaced') return 'replaced';
  if (availability === 'removed') return 'deleted';
  if (row.current === null) return row.fileId === null ? 'unidentified' : 'deleted';
  return availability === 'unreadable' ? 'unreadable' : 'available';
}

/** A row of history only. It keeps what its run recorded and offers nothing that needs the current file. */
export function isTombstone(row: ListRow): boolean {
  const state = rowState(row);
  return state === 'deleted' || state === 'replaced' || state === 'unidentified';
}

/** Only a file that still exists and has an ID can take part in an action. */
export const isSelectable = (row: ListRow) => row.fileId !== null && !isTombstone(row);

/** The path the file has now. A removed file keeps the path its run recorded. */
export function rowPath(row: ListRow): string {
  if (row.current !== null && !isTombstone(row)) return row.current.path;
  return row.result?.actual_path || row.result?.path || row.current?.path || '';
}

/**
 * The outcome control of a job. A chip is a status, `missing_tags` or the normal results that are
 * hidden by default. `reason:` and `change:` values come from the secondary select.
 */
export const OUTCOME_ALL = 'all';
const REASON_PREFIX = 'reason:';
const CHANGE_PREFIX = 'change:';

export const reasonOutcome = (code: string) => `${REASON_PREFIX}${code}`;
export const changeOutcome = (change: string) => `${CHANGE_PREFIX}${change}`;

export function outcomeQuery(outcome: string): Pick<ListQuery, 'reason' | 'status' | 'observation' | 'includeUnchanged'> {
  if (outcome === '') return {};
  if (outcome === OUTCOME_ALL) return { includeUnchanged: true };
  if (outcome === 'missing_tags') return { reason: 'missing_tags', includeUnchanged: true };
  if (outcome.startsWith(REASON_PREFIX)) return { reason: outcome.slice(REASON_PREFIX.length), includeUnchanged: true };
  if (outcome.startsWith(CHANGE_PREFIX)) {
    return { observation: outcome.slice(CHANGE_PREFIX.length) as ListQuery['observation'], includeUnchanged: true };
  }
  return { status: outcome as ItemStatus, includeUnchanged: true };
}

export function listQuery(state: Pick<ViewState, 'search' | 'conditions' | 'outcome'>, directory?: string): ListQuery {
  return {
    ...(directory === undefined ? {} : { directory }),
    q: state.search,
    conditions: state.conditions,
    ...outcomeQuery(state.outcome),
  };
}

/** The change types a library scan reports per file. */
export const SCAN_CHANGES = ['discovered', 'updated', 'moved', 'removed', 'replaced', 'unreadable', 'unchanged'] as const;
