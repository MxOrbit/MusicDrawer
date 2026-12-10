import { Alert, Button, Group, Modal, Stack, Text } from '@mantine/core';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job } from '../../api/types';
import { errorLabel } from '../jobs/labels';
import { useCreateJob } from '../jobs/queries';
import { scopeDirectoryFor } from '../library/paths';
import { DuplicateFields } from './DuplicateFields';

export interface FindDuplicatesTarget {
  paths: string[];
  unlocatedCount: number;
}

interface FindDuplicatesModalProps {
  source: Job;
  target: FindDuplicatesTarget | null;
  onClose: () => void;
  onCreated: (job: Job) => void;
}

export function FindDuplicatesModal({ source, target, onClose, onCreated }: FindDuplicatesModalProps) {
  const { t } = useTranslation();
  const [includeWeak, setIncludeWeak] = useState(false);
  const createJob = useCreateJob((job) => {
    onClose();
    onCreated(job);
  });

  const directory = target === null ? source.directory : scopeDirectoryFor(source.directory, target.paths);
  const folder = directory === '' ? t('directoryPicker.root') : `/${directory}`;
  const failureDetail = createJob.error instanceof ApiError ? errorLabel(t, createJob.error) : null;

  function close() {
    createJob.reset();
    onClose();
  }

  return (
    <Modal
      opened={target !== null}
      onClose={close}
      title={t('duplicates.modalTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      centered
    >
      {target === null ? null : (
        <Stack gap="md">
          <Stack gap={4}>
            <Text size="sm">{t('duplicates.scopeSelected', { count: target.paths.length, folder })}</Text>
            {target.unlocatedCount > 0 ? (
              <Text size="xs" c="dimmed">
                {t('duplicates.unlocated', { count: target.unlocatedCount })}
              </Text>
            ) : null}
          </Stack>

          <DuplicateFields includeWeak={includeWeak} onChange={setIncludeWeak} />

          {createJob.isError ? (
            <Alert color="red" role="alert">
              {failureDetail === null ? t('newJob.failed') : t('newJob.failedWithDetail', { detail: failureDetail })}
            </Alert>
          ) : null}

          <Group justify="flex-end" gap="xs">
            <Button variant="default" onClick={close}>
              {t('duplicates.cancel')}
            </Button>
            <Button
              loading={createJob.isPending}
              onClick={() =>
                createJob.mutate({
                  kind: 'find_duplicates',
                  directory,
                  duplicates: { include_weak: includeWeak },
                  selection: { mode: 'paths', paths: target.paths },
                })
              }
            >
              {t('duplicates.submit')}
            </Button>
          </Group>
        </Stack>
      )}
    </Modal>
  );
}
