import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import type { TFunction } from 'i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { RuleConfig, TaskRule } from '../../api/types';
import { errorLabel } from '../jobs/labels';

const key = ['rules'] as const;

export function useRules() {
  const api = useApi();
  return useQuery({
    queryKey: key,
    queryFn: ({ signal }) => api.listRules(signal),
  });
}

export function useRuleReferences(id?: string) {
  const api = useApi();
  return useQuery({
    queryKey: [...key, id, 'references'],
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
    mutationFn: ({ name, config, original }: RuleDraft) => original
      ? api.updateRule(original.id, { version: original.version, name, config })
      : api.createRule({ name, config }),
    onSettled: () => { void client.invalidateQueries({ queryKey: key }); },
  });
}

export function useDeleteRule() {
  const api = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: (rule: TaskRule) => api.deleteRule(rule.id, rule.version),
    onSettled: () => { void client.invalidateQueries({ queryKey: key }); },
  });
}

export function ruleError(t: TFunction, error: unknown) {
  return error instanceof ApiError ? errorLabel(t, error) : t('rules.failed');
}
