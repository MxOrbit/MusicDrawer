import { Alert, Button, Group, Loader, Stack, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { CreateJobRequest, Job, JobKind } from '../../api/types';
import { DuplicateFields } from '../duplicates/DuplicateFields';
import { FILES_JOB_DIRECTORY, ScopeSummary } from '../files/ScopeSummary';
import { errorLabel } from '../jobs/labels';
import { useCreateJob } from '../jobs/queries';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { MusicArchiveFields } from '../musicArchive/MusicArchiveFields';
import { useMusicArchiveForm } from '../musicArchive/useMusicArchiveForm';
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
        action="archive_music"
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
  const tagging = useTaggingOptions(action === 'tag');
  const archiving = action === 'archive_music';
  const sourceDirectory = target.kind === 'folder' ? directory : undefined;
  const archive = useMusicArchiveForm(archiving, sourceDirectory);
  function chooseSource(nextDirectory: string) {
    if (archiving && directory !== nextDirectory && archive.form.includeTargetExtras) {
      archive.setForm({ ...archive.form, includeTargetExtras: false });
    }
    setDirectory(nextDirectory);
  }

  const noRule = !archive.form.albums.enabled && !archive.form.tracks.enabled;
  const emptySelection = target.kind === 'files' && target.scope.ids.length === 0;
  const createJob = useCreateJob(onCreated);
  const failureDetail = createJob.error instanceof ApiError ? errorLabel(t, createJob.error) : null;
  const selection: CreateJobRequest['selection'] =
    target.kind === 'files' ? { mode: 'files', ids: target.scope.ids }
    : target.kind === 'missing_tags' ? { mode: 'missing_tags', job_id: target.job.id }
    : undefined;

  function submit() {
    setAttempted(true);
    if (emptySelection || createJob.isPending) return;
    if (action === 'tag' && !tagging.isValid) return;
    if (archiving && (!archive.ready || !archive.valid)) return;
    createJob.mutate({
      kind: action,
      directory,
      selection,
      tagging: action === 'tag' ? tagging.value : undefined,
      ...(action === 'tag' && tagging.rememberRequest !== undefined ? { remember_sources: tagging.rememberRequest } : {}),
      duplicates: action === 'find_duplicates' ? { include_weak: includeWeak } : undefined,
      ...(archiving ? { ...archive.rememberRequest, archive_music: archive.options } : {}),
    });
  }

  return (
    <form
      className={classes.form}
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        if (!archiving) submit();
      }}
    >
      <div className={classes.body}>
        <Stack gap={archiving ? 'xs' : 'md'}>
          {archiving ? (
            <Text size="sm" fw={600}>{t(target.kind === 'folder' ? 'musicArchive.folderScope' : 'musicArchive.selectedScope')}</Text>
          ) : <Text size="sm" c="dimmed">{t(`newJob.kindDescription.${action}`)}</Text>}

          {target.kind === 'files' ? <ScopeSummary scope={target.scope} /> : null}
          {archiving && target.kind === 'files' ? <Text size="xs" c="dimmed">{t('musicArchive.selectedHint')}</Text> : null}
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
                label={archiving ? t('newJob.sourceDirectory') : t('newJob.directory')}
                value={directory === '' ? t('directoryPicker.root') : `/${directory}`}
                readOnly
                classNames={{ input: classes.pathInput }}
              />
              <Button variant="default" onClick={picker.open} aria-haspopup="dialog">{t('newJob.browse')}</Button>
            </Group>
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
          {archiving && (archive.pending ? <Loader size="sm" role="status" /> : (
            <MusicArchiveFields value={archive.form} onChange={archive.setForm} showErrors={attempted} remember={archive.remember}
              sourceDirectory={sourceDirectory} />
          ))}
          {archiving && attempted && !archive.valid && !noRule ? <Alert role="alert" color="red">{t('musicArchive.invalid')}</Alert> : null}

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
          type={archiving ? 'button' : 'submit'}
          onClick={archiving ? submit : undefined}
          loading={createJob.isPending}
          disabled={
            emptySelection || (action === 'tag' && !tagging.isValid)
            || (archiving && (!archive.ready || noRule))
          }
        >
          {t(archiving ? 'musicArchive.submit' : `newJob.submit.${action}`)}
        </Button>
      </div>
      <DirectoryPicker opened={pickerOpened} initialPath={directory} onClose={picker.close} onSelect={chooseSource} />
    </form>
  );
}
