import { Alert, Button, Group, Loader, Stack, Text, Title } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { useMatch } from 'react-router';
import type { Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { JobFailureAlert } from '../jobs/FileDiagnostics';
import { JobRecoveryNotice } from '../jobs/JobRecoveryNotice';
import { JobSettings } from '../jobs/JobSettings';
import { JobStatisticsPanel } from '../jobs/JobStatistics';
import { useJob } from '../jobs/queries';
import { useJobAttempts } from '../jobs/workflowQueries';
import classes from './Inspector.module.css';

/** The settings a job was submitted with and its run statistics. */
export function JobPanel({ jobId, onClose }: { jobId: string; onClose: () => void }) {
  const { t } = useTranslation();
  const job = useJob(jobId);
  // The job page already shows the job's failure alert, so the panel beside it shows it only on other pages.
  const onJobPage = useMatch('/jobs/:id') !== null;
  return (
    <div className={classes.content}>
      <div className={classes.body}>
        {job.data !== undefined ? (
          <Stack gap="lg">
            {onJobPage ? null : <><JobFailureAlert job={job.data} /><JobRecoveryNotice job={job.data} /></>}
            <JobSettings job={job.data} />
            <JobAttempts job={job.data} />
            {job.data.kind === 'cleanup_scan' || job.data.kind === 'library_delete' ? null : <JobStatisticsPanel job={job.data} />}
          </Stack>
        ) : job.isError ? (
          <Alert color="red" role="alert">
            <Group justify="space-between">
              <Text size="sm">{t('detail.loadFailed')}</Text>
              <Button size="compact-sm" variant="default" onClick={() => void job.refetch()}>{t('detail.retry')}</Button>
            </Group>
          </Alert>
        ) : (
          <Group justify="center" p="md" role="status" aria-label={t('detail.loading')}><Loader size="sm" /></Group>
        )}
      </div>
      <div className={classes.footer}>
        <Button variant="default" onClick={onClose}>{t('inspector.close')}</Button>
      </div>
    </div>
  );
}

function JobAttempts({ job }: { job: Job }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const attempts = useJobAttempts(job);
  if (attempts.isError && attempts.data === undefined) {
    return (
      <Alert color="red" role="alert" p="xs">
        <Group justify="space-between">
          <Text size="sm">{t('workflow.attemptsFailed')}</Text>
          <Button size="compact-sm" variant="default" onClick={() => void attempts.refetch()}>{t('detail.retry')}</Button>
        </Group>
      </Alert>
    );
  }
  if (!attempts.data?.length) return null;
  return (
    <section aria-label={t('workflow.attempts')}>
      <Title order={3} size="h6">{t('workflow.attempts')}</Title>
      <Stack component="ol" gap="xs" pl="lg">
        {attempts.data.map(({ number, reason, started_at }) => (
          <li key={number}>
            <Text size="sm" fw={600}>{t('workflow.attemptNumber', { number })}</Text>
            <Text size="sm">{t(`workflow.attemptReason.${reason}`, { defaultValue: reason })}</Text>
            <Text size="xs" c="dimmed">
              {started_at == null ? t('workflow.attemptPending') : (
                <time dateTime={new Date(started_at).toISOString()}>{format.dateTime(started_at)}</time>
              )}
            </Text>
          </li>
        ))}
      </Stack>
    </section>
  );
}
