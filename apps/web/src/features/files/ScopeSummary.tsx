import { Button, Group, Stack, Text } from '@mantine/core';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useFormatters } from '../../i18n/format';
import classes from './FileBrowser.module.css';

/** The files an action will work on, frozen by ID when the user opens the action. */
export interface ActionScope {
  ids: string[];
  /** Selected files that the current filters hide. */
  hidden: number;
  /** Selected files that no longer exist. They are left out of the job. */
  unavailable: number;
}

/** Opens every action dialog, so the user sees what the job will cover before choosing options. */
export function ScopeSummary({ scope }: { scope: ActionScope }) {
  const { t } = useTranslation();
  return (
    <Stack gap={2}>
      <Text size="sm" fw={500}>
        {scope.hidden > 0
          ? t('actions.scopeWithHidden', { count: scope.ids.length, hidden: scope.hidden })
          : t('actions.scope', { count: scope.ids.length })}
      </Text>
      {scope.unavailable > 0 ? (
        <Text size="xs" c="dimmed">
          {t('actions.skippedUnavailable', { count: scope.unavailable })}
        </Text>
      ) : null}
    </Stack>
  );
}

const RETRY_SCOPE_PAGE_SIZE = 50;

/** The exact files validated for this form. Keep the review list small even when the scope is large. */
export function RetryScopeSummary({ files }: { files: readonly { id: string; path: string }[] }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const [offset, setOffset] = useState(0);
  const end = Math.min(offset + RETRY_SCOPE_PAGE_SIZE, files.length);
  return (
    <Stack gap={4}>
      <Text size="sm" fw={500}>{t('actions.scope', { count: files.length })}</Text>
      {files.length > 0 ? (
        <details className={classes.retryScope}>
          <summary>{t('actions.reviewRetryScope', { defaultValue: 'Review selected files' })}</summary>
          <ol start={offset + 1}>
            {files.slice(offset, end).map(({ id, path }) => <li key={id}><bdi translate="no">{path}</bdi></li>)}
          </ol>
          {files.length > RETRY_SCOPE_PAGE_SIZE ? (
            <Group gap="xs">
              <Button type="button" size="compact-sm" variant="default" aria-disabled={offset === 0} onClick={() => {
                if (offset > 0) setOffset(offset - RETRY_SCOPE_PAGE_SIZE);
              }}>
                {t('actions.retryScopePrevious', { defaultValue: 'Previous files' })}
              </Button>
              <Text size="xs" role="status">
                {t('actions.retryScopePage', { defaultValue: '{{start}}–{{end}} of {{total}}',
                  start: format.number(offset + 1), end: format.number(end), total: format.number(files.length) })}
              </Text>
              <Button type="button" size="compact-sm" variant="default" aria-disabled={end === files.length} onClick={() => {
                if (end < files.length) setOffset(end);
              }}>
                {t('actions.retryScopeNext', { defaultValue: 'Next files' })}
              </Button>
            </Group>
          ) : null}
        </details>
      ) : null}
    </Stack>
  );
}

/** Jobs on explicit files run over the whole music root, because the files can sit in any folder. */
export const FILES_JOB_DIRECTORY = '';
