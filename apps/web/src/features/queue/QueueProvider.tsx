import { useIsMutating, useQuery } from '@tanstack/react-query';
import { createContext, useContext, useMemo, type ReactNode } from 'react';
import { useApi } from '../../api/ApiProvider';
import { isJobActive, type Job } from '../../api/types';
import { jobKeys, useJobs } from '../jobs/queries';
import { indexQueue, type QueueGraph } from './graph';

interface QueueState {
  graph: QueueGraph;
  jobs: ReadonlyMap<string, Job>;
  error: boolean;
  pending: boolean;
  refresh: () => void;
}

const QueueContext = createContext<QueueState>({
  graph: indexQueue([]), jobs: new Map(), error: false, pending: false, refresh: () => undefined,
});

/** One polling observer for the whole shell, including active deletion nodes. */
export function QueueProvider({ children }: { children: ReactNode }) {
  const api = useApi();
  const jobs = useJobs();
  const confirmingDeletion = useIsMutating({ mutationKey: jobKeys.deleteDuplicates }) > 0;
  const { data, isError, isPending, refetch } = useQuery({
    queryKey: jobKeys.queue,
    queryFn: ({ signal }) => api.getQueue(signal),
    refetchInterval: (query) =>
      (query.state.data?.length || jobs.data?.some(isJobActive) || confirmingDeletion) ? 3_000 : 15_000,
  });
  const graph = useMemo(() => indexQueue(isError ? [] : data ?? []), [data, isError]);
  const jobMap = useMemo(() => new Map(jobs.data?.map((job) => [job.id, job])), [jobs.data]);
  const value = useMemo(() => ({
    graph, jobs: jobMap, error: isError, pending: isPending,
    refresh: () => { void refetch(); },
  }), [graph, jobMap, isError, isPending, refetch]);

  return <QueueContext.Provider value={value}>{children}</QueueContext.Provider>;
}

export function useQueue() {
  return useContext(QueueContext);
}
