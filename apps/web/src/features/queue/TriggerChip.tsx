import { Badge, Group, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';

export function TriggerChip({ job }: { job: Job }) {
  const { t } = useTranslation();
  const origin = job.origin?.trigger;
  const trigger = origin === 'scan_added' || origin === 'filesystem' ? t(`origin.trigger.${origin}`) : t(`trigger.${job.trigger}`);
  const label = job.origin
    ? t('queue.originOn', { trigger, folder: job.directory === '' ? t('directoryPicker.root') : `/${job.directory}` })
    : trigger;
  return (
    <Group gap={4} wrap="wrap">
      <Badge variant="outline" color="gray" size="sm" title={label}>{trigger}</Badge>
      {job.origin ? <Text span size="xs" lineClamp={2}>{job.origin.plan_name}</Text> : null}
    </Group>
  );
}
