import type { Schedule } from '../../api/types';

export const scheduleKinds = ['interval', 'hourly', 'daily', 'weekly', 'monthly', 'cron'] as const satisfies readonly Schedule['kind'][];
export const MAX_INTERVAL_MINUTES = 4_294_967_295;

export interface ScheduleDraft {
  kind: Schedule['kind'];
  timezone: string;
  time: string;
  numericValue: number | string;
  weekdays: number[];
  expression: string;
  anchorMs: number;
}

const scheduleFields = {
  interval: ['numericValue', 'anchorMs'],
  hourly: ['numericValue'],
  daily: ['time'],
  weekly: ['time', 'weekdays'],
  monthly: ['time', 'numericValue'],
  cron: ['expression'],
} as const satisfies Record<Schedule['kind'], readonly (keyof ScheduleDraft)[]>;

export function scheduleDraftValues(draft: ScheduleDraft) {
  return [draft.kind, draft.timezone, ...scheduleFields[draft.kind].map((field) => draft[field])];
}

export function newSchedule(kind: Schedule['kind'], timezone = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC'): ScheduleDraft {
  return {
    kind, timezone, time: '03:00',
    numericValue: kind === 'interval' ? 60 : kind === 'monthly' ? 1 : 0,
    weekdays: [1], expression: '', anchorMs: Date.now(),
  };
}

export function changeScheduleKind(draft: ScheduleDraft, kind: Schedule['kind']): ScheduleDraft {
  return { ...newSchedule(kind, draft.timezone), time: draft.time };
}

export function scheduleDraft(schedule: Schedule): ScheduleDraft {
  const draft = { ...newSchedule(schedule.kind, schedule.timezone), anchorMs: 0 };
  switch (schedule.kind) {
    case 'interval': return { ...draft, numericValue: schedule.minutes, anchorMs: schedule.anchor_ms };
    case 'hourly': return { ...draft, numericValue: schedule.minute };
    case 'daily': return { ...draft, time: schedule.time };
    case 'weekly': return { ...draft, time: schedule.time, weekdays: [...schedule.weekdays] };
    case 'monthly': return { ...draft, time: schedule.time, numericValue: schedule.day };
    case 'cron': return { ...draft, expression: schedule.expression };
  }
}

export function integerValue(value: number | string, min: number, max: number) {
  if (typeof value === 'string' && !/^\d+$/.test(value)) return null;
  const number = Number(value);
  return Number.isSafeInteger(number) && number >= min && number <= max ? number : null;
}

export function toSchedule(draft: ScheduleDraft): Schedule | null {
  const { kind, numericValue, time, weekdays, anchorMs } = draft;
  const timezone = draft.timezone.trim();
  if (!timezone) return null;
  const validTime = /^([01]\d|2[0-3]):[0-5]\d$/.test(time);
  switch (kind) {
    case 'interval': {
      const minutes = integerValue(numericValue, 1, MAX_INTERVAL_MINUTES);
      return minutes === null ? null : { kind, timezone, minutes, anchor_ms: anchorMs };
    }
    case 'hourly': {
      const minute = integerValue(numericValue, 0, 59);
      return minute === null ? null : { kind, timezone, minute };
    }
    case 'daily':
      return validTime ? { kind, timezone, time } : null;
    case 'weekly':
      return validTime && weekdays.length > 0 ? { kind, timezone, time, weekdays } : null;
    case 'monthly': {
      const day = integerValue(numericValue, 0, 31);
      return validTime && day !== null ? { kind, timezone, time, day } : null;
    }
    case 'cron': {
      const fields = draft.expression.trim().split(/\s+/);
      return fields.length === 5 ? { kind, timezone, expression: fields.join(' ') } : null;
    }
  }
}
