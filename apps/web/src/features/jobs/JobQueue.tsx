import { Alert, Badge, Button, Drawer, Group, Loader, Stack, Text, UnstyledButton } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { IconListDetails } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { isJobActive, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { JobCancelButton, JobOriginText, JobProgress, JobWaits } from './JobRunStatus';
import { StatusBadge } from './StatusBadge';
import classes from './JobQueue.module.css';
import { useJobs, useJobStats } from './queries';

function QueueEntry({ job, selected, onSelect }: { job: Job; selected: boolean; onSelect: () => void }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const active = isJobActive(job);
  const { data: stats } = useJobStats(job, job.status === 'running');

  return (
    <li className={classes.entry} data-selected={selected || undefined}>
      <UnstyledButton className={classes.entryLink} onClick={onSelect} aria-current={selected ? 'true' : undefined}>
        <Group justify="space-between" gap="xs">
          <Text fw={600} size="sm">{t(`jobKind.${job.kind}`)}</Text>
          <StatusBadge status={job.status} />
        </Group>
        <Text size="sm" className={classes.path}>{job.directory === '' ? t('directoryPicker.root') : `/${job.directory}`}</Text>
        <Text size="xs" c="dimmed">
          <JobOriginText job={job} compact /> · {format.dateTime(job.created_at)}
        </Text>
      </UnstyledButton>
      <Stack gap="xs" className={classes.entryStatus}>
        <JobProgress job={job} compact />
        {active && stats ? <JobWaits stats={stats} compact /> : null}
        {active ? <JobCancelButton job={job} /> : null}
      </Stack>
    </li>
  );
}

export function JobQueue({ selectedId, onSelect }: { selectedId: string | null; onSelect: (id: string) => void }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const [opened, drawer] = useDisclosure(false);
  const jobs = useJobs();
  const activeCount = jobs.data?.filter(isJobActive).length ?? 0;
  const entries = [...(jobs.data ?? [])].sort((left, right) => Number(isJobActive(right)) - Number(isJobActive(left)));

  return (
    <>
      <Button
        variant="default"
        leftSection={<IconListDetails size={16} aria-hidden />}
        rightSection={activeCount > 0 ? <Badge size="sm" variant="light" aria-hidden>{format.number(activeCount)}</Badge> : undefined}
        aria-haspopup="dialog"
        aria-expanded={opened}
        aria-label={activeCount > 0 ? t('jobControl.queueActive', { count: activeCount }) : t('jobControl.queue')}
        onClick={drawer.open}
      >
        {t('jobControl.queue')}
      </Button>
      <Drawer
        opened={opened}
        onClose={drawer.close}
        title={t('jobControl.queue')}
        position="right"
        size="28rem"
        closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      >
        {jobs.isPending ? (
          <Group justify="center" p="md" role="status" aria-label={t('jobControl.loading')}>
            <Loader size="sm" />
          </Group>
        ) : null}
        {jobs.isError ? (
          <Alert color="red" role="alert" mb="sm">
            <Group justify="space-between">
              <Text size="sm">{t('recent.loadFailed')}</Text>
              <Button size="compact-sm" variant="default" onClick={() => void jobs.refetch()}>
                {t('recent.retry')}
              </Button>
            </Group>
          </Alert>
        ) : null}
        {jobs.data?.length === 0 ? <Text c="dimmed" size="sm">{t('recent.empty')}</Text> : null}
        {entries.length > 0 ? (
          <ul className={classes.list}>
            {entries.map((job) => (
              <QueueEntry
                key={job.id}
                job={job}
                selected={job.id === selectedId}
                onSelect={() => {
                  drawer.close();
                  onSelect(job.id);
                }}
              />
            ))}
          </ul>
        ) : null}
      </Drawer>
    </>
  );
}
