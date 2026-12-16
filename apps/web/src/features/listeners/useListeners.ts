import { useInfiniteQuery, useQuery } from '@tanstack/react-query';
import { useApi } from '../../api/ApiProvider';
import { isJobActive } from '../../api/types';

const PAGE_SIZE = 40;

export function useListeners() {
  const api = useApi();
  return useQuery({
    queryKey: ['listeners'],
    queryFn: ({ signal }) => api.listListeners(signal),
    refetchInterval: ({ state }) => state.data?.some(({ current, enabled }) => current || enabled) ? 3_000 : 15_000,
  });
}

export function useListenerBatches(id: string, enabled = false) {
  const api = useApi();
  return useInfiniteQuery({
    queryKey: ['listeners', id, 'batches'],
    initialPageParam: 0,
    queryFn: ({ pageParam, signal }) => api.listBatches(id, { offset: pageParam, limit: PAGE_SIZE }, signal),
    getNextPageParam: (page, _, offset) => page.length < PAGE_SIZE ? undefined : offset + PAGE_SIZE,
    refetchInterval: ({ state }) => enabled || state.data?.pages.some((page) => page.some(({ job }) => isJobActive(job))) ? 3_000 : 15_000,
  });
}
