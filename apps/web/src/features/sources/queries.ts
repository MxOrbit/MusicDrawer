import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useApi } from '../../api/ApiProvider';
import type { Job, SourceConfig } from '../../api/types';
import { applyJobSnapshot, jobKeys } from '../jobs/queries';

export const sourceKeys = {
  list: ['sources', 'list'] as const,
};

export function useSources() {
  const api = useApi();
  return useQuery({
    queryKey: sourceKeys.list,
    queryFn: ({ signal }) => api.listSources(signal),
  });
}

export function useSaveSource(sourceId: string | null, onSaved: () => void) {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (config: SourceConfig) => (sourceId === null ? api.createSource(config) : api.updateSource(sourceId, config)),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: sourceKeys.list });
      onSaved();
    },
  });
}

export function useDeleteSource(onDeleted: () => void) {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => api.deleteSource(id),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: sourceKeys.list });
      onDeleted();
    },
  });
}

/** Runs the saved action of a source once and returns the job it created. The server endpoint is named scan for every action. */
export function useRunSource(onStarted: (job: Job) => void) {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => api.scanSource(id),
    onSuccess: (job) => {
      applyJobSnapshot(queryClient, job);
      void queryClient.invalidateQueries({ queryKey: jobKeys.list });
      onStarted(job);
    },
  });
}
