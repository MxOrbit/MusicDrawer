import { Alert, Button, Group, Loader, Stack, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { ConsoleJobKind, CreateJobRequest, Job } from '../../api/types';
import { AutomaticCleanupNotice, CleanupFields } from '../cleanup/CleanupFields';
import { cleanupOptions, newCleanupForm } from '../cleanup/options';
import { DuplicateFields } from '../duplicates/DuplicateFields';
import { FILES_JOB_DIRECTORY, ScopeSummary } from '../files/ScopeSummary';
import { errorLabel } from '../jobs/labels';
import { useCreateJob } from '../jobs/queries';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { MusicArchiveFields } from '../musicArchive/MusicArchiveFields';
import { archiveDecisionRisks } from '../musicArchive/options';
import { useMusicArchiveForm } from '../musicArchive/useMusicArchiveForm';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import { TaggingFields } from '../tagging/TaggingFields';
import { useTaggingOptions } from '../tagging/useTaggingOptions';
import type { ActionTarget } from './inspectorRequest';
import classes from './Inspector.module.css';

interface ActionPanelProps {
  action: ConsoleJobKind;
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
  const [cleanupForm, setCleanupForm] = useState(() => newCleanupForm(target.kind === 'folder' ? target.cleanupCategories : undefined));
  const tagging = useTaggingOptions(action === 'tag');
  const archiving = action === 'archive_music';
  const cleanup = action === 'cleanup_scan';
  const automaticCleanup = cleanup && cleanupForm.autoClean.length > 0;
  const sourceDirectory = target.kind === 'folder' ? directory : undefined;
  const archive = useMusicArchiveForm(archiving, sourceDirectory, directory);
  function chooseSource(nextDirectory: string) {
    if (archiving && directory !== nextDirectory && archive.form.includeTargetExtras) {
      archive.setForm({ ...archive.form, includeTargetExtras: false });
    }
    setDirectory(nextDirectory);
  }

  const noRule = !archive.form.albums.enabled && !archive.form.tracks.enabled;
  const invalidCleanup = cleanup && (target.kind !== 'folder' || cleanupForm.categories.length === 0);
  const emptySelection = target.kind === 'files' && target.scope.ids.length === 0;
  const createJob = useCreateJob(onCreated);
  const failureDetail = createJob.error instanceof ApiError ? errorLabel(t, createJob.error) : null;
  const selection: CreateJobRequest['selection'] =
    target.kind === 'files' ? { mode: 'files', ids: target.scope.ids }
    : target.kind === 'missing_tags' ? { mode: 'missing_tags', job_id: target.job.id }
    : undefined;

  function submit() {
    setAttempted(true);
    if (emptySelection || invalidCleanup || createJob.isPending) return;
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
      ...(cleanup ? { cleanup_scan: cleanupOptions(cleanupForm) } : {}),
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
          ) : <Text size="sm" c="dimmed">{t(automaticCleanup ? 'cleanup.scanAndCleanDescription' : `newJob.kindDescription.${action}`)}</Text>}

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
          {cleanup ? <CleanupFields value={cleanupForm} onChange={setCleanupForm} /> : null}
          {archiving && (archive.pending ? <Loader size="sm" role="status" /> : (
            <MusicArchiveFields value={archive.form} onChange={archive.setForm} showErrors={attempted} remember={archive.remember}
              sourceDirectory={sourceDirectory} scopeDirectory={directory} />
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
        {archiving && !archive.pending ? <AutomaticDecisionNotice {...archiveDecisionRisks(archive.form)} /> : null}
        {automaticCleanup ? <AutomaticCleanupNotice categories={cleanupForm.autoClean} /> : null}
        <Button variant="default" onClick={onCancel}>{t('controls.cancel')}</Button>
        <Button
          type={archiving ? 'button' : 'submit'}
          onClick={archiving ? submit : undefined}
          loading={createJob.isPending}
          disabled={
            emptySelection || invalidCleanup || (action === 'tag' && !tagging.isValid)
            || (archiving && (!archive.ready || noRule))
          }
        >
          {t(archiving ? 'musicArchive.submit' : automaticCleanup ? 'cleanup.scanAndClean' : `newJob.submit.${action}`)}
        </Button>
      </div>
      <DirectoryPicker opened={pickerOpened} initialPath={directory} onClose={picker.close} onSelect={chooseSource} />
    </form>
  );
}
