import { Alert, Button, Group, Modal, Stack, Text } from '@mantine/core';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { scopeDirectoryFor } from '../library/paths';
import { useCreateJob } from '../jobs/queries';
import { ArchiveFields } from './ArchiveFields';
import { isArchiveFormValid, toArchiveOptions } from './options';
import { useArchiveForm } from './useArchiveForm';

export interface ArchiveTarget {
  paths: string[];
  unlocatedCount: number;
}

interface ArchiveFilesModalProps {
  source: Job;
  target: ArchiveTarget | null;
  onClose: () => void;
  onCreated: (job: Job) => void;
}

export function ArchiveFilesModal({ source, target, onClose, onCreated }: ArchiveFilesModalProps) {
  const { t } = useTranslation();
  const [form, setForm] = useArchiveForm();
  const [attempted, setAttempted] = useState(false);
  const createJob = useCreateJob((job) => {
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
    if (target === null || form.destination === null || !isArchiveFormValid(form)) {
      return;
    }
    createJob.mutate({
      kind: 'archive_tracks',
      directory,
      archive: toArchiveOptions({ ...form, destination: form.destination }),
      selection: { mode: 'paths', paths: target.paths },
    });
  }

  return (
    <Modal
      opened={target !== null}
      onClose={close}
      title={t('archive.modalTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      size="lg"
      centered
    >
      {target === null ? null : (
        <Stack gap="md">
          <Stack gap={4}>
            <Text size="sm">{t('archive.scopeSelected', { count: target.paths.length, folder })}</Text>
            {target.unlocatedCount > 0 ? (
              <Text size="xs" c="dimmed">
                {t('archive.unlocated', { count: target.unlocatedCount })}
              </Text>
            ) : null}
          </Stack>

          <ArchiveFields value={form} onChange={setForm} showErrors={attempted} />

          {createJob.isError ? (
            <Alert color="red" role="alert">
              {failureDetail === null ? t('newJob.failed') : t('newJob.failedWithDetail', { detail: failureDetail })}
            </Alert>
          ) : null}

          <Group justify="flex-end" gap="xs">
            <Button variant="default" onClick={close}>
              {t('archive.cancel')}
            </Button>
            <Button loading={createJob.isPending} onClick={submit}>
              {t('archive.submit')}
            </Button>
          </Group>
        </Stack>
      )}
    </Modal>
  );
}
