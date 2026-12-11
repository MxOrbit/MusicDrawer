import { Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';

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

/** Jobs on explicit files run over the whole music root, because the files can sit in any folder. */
export const FILES_JOB_DIRECTORY = '';
