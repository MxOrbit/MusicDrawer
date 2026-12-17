import { useInfiniteQuery, useMutation, useMutationState, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { useEffect } from 'react';
import { useApi } from '../../api/ApiProvider';
import { isCleanupOperationActive } from '../../api/cleanup';
import { jobKeys } from '../jobs/queries';

const OPERATIONS_PAGE_SIZE = 20;
export const CLEANUP_POLL_MS = 3_000;

export const cleanupKeys = {
  job: (jobId: string) => ['cleanup', jobId] as const,
  candidates: (jobId: string) => ['cleanup', jobId, 'candidates'] as const,
  members: (jobId: string) => ['cleanup', jobId, 'members'] as const,
  operations: (jobId: string) => ['cleanup', jobId, 'operations'] as const,
};

export function refreshCleanup(queryClient: QueryClient, jobId: string) {
  void queryClient.invalidateQueries({ queryKey: cleanupKeys.job(jobId) });
  void queryClient.invalidateQueries({ queryKey: jobKeys.queue });
}

export function useCleanupOperations(jobId: string, enabled: boolean, queueActive: boolean) {
  const api = useApi();
  const queryClient = useQueryClient();
  const operations = useInfiniteQuery({
    queryKey: cleanupKeys.operations(jobId),
    queryFn: ({ pageParam, signal }) => api.listCleanupOperations(jobId, { offset: pageParam, limit: OPERATIONS_PAGE_SIZE }, signal),
    initialPageParam: 0,
    getNextPageParam: (page, _pages, offset) =>
      page.items.length > 0 && offset + page.items.length < page.total ? offset + page.items.length : undefined,
    enabled,
    retry: false,
    refetchInterval: (query) => queueActive || query.state.data?.pages.some((page) => page.items.some(isCleanupOperationActive))
      ? CLEANUP_POLL_MS : 15_000,
  });

  // A manual operation can finish without changing the terminal scan's job revision.
  useEffect(() => {
    if (operations.data?.pages[0]?.total) {
      void queryClient.invalidateQueries({ queryKey: cleanupKeys.candidates(jobId) });
      void queryClient.invalidateQueries({ queryKey: cleanupKeys.members(jobId) });
    }
  }, [jobId, operations.data, queryClient]);

  return operations;
}

export function useCancelCleanupOperation(jobId: string, id: string, fromQueue = false) {
  const api = useApi();
  const queryClient = useQueryClient();
  const mutationKey = ['cancel-cleanup-operation', jobId, id];
  const cancel = useMutation({
    mutationKey,
    mutationFn: () => fromQueue ? api.cancelQueueNode(id) : api.cancelCleanupOperation(jobId, id),
    onSettled: () => refreshCleanup(queryClient, jobId),
  });
  const states = useMutationState({ filters: { mutationKey, exact: true }, select: ({ state }) => state.status });
  return { ...cancel, pending: states.includes('pending'), requested: states.includes('success') };
}
