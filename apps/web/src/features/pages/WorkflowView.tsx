import { Badge, Button, Group, NativeSelect, Text, VisuallyHidden } from '@mantine/core';
import { IconInfoCircle } from '@tabler/icons-react';
import { useEffect, type ReactNode } from 'react';
import { isListenerJob } from '../queue/listenerQueue';
import { useTranslation } from 'react-i18next';
import { Link, useSearchParams } from 'react-router';
import { isJobActive, isJobInterrupted, processedCount, type Job, type WorkflowStepSummary, type WorkflowSummary } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { WorkflowCancelActions } from '../jobs/CancelActions';
import { JobFailureAlert } from '../jobs/FileDiagnostics';
import { JobRecoveryNotice } from '../jobs/JobRecoveryNotice';
import { JobStream } from '../jobs/JobStreams';
import { jobScopeLabel, runStatusLabel } from '../jobs/labels';
import { useJobStats } from '../jobs/queries';
import { RunStatusBadges } from '../jobs/StatusBadge';
import { RunBackLink } from '../listeners/ListenerPage';
import { currentWorkflowStep, workflowStepLabel, workflowStepNotRun } from '../jobs/workflow';
import { JobStateLine } from '../queue/JobStateLine';
import { JobQueueDetails, QueuePath } from '../queue/QueueWaits';
import { ResumeButton } from '../queue/ResumeButton';
import { TriggerChip } from '../queue/TriggerChip';
import { useShell } from '../shell/ShellContext';
import page from './Page.module.css';
import classes from './WorkflowView.module.css';

function StepStatus({ run, step }: { run: Job; step: WorkflowStepSummary }) {
  const { t } = useTranslation();
  return workflowStepNotRun(run, step)
    ? <Badge variant="light" color="gray" size="sm">{t('workflow.notRun')}</Badge>
    : <RunStatusBadges run={step.job} compact />;
}

function StepMetrics({ run, step }: { run: Job; step: WorkflowStepSummary }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const started = !workflowStepNotRun(run, step) && step.job.state !== 'queued';
  const stats = useJobStats(step.job, started).data;
  if (!started) return null;
  return (
    <span className={`${classes.metrics} live-value`}>
      {t('queue.processed', { count: processedCount(step.job) })}
      {stats?.duration_ms != null ? (
        <span><VisuallyHidden>{t('jobControl.runTime')} </VisuallyHidden>{format.duration(stats.duration_ms)}</span>
      ) : null}
      {step.job.failed > 0 ? <span className={classes.failures}>{t('workflow.failedFiles', { count: step.job.failed })}</span> : null}
      {stats && stats.network_requests > 0 ? (
        <span>{t('workflow.networkRequests', { count: stats.network_requests })}</span>
      ) : null}
    </span>
  );
}

export function WorkflowView({ job, summary, renderResults }: { job: Job; summary: WorkflowSummary; renderResults: (job: Job) => ReactNode }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const { open, close, request } = useShell();
  const [search, setSearch] = useSearchParams();
  const steps = summary.steps;
  const active = isJobActive(job);
  const current = currentWorkflowStep(job, steps);
  const pinned = steps.find(({ ordinal }) => String(ordinal) === search.get('step'));
  const defaultStep = current ?? steps.findLast((step) => !workflowStepNotRun(job, step)) ?? steps[0]!;
  const selected = pinned ?? defaultStep;
  const following = t('workflow.followCurrent');
  const stepLabel = workflowStepLabel(t, selected);
  const multipleSteps = steps.length > 1;

  useEffect(() => {
    if (request?.mode === 'job' && request.jobId !== selected.job.id) close();
    if ((request?.mode === 'file' || request?.mode === 'record') && !search.has('file')
        && request.jobId !== undefined && request.jobId !== selected.job.id) close();
  }, [close, request, search, selected.job.id]);

  function stepSearch(target: WorkflowStepSummary | undefined) {
    const params = new URLSearchParams(search);
    if ((target ?? defaultStep).job.id !== selected.job.id) params.delete('file');
    if (target) params.set('step', String(target.ordinal));
    else params.delete('step');
    return params;
  }

  return (
    <div className={page.page}>
      {active ? <JobStream jobId={job.id} /> : null}
      <div className={page.header}>
        <div className={page.jobTitle}>
          <RunBackLink job={job} />
          <h2 className={page.title}>{isListenerJob(job)
            ? `${t('listenerDetail.batch')} · ${job.origin?.plan_name}` : t('jobKind.workflow')}</h2>
          <RunStatusBadges run={job} />
          <TriggerChip job={job} />
          <span className={page.meta}>
            {job.selected_count != null ? jobScopeLabel(t, job) : <QueuePath path={job.directory} directory />} · {format.dateTime(job.created_at)}
          </span>
        </div>
        <div className={page.actions}>
          <WorkflowCancelActions job={job} currentStep={current} steps={steps} />
          <ResumeButton job={job} restartStepName={current ? workflowStepLabel(t, current) : undefined} compact />
        </div>
      </div>
      <div className={classes.overview}>
        <Group gap="xs">
          {multipleSteps && active && current ? (
            <Text ff="monospace" size="sm" fw={600}>{t('runProgress.step', {
              ordinal: current.ordinal, total: steps.length, kind: t(`jobKind.${current.job.kind}`),
            })}</Text>
          ) : null}
          <Text ff="monospace" size="sm" c="dimmed">{t('workflow.involvedFiles', { count: summary.involved_files })}</Text>
        </Group>
        <JobStateLine job={job} />
        {selected !== current || !isJobInterrupted(selected.job) ? <JobRecoveryNotice job={job} /> : null}
        {job.failure || job.reason ? <JobFailureAlert job={job} /> : null}
        <JobQueueDetails jobId={job.id} />

        {multipleSteps ? <nav aria-label={t('workflow.steps')} className={classes.desktop}>
          {pinned ? (
            <Link className={classes.follow} to={{ search: stepSearch(undefined).toString() }} preventScrollReset>
              {following}
            </Link>
          ) : null}
          <ol className={classes.steps}>
            {steps.map((step) => (
              <li key={step.key}>
                <Link
                  className={classes.step}
                  aria-current={step === selected ? 'step' : undefined}
                  to={{ search: stepSearch(step).toString() }}
                  preventScrollReset
                >
                  <span className={classes.stepTitle}>{workflowStepLabel(t, step)}</span>
                  <div className={classes.stepState}>
                    <StepStatus run={job} step={step} />
                    {active && step === current ? <span className={classes.current}>{t('workflow.currentStep')}</span> : null}
                  </div>
                  <StepMetrics run={job} step={step} />
                </Link>
              </li>
            ))}
          </ol>
        </nav> : null}
        {multipleSteps ? <div className={classes.mobile}>
          <NativeSelect
            label={t('workflow.steps')}
            value={pinned?.ordinal.toString() ?? ''}
            onChange={({ currentTarget }) => {
              const target = steps.find(({ ordinal }) => String(ordinal) === currentTarget.value);
              setSearch(stepSearch(target), { preventScrollReset: true });
            }}
            data={[
              { value: '', label: following },
              ...steps.map((step) => ({
                value: String(step.ordinal),
                label: `${workflowStepLabel(t, step)} · ${workflowStepNotRun(job, step) ? t('workflow.notRun') : runStatusLabel(t, step.job)}`,
              })),
            ]}
          />
        </div> : null}
      </div>

      <section className={classes.results} aria-label={t('workflow.stepResults')}>
        <Group justify="space-between" gap="xs">
          <Group gap="xs">
            <h3 className={classes.resultTitle}>{stepLabel}</h3>
            <StepStatus run={job} step={selected} />
            <div className={classes.mobile}><StepMetrics run={job} step={selected} /></div>
          </Group>
          <Button
            variant="default"
            size="compact-sm"
            leftSection={<IconInfoCircle size={14} aria-hidden />}
            onClick={() => open({ mode: 'job', jobId: selected.job.id })}
          >
            {t('workflow.stepDetails')}
          </Button>
        </Group>
        {(active && selected === current) || workflowStepNotRun(job, selected) ? null : <JobStateLine job={selected.job} />}
        <JobRecoveryNotice job={selected.job} />
        <JobFailureAlert job={selected.job} />
        {workflowStepNotRun(job, selected) ? (
          <Text size="sm" c="dimmed">{t('fileList.noResults')}</Text>
        ) : renderResults(selected.job)}
      </section>
    </div>
  );
}
