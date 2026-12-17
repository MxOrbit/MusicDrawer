import { expect, it, vi } from 'vitest';
import { MAX_PAGE, type Api } from '../../api/client';
import type { ListQuery } from '../../api/query';
import { makeJobFile } from '../../test/fakeApi';
import { collectDiagnosticExport } from './DiagnosticExport';

const filter: ListQuery = {
  q: 'record',
  conditions: [{ field: 'artist', value: 'Band' }],
  outcomes: ['blocked'],
};

function diagnostic(index: number) {
  return {
    file: makeJobFile(index, {}, { outcome: 'blocked' }),
    details: { file_errors: [], sources: [], archive_blocked_by: ['Inbox/root.flac'] },
  };
}

function loadDiagnostics(count: number) {
  return vi.fn<Api['listJobDiagnostics']>(async (_jobId, _query, offset, limit) => ({
    rows: Array.from({ length: Math.max(0, Math.min(count - offset, limit)) }, (_, index) => diagnostic(offset + index)),
    snapshot: 'revision-from-server',
  }));
}

it('collects the exact filter through a long list and saves the server snapshot', async () => {
  const count = 10_001;
  const listJobDiagnostics = loadDiagnostics(count);
  const signal = new AbortController().signal;
  const exportFile = await collectDiagnosticExport({ listJobDiagnostics }, 'step', filter, undefined, signal, () => {});
  const output = JSON.parse(await exportFile.text());
  expect(output).toMatchObject({
    job_id: 'step', count, snapshot: 'revision-from-server', query: { q: 'record', artist: 'Band', outcomes: 'blocked' },
  });
  expect(output.rows).toHaveLength(count);
  expect(output.rows.at(-1)).toEqual(diagnostic(count - 1));
  expect(listJobDiagnostics.mock.calls).toEqual(
    Array.from({ length: Math.ceil(count / MAX_PAGE) }, (_, page) => ['step', filter, page * MAX_PAGE, MAX_PAGE, signal]),
  );
});

it('rejects a changed snapshot on a final empty page and propagates a later page error', async () => {
  const listJobDiagnostics = loadDiagnostics(MAX_PAGE);
  const signal = new AbortController().signal;
  listJobDiagnostics.mockResolvedValueOnce({ rows: Array.from({ length: MAX_PAGE }, (_, index) => diagnostic(index)), snapshot: 'old' });
  await expect(collectDiagnosticExport({ listJobDiagnostics }, 'step', filter, undefined, signal, () => {})).rejects.toThrow();
  expect(listJobDiagnostics).toHaveBeenCalledTimes(2);

  listJobDiagnostics.mockClear();
  const unavailable = new Error('Page unavailable');
  listJobDiagnostics.mockImplementation(async (_jobId, _query, offset) => {
    if (offset > 0) throw unavailable;
    return { rows: Array.from({ length: MAX_PAGE }, (_, index) => diagnostic(index)), snapshot: 'old' };
  });
  await expect(collectDiagnosticExport({ listJobDiagnostics }, 'step', filter, undefined, signal, () => {})).rejects.toThrow(unavailable);
});

it('exports the exact IDs of the selected-only view and refuses a missing selected row', async () => {
  const listJobDiagnostics = loadDiagnostics(510);
  const signal = new AbortController().signal;
  const ids = ['file-502', 'file-7'];
  const exportFile = await collectDiagnosticExport({ listJobDiagnostics }, 'step', filter, ids, signal, () => {});
  const output = JSON.parse(await exportFile.text());
  expect(output.selected_ids).toEqual(ids);
  expect(output.rows.map(({ file }: ReturnType<typeof diagnostic>) => file.file_id)).toEqual(['file-7', 'file-502']);
  expect(listJobDiagnostics.mock.calls[0]?.[1]).toMatchObject({ q: '', conditions: [] });
  await expect(collectDiagnosticExport({ listJobDiagnostics }, 'step', filter, ['missing'], signal, () => {})).rejects.toThrow();
});
