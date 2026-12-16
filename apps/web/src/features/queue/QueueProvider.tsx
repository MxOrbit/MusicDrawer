import { useIsMutating, useQuery, useQueryClient } from '@tanstack/react-query';
import { createContext, useContext, useEffect, useMemo, useRef, type ReactNode } from 'react';
import { useApi } from '../../api/ApiProvider';
import { isJobActive, type Job } from '../../api/types';
import { libraryKeys } from '../files/queries';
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
  const client = useQueryClient();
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
  const seenJobs = useRef<ReadonlyMap<string, Job> | null>(null);
  useEffect(() => {
    if (jobs.data === undefined) return;
    const previous = seenJobs.current;
    seenJobs.current = jobMap;
    const deletionFinished = previous !== null && jobs.data.some((job) =>
      job.kind === 'library_delete' && !isJobActive(job) && previous.get(job.id)?.status !== job.status);
    if (deletionFinished) {
      void client.invalidateQueries({ queryKey: jobKeys.history });
      void client.invalidateQueries({ queryKey: libraryKeys.all });
      void client.invalidateQueries({ queryKey: ['viewer'] });
    }
  }, [client, jobMap, jobs.data]);
  const value = useMemo(() => ({
    graph, jobs: jobMap, error: isError, pending: isPending,
    refresh: () => { void refetch(); },
  }), [graph, jobMap, isError, isPending, refetch]);

  return <QueueContext.Provider value={value}>{children}</QueueContext.Provider>;
}

export function useQueue() {
  return useContext(QueueContext);
}
