import { Alert, Button, Group, SegmentedControl, Stack, Text, TextInput, Title } from '@mantine/core';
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

export function NewJobPanel({ onCreated }: { onCreated: (job: Job) => void }) {
  const { t } = useTranslation();
  const [pickerOpened, picker] = useDisclosure(false);
  const [kind, setKind] = useState<JobKind>('scan');
  const [directory, setDirectory] = useState('');
  const [attempted, setAttempted] = useState(false);
  const [includeWeak, setIncludeWeak] = useState(false);
  const [templates, setTemplates] = useLocalStorage({
    key: TEMPLATE_STORAGE_KEY,
    defaultValue: DEFAULT_RENAME_OPTIONS,
    serialize: JSON.stringify,
    deserialize: parseStoredOptions,
    getInitialValueInEffect: false,
  });
  const [taggingOptions, setTaggingOptions] = useTaggingOptions();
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
      tagging: kind === 'tag' ? taggingOptions : undefined,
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
            <Text size="sm" fw={500} id="job-kind-label">
              {t('newJob.kind')}
            </Text>
            <SegmentedControl
              fullWidth
              orientation="vertical"
              aria-labelledby="job-kind-label"
              value={kind}
              onChange={(value) => setKind(value as JobKind)}
              data={[
                { value: 'scan', label: t('jobKind.scan') },
                { value: 'find_duplicates', label: t('jobKind.find_duplicates') },
                { value: 'rename', label: t('jobKind.rename') },
                { value: 'tag', label: t('jobKind.tag') },
                { value: 'archive_tracks', label: t('jobKind.archive_tracks') },
                { value: 'group_albums', label: t('jobKind.group_albums') },
                { value: 'archive_albums', label: t('jobKind.archive_albums') },
              ]}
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

          {kind === 'tag' ? <TaggingFields value={taggingOptions} onChange={setTaggingOptions} /> : null}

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

          <Button type="submit" loading={createJob.isPending}>
            {t(`newJob.submit.${kind}`)}
          </Button>
        </Stack>
      </form>

      <DirectoryPicker opened={pickerOpened} initialPath={directory} onClose={picker.close} onSelect={setDirectory} />
    </section>
  );
}
