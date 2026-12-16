import { ActionIcon, Button, Tooltip } from '@mantine/core';
import { IconCalendarTime, IconHandStop, IconX } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { isJobActive, type Job, type QueueNode } from '../../api/types';
import { useCancelCleanupOperation } from '../cleanup/queries';
import { CancelActions } from '../jobs/CancelActions';
import { progressLabel } from '../jobs/labels';
import { useCancelQueuedDeletion } from '../jobs/queries';
import { RunProgress } from '../jobs/RunProgress';
import { ListenerQueueRow } from '../queue/ListenerQueueRow';
import { isListenerJob } from '../queue/listenerQueue';
import { useQueue } from '../queue/QueueProvider';
import { QueueWaits } from '../queue/QueueWaits';
import classes from './Sidebar.module.css';

const RECENT_FINISHED = 5;

function TriggerIcon({ job }: { job: Job }) {
  const { t } = useTranslation();
  const label = t(`trigger.${job.trigger}`);
  const Icon = job.trigger === 'automatic' ? IconCalendarTime : IconHandStop;
  return (
    <Tooltip label={label} withArrow>
      <span role="img" aria-label={label} style={{ display: 'inline-flex' }}>
        <Icon size={12} aria-hidden />
      </span>
    </Tooltip>
  );
}

type QueueRowProps = ({ node: QueueNode; job?: Job } | { node?: undefined; job: Job })
  & { selected: boolean; onNavigate: () => void };

function QueueRow({ node, job, selected, onNavigate }: QueueRowProps) {
  const { t } = useTranslation();
  const id = node === undefined ? job.id : node.job_id;
  const kind = node === undefined ? job.kind : node.kind;
  const status = node === undefined ? job.status : node.status;
  const deletion = useCancelQueuedDeletion(node?.id ?? '');
  const cleanup = useCancelCleanupOperation(id, node?.id ?? '', true);
  const cancellingAction = node?.cleanup_operation ? cleanup : node?.deletion ? deletion : undefined;
  const active = node !== undefined && isJobActive(node);
  const progress = node?.progress ?? job?.progress;
  const cancelling = active && (progress?.phase === 'cancelling' || cancellingAction?.pending || (node.cleanup_operation && cleanup.requested));
  const cancellable = active && !cancelling && (!node.deletion || status === 'queued');
  const kindName = t(node?.cleanup_operation ? 'cleanup.manualOperation' : node?.deletion ? 'queue.duplicateDeletion' : `jobKind.${kind}`);
  const cancelLabel = t('queue.cancelJob', { kind: kindName });
  const directory = job?.directory;
  const folderName = job?.selected_count != null ? t('actions.scope', { count: job.selected_count })
    : directory === '' ? t('directoryPicker.root') : directory?.split('/').pop();
  const stepLabel = node?.step ? t('runProgress.step', {
    ordinal: node.step.ordinal, total: node.step.total, kind: t(`jobKind.${node.step.kind}`),
  }) : undefined;

  const renderCancel = (request: () => void, busy: boolean, label: string) => (
    <Tooltip label={label} withArrow events={{ hover: true, focus: true, touch: false }}>
      <ActionIcon className={classes.rowCancel} variant="subtle" color="red" aria-label={label} loading={busy} onClick={request}>
        <IconX size={14} aria-hidden />
      </ActionIcon>
    </Tooltip>
  );

  return (
    <li className={classes.queueRow} data-cancellable={cancellable || undefined} data-selected={selected || undefined}>
      <div className={classes.queueBody}>
        <Link className={classes.queueLink} to={`/jobs/${encodeURIComponent(id)}`} aria-current={selected ? 'page' : undefined} onClick={onNavigate}>
          <span className={classes.queueTop}>
            <span className={classes.dot} data-status={status} aria-hidden />
            <span className={classes.name}>{kindName}</span>
            <span className={classes.queueStatus}>{t(`jobStatus.${status}`)}</span>
          </span>
          <span className={classes.queueFooter}>
            <span className={classes.queueMeta}>
              {job ? <TriggerIcon job={job} /> : null}
              {folderName ? <span className={classes.folder} title={job?.selected_count != null ? folderName : directory === '' ? undefined : `/${directory}`}>{folderName}</span> : null}
              {job?.origin && !node?.deletion ? <span>{job.origin.plan_name}</span> : null}
              {job && job.kind !== 'cleanup_scan' && job.kind !== 'library_delete' && job.kind !== 'workflow' && !active && (status === 'completed' || status === 'partially_failed' || status === 'failed') ? <span>{progressLabel(t, job, true)}</span> : null}
            </span>
          </span>
        </Link>
        {cancellable ? (
          <span className={classes.cancelControl}>
            {cancellingAction ? renderCancel(() => cancellingAction.mutate(), false, cancelLabel) : (
              <CancelActions job={{ id, kind, status, progress }} renderTrigger={(request, busy, label) => renderCancel(request, busy, kind === 'workflow' ? label : cancelLabel)} />
            )}
          </span>
        ) : null}
      </div>
      {stepLabel ? <div className={`${classes.stateLine} live-value`}>{stepLabel}</div> : null}
      {active && !node.deletion && !node.cleanup_operation ? (
        <div className={classes.queueProgress}><RunProgress progress={progress} status={status} compact /></div>
      ) : null}
      {cancelling ? (
        <div className={classes.stateLine}>
          <span role="status">{t('queue.cancelling')}</span>
        </div>
      ) : null}
      {cancellingAction?.isError && active ? <div className={classes.stateLine} role="alert">{t('jobControl.cancelFailed')}</div> : null}
      {node ? <QueueWaits node={node} compact onNavigate={onNavigate} className={classes.waitDetails} /> : null}
    </li>
  );
}

/** The active queue in admission order, followed by the latest finished jobs. */
export function QueueSection({ selectedId, onNavigate }: { selectedId: string | null; onNavigate: () => void }) {
  const { t } = useTranslation();
  const { graph, jobs, entries, error, pending, refresh } = useQueue();
  const cleanupScans = new Set<string>();
  const visibleEntries = entries.filter((entry) => {
    if (entry.kind === 'listener') return true;
    const { node } = entry;
    if (!node.cleanup_operation) return true;
    if (cleanupScans.has(node.job_id)) return false;
    cleanupScans.add(node.job_id);
    return true;
  });
  const recent = [...jobs.values()]
    .filter((job) => !isListenerJob(job) && !isJobActive(job) && !graph.byJob.get(job.id)?.some((node) => !node.deletion))
    .slice(0, RECENT_FINISHED);

  return (
    <section className={`${classes.section} ${classes.queue}`} aria-label={t('jobControl.queue')}>
      <h2 className={classes.sectionTitle} tabIndex={-1}>{t('queue.heading')}</h2>
      <div className={classes.scroll}>
        {error ? (
          <div className={classes.stateLine} role="alert">
            {t('queue.loadFailed')}{' '}
            <Button size="compact-xs" variant="subtle" onClick={refresh}>{t('recent.retry')}</Button>
          </div>
        ) : null}
        {pending ? <div className={classes.stateLine} role="status">{t('jobControl.loading')}</div> : null}
        {!pending && !error && visibleEntries.length === 0 && recent.length === 0 ? <div className={classes.stateLine}>{t('queue.summaryIdle')}</div> : null}
        <ul className={classes.queueList}>
          {visibleEntries.map((entry) => entry.kind === 'listener' ? (
            <ListenerQueueRow key={`listener:${entry.listener.directory}`} item={entry.listener} selected={entry.listener.batch?.job.id === selectedId} onNavigate={onNavigate} />
          ) : (
            <QueueRow key={entry.node.id} node={entry.node} job={jobs.get(entry.node.job_id)} selected={!entry.node.deletion && entry.node.job_id === selectedId} onNavigate={onNavigate} />
          ))}
          {recent.map((job) => <QueueRow key={job.id} job={job} selected={job.id === selectedId} onNavigate={onNavigate} />)}
        </ul>
      </div>
    </section>
  );
}
