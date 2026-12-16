import { Alert, Button, Group, Loader, Stack, Text } from '@mantine/core';
import { IconArrowLeft } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { Link, useParams } from 'react-router';
import type { Job, ListenerBatch } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { StatusBadge } from '../jobs/StatusBadge';
import page from '../pages/Page.module.css';
import { JobQueueDetails, QueuePath } from '../queue/QueueWaits';
import { useListenerBatches, useListeners } from './useListeners';
import classes from './ListenerPage.module.css';

export function RunBackLink({ job }: { job: Job }) {
  const { t } = useTranslation();
  const source = job.origin?.trigger === 'scan_added' ? job.origin.source_id : undefined;
  return (
    <Link className={page.back} to={source ? `/automation/listeners/${encodeURIComponent(source)}` : '/'}
      aria-label={source ? t('listenerDetail.title') : t('library.backLabel')}>
      <IconArrowLeft size={14} aria-hidden />
      {source ? t('listenerDetail.title') : t('library.back')}
    </Link>
  );
}

function BatchRow({ batch }: { batch: ListenerBatch }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const { job, input_count, scan_id } = batch;
  return (
    <li className={classes.batch}>
      <Group gap="xs">
        <Link className={classes.plan} to={`/jobs/${encodeURIComponent(job.id)}`}>
          {job.origin?.plan_name} · {format.dateTime(job.created_at)}
        </Link>
        <StatusBadge status={job.status} />
        <Text size="sm">{t('listenerDetail.input', { count: input_count })}</Text>
        {job.failed > 0 ? <Text size="sm" c="red">{t('workflow.failedFiles', { count: job.failed })}</Text> : null}
      </Group>
      <Group gap="sm" className={page.meta}>
        <span>{t('origin.trigger.scan_added')}</span>
        <span>{t('listenerDetail.trigger', { id: job.origin?.trigger_id })}</span>
        <Link className={page.back} to={`/jobs/${encodeURIComponent(scan_id)}`}>{t('listenerDetail.fromScan')}</Link>
      </Group>
      <JobQueueDetails jobId={job.id} />
    </li>
  );
}

export function ListenerPage() {
  const { sourceId = '' } = useParams();
  const { t } = useTranslation();
  const listeners = useListeners();
  const history = useListenerBatches(sourceId);
  const listener = listeners.data?.find(({ source_id }) => source_id === sourceId);
  const batches = history.data?.pages.flat() ?? [];
  const directory = listener?.directory ?? batches[0]?.job.directory;
  return (
    <div className={page.page}>
      <div className={page.header}>
        <div className={page.jobTitle}>
          <Link className={page.back} to="/automation"><IconArrowLeft size={14} aria-hidden />{t('nav.sources')}</Link>
          <h2 className={page.title}>{t('listenerDetail.title')}</h2>
          {directory !== undefined ? <QueuePath path={directory} directory /> : null}
        </div>
        {listener ? (
          <Group gap="xs">
            {listener.incident ? null : <Text size="sm">{t(listener.enabled ? 'sources.listener.ready' : 'sources.listener.paused')}</Text>}
            {listener.current ? <Link className={page.jobLink} to={`/jobs/${listener.current.job.id}`}>
              {t('sources.listener.currentBatch', { status: t(`jobStatus.${listener.current.job.status}`) })}
            </Link> : null}
            {listener.backlog > 0 ? <Text size="sm">{t('sources.listener.backlog', { count: listener.backlog })}</Text> : null}
          </Group>
        ) : null}
      </div>
      {listener?.incident ? <Alert color="red" title={t('sources.listener.incident')}>{listener.incident.message}</Alert> : null}
      {listeners.isError || history.isError ? (
        <Alert color="red" role="alert">
          <Group>
            {t(listeners.isError ? 'sources.listener.unavailable' : 'recent.loadFailed')}
            <Button size="compact-sm" variant="default" onClick={() => {
              if (listeners.isError) void listeners.refetch();
              if (history.isError) void history.refetch();
            }}>{t('recent.retry')}</Button>
          </Group>
        </Alert>
      ) : null}
      {history.isPending ? <Loader aria-label={t('detail.loading')} /> : null}
      {history.isSuccess && batches.length === 0 ? <Text c="dimmed">{t('listenerDetail.empty')}</Text> : null}
      <Stack component="ol" gap={0} m={0} p={0} aria-label={t('listenerDetail.title')}>
        {batches.map((batch) => <BatchRow key={batch.job.id} batch={batch} />)}
      </Stack>
      {history.hasNextPage ? <Group justify="center">
        <Button variant="default" loading={history.isFetchingNextPage} onClick={() => void history.fetchNextPage()}>
          {t('files.loadMore')}
        </Button>
      </Group> : null}
    </div>
  );
}
