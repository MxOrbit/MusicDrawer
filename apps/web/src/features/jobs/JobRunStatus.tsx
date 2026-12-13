import { Alert, Button, Group, Stack, Text } from '@mantine/core';
import type { TFunction } from 'i18next';
import { useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { components } from '../../api/schema';
import { isJobActive, processedCount, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { OriginLabel } from '../sources/OriginLabel';
import { catalogName } from '../tagging/catalogs';
import { errorLabel, selectedTagFieldLabel } from './labels';
import { useCancelJob } from './queries';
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

export function JobProgress({ job, compact = false }: { job: Job; compact?: boolean }) {
  const { t } = useTranslation();
  return (
    <Stack gap={4}>
      {job.status === 'running' && !compact ? <progress className={classes.progress} aria-label={t('detail.processing')} /> : null}
      <Text size={compact ? 'xs' : 'sm'} c="dimmed" role={compact ? undefined : 'status'}>
        {t('detail.processedSoFar', { count: processedCount(job) })}
      </Text>
    </Stack>
  );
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
      {remaining > 0 ? <Text size="xs" c="dimmed">{t('jobControl.morePaths', { count: remaining })}</Text> : null}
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
      <Text size="sm">{workWaitText(t, language, wait)}</Text>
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
          <Text size="sm">{t('jobControl.fileWait', { count: files.count })}</Text>
          {compact ? null : <PathSamples paths={files.paths} count={files.count} />}
        </Alert>
      ) : null}
      {work.map((wait) => <WorkWaitAlert key={wait.reason} wait={wait} />)}
    </Stack>
  );
}

export function JobCancelButton({ job }: { job: Job }) {
  const { t } = useTranslation();
  const cancel = useCancelJob(job.id);
  const [confirming, setConfirming] = useState(false);

  if (!isJobActive(job)) return null;
  if (cancel.requested) return <Text size="sm" c="dimmed" role="status">{t('jobControl.cancelRequested')}</Text>;

  return (
    <Stack gap="xs" align="flex-start">
      {cancel.isError ? (
        <Alert color="red" role="alert" p="xs">
          {cancel.error instanceof ApiError ? errorLabel(t, cancel.error) : t('jobControl.cancelFailed')}
        </Alert>
      ) : null}
      {confirming ? (
        <>
          <Text size="sm">{t('jobControl.cancelConfirm')}</Text>
          <Group gap="xs">
            <Button
              size="compact-sm"
              color="red"
              loading={cancel.pending}
              onClick={() => cancel.mutate()}
            >
              {t('jobControl.confirmCancel')}
            </Button>
            <Button
              size="compact-sm"
              variant="default"
              disabled={cancel.pending}
              onClick={() => { cancel.reset(); setConfirming(false); }}
            >
              {t('jobControl.keepRunning')}
            </Button>
          </Group>
        </>
      ) : (
        <Button size="compact-sm" color="red" variant="subtle" disabled={cancel.pending} onClick={() => setConfirming(true)}>
          {t('jobControl.cancel')}
        </Button>
      )}
    </Stack>
  );
}
