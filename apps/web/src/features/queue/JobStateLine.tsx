import { Stack, Text } from '@mantine/core';
import type { ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { isJobActive, isJobInProgress, isJobInterrupted, isMainQueueNode, type Job, type QueueNode } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { RunWaitNotice } from '../jobs/JobRunStatus';
import classes from '../jobs/JobRunStatus.module.css';
import { progressLabel, reasonLabel } from '../jobs/labels';
import { RunProgress } from '../jobs/RunProgress';

type JobStateLineProps = ({ job: Job; node?: undefined } | { job?: Job; node: QueueNode }) & { compact?: boolean; hideStages?: boolean };

function DuplicateSummary({ job }: { job: Job }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const parts = [t('runSummary.read', { value: format.number(job.unchanged + job.updated) })];
  if (job.state === 'cancelled') {
    parts.push(t('runSummary.noGroupsYet'));
    if (job.can_resume && job.recovery === 'restart') parts.push(t('workflow.restartScanHint'));
    else if (!job.can_resume) parts.push(t('workflow.jobContinueUnavailable'));
  } else if (job.duplicate_group_count != null) {
    parts.push(t('runSummary.groups', { value: format.number(job.duplicate_group_count) }));
  }
  if (job.result === 'failed' && job.reason) parts.push(reasonLabel(t, job.reason));
  else if (job.failed && job.state !== 'cancelled') parts.push(t('runSummary.reviewFailed', { value: format.number(job.failed) }));
  return <>{parts.join(' · ')}</>;
}

export function JobStateLine({ job: parent, node, compact = false, hideStages = false }: JobStateLineProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const run = node === undefined ? parent : node;
  // Cleanup and deletion operations share a parent ID but have independent state and counters.
  const job = node && !isMainQueueNode(node) ? undefined : parent;
  const { stages, retry, wait, state } = run;
  const visible = hideStages || !isJobActive(run) ? [] : stages.filter((stage) => stage.state !== 'finished');
  const recovery = compact && job?.can_resume && !isJobActive(run) && job.kind !== 'workflow' ? job.recovery : null;
  let note: ReactNode;
  if (state === 'waiting' && retry == null && wait == null && job?.reason) {
    note = reasonLabel(t, job.reason);
  } else if (job?.kind === 'find_duplicates' && !isJobActive(run) && !isJobInterrupted(job)) {
    if (compact || state === 'cancelled') note = <DuplicateSummary job={job} />;
  } else if (job && state === 'cancelled' && job.can_resume && job.recovery === 'restart' && job.kind !== 'workflow') {
    if (compact) note = t(job.kind === 'scan' || job.kind === 'cleanup_scan' ? 'workflow.restartScanHint' : 'workflow.restartJobHint');
  } else if (recovery === 'resume') {
    note = t('jobState.resume');
  } else if (job && recovery === 'restart') {
    note = t(job.kind === 'scan' || job.kind === 'cleanup_scan' ? 'workflow.restartScan' : 'workflow.restartJob');
  } else if (job && state === 'cancelled') {
    note = t(job.recovery === 'resume' ? 'jobState.cancelledResumable' : 'jobState.cancelledKept');
  } else if (job && isJobInterrupted(job)) {
    if (compact) note = job.reason === 'recovery_unavailable' ? t('jobState.interrupted') : reasonLabel(t, job.reason ?? 'task_interrupted');
  } else if (compact && job?.result === 'failed' && job.reason && !isJobActive(run)) {
    note = reasonLabel(t, job.reason);
  } else if (job && !isJobActive(run)
    && job.kind !== 'cleanup_scan' && job.kind !== 'library_delete' && job.kind !== 'workflow') {
    note = progressLabel(t, job, compact);
    if (compact && job.failed > 0) {
      const failures = job.kind === 'archive_music'
        ? t('queue.listener.failures', { count: job.failed })
        : t('runSummary.reviewFailed', { value: format.number(job.failed) });
      note = [note, failures].join(' · ');
    }
  }
  const reserveNotice = !compact && isJobInProgress(run);
  if (!reserveNotice && visible.length === 0 && retry == null && wait == null && note === undefined) return null;
  const notices = <>
    <RunWaitNotice run={run} compact={compact} />
    {note === undefined ? null : <Text size={compact ? 'xs' : 'sm'} c="dimmed">{note}</Text>}
  </>;
  return (
    <Stack gap={compact ? 4 : 'xs'} className={reserveNotice ? classes.activeRun : undefined}>
      <RunProgress stages={visible} compact={compact} running={state === 'running'} />
      {reserveNotice ? <Stack gap="xs" className={classes.noticeSlot}>{notices}</Stack> : notices}
    </Stack>
  );
}
