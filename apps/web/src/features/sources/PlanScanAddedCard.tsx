import { ActionIcon, Alert, Group, Stack, Switch, Text } from '@mantine/core';
import { IconTrash } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { taskKind, type pauseReason, type ScanAddedTriggerDraft, type StepDraft } from './form';
import classes from './SourcesPanel.module.css';

interface Props {
  trigger: ScanAddedTriggerDraft;
  position: number;
  steps: readonly StepDraft[];
  reason: ReturnType<typeof pauseReason>;
  onChange: (trigger: ScanAddedTriggerDraft) => void;
  onRemove: () => void;
}

export function PlanScanAddedCard({ trigger, position, steps, reason, onChange, onRemove }: Props) {
  const { t } = useTranslation();
  const tasks = steps.map(({ task }) => taskKind(task));

  return (
    <li className={classes.trigger}>
      <Stack gap="xs">
        <Group justify="space-between" align="flex-start">
          <div>
            <Text fw={600}>{t('plans.scanAdded.title')}</Text>
            {reason ? <Text c="var(--md-ink-muted)" size="xs">{t(`sources.status.${reason}`)}</Text> : null}
          </div>
          <ActionIcon variant="subtle" color="red" aria-label={t('plans.scanAdded.remove', { position })}
            onClick={onRemove}><IconTrash size={16} /></ActionIcon>
        </Group>
        <Switch label={t('plans.scanAdded.enable')} checked={trigger.enabled}
          onChange={(event) => onChange({ ...trigger, enabled: event.currentTarget.checked })} />
        <Text size="sm">{t('plans.scanAdded.description')}</Text>
        {tasks.includes('archive_music') ? <Text size="sm">{t('plans.scanAdded.archive')}</Text> : null}
        {tasks.includes('scan') ? <Text size="sm">{t('plans.scanAdded.scan')}</Text> : null}
        {tasks.includes('cleanup_scan') ? <Alert color="yellow">{t('plans.scanAdded.cleanup')}</Alert> : null}
      </Stack>
    </li>
  );
}
