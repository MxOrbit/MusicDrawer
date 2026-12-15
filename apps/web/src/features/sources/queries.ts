import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useApi } from '../../api/ApiProvider';
import type { Job, Source, SourceActionKind, SourceConfig } from '../../api/types';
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

export function useSaveSource(sourceId: string | null, onSaved: (source: Source, includeExisting: boolean) => void) {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ config }: { config: SourceConfig; includeExisting: boolean }) =>
      sourceId === null ? api.createSource(config) : api.updateSource(sourceId, config),
    onSuccess: (source, { includeExisting }) => {
      queryClient.setQueryData<Source[]>(sourceKeys.list, (current = []) =>
        [...current.filter(({ id }) => id !== source.id), source],
      );
      void queryClient.invalidateQueries({ queryKey: sourceKeys.list });
      onSaved(source, includeExisting);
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

export function useRunSource(kind: 'scan' | 'backfill', onStarted: (job: Job) => void) {
  const api = useApi();
  return useSourceJobMutation((id: string) => kind === 'scan' ? api.scanSource(id) : api.backfillSource(id), onStarted);
}

export function useRunSourceRule(onStarted: (job: Job) => void) {
  const api = useApi();
  return useSourceJobMutation(
    ({ id, kind }: { id: string; kind: SourceActionKind }) => api.runSource(id, kind),
    onStarted,
  );
}

function useSourceJobMutation<T>(mutationFn: (value: T) => Promise<Job>, onStarted: (job: Job) => void) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn,
    onSuccess: (job) => {
      applyJobSnapshot(queryClient, job);
      void queryClient.invalidateQueries({ queryKey: jobKeys.list });
      onStarted(job);
    },
  });
}
