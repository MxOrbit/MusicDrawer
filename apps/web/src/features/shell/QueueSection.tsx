import { ActionIcon, Button, Tooltip } from '@mantine/core';
import { IconCalendarTime, IconEye, IconHandStop, IconX } from '@tabler/icons-react';
import { useEffect, useRef, useState } from 'react';
import type { TFunction } from 'i18next';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { isJobActive, processedCount, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { useCancelJob, useJobs } from '../jobs/queries';
import { orderQueue } from '../queue/order';
import { useNow } from '../queue/useNow';
import classes from './Sidebar.module.css';

const RECENT_FINISHED = 5;

function TriggerIcon({ job }: { job: Job }) {
  const { t } = useTranslation();
  const label = t(`trigger.${job.trigger}`);
  const Icon = job.trigger === 'watch' ? IconEye : job.trigger === 'automatic' ? IconCalendarTime : IconHandStop;
  return (
    <Tooltip label={label} withArrow>
      <span role="img" aria-label={label} style={{ display: 'inline-flex' }}>
        <Icon size={12} aria-hidden />
      </span>
    </Tooltip>
  );
}

function stateText(job: Job, t: TFunction, relative: string): string {
  if (job.status === 'waiting_for_writes') {
    return job.watch_batch ? t('jobState.collecting', { count: job.watch_batch.file_count, when: relative }) : t('jobState.collectingNoFiles');
  }
  return '';
}

function QueueRow({ job, selected, fresh, onNavigate }: { job: Job; selected: boolean; fresh: boolean; onNavigate: () => void }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const active = isJobActive(job);
  const cancel = useCancelJob(job.id);
  const now = useNow(job.status === 'waiting_for_writes');
  const batch = job.watch_batch;
  const relative = batch ? format.relativeTime(batch.last_event_at, now) : '';
  const folderName = job.directory === '' ? t('directoryPicker.root') : (job.directory.split('/').pop() ?? job.directory);
  const cancelling = cancel.pending || cancel.requested;
  const cancellable = active && !cancelling;
  const cancelLabel = t('queue.cancelJob', { kind: t(`jobKind.${job.kind}`) });
  const line = cancelling ? t('queue.cancelling') : stateText(job, t, relative);

  return (
    <li className={classes.queueRow} data-cancellable={cancellable || undefined} data-line={line ? true : undefined} data-selected={selected || undefined} data-new={fresh || undefined}>
      <Link className={classes.queueLink} to={`/jobs/${encodeURIComponent(job.id)}`} aria-current={selected ? 'page' : undefined} onClick={onNavigate}>
        <span className={classes.queueTop}>
          <span className={classes.dot} data-status={job.status} aria-hidden />
          <span className={classes.name}>{t(`jobKind.${job.kind}`)}</span>
          <span className={classes.queueStatus}>{t(`jobStatus.${job.status}`)}</span>
        </span>
        <span className={classes.queueFooter}>
          <span className={classes.queueMeta}>
            <TriggerIcon job={job} />
            <span className={classes.folder} title={job.directory === '' ? undefined : `/${job.directory}`}>{folderName}</span>
            {job.status === 'completed' || job.status === 'failed' ? <span>{t('queue.processed', { count: processedCount(job) })}</span> : null}
          </span>
          {job.status === 'running' ? <progress className={classes.progress} aria-label={t('detail.processing')} /> : null}
        </span>
      </Link>
      {cancellable ? (
        <Tooltip label={cancelLabel} withArrow events={{ hover: true, focus: true, touch: false }}>
          <ActionIcon className={classes.rowCancel} variant="subtle" color="red" aria-label={cancelLabel} onClick={() => cancel.mutate()}>
            <IconX size={14} aria-hidden />
          </ActionIcon>
        </Tooltip>
      ) : null}
      {line ? <div className={classes.stateLine} role="status">{line}</div> : null}
    </li>
  );
}

/** The live queue: collecting batches, active jobs and the latest finished ones. */
export function QueueSection({ selectedId, onNavigate }: { selectedId: string | null; onNavigate: () => void }) {
  const { t } = useTranslation();
  const jobs = useJobs();
  const seen = useRef<Set<string> | null>(null);
  const [fresh, setFresh] = useState<ReadonlySet<string>>(new Set());
  const entries = orderQueue(jobs.data ?? [], RECENT_FINISHED);

  useEffect(() => {
    if (jobs.data === undefined) return;
    const ids = new Set(jobs.data.map((job) => job.id));
    if (seen.current !== null) {
      const added = [...ids].filter((id) => !seen.current?.has(id));
      if (added.length > 0) {
        setFresh(new Set(added));
        const timer = window.setTimeout(() => setFresh(new Set()), 1000);
        seen.current = ids;
        return () => window.clearTimeout(timer);
      }
    }
    seen.current = ids;
  }, [jobs.data]);

  return (
    <section className={`${classes.section} ${classes.queue}`} aria-label={t('jobControl.queue')}>
      <h2 className={classes.sectionTitle}>{t('queue.heading')}</h2>
      <div className={classes.scroll}>
        {jobs.isError ? (
          <div className={classes.stateLine} role="alert">
            {t('recent.loadFailed')}{' '}
            <Button size="compact-xs" variant="subtle" onClick={() => void jobs.refetch()}>{t('recent.retry')}</Button>
          </div>
        ) : entries.length === 0 && jobs.isSuccess ? (
          <div className={classes.stateLine}>{t('queue.summaryIdle')}</div>
        ) : (
          <ul className={classes.queueList}>
            {entries.map((job) => (
              <QueueRow key={job.id} job={job} selected={job.id === selectedId} fresh={fresh.has(job.id)} onNavigate={onNavigate} />
            ))}
          </ul>
        )}
      </div>
    </section>
  );
}
