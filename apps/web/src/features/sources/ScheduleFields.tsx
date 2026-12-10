import { Button, Group, Select, Stack, Text, TextInput } from '@mantine/core';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import { scheduleDuplicates, scheduleHasValidTime, type ScheduleForm } from './form';
import classes from './SourcesPanel.module.css';

interface ScheduleFieldsProps {
  schedules: ScheduleForm[];
  disabled: boolean;
  timezone: string;
  timezones: string[];
  onChange: (schedules: ScheduleForm[]) => void;
  showErrors: boolean;
}

export function ScheduleFields({ schedules, disabled, timezone, timezones, onChange, showErrors }: ScheduleFieldsProps) {
  const { t } = useTranslation();
  const labelId = useId();

  function update(id: number, changes: Partial<ScheduleForm>) {
    onChange(schedules.map((entry) => entry.id === id ? { ...entry, ...changes } : entry));
  }

  return (
    <Stack gap="xs" role="group" aria-labelledby={labelId}>
      <Text size="sm" fw={500} id={labelId}>{t('folderAutomation.schedule.heading')}</Text>
      {schedules.length === 0 ? <Text size="sm" c="dimmed">{t('sources.scheduleNone')}</Text> : null}
      {schedules.map((schedule) => (
        <div key={schedule.id} className={classes.scheduleRow}>
          <TextInput
            type="time"
            disabled={disabled}
            label={t('sources.form.time')}
            value={schedule.time}
            onChange={(event) => update(schedule.id, { time: event.currentTarget.value })}
            error={showErrors && (
              !scheduleHasValidTime(schedule) ? t('sources.form.timeInvalid') :
              scheduleDuplicates(schedule, schedules) ? t('folderAutomation.schedule.duplicate') : undefined
            )}
          />
          <Select
            label={t('sources.form.timezone')}
            searchable
            disabled={disabled}
            allowDeselect={false}
            data={timezones}
            value={schedule.timezone}
            onChange={(value) => value !== null && update(schedule.id, { timezone: value })}
            error={showErrors && schedule.timezone === '' ? t('sources.form.timezoneInvalid') : undefined}
          />
          <Button variant="subtle" color="red" disabled={disabled} onClick={() => onChange(schedules.filter(({ id }) => id !== schedule.id))}>
            {t('folderAutomation.schedule.remove')}
          </Button>
        </div>
      ))}
      <Group>
        <Button
          variant="default"
          disabled={disabled}
          size="compact-sm"
          onClick={() => onChange([...schedules, { id: Math.max(-1, ...schedules.map(({ id }) => id)) + 1, time: '', timezone }])}
        >
          {t('folderAutomation.schedule.add')}
        </Button>
      </Group>
    </Stack>
  );
}
