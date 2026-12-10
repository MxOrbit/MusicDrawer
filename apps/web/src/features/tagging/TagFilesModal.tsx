import { Alert, Button, Group, Modal, Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job, TagSelection } from '../../api/types';
import { scopeDirectoryFor } from '../library/paths';
import { errorLabel } from '../jobs/labels';
import { useCreateJob } from '../jobs/queries';
import { TaggingFields } from './TaggingFields';
import { useTaggingOptions } from './useTaggingOptions';

export type TagTarget =
  | { mode: 'paths'; paths: string[]; unlocatedCount: number }
  | { mode: 'missing_tags'; count: number };

interface TagFilesModalProps {
  source: Job;
  target: TagTarget | null;
  onClose: () => void;
  onCreated: (job: Job) => void;
}

/** Explicit paths may have been moved out of the source folder, so the scope follows the files. Missing-tag selections keep the source job's folder. */
function scopeDirectory(target: TagTarget, source: Job): string {
  return target.mode === 'paths' ? scopeDirectoryFor(source.directory, target.paths) : source.directory;
}

function toSelection(target: TagTarget, sourceJobId: string): TagSelection {
  return target.mode === 'paths'
    ? { mode: 'paths', paths: target.paths }
    : { mode: 'missing_tags', job_id: sourceJobId };
}

export function TagFilesModal({ source, target, onClose, onCreated }: TagFilesModalProps) {
  const { t } = useTranslation();
  return (
    <Modal
      opened={target !== null}
      onClose={onClose}
      title={t('tagging.modalTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      centered
    >
      {target === null ? null : <TagFilesForm source={source} target={target} onClose={onClose} onCreated={onCreated} />}
    </Modal>
  );
}

type TagFilesFormProps = Omit<TagFilesModalProps, 'target'> & { target: TagTarget };

function TagFilesForm({ source, target, onClose, onCreated }: TagFilesFormProps) {
  const { t } = useTranslation();
  const tagging = useTaggingOptions();
  const createJob = useCreateJob((job) => {
    onClose();
    onCreated(job);
  });
  const directory = scopeDirectory(target, source);
  const folder = directory === '' ? t('directoryPicker.root') : `/${directory}`;
  const failureDetail = createJob.error instanceof ApiError ? errorLabel(t, createJob.error) : null;

  return (
    <Stack gap="md">
      <Stack gap={4}>
        <Text size="sm">
          {target.mode === 'paths'
            ? t('tagging.scopeSelected', { count: target.paths.length, folder })
            : t('tagging.scopeMissing', { count: target.count, folder })}
        </Text>
        {target.mode === 'paths' && target.unlocatedCount > 0 ? (
          <Text size="xs" c="dimmed">
            {t('tagging.unlocated', { count: target.unlocatedCount })}
          </Text>
        ) : null}
      </Stack>

      <TaggingFields {...tagging} />

      {createJob.isError ? (
        <Alert color="red" role="alert">
          {failureDetail === null ? t('newJob.failed') : t('newJob.failedWithDetail', { detail: failureDetail })}
        </Alert>
      ) : null}

      <Group justify="flex-end" gap="xs">
        <Button variant="default" onClick={onClose}>
          {t('tagging.cancel')}
        </Button>
        <Button
          disabled={!tagging.isValid}
          loading={createJob.isPending}
          onClick={() =>
            createJob.mutate({
              kind: 'tag',
              directory,
              tagging: tagging.value,
              selection: toSelection(target, source.id),
            })
          }
        >
          {t('tagging.submit')}
        </Button>
      </Group>
    </Stack>
  );
}
