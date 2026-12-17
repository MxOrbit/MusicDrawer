import { Alert, Button, Group, Loader, Stack, Text } from '@mantine/core';
import { IconArrowLeft } from '@tabler/icons-react';
import { isListenerJob } from '../queue/listenerQueue';
import { useTranslation } from 'react-i18next';
import { Link, useParams } from 'react-router';
import type { Job, ListenerBatch } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { runStatusLabel } from '../jobs/labels';
import { RunStatusBadges } from '../jobs/StatusBadge';
import page from '../pages/Page.module.css';
import { JobStateLine } from '../queue/JobStateLine';
import { JobQueueDetails, QueuePath } from '../queue/QueueWaits';
import { useListenerBatches, useListeners } from './useListeners';
import classes from './ListenerPage.module.css';

export function RunBackLink({ job }: { job: Job }) {
  const { t } = useTranslation();
  const source = isListenerJob(job) ? job.origin?.source_id : undefined;
  return (
    <Link className={page.back} to={source ? `/automation/listeners/${encodeURIComponent(source)}` : '/'}
      aria-label={source ? t('listenerDetail.title') : t('library.backLabel')}>
      <IconArrowLeft size={14} aria-hidden />
      {source ? t('listenerDetail.title') : t('library.back')}
    </Link>
  );
}

export function FileEventSummary({ job, detailed = false }: { job: Job; detailed?: boolean }) {
  const { t, i18n } = useTranslation();
  const format = useFormatters();
  const event = job.origin?.file_event;
  if (!event) return null;
  const locale = i18n.resolvedLanguage ?? i18n.language;
  const time = new Intl.DateTimeFormat(locale, { dateStyle: 'medium', timeStyle: 'medium' });
  const list = new Intl.ListFormat(locale, { type: 'disjunction' });
  const paths = job.origin?.event_paths ?? [];
  return (
    <Stack gap={4} className={classes.event}>
      <span>
        {t(`fileEvents.kind.${event.kind}`)} · {event.from ? <><bdi>{event.from}</bdi> → </> : null}
        <bdi>{event.path}</bdi>
      </span>
      <span>{t(`fileEvents.scope.${event.scope}`)} · {time.formatRange(event.first_at, Math.max(event.first_at, event.last_at))}</span>
      {detailed ? <>
        {paths.length ? <span>{paths.slice(0, 10).map((path) => <bdi key={path}>/{path} </bdi>)}{paths.length > 10 ? '…' : null}</span> : null}
        <span>{t(`fileEvents.quiet.mode.${event.quiet.mode ?? 'source'}`)} · {format.duration((event.quiet.seconds ?? 10) * 1000)}</span>
        {event.quiet.include_ignored ? <span>{t('fileEvents.quiet.includeIgnored')}</span> : null}
        {event.filter.include_unmatched ? <span>{t('fileEvents.includeUnmatched')}</span> : null}
        {event.filter.groups.map((group, index) => (
          <span key={index}>{t('fileEvents.summary.match', {
            events: list.format(group.events.map((kind) => t(`fileEvents.kind.${kind}`))),
            types: list.format([...(group.categories ?? []).map((category) => t(`fileEvents.category.${category}`)), ...group.include ?? []]),
            location: group.paths?.length ? list.format(group.paths) : t('fileEvents.summary.anyLocation'),
          })}</span>
        ))}
        {event.filter.exclude?.length ? <span>{t('fileEvents.conditions.exclude')} · {list.format(event.filter.exclude)}</span> : null}
      </> : null}
    </Stack>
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
        <RunStatusBadges run={job} />
        <Text size="sm">{job.origin?.file_event
          ? t('listenerDetail.matches', { total: input_count })
          : t('listenerDetail.input', { count: input_count })}</Text>
        {job.failed > 0 ? <Text ff="monospace" size="sm" c="red">{t('workflow.failedFiles', { count: job.failed })}</Text> : null}
      </Group>
      <Group gap="sm" className={page.meta}>
        <span>{t(job.origin?.file_event ? 'origin.trigger.filesystem' : 'origin.trigger.scan_added')}</span>
        <span>{t('listenerDetail.trigger', { id: job.origin?.trigger_id })}</span>
        {scan_id ? <Link className={page.back} to={`/jobs/${encodeURIComponent(scan_id)}`}>{t('listenerDetail.fromScan')}</Link> : null}
      </Group>
      <FileEventSummary job={job} />
      <JobStateLine job={job} compact />
      <JobQueueDetails jobId={job.id} />
    </li>
  );
}

export function ListenerPage() {
  const { sourceId = '' } = useParams();
  const { t } = useTranslation();
  const listeners = useListeners();
  const listener = listeners.data?.find(({ source_id }) => source_id === sourceId);
  const history = useListenerBatches(sourceId, listener?.enabled);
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
              {t('sources.listener.currentBatch', { status: runStatusLabel(t, listener.current.job) })}
            </Link> : null}
            {listener.backlog > 0 ? <Text ff="monospace" size="sm">{t('sources.listener.backlog', { count: listener.backlog })}</Text> : null}
          </Group>
        ) : null}
      </div>
      {listener?.incident ? <Alert color="red" title={t('sources.listener.incident')}>
        {listener.files_enabled ? `${t('fileEvents.title')} · ` : null}{listener.incident.message}
        {listener.files_enabled && listener.scan_enabled ? <Text size="sm">{t('fileEvents.listener.sourceStatus', {
          source: t('fileEvents.listener.scan'), status: t('fileEvents.listener.ready'),
        })}</Text> : null}
      </Alert> : null}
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
