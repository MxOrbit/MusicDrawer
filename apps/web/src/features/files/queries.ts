import { keepPreviousData, useInfiniteQuery, useQuery, useQueryClient, type QueryClient, type QueryFilters } from '@tanstack/react-query';
import { useDebouncedValue } from '@mantine/hooks';
import { useEffect, useMemo } from 'react';
import { useApi } from '../../api/ApiProvider';
import type { SelectionResult } from '../../api/client';
import type { ListQuery } from '../../api/query';
import { consoleRow, jobRow, type ListRow } from './model';

export const LIST_PAGE_SIZE = 100;
const REVIEW_DEBOUNCE_MS = 300;

export type FileSource = { kind: 'library' } | { kind: 'job'; jobId: string };

/** Every query of a list starts with one of these, so a single invalidation refreshes the whole list. */
export const libraryKeys = {
  all: ['library'] as const,
  album: (trackId: string) => ['library', 'album', trackId] as const,
};
export const jobFileKeys = {
  /** The lists of every job. */
  everyJob: ['jobs', 'items'] as const,
  all: (jobId: string) => ['jobs', 'items', jobId] as const,
};

function sourceKey(source: FileSource) {
  return source.kind === 'library' ? libraryKeys.all : jobFileKeys.all(source.jobId);
}

function uniqueRows(pages: readonly (readonly ListRow[])[]): ListRow[] {
  const seen = new Set<string>();
  return pages.flat().filter((row) => !seen.has(row.key) && seen.add(row.key));
}

/** Pages of rows in server order. Offset paging can repeat a row when files change, so rows are deduplicated by key. */
export function useListRows(source: FileSource, query: ListQuery, enabled = true) {
  const api = useApi();
  const result = useInfiniteQuery({
    queryKey: [...sourceKey(source), 'rows', query],
    meta: { currentFiles: true },
    enabled,
    initialPageParam: 0,
    queryFn: async ({ pageParam, signal }): Promise<ListRow[]> =>
      source.kind === 'library'
        ? (await api.listLibraryFiles(query, pageParam, LIST_PAGE_SIZE, signal)).map(consoleRow)
        : (await api.listJobFiles(source.jobId, query, pageParam, LIST_PAGE_SIZE, signal)).map(jobRow),
    getNextPageParam: (lastPage, pages) => (lastPage.length < LIST_PAGE_SIZE ? undefined : pages.length * LIST_PAGE_SIZE),
    // Keeping the previous rows on screen while a filter or a refresh loads avoids a flash of an empty list.
    placeholderData: keepPreviousData,
  });
  const rows = useMemo(() => uniqueRows(result.data?.pages ?? []), [result.data]);
  return { ...result, rows };
}

/** A short stable fingerprint of a list of IDs, used in query keys instead of the IDs themselves. */
export function selectionKey(ids: readonly string[]): string {
  let hash = 0x811c9dc5;
  for (const id of ids) {
    for (let index = 0; index < id.length; index += 1) {
      hash = Math.imul(hash ^ id.charCodeAt(index), 0x01000193);
    }
    hash = Math.imul(hash ^ 0x7c, 0x01000193);
  }
  return `${ids.length}:${(hash >>> 0).toString(16)}`;
}

/**
 * The rows of the files the user selected, so a selection held across searches, outcomes and pages
 * can be shown on its own. The console answers with current records in path order. A job answers
 * with its own rows, in job order, so each keeps what this run recorded next to the current file.
 */
export function useSelectedRows(source: FileSource, ids: readonly string[], enabled: boolean) {
  const api = useApi();
  const prefix = [...sourceKey(source), 'records'];
  const result = useQuery({
    queryKey: [...prefix, selectionKey(ids)],
    meta: { currentFiles: true },
    enabled,
    queryFn: async ({ signal }): Promise<ListRow[]> => {
      if (source.kind === 'job') {
        return (await api.lookupJobFiles(source.jobId, ids, signal)).map(jobRow);
      }
      const records = await api.lookupFiles(ids, signal);
      return records
        .map(consoleRow)
        .sort((left, right) => (left.current?.path ?? '').localeCompare(right.current?.path ?? ''));
    },
    // While a changed selection loads, rows of the same source stay on screen if they are still selected.
    placeholderData: (previous, previousQuery) => {
      const sameSource = previousQuery !== undefined && prefix.every((part, index) => previousQuery.queryKey[index] === part);
      const stillSelected = new Set(ids);
      const rows = enabled && sameSource ? previous?.filter((row) => row.fileId !== null && stillSelected.has(row.fileId)) : undefined;
      return rows !== undefined && rows.length > 0 ? rows : undefined;
    },
  });
  return { ...result, rows: result.data ?? [] };
}

/**
 * The library summary counts every missing field for one search. Switching between fields reuses
 * it. Only a nonempty selection needs a separate membership check in the library.
 */
export function useSelectionReview(source: FileSource, query: ListQuery, selectedIds: readonly string[]) {
  const api = useApi();
  const client = useQueryClient();
  const [ids] = useDebouncedValue(selectedIds, REVIEW_DEBOUNCE_MS);
  const { missing, ...scope } = query;
  const counts = useQuery({
    queryKey: [...libraryKeys.all, 'missing-counts', scope],
    queryFn: ({ signal }) => api.getMissingTagCounts(scope, signal),
    enabled: source.kind === 'library',
    retry: false,
  });
  const countOnly = source.kind === 'library' && ids.length === 0 && !counts.isError;
  const reviewKey = (selection: readonly string[]) => [...sourceKey(source), 'review', query, selectionKey(selection)];
  const review = useQuery({
    queryKey: reviewKey(ids),
    meta: { currentFiles: true },
    enabled: !countOnly,
    queryFn: ({ signal }) =>
      source.kind === 'library' ? api.selectLibraryFiles(query, ids, signal) : api.selectJobFiles(source.jobId, query, ids, signal),
    select: (snapshot) => snapshot.review,
    placeholderData: keepPreviousData,
    retry: false,
  });
  const data = countOnly || review.isPlaceholderData ? undefined : review.data;
  const current = ids === selectedIds && data != null;
  const libraryCounts = source.kind === 'library' ? counts.data : undefined;
  const matching = data?.matching ?? libraryCounts?.[missing ?? 'total'] ?? null;

  function rememberDeselection(remaining: readonly string[], matching: number) {
    // Clearing matches leaves only hidden and unavailable files. Their counts
    // are known unless the previous selection was still awaiting review.
    if (remaining.length > 0 && !current) return;
    const unavailable = remaining.length ? data?.unavailable_ids ?? [] : [];
    client.setQueryData<SelectionResult>(reviewKey(remaining), {
      ids: [],
      review: {
        matching,
        total: remaining.length,
        hidden: remaining.length - unavailable.length,
        unavailable: unavailable.length,
        unavailable_ids: unavailable,
      },
    });
  }

  return { data, current, matching, counts: libraryCounts, rememberDeselection };
}

/** Job rows join the current inventory. Their recorded outcomes and attempts are historical. */
export async function refreshCurrentFiles(client: QueryClient) {
  const currentFiles: QueryFilters = {
    predicate: ({ queryKey, meta }) => queryKey[0] === libraryKeys.all[0] || meta?.currentFiles === true,
  };
  // Invalidation alone reuses the very first in-flight request, which may predate this change.
  await client.cancelQueries(currentFiles);
  await client.invalidateQueries(currentFiles);
}

/** Refreshes the file lists when the library changes on the server. */
export function useLibraryEvents(enabled = true) {
  const queryClient = useQueryClient();
  useEffect(() => {
    if (!enabled || typeof EventSource === 'undefined') {
      return;
    }
    const events = new EventSource('/api/library/events');
    let revision: number | null = null;
    let hasOpened = false;
    events.addEventListener('open', () => {
      if (hasOpened) void refreshCurrentFiles(queryClient);
      hasOpened = true;
    });
    events.addEventListener('library', (event) => {
      try {
        const next = (JSON.parse((event as MessageEvent<string>).data) as { revision: number }).revision;
        if (revision !== null && next !== revision) void refreshCurrentFiles(queryClient);
        revision = next;
      } catch {
        void refreshCurrentFiles(queryClient);
      }
    });
    return () => events.close();
  }, [enabled, queryClient]);
}
