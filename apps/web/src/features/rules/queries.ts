import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import type { TFunction } from 'i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { AffectedRuns, RuleConfig, TaskRule } from '../../api/types';
import { errorLabel } from '../jobs/labels';

export const ruleKey = ['rules'] as const;

export function useRules() {
  const api = useApi();
  return useQuery({
    queryKey: ruleKey,
    queryFn: ({ signal }) => api.listRules(signal),
  });
}

export function useRuleReferences(id?: string) {
  const api = useApi();
  return useQuery({
    queryKey: [...ruleKey, id, 'references'],
    enabled: id !== undefined,
    queryFn: ({ signal }) => api.getRuleReferences(id!, signal),
  });
}

interface RuleDraft {
  name: string;
  config: RuleConfig;
  original?: TaskRule;
}

export function useSaveRule() {
  const api = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: async ({ name, config, original }: RuleDraft): Promise<TaskRule & AffectedRuns> => original
      ? api.updateRule(original.id, { version: original.version, name, config })
      : { ...await api.createRule({ name, config }), affected_runs: [] },
    onSuccess: ({ affected_runs: _, ...rule }) => {
      client.setQueryData<TaskRule[]>(ruleKey, (current) => current && (current.some(({ id }) => id === rule.id)
        ? current.map((entry) => entry.id === rule.id && entry.version <= rule.version ? rule : entry)
        : [...current, rule]));
    },
    onSettled: () => { void client.invalidateQueries({ queryKey: ruleKey }); },
  });
}

export function useDeleteRule() {
  const api = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: (rule: TaskRule) => api.deleteRule(rule.id, rule.version),
    onSettled: () => { void client.invalidateQueries({ queryKey: ruleKey }); },
  });
}

export function ruleError(t: TFunction, error: unknown) {
  return error instanceof ApiError ? errorLabel(t, error) : t('rules.failed');
}
