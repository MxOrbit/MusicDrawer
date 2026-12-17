import { Alert, Button, Group, Stack, Text } from '@mantine/core';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import { errorLabel } from '../jobs/labels';
import type { CleanupConfirmation } from './confirmation';
import { refreshCleanup } from './queries';
import classes from './Cleanup.module.css';
import { MotionModal as Modal } from '../../app/MotionModal';

export function CleanupConfirmDialog({ jobId, selection, onAccept, onClose }: {
  jobId: string;
  selection: CleanupConfirmation;
  onAccept: () => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const submitted = useRef(false);
  const mutation = useMutation({
    mutationFn: () => api.startCleanupOperation(jobId, selection.request),
    retry: false,
    onSuccess: onAccept,
    onSettled: (_data, error) => {
      if (error) submitted.current = false;
      refreshCleanup(queryClient, jobId);
    },
  });
  const failure = mutation.error instanceof ApiError ? errorLabel(t, mutation.error) : t('cleanup.submitFailed');
  const count = selection.request.items.length;

  function close() {
    if (!submitted.current) onClose();
  }

  return (
    <Modal opened onClose={close} title={t('cleanup.confirmTitle')} centered
      closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: mutation.isPending }}
      closeOnClickOutside={!mutation.isPending} closeOnEscape={!mutation.isPending}>
      <Stack gap="sm">
        <Text size="sm" fw={600}>{t('cleanup.confirmCount', { number: count })}</Text>
        {selection.paths.length > 0 ? (
          <ul className={classes.confirmPaths} aria-label={t('cleanup.confirmCount', { number: count })} tabIndex={0}>
            {selection.paths.map((path, index) => <li key={index}><bdi>{path || t('directoryPicker.root')}</bdi></li>)}
          </ul>
        ) : null}
        {selection.unknownPaths > 0 && selection.paths.length > 0 ? (
          <Text size="xs">{t('cleanup.confirmAdditional', { number: selection.unknownPaths })}</Text>
        ) : null}
        <Alert color="yellow" role="note">
          <Stack gap={4}>
            <Text size="sm" fw={600}>{t('cleanup.irreversible')}</Text>
            {selection.removesEntries ? <Text size="sm">{t('cleanup.removesEntries')}</Text> : null}
            {selection.includesContents ? <Text size="sm">{t('cleanup.removesDirectory')}</Text> : null}
            {selection.removesLink ? <Text size="sm">{t('cleanup.removesLink')}</Text> : null}
            {selection.editsEmbeddedLyrics ? <Text size="sm">{t('cleanup.editsEmbeddedLyrics')}</Text> : null}
          </Stack>
        </Alert>
        {mutation.isError ? <Alert color="red" role="alert">{failure}</Alert> : null}
        <Group justify="flex-end" gap="xs">
          <Button variant="default" onClick={close} disabled={mutation.isPending} data-autofocus>{t('controls.cancel')}</Button>
          <Button color="red.9" loading={mutation.isPending} onClick={() => {
            if (submitted.current || count === 0) return;
            submitted.current = true;
            mutation.mutate();
          }}>{t('cleanup.confirmSubmit')}</Button>
        </Group>
      </Stack>
    </Modal>
  );
}
