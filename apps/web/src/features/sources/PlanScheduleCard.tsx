import { ActionIcon, Alert, Button, Group, Stack, Switch, Text } from '@mantine/core';
import { IconTrash } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { ScheduleTriggerDraft, StepDraft } from './form';
import { PlanTriggerOverrides } from './PlanTriggerOverrides';
import { sourceError, useSchedulePreview } from './queries';
import { NextRunTime, ScheduleFields } from './ScheduleFields';
import { toSchedule } from './scheduleForm';
import classes from './SourcesPanel.module.css';

interface Props {
  trigger: ScheduleTriggerDraft;
  position: number;
  steps: readonly StepDraft[];
  reason?: 'directory' | 'plan' | 'trigger';
  offerRun: boolean;
  running: boolean;
  error: Error | null;
  showErrors: boolean;
  onChange: (trigger: ScheduleTriggerDraft) => void;
  onRemove: () => void;
  onRun: () => void;
}

export function PlanScheduleCard({ trigger, position, steps, reason, offerRun, running, error, showErrors,
  onChange, onRemove, onRun }: Props) {
  const { t } = useTranslation();
  const schedule = toSchedule(trigger.schedule);
  const preview = useSchedulePreview(schedule);
  const invalidSchedule = preview.error instanceof ApiError && preview.error.code === 'invalid_schedule';

  return (
    <li className={classes.trigger}>
      <Stack gap="sm">
        <Group justify="space-between" align="flex-start">
          <div>
            <Text fw={600}>{t('plans.schedulePosition', { position })}</Text>
            {reason ? <Text c="var(--md-ink-muted)" size="xs">{t(`sources.status.${reason}`)}</Text> : null}
          </div>
          <ActionIcon variant="subtle" color="red" aria-label={t('plans.removeSchedule', { position })}
            onClick={onRemove}><IconTrash size={16} /></ActionIcon>
        </Group>
        <Switch label={t('plans.enableSchedule')} checked={trigger.enabled}
          onChange={(event) => onChange({ ...trigger, enabled: event.currentTarget.checked })} />
        <ScheduleFields draft={trigger.schedule} onChange={(draft) => onChange({ ...trigger, schedule: draft })} />
        <div aria-live="polite">
          {schedule && preview.data && !reason ? <NextRunTime nextAt={preview.data.next_at} timezone={schedule.timezone} /> : null}
          {schedule && preview.isFetching && !preview.data ? <Text size="xs">{t('schedules.previewing')}</Text> : null}
          {preview.error ? <Text size="sm" c="red">{sourceError(t, preview.error, 'schedules.previewFailed')}</Text> : null}
          {showErrors && !schedule ? <Text role="alert" size="sm" c="red">{t('schedules.invalid')}</Text> : null}
        </div>
        <PlanTriggerOverrides steps={steps} overrides={trigger.overrides}
          onChange={(overrides) => onChange({ ...trigger, overrides })} />
        {error ? <Alert color="red" role="alert">{sourceError(t, error, 'sources.runFailed')}</Alert> : null}
        {!reason && offerRun && !invalidSchedule ? (
          <Group><Button variant="light" size="compact-sm" disabled={running} loading={running} onClick={onRun}>{t('sources.runNow')}</Button></Group>
        ) : null}
      </Stack>
    </li>
  );
}
