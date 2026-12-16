import { Alert, Button, Group, Loader, SegmentedControl, Text } from '@mantine/core';
import { IconArrowLeft, IconInfoCircle, IconTag } from '@tabler/icons-react';
import { useEffect, useRef, useState, type ReactNode } from 'react';
import { isListenerJob } from '../queue/listenerQueue';
import { useTranslation } from 'react-i18next';
import { Link, useParams } from 'react-router';
import { ApiError } from '../../api/errors';
import { isJobActive, isMainQueueNode, processedCount, type Job, type JobOutcome, type WorkflowStepSummary } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { CleanupResults } from '../cleanup/CleanupResults';
import { jobView, useViewState } from '../console/viewStore';
import { DuplicatesPanel } from '../duplicates/DuplicatesPanel';
import { FileBrowser } from '../files/FileBrowser';
import { jobFileKeys } from '../files/queries';
import { JobFailureAlert } from '../jobs/FileDiagnostics';
import { JobCancelButton } from '../jobs/JobCancelButton';
import { JobRecoveryNotice } from '../jobs/JobRecoveryNotice';
import { JobStream } from '../jobs/JobStreams';
import { errorLabel, jobScopeLabel } from '../jobs/labels';
import { OutcomeFilter } from '../jobs/OutcomeFilter';
import { useJob, useOutcomeCounts, useReasonCounts } from '../jobs/queries';
import { useWorkflowSummary } from '../jobs/workflowQueries';
import { applicableOutcomes, DEFAULT_OUTCOMES, resolveOutcomes, sameOutcomes } from '../jobs/outcomes';
import { StatusBadge } from '../jobs/StatusBadge';
import { LibraryDeletionResults } from '../library/LibraryDeletionResults';
import { RunBackLink } from '../listeners/ListenerPage';
import { useQueue } from '../queue/QueueProvider';
import { JobQueueDetails, QueuePath } from '../queue/QueueWaits';
import { JobStateLine } from '../queue/JobStateLine';
import { ResumeButton } from '../queue/ResumeButton';
import { TriggerChip } from '../queue/TriggerChip';
import { useShell } from '../shell/ShellContext';
import { useQueryClient } from '@tanstack/react-query';
import { WorkflowView } from './WorkflowView';
import classes from './Page.module.css';

/** A run and the results of the selected step. */
export function JobPage() {
  const { t } = useTranslation();
  const { id = '' } = useParams();
  const job = useJob(id);
  const { graph } = useQueue();

  if (job.data !== undefined) {
    const node = graph.byJob.get(id)?.find(isMainQueueNode);
    const current = node && isJobActive(job.data)
      ? { ...job.data, status: node.status, progress: job.data.progress ?? (job.data.kind === 'workflow' ? undefined : node.progress) }
      : job.data;
    if (current.kind === 'workflow') return <WorkflowJobPage key={current.id} job={current} />;
    return (
      <JobFrame key={current.id} job={current}>
        <StepResults job={current} />
      </JobFrame>
    );
  }
  if (job.isError) {
    const notFound = job.error instanceof ApiError && job.error.status === 404;
    return (
      <div className={classes.page}>
        <Link className={classes.back} to="/" aria-label={t('library.backLabel')}><IconArrowLeft size={14} aria-hidden />{t('library.back')}</Link>
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{notFound ? t('detail.notFound') : job.error instanceof ApiError ? errorLabel(t, job.error) : t('detail.loadFailed')}</Text>
            {notFound ? null : <Button size="compact-sm" variant="default" onClick={() => void job.refetch()}>{t('detail.retry')}</Button>}
          </Group>
        </Alert>
      </div>
    );
  }
  return (
    <div className={classes.page}>
      <Group justify="center" p="xl" role="status" aria-label={t('detail.loading')}><Loader size="sm" /></Group>
    </div>
  );
}

function WorkflowJobPage({ job }: { job: Job }) {
  const { t } = useTranslation();
  const summary = useWorkflowSummary(job);
  const step = summary.data?.steps[0];
  if (summary.data && step) {
    if (summary.data.steps.length > 1) {
      return <WorkflowView job={job} summary={summary.data} renderResults={(child) => <StepResults key={child.id} job={child} />} />;
    }
    return <JobFrame job={step.job} run={job} step={step}><StepResults key={step.job.id} job={step.job} /></JobFrame>;
  }
  return (
    <div className={classes.page}>
      <Link className={classes.back} to="/" aria-label={t('library.backLabel')}><IconArrowLeft size={14} aria-hidden />{t('library.back')}</Link>
      {summary.isPending ? (
        <Group justify="center" p="xl" role="status" aria-label={t('detail.loading')}><Loader size="sm" /></Group>
      ) : (
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{t('workflow.loadFailed')}</Text>
            <Button size="compact-sm" variant="default" onClick={() => void summary.refetch()}>{t('detail.retry')}</Button>
          </Group>
        </Alert>
      )}
    </div>
  );
}

function StepResults({ job }: { job: Job }) {
  if (job.kind === 'cleanup_scan') return <CleanupResults job={job} />;
  if (job.kind === 'library_delete') return <LibraryDeletionResults job={job} />;
  return <JobResults job={job} />;
}

function JobFrame({ job, run = job, step, children }: { job: Job; run?: Job; step?: WorkflowStepSummary; children: ReactNode }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const { open } = useShell();
  const active = isJobActive(run);
  const cleanup = job.kind === 'cleanup_scan';
  const folder = job.directory === '' ? t('directoryPicker.root') : `/${job.directory}`;
  const listener = isListenerJob(run);
  const repeat = !listener && !active && run === job && job.selected_count == null && (cleanup || (job.kind === 'scan' && !job.can_resume));

  return (
    <div className={classes.page}>
      {active ? <JobStream jobId={run.id} /> : null}
      <div className={classes.header}>
        <div className={classes.jobTitle}>
          <RunBackLink job={run} />
          <h2 className={classes.title}>{listener ? `${t('listenerDetail.batch')} · ${run.origin?.plan_name} · ` : ''}{t(`jobKind.${job.kind}`)}</h2>
          <StatusBadge status={run.status} />
          <TriggerChip job={run} />
          <span className={classes.meta}>
            {job.selected_count != null ? jobScopeLabel(t, job) : <QueuePath path={job.directory} directory />} · {format.dateTime(job.created_at)}
          </span>
        </div>
        <div className={classes.actions}>
          <JobCancelButton job={run} step={step} />
          <ResumeButton job={run} restartStepName={step ? t(`jobKind.${step.job.kind}`) : undefined} />
          {repeat ? (
            <Button
              variant="default"
              size="compact-sm"
              onClick={() => open({
                mode: 'action',
                kind: cleanup ? 'cleanup_scan' : 'scan',
                target: { kind: 'folder', directory: job.directory },
              })}
            >
              {cleanup ? t('cleanup.scanAgain') : t('jobState.scanAgain', { folder })}
            </Button>
          ) : null}
          <Button variant="default" size="compact-sm" leftSection={<IconInfoCircle size={14} aria-hidden />} onClick={() => open({ mode: 'job', jobId: job.id })}>
            {t('inspector.details')}
          </Button>
        </div>
      </div>

      {run.status === 'interrupted' ? <JobRecoveryNotice job={run} /> : (
        <JobStateLine job={job.status === 'running' && run.status === 'running' ? job : run} />
      )}
      {run !== job ? <JobFailureAlert job={run} /> : null}
      <JobFailureAlert job={job} />
      <JobQueueDetails jobId={run.id} />
      {children}
    </div>
  );
}

function JobResults({ job }: { job: Job }) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const { open } = useShell();
  const view = jobView(job.id);
  const [state, update] = useViewState(view);
  const [duplicatesView, setDuplicatesView] = useState<'groups' | 'files'>('groups');
  const [outcomePending, setOutcomePending] = useState(false);
  const [filterReset, setFilterReset] = useState(0);
  const reasonRef = useRef<HTMLSelectElement>(null);
  const outcomeCounts = useOutcomeCounts(job).data;
  const reasonCounts = useReasonCounts(job, true).data;
  const outcomes = state.outcomes ?? DEFAULT_OUTCOMES;
  const noneSelected = Array.isArray(state.outcomes) && state.outcomes.length === 0;
  const offered = applicableOutcomes(job.kind, outcomeCounts);
  // Choosing exactly what the default shows goes back to the default, so it follows the job's types.
  const chooseOutcomes = (next: JobOutcome[]) => {
    const chosen = next.filter((outcome) => offered.includes(outcome));
    const isDefault = sameOutcomes(chosen, DEFAULT_OUTCOMES.filter((outcome) => offered.includes(outcome)));
    update({ outcomes: isDefault ? null : chosen });
  };
  const missingTags = reasonCounts === undefined ? (isJobActive(job) ? 0 : undefined) : (reasonCounts.missing_tags ?? 0);
  const active = isJobActive(job);
  const onlyUnchanged = !active && job.unchanged > 0 && processedCount(job) === job.unchanged
    && !state.reason && state.outcomes === null;
  const busyTimeouts = reasonCounts?.file_busy_timeout ?? 0;
  const showingBusy = state.reason === 'file_busy_timeout' && sameOutcomes(resolveOutcomes(outcomes), ['skipped'])
    && !state.search && state.conditions.length === 0 && !state.selectedOnly
    && (job.kind !== 'find_duplicates' || duplicatesView === 'files');

  // New results arrive with the job's revision, even when no count changes.
  const seen = useRef(job.revision);
  useEffect(() => {
    if (seen.current !== job.revision) {
      seen.current = job.revision;
      void queryClient.invalidateQueries({ queryKey: jobFileKeys.all(job.id) });
    }
  }, [job.revision, job.id, queryClient]);

  useEffect(() => {
    if (filterReset > 0) reasonRef.current?.focus();
  }, [filterReset]);

  const hasMissingTags = job.kind === 'archive_music' && (missingTags ?? 0) > 0
    && (job.status === 'completed' || job.status === 'partially_failed' || job.status === 'failed');
  const reviewCopies = job.kind === 'archive_music'
    ? (['archive_other_copy', 'archive_copy_moved'] as const).find((reason) => (reasonCounts?.[reason] ?? 0) > 0)
    : undefined;

  return (
    <>
      {reviewCopies && state.reason !== reviewCopies ? (
        <div className={classes.notice}>
          <Button size="compact-sm" variant="light" onClick={() => {
            setFilterReset((previous) => previous + 1);
            update({ outcomes: 'all', reason: reviewCopies, search: '', conditions: [], selectedOnly: false });
          }}>
            {t('musicArchive.comparison.review')}
          </Button>
        </div>
      ) : null}
      {busyTimeouts > 0 && !showingBusy ? (
        <div className={classes.notice}>
          <Button size="compact-sm" variant="light" onClick={() => {
            setDuplicatesView('files');
            setFilterReset((previous) => previous + 1);
            update({ outcomes: ['skipped'], reason: 'file_busy_timeout', search: '', conditions: [], selectedOnly: false });
          }}>
            {t('queue.showBusySkipped', { count: busyTimeouts })}
          </Button>
        </div>
      ) : null}

      {job.kind === 'find_duplicates' ? (
        <SegmentedControl
          size="xs"
          value={duplicatesView}
          onChange={(next) => setDuplicatesView(next as 'groups' | 'files')}
          aria-label={t('inspector.duplicatesView')}
          data={[{ value: 'groups', label: t('inspector.groups') }, { value: 'files', label: t('inspector.files') }]}
        />
      ) : null}
      {job.kind === 'find_duplicates' && duplicatesView === 'groups' ? (
        <DuplicatesPanel job={job} unavailableFingerprints={reasonCounts?.fingerprint_unavailable_for_file ?? 0} />
      ) : (
        <FileBrowser
          view={view}
          source={{ kind: 'job', jobId: job.id }}
          job={job}
          searchLabel={t('files.search')}
          filterReset={filterReset}
          outcomePending={outcomePending}
          outcomeControl={(
            <OutcomeFilter
              job={job}
              outcomes={outcomes}
              counts={outcomeCounts}
              reason={state.reason}
              reasonCounts={reasonCounts}
              reasonRef={reasonRef}
              hasBusyTimeouts={busyTimeouts > 0}
              onOutcomes={chooseOutcomes}
              onPendingChange={setOutcomePending}
              onShowAll={() => update({ outcomes: 'all', reason: '' })}
              onReason={(reason) => {
                const includeNormal = job.kind === 'archive_music' && state.outcomes === null
                  && (reason === 'missing_tags' || reason === 'filename_preserved' || reason === 'archive_fingerprint_unavailable');
                update(includeNormal ? { reason, outcomes: 'all' } : { reason });
              }}
            />
          )}
          emptyStateFirst={noneSelected}
          summary={hasMissingTags ? (
            <Button
              size="compact-sm"
              variant="light"
              leftSection={<IconTag size={14} aria-hidden />}
              onClick={() => open({ mode: 'action', kind: 'tag', target: { kind: 'missing_tags', job, count: missingTags ?? 0 } })}
            >
              {t('tagging.tagMissingCount', { count: missingTags ?? 0 })}
            </Button>
          ) : undefined}
          emptyState={
            <div className={classes.empty}>
              {noneSelected ? (
                <>
                  <Text fw={500} role="status">{t('outcome.noneSelectedHint')}</Text>
                  <div className={classes.emptyActions}>
                    <Button variant="default" onClick={() => update({ outcomes: 'all', reason: '' })}>{t('outcome.showAll')}</Button>
                    <Button variant="subtle" onClick={() => update({ outcomes: null, reason: '' })}>{t('outcome.reset')}</Button>
                  </div>
                </>
              ) : onlyUnchanged || (!active && processedCount(job) > 0) ? (
                <>
                  <Text fw={500} role="status">{t(onlyUnchanged ? 'musicArchive.onlyUnchanged' : 'fileList.noMatches')}</Text>
                  <div className={classes.emptyActions}>
                    <Button variant="default" onClick={() => update({ outcomes: 'all', reason: '' })}>{t('outcome.showAll')}</Button>
                  </div>
                </>
              ) : (
                <Text fw={500}>{active ? t('fileList.resultsAppear') : t('fileList.noResults')}</Text>
              )}
            </div>
          }
        />
      )}
    </>
  );
}
