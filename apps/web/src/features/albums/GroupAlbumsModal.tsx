import { Alert, Button, Group, Modal, Stack, Text } from '@mantine/core';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { useCreateJob } from '../jobs/queries';
import { scopeDirectoryFor } from '../library/paths';
import { GroupAlbumsFields } from './GroupAlbumsFields';
import { isGroupAlbumsFormValid, toGroupAlbumsOptions } from './options';
import { useGroupAlbumsForm } from './useGroupAlbumsForm';

export interface GroupAlbumsTarget {
  paths: string[];
  unlocatedCount: number;
}

interface GroupAlbumsModalProps {
  source: Job;
  target: GroupAlbumsTarget | null;
  onClose: () => void;
  onCreated: (job: Job) => void;
}

export function GroupAlbumsModal({ source, target, onClose, onCreated }: GroupAlbumsModalProps) {
  const { t } = useTranslation();
  const [form, setForm, forgetAdditionalDirectory] = useGroupAlbumsForm();
  const [attempted, setAttempted] = useState(false);
  const createJob = useCreateJob((job) => {
    setAttempted(false);
    forgetAdditionalDirectory();
    onClose();
    onCreated(job);
  });

  const directory = target === null ? source.directory : scopeDirectoryFor(source.directory, target.paths);
  const folder = directory === '' ? t('directoryPicker.root') : `/${directory}`;
  const failureDetail = createJob.error instanceof ApiError ? errorLabel(t, createJob.error) : null;

  function close() {
    createJob.reset();
    setAttempted(false);
    forgetAdditionalDirectory();
    onClose();
  }

  function submit() {
    setAttempted(true);
    if (target === null || form.destination === null || !isGroupAlbumsFormValid(form)) {
      return;
    }
    createJob.mutate({
      kind: 'group_albums',
      directory,
      group_albums: toGroupAlbumsOptions({ ...form, destination: form.destination }),
      selection: { mode: 'paths', paths: target.paths },
    });
  }

  return (
    <Modal
      opened={target !== null}
      onClose={close}
      title={t('groupAlbums.modalTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      size="lg"
      centered
    >
      {target === null ? null : (
        <Stack gap="md">
          <Stack gap={4}>
            <Text size="sm">{t('groupAlbums.scopeSelected', { count: target.paths.length, folder })}</Text>
            {target.unlocatedCount > 0 ? (
              <Text size="xs" c="dimmed">
                {t('groupAlbums.unlocated', { count: target.unlocatedCount })}
              </Text>
            ) : null}
          </Stack>

          <GroupAlbumsFields
            value={form}
            onChange={setForm}
            showErrors={attempted}
          />

          {createJob.isError ? (
            <Alert color="red" role="alert">
              {failureDetail === null ? t('newJob.failed') : t('newJob.failedWithDetail', { detail: failureDetail })}
            </Alert>
          ) : null}

          <Group justify="flex-end" gap="xs">
            <Button variant="default" onClick={close}>
              {t('groupAlbums.cancel')}
            </Button>
            <Button loading={createJob.isPending} onClick={submit}>
              {t('groupAlbums.submit')}
            </Button>
          </Group>
        </Stack>
      )}
    </Modal>
  );
}
