import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

export interface Formatters {
  number: (value: number) => string;
  percent: (ratio: number) => string;
  bytes: (value: number) => string;
  fileSize: (value: number) => string;
  duration: (millis: number) => string;
  remainingTime: (seconds: number) => string;
  dateTime: (millis: number) => string;
  relativeTime: (millis: number, nowMillis?: number) => string;
}

export function createFormatters(locale: string): Formatters {
  const numberFormat = new Intl.NumberFormat(locale);
  const percentFormat = new Intl.NumberFormat(locale, { style: 'percent' });
  const kilobyteFormat = new Intl.NumberFormat(locale, { style: 'unit', unit: 'kilobyte', maximumFractionDigits: 1 });
  const byteFormat = new Intl.NumberFormat(locale, { style: 'unit', unit: 'byte' });
  const megabyteFormat = new Intl.NumberFormat(locale, { style: 'unit', unit: 'megabyte', maximumFractionDigits: 1 });
  const gigabyteFormat = new Intl.NumberFormat(locale, { style: 'unit', unit: 'gigabyte', maximumFractionDigits: 2 });
  const clockFormat = new Intl.NumberFormat(locale, { minimumIntegerDigits: 2, useGrouping: false });
  const dateTimeFormat = new Intl.DateTimeFormat(locale, { dateStyle: 'medium', timeStyle: 'short' });
  const relativeFormat = new Intl.RelativeTimeFormat(locale, { numeric: 'auto' });
  const units = new Map<string, Intl.NumberFormat>();
  function quantity(value: number, unit: string) {
    let formatter = units.get(unit);
    if (!formatter) {
      formatter = new Intl.NumberFormat(locale, { style: 'unit', unit, unitDisplay: 'short' });
      units.set(unit, formatter);
    }
    return formatter.format(value);
  }

  return {
    number: (value) => numberFormat.format(value),
    percent: (ratio) => percentFormat.format(ratio),
    bytes: (value) => (value < 1024 ? byteFormat.format(value) : kilobyteFormat.format(value / 1024)),
    fileSize: (value) => {
      if (value < 1024) {
        return byteFormat.format(value);
      }
      if (value < 1024 ** 2) {
        return kilobyteFormat.format(value / 1024);
      }
      return value < 1024 ** 3 ? megabyteFormat.format(value / 1024 ** 2) : gigabyteFormat.format(value / 1024 ** 3);
    },
    duration: (millis) => {
      const totalSeconds = Math.round(millis / 1000);
      const hours = Math.floor(totalSeconds / 3600);
      const minutes = Math.floor((totalSeconds % 3600) / 60);
      const seconds = totalSeconds % 60;
      const minutesAndSeconds = `${clockFormat.format(minutes)}:${clockFormat.format(seconds)}`;
      return hours === 0 ? minutesAndSeconds : `${numberFormat.format(hours)}:${minutesAndSeconds}`;
    },
    remainingTime: (seconds) => {
      const rounded = Math.round(seconds);
      const days = Math.floor(rounded / 86400);
      const hours = Math.floor(rounded / 3600) % 24;
      const minutes = Math.floor(rounded / 60) % 60;
      const parts = [];
      if (days) parts.push(quantity(days, 'day'));
      if (hours) parts.push(quantity(hours, 'hour'));
      if (!days && minutes) parts.push(quantity(minutes, 'minute'));
      if (rounded < 3600 && rounded % 60) parts.push(quantity(rounded % 60, 'second'));
      return parts.join(' ');
    },
    dateTime: (millis) => dateTimeFormat.format(millis),
    relativeTime: (millis, nowMillis = Date.now()) => {
      const elapsed = nowMillis - millis;
      if (elapsed < MINUTE) {
        return relativeFormat.format(0, 'second');
      }
      if (elapsed < HOUR) {
        return relativeFormat.format(-Math.floor(elapsed / MINUTE), 'minute');
      }
      if (elapsed < DAY) {
        return relativeFormat.format(-Math.floor(elapsed / HOUR), 'hour');
      }
      return dateTimeFormat.format(millis);
    },
  };
}

export function useFormatters(): Formatters {
  const { i18n } = useTranslation();
  const locale = i18n.resolvedLanguage ?? i18n.language;
  return useMemo(() => createFormatters(locale), [locale]);
}
