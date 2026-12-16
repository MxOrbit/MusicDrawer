import { Alert, Button, Stack, Text } from '@mantine/core';
import type { UseMutationResult } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { TaskRule } from '../../api/types';
import { ruleError } from './queries';

export type RuleReload = UseMutationResult<TaskRule, Error, string>;

export function isStaleRuleError(error: unknown) {
  return error instanceof ApiError && (error.code === 'rule_changed' || error.code === 'rule_not_found');
}

export function RuleEditorError({ error, reload, original, replacesEdits }: {
  error: Error;
  reload: RuleReload;
  original?: TaskRule;
  replacesEdits?: boolean;
}) {
  const { t } = useTranslation();
  const conflict = original !== undefined && error instanceof ApiError && error.code === 'rule_changed';

  return (
    <Alert color={conflict ? 'yellow' : 'red'} role="alert">
      <Stack gap="xs" align="flex-start">
        <Text size="sm">{ruleError(t, error)}</Text>
        {conflict ? (
          <>
            {replacesEdits ? <Text size="sm">{t('rules.reloadNotice')}</Text> : null}
            {reload.error ? <Text size="sm">{ruleError(t, reload.error)}</Text> : null}
            <Button variant="default" size="compact-sm" loading={reload.isPending} onClick={() => reload.mutate(original.id)}>
              {t('rules.reload')}
            </Button>
          </>
        ) : null}
      </Stack>
    </Alert>
  );
}
