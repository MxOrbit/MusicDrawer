import { describe, expect, it } from 'vitest';
import type { FileRecord, FileResult, JobFile } from '../../api/types';
import { JOB_OUTCOMES } from '../jobs/outcomes';
import { consoleRow, isSelectable, isTombstone, jobListQuery, jobRow, listQuery, rowPath, rowState } from './model';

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
  outcome: 'updated',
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
  it('shows every type except unchanged by default and sends the chosen types explicitly', () => {
    const base = { search: '', conditions: [] };
    expect(jobListQuery({ ...base, outcomes: null, reason: '' }).outcomes).toEqual([
      'discovered', 'updated', 'moved', 'removed', 'replaced', 'unreadable', 'skipped', 'failed', 'blocked', 'needs_review',
      'no_data', 'missing_tags',
    ]);
    expect(jobListQuery({ ...base, outcomes: null, reason: '' }, 'find_duplicates').outcomes).toEqual(JOB_OUTCOMES);
    expect(jobListQuery({ ...base, outcomes: ['failed'], reason: '' }, 'find_duplicates').outcomes).toEqual(['failed']);
    expect(jobListQuery({ ...base, outcomes: 'all', reason: '' }).outcomes).toEqual(JOB_OUTCOMES);
    expect(jobListQuery({ ...base, outcomes: ['failed'], reason: 'no_match' })).toMatchObject({ outcomes: ['failed'], reason: 'no_match' });
    expect(jobListQuery({ ...base, outcomes: [], reason: '' }).outcomes).toEqual([]);
  });

  it('feeds the same query to the list, the selection and the count', () => {
    const state = { search: 'blue', conditions: [{ field: 'album', value: 'Kind of Blue' }] as const, outcomes: ['failed'] as const, reason: '' };
    expect(jobListQuery({ ...state, conditions: [...state.conditions], outcomes: [...state.outcomes] })).toEqual({
      q: 'blue',
      conditions: [{ field: 'album', value: 'Kind of Blue' }],
      outcomes: ['failed'],
    });
  });

  it('leaves the result types out of a library query', () => {
    expect(listQuery({ search: '', conditions: [] }, 'Jazz')).toEqual({ directory: 'Jazz', q: '', conditions: [] });
  });
});
