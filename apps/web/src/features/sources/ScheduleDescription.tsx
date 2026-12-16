import type { TFunction } from 'i18next';
import { useTranslation } from 'react-i18next';
import type { Schedule } from '../../api/types';

export const weekdays = [1, 2, 3, 4, 5, 6, 7] as const;

export function weekdayLabel(locale: string, day: number, weekday: 'short' | 'long' = 'long') {
  return new Intl.DateTimeFormat(locale, { weekday, timeZone: 'UTC' }).format(Date.UTC(2024, 0, day));
}

export function scheduleTime(locale: string, time: string) {
  const match = /^([01]\d|2[0-3]):([0-5]\d)$/.exec(time);
  if (!match) return time;
  return new Intl.DateTimeFormat(locale, { timeStyle: 'short', timeZone: 'UTC' })
    .format(Date.UTC(2024, 0, 1, Number(match[1]), Number(match[2])));
}

function recurrenceDescription(t: TFunction, locale: string, schedule: Schedule): string {
  switch (schedule.kind) {
    case 'interval':
      return t('schedules.summary.interval', { count: schedule.minutes });
    case 'hourly': {
      const minute = new Intl.NumberFormat(locale, { minimumIntegerDigits: 2 }).format(schedule.minute);
      return t('schedules.summary.hourly', { minute });
    }
    case 'daily':
      return t('schedules.summary.daily', { time: scheduleTime(locale, schedule.time) });
    case 'weekly': {
      const list = new Intl.ListFormat(locale, { style: 'short' });
      return t('schedules.summary.weekly', {
        weekdays: list.format(schedule.weekdays.map((day) => weekdayLabel(locale, day, 'short'))),
        time: scheduleTime(locale, schedule.time),
      });
    }
    case 'monthly':
      return t(schedule.day === 0 ? 'schedules.summary.lastDay' : 'schedules.summary.monthly', {
        day: schedule.day, time: scheduleTime(locale, schedule.time),
      });
    case 'cron':
      return t('schedules.summary.cron', { expression: schedule.expression });
  }
}

export function scheduleDescription(t: TFunction, locale: string, schedule: Schedule): string {
  return `${recurrenceDescription(t, locale, schedule)} (${schedule.timezone})`;
}

export function ScheduleDescription({ schedule }: { schedule?: Schedule | null }) {
  const { t, i18n } = useTranslation();
  if (!schedule) return null;
  return scheduleDescription(t, i18n.resolvedLanguage ?? i18n.language, schedule);
}
