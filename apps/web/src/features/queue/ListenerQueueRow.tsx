import { ActionIcon, Button, Tooltip } from '@mantine/core';
import { useMergedRef } from '@mantine/hooks';
import { IconAlertCircle, IconX } from '@tabler/icons-react';
import { useLayoutEffect, useRef, type Ref } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { isJobActive, isJobCancelling, type QueueNode } from '../../api/types';
import { MotionListItem } from '../../app/MotionListItem';
import { useCancelCleanupOperation } from '../cleanup/queries';
import { CancelActions } from '../jobs/CancelActions';
import { RunStatusBadges } from '../jobs/StatusBadge';
import { JobStateLine } from './JobStateLine';
import { hasListenerReminder, isListenerFailure, type ListenerQueueItem, type ListenerReminder } from './listenerQueue';
import { useQueue } from './QueueProvider';
import { QueueWaits } from './QueueWaits';
import classes from './ListenerQueueRow.module.css';

interface ListenerQueueRowProps {
  item: ListenerQueueItem;
  selected?: boolean;
  onNavigate?: () => void;
  ref?: Ref<HTMLLIElement>;
}

function ListenerCleanup({ node, onNavigate }: { node: QueueNode; onNavigate?: () => void }) {
  const { t } = useTranslation();
  const cancel = useCancelCleanupOperation(node.job_id, node.id, true);
  const label = t('cleanup.manualOperation');
  return (
    <div className={classes.details}>
      <div className={classes.heading}>
        <Link className={classes.batchLink} to={`/jobs/${encodeURIComponent(node.job_id)}`} onClick={onNavigate}>
          {label}
        </Link>
        <ActionIcon color="red" variant="subtle" aria-label={t('queue.cancelJob', { kind: label })}
          loading={cancel.pending || cancel.requested} onClick={() => cancel.mutate()}>
          <IconX size={15} aria-hidden />
        </ActionIcon>
      </div>
      <RunStatusBadges run={node} compact />
      <JobStateLine node={node} compact />
      {cancel.isError ? <span role="alert">{t('jobControl.cancelFailed')}</span> : null}
      <QueueWaits node={node} compact onNavigate={onNavigate} />
    </div>
  );
}

export function ListenerQueueRow({ item, selected, onNavigate, ref }: ListenerQueueRowProps) {
  const { t } = useTranslation();
  const { dismiss } = useQueue();
  const { sourceId, directory, batch, incident, node, backlog, cleanup } = item;
  const row = useRef<HTMLLIElement>(null);
  const rowRef = useMergedRef(row, ref);
  const mainLink = useRef<HTMLAnchorElement>(null);
  const job = batch?.job;
  const run = node ?? job;
  const active = run !== undefined && isJobActive(run);
  const step = node?.step;
  const failure = run !== undefined && isListenerFailure(run);
  const directoryLabel = directory === '' ? t('directoryPicker.root') : `/${directory}`;
  const healthUrl = `/automation/listeners/${encodeURIComponent(sourceId)}`;
  const jobId = job?.id ?? cleanup[0]?.job_id;
  const batchUrl = jobId ? `/jobs/${encodeURIComponent(jobId)}` : healthUrl;
  const cancelLabel = t('queue.listener.cancelBatch', { directory: directoryLabel });

  useLayoutEffect(() => {
    const element = row.current;
    return () => {
      if (!element?.contains(document.activeElement)) return;
      const next = element.nextElementSibling?.querySelector<HTMLElement>('a[href]');
      const heading = element.closest('section')?.querySelector<HTMLElement>('h2, h3');
      const pageHeading = element.closest('main')?.querySelector<HTMLElement>('h2[tabindex="-1"]');
      queueMicrotask(() => {
        if (element.isConnected || document.activeElement !== document.body) return;
        [next, heading, pageHeading].find((target) => target?.isConnected)?.focus();
      });
    };
  }, []);

  function closeReminder(reminder: ListenerReminder, id: string) {
    mainLink.current?.focus({ preventScroll: true });
    dismiss(directory, reminder, id);
  }

  return (
    <MotionListItem ref={rowRef} className={classes.row} data-selected={selected || undefined}>
      <div className={classes.heading}>
        <Link ref={mainLink} className={classes.batchLink} to={batchUrl} onClick={onNavigate} aria-current={selected ? 'page' : undefined}>
          <span className={classes.label}>{t('queue.listener.label')}</span>{' '}
          <bdi className={classes.directory}>{directoryLabel}</bdi>
        </Link>
        {job && run && active && !isJobCancelling(run) ? (
          <div className={classes.cancel} key={job.id}>
            <CancelActions job={{ id: job.id, kind: job.kind, state: run.state, stages: run.stages }} renderTrigger={(request, busy) => (
              <Tooltip label={cancelLabel} className={classes.cancelTooltip} multiline withArrow events={{ hover: true, focus: true, touch: false }}>
                <ActionIcon variant="subtle" color="red" size="md" aria-label={cancelLabel} loading={busy} onClick={request}>
                  <IconX size={15} aria-hidden />
                </ActionIcon>
              </Tooltip>
            )} />
          </div>
        ) : null}
      </div>
      {run ? <RunStatusBadges run={run} compact /> : null}
      {batch ? (
        <div className={classes.details}>
          {step && step.total > 1 ? <div className="live-value">{t('runProgress.step', { ordinal: step.ordinal, total: step.total, kind: t(`jobKind.${step.kind}`) })}</div>
            : batch.job.kind !== 'workflow' ? <div>{t(`jobKind.${batch.job.kind}`)}</div> : null}
          <div className={classes.counts}>
            {job?.origin?.plan_name ? <span>{job.origin.plan_name}</span> : null}
            <span className="live-value">{job?.origin?.file_event ? t('listenerDetail.matches', { total: batch.input_count }) : t('queue.listener.inputs', { count: batch.input_count })}</span>
            {active && backlog > 0 ? <span className="live-value">{t('queue.listener.backlog', { count: backlog })}</span> : null}
            {failure && batch.job.failed > 0 ? <span className="live-value">{t('queue.listener.failures', { count: batch.job.failed })}</span> : null}
          </div>
        </div>
      ) : null}
      {!active && run && job && hasListenerReminder(run) ? (
        <Button className={classes.dismiss} variant="subtle" color="gray" size="compact-sm"
          aria-label={failure ? t('queue.listener.dismissBatch', { directory: directoryLabel }) : `${t('queue.listener.dismiss')} · ${directoryLabel}`}
          onClick={() => closeReminder('batch', job.id)}>
          {t('queue.listener.dismiss')}
        </Button>
      ) : null}
      {node ? <JobStateLine node={node} job={job} compact /> : job ? <JobStateLine job={job} compact /> : null}
      {incident ? (
        <div className={classes.incident}>
          <div className={classes.incidentTitle}>
            <IconAlertCircle size={15} aria-hidden />
            {job ? <Link className={classes.healthLink} to={healthUrl} onClick={onNavigate}>{t('queue.listener.serviceIssue')}</Link>
              : <span>{t('queue.listener.serviceIssue')}</span>}
          </div>
          <div>{incident.message}</div>
          <Button className={classes.dismiss} variant="subtle" color="gray" size="compact-sm"
            aria-label={t('queue.listener.dismissIncident', { directory: directoryLabel })} onClick={() => closeReminder('incident', incident.id)}>
            {t('queue.listener.dismiss')}
          </Button>
        </div>
      ) : null}
      {node ? <QueueWaits key={node.id} node={node} compact onNavigate={onNavigate} /> : null}
      {cleanup.map((operation) => <ListenerCleanup key={operation.id} node={operation} onNavigate={onNavigate} />)}
    </MotionListItem>
  );
}
