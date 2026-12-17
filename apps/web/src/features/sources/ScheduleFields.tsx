import { Checkbox, Fieldset, Group, NativeSelect, NumberInput, SimpleGrid, Stack, Text, TextInput } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { MotionDisclosure } from '../../app/MotionDisclosure';
import { weekdayLabel, weekdays } from './ScheduleDescription';
import { changeScheduleKind, MAX_INTERVAL_MINUTES, scheduleKinds, type ScheduleDraft } from './scheduleForm';
import classes from './SourcesPanel.module.css';

export function ScheduleFields({ draft, onChange }: { draft: ScheduleDraft; onChange: (draft: ScheduleDraft) => void }) {
  const { t, i18n } = useTranslation();
  const locale = i18n.resolvedLanguage ?? i18n.language;
  const { kind, time, timezone, numericValue } = draft;
  const setNumber = (value: number | string) => onChange({ ...draft, numericValue: value });
  const numberFormat = new Intl.NumberFormat(locale);

  return (
    <Stack gap="sm">
      <SimpleGrid cols={{ base: 1, xs: 2 }} spacing="sm">
        <NativeSelect label={t('schedules.frequency')} value={kind}
          data={scheduleKinds.map((value) => ({ value, label: t(`schedules.kinds.${value}`) }))}
          onChange={(event) => {
            const value = scheduleKinds.find((entry) => entry === event.currentTarget.value);
            if (value) onChange(changeScheduleKind(draft, value));
          }} />
        <TextInput label={t('schedules.timezone')} description={t('schedules.timezoneHint')} value={timezone}
          onChange={(event) => onChange({ ...draft, timezone: event.currentTarget.value })} spellCheck={false} />
      </SimpleGrid>
      <MotionDisclosure open={kind !== 'cron'}>
        <SimpleGrid cols={{ base: 1, xs: 2 }} spacing="sm">
          <div className={classes.scheduleTimeField}>
            <MotionDisclosure open={kind === 'interval'}>
              <NumberInput label={t('schedules.minutes')} value={numericValue} onChange={setNumber} min={1} max={MAX_INTERVAL_MINUTES}
                allowNegative={false} allowDecimal={false} clampBehavior="none" />
            </MotionDisclosure>
            <MotionDisclosure open={kind === 'hourly'}>
              <NumberInput label={t('schedules.minute')} value={numericValue} onChange={setNumber} min={0} max={59}
                allowNegative={false} allowDecimal={false} clampBehavior="none" />
            </MotionDisclosure>
            <MotionDisclosure open={kind === 'daily' || kind === 'weekly' || kind === 'monthly'}>
              <TextInput label={t('schedules.time')} type="time" value={time}
                onChange={(event) => onChange({ ...draft, time: event.currentTarget.value })} />
            </MotionDisclosure>
          </div>
          <MotionDisclosure open={kind === 'monthly'}>
            <NativeSelect label={t('schedules.monthDay')} value={String(numericValue)} onChange={(event) => setNumber(Number(event.currentTarget.value))}
              data={[
                ...Array.from({ length: 31 }, (_, index) => ({ value: String(index + 1), label: numberFormat.format(index + 1) })),
                { value: '0', label: t('schedules.lastDay') },
              ]} />
          </MotionDisclosure>
        </SimpleGrid>
      </MotionDisclosure>
      <MotionDisclosure open={kind === 'weekly'}>
        <Fieldset legend={t('schedules.weekdays')} variant="unstyled" p={0}>
          <Group gap="xs">
            {weekdays.map((day) => (
              <Checkbox key={day} label={weekdayLabel(locale, day, 'short')} aria-label={weekdayLabel(locale, day)}
                checked={draft.weekdays.includes(day)} onChange={() => {
                  onChange({ ...draft, weekdays: weekdays.filter((entry) => entry === day ? !draft.weekdays.includes(entry) : draft.weekdays.includes(entry)) });
                }} />
            ))}
          </Group>
        </Fieldset>
      </MotionDisclosure>
      <MotionDisclosure open={kind === 'cron'}>
        <TextInput label={t('schedules.expression')} description={t('schedules.expressionHint')} value={draft.expression}
          onChange={(event) => onChange({ ...draft, expression: event.currentTarget.value })} spellCheck={false} />
      </MotionDisclosure>
    </Stack>
  );
}

export function NextRunTime({ nextAt, timezone }: { nextAt: number; timezone: string }) {
  const { t, i18n } = useTranslation();
  const locale = i18n.resolvedLanguage ?? i18n.language;
  const options = { dateStyle: 'medium', timeStyle: 'short' } as const;
  let zoneLabel = timezone;
  let clock: Intl.DateTimeFormat;
  try {
    clock = new Intl.DateTimeFormat(locale, { ...options, timeZone: timezone });
  } catch {
    clock = new Intl.DateTimeFormat(locale, { ...options, timeZone: 'UTC' });
    zoneLabel = 'UTC';
  }
  if (!Number.isFinite(new Date(nextAt).getTime())) return null;
  return <Text size="xs" c="var(--md-ink-muted)">{t('schedules.next', { time: clock.format(nextAt), timezone: zoneLabel })}</Text>;
}
