import { Alert, Button, Loader, Stack, Text } from '@mantine/core';
import type { UseQueryResult } from '@tanstack/react-query';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import type { RuleReference } from '../../api/types';
import { useFolderLabel } from '../shell/labels';
import classes from './RulesPanel.module.css';

export function RuleReferences({ query }: { query: UseQueryResult<RuleReference[]> }) {
  const { t } = useTranslation();
  const folderLabel = useFolderLabel();
  const heading = useId();

  return (
    <Stack component="section" gap="xs" aria-labelledby={heading}>
      <Text id={heading} component="h3" size="sm" fw={600}>{t('rules.references')}</Text>
      {query.isPending ? <Loader size="xs" role="status" aria-labelledby={heading} /> : null}
      {query.isError ? (
        <Alert color="red" role="alert">
          <Stack gap="xs" align="flex-start">
            <Text size="sm">{t('rules.referencesLoadFailed')}</Text>
            <Button size="compact-sm" variant="default" loading={query.isFetching} onClick={() => void query.refetch()}>
              {t('sources.retry')}
            </Button>
          </Stack>
        </Alert>
      ) : null}
      {query.isSuccess && query.data.length === 0 ? <Text size="sm" c="var(--md-ink-muted)">{t('rules.noReferences')}</Text> : null}
      {query.data && query.data.length > 0 ? (
        <ul className={classes.references} role="list">
          {query.data.map(({ directory, plan_id, step_id }) => (
            <li key={JSON.stringify([directory, plan_id, step_id])}>
              <Text size="sm"><bdi>{folderLabel(directory)}</bdi></Text>
              <Text size="xs" c="var(--md-ink-muted)">{t('rules.referenceLocation', { plan: plan_id, step: step_id })}</Text>
            </li>
          ))}
        </ul>
      ) : null}
    </Stack>
  );
}
