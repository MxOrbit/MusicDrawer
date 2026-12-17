import { Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { CleanupResult } from '../../api/cleanup';
import { useFormatters } from '../../i18n/format';
import classes from './Cleanup.module.css';

export function CleanupItemResult({ result, path, libraryDeletion = false }: { result: CleanupResult; path: string; libraryDeletion?: boolean }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const reason = result.reason === 'dependency_blocked' ? 'outcome.blocked'
    : libraryDeletion && result.reason === 'changed' ? 'libraryDeletion.itemChanged'
      : result.reason && `cleanup.resultReason.${result.reason}`;
  return (
    <div className={classes.itemResult}>
      <div className={classes.metadata}>
        <Text size="xs" fw={600}>{t(libraryDeletion && result.outcome === 'cleaned' ? 'libraryDeletion.deleted' : `cleanup.outcome.${result.outcome}`)}</Text>
        <Text size="xs">
          {libraryDeletion ? null : `${t(result.trigger === 'automatic' ? 'cleanup.automaticStage' : 'cleanup.manualOperation')} · `}{format.dateTime(result.at)}
        </Text>
        {result.freed_bytes == null ? null : <Text size="xs">{t('cleanup.freed', { size: format.fileSize(result.freed_bytes) })}</Text>}
      </div>
      {reason ? <Text size="xs">{t(reason)}</Text> : null}
      {result.detail && result.detail !== path ? <Text size="xs" c="dimmed"><bdi>{result.detail}</bdi></Text> : null}
    </div>
  );
}
