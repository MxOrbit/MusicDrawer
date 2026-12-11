import { Alert, Button } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { editorErrorKey } from './errors';

interface ErrorNoteProps {
  error: unknown;
  /** Offered when the situation can be fixed by trying again. */
  onRetry?: () => void;
  retryLabel?: string;
}

/** An inline error with an optional retry. A panel never closes on failure. */
export function ErrorNote({ error, onRetry, retryLabel }: ErrorNoteProps) {
  const { t } = useTranslation();
  return (
    <Alert color="red" variant="light" role="alert" p="xs">
      <div>{t(editorErrorKey(error))}</div>
      {onRetry === undefined ? null : (
        <Button mt={6} size="compact-xs" variant="default" onClick={onRetry}>
          {retryLabel ?? t('editorCommon.retry')}
        </Button>
      )}
    </Alert>
  );
}
