import { Chip, NativeSelect, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { processedCount, type ItemStatus, type Job } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { changeOutcome, OUTCOME_ALL, reasonOutcome, SCAN_CHANGES } from '../files/model';
import { filterReasonsFor, reasonLabel } from './labels';
import { itemStatusLabelKey } from './StatusBadge';
import classes from '../pages/Page.module.css';

const STATUSES: readonly ItemStatus[] = ['updated', 'skipped', 'failed'];

function counts(job: Job): Record<ItemStatus, number> {
  return { updated: job.updated, unchanged: job.unchanged, skipped: job.skipped, failed: job.failed };
}

/** What a job's results are filtered by. The default hides results that need no attention. */
export function OutcomeFilter({ job, value, missingTags, onChange }: {
  job: Job;
  value: string;
  /** Files whose recorded reason is exactly "missing tags". Unknown until the job's reason counts are loaded. */
  missingTags: number | undefined;
  onChange: (value: string) => void;
}) {
  const { t } = useTranslation();
  const format = useFormatters();
  const byStatus = counts(job);
  const processed = processedCount(job);
  const needAttention = processed - job.unchanged;
  const visibleStatuses = STATUSES.filter((status) => byStatus[status] > 0 || value === status);
  const reasonValue = value.startsWith('reason:') || value.startsWith('change:') ? value : '';

  return (
    <div className={classes.chips} role="group" aria-label={t('fileList.thisRunGroup')}>
      <Chip.Group multiple={false} value={value} onChange={(next) => onChange(next as string)}>
        <Chip value="" variant="light" size="xs">{t('outcome.changes', { count: needAttention, formatted: format.number(needAttention) })}</Chip>
        {visibleStatuses.map((status) => (
          <Chip key={status} value={status} variant="light" size="xs">
            {t(`itemStatus.${itemStatusLabelKey(job.kind, status)}`)} {format.number(byStatus[status])}
          </Chip>
        ))}
        {(missingTags ?? 0) > 0 || value === 'missing_tags' ? (
          <Chip value="missing_tags" variant="light" size="xs">
            {missingTags === undefined ? t('outcome.missingDataNoCount') : t('outcome.missingData', { count: missingTags, formatted: format.number(missingTags) })}
          </Chip>
        ) : null}
        <Chip value={OUTCOME_ALL} variant="light" size="xs">{t('outcome.all', { count: processed, formatted: format.number(processed) })}</Chip>
      </Chip.Group>
      <Text size="xs" c="dimmed">{t('outcome.wholeJob')}</Text>
      <NativeSelect
        size="xs"
        w="12rem"
        aria-label={job.kind === 'scan' ? t('outcome.byChange') : t('outcome.byReason')}
        value={reasonValue}
        onChange={(event) => onChange(event.currentTarget.value)}
        data={[
          { value: '', label: job.kind === 'scan' ? t('outcome.byChange') : t('outcome.byReason') },
          ...(job.kind === 'scan'
            ? SCAN_CHANGES.map((change) => ({ value: changeOutcome(change), label: t(`observation.${change}`) }))
            : filterReasonsFor(job.kind).map((code) => ({ value: reasonOutcome(code), label: reasonLabel(t, code) }))),
        ]}
      />
    </div>
  );
}
