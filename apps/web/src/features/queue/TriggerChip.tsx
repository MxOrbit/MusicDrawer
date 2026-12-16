import { Badge, Group, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { Job } from '../../api/types';

export function TriggerChip({ job }: { job: Job }) {
  const { t } = useTranslation();
  const label = job.origin
    ? t('queue.originOn', { trigger: t(`trigger.${job.trigger}`), folder: job.directory === '' ? t('directoryPicker.root') : `/${job.directory}` })
    : t(`trigger.${job.trigger}`);
  return (
    <Group gap={4} wrap="wrap">
      <Badge variant="outline" color="gray" size="sm" title={label}>{t(`trigger.${job.trigger}`)}</Badge>
      {job.origin ? <Text span size="xs" lineClamp={2}>{job.origin.plan_name}</Text> : null}
    </Group>
  );
}
