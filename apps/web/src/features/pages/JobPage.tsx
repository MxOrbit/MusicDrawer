import { Alert, Button, Group, Loader, SegmentedControl, Text } from '@mantine/core';
import { IconArrowLeft, IconInfoCircle, IconTag } from '@tabler/icons-react';
import { useEffect, useRef, useState, type ReactNode } from 'react';
import { isListenerJob } from '../queue/listenerQueue';
import { useTranslation } from 'react-i18next';
import { Link, useParams } from 'react-router';
import { ApiError } from '../../api/errors';
import { isJobActive, processedCount, type Job, type JobOutcome } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { CleanupResults } from '../cleanup/CleanupResults';
import { CleanupReviewDialog } from '../cleanup/CleanupReviewDialog';
import { jobView, useViewState } from '../console/viewStore';
import { DuplicatesPanel } from '../duplicates/DuplicatesPanel';
import { FileBrowser } from '../files/FileBrowser';
import { jobFileKeys } from '../files/queries';
import { CancelActions } from '../jobs/CancelActions';
import { JobFailureAlert } from '../jobs/FileDiagnostics';
import { JobRecoveryNotice } from '../jobs/JobRecoveryNotice';
import { JobStream } from '../jobs/JobStreams';
import { errorLabel, jobScopeLabel } from '../jobs/labels';
import { OutcomeFilter } from '../jobs/OutcomeFilter';
import { useJob, useOutcomeCounts, useReasonCounts } from '../jobs/queries';
import { useWorkflowSummary } from '../jobs/workflowQueries';
import { applicableOutcomes, defaultOutcomes, resolveOutcomes, sameOutcomes } from '../jobs/outcomes';
import { RunStatusBadges } from '../jobs/StatusBadge';
import { LibraryDeletionResults } from '../library/LibraryDeletionResults';
import { RunBackLink } from '../listeners/ListenerPage';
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

  if (job.data !== undefined) {
    const current = job.data;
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
  if (summary.data && summary.data.steps.length > 0) {
    return <WorkflowView job={job} summary={summary.data} renderResults={(child) => <StepResults key={child.id} job={child} />} />;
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

function JobFrame({ job, children }: { job: Job; children: ReactNode }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const { open } = useShell();
  const [reviewOpen, setReviewOpen] = useState(false);
  const titleRef = useRef<HTMLHeadingElement>(null);
  const active = isJobActive(job);
  const cleanup = job.kind === 'cleanup_scan';
  const folder = job.directory === '' ? t('directoryPicker.root') : `/${job.directory}`;
  const listener = isListenerJob(job);
  const repeat = !listener && !active && job.selected_count == null && (cleanup || (job.kind === 'scan' && !job.can_resume));

  function closeReview() {
    setReviewOpen(false);
    if (job.reminders.needs_review === 0) titleRef.current?.focus({ preventScroll: true });
  }

  function scanAgain() {
    closeReview();
    open({
      mode: 'action',
      kind: cleanup ? 'cleanup_scan' : 'scan',
      target: { kind: 'folder', directory: job.directory },
    });
  }

  return (
    <div className={classes.page}>
      {active ? <JobStream jobId={job.id} /> : null}
      <div className={classes.header}>
        <div className={classes.jobTitle}>
          <RunBackLink job={job} />
          <h2 className={classes.title} ref={titleRef} tabIndex={cleanup ? -1 : undefined}>{listener ? `${t('listenerDetail.batch')} · ${job.origin?.plan_name} · ` : ''}{t(`jobKind.${job.kind}`)}</h2>
          <RunStatusBadges run={job} onReview={cleanup ? () => setReviewOpen(true) : undefined} />
          <TriggerChip job={job} />
          <span className={classes.meta}>
            {job.selected_count != null ? jobScopeLabel(t, job) : <QueuePath path={job.directory} directory />} · {format.dateTime(job.created_at)}
          </span>
        </div>
        <div className={classes.actions}>
          <CancelActions job={job} />
          <ResumeButton job={job} />
          {repeat ? (
            <Button
              variant="default"
              size="compact-sm"
              onClick={scanAgain}
            >
              {cleanup ? t('cleanup.scanAgain') : t('jobState.scanAgain', { folder })}
            </Button>
          ) : null}
          <Button variant="default" size="compact-sm" leftSection={<IconInfoCircle size={14} aria-hidden />} onClick={() => open({ mode: 'job', jobId: job.id })}>
            {t('inspector.details')}
          </Button>
        </div>
      </div>

      <JobStateLine job={job} />
      <JobRecoveryNotice job={job} />
      <JobFailureAlert job={job} />
      <JobQueueDetails jobId={job.id} />
      {children}
      {reviewOpen ? <CleanupReviewDialog job={job} onClose={closeReview} onRescan={repeat ? scanAgain : undefined} /> : null}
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
  const { data: reasonCounts, isLoading: loadingReasons } = useReasonCounts(job, true);
  const defaults = defaultOutcomes(job.kind);
  const outcomes = state.outcomes ?? defaults;
  const noneSelected = Array.isArray(state.outcomes) && state.outcomes.length === 0;
  const offered = applicableOutcomes(job.kind, outcomeCounts);
  // Choosing exactly what the default shows goes back to the default, so it follows the job's types.
  const chooseOutcomes = (next: JobOutcome[]) => {
    const chosen = next.filter((outcome) => offered.includes(outcome));
    const isDefault = sameOutcomes(chosen, defaults.filter((outcome) => offered.includes(outcome)));
    update({ outcomes: isDefault ? null : chosen });
  };
  const missingTags = reasonCounts === undefined ? (isJobActive(job) ? 0 : undefined) : (reasonCounts.missing_tags ?? 0);
  const active = isJobActive(job);
  const onlyUnchanged = !defaults.includes('unchanged') && !active && job.unchanged > 0 && processedCount(job) === job.unchanged
    && !state.reason && state.outcomes === null;
  const busyTimeouts = reasonCounts?.file_busy_timeout ?? 0;
  const showingBusy = state.reason === 'file_busy_timeout' && sameOutcomes(resolveOutcomes(outcomes), ['skipped'])
    && !state.search && state.conditions.length === 0 && !state.missing && !state.selectedOnly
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
    && (job.result === 'succeeded' || job.result === 'partially_failed' || job.result === 'failed');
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
            update({ outcomes: ['skipped'], reason: 'file_busy_timeout', search: '', conditions: [], missing: undefined, selectedOnly: false });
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
              loadingReasons={loadingReasons}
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
