import { Alert, Button, Group, Menu, Stack, Text, Tooltip } from '@mantine/core';
import { useMutation } from '@tanstack/react-query';
import { useId, useRef, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import { isJobActive, isJobCancelling, type CancelPreview, type CancelScope, type Job, type WorkflowStepSummary } from '../../api/types';
import { errorLabel } from './labels';
import { useCancelJob } from './queries';
import { workflowStepLabel } from './workflow';
import { useWorkflowSummary } from './workflowQueries';
import { MotionModal as Modal } from '../../app/MotionModal';

type CancelActionsProps = {
  job: Pick<Job, 'id' | 'kind' | 'state' | 'stages'>;
  currentStep?: WorkflowStepSummary;
  steps?: readonly WorkflowStepSummary[];
  renderTrigger?: (request: () => void, busy: boolean, label: string) => ReactNode;
};

export function WorkflowCancelActions(props: CancelActionsProps) {
  return <CancelActions {...props} workflow />;
}

export function CancelActions({
  job, currentStep, steps, renderTrigger, workflow = job.kind === 'workflow',
}: CancelActionsProps & { workflow?: boolean }) {
  const { t } = useTranslation();
  const api = useApi();
  const cancel = useCancelJob(job.id);
  const preview = useMutation({ mutationFn: (scope: CancelScope) => api.getCancelPreview(job.id, scope) });
  const [dialog, setDialog] = useState<{ preview: CancelPreview; changed: boolean } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const hintId = useId();
  const acting = useRef(false);
  const loadSteps = workflow && steps === undefined && dialog !== null;
  const summary = useWorkflowSummary(job, loadSteps);
  const cancelling = isJobCancelling(job) || (currentStep !== undefined && isJobCancelling(currentStep.job));
  const busy = preview.isPending || cancel.pending;
  const active = isJobActive(job);
  const stepState = currentStep?.job.state;
  const stepAllowed = stepState === 'running' || stepState === 'waiting';
  const keepChanges = t('workflow.cancelKeepsChanges');
  const runLabel = t(workflow ? 'workflow.cancelRun' : 'jobControl.cancel');

  async function check(scope: CancelScope) {
    try {
      return await preview.mutateAsync(scope);
    } catch (failure) {
      setError(failure instanceof ApiError ? errorLabel(t, failure) : t('workflow.cancelPreviewFailed'));
      return null;
    }
  }

  async function submit(accepted: CancelPreview, retryResumable = true) {
    setError(null);
    try {
      await cancel.mutateAsync({ scope: accepted.scope, confirmation: accepted });
      setDialog(null);
    } catch (failure) {
      if (failure instanceof ApiError && failure.status === 409) {
        const latest = await check(accepted.scope);
        if (retryResumable && latest?.recovery === 'resume' && latest.step_id === accepted.step_id) {
          await submit(latest, false);
          return;
        }
        // A different step or any remaining recovery risk needs a fresh decision.
        setDialog(latest ? { preview: latest, changed: true } : null);
      } else {
        setError(failure instanceof ApiError ? errorLabel(t, failure) : t('jobControl.cancelFailed'));
      }
    }
  }

  async function request(scope: CancelScope) {
    if (acting.current || busy || cancelling) return;
    acting.current = true;
    try {
      setError(null);
      const latest = await check(scope);
      if (!latest) return;
      const changed = scope === 'step' && latest.step_id !== currentStep?.job.id;
      if (latest.recovery === 'resume' && !changed) {
        await submit(latest);
      } else {
        setDialog({ preview: latest, changed });
      }
    } finally {
      acting.current = false;
    }
  }

  function close() {
    if (busy) return;
    setDialog(null);
    setError(null);
  }

  const accepted = dialog?.preview;
  const visibleSteps = steps ?? summary.data?.steps ?? [];
  const step = visibleSteps.find(({ job }) => job.id === accepted?.step_id);
  const stepName = step && workflow ? workflowStepLabel(t, step) : t(`jobKind.${step?.job.kind ?? job.kind}`);
  const later = accepted?.scope === 'run' && workflow
    ? visibleSteps.filter((item) => item.ordinal > (step?.ordinal ?? 0) && isJobActive(item.job))
    : [];
  const stepEffect = accepted?.scope === 'step';
  const unavailable = stepEffect ? 'workflow.cancelStepUnavailable'
    : workflow ? 'workflow.cancelRunUnavailable' : 'workflow.cancelJobUnavailable';
  const failure = error ? <Alert color="red" role="alert" p="xs">{error}</Alert> : null;

  return (
    <>
      {active && cancelling && !renderTrigger ? <Text size="sm" c="dimmed" role="status">{t('jobControl.cancelRequested')}</Text> : null}
      {active && renderTrigger ? renderTrigger(() => void request('run'), busy || cancelling, cancelling ? t('jobControl.cancelRequested') : runLabel) : null}
      {active && !cancelling && !renderTrigger ? (
        workflow ? (
          <Menu position="bottom-end" shadow="sm">
            <Menu.Target>
              <Button size="compact-sm" variant="subtle" color="red" loading={busy}>{t('controls.cancel')}</Button>
            </Menu.Target>
            <Menu.Dropdown maw="min(22rem, calc(100vw - 2rem))">
              {stepAllowed ? (
                <Menu.Item aria-label={t('workflow.cancelStep')} aria-describedby={`${hintId}-step`} onClick={() => void request('step')}>
                  <Text component="span" display="block" size="sm" fw={600}>{t('workflow.cancelStep')}</Text>
                  <Text id={`${hintId}-step`} component="span" display="block" size="xs" c="dimmed">{t('workflow.cancelStepEffect')}</Text>
                </Menu.Item>
              ) : null}
              <Menu.Item aria-label={runLabel} aria-describedby={`${hintId}-run`} onClick={() => void request('run')}>
                <Text component="span" display="block" size="sm" fw={600}>{runLabel}</Text>
                <Text id={`${hintId}-run`} component="span" display="block" size="xs" c="dimmed">{t('workflow.cancelRunEffect')}</Text>
              </Menu.Item>
              <Menu.Label>{keepChanges}</Menu.Label>
            </Menu.Dropdown>
          </Menu>
        ) : (
          <Tooltip label={keepChanges} withArrow multiline maw="min(18rem, calc(100vw - 2rem))" events={{ hover: true, focus: true, touch: false }}>
            <Button size="compact-sm" variant="subtle" color="red" loading={busy} aria-description={keepChanges} onClick={() => void request('run')}>
              {runLabel}
            </Button>
          </Tooltip>
        )
      ) : null}
      {!accepted ? failure : null}
      {accepted ? (
        <Modal
          opened
          onClose={close}
          title={stepEffect ? t('workflow.cancelStep') : runLabel}
          centered
          closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: busy }}
          closeOnClickOutside={!busy}
          closeOnEscape={!busy}
        >
          <Stack gap="sm">
            {dialog.changed ? <Alert color="yellow" role="status">{t('workflow.cancelPreviewChanged')}</Alert> : null}
            {workflow ? <Text size="sm">{t(stepEffect ? 'workflow.cancelStepEffect' : 'workflow.cancelRunEffect')}</Text> : null}
            <Text size="sm">{keepChanges}</Text>
            {step && workflow ? <Text size="sm"><strong>{t('workflow.cancelAffectedStep')}</strong> · {stepName}</Text> : null}
            {later.length > 0 ? (
              <div>
                <Text size="sm" fw={600}>{t('workflow.cancelLaterSteps')}</Text>
                <ul>{later.map((item) => <li key={item.key}>{workflowStepLabel(t, item)}</li>)}</ul>
              </div>
            ) : null}
            {loadSteps && summary.isError && summary.data === undefined ? (
              <Alert color="red" role="alert">
                <Group justify="space-between">
                  <Text size="sm">{t('workflow.loadFailed')}</Text>
                  <Button size="compact-sm" variant="default" onClick={() => void summary.refetch()}>{t('detail.retry')}</Button>
                </Group>
              </Alert>
            ) : null}
            {accepted.recovery === 'restart' && (!loadSteps || summary.data) ? (
              <Text size="sm">{t(stepEffect ? 'workflow.cancelStepRestart' : 'workflow.cancelRestart', { step: stepName })}</Text>
            ) : null}
            {accepted.recovery === 'unavailable' ? <Text size="sm">{t(unavailable, { step: stepName })}</Text> : null}
            {failure}
            <Group gap="xs" justify="flex-end">
              <Button variant="default" disabled={busy} onClick={close} data-autofocus>{t('jobControl.keepRunning')}</Button>
              <Button color="red" loading={busy || (loadSteps && summary.isFetching)}
                disabled={!active || cancelling || (loadSteps && summary.data === undefined)}
                onClick={async () => {
                  if (acting.current) return;
                  acting.current = true;
                  try {
                    await submit(accepted);
                  } finally {
                    acting.current = false;
                  }
                }}>
                {t('jobControl.confirmCancel')}
              </Button>
            </Group>
          </Stack>
        </Modal>
      ) : null}
    </>
  );
}
