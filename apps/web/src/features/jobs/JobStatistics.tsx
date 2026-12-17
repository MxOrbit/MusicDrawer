import { IconChevronDown, IconChevronRight } from '@tabler/icons-react';
import { Alert, Button, Group, SimpleGrid, Stack, Text, Title } from '@mantine/core';
import { createContext, useContext, useId, useMemo, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import type { components } from '../../api/schema';
import { isJobActive, isJobCancelling, type Job } from '../../api/types';
import { AnimatedNumber } from '../../app/AnimatedNumber';
import { MotionDisclosure } from '../../app/MotionDisclosure';
import { useFormatters } from '../../i18n/format';
import { JobWaits, PathSamples, useProviderName } from './JobRunStatus';
import { UsageMetrics } from './UsageMetrics';
import { selectedTagFieldLabel } from './labels';
import { useJobStats } from './queries';
import classes from './JobStatistics.module.css';

type Statistics = components['schemas']['JobStatistics'];
type ProviderStatistics = components['schemas']['ProviderStatistics'];
const ImmediateMetrics = createContext(false);

function useDuration() {
  const { i18n } = useTranslation();
  const format = useFormatters();
  const locale = i18n.resolvedLanguage ?? i18n.language;
  const seconds = useMemo(() => new Intl.NumberFormat(locale, {
    style: 'unit',
    unit: 'second',
    maximumFractionDigits: 2,
  }), [locale]);
  const milliseconds = useMemo(() => new Intl.NumberFormat(locale, {
    style: 'unit',
    unit: 'millisecond',
    maximumFractionDigits: 2,
  }), [locale]);
  return (ms: number) => {
    if (ms > 0 && ms < 100) return milliseconds.format(ms);
    return ms < 60_000 ? seconds.format(ms / 1000) : format.duration(ms);
  };
}

function Metric({ name, value, format, note }: {
  name: string;
  value: ReactNode;
  format?: (value: number) => string;
  note?: string;
}) {
  const immediate = useContext(ImmediateMetrics);
  return (
    <div>
      <dt>{name}</dt>
      <dd>
        {typeof value === 'number' ? <AnimatedNumber value={value} format={format} immediate={immediate} /> : value ?? '—'}
        {note ? <span className={classes.metricNote}>{note}</span> : null}
      </dd>
    </div>
  );
}

function RunTiming({ stats }: { stats: Statistics }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const duration = useDuration();
  const hasAverage = stats.average_file_ms != null && stats.timed_files > 0;

  return (
    <div className={classes.timing}>
      <dl className={`${classes.metrics} ${classes.timingMetrics} ${classes.durations}`}>
        <Metric name={t('jobControl.runTime')} value={stats.duration_ms} format={duration} />
        <Metric name={t('jobControl.queuedTime')} value={stats.queued_ms} format={duration} />
        <Metric
          name={t('jobControl.averageFile')}
          value={hasAverage ? stats.average_file_ms : null}
          format={duration}
          note={hasAverage ? t('jobControl.timedFiles', { count: stats.timed_files }) : undefined}
        />
      </dl>
      {stats.started_at != null || stats.finished_at != null ? (
        <dl className={`${classes.metrics} ${classes.timestamps}`}>
          {stats.started_at != null ? (
            <Metric name={t('jobControl.startedAt')} value={
              <time dateTime={new Date(stats.started_at).toISOString()}>{format.dateTime(stats.started_at)}</time>
            } />
          ) : null}
          {stats.finished_at != null ? (
            <Metric name={t('jobControl.finishedAt')} value={
              <time dateTime={new Date(stats.finished_at).toISOString()}>{format.dateTime(stats.finished_at)}</time>
            } />
          ) : null}
        </dl>
      ) : null}
    </div>
  );
}

function WorkTotals({ stats, kind }: { stats: Statistics; kind: Job['kind'] }) {
  const { t } = useTranslation();
  const albums = !stats.usage_complete && stats.processed_albums === 0 ? null : stats.processed_albums;
  const albumJob = kind === 'archive_music';
  const hasUsage = stats.providers.length > 0 || stats.network_requests > 0 || stats.cache_hits > 0
    || stats.shared_requests > 0 || stats.associations > 0;
  const showUsage = hasUsage || kind === 'tag' || albumJob;
  const albumNote = albums == null ? 'jobControl.albumCountUnavailable' : 'jobControl.groupAlbumCountHint';

  return (
    <Stack gap={6} className={classes.counts}>
      <dl className={`${classes.metrics} ${classes.workCounts}`}>
        <Metric name={t('jobControl.processedFiles')} value={stats.processed_files} />
        {albumJob ? <Metric name={t('jobControl.processedAlbums')} value={albums} /> : null}
        {showUsage ? <UsageMetrics usage={stats} complete={stats.usage_complete} /> : null}
      </dl>
      {albumJob ? <Text size="xs" c="dimmed">{t(albumNote)}</Text> : null}
      {stats.network_requests > 0 || stats.shared_requests > 0 ? <Text size="xs" c="dimmed">{t('jobControl.usageHint')}</Text> : null}
      {!stats.usage_complete && (showUsage || albumJob) ? (
        <Text size="xs" c="dimmed">{t('jobControl.usageIncomplete')}</Text>
      ) : null}
    </Stack>
  );
}

function ProviderDetails({ provider, complete }: { provider: ProviderStatistics; complete: boolean }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const duration = useDuration();
  const providerName = useProviderName();
  const failure = provider.last_failure;

  function failureReason(reason: string) {
    const status = /^http_(\d+)$/.exec(reason)?.[1];
    return status === undefined
      ? t(`jobControl.providerErrors.${reason}`, { defaultValue: reason })
      : t('errors.http', { status });
  }

  return (
    <section className={classes.provider} aria-label={providerName(provider.provider)}>
      <Title order={5} size="sm">{providerName(provider.provider)}</Title>
      <dl className={`${classes.metrics} ${classes.providerCounts}`}>
        <UsageMetrics usage={{ ...provider, network_requests: provider.requests }} complete={complete} />
        <Metric name={t('jobControl.requestFailures')} value={provider.failures} />
        <Metric name={t('jobControl.averageRequest')} value={provider.average_request_ms} format={duration} />
      </dl>
      <details className={classes.providerDetails}>
        <summary>{t('jobControl.providerDetails')}</summary>
        <dl className={classes.metrics}>
          <Metric name={t('jobControl.consecutiveFailures')} value={provider.consecutive_failures} />
          <Metric name={t('jobControl.rateLimited')} value={provider.rate_limited} />
          <Metric name={t('jobControl.requestTime')} value={provider.request_ms} format={duration} />
          <Metric name={t('jobControl.limiterTime')} value={provider.rate_wait_ms} format={duration} />
        </dl>
        {failure ? (
          <Text size="sm" mt="xs" className={classes.failure}>
            {t('jobControl.lastFailure', { error: failureReason(failure.reason), time: format.dateTime(failure.at) })}
            {' · '}<code dir="auto" translate="no">{failure.path}</code>
          </Text>
        ) : null}
        <PathSamples paths={provider.failure_paths} count={provider.failure_path_count} />
      </details>
    </section>
  );
}

function TagFieldCounts({ counts, heading }: { counts: Record<string, number | undefined>; heading: string }) {
  const { t } = useTranslation();
  return (
    <div>
      <Text size="sm" fw={600}>{heading}</Text>
      <dl className={classes.metrics}>
        {Object.entries(counts).map(([field, count]) => count ? (
          <Metric key={field} name={selectedTagFieldLabel(t, field)} value={count} />
        ) : null)}
      </dl>
    </div>
  );
}

function TagFieldSummary({ stats }: { stats: Statistics }) {
  const { t } = useTranslation();
  const updated = Object.values(stats.updated_fields).some((count) => count && count > 0);
  const missing = Object.values(stats.remaining_fields).some((count) => count && count > 0);
  if (!updated && !missing) return null;

  return (
    <Stack gap="xs">
      <Title order={4} size="h6">{t('jobControl.tagFieldsHeading')}</Title>
      {stats.partial_tag_files > 0 ? (
        <Text ff="monospace" size="sm" c="dimmed">{t('jobControl.partialFiles', { count: stats.partial_tag_files })}</Text>
      ) : null}
      <SimpleGrid cols={{ base: 1, sm: 2 }}>
        {updated ? <TagFieldCounts counts={stats.updated_fields} heading={t('jobControl.updatedFields')} /> : null}
        {missing ? <TagFieldCounts counts={stats.remaining_fields} heading={t('jobControl.remainingFields')} /> : null}
      </SimpleGrid>
    </Stack>
  );
}

export function JobStatisticsPanel({ job }: { job: Job }) {
  const { t } = useTranslation();
  const duration = useDuration();
  const query = useJobStats(job);
  const stats = query.data;
  const active = isJobActive(job);
  const [preference, setPreference] = useState<boolean | null>(null);
  const expanded = preference ?? active;
  const detailsId = useId();

  return (
    <section aria-labelledby="job-stats-heading" className={classes.panel}>
      <ImmediateMetrics value={job.state !== 'running' || isJobCancelling(job)}>
        <Stack gap="md">
          <div className={classes.summary}>
            <Title order={3} size="h5" id="job-stats-heading">
              <button type="button" className={classes.toggle} aria-expanded={expanded} aria-controls={detailsId} onClick={() => setPreference(!expanded)}>
                {expanded ? <IconChevronDown size={16} /> : <IconChevronRight size={16} />}
                {t('jobControl.statistics')}
              </button>
            </Title>
            {stats && !expanded && (
              <dl className={classes.headlineMetrics}>
                <Metric name={t('jobControl.processedFiles')} value={stats.processed_files} />
                <Metric name={t('jobControl.runTime')} value={stats.duration_ms} format={duration} />
                <Metric name={t('jobControl.averageFile')} value={stats.average_file_ms} format={duration} />
              </dl>
            )}
          </div>
          {query.isPending ? <Text size="sm" c="dimmed" role="status">{t('jobControl.loadingStatistics')}</Text> : null}
          {query.isError ? (
            <Alert color="red" role="alert">
              <Group justify="space-between">
                <Text size="sm">{t('jobControl.statisticsFailed')}</Text>
                <Button size="compact-sm" variant="default" onClick={() => void query.refetch()}>{t('detail.retry')}</Button>
              </Group>
            </Alert>
          ) : null}
          <div id={detailsId}>
            <MotionDisclosure open={Boolean(stats && expanded)}>
              {stats ? <Stack gap="md">
                {active ? <JobWaits stats={stats} /> : null}
                <RunTiming stats={stats} />
                <WorkTotals stats={stats} kind={job.kind} />
                {job.kind === 'tag' ? <TagFieldSummary stats={stats} /> : null}
                <Stack gap={4} className={classes.cumulative}>
                  <Title order={4} size="h6">{t('jobControl.cumulativeTime')}</Title>
                  <Text size="xs" c="dimmed">{t('jobControl.cumulativeHint')}</Text>
                  <dl className={`${classes.metrics} ${classes.timingMetrics}`}>
                    <Metric name={t('jobControl.readTime')} value={stats.stages.read_ms} format={duration} />
                    <Metric name={t('jobControl.fileWaitTime')} value={stats.stages.file_wait_ms} format={duration} />
                    <Metric name={t('jobControl.writeTime')} value={stats.stages.write_ms} format={duration} />
                  </dl>
                </Stack>
                {stats.providers.length > 0 ? (
                  <Stack gap="xs">
                    <Title order={4} size="h6">{t('jobControl.providers')}</Title>
                    {stats.providers.map((provider) => (
                      <ProviderDetails key={provider.provider} provider={provider} complete={stats.usage_complete} />
                    ))}
                  </Stack>
                ) : null}
              </Stack> : null}
            </MotionDisclosure>
          </div>
        </Stack>
      </ImmediateMetrics>
    </section>
  );
}
