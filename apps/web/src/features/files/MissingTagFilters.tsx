import { IconX } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { MISSING_TAGS, type MissingTag, type MissingTagCounts } from '../../api/query';
import { useFormatters } from '../../i18n/format';
import classes from './MissingTagFilters.module.css';

interface MissingTagFiltersProps {
  counts?: MissingTagCounts;
  value?: MissingTag;
  onChange: (field?: MissingTag) => void;
}

/** Each count uses the same search, independent of the currently highlighted field. */
export function MissingTagFilters({ counts, value, onChange }: MissingTagFiltersProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  return (
    <div className={classes.filters} role="group" aria-label={t('filters.missing')}>
      <button type="button" className={classes.filter} aria-pressed={!value} onClick={() => onChange()}>
        {value || !counts
          ? t('outcome.all', { formatted: counts ? format.number(counts.total) : '…' })
          : t('fileList.matching', { count: counts.total })}
      </button>
      {MISSING_TAGS.map((tag) => {
        const active = value === tag;
        const label = t(`filters.without.${tag}`);
        const count = counts && format.number(counts[tag]);
        return (
          <button
            key={tag}
            type="button"
            className={classes.filter}
            aria-label={count ? `${label} ${count}` : label}
            aria-pressed={active}
            disabled={!active && counts?.[tag] === 0}
            onClick={() => onChange(active ? undefined : tag)}
          >
            {label}
            {count && <span className={classes.count}>{count}</span>}
            {active && <IconX size={13} aria-hidden />}
          </button>
        );
      })}
    </div>
  );
}
