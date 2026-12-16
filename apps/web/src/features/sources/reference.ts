import type { SourceView } from '../../api/types';

export interface PlanLocation {
  directory: string;
  plan_id: string;
  step_id?: string;
}

export function planHref({ directory, plan_id, step_id }: PlanLocation) {
  const params = new URLSearchParams({ directory, plan: plan_id });
  if (step_id) params.set('step', step_id);
  return `/automation?${params}`;
}

export function findPlan(sources: readonly SourceView[], { directory, plan_id, step_id }: PlanLocation) {
  const source = sources.find((entry) => entry.config.directory === directory);
  const plan = source?.config.plans?.find(({ id }) => id === plan_id);
  const stepIndex = step_id === undefined ? -1 : (plan?.steps.findIndex(({ id }) => id === step_id) ?? -1);
  return { source, plan, stepIndex };
}
