import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useEffect, useRef } from 'react';
import { useApi } from '../../api/ApiProvider';
import { isJobActive, type Job } from '../../api/types';
import { jobKeys } from './queries';

const ACTIVE_POLL_MS = 3_000;
const workflowKey = (id: string) => [...jobKeys.detail(id), 'workflow'] as const;
const attemptsKey = (id: string) => [...jobKeys.detail(id), 'attempts'] as const;
type JobState = Pick<Job, 'id' | 'status'>;

function useRefreshOnStatus(job: JobState, keyFor: typeof workflowKey | typeof attemptsKey, enabled = true) {
  const queryClient = useQueryClient();
  const previous = useRef(job.status);
  useEffect(() => {
    if (previous.current === job.status) return;
    previous.current = job.status;
    if (enabled) void queryClient.invalidateQueries({ queryKey: keyFor(job.id), exact: true });
  }, [enabled, job.id, job.status, keyFor, queryClient]);
}

export function useWorkflowSummary(job: JobState, enabled = true) {
  const api = useApi();
  useRefreshOnStatus(job, workflowKey, enabled);
  return useQuery({
    queryKey: workflowKey(job.id),
    queryFn: ({ signal }) => api.getWorkflowSummary(job.id, signal),
    enabled,
    refetchInterval: isJobActive(job) ? ACTIVE_POLL_MS : false,
    retry: false,
  });
}

export function useJobAttempts(job: Job) {
  const api = useApi();
  useRefreshOnStatus(job, attemptsKey);
  return useQuery({
    queryKey: attemptsKey(job.id),
    queryFn: ({ signal }) => api.getJobAttempts(job.id, signal),
    refetchInterval: isJobActive(job) ? ACTIVE_POLL_MS : false,
    retry: false,
  });
}
