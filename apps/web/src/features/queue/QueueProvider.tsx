import { useLocalStorage } from '@mantine/hooks';
import { useIsMutating, useQuery, useQueryClient } from '@tanstack/react-query';
import { createContext, useCallback, useContext, useEffect, useMemo, useReducer, useRef, type ReactNode } from 'react';
import { useApi } from '../../api/ApiProvider';
import { isJobActive, type Job } from '../../api/types';
import { refreshCurrentFiles } from '../files/queries';
import { jobKeys, useJobs } from '../jobs/queries';
import { useListeners } from '../listeners/useListeners';
import { indexQueue, type QueueGraph } from './graph';
import { listenerDismissalKey, projectQueue, type ListenerDismissals, type ListenerReminder, type QueueEntry } from './listenerQueue';

interface QueueState {
  graph: QueueGraph;
  jobs: ReadonlyMap<string, Job>;
  entries: QueueEntry[];
  activeCount: number;
  dismiss: (directory: string, reminder: ListenerReminder, id: string) => void;
  error: boolean;
  pending: boolean;
  refresh: () => void;
}

const QueueContext = createContext<QueueState>({
  graph: indexQueue([]), jobs: new Map(), entries: [], activeCount: 0, dismiss: () => undefined,
  error: false, pending: false, refresh: () => undefined,
});

/** The shell shares one queue graph and one directory projection across its views. */
export function QueueProvider({ children }: { children: ReactNode }) {
  const api = useApi();
  const client = useQueryClient();
  const jobs = useJobs();
  const { data: listenerViews, isError: listenerError, isPending: listenerPending, refetch: refetchListeners } = useListeners();
  const [dismissed, setDismissed] = useLocalStorage<ListenerDismissals>({
    key: 'musicdrawer.listener-dismissals', defaultValue: {}, getInitialValueInEffect: false,
  });
  const dismiss = useCallback((directory: string, reminder: ListenerReminder, id: string) => {
    setDismissed((previous) => ({ ...previous, [listenerDismissalKey(directory, reminder)]: id }));
  }, [setDismissed]);
  const confirmingDeletion = useIsMutating({ mutationKey: jobKeys.deleteDuplicates }) > 0;
  const { data, isError, isPending, refetch } = useQuery({
    queryKey: jobKeys.queue,
    queryFn: ({ signal }) => api.getQueue(signal),
    refetchInterval: (query) =>
      (query.state.data?.length || jobs.data?.some(isJobActive) || confirmingDeletion) ? 3_000 : 15_000,
  });
  const graph = useMemo(() => indexQueue(isError ? [] : data ?? []), [data, isError]);
  const [clock, updateClock] = useReducer((version: number) => version + 1, 0);
  const { entries, activeCount, expiresAt } = useMemo(() =>
    projectQueue(graph, listenerViews ?? [], dismissed, Date.now()), [graph, listenerViews, dismissed, clock]);
  useEffect(() => {
    if (expiresAt === null) return;
    let timer: number;
    const checkDeadline = () => {
      window.clearTimeout(timer);
      const remaining = expiresAt - Date.now();
      if (remaining <= 0) updateClock();
      else timer = window.setTimeout(checkDeadline, remaining);
    };
    checkDeadline();
    document.addEventListener('visibilitychange', checkDeadline);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', checkDeadline);
    };
  }, [expiresAt]);
  const jobMap = useMemo(() => new Map(jobs.data?.map((job) => [job.id, job])), [jobs.data]);
  const seenJobs = useRef<ReadonlyMap<string, Job> | null>(null);
  useEffect(() => {
    if (jobs.data === undefined) return;
    const previous = seenJobs.current;
    seenJobs.current = jobMap;
    if (previous === null) return;
    const terminalChanges = jobs.data.filter((job) => {
      const before = previous.get(job.id);
      return !isJobActive(job) && (before?.state !== job.state || before.result !== job.result
        || before.reminders.needs_review !== job.reminders.needs_review
        || before.reminders.related_incomplete !== job.reminders.related_incomplete);
    });
    if (terminalChanges.length > 0) void client.invalidateQueries({ queryKey: jobKeys.history });
    // Also cover a short edit that finishes before this tab receives its first inventory event.
    if (terminalChanges.some((job) => job.kind === 'library_delete' || job.kind === 'refine' || job.kind === 'tag')) {
      void refreshCurrentFiles(client);
      void client.invalidateQueries({ queryKey: ['viewer'] });
    }
  }, [client, jobMap, jobs.data]);
  const refresh = useCallback(() => {
    void refetch();
    void refetchListeners();
  }, [refetch, refetchListeners]);
  const value = useMemo(() => ({
    graph, jobs: jobMap, entries, activeCount, dismiss, refresh,
    error: isError || listenerError, pending: isPending || listenerPending,
  }), [graph, jobMap, entries, activeCount, dismiss, refresh, isError, listenerError, isPending, listenerPending]);

  return <QueueContext.Provider value={value}>{children}</QueueContext.Provider>;
}

export function useQueue() {
  return useContext(QueueContext);
}
