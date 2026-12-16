import { Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { isJobActive, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { useNow } from './useNow';
import { JobProgress } from '../jobs/JobRunStatus';
import { progressLabel } from '../jobs/labels';

/** Says in words what a job is doing, such as a watched folder that is still collecting changes. */
export function JobStateLine({ job, compact = false }: { job: Job; compact?: boolean }) {
  const { t } = useTranslation();
  if (job.status === 'waiting_for_writes') {
    return <CollectingLine batch={job.watch_batch} compact={compact} />;
  }
  if (isJobActive(job)) {
    return <JobProgress job={job} compact={compact} />;
  }
  if (job.status === 'cancelled') {
    return <Text size={compact ? 'xs' : 'sm'} c="dimmed">{job.recovery === 'resume' ? t('jobState.cancelledResumable') : t('jobState.cancelledKept')}</Text>;
  }
  if (job.status === 'interrupted') {
    return <Text size={compact ? 'xs' : 'sm'} c="dimmed">{t('jobState.interrupted')}</Text>;
  }
  if (job.kind === 'cleanup_scan' || job.kind === 'library_delete' || job.kind === 'workflow') return null;
  return <Text size={compact ? 'xs' : 'sm'} c="dimmed">{progressLabel(t, job)}</Text>;
}

export function CollectingLine({ batch, compact = false }: { batch?: Job['watch_batch']; compact?: boolean }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const now = useNow(Boolean(batch));
  return (
    <Text size={compact ? 'xs' : 'sm'} c="dimmed" role="status">
      {batch
        ? t('jobState.collecting', { count: batch.file_count, when: format.relativeTime(batch.last_event_at, now) })
        : t('jobState.collectingNoFiles')}
    </Text>
  );
}
