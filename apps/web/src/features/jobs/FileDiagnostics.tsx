import { Alert, Badge, Button, Group, Loader, Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { isJobActive, type FileErrorDetail, type FileResult, type Job, type JobFileDetails, type SourceDiagnostic, type SourceOutcome } from '../../api/types';
import { catalogName } from '../tagging/catalogs';
import { useJobFileDetails } from './queries';
import { reasonLabel, selectedTagFieldLabel } from './labels';
import classes from './FileDiagnostics.module.css';

const SOURCE_COLORS: Record<SourceOutcome, string> = {
  found: 'green',
  no_data: 'gray',
  no_match: 'gray',
  failed: 'red',
  not_queried: 'gray',
};

/** A reason that only says again what the outcome word says. */
const REASON_OF_OUTCOME: Partial<Record<SourceOutcome, string[]>> = {
  no_data: ['tag_no_data'],
  no_match: ['no_match'],
};

/**
 * Why one result of a job came out as it did. It asks the server when the panel opens and shows the
 * errors the file gave and what each source answered. The messages are the server's own words.
 */
export function FileDiagnostics({ jobId, rowKey, result }: { jobId: string; rowKey: string; result: FileResult }) {
  const { t } = useTranslation();
  const details = useJobFileDetails(jobId, rowKey);

  if (details.isPending) {
    return <Group justify="center" p="xs" role="status" aria-label={t('diagnostics.loading')}><Loader size="xs" /></Group>;
  }
  if (details.isError) {
    return (
      <Alert color="red" role="alert" p="xs">
        <Group justify="space-between">
          <Text size="sm">{t('diagnostics.loadFailed')}</Text>
          <Button size="compact-sm" variant="default" onClick={() => void details.refetch()}>{t('files.retry')}</Button>
        </Group>
      </Alert>
    );
  }
  // Nothing recorded is only worth saying where someone looks for a cause, which is a failure.
  const failed = result.status === 'failed';
  return <DiagnosticsBody details={details.data} absenceNote={failed ? 'diagnostics.noCause' : null} />;
}

/** The recorded stage and server message of each error, in the server's own words. */
export function FileErrorList({ errors }: { errors: FileErrorDetail[] }) {
  const { t } = useTranslation();
  return (
    <ul className={classes.list}>
      {errors.map((error, index) => (
        <li key={`${error.stage}-${index}`} className={classes.item}>
          <span className={classes.name}>{t(`diagnostics.stage.${error.stage}`, { defaultValue: error.stage })}</span>
          <pre className={classes.message} dir="auto" translate="no">{error.message}</pre>
        </li>
      ))}
    </ul>
  );
}

/**
 * The recorded cause for a whole job, in one alert for the job page and for the inspector on other pages.
 * A failed job says so. A job still active says only that its latest attempt hit an error and that it retries.
 */
export function JobFailureAlert({ job }: { job: Job }) {
  const { t } = useTranslation();
  const failure = job.failure;
  if (job.status === 'failed') {
    return (
      <Alert color="red" title={t('detail.failureReason')} role="alert">
        {job.reason ? <Text size="sm">{reasonLabel(t, job.reason)}</Text> : null}
        {failure == null ? null : <FileErrorList errors={[failure]} />}
        {job.reason || failure != null ? null : <Text size="sm">{t('detail.noCause')}</Text>}
      </Alert>
    );
  }
  if (isJobActive(job) && failure != null) {
    return (
      <Alert color="yellow" title={t('detail.retrying')} role="status">
        <Text size="sm">{t('detail.retryingNote')}</Text>
        <FileErrorList errors={[failure]} />
      </Alert>
    );
  }
  return null;
}

function DiagnosticsBody({ details, absenceNote }: { details: JobFileDetails; absenceNote: string | null }) {
  const { t } = useTranslation();
  if (details.file_errors.length === 0 && details.sources.length === 0) {
    return absenceNote === null ? null : <Text size="sm" c="dimmed">{t(absenceNote)}</Text>;
  }
  return (
    <Stack gap="sm" component="section" aria-label={t('diagnostics.title')}>
      {details.file_errors.length > 0 ? (
        <Stack gap={4}>
          <Text component="h3" size="sm" fw={600} m={0}>{t('diagnostics.fileErrors')}</Text>
          <FileErrorList errors={details.file_errors} />
        </Stack>
      ) : null}
      {details.sources.length > 0 ? (
        <Stack gap={4}>
          <Text component="h3" size="sm" fw={600} m={0}>{t('diagnostics.sources')}</Text>
          <ul className={classes.list}>
            {details.sources.map((source) => <SourceRow key={source.catalog} source={source} />)}
          </ul>
        </Stack>
      ) : null}
    </Stack>
  );
}

function SourceRow({ source }: { source: SourceDiagnostic }) {
  const { t } = useTranslation();
  const reason = source.reason ?? null;
  const showReason = reason !== null && !REASON_OF_OUTCOME[source.outcome]?.includes(reason);
  return (
    <li className={classes.item}>
      <div className={classes.head}>
        <span className={classes.name}>{catalogName(t, source.catalog)}</span>
        <Badge variant="light" color={SOURCE_COLORS[source.outcome]} size="sm">{t(`diagnostics.outcome.${source.outcome}`)}</Badge>
      </div>
      {showReason ? <span className={classes.detail}>{reasonLabel(t, reason)}</span> : null}
      {source.fields.length > 0 ? (
        <span className={classes.detail}>{t('diagnostics.fields', { fields: source.fields.map((field) => selectedTagFieldLabel(t, field)).join(', ') })}</span>
      ) : null}
      {source.errors.map((error, index) => (
        <div key={`${error.field ?? ''}-${index}`}>
          {error.field == null ? null : <span className={classes.detail}>{selectedTagFieldLabel(t, error.field)}</span>}
          <pre className={classes.message} dir="auto" translate="no">{error.message}</pre>
        </div>
      ))}
    </li>
  );
}
