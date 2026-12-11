import { Button, Chip, NativeSelect, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { processedCount, type Job, type JobOutcome, type JobOutcomeCount } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { filterReasonsFor, reasonLabel } from './labels';
import { applicableOutcomes, orderedOutcomes, OUTCOME_COLORS, outcomeLabel, type OutcomeChoice } from './outcomes';
import classes from '../pages/Page.module.css';
import chipClasses from './OutcomeFilter.module.css';

const TOUCH_TARGET = 32;

export interface OutcomeFilterProps {
  job: Job;
  /** The result types the list shows. Empty shows none, `'all'` shows every type. */
  outcomes: Exclude<OutcomeChoice, null> | readonly JobOutcome[];
  /** Results per type for the whole job. Unknown until the server answers. */
  counts: readonly JobOutcomeCount[] | undefined;
  reason: string;
  onOutcomes: (outcomes: JobOutcome[]) => void;
  /** Shows every result type of the job, also types that appear later. The reason goes too, because it would still hide rows. */
  onShowAll: () => void;
  onReason: (reason: string) => void;
}

/** Which result types of a job the list shows. Every type is its own checkbox, so any mix can be chosen. */
export function OutcomeFilter({ job, outcomes, counts, reason, onOutcomes, onShowAll, onReason }: OutcomeFilterProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const perOutcome = new Map(counts?.map(({ outcome, count }) => [outcome, count]));
  const total = counts === undefined ? processedCount(job) : counts.reduce((sum, { count }) => sum + count, 0);
  const offered = applicableOutcomes(job.kind, counts);
  const checked = outcomes === 'all' ? offered : outcomes;
  const allOn = reason === '' && offered.every((outcome) => checked.includes(outcome));
  const reasons = job.kind === 'scan' ? [] : filterReasonsFor(job.kind);

  return (
    <div className={classes.chips} role="group" aria-label={t('fileList.thisRunGroup')}>
      <Chip.Group multiple value={[...checked]} onChange={(next) => onOutcomes(orderedOutcomes(next as JobOutcome[]))}>
        {offered.map((outcome) => (
          <Chip key={outcome} value={outcome} variant="light" color={OUTCOME_COLORS[outcome]} size="sm" classNames={{ label: chipClasses.label }} styles={{ label: { minHeight: TOUCH_TARGET } }}>
            {outcomeLabel(t, job.kind, outcome)} {format.number(perOutcome.get(outcome) ?? 0)}
          </Chip>
        ))}
      </Chip.Group>
      <Button
        size="compact-sm"
        variant="default"
        style={{ minHeight: TOUCH_TARGET }}
        aria-pressed={allOn}
        onClick={onShowAll}
      >
        {t('outcome.all', { count: total, formatted: format.number(total) })}
      </Button>
      {reasons.length > 0 ? (
        <NativeSelect
          size="xs"
          w="12rem"
          aria-label={t('outcome.byReason')}
          value={reason}
          onChange={(event) => onReason(event.currentTarget.value)}
          data={[
            { value: '', label: t('outcome.byReason') },
            ...reasons.map((code) => ({ value: code, label: reasonLabel(t, code) })),
          ]}
        />
      ) : null}
      <Text size="xs" c="dimmed">{t('outcome.wholeJob')}</Text>
    </div>
  );
}
