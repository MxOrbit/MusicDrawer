import { Alert, Button, Group, Loader, Stack, Text, Title, UnstyledButton } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { processedCount, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { baseName } from '../library/paths';
import classes from './RecentJobs.module.css';
import { StatusBadge } from './StatusBadge';
import { useJobs } from './queries';

interface RecentJobsProps {
  selectedId: string | null;
  onSelect: (job: Job) => void;
}

export function RecentJobs({ selectedId, onSelect }: RecentJobsProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const jobs = useJobs();

  return (
    <section aria-labelledby="recent-jobs-heading" className={classes.panel}>
      <Title order={2} size="h4" id="recent-jobs-heading" mb="sm">
        {t('recent.heading')}
      </Title>

      {jobs.isPending ? (
        <Group justify="center" p="md">
          <Loader size="sm" />
        </Group>
      ) : jobs.isError ? (
        <Alert color="red" role="alert">
          <Group justify="space-between">
            <Text size="sm">{t('recent.loadFailed')}</Text>
            <Button size="compact-sm" variant="default" onClick={() => void jobs.refetch()}>
              {t('recent.retry')}
            </Button>
          </Group>
        </Alert>
      ) : jobs.data.length === 0 ? (
        <Text c="dimmed" size="sm">
          {t('recent.empty')}
        </Text>
      ) : (
        <ul className={classes.list}>
          {jobs.data.map((job) => (
            <li key={job.id}>
              <UnstyledButton
                className={classes.entry}
                onClick={() => onSelect(job)}
                aria-current={job.id === selectedId ? 'true' : undefined}
                data-selected={job.id === selectedId || undefined}
              >
                <Stack gap={2} className={classes.entryText}>
                  <Group justify="space-between" gap="xs" wrap="nowrap">
                    <Text fw={600} size="sm">
                      {t(`jobKind.${job.kind}`)}
                    </Text>
                    <StatusBadge status={job.status} />
                  </Group>
                  <Text size="xs" c="dimmed" truncate title={`/${job.directory}`}>
                    {job.directory === ''
                      ? t('directoryPicker.root')
                      : t('recent.inFolder', { folder: baseName(job.directory) })}
                  </Text>
                  <Text size="xs" c="dimmed">
                    {format.relativeTime(job.created_at)} · {t('recent.processed', { count: processedCount(job) })}
                    {job.origin ? ` · ${t(`origin.trigger.${job.origin.trigger}`)}` : null}
                  </Text>
                </Stack>
              </UnstyledButton>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
