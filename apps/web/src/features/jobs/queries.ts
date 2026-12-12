import { useInfiniteQuery, useMutation, useMutationState, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { useEffect } from 'react';
import { useApi } from '../../api/ApiProvider';
import { isJobActive, type CreateJobRequest, type Job } from '../../api/types';
import { archivePreferenceKey } from '../archive/preferences';
import { taggingPreferenceKey } from '../tagging/preferences';

export const JOBS_PAGE_SIZE = 100;
const ACTIVE_POLL_MS = 3_000;
const IDLE_POLL_MS = 15_000;

export const jobKeys = {
  list: ['jobs', 'list'] as const,
  detail: (id: string) => ['jobs', 'detail', id] as const,
  stats: (id: string) => ['jobs', 'stats', id] as const,
  cancel: (id: string) => ['jobs', 'cancel', id] as const,
  items: (id: string, reason: string, search: string) => ['jobs', 'items', id, reason, search] as const,
  allItems: (id: string) => ['jobs', 'items', id] as const,
  reasonCounts: (id: string) => ['jobs', 'items', id, 'reason-counts'] as const,
  details: (id: string, rowKey: string) => ['jobs', 'items', id, 'details', rowKey] as const,
  outcomes: (id: string) => ['jobs', 'items', id, 'outcomes'] as const,
};

export function useJobs() {
  const api = useApi();
  return useQuery({
    queryKey: jobKeys.list,
    queryFn: ({ signal }) => api.listJobs({ offset: 0, limit: JOBS_PAGE_SIZE }, signal),
    select: (jobs) => [...jobs].sort((left, right) => right.created_at - left.created_at),
    refetchInterval: (query) => (query.state.data?.some(isJobActive) ? ACTIVE_POLL_MS : IDLE_POLL_MS),
  });
}

const HISTORY_PAGE_SIZE = 50;

/** Every job the server keeps, newest first, loaded a page at a time. */
export function useJobHistory(enabled: boolean) {
  const api = useApi();
  return useInfiniteQuery({
    queryKey: [...jobKeys.list, 'history'],
    enabled,
    initialPageParam: 0,
    queryFn: ({ pageParam, signal }) => api.listJobs({ offset: pageParam, limit: HISTORY_PAGE_SIZE }, signal),
    getNextPageParam: (lastPage, pages) => (lastPage.length < HISTORY_PAGE_SIZE ? undefined : pages.length * HISTORY_PAGE_SIZE),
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

/** Loads the per-reason file counts of a finished job with a single request. */
export function useReasonCounts(job: Job, enabled: boolean) {
  const api = useApi();
  return useQuery({
    queryKey: jobKeys.reasonCounts(job.id),
    queryFn: ({ signal }) => api.getReasonCounts(job.id, signal),
    enabled: enabled && !isJobActive(job),
  });
}

/** Loads the diagnostics of one result when its panel opens. They refresh with the job's results. */
export function useJobFileDetails(jobId: string, rowKey: string) {
  const api = useApi();
  return useQuery({
    queryKey: jobKeys.details(jobId, rowKey),
    queryFn: ({ signal }) => api.getJobFileDetails(jobId, rowKey, signal),
    retry: false,
    refetchOnWindowFocus: false,
  });
}

/** Loads how many results each outcome covers. It refreshes with the job's results. */
export function useOutcomeCounts(job: Job) {
  const api = useApi();
  return useQuery({
    queryKey: jobKeys.outcomes(job.id),
    queryFn: ({ signal }) => api.getJobOutcomes(job.id, signal),
  });
}

export function applyJobSnapshot(queryClient: QueryClient, job: Job) {
  function merge(current: Job | undefined) {
    // An SSE message can be buffered before a cancellation or completion response.
    if (current !== undefined && current.revision > job.revision) {
      return current;
    }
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
    onSuccess: (job, request) => {
      applyJobSnapshot(queryClient, job);
      void queryClient.invalidateQueries({ queryKey: jobKeys.list });
      if (request.remember_sources != null) {
        void queryClient.invalidateQueries({ queryKey: taggingPreferenceKey });
      }
      if (request.remember_directory_template != null || request.remember_filename_template != null) {
        void queryClient.invalidateQueries({ queryKey: archivePreferenceKey });
      }
      onCreated(job);
    },
  });
}
