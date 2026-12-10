import { useInfiniteQuery, useMutation, useMutationState, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { useEffect, useRef } from 'react';
import { useApi } from '../../api/ApiProvider';
import { isJobActive, processedCount, type CreateJobRequest, type Job } from '../../api/types';

export const ITEMS_PAGE_SIZE = 200;
const ACTIVE_POLL_MS = 3_000;
const IDLE_POLL_MS = 15_000;
const ITEMS_REFRESH_DELAY_MS = 600;

export const jobKeys = {
  list: ['jobs', 'list'] as const,
  detail: (id: string) => ['jobs', 'detail', id] as const,
  stats: (id: string) => ['jobs', 'stats', id] as const,
  cancel: (id: string) => ['jobs', 'cancel', id] as const,
  items: (id: string, reason: string, search: string) => ['jobs', 'items', id, reason, search] as const,
  allItems: (id: string) => ['jobs', 'items', id] as const,
  reasonCounts: (id: string) => ['jobs', 'items', id, 'reason-counts'] as const,
};

export function useJobs() {
  const api = useApi();
  return useQuery({
    queryKey: jobKeys.list,
    queryFn: ({ signal }) => api.listJobs(signal),
    select: (jobs) => [...jobs].sort((left, right) => right.created_at - left.created_at),
    refetchInterval: (query) => (query.state.data?.some(isJobActive) ? ACTIVE_POLL_MS : IDLE_POLL_MS),
  });
}

export function useJob(id: string) {
  const api = useApi();
  const queryClient = useQueryClient();
  return useQuery<Job, Error, Job, ReturnType<typeof jobKeys.detail>>({
    queryKey: jobKeys.detail(id),
    queryFn: ({ signal }) => api.getJob(id, signal),
    placeholderData: () => queryClient.getQueryData<Job[]>(jobKeys.list)?.find((job) => job.id === id),
    retry: false,
    refetchInterval: (query) => (query.state.data !== undefined && isJobActive(query.state.data) ? ACTIVE_POLL_MS : false),
  });
}

export function useJobStats(job: Job, enabled = true) {
  const api = useApi();
  const queryClient = useQueryClient();
  const active = isJobActive(job);
  useEffect(() => {
    if (enabled && !active) {
      void queryClient.invalidateQueries({ queryKey: jobKeys.stats(job.id) });
    }
  }, [active, enabled, job.id, queryClient]);

  return useQuery({
    queryKey: jobKeys.stats(job.id),
    queryFn: ({ signal }) => api.getJobStats(job.id, signal),
    enabled,
    retry: false,
    refetchInterval: active ? ACTIVE_POLL_MS : false,
  });
}

export function useCancelJob(jobId: string) {
  const api = useApi();
  const queryClient = useQueryClient();
  const mutationKey = jobKeys.cancel(jobId);
  const mutation = useMutation({
    mutationKey,
    // The server exposes the acknowledgement on the POST only until the job drains.
    gcTime: Infinity,
    mutationFn: () => api.cancelJob(jobId),
    onSuccess: async (job) => {
      await Promise.all([
        queryClient.cancelQueries({ queryKey: jobKeys.detail(jobId) }),
        queryClient.cancelQueries({ queryKey: jobKeys.list }),
      ]);
      applyJobSnapshot(queryClient, job);
      void queryClient.invalidateQueries({ queryKey: jobKeys.list });
      void queryClient.invalidateQueries({ queryKey: jobKeys.detail(jobId) });
      void queryClient.invalidateQueries({ queryKey: jobKeys.stats(jobId) });
      void queryClient.invalidateQueries({ queryKey: jobKeys.allItems(jobId) });
    },
  });
  const states = useMutationState({ filters: { mutationKey, exact: true }, select: ({ state }) => state.status });
  return { ...mutation, pending: states.includes('pending'), requested: states.includes('success') };
}

export function useJobItems(jobId: string, reason: string, search: string) {
  const api = useApi();
  return useInfiniteQuery({
    queryKey: jobKeys.items(jobId, reason, search),
    initialPageParam: 0,
    queryFn: ({ pageParam, signal }) =>
      api.listJobItems(jobId, { offset: pageParam, limit: ITEMS_PAGE_SIZE, reason: reason || undefined, q: search || undefined }, signal),
    getNextPageParam: (lastPage, pages) => (lastPage.length < ITEMS_PAGE_SIZE ? undefined : pages.length * ITEMS_PAGE_SIZE),
  });
}

/** Loads the per-reason file counts of a finished job with a single request. */
export function useReasonCounts(job: Job, enabled: boolean) {
  const api = useApi();
  return useQuery({
    queryKey: jobKeys.reasonCounts(job.id),
    queryFn: ({ signal }) => api.getReasonCounts(job.id, signal),
    enabled: enabled && !isJobActive(job),
  });
}

export function applyJobSnapshot(queryClient: QueryClient, job: Job) {
  function merge(current: Job | undefined) {
    // An SSE message can be buffered before a cancellation or completion response.
    return current !== undefined && !isJobActive(current) && isJobActive(job) ? current : job;
  }
  queryClient.setQueryData<Job>(jobKeys.detail(job.id), merge);
  queryClient.setQueryData<Job[]>(jobKeys.list, (jobs) => {
    if (jobs === undefined) {
      return jobs;
    }
    return jobs.some((existing) => existing.id === job.id)
      ? jobs.map((existing) => (existing.id === job.id ? merge(existing) : existing))
      : [job, ...jobs];
  });
}

export function useCreateJob(onCreated: (job: Job) => void) {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (request: CreateJobRequest) => api.createJob(request),
    onSuccess: (job) => {
      applyJobSnapshot(queryClient, job);
      void queryClient.invalidateQueries({ queryKey: jobKeys.list });
      onCreated(job);
    },
  });
}

export function useRefreshItemsOnProgress(job: Job) {
  const queryClient = useQueryClient();
  const processed = processedCount(job);
  const lastSeen = useRef({ processed, status: job.status });

  useEffect(() => {
    if (lastSeen.current.processed === processed && lastSeen.current.status === job.status) {
      return;
    }
    lastSeen.current = { processed, status: job.status };
    const timer = window.setTimeout(() => {
      void queryClient.invalidateQueries({ queryKey: jobKeys.allItems(job.id) });
    }, ITEMS_REFRESH_DELAY_MS);
    return () => window.clearTimeout(timer);
  }, [queryClient, job.id, job.status, processed]);
}
