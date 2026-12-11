import { Alert, Button, Group, Stack, Text, TextInput } from '@mantine/core';
import { useDisclosure, useLocalStorage } from '@mantine/hooks';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { CreateJobRequest, Job, JobKind } from '../../api/types';
import { ArchiveAlbumsFields } from '../albumArchive/ArchiveAlbumsFields';
import { isArchiveAlbumsFormValid, toArchiveAlbumsOptions } from '../albumArchive/options';
import { useArchiveAlbumsForm } from '../albumArchive/useArchiveAlbumsForm';
import { GroupAlbumsFields } from '../albums/GroupAlbumsFields';
import { isGroupAlbumsFormValid, toGroupAlbumsOptions } from '../albums/options';
import { useGroupAlbumsForm } from '../albums/useGroupAlbumsForm';
import { ArchiveFields } from '../archive/ArchiveFields';
import { isArchiveFormValid, toArchiveOptions } from '../archive/options';
import { useArchiveForm } from '../archive/useArchiveForm';
import { DuplicateFields } from '../duplicates/DuplicateFields';
import { FILES_JOB_DIRECTORY, ScopeSummary } from '../files/ScopeSummary';
import { errorLabel } from '../jobs/labels';
import { useCreateJob } from '../jobs/queries';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { getTemplateErrors, TemplateFields } from '../organization/TemplateFields';
import { DEFAULT_RENAME_OPTIONS, parseStoredOptions, TEMPLATE_STORAGE_KEY } from '../organization/templates';
import { TaggingFields } from '../tagging/TaggingFields';
import { useTaggingOptions } from '../tagging/useTaggingOptions';
import type { ActionTarget } from './inspectorRequest';
import classes from './Inspector.module.css';

interface ActionPanelProps {
  action: JobKind;
  target: ActionTarget;
  onCancel: () => void;
  onCreated: (job: Job) => void;
}

/** Starts a job on a folder or on files the user selected, with the options of that kind of job. */
export function ActionPanel({ action, target, onCancel, onCreated }: ActionPanelProps) {
  const { t } = useTranslation();
  const [pickerOpened, picker] = useDisclosure(false);
  const [directory, setDirectory] = useState(target.kind === 'folder' ? target.directory : target.kind === 'missing_tags' ? target.job.directory : FILES_JOB_DIRECTORY);
  const [attempted, setAttempted] = useState(false);
  const [includeWeak, setIncludeWeak] = useState(false);
  const [templates, setTemplates] = useLocalStorage({
    key: TEMPLATE_STORAGE_KEY,
    defaultValue: DEFAULT_RENAME_OPTIONS,
    serialize: JSON.stringify,
    deserialize: parseStoredOptions,
    getInitialValueInEffect: false,
  });
  const tagging = useTaggingOptions(action === 'tag');
  const [archiveForm, setArchiveForm] = useArchiveForm();
  const [archiveAlbumsForm, setArchiveAlbumsForm] = useArchiveAlbumsForm();
  const [groupAlbumsForm, setGroupAlbumsForm, forgetAdditionalDirectory] = useGroupAlbumsForm();
  const templateErrors = getTemplateErrors(templates);
  const templatesValid = templateErrors.album_template === null && templateErrors.loose_template === null;

  const createJob = useCreateJob((job) => {
    forgetAdditionalDirectory();
    onCreated(job);
  });
  const failureDetail = createJob.error instanceof ApiError ? errorLabel(t, createJob.error) : null;
  const selection: CreateJobRequest['selection'] =
    target.kind === 'files' ? { mode: 'files', ids: target.scope.ids }
    : target.kind === 'missing_tags' ? { mode: 'missing_tags', job_id: target.job.id }
    : undefined;

  function submit() {
    setAttempted(true);
    if (action === 'rename' && !templatesValid) return;
    if (action === 'tag' && !tagging.isValid) return;
    if (action === 'archive_tracks' && (archiveForm.destination === null || !isArchiveFormValid(archiveForm))) return;
    if (action === 'group_albums' && !isGroupAlbumsFormValid(groupAlbumsForm)) return;
    if (action === 'archive_albums' && !isArchiveAlbumsFormValid(archiveAlbumsForm)) return;
    createJob.mutate({
      kind: action,
      directory,
      selection,
      options: action === 'rename' ? templates : undefined,
      tagging: action === 'tag' ? tagging.value : undefined,
      ...(action === 'tag' && tagging.rememberRequest !== undefined ? { remember_sources: tagging.rememberRequest } : {}),
      duplicates: action === 'find_duplicates' ? { include_weak: includeWeak } : undefined,
      archive:
        action === 'archive_tracks' && archiveForm.destination !== null
          ? toArchiveOptions({ ...archiveForm, destination: archiveForm.destination })
          : undefined,
      archive_albums:
        action === 'archive_albums' && archiveAlbumsForm.destination !== null
          ? toArchiveAlbumsOptions({ ...archiveAlbumsForm, destination: archiveAlbumsForm.destination })
          : undefined,
      group_albums:
        action === 'group_albums' && groupAlbumsForm.destination !== null
          ? toGroupAlbumsOptions({ ...groupAlbumsForm, destination: groupAlbumsForm.destination })
          : undefined,
    });
  }

  return (
    <form
      className={classes.form}
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        submit();
      }}
    >
      <div className={classes.body}>
        <Stack gap="md">
          <Text size="sm" c="dimmed">{t(`newJob.kindDescription.${action}`)}</Text>

          {target.kind === 'files' ? <ScopeSummary scope={target.scope} /> : null}
          {target.kind === 'missing_tags' ? (
            <Text size="sm" fw={500}>
              {t('tagging.scopeMissing', {
                count: target.count,
                folder: target.job.directory === '' ? t('directoryPicker.root') : `/${target.job.directory}`,
              })}
            </Text>
          ) : null}
          {target.kind === 'folder' ? (
            <Group gap="xs" align="flex-end" wrap="nowrap">
              <TextInput
                flex={1}
                label={action === 'archive_tracks' || action === 'group_albums' || action === 'archive_albums' ? t('newJob.sourceDirectory') : t('newJob.directory')}
                value={directory === '' ? t('directoryPicker.root') : `/${directory}`}
                readOnly
                classNames={{ input: classes.pathInput }}
              />
              <Button variant="default" onClick={picker.open} aria-haspopup="dialog">{t('newJob.browse')}</Button>
            </Group>
          ) : null}

          {action === 'rename' ? (
            <Stack gap="xs">
              <TemplateFields value={templates} onChange={setTemplates} showErrors={attempted} />
              <Button variant="subtle" size="compact-sm" style={{ alignSelf: 'flex-start' }} onClick={() => setTemplates(DEFAULT_RENAME_OPTIONS)}>
                {t('templates.reset')}
              </Button>
            </Stack>
          ) : null}
          {action === 'tag' ? (
            <TaggingFields
              value={tagging.value}
              onChange={tagging.onChange}
              rememberSources={tagging.rememberSources}
              rememberPending={tagging.rememberPending}
              onRememberSourcesChange={tagging.onRememberSourcesChange}
            />
          ) : null}
          {action === 'find_duplicates' ? <DuplicateFields includeWeak={includeWeak} onChange={setIncludeWeak} /> : null}
          {action === 'archive_tracks' ? <ArchiveFields value={archiveForm} onChange={setArchiveForm} showErrors={attempted} /> : null}
          {action === 'archive_albums' ? <ArchiveAlbumsFields value={archiveAlbumsForm} onChange={setArchiveAlbumsForm} showErrors={attempted} /> : null}
          {action === 'group_albums' ? <GroupAlbumsFields value={groupAlbumsForm} onChange={setGroupAlbumsForm} showErrors={attempted} /> : null}

          {createJob.isError ? (
            <Alert color="red" role="alert">
              {failureDetail === null ? t('newJob.failed') : t('newJob.failedWithDetail', { detail: failureDetail })}
            </Alert>
          ) : null}
        </Stack>
      </div>
      <div className={classes.footer}>
        <Button variant="default" onClick={onCancel}>{t('controls.cancel')}</Button>
        <Button type="submit" loading={createJob.isPending} disabled={action === 'tag' && !tagging.isValid}>
          {t(`newJob.submit.${action}`)}
        </Button>
      </div>
      <DirectoryPicker opened={pickerOpened} initialPath={directory} onClose={picker.close} onSelect={setDirectory} />
    </form>
  );
}
