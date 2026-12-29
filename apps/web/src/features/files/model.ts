import type { ListQuery } from '../../api/query';
import type { FileRecord, FileResult, JobFile, JobKind } from '../../api/types';
import type { ViewState } from '../console/viewStore';
import { defaultOutcomes, resolveOutcomes } from '../jobs/outcomes';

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

export function listQuery(state: Pick<ViewState, 'search' | 'conditions' | 'missing'>, directory?: string): ListQuery {
  return {
    ...(directory === undefined ? {} : { directory }),
    ...(state.missing && { missing: state.missing }),
    q: state.search,
    conditions: state.conditions,
  };
}

/** What a job's list, selection and counts ask for. The chosen result types always go along, even when none is chosen. */
export function jobListQuery(state: Pick<ViewState, 'search' | 'conditions' | 'missing' | 'outcomes' | 'reason'>, kind?: JobKind): ListQuery {
  return {
    ...listQuery(state),
    outcomes: state.outcomes === null && kind ? defaultOutcomes(kind) : resolveOutcomes(state.outcomes),
    ...(state.reason === '' ? {} : { reason: state.reason }),
  };
}
