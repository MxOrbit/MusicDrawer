import { Badge, Group, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';

/** Names what started a job. A scheduled or watched job also names its folder in the tooltip. */
export function TriggerChip({ job }: { job: Job }) {
  const { t } = useTranslation();
  const label = job.origin
    ? t('queue.originOn', { trigger: t(`trigger.${job.trigger}`), folder: job.directory === '' ? t('directoryPicker.root') : `/${job.directory}` })
    : t(`trigger.${job.trigger}`);
  return (
    <Group gap={4} wrap="wrap">
      <Badge variant="outline" color="gray" size="sm" title={label}>{t(`trigger.${job.trigger}`)}</Badge>
      <TriggerCount job={job} />
    </Group>
  );
}

export function TriggerCount({ job }: { job: Job }) {
  const { t } = useTranslation();
  const count = job.trigger_count ?? 1;
  return count > 1 ? <Text span size="xs" c="dimmed">{t('queue.combinedTriggers', { count })}</Text> : null;
}
