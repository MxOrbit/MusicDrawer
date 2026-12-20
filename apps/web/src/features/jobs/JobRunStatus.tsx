import { Alert, Stack, Text } from '@mantine/core';
import type { TFunction } from 'i18next';
import type { ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import type { components } from '../../api/schema';
import type { Job, JobRun } from '../../api/types';
import { useFormatters, type Formatters } from '../../i18n/format';
import { OriginLabel } from '../sources/OriginLabel';
import { catalogName } from '../tagging/catalogs';
import { reasonLabel, selectedTagFieldLabel } from './labels';
import classes from './JobRunStatus.module.css';

type JobStatistics = components['schemas']['JobStatistics'];

export function useProviderName() {
  const { t } = useTranslation();
  return (provider: string) => {
    if (provider === 'cover_art') return t('jobControl.coverArtArchive');
    if (provider === 'lrclib') return 'LRCLIB';
    if (provider === 'acoustid') return 'AcoustID';
    return catalogName(t, provider);
  };
}

export function JobOriginText({ job, compact = false }: { job: Job; compact?: boolean }) {
  const { t } = useTranslation();
  if (!job.origin) return <>{t('jobControl.manual')}</>;
  return compact
    ? <>{t(`origin.trigger.${job.origin.trigger}`)}</>
    : <OriginLabel origin={job.origin} directory={job.directory} />;
}

export function retryNoticeText(t: TFunction, format: Formatters, retry: NonNullable<JobRun['retry']>): string {
  const parts = [
    t('runRetry.attempt', { attempt: retry.attempt, max: retry.max_attempts }),
    t(`runRetry.reason.${retry.reason}`, { defaultValue: reasonLabel(t, retry.reason) }),
  ];
  if (retry.next_at != null) parts.push(t('runRetry.nextAt', { time: format.dateTime(retry.next_at) }));
  return parts.join(' · ');
}

export function resourceWaitText(t: TFunction, format: Formatters, wait: NonNullable<JobRun['wait']>): string {
  const parts = [t(`runWait.reason.${wait.reason}`)];
  if (wait.detail) parts.push(wait.detail);
  if (wait.next_at != null) parts.push(t('runWait.nextAt', { time: format.dateTime(wait.next_at) }));
  return parts.join(' · ');
}

export function RunWaitNotice({ run, compact = false }: { run: Pick<JobRun, 'retry' | 'wait'>; compact?: boolean }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const { retry, wait } = run;
  const size = compact ? 'xs' : 'sm';
  return <>
    {retry == null ? null : (
      <Text size={size} c="dimmed" className={classes.waitNotice} data-retry>{retryNoticeText(t, format, retry)}</Text>
    )}
    {wait == null ? null : (
      <Text size={size} c="dimmed" className={classes.waitNotice}>{resourceWaitText(t, format, wait)}</Text>
    )}
  </>;
}

export function PathSamples({ paths, count, notes }: { paths: string[]; count: number; notes?: ReadonlyMap<string, ReactNode> }) {
  const { t } = useTranslation();
  const remaining = count - paths.length;
  if (paths.length === 0) return null;
  return (
    <details className={classes.paths}>
      <summary>{t('jobControl.affectedPaths')}</summary>
      <ul>
        {paths.map((path) => (
          <li key={path}>
            <code>{path}</code>
            {notes?.has(path) ? <> · {notes.get(path)}</> : null}
          </li>
        ))}
      </ul>
      {remaining > 0 ? <Text ff="monospace" size="xs" c="dimmed">{t('jobControl.morePaths', { count: remaining })}</Text> : null}
    </details>
  );
}

const WORK_WAIT_LABELS = {
  waiting_for_tags: 'jobControl.waitingForTags',
  write_grace: 'jobControl.waitingForGrace',
  waiting_for_task: 'jobControl.waitingForTask',
  reconciling: 'jobControl.reconciling',
} as const satisfies Record<components['schemas']['WorkWaitReason'], string>;

export function workWaitText(t: TFunction, language: string, wait: JobStatistics['work_waiting'][number]): string {
  const { reason, count, paths } = wait;
  const fields = reason === 'waiting_for_tags' && paths.length === count && paths.every(({ missing_fields }) => missing_fields.length > 0)
    ? [...new Set(paths.flatMap(({ missing_fields }) => missing_fields))]
    : [];
  return fields.length > 0
    ? t('jobControl.waitingForFields', { fields: new Intl.ListFormat(language).format(fields.map((field) => selectedTagFieldLabel(t, field))), count })
    : t(WORK_WAIT_LABELS[reason], { count });
}

function WorkWaitAlert({ wait }: { wait: JobStatistics['work_waiting'][number] }) {
  const { t, i18n } = useTranslation();
  const language = i18n.resolvedLanguage ?? i18n.language;
  const { count, paths } = wait;
  const formatter = new Intl.ListFormat(language);
  const notes = new Map<string, ReactNode>();
  for (const { path, diagnostic, missing_fields } of paths) {
    if (diagnostic != null) {
      notes.set(path, <>{t(`diagnostics.stage.${diagnostic.stage}`)} · <span dir="auto" translate="no">{diagnostic.message}</span></>);
    } else if (missing_fields.length > 0) {
      notes.set(path, formatter.format(missing_fields.map((field) => selectedTagFieldLabel(t, field))));
    }
  }
  return (
    <Alert color="yellow" p="xs">
      <Text ff="monospace" size="sm">{workWaitText(t, language, wait)}</Text>
      <PathSamples paths={paths.map(({ path }) => path)} count={count} notes={notes} />
    </Alert>
  );
}

export function JobWaits({ stats, compact = false }: { stats: Pick<JobStatistics, 'provider_waiting' | 'file_waiting' | 'work_waiting'>; compact?: boolean }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const providerName = useProviderName();
  const providers = stats.provider_waiting.filter(({ count }) => count > 0);
  const files = stats.file_waiting;
  const work = stats.work_waiting;
  if (providers.length === 0 && files.count === 0 && work.length === 0) return null;

  return (
    <Stack gap="xs">
      {providers.map(({ provider, count, resume_at, paths }) => (
        <Alert key={provider} color="orange" p="xs">
          <Text size="sm">
            {t('jobControl.providerWait', { provider: providerName(provider), count, time: format.dateTime(resume_at) })}
          </Text>
          {compact ? null : <PathSamples paths={paths} count={count} />}
        </Alert>
      ))}
      {files.count > 0 ? (
        <Alert color="yellow" p="xs">
          <Text ff="monospace" size="sm">{t('jobControl.fileWait', { count: files.count })}</Text>
          {compact ? null : <PathSamples paths={files.paths} count={files.count} />}
        </Alert>
      ) : null}
      {work.map((wait) => <WorkWaitAlert key={wait.reason} wait={wait} />)}
    </Stack>
  );
}
