import { Alert, Button, Group, Modal, Stack, Text } from '@mantine/core';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { useCreateJob } from '../jobs/queries';
import { scopeDirectoryFor } from '../library/paths';
import { ArchiveAlbumsFields } from './ArchiveAlbumsFields';
import { isArchiveAlbumsFormValid, toArchiveAlbumsOptions } from './options';
import { useArchiveAlbumsForm } from './useArchiveAlbumsForm';

export interface ArchiveAlbumsTarget {
  paths: string[];
  unlocatedCount: number;
}

interface ArchiveAlbumsModalProps {
  source: Job;
  target: ArchiveAlbumsTarget | null;
  onClose: () => void;
  onCreated: (job: Job) => void;
}

export function ArchiveAlbumsModal({ source, target, onClose, onCreated }: ArchiveAlbumsModalProps) {
  const { t } = useTranslation();
  const [form, setForm] = useArchiveAlbumsForm();
  const [attempted, setAttempted] = useState(false);
  const createJob = useCreateJob((job) => {
    setAttempted(false);
    onClose();
    onCreated(job);
  });

  const directory = target === null ? source.directory : scopeDirectoryFor(source.directory, target.paths);
  const folder = directory === '' ? t('directoryPicker.root') : `/${directory}`;
  const failureDetail = createJob.error instanceof ApiError ? errorLabel(t, createJob.error) : null;

  function close() {
    createJob.reset();
    setAttempted(false);
    onClose();
  }

  function submit() {
    setAttempted(true);
    if (target === null || form.destination === null || !isArchiveAlbumsFormValid(form)) {
      return;
    }
    createJob.mutate({
      kind: 'archive_albums',
      directory,
      archive_albums: toArchiveAlbumsOptions({ ...form, destination: form.destination }),
      selection: { mode: 'paths', paths: target.paths },
    });
  }

  return (
    <Modal
      opened={target !== null}
      onClose={close}
      title={t('archiveAlbums.modalTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      size="lg"
      centered
    >
      {target === null ? null : (
        <Stack gap="md">
          <Stack gap={4}>
            <Text size="sm">{t('archiveAlbums.scopeSelected', { count: target.paths.length, folder })}</Text>
            <Text size="xs" c="dimmed">
              {t('archiveAlbums.completeOnly')}
            </Text>
            {target.unlocatedCount > 0 ? (
              <Text size="xs" c="dimmed">
                {t('archiveAlbums.unlocated', { count: target.unlocatedCount })}
              </Text>
            ) : null}
          </Stack>

          <ArchiveAlbumsFields value={form} onChange={setForm} showErrors={attempted} />

          {createJob.isError ? (
            <Alert color="red" role="alert">
              {failureDetail === null ? t('newJob.failed') : t('newJob.failedWithDetail', { detail: failureDetail })}
            </Alert>
          ) : null}

          <Group justify="flex-end" gap="xs">
            <Button variant="default" onClick={close}>
              {t('archiveAlbums.cancel')}
            </Button>
            <Button loading={createJob.isPending} onClick={submit}>
              {t('archiveAlbums.submit')}
            </Button>
          </Group>
        </Stack>
      )}
    </Modal>
  );
}
