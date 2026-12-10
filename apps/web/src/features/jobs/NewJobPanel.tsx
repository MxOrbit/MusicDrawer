import { Alert, Button, Group, NativeSelect, Stack, Text, TextInput, Title } from '@mantine/core';
import { useDisclosure, useLocalStorage } from '@mantine/hooks';
import { useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Job, JobKind } from '../../api/types';
import { GroupAlbumsFields } from '../albums/GroupAlbumsFields';
import { isGroupAlbumsFormValid, toGroupAlbumsOptions } from '../albums/options';
import { useGroupAlbumsForm } from '../albums/useGroupAlbumsForm';
import { ArchiveAlbumsFields } from '../albumArchive/ArchiveAlbumsFields';
import { isArchiveAlbumsFormValid, toArchiveAlbumsOptions } from '../albumArchive/options';
import { useArchiveAlbumsForm } from '../albumArchive/useArchiveAlbumsForm';
import { ArchiveFields } from '../archive/ArchiveFields';
import { isArchiveFormValid, toArchiveOptions } from '../archive/options';
import { useArchiveForm } from '../archive/useArchiveForm';
import { DuplicateFields } from '../duplicates/DuplicateFields';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { TaggingFields } from '../tagging/TaggingFields';
import { useTaggingOptions } from '../tagging/useTaggingOptions';
import { TemplateFields, getTemplateErrors } from '../organization/TemplateFields';
import { DEFAULT_RENAME_OPTIONS, parseStoredOptions } from '../organization/templates';
import { errorLabel } from './labels';
import { useCreateJob } from './queries';
import classes from './NewJobPanel.module.css';

const TEMPLATE_STORAGE_KEY = 'musicdrawer.rename-templates';

const JOB_KINDS: readonly JobKind[] = [
  'scan',
  'find_duplicates',
  'rename',
  'tag',
  'archive_tracks',
  'group_albums',
  'archive_albums',
];

interface NewJobPanelProps {
  onCreated: (job: Job) => void;
  directory: string;
  onDirectoryChange: (path: string) => void;
  onShowFiles?: () => void;
}

export function NewJobPanel({ onCreated, directory, onDirectoryChange, onShowFiles }: NewJobPanelProps) {
  const { t } = useTranslation();
  const [pickerOpened, picker] = useDisclosure(false);
  const [kind, setKind] = useState<JobKind>('scan');
  const [attempted, setAttempted] = useState(false);
  const [includeWeak, setIncludeWeak] = useState(false);
  const [templates, setTemplates] = useLocalStorage({
    key: TEMPLATE_STORAGE_KEY,
    defaultValue: DEFAULT_RENAME_OPTIONS,
    serialize: JSON.stringify,
    deserialize: parseStoredOptions,
    getInitialValueInEffect: false,
  });
  const tagging = useTaggingOptions();
  const [archiveForm, setArchiveForm] = useArchiveForm();
  const [archiveAlbumsForm, setArchiveAlbumsForm] = useArchiveAlbumsForm();
  const [groupAlbumsForm, setGroupAlbumsForm, forgetAdditionalDirectory] = useGroupAlbumsForm();
  const templateErrors = getTemplateErrors(templates);
  const templatesValid = templateErrors.album_template === null && templateErrors.loose_template === null;

  const createJob = useCreateJob((job) => {
    forgetAdditionalDirectory();
    onCreated(job);
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    setAttempted(true);
    if (kind === 'rename' && !templatesValid) {
      return;
    }
    if (kind === 'tag' && !tagging.isValid) {
      return;
    }
    if (kind === 'archive_tracks' && (archiveForm.destination === null || !isArchiveFormValid(archiveForm))) {
      return;
    }
    if (kind === 'group_albums' && !isGroupAlbumsFormValid(groupAlbumsForm)) {
      return;
    }
    if (kind === 'archive_albums' && !isArchiveAlbumsFormValid(archiveAlbumsForm)) {
      return;
    }
    createJob.mutate({
      kind,
      directory,
      options: kind === 'rename' ? templates : undefined,
      tagging: kind === 'tag' ? tagging.value : undefined,
      duplicates: kind === 'find_duplicates' ? { include_weak: includeWeak } : undefined,
      archive:
        kind === 'archive_tracks' && archiveForm.destination !== null
          ? toArchiveOptions({ ...archiveForm, destination: archiveForm.destination })
          : undefined,
      archive_albums:
        kind === 'archive_albums' && archiveAlbumsForm.destination !== null
          ? toArchiveAlbumsOptions({ ...archiveAlbumsForm, destination: archiveAlbumsForm.destination })
          : undefined,
      group_albums:
        kind === 'group_albums' && groupAlbumsForm.destination !== null
          ? toGroupAlbumsOptions({ ...groupAlbumsForm, destination: groupAlbumsForm.destination })
          : undefined,
    });
  }

  const failureDetail = createJob.error instanceof ApiError ? errorLabel(t, createJob.error) : null;

  return (
    <section aria-labelledby="new-job-heading" className={classes.panel}>
      <Title order={2} size="h4" id="new-job-heading" mb="md">
        {t('newJob.heading')}
      </Title>
      <form onSubmit={submit} noValidate>
        <Stack gap="md">
          <Stack gap={6}>
            <NativeSelect
              label={t('newJob.kind')}
              value={kind}
              onChange={({ currentTarget: { value } }) => setKind(value as JobKind)}
              data={JOB_KINDS.map((jobKind) => ({ value: jobKind, label: t(`jobKind.${jobKind}`) }))}
            />
            <Text size="xs" c="dimmed">
              {t(`newJob.kindDescription.${kind}`)}
            </Text>
          </Stack>

          <Group gap="xs" align="flex-end" wrap="nowrap">
            <TextInput
              flex={1}
              label={kind === 'archive_tracks' || kind === 'group_albums' || kind === 'archive_albums' ? t('newJob.sourceDirectory') : t('newJob.directory')}
              value={directory === '' ? t('directoryPicker.root') : `/${directory}`}
              readOnly
              classNames={{ input: classes.pathInput }}
            />
            <Button variant="default" onClick={picker.open} aria-haspopup="dialog">
              {t('newJob.browse')}
            </Button>
          </Group>

          {onShowFiles && <Button variant="subtle" size="compact-sm" style={{alignSelf:'flex-start'}} onClick={onShowFiles}>
            {t('refinement.showFiles')}
          </Button>}
          {kind === 'rename' ? (
            <Stack gap="xs">
              <TemplateFields value={templates} onChange={setTemplates} showErrors={attempted} />
              <Button
                variant="subtle"
                size="compact-sm"
                style={{ alignSelf: 'flex-start' }}
                onClick={() => setTemplates(DEFAULT_RENAME_OPTIONS)}
              >
                {t('templates.reset')}
              </Button>
            </Stack>
          ) : null}

          {kind === 'tag' ? <TaggingFields {...tagging} /> : null}

          {kind === 'find_duplicates' ? <DuplicateFields includeWeak={includeWeak} onChange={setIncludeWeak} /> : null}

          {kind === 'archive_tracks' ? (
            <ArchiveFields value={archiveForm} onChange={setArchiveForm} showErrors={attempted} />
          ) : null}

          {kind === 'archive_albums' ? (
            <ArchiveAlbumsFields value={archiveAlbumsForm} onChange={setArchiveAlbumsForm} showErrors={attempted} />
          ) : null}

          {kind === 'group_albums' ? (
            <GroupAlbumsFields
              value={groupAlbumsForm}
              onChange={setGroupAlbumsForm}
              showErrors={attempted}
            />
          ) : null}

          {createJob.isError ? (
            <Alert color="red" role="alert">
              {failureDetail === null ? t('newJob.failed') : t('newJob.failedWithDetail', { detail: failureDetail })}
            </Alert>
          ) : null}

          <Button type="submit" loading={createJob.isPending} disabled={kind === 'tag' && !tagging.isValid}>
            {t(`newJob.submit.${kind}`)}
          </Button>
        </Stack>
      </form>

      <DirectoryPicker opened={pickerOpened} initialPath={directory} onClose={picker.close} onSelect={path => {onDirectoryChange(path);onShowFiles?.();}} />
    </section>
  );
}
