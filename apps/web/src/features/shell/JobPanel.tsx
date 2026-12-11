import { Alert, Button, Group, Loader, Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { JobSettings } from '../jobs/JobSettings';
import { JobStatisticsPanel } from '../jobs/JobStatistics';
import { useJob } from '../jobs/queries';
import classes from './Inspector.module.css';

/** The settings a job was submitted with and its run statistics. */
export function JobPanel({ jobId, onClose }: { jobId: string; onClose: () => void }) {
  const { t } = useTranslation();
  const job = useJob(jobId);
  return (
    <div className={classes.content}>
      <div className={classes.body}>
        {job.data !== undefined ? (
          <Stack gap="lg">
            <JobSettings job={job.data} />
            <JobStatisticsPanel job={job.data} />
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
