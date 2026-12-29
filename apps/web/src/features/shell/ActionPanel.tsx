import { Alert, Button, Group, Stack, Switch, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useEffect, useId, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { Catalog } from '../../api/refinement';
import type { ConsoleJobKind, Job, JobPreferenceScope, ManualJobConfig, RuleConfig } from '../../api/types';
import { AutomaticCleanupNotice, CleanupFields } from '../cleanup/CleanupFields';
import { cleanupOptions, isCleanupValid, newCleanupForm, type CleanupForm } from '../cleanup/options';
import { DuplicateFields } from '../duplicates/DuplicateFields';
import { FILES_JOB_DIRECTORY, RetryScopeSummary, ScopeSummary } from '../files/ScopeSummary';
import { useJobConfiguration } from '../jobs/jobConfiguration';
import { errorLabel, selectedTagFieldLabel } from '../jobs/labels';
import { useCreateJob } from '../jobs/queries';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { MusicArchiveFields } from '../musicArchive/MusicArchiveFields';
import { ArchiveSummary } from '../musicArchive/ArchiveSummary';
import {
  archiveDecisionRisks, archiveExtrasUnavailable, chosenCatalogs, defaultMusicArchiveForm,
  isMusicArchiveFormValid, needsCatalogs, toMusicArchiveForm, toMusicArchiveOptions, type MusicArchiveForm,
} from '../musicArchive/options';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import { useCatalogs } from '../refinement/queries';
import { RuleCopy } from '../rules/RuleCopy';
import { isTaggingValid, normalizeTagging, type TaggingOptions } from '../tagging/options';
import { TaggingFields } from '../tagging/TaggingFields';
import type { ActionTarget } from './inspectorRequest';
import { useFolderLabel } from './labels';
import classes from './Inspector.module.css';

interface ActionPanelProps {
  action: ConsoleJobKind;
  target: ActionTarget;
  onCancel: () => void;
  onCreated: (job: Job) => void;
  onCompareFolder?: (directory: string) => void;
}

type JobForm =
  | { kind: 'scan' }
  | { kind: 'tag'; value: TaggingOptions }
  | { kind: 'archive_music'; value: MusicArchiveForm }
  | { kind: 'cleanup_scan'; value: CleanupForm }
  | { kind: 'find_duplicates'; includeWeak: boolean };

function openingScope(action: ConsoleJobKind, target: ActionTarget): { target: ActionTarget; scope: JobPreferenceScope } {
  switch (target.kind) {
    case 'folder':
      return { target: { ...target }, scope: { kind: action, directory: target.directory } };
    case 'files': {
      const files = { ...target.scope, ids: [...target.scope.ids] };
      return {
        target: { ...target, scope: files },
        scope: { kind: action, selection: { mode: 'files', ids: files.ids } },
      };
    }
    case 'retry_items': {
      const files = target.files.map((file) => ({ ...file }));
      return {
        target: { ...target, files },
        scope: { kind: action, selection: { mode: 'retry_items', job_id: target.jobId, ids: files.map(({ id }) => id) } },
      };
    }
    case 'missing_tags':
      return {
        target: { ...target, job: { ...target.job } },
        scope: { kind: action, selection: { mode: 'missing_tags', job_id: target.job.id } },
      };
  }
}

function newJobForm(action: ConsoleJobKind, config: ManualJobConfig | RuleConfig | null, folder: boolean, catalogs?: Catalog[]): JobForm {
  switch (action) {
    case 'scan':
      return { kind: action };
    case 'tag': {
      const value = normalizeTagging(config?.kind === action ? config.tagging : undefined, catalogs);
      return { kind: action, value: { ...value, catalogs: [...value.catalogs], fields: [...value.fields] } };
    }
    case 'archive_music': {
      const value = config?.kind === action ? toMusicArchiveForm(config.archive_music) : defaultMusicArchiveForm();
      return {
        kind: action,
        value: {
          ...value,
          ...(folder ? {} : { mode: 'scan', includeTargetExtras: false }),
          albums: { ...value.albums, catalogs: chosenCatalogs(value.albums, catalogs) },
        },
      };
    }
    case 'find_duplicates':
      return { kind: action, includeWeak: config?.kind === action && (config.duplicates.include_weak ?? false) };
    case 'cleanup_scan': {
      const value = newCleanupForm(config?.kind === action ? config.cleanup_scan : undefined);
      return { kind: action, value: { ...value, autoClean: [...value.autoClean] } };
    }
  }
}

/** Starts a job on a folder or on files the user selected, with the options of that kind of job. */
export function ActionPanel({ action: initialAction, target: initialTarget, onCancel, onCreated, onCompareFolder }: ActionPanelProps) {
  const { t } = useTranslation();
  const folderLabel = useFolderLabel();
  const submitLabel = useId();
  const submitScope = useId();
  const [{ action, target, scope }] = useState(() => ({ action: initialAction, ...openingScope(initialAction, initialTarget) }));
  const preferences = useJobConfiguration(scope);
  const catalogs = useCatalogs();
  const [pickerOpened, picker] = useDisclosure(false);
  // For selected files the server resolves the current paths from the selection.
  const [directory, setDirectory] = useState(scope.directory ?? FILES_JOB_DIRECTORY);
  const [attempted, setAttempted] = useState(false);
  const [initialForm, setInitialForm] = useState<JobForm>();
  const [draft, setDraft] = useState<JobForm>();
  const [dirty, setDirty] = useState(false);
  const [loadingRule, setLoadingRule] = useState(false);
  const [usingRule, setUsingRule] = useState(false);
  const archiving = action === 'archive_music';
  const fill = action === 'tag' && target.kind === 'files' ? target.fill : undefined;
  const createJob = useCreateJob((job) => {
    fill?.onStarted(job);
    onCreated(job);
  });
  useEffect(() => {
    const changed = [preferences.error, createJob.error].some(
      (error) => error instanceof ApiError && error.code === 'selection_changed',
    );
    if (fill && changed) {
      onCancel();
      fill.onChanged();
    }
  }, [fill, preferences.error, createJob.error, onCancel]);
  const folder = target.kind === 'folder';
  const sourceDirectory = folder ? directory : undefined;
  if (!initialForm && !preferences.pending && (!(archiving || action === 'tag') || !catalogs.isPending)) {
    setInitialForm(newJobForm(action, preferences.config, folder, catalogs.data));
  }

  const form = draft ?? initialForm;
  const archive = form?.kind === 'archive_music' ? form.value : undefined;
  const tagOptions = form?.kind === 'tag' ? form.value : undefined;
  const tagging: TaggingOptions | undefined = fill && tagOptions
    ? { ...tagOptions, fields: [fill.field], overwrite: false }
    : tagOptions;
  const fillLabel = fill && t('tagging.fillOnly', { field: selectedTagFieldLabel(t, fill.field) });
  const cleanup = form?.kind === 'cleanup_scan' ? form.value : undefined;
  const automaticCleanup = cleanup !== undefined && cleanup.autoClean.length > 0;
  const canScanOnly = automaticCleanup && folder && cleanup.categories.length > 0;
  const scanningOnly = automaticCleanup && createJob.isPending && !createJob.variables.cleanup_scan?.auto_clean?.length;
  const cleanupSettings = cleanup && cleanupOptions(cleanup);
  const archiveSettings = archive && toMusicArchiveOptions(archive, catalogs.data, sourceDirectory);
  const extrasUnavailable = archive !== undefined && archiveExtrasUnavailable(archive, sourceDirectory);
  const noRule = archive !== undefined && !archive.albums.enabled && !archive.tracks.enabled;
  const invalidCleanup = cleanup !== undefined && (!folder || !isCleanupValid(cleanup));
  const selectedCount = target.kind === 'files' ? target.scope.ids.length
    : target.kind === 'retry_items' ? target.files.length
    : target.kind === 'missing_tags' ? target.count : undefined;
  const allMatches = fill && target.kind === 'files' && !target.selection?.length;
  const scopeLabel = selectedCount === undefined
    ? folderLabel(directory)
    : t(allMatches ? 'fileList.matching' : 'selection.summary', { count: selectedCount });
  const singleDuplicate = action === 'find_duplicates' && selectedCount === 1;
  const parent = preferences.selectionDirectory;
  const config: RuleConfig | undefined = archiveSettings
    ? { kind: 'archive_music', archive_music: { albums: archiveSettings.albums, tracks: archiveSettings.tracks, update_cue: archiveSettings.update_cue } }
    : tagging ? { kind: 'tag', tagging }
    : cleanupSettings ? { kind: 'cleanup_scan', cleanup_scan: cleanupSettings } : undefined;
  const archiveReady = !archive || !needsCatalogs(archive) || catalogs.isSuccess;
  const archiveValid = !archive || isMusicArchiveFormValid(archive, catalogs.data, directory);
  const taggingValid = !tagging || (catalogs.isSuccess && isTaggingValid(tagging, catalogs.data));
  const blocked = !form || loadingRule || selectedCount === 0 || singleDuplicate || extrasUnavailable || noRule
    || !archiveReady || !taggingValid;
  const explicitStart = archiving || automaticCleanup || !!fill;
  const canRemember = target.kind !== 'retry_items';

  function editForm(next: JobForm) {
    setDraft(next);
    setDirty(true);
  }

  function loadRule(next?: RuleConfig) {
    setUsingRule(next !== undefined);
    const copy = next && newJobForm(action, next, folder, catalogs.data);
    setDraft(copy?.kind === 'archive_music' && archive
      ? { ...copy, value: { ...copy.value, mode: archive.mode, includeTargetExtras: false } }
      : copy);
    setDirty(false);
    setAttempted(false);
    createJob.reset();
  }
  const failureDetail = createJob.error instanceof ApiError
    ? target.kind === 'retry_items' && createJob.error.code === 'selection_changed'
      ? t('selection.retryChanged', { defaultValue: 'The retry scope changed. Review the selected files and try again.' })
      : errorLabel(t, createJob.error)
    : null;
  const readFailure = preferences.error instanceof ApiError
    ? errorLabel(t, preferences.error) : t('newJob.configurationLoadFailed');

  function submit(scanOnly = false) {
    setAttempted(true);
    if (blocked || !archiveValid || createJob.isPending) return;
    if (scanOnly ? !canScanOnly : invalidCleanup) return;
    createJob.mutate({
      kind: action,
      directory,
      selection: fill && scope.selection?.mode === 'files'
        ? { ...scope.selection, max_revision: fill.maxRevision }
        : scope.selection,
      ...(canRemember ? { remember_configuration: !fill && !scanOnly && preferences.remember } : {}),
      tagging,
      duplicates: form?.kind === 'find_duplicates' ? { include_weak: form.includeWeak } : undefined,
      archive_music: archiveSettings && (folder ? archiveSettings : { ...archiveSettings, mode: 'scan', include_target_extras: false }),
      cleanup_scan: scanOnly && cleanup ? { categories: cleanup.categories } : cleanupSettings,
    });
  }

  return (
    <form
      className={classes.form}
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        if (!explicitStart) submit();
      }}
    >
      <div className={classes.body}>
        <Stack gap={archiving ? 'xs' : 'md'}>
          {fill ? (
            <Stack gap={4}>
              <Text size="sm" fw={600} className={classes.configSource}>
                {folderLabel(fill.directory)} · {scopeLabel}
              </Text>
              <Text size="sm" c="dimmed">{t('tagging.fillOnlyHint')}</Text>
            </Stack>
          ) : archiving ? (
            <Text size="sm" fw={600}>{t(target.kind === 'folder' ? 'musicArchive.folderScope' : 'musicArchive.selectedScope')}</Text>
          ) : folder ? (
            <Text size="sm" c="dimmed">{t(automaticCleanup ? 'cleanup.scanAndCleanDescription' : `newJob.kindDescription.${action}`)}</Text>
          ) : !singleDuplicate && (
            <Text size="sm" c="dimmed">{t(action === 'find_duplicates' ? 'newJob.compareSelected' : 'newJob.tagSelected')}</Text>
          )}

          {target.kind === 'files' && !fill ? <ScopeSummary scope={target.scope} /> : null}
          {target.kind === 'retry_items' ? <RetryScopeSummary files={target.files} /> : null}
          {archiving && (target.kind === 'files' || target.kind === 'retry_items')
            ? <Text size="xs" c="dimmed">{t('musicArchive.selectedHint')}</Text> : null}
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
              <Button type="button" variant="default" onClick={picker.open} aria-haspopup="dialog">{t('newJob.browse')}</Button>
            </Group>
          ) : null}

          {!form && <Text size="xs" c="dimmed" role="status">{t('newJob.loadingConfiguration')}</Text>}
          {preferences.error && <Text size="xs" c="red" role="alert">{readFailure}</Text>}
          {singleDuplicate && (
            <Stack gap="xs">
              <Text size="sm" role="status">{t('newJob.needPair')}</Text>
              {parent != null && onCompareFolder && (
                <Button type="button" variant="light" classNames={{ root: classes.scopedAction, label: classes.actionLabel }}
                  onClick={() => onCompareFolder(parent)}>
                  {t('newJob.compareFolder', { folder: folderLabel(parent) })}
                </Button>
              )}
            </Stack>
          )}
          {!usingRule && !singleDuplicate && preferences.sourceDirectory != null && (
            <Text size="xs" c="dimmed" className={classes.configSource}>
              {t('newJob.loadedFrom', { folder: folderLabel(preferences.sourceDirectory) })}
            </Text>
          )}
          {config && !fill && <RuleCopy config={config} valid={archiveReady && archiveValid && taggingValid && !invalidCleanup} dirty={dirty} disabled={createJob.isPending}
            onLoad={loadRule} onLoading={setLoadingRule} />}
          <Stack gap="xs" inert={loadingRule || createJob.isPending}>
            {tagging && <TaggingFields value={tagging} onChange={(value) => editForm({ kind: 'tag', value })} lookupOnly={!!fill} />}
            {form?.kind === 'find_duplicates' && !singleDuplicate && (
              <DuplicateFields includeWeak={form.includeWeak} onChange={(includeWeak) => editForm({ kind: form.kind, includeWeak })} />
            )}
            {cleanup && <CleanupFields value={cleanup} onChange={(value) => editForm({ kind: 'cleanup_scan', value })} />}
            {archive && (
              <MusicArchiveFields value={archive} onChange={(value) => editForm({ kind: 'archive_music', value })} showErrors={attempted}
                sourceDirectory={sourceDirectory} scopeDirectory={directory} />
            )}
            {attempted && !archiveValid && !noRule ? <Alert role="alert" color="red">{t('musicArchive.invalid')}</Alert> : null}
            {archive && <ArchiveSummary value={archive} />}
          </Stack>

          {createJob.isError ? (
            <Alert color="red" role="alert">
              {failureDetail === null ? t('newJob.failed') : t('newJob.failedWithDetail', { detail: failureDetail })}
            </Alert>
          ) : null}
        </Stack>
      </div>
      <div className={`${classes.footer} ${classes.actionFooter}`}>
        {archive && <AutomaticDecisionNotice {...archiveDecisionRisks(archive)} />}
        {automaticCleanup && <AutomaticCleanupNotice categories={cleanup.autoClean} />}
        {canRemember && !singleDuplicate && !fill && (
          <Switch className={classes.rememberConfiguration} size="sm" label={t('newJob.rememberConfiguration')}
            checked={preferences.remember} disabled={createJob.isPending}
            onChange={(event) => preferences.setRemember(event.currentTarget.checked)} />
        )}
        <Button type="button" variant="default" onClick={onCancel}>{t('controls.cancel')}</Button>
        {automaticCleanup && (
          <Button type="button" variant="light" onClick={() => submit(true)}
            loading={scanningOnly} disabled={blocked || !canScanOnly || createJob.isPending}>
            {t('newJob.scanOnly')}
          </Button>
        )}
        {!singleDuplicate && <Button
          type={explicitStart ? 'button' : 'submit'}
          onClick={explicitStart ? () => submit() : undefined}
          loading={createJob.isPending && !scanningOnly}
          disabled={blocked || invalidCleanup || createJob.isPending}
          color={automaticCleanup ? 'red' : undefined}
          classNames={{ root: classes.scopedAction, label: classes.actionLabel }}
          aria-labelledby={submitLabel}
          aria-describedby={submitScope}
        >
          <span id={submitLabel}>{fillLabel ?? t(archiving ? 'musicArchive.submit' : automaticCleanup ? 'cleanup.scanAndClean' : `newJob.submit.${action}`)}</span>
          <span id={submitScope} className={classes.actionScope}>
            {scopeLabel}
            {automaticCleanup && ` · ${t('newJob.cleanCategories', { count: cleanup.autoClean.length })}`}
          </span>
        </Button>}
      </div>
      <DirectoryPicker opened={pickerOpened} initialPath={directory} onClose={picker.close} onSelect={setDirectory} />
    </form>
  );
}
