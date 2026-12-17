import { useDebouncedValue } from '@mantine/hooks';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import type { TFunction } from 'i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import { isJobActive, type Job, type Schedule, type Source, type SourceConfig, type SourceView } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { applyJobSnapshot, jobKeys } from '../jobs/queries';
import { ruleKey } from '../rules/queries';

const sourceKey = ['sources', 'list'] as const;

export function useSources(enabled = true) {
  const api = useApi();
  return useQuery({
    queryKey: sourceKey,
    queryFn: ({ signal }) => api.listSources(signal),
    enabled,
    refetchInterval: ({ state }) => state.data?.some(({ latest_runs }) =>
      latest_runs.some(isJobActive)) ? 2_000 : 15_000,
  });
}

export function useSaveSource(source?: Source) {
  const api = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (config: SourceConfig) => source
      ? api.updateSource(source.id, { config, revision: source.revision })
      : { ...await api.createSource(config), affected_runs: [] },
    onSuccess: async ({ affected_runs: _, ...saved }) => {
      await client.cancelQueries({ queryKey: sourceKey });
      client.setQueryData<SourceView[]>(sourceKey, (current = []) => {
        const existing = current.find(({ id }) => id === saved.id);
        if (existing && existing.revision > saved.revision) return current;
        const retained = new Set(saved.config.plans?.map(({ id }) => id));
        const view = { ...saved, latest_runs: existing?.latest_runs.filter(({ plan_id }) => retained.has(plan_id)) ?? [] };
        return existing ? current.map((entry) => entry.id === saved.id ? view : entry) : [...current, view];
      });
      void client.invalidateQueries({ queryKey: sourceKey });
      void client.invalidateQueries({ queryKey: ruleKey });
      void client.invalidateQueries({ queryKey: ['listeners'] });
    },
  });
}

export function useDeleteSource(source: Source) {
  const api = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: () => api.deleteSource(source.id, source.revision),
    onSuccess: async () => {
      await client.cancelQueries({ queryKey: sourceKey });
      client.setQueryData<SourceView[]>(sourceKey, (current) => current?.filter(({ id }) => id !== source.id));
      void client.invalidateQueries({ queryKey: sourceKey });
      void client.invalidateQueries({ queryKey: ruleKey });
      void client.invalidateQueries({ queryKey: ['listeners'] });
    },
  });
}

export function useRunPlanTrigger(source: Source, planId: string, onStarted: (job: Job) => void) {
  const api = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: (triggerId: string) => api.runPlanTrigger(source.id, planId, triggerId, source.revision),
    onSuccess: (job) => {
      applyJobSnapshot(client, job);
      void client.invalidateQueries({ queryKey: jobKeys.queue });
      void client.invalidateQueries({ queryKey: sourceKey });
      onStarted(job);
    },
    onError: (error) => {
      if (error instanceof ApiError && (error.status === 404 || error.status === 409)) {
        void client.invalidateQueries({ queryKey: sourceKey });
      }
    },
  });
}

export function useSchedulePreview(schedule: Schedule | null) {
  const api = useApi();
  const key = JSON.stringify(schedule);
  const [debounced] = useDebouncedValue(key, 350);
  return useQuery({
    queryKey: ['sources', 'preview', schedule],
    queryFn: ({ signal }) => api.previewSchedule(schedule!, signal),
    enabled: schedule !== null && key === debounced,
    retry: false,
    staleTime: 15_000,
    refetchInterval: ({ state }) => state.data === undefined ? false : Math.max(1_000, Math.min(60_000, state.data.next_at - Date.now() + 1_000)),
  });
}

export function sourceError(t: TFunction, error: unknown, fallback: string) {
  if (error instanceof ApiError && error.code === 'source_conflict' && fallback === 'sources.form.saveFailed') {
    return t('sources.form.conflict');
  }
  return error instanceof ApiError ? errorLabel(t, error) : t(fallback);
}
