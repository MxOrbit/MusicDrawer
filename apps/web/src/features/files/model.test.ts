import { describe, expect, it } from 'vitest';
import type { FileRecord, FileResult, JobFile } from '../../api/types';
import { consoleRow, isSelectable, isTombstone, jobRow, listQuery, outcomeQuery, rowPath, rowState, OUTCOME_ALL, changeOutcome, reasonOutcome } from './model';

const record = (overrides: Partial<FileRecord> = {}): FileRecord => ({
  id: 'file-1',
  path: 'Jazz/Blue.flac',
  revision: 1,
  availability: 'available',
  media: null,
  ...overrides,
});

const result = (overrides: Partial<FileResult> = {}): FileResult => ({
  path: 'Inbox/Blue.flac',
  actual_path: 'Jazz/Blue.flac',
  status: 'updated',
  reason: null,
  missing: [],
  updated_fields: [],
  links: [],
  ...overrides,
});

const jobFile = (overrides: Partial<JobFile> = {}): JobFile => ({ id: 'row-1', file_id: 'file-1', current: record(), result: result(), ...overrides });

describe('list rows', () => {
  it('keeps the file ID on the console and the result row ID in a job', () => {
    expect(consoleRow(record()).key).toBe('file-1');
    const row = jobRow(jobFile());
    expect(row).toMatchObject({ key: 'row-1', fileId: 'file-1' });
    expect(row.result?.path).toBe('Inbox/Blue.flac');
  });

  it('tells an available file from an unreadable one and from run records', () => {
    expect(rowState(jobRow(jobFile()))).toBe('available');
    expect(rowState(jobRow(jobFile({ current: record({ availability: 'unreadable' }) })))).toBe('unreadable');
    expect(rowState(jobRow(jobFile({ current: record({ availability: 'removed' }) })))).toBe('deleted');
    expect(rowState(jobRow(jobFile({ current: record({ availability: 'replaced' }) })))).toBe('replaced');
    expect(rowState(jobRow(jobFile({ current: null })))).toBe('deleted');
    expect(rowState(jobRow(jobFile({ current: null, file_id: null })))).toBe('unidentified');
  });

  it('lets only a file that still exists take part in an action', () => {
    expect(isSelectable(jobRow(jobFile()))).toBe(true);
    expect(isSelectable(jobRow(jobFile({ current: record({ availability: 'unreadable' }) })))).toBe(true);
    for (const gone of [{ current: null }, { current: record({ availability: 'removed' }) }, { current: null, file_id: null }]) {
      const row = jobRow(jobFile(gone));
      expect(isTombstone(row)).toBe(true);
      expect(isSelectable(row)).toBe(false);
    }
  });

  it('shows a removed file under the path its run recorded', () => {
    const row = jobRow(jobFile({ current: record({ availability: 'removed', path: 'Jazz/Old.flac' }) }));
    expect(rowPath(row)).toBe('Jazz/Blue.flac');
    expect(rowPath(jobRow(jobFile()))).toBe('Jazz/Blue.flac');
  });
});

describe('outcome filter', () => {
  it('hides normal results by default and shows them for every explicit choice', () => {
    expect(outcomeQuery('')).toEqual({});
    expect(outcomeQuery(OUTCOME_ALL)).toEqual({ includeUnchanged: true });
    expect(outcomeQuery('failed')).toEqual({ status: 'failed', includeUnchanged: true });
    expect(outcomeQuery('missing_tags')).toEqual({ reason: 'missing_tags', includeUnchanged: true });
    expect(outcomeQuery(reasonOutcome('no_match'))).toEqual({ reason: 'no_match', includeUnchanged: true });
    expect(outcomeQuery(changeOutcome('moved'))).toEqual({ observation: 'moved', includeUnchanged: true });
  });

  it('feeds the same query to the list, the selection and the count', () => {
    const query = listQuery({ search: 'blue', conditions: [{ field: 'album', value: 'Kind of Blue' }], outcome: 'failed' }, 'Jazz');
    expect(query).toEqual({
      directory: 'Jazz',
      q: 'blue',
      conditions: [{ field: 'album', value: 'Kind of Blue' }],
      status: 'failed',
      includeUnchanged: true,
    });
  });
});
