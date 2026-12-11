import { Alert, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { EditField, RefinementPreview } from './types';
import classes from './ReviewSummary.module.css';

interface ReviewSummaryProps {
  preview: RefinementPreview;
  /** What happens to each field, as a sentence the user chose. Fields without one show only their reach. */
  actions?: Partial<Record<EditField, string>>;
  /** A line that explains the scope of this review. */
  scopeNote?: string;
}

/** The exact numbers the server counted for a reviewed change. */
export function ReviewSummary({ preview, actions = {}, scopeNote }: ReviewSummaryProps) {
  const { t } = useTranslation();
  const unavailable = preview.unavailable_file_ids.length;

  return (
    <div className={classes.summary}>
      {preview.target_count === 0 ? (
        <Alert color="yellow" variant="light" p="xs" role="status">
          {t('editorCommon.nothingToEdit')}
        </Alert>
      ) : (
        <Text fw={600} role="status">
          {t('editorCommon.willEdit', { count: preview.target_count })}
        </Text>
      )}
      {scopeNote === undefined ? null : (
        <Text size="xs" c="dimmed">
          {scopeNote}
        </Text>
      )}
      {unavailable === 0 ? null : (
        <Text size="xs" c="dimmed">
          {t('editorCommon.skippedUnavailable', { count: unavailable })}
        </Text>
      )}
      <ul className={classes.list} aria-label={t('editorCommon.reviewList')}>
        {preview.field_counts.map(({ field, count, replaced_count }) => (
          <li key={field} className={classes.item}>
            <span className={classes.name}>{t(`editorCommon.fields.${field}`)}</span>
            {actions[field] === undefined ? null : <span className={classes.action}>{actions[field]}</span>}
            <span className={classes.reach}>
              {replaced_count === 0
                ? t('editorCommon.reachFiles', { files: t('editorCommon.fileCount', { count }) })
                : t('editorCommon.reachExistingChanged', {
                    files: t('editorCommon.fileCount', { count }),
                    changed: t('editorCommon.fileCount', { count: replaced_count }),
                  })}
            </span>
          </li>
        ))}
      </ul>
    </div>
  );
}
