import type { TFunction } from 'i18next';
import { isJobActive, isJobInProgress, isJobInterrupted, type Job, type WorkflowStepSummary } from '../../api/types';

export function workflowStepLabel(t: TFunction, step: WorkflowStepSummary) {
  return t('workflow.stepName', { ordinal: step.ordinal, kind: t(`jobKind.${step.job.kind}`) });
}

export function workflowStepNotRun(run: Job, step: WorkflowStepSummary) {
  return !isJobActive(run) && step.job.state === 'queued';
}

export function currentWorkflowStep(run: Job, steps: readonly WorkflowStepSummary[]) {
  if (isJobActive(run)) return steps.find(({ job }) => isJobInProgress(job)) ?? steps.find(({ job }) => isJobActive(job));
  return steps.find(({ cancelled_with_run, job }) => cancelled_with_run || isJobInterrupted(job));
}
