import { Button, Group, Loader, Text } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { motion } from 'motion/react';
import { useEffect, useId, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { isCleanupOperationActive, isCleanupReviewRequired, type CleanupOperation } from '../../api/cleanup';
import { ApiError } from '../../api/errors';
import { AnimatedNumber, useAnimatedValue } from '../../app/AnimatedNumber';
import { MotionFade } from '../../app/MotionFade';
import type { QueueNode } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { errorLabel } from '../jobs/labels';
import { StatusBadge } from '../jobs/StatusBadge';
import { QueueWaits } from '../queue/QueueWaits';
import { CleanupItemResult } from './CleanupItemResult';
import { CleanupReview } from './CleanupReview';
import { PageControls, QueryError } from './CleanupPaging';
import { cleanupKeys, CLEANUP_POLL_MS, useCancelCleanupOperation } from './queries';
import classes from './Cleanup.module.css';

const ITEMS_PAGE_SIZE = 50;

function OperationItems({ jobId, operation }: { jobId: string; operation: CleanupOperation }) {
  const { t } = useTranslation();
  const api = useApi();
  const [page, setPage] = useState(1);
  const marker = `${operation.status}/${operation.processed}`;
  const previous = useRef(marker);
  const items = useQuery({
    queryKey: [...cleanupKeys.job(jobId), 'operation-items', operation.id, page],
    queryFn: ({ signal }) => api.listCleanupOperationItems(jobId, operation.id, { offset: (page - 1) * ITEMS_PAGE_SIZE, limit: ITEMS_PAGE_SIZE }, signal),
    refetchInterval: isCleanupOperationActive(operation) ? CLEANUP_POLL_MS : false,
    retry: false,
  });
  const { refetch } = items;
  useEffect(() => {
    if (previous.current !== marker) {
      previous.current = marker;
      void refetch();
    }
  }, [marker, refetch]);

  if (items.isPending) {
    return <Loader size="sm" role="status" aria-label={t('detail.loading')} />;
  }
  if (items.isError) return <QueryError error={items.error} retry={() => void refetch()} />;

  return (
    <>
      <PageControls page={page} total={items.data.total} pageSize={ITEMS_PAGE_SIZE}
        label={t('cleanup.operationItemPages')} onChange={setPage} />
      <ul className={classes.operationItems}>
        {items.data.items.map(({ path, result, target }) => (
          <li key={`${target.candidate_id}/${target.member_id ?? ''}`}>
            <Text size="sm" ff="monospace"><bdi>{path || t('directoryPicker.root')}</bdi></Text>
            {result ? <CleanupItemResult result={result} path={path} /> : (
              <Text size="xs" c="dimmed">{t(isCleanupOperationActive(operation) ? 'cleanup.status.pending' : 'cleanup.itemNotProcessed')}</Text>
            )}
          </li>
        ))}
      </ul>
    </>
  );
}

function CancelOperation({ jobId, operation }: { jobId: string; operation: CleanupOperation }) {
  const { t } = useTranslation();
  const cancel = useCancelCleanupOperation(jobId, operation.id);
  if (!isCleanupOperationActive(operation)) return null;
  if (operation.cancel_requested || cancel.pending || cancel.requested) {
    return <Text size="xs" role="status">{t('queue.cancelling')}</Text>;
  }
  return (
    <>
      <Button size="compact-xs" variant="subtle" color="red" onClick={() => cancel.mutate()}>
        {t('queue.cancelJob', { kind: t('cleanup.manualOperation') })}
      </Button>
      {cancel.isError ? (
        <Text c="red" size="xs" role="alert">
          {cancel.error instanceof ApiError ? errorLabel(t, cancel.error) : t('jobControl.cancelFailed')}
        </Text>
      ) : null}
    </>
  );
}

export function CleanupOperationDetails({ jobId, operation, automatic = false, node }: {
  jobId: string;
  operation: CleanupOperation;
  automatic?: boolean;
  node?: QueueNode;
}) {
  const { t } = useTranslation();
  const format = useFormatters();
  const detailsId = useId();
  const [expanded, setExpanded] = useState(false);
  const active = isCleanupOperationActive(operation);
  const needsReview = !automatic && node !== undefined && isCleanupReviewRequired(node);
  const progress = t('cleanup.operationProgress', { processed: operation.processed, total: operation.total });
  const confirmed = Math.min(Math.max(operation.processed, 0), operation.total);
  const position = operation.total > 0 ? confirmed / operation.total : 0;
  const immediate = !active || operation.cancel_requested;
  const ratio = useAnimatedValue(position, immediate);
  const partial = !active && operation.cleaned < operation.total
    && (operation.cleaned > 0 || operation.freed_bytes > 0 || (operation.processed > 0 && operation.processed < operation.total));
  const stats = {
    cleaned: operation.cleaned,
    deferred: operation.deferred,
    invalidated: operation.invalidated,
    failed: operation.failed,
  } as const;
  return (
    <section className={classes.operation} aria-label={automatic ? t('cleanup.automaticStage') : undefined}>
      <Group gap={6} justify="space-between">
        <Group gap={6}>
          {automatic ? <Text component="h3" fw={600} size="sm">{t('cleanup.automaticStage')}</Text> : null}
          <StatusBadge status={operation.status} />
          {partial ? <Text size="xs">{t('cleanup.partialOperation')}</Text> : null}
        </Group>
        {automatic ? (active && operation.cancel_requested ? <Text size="xs" role="status">{t('queue.cancelling')}</Text> : null)
          : <CancelOperation jobId={jobId} operation={operation} />}
      </Group>
      {needsReview ? <CleanupReview jobId={jobId} operation={operation.id} /> : null}
      <Text ff="monospace" size="sm" role={active ? 'status' : undefined}>
        <AnimatedNumber value={operation.processed} immediate={immediate}
          format={(value) => t('cleanup.operationProgress', { processed: Math.round(value), total: operation.total })} />
      </Text>
      {active && operation.total > 0 ? (
        <div className={classes.operationProgress} role="progressbar" aria-label={progress}
          aria-valuemin={0} aria-valuemax={operation.total} aria-valuenow={confirmed}>
          <motion.div className={classes.operationProgressFill} style={{ scaleX: immediate ? position : ratio }} />
        </div>
      ) : null}
      <div className={classes.metadata}>
        {Object.entries(stats).map(([name, count]) => (
          <Text key={name} size="xs">{t(`cleanup.outcome.${name}`)} · <AnimatedNumber className="live-value" value={count} immediate={immediate} /></Text>
        ))}
        <Text ff="monospace" size="xs">{t('cleanup.freed', { size: format.fileSize(operation.freed_bytes) })}</Text>
      </div>
      <div className={classes.metadata}>
        <Text size="xs">{t(automatic ? 'cleanup.operationStartedAt' : 'cleanup.operationQueuedAt', { time: format.dateTime(operation.created_at) })}</Text>
        {operation.finished_at != null ? <Text size="xs">{t('cleanup.operationFinishedAt', { time: format.dateTime(operation.finished_at) })}</Text> : null}
      </div>
      {operation.error ? <MotionFade><Text size="sm" c="red" role="alert"><bdi>{operation.error}</bdi></Text></MotionFade> : null}
      {node ? <QueueWaits node={node} /> : null}
      {operation.total > 0 ? (
        <div>
          <Button size="compact-xs" variant="default" aria-expanded={expanded} aria-controls={detailsId} onClick={() => setExpanded(!expanded)}>
            {t('cleanup.operationItems')}
          </Button>
          <div id={detailsId} className={classes.operationDetails} hidden={!expanded}>
            {expanded ? <MotionFade><OperationItems jobId={jobId} operation={operation} /></MotionFade> : null}
          </div>
        </div>
      ) : null}
    </section>
  );
}
