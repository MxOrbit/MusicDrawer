import { useEffect, useRef } from 'react';
import { useInfiniteQuery, useMutation, useQuery, useQueryClient, type InfiniteData, type QueryClient } from '@tanstack/react-query';
import { useApi } from '../../api/ApiProvider';
import type { DuplicateGroup, DuplicateMatchLevel } from '../../api/types';
import { jobKeys } from '../jobs/queries';

export const GROUPS_PAGE_SIZE = 20;
const DELETING_POLL_MS = 3_000;

export const duplicateKeys = {
  forJob: (jobId: string) => ['duplicates', jobId] as const,
  groups: (jobId: string, timedOut: boolean) => ['duplicates', jobId, 'groups', timedOut] as const,
  preview: (jobId: string, groupId: string, paths: readonly string[]) => ['duplicates', jobId, 'preview', groupId, paths] as const,
};

export function useDuplicateGroups(jobId: string, filter: DuplicateMatchLevel, timedOut: boolean, enabled: boolean) {
  const api = useApi();
  return useInfiniteQuery({
    queryKey: [...duplicateKeys.groups(jobId, timedOut), filter],
    initialPageParam: 0,
    enabled,
    queryFn: ({ pageParam, signal }) =>
      api.listDuplicateGroups(jobId, {
        match_level: filter, offset: pageParam, limit: GROUPS_PAGE_SIZE, ...(timedOut ? { timed_out: true } : {}),
      }, signal),
    getNextPageParam: (lastPage, pages) => (lastPage.length < GROUPS_PAGE_SIZE ? undefined : pages.length * GROUPS_PAGE_SIZE),
    refetchInterval: (query) =>
      query.state.data?.pages.some((page) => page.some((group) => group.state === 'deleting')) ? DELETING_POLL_MS : false,
  });
}

/** Replaces a group in every cached filter of the job with the server's latest copy of it. */
export function applyGroupSnapshot(queryClient: QueryClient, jobId: string, group: DuplicateGroup) {
  queryClient.setQueriesData<InfiniteData<DuplicateGroup[], number>>(
    { queryKey: [...duplicateKeys.forJob(jobId), 'groups'] },
    (data) =>
      data === undefined
        ? data
        : { ...data, pages: data.pages.map((page) => page.map((existing) => (existing.id === group.id ? group : existing))) },
  );
  // A successful retry or keep can remove this group from the filtered pages and shift their offsets.
  void queryClient.invalidateQueries({ queryKey: duplicateKeys.groups(jobId, true) });
}

/** Refreshes what the job itself reports once files were deleted, so its counters and file list stay in step. */
export function refreshJobAfterDeletion(queryClient: QueryClient, jobId: string) {
  void queryClient.invalidateQueries({ queryKey: jobKeys.detail(jobId) });
  void queryClient.invalidateQueries({ queryKey: jobKeys.list });
  void queryClient.invalidateQueries({ queryKey: jobKeys.queue });
  void queryClient.invalidateQueries({ queryKey: jobKeys.allItems(jobId) });
}

export function reloadGroups(queryClient: QueryClient, jobId: string) {
  return queryClient.invalidateQueries({ queryKey: [...duplicateKeys.forJob(jobId), 'groups'] });
}

/** Asks the server what a deletion would remove. The answer stays fixed while the user reviews it. */
export function useDeletionPreview(jobId: string, groupId: string, paths: readonly string[] | null) {
  const api = useApi();
  return useQuery({
    queryKey: duplicateKeys.preview(jobId, groupId, paths ?? []),
    queryFn: () => api.previewDuplicateDeletion(jobId, groupId, [...(paths ?? [])]),
    enabled: paths !== null,
    retry: false,
    staleTime: Infinity,
    gcTime: 0,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
}

export function useDeleteDuplicates(jobId: string, groupId: string) {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationKey: jobKeys.deleteDuplicates,
    mutationFn: (body: { paths: string[]; token: string }) => api.deleteDuplicates(jobId, groupId, body),
    onSuccess: (group) => applyGroupSnapshot(queryClient, jobId, group),
    onSettled: (_group, error) => {
      // The server may have started deleting before a request failed, so refresh the job after any outcome.
      refreshJobAfterDeletion(queryClient, jobId);
      if (error !== null) {
        // Includes a timeout that leaves the group open and updates its timeout flag.
        void reloadGroups(queryClient, jobId);
      }
    },
  });
}

export function useKeepDuplicates(jobId: string, groupId: string) {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.keepDuplicates(jobId, groupId),
    onSuccess: (group) => applyGroupSnapshot(queryClient, jobId, group),
  });
}

/**
 * Refreshes the job when a group that was already on screen reports more deleted files than before. Deletions that
 * finish in the background, or that were started by an earlier request, show up this way.
 */
export function useRefreshJobOnNewDeletions(jobId: string, filter: DuplicateMatchLevel, timedOut: boolean, groups: readonly DuplicateGroup[]) {
  const queryClient = useQueryClient();
  const seen = useRef<{ scope: string; deletedCounts: Map<string, number> } | null>(null);

  useEffect(() => {
    const scope = `${jobId}|${filter}|${timedOut}`;
    const previous = seen.current?.scope === scope ? seen.current.deletedCounts : null;
    const grew = previous !== null && groups.some((group) => group.deleted.length > (previous.get(group.id) ?? group.deleted.length));
    seen.current = { scope, deletedCounts: new Map(groups.map((group) => [group.id, group.deleted.length])) };
    if (grew) {
      refreshJobAfterDeletion(queryClient, jobId);
    }
  }, [queryClient, jobId, filter, timedOut, groups]);
}
