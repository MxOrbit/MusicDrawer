import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

export interface Formatters {
  number: (value: number) => string;
  bytes: (value: number) => string;
  dateTime: (millis: number) => string;
  relativeTime: (millis: number, nowMillis?: number) => string;
}

export function createFormatters(locale: string): Formatters {
  const numberFormat = new Intl.NumberFormat(locale);
  const kilobyteFormat = new Intl.NumberFormat(locale, { style: 'unit', unit: 'kilobyte', maximumFractionDigits: 1 });
  const byteFormat = new Intl.NumberFormat(locale, { style: 'unit', unit: 'byte' });
  const dateTimeFormat = new Intl.DateTimeFormat(locale, { dateStyle: 'medium', timeStyle: 'short' });
  const relativeFormat = new Intl.RelativeTimeFormat(locale, { numeric: 'auto' });

  return {
    number: (value) => numberFormat.format(value),
    bytes: (value) => (value < 1024 ? byteFormat.format(value) : kilobyteFormat.format(value / 1024)),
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
