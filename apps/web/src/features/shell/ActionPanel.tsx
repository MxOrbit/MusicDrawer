import { Alert, Button, Group, Loader, Stack, Text, TextInput } from '@mantine/core';
import { useDisclosure, useLocalStorage } from '@mantine/hooks';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { CreateJobRequest, Job, JobKind } from '../../api/types';
import { ArchiveAlbumsFields } from '../albumArchive/ArchiveAlbumsFields';
import { isArchiveAlbumsFormValid, toArchiveAlbumsOptions } from '../albumArchive/options';
import { useArchiveAlbumsForm } from '../albumArchive/useArchiveAlbumsForm';
import { GroupAlbumsFields } from '../albums/GroupAlbumsFields';
import { toGroupAlbumsOptions } from '../albums/options';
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
  if (target.kind === 'mixed_albums') {
    return <MixedAlbumsAction jobId={target.jobId} onCancel={onCancel} onCreated={onCreated} />;
  }
  return <ActionForm action={action} target={target} onCancel={onCancel} onCreated={onCreated} />;
}

function MixedAlbumsAction({ jobId, onCancel, onCreated }: Pick<ActionPanelProps, 'onCancel' | 'onCreated'> & { jobId: string }) {
  const { t } = useTranslation();
  const api = useApi();
  const selection = useQuery({
    queryKey: ['mixed-album-selection', jobId],
    queryFn: async ({ signal }) => (await api.selectJobFiles(jobId, {
      q: '', conditions: [], reason: 'album_mixed_releases', outcomes: ['skipped'],
    }, undefined, signal)).ids,
    gcTime: 0,
    staleTime: Infinity,
    retry: false,
  });

  if (selection.data !== undefined && selection.data.length > 0) {
    return (
      <ActionForm
        action="group_albums"
        target={{ kind: 'files', scope: { ids: selection.data, hidden: 0, unavailable: 0 } }}
        onCancel={onCancel}
        onCreated={onCreated}
      />
    );
  }

  return (
    <div className={classes.content}>
      <div className={classes.body}>
        {selection.isPending ? (
          <Group gap="xs" role="status"><Loader size="xs" />{t('selection.loadingMatching')}</Group>
        ) : selection.isError ? (
          <Alert color="red" role="alert">
            <Group justify="space-between">
              <Text size="sm">{t('selection.failed')}</Text>
              <Button variant="default" size="compact-sm" onClick={() => void selection.refetch()}>{t('files.retry')}</Button>
            </Group>
          </Alert>
        ) : <Text size="sm" role="status">{t('albumPlanning.noAvailableTracks')}</Text>}
      </div>
      <div className={classes.footer}>
        <Button variant="default" onClick={onCancel}>{t('inspector.close')}</Button>
      </div>
    </div>
  );
}

function ActionForm({ action, target, onCancel, onCreated }: Omit<ActionPanelProps, 'target'> & { target: Exclude<ActionTarget, { kind: 'mixed_albums' }> }) {
  const { t } = useTranslation();
  const [pickerOpened, picker] = useDisclosure(false);
  const [directory, setDirectory] = useState(target.kind === 'folder' ? target.directory : target.kind === 'missing_tags' ? target.job.directory : FILES_JOB_DIRECTORY);
  const [attempted, setAttempted] = useState(false);
  const [includeWeak, setIncludeWeak] = useState(false);
  const [updateCue, setUpdateCue] = useState<boolean>();
  const [templates, setTemplates] = useLocalStorage({
    key: TEMPLATE_STORAGE_KEY,
    defaultValue: DEFAULT_RENAME_OPTIONS,
    serialize: JSON.stringify,
    deserialize: parseStoredOptions,
    getInitialValueInEffect: false,
  });
  const tagging = useTaggingOptions(action === 'tag');
  const archive = useArchiveForm(action === 'archive_tracks');
  const archiveAlbums = useArchiveAlbumsForm(action === 'archive_albums');
  const [groupAlbumsForm, setGroupAlbumsForm, resetGroupDraft] = useGroupAlbumsForm();
  const templateErrors = getTemplateErrors(templates);
  const templatesValid = templateErrors.album_template === null && templateErrors.loose_template === null;

  const createJob = useCreateJob((job) => {
    resetGroupDraft();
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
    if (action === 'archive_tracks' && (archive.awaitingPreferences || !isArchiveFormValid(archive.form))) return;
    if (action === 'archive_albums' && (archiveAlbums.awaitingPreferences || !isArchiveAlbumsFormValid(archiveAlbums.form, archiveAlbums.available))) return;
    createJob.mutate({
      kind: action,
      directory,
      selection,
      options: action === 'rename' ? { ...templates, ...(updateCue === undefined ? {} : { update_cue: updateCue }) } : undefined,
      tagging: action === 'tag' ? tagging.value : undefined,
      ...(action === 'tag' && tagging.rememberRequest !== undefined ? { remember_sources: tagging.rememberRequest } : {}),
      duplicates: action === 'find_duplicates' ? { include_weak: includeWeak } : undefined,
      archive:
        action === 'archive_tracks' ? toArchiveOptions(archive.form) : undefined,
      ...(action === 'archive_tracks' ? archive.rememberRequest : {}),
      archive_albums:
        action === 'archive_albums' ? toArchiveAlbumsOptions(archiveAlbums.form, archiveAlbums.available) : undefined,
      ...(action === 'archive_albums' ? archiveAlbums.rememberRequest : {}),
      group_albums:
        action === 'group_albums' ? toGroupAlbumsOptions(groupAlbumsForm) : undefined,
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
              <TemplateFields
                value={{ ...templates, update_cue: updateCue }}
                onChange={({ update_cue, ...next }) => {
                  setTemplates(next);
                  setUpdateCue(update_cue);
                }}
                showErrors={attempted}
              />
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
          {action === 'archive_tracks' ? (
            <ArchiveFields value={archive.form} onChange={archive.setForm} showErrors={attempted} remember={archive.remember} />
          ) : null}
          {action === 'archive_albums' ? (
            <ArchiveAlbumsFields
              value={archiveAlbums.form}
              onChange={archiveAlbums.setForm}
              showErrors={attempted}
              remember={archiveAlbums.remember}
              rememberSources={archiveAlbums.sources}
            />
          ) : null}
          {action === 'group_albums' ? <GroupAlbumsFields value={groupAlbumsForm} onChange={setGroupAlbumsForm} /> : null}

          {createJob.isError ? (
            <Alert color="red" role="alert">
              {failureDetail === null ? t('newJob.failed') : t('newJob.failedWithDetail', { detail: failureDetail })}
            </Alert>
          ) : null}
        </Stack>
      </div>
      <div className={classes.footer}>
        <Button variant="default" onClick={onCancel}>{t('controls.cancel')}</Button>
        <Button
          type="submit"
          loading={createJob.isPending}
          disabled={
            (action === 'tag' && !tagging.isValid)
            || (action === 'archive_tracks' && archive.awaitingPreferences)
            || (action === 'archive_albums' && archiveAlbums.awaitingPreferences)
          }
        >
          {t(`newJob.submit.${action}`)}
        </Button>
      </div>
      <DirectoryPicker opened={pickerOpened} initialPath={directory} onClose={picker.close} onSelect={setDirectory} />
    </form>
  );
}
