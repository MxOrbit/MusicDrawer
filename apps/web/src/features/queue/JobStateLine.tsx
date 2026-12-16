import { Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { isJobActive, type Job } from '../../api/types';
import { JobProgress } from '../jobs/JobRunStatus';
import { progressLabel } from '../jobs/labels';

export function JobStateLine({ job, compact = false }: { job: Job; compact?: boolean }) {
  const { t } = useTranslation();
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
