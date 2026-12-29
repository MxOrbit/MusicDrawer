import { Badge, Group } from '@mantine/core';
import { IconChevronRight } from '@tabler/icons-react';
import { motion } from 'motion/react';
import { useTranslation } from 'react-i18next';
import type { CleanupOperation } from '../../api/cleanup';
import type { ItemStatus, Job, JobKind, JobResult, JobState } from '../../api/types';
import { useReducedUiMotion } from '../../app/motion';
import { runResultLabel } from './labels';
import classes from './JobRunStatus.module.css';

const OPERATION_STATUS_COLORS: Record<CleanupOperation['status'], string> = {
  interrupted: 'orange',
  queued: 'gray',
  running: 'blue',
  completed: 'green',
  partially_completed: 'gray',
  partially_failed: 'orange',
  failed: 'red',
  cancelled: 'gray',
};

export function StatusBadge({ status }: { status: CleanupOperation['status'] }) {
  const { t } = useTranslation();
  const reduced = useReducedUiMotion();
  return (
    <Badge key={status} component={motion.span} variant="light" color={OPERATION_STATUS_COLORS[status]} size="sm"
      initial={reduced ? false : { opacity: 0.55 }} animate={{ opacity: 1 }}>
      {t(`jobStatus.${status}`)}
    </Badge>
  );
}

const RUN_STATE_COLORS: Record<JobState, string> = {
  queued: 'gray',
  running: 'blue',
  waiting: 'yellow',
  recovering: 'violet',
  finished: 'gray',
  cancelled: 'gray',
};

const RUN_RESULT_COLORS: Record<JobResult, string> = {
  succeeded: 'green',
  partially_failed: 'orange',
  failed: 'red',
  partially_completed: 'gray',
};

export function RunStatusBadges({ run, compact = false, onReview }: {
  run: Pick<Job, 'state' | 'result' | 'reminders'> & { kind?: JobKind };
  compact?: boolean;
  onReview?: () => void;
}) {
  const { t } = useTranslation();
  const reduced = useReducedUiMotion();
  const size = compact ? 'xs' : 'sm';
  const { state, result, reminders } = run;
  const reviewLabel = t('jobReminders.needsReview', { count: reminders.needs_review });
  const badge = (text: string, color: string, status?: string) => (
    <Badge key={status} component={motion.span} className={classes.runBadge} variant="light" size={size} color={color}
      initial={reduced ? false : { opacity: 0.55 }} animate={{ opacity: 1 }}>{text}</Badge>
  );
  return (
    <Group gap={4} className={classes.runBadges}>
      {badge(t(`jobStatus.${state}`), RUN_STATE_COLORS[state], state)}
      {result === null ? null : badge(runResultLabel(t, result, run.kind), RUN_RESULT_COLORS[result], result)}
      {reminders.needs_review > 0 && (onReview ? (
        <Badge component="button" type="button" className={`${classes.runBadge} ${classes.reviewBadge} mantine-focus-auto`}
          color="yellow" variant="light" size={size} aria-haspopup="dialog"
          rightSection={<IconChevronRight size={12} aria-hidden />} onClick={onReview}>
          {reviewLabel}
        </Badge>
      ) : badge(reviewLabel, 'yellow'))}
      {reminders.related_incomplete > 0 ? badge(t('jobReminders.relatedIncomplete', { count: reminders.related_incomplete }), 'orange') : null}
    </Group>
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
