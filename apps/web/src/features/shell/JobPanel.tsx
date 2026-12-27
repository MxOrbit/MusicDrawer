import { Alert, Button, Group, Loader, Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { useMatch } from 'react-router';
import { RunProgress } from '../jobs/RunProgress';
import { JobAttempts } from '../jobs/JobAttempts';
import { JobFailureAlert } from '../jobs/FileDiagnostics';
import { JobRecoveryNotice } from '../jobs/JobRecoveryNotice';
import { RunStatusBadges } from '../jobs/StatusBadge';
import { JobStateLine } from '../queue/JobStateLine';
import { JobSettings } from '../jobs/JobSettings';
import { JobStatisticsPanel } from '../jobs/JobStatistics';
import { useJob } from '../jobs/queries';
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
            <RunStatusBadges run={job.data} />
            <RunProgress stages={job.data.stages} running={job.data.state === 'running'} />
            {onJobPage ? null : <>
              <JobStateLine job={job.data} hideStages />
              <JobFailureAlert job={job.data} />
              <JobRecoveryNotice job={job.data} />
            </>}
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
