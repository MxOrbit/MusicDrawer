import { Badge } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { ItemStatus, JobKind, JobStatus } from '../../api/types';

const JOB_STATUS_COLORS: Record<JobStatus, string> = {
  interrupted: 'orange',
  queued: 'gray',
  running: 'blue',
  completed: 'green',
  partially_completed: 'gray',
  partially_failed: 'orange',
  failed: 'red',
  cancelled: 'gray',
};

export function StatusBadge({ status }: { status: JobStatus }) {
  const { t } = useTranslation();
  return (
    <Badge variant="light" color={JOB_STATUS_COLORS[status]} size="sm">
      {t(`jobStatus.${status}`)}
    </Badge>
  );
}

export function itemStatusLabelKey(kind: JobKind, status: ItemStatus): string {
  if ((kind === 'scan' || kind === 'find_duplicates') && status === 'unchanged') {
    return 'read';
  }
  if (kind === 'find_duplicates' && status === 'updated') {
    return 'deleted';
  }
  return status;
}
