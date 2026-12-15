import { Badge } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { ItemStatus, JobKind, JobStatus } from '../../api/types';

const JOB_STATUS_COLORS: Record<JobStatus, string> = {
  waiting_for_writes: 'violet',
  interrupted: 'orange',
  queued: 'gray',
  running: 'blue',
  completed: 'green',
  partially_completed: 'gray',
  partially_failed: 'orange',
  failed: 'red',
  cancelled: 'gray',
};

const ITEM_STATUS_COLORS: Record<ItemStatus, string> = {
  updated: 'green',
  unchanged: 'gray',
  skipped: 'yellow',
  failed: 'red',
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

export function ItemStatusBadge({ status, kind }: { status: ItemStatus; kind: JobKind }) {
  const { t } = useTranslation();
  const labelKey = itemStatusLabelKey(kind, status);
  return (
    <Badge variant="light" color={ITEM_STATUS_COLORS[status]} size="sm">
      {t(`itemStatus.${labelKey}`)}
    </Badge>
  );
}
