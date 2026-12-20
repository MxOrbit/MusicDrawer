import { Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { isJobActive, isJobInProgress, isJobInterrupted, type Job, type QueueNode } from '../../api/types';
import { RunWaitNotice } from '../jobs/JobRunStatus';
import classes from '../jobs/JobRunStatus.module.css';
import { progressLabel, reasonLabel } from '../jobs/labels';
import { RunProgress } from '../jobs/RunProgress';

type JobStateLineProps = ({ job: Job; node?: undefined } | { job?: Job; node: QueueNode }) & { compact?: boolean };

export function JobStateLine({ job, node, compact = false }: JobStateLineProps) {
  const { t } = useTranslation();
  const run = node === undefined ? job : node;
  const { stages, retry, wait, state } = run;
  let note: string | undefined;
  if (state === 'waiting' && retry == null && wait == null && job?.reason) {
    note = reasonLabel(t, job.reason);
  } else if (job && state === 'cancelled') {
    note = t(job.recovery === 'resume' ? 'jobState.cancelledResumable' : 'jobState.cancelledKept');
  } else if (job && isJobInterrupted(job)) {
    if (compact) note = job.reason === 'recovery_unavailable' ? t('jobState.interrupted') : reasonLabel(t, job.reason ?? 'task_interrupted');
  } else if (job && !isJobActive(run) && stages.length === 0
    && job.kind !== 'cleanup_scan' && job.kind !== 'library_delete' && job.kind !== 'workflow') {
    note = progressLabel(t, job, compact);
  }
  const reserveNotice = !compact && isJobInProgress(run);
  if (!reserveNotice && stages.length === 0 && retry == null && wait == null && note === undefined) return null;
  const notices = <>
    <RunWaitNotice run={run} compact={compact} />
    {note === undefined ? null : <Text size={compact ? 'xs' : 'sm'} c="dimmed">{note}</Text>}
  </>;
  return (
    <Stack gap={compact ? 4 : 'xs'} className={reserveNotice ? classes.activeRun : undefined}>
      <RunProgress stages={stages} compact={compact} running={state === 'running'} />
      {reserveNotice ? <Stack gap="xs" className={classes.noticeSlot}>{notices}</Stack> : notices}
    </Stack>
  );
}
