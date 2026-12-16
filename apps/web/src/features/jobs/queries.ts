import { useInfiniteQuery, useMutation, useMutationState, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { useEffect } from 'react';
import { useApi } from '../../api/ApiProvider';
import { isJobActive, isMainQueueNode, type CancelJob, type CreateJobRequest, type Job, type QueueNode } from '../../api/types';
import { archivePreferenceKey } from '../archive/preferences';
import { taggingPreferenceKey } from '../tagging/preferences';

export const JOBS_PAGE_SIZE = 100;
const ACTIVE_POLL_MS = 3_000;
const IDLE_POLL_MS = 15_000;

export const jobKeys = {
  queue: ['queue'] as const,
  deleteDuplicates: ['delete-duplicates'] as const,
  cancelDeletion: (id: string) => ['cancel-deletion', id] as const,
  list: ['jobs', 'list'] as const,
  history: ['jobs', 'list', 'history'] as const,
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
    queryFn: async ({ signal }) => {
      const jobs = new Map<string, Job>();
      for (let offset = 0; ; offset += JOBS_PAGE_SIZE) {
        const page = await api.listJobs({ offset, limit: JOBS_PAGE_SIZE }, signal);
        for (const job of page) jobs.set(job.id, job);
        // Active metadata can span several pages. The first page with finished jobs is enough for the sidebar.
        if (page.length < JOBS_PAGE_SIZE || page.some((job) => !isJobActive(job))) break;
      }
      return [...jobs.values()];
    },
    select: (jobs) => [...jobs].sort((left, right) => right.created_at - left.created_at),
    refetchInterval: (query) => (query.state.data?.some(isJobActive) ? ACTIVE_POLL_MS : IDLE_POLL_MS),
  });
}

const HISTORY_PAGE_SIZE = 50;

/** Every job the server keeps, newest first, loaded a page at a time. */
export function useJobHistory(enabled: boolean) {
  const api = useApi();
  return useInfiniteQuery({
    queryKey: jobKeys.history,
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
    enabled: id.length > 0,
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
    refetchInterval: (query) => active || query.state.data?.stats_pending ? ACTIVE_POLL_MS : false,
  });
}

export function useCancelJob(jobId: string) {
  const api = useApi();
  const queryClient = useQueryClient();
  const mutationKey = jobKeys.cancel(jobId);
  const mutation = useMutation({
    mutationKey,
    mutationFn: (request: CancelJob) => api.cancelJob(jobId, request),
    onSuccess: async (job) => {
      await Promise.all([
        queryClient.cancelQueries({ queryKey: jobKeys.detail(jobId) }),
        queryClient.cancelQueries({ queryKey: jobKeys.list }),
        queryClient.cancelQueries({ queryKey: jobKeys.queue }),
      ]);
      if (job.id === jobId) applyJobSnapshot(queryClient, job);
    },
    onSettled: async (_job, _error, request) => {
      const affectedId = request.confirmation?.step_id ?? jobId;
      const detailIds = new Set([jobId, affectedId]);
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: jobKeys.list }),
        ...Array.from(detailIds, (id) => queryClient.invalidateQueries({ queryKey: jobKeys.detail(id) })),
        queryClient.invalidateQueries({ queryKey: jobKeys.queue }),
        queryClient.invalidateQueries({ queryKey: jobKeys.stats(affectedId) }),
        queryClient.invalidateQueries({ queryKey: jobKeys.allItems(affectedId) }),
      ]);
    },
  });
  const pending = useMutationState({ filters: { mutationKey, exact: true, status: 'pending' } });
  return { ...mutation, pending: pending.length > 0 };
}

export function useCancelQueuedDeletion(id: string) {
  const api = useApi();
  const queryClient = useQueryClient();
  const mutationKey = jobKeys.cancelDeletion(id);
  const mutation = useMutation({
    mutationKey,
    mutationFn: () => api.cancelQueueNode(id),
    onSuccess: async () => {
      await queryClient.cancelQueries({ queryKey: jobKeys.queue });
      removeQueueNodes(queryClient, (node) => node.id === id);
    },
    onSettled: () => { void queryClient.invalidateQueries({ queryKey: jobKeys.queue }); },
  });
  const otherPending = useMutationState({ filters: { mutationKey, exact: true, status: 'pending' }, select: ({ state }) => state.status });
  return { ...mutation, pending: otherPending.length > 0 };
}

function removeQueueNodes(queryClient: QueryClient, matches: (node: QueueNode) => boolean) {
  queryClient.setQueryData<QueueNode[]>(jobKeys.queue, (nodes) => nodes?.filter((node) => !matches(node)));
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

export function applyJobSnapshot(queryClient: QueryClient, job: Job, resumed = false) {
  const previous = queryClient.getQueryData<Job>(jobKeys.detail(job.id));
  if (previous === undefined || previous.revision <= job.revision) {
    if (!isJobActive(job)) {
      removeQueueNodes(queryClient, (node) => isMainQueueNode(node) && node.job_id === job.id);
    }
    if (resumed || previous?.status !== job.status) {
      void queryClient.invalidateQueries({ queryKey: jobKeys.queue });
    }
  }

  function merge(current: Job | undefined) {
    // An SSE message can be buffered before a cancellation or completion response.
    if (current !== undefined && current.revision > job.revision) {
      return current;
    }
    return !resumed && current !== undefined && !isJobActive(current) && isJobActive(job) ? current : job;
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
      if (job.kind === 'tag' || request.remember_sources != null) {
        void queryClient.invalidateQueries({ queryKey: taggingPreferenceKey });
      }
      if (job.kind === 'archive_music') {
        void queryClient.invalidateQueries({ queryKey: archivePreferenceKey });
      }
      onCreated(job);
    },
  });
}
