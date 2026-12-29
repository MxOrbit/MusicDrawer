import { ActionIcon, Alert, Badge, Button, Loader, Text, TextInput } from '@mantine/core';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { IconArrowBackUp, IconEraser } from '@tabler/icons-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../../api/ApiProvider';
import { ApiError } from '../../../api/errors';
import type { MissingTag } from '../../../api/query';
import { isJobActive } from '../../../api/types';
import { reasonLabel } from '../../jobs/labels';
import { CoverEditor, LockToggle, type LockToggleProps } from './Cover';
import { forgetDraft, recallDraft, rememberDraft } from './draftCache';
import { EditorFooter } from './EditorFooter';
import { ErrorNote } from './ErrorNote';
import { editorErrorCode } from './errors';
import { fieldKind, FILE_FIELDS, storedValue } from './fields';
import {
  applyPatch,
  changeCount,
  clearValue,
  draftErrors,
  draftPatch,
  isDirty,
  removeCover,
  setCover,
  shownText,
  typeValue,
  undoCover,
  undoValue,
  withLyricEdits,
  type FileDraft,
} from './fileDraft';
import { LyricVersions } from './LyricVersions';
import { LyricSearch } from './LyricSearch';
import { OnlineMatch } from './OnlineMatch';
import { editorKeys, useEditorApi, useEditorFile, useEditorJob } from './queries';
import type { EditableTags, EditField, EditorCallbacks, EditorFile, Job, TagField, TagPatch } from './types';
import layout from './Layout.module.css';
import classes from './FileTagsEditor.module.css';

/** Lyrics have their own versions panel. Every other field is a text input. */
const TEXT_FIELDS = FILE_FIELDS.filter((field) => field !== 'lyrics');

type Phase =
  | { kind: 'idle' }
  /** Keep the submitted draft until the job finishes so a failed write can be retried. */
  | { kind: 'queued'; job: Job; shown: EditorFile; submitted: FileDraft; download?: boolean }
  | { kind: 'done' | 'failed'; job: Job; download?: boolean; reason?: string | null };

interface FileTagsEditorProps extends EditorCallbacks {
  fileId: string;
  editField?: MissingTag;
}

/**
 * Edits the tags, cover and lyrics of one file. Saving previews the change against the file revision that
 * was opened, then queues one edit job. The fields keep the saved values while the job writes them. Locks
 * are saved at once and apart from the draft. They keep online imports and automatic tasks off a field.
 */
export function FileTagsEditor({ fileId, editField, onJobCreated, onViewJob, onDirtyChange, footerHost }: FileTagsEditorProps) {
  const { t } = useTranslation();
  const api = useEditorApi();
  const queryClient = useQueryClient();
  const query = useEditorFile(fileId);
  const editor = useRef<HTMLDivElement>(null);
  const focusedField = useRef(false);
  useEffect(() => {
    if (!editField || focusedField.current || !query.isSuccess || query.isFetching) return;
    const input = editor.current?.querySelector<HTMLElement>(`[data-edit-field="${editField}"]`);
    if (!input) return;
    focusedField.current = true;
    input.focus({ preventScroll: true });
    input.scrollIntoView({ block: 'center', inline: 'nearest' });
  }, [editField, query.isSuccess, query.isFetching]);
  const [draft, setDraft] = useState<FileDraft>({});
  const [phase, setPhase] = useState<Phase>({ kind: 'idle' });
  const [readingCover, setReadingCover] = useState(false);
  const [online, setOnline] = useState<'tags' | 'lyrics' | null>(null);
  const { queueLyrics, lookupJobFiles } = useApi();
  const download = useMutation({
    mutationFn: queueLyrics,
    retry: false,
    onSuccess: (job) => {
      setPhase({ kind: 'queued', job, shown: query.data!, submitted: {}, download: true });
      onJobCreated(job);
    },
  });
  const [unchanged, setUnchanged] = useState(false);
  const [outdatedDraft, setOutdatedDraft] = useState(false);
  const restoredFor = useRef<string | null>(null);

  const queuedJob = phase.kind === 'queued' ? phase.job : null;
  const jobQuery = useEditorJob(queuedJob);
  const refetchFile = query.refetch;
  const finishedJob = useRef<string | null>(null);

  useEffect(() => {
    setDraft({});
    setPhase({ kind: 'idle' });
    setUnchanged(false);
    setOutdatedDraft(false);
    restoredFor.current = null;
  }, [fileId]);

  // Edits typed before the editor was closed come back once the file is read again. A draft belongs to the
  // revision it was typed against. When the file changed since, the draft is dropped and the user is told.
  const openedRevision = query.data?.revision;
  useEffect(() => {
    if (openedRevision === undefined || restoredFor.current === fileId) {
      return;
    }
    restoredFor.current = fileId;
    const remembered = recallDraft(fileId);
    if (remembered === undefined) {
      return;
    }
    if (remembered.revision === openedRevision) {
      setDraft(remembered.draft);
    } else {
      forgetDraft(fileId);
      setOutdatedDraft(true);
    }
  }, [fileId, openedRevision]);

  useEffect(() => {
    const job = jobQuery.data;
    if (phase.kind !== 'queued' || job === undefined || isJobActive(job) || finishedJob.current === job.id) {
      return;
    }
    finishedJob.current = job.id;
    const saved = job.result === 'succeeded' && job.failed === 0 && job.skipped === 0;
    const outcome = phase.download && !saved
      ? lookupJobFiles(job.id, [fileId]).then(rows => rows[0]?.result.reason).catch(() => null)
      : null;
    void Promise.all([refetchFile(), outcome]).then(([{ data }, reason]) => {
      if (!phase.download && !saved && data?.revision === phase.shown.revision && !recallDraft(fileId)) {
        rememberDraft(fileId, data.revision, phase.submitted);
        setDraft(phase.submitted);
      }
      setPhase({ kind: saved ? 'done' : 'failed', job, download: phase.download, reason });
    });
  }, [fileId, jobQuery.data, phase, refetchFile, lookupJobFiles]);

  const dirty = isDirty(draft) && phase.kind !== 'queued';
  useEffect(() => onDirtyChange?.(dirty), [dirty, onDirtyChange]);

  const save = useMutation({
    mutationFn: async ({ patch }: { patch: TagPatch; draft: FileDraft }) => {
      const file = query.data as EditorFile;
      const revision = recallDraft(fileId)?.revision ?? file.revision;
      const preview = await api.previewRefinement({ kind: 'single_file', file_id: file.file_id, revision, patch });
      if (preview.confirmation_id === null || preview.confirmation_id === undefined) {
        return null;
      }
      return api.confirmRefinement(preview.confirmation_id);
    },
    onSuccess: (job, { patch, draft: submittedDraft }) => {
      if (job === null) {
        setUnchanged(true);
        return;
      }
      const file = query.data as EditorFile;
      if (recallDraft(fileId)?.draft === submittedDraft) forgetDraft(fileId);
      setDraft({});
      const hasCover = patch.cover === undefined || patch.cover === null ? file.has_cover : patch.cover !== '';
      setPhase({
        kind: 'queued',
        job,
        shown: { ...file, tags: applyPatch(file.tags, patch), has_cover: hasCover },
        submitted: submittedDraft,
      });
      onJobCreated(job);
    },
  });

  const lockSave = useMutation({
    mutationFn: ({ file, next }: { file: EditorFile; next: TagField[] }) =>
      api.updateTagLocks({ file_id: file.file_id, revision: file.revision, expected: file.locked_fields ?? [], locked_fields: next }),
    onSuccess: (lockedFields) => {
      queryClient.setQueryData<EditorFile>(editorKeys.file(fileId), (current) => current && { ...current, locked_fields: lockedFields });
    },
  });

  const errors = useMemo(() => draftErrors(draft), [draft]);
  const patch = useMemo(() => draftPatch(draft), [draft]);

  if (query.isPending) {
    return (
      <div className={layout.centered} role="status">
        <Loader size="sm" />
        <span>{t('fileEdit.loading')}</span>
      </div>
    );
  }
  if (query.isError) {
    return (
      <div className={layout.body}>
        <ErrorNote error={query.error} onRetry={() => void query.refetch()} />
      </div>
    );
  }

  const file = phase.kind === 'queued' ? { ...phase.shown, locked_fields: query.data.locked_fields } : query.data;
  const locked = readingCover || phase.kind === 'queued' || save.isPending || download.isPending || lockSave.isPending || query.isFetching;
  const changes = changeCount(draft);
  const conflict = editorErrorCode(save.error) === 'refinement_changed';
  const lockedFields = file.locked_fields ?? [];
  const lyricsLocked = lockedFields.includes('lyrics');

  function lockFor(field: TagField) {
    const isLocked = lockedFields.includes(field);
    return {
      locked: isLocked,
      pending: lockSave.isPending && lockSave.variables?.next.includes(field) !== isLocked,
      disabled: locked || lockSave.isPending,
      onToggle: () => {
        const next = isLocked ? lockedFields.filter((entry) => entry !== field) : [...lockedFields, field];
        lockSave.mutate({ file: query.data as EditorFile, next });
      },
    };
  }

  function changeDraft(next: FileDraft) {
    const revision = recallDraft(fileId)?.revision ?? query.data?.revision;
    if (revision !== undefined) rememberDraft(fileId, revision, next);
    setDraft(next);
  }

  function discard() {
    forgetDraft(fileId);
    setDraft({});
    setUnchanged(false);
    save.reset();
  }

  function reload() {
    discard();
    void queryClient.invalidateQueries({ queryKey: editorKeys.file(fileId) });
  }

  function reloadLocks() {
    lockSave.reset();
    void query.refetch().then(({ data }) => {
      if (data && data.revision !== file.revision) {
        discard();
        setOutdatedDraft(true);
      }
    });
  }

  function edit(next: FileDraft) {
    changeDraft(next);
    setUnchanged(false);
    if (save.isError && !conflict) save.reset();
    if (phase.kind === 'done' || phase.kind === 'failed') setPhase({ kind: 'idle' });
  }

  return (
    <div className={layout.panel}>
      <div className={layout.body} data-hosted={footerHost !== undefined || undefined}>
        <div ref={editor} className={classes.layout}>
          {outdatedDraft ? (
            <ErrorNote
              error={new ApiError(409, 'refinement_changed', 'changed')}
              onRetry={() => {
                setOutdatedDraft(false);
                void query.refetch();
              }}
              retryLabel={t('fileEdit.reload')}
            />
          ) : null}
          {lockSave.isError ? (
            <Alert color="red" variant="light" role="alert" p="xs">
              <div>{editorErrorCode(lockSave.error) === 'refinement_changed' ? t('fileEdit.locksChanged') : t('fileEdit.locksFailed')}</div>
              <Button mt={6} size="compact-xs" variant="default" onClick={reloadLocks}>
                {t('fileEdit.reload')}
              </Button>
            </Alert>
          ) : null}
          <Text size="xs" c="dimmed">
            {t('onlineMatch.lockTiming')} {t('fileEdit.lockHint')}
          </Text>
          <CoverEditor
            key={JSON.stringify([file.file_id, file.revision])}
            file={file}
            draft={draft}
            cover={phase.kind === 'queued' ? phase.submitted.cover : draft.cover}
            disabled={locked}
            lock={lockFor('artwork')}
            onReading={setReadingCover}
            onReplace={(base64) => edit(setCover(draft, base64))}
            onRemove={() => edit(removeCover(file, draft))}
            onRestore={() => edit(undoCover(draft))}
          />
          <div className={classes.lookups}>
            {(['tags', 'lyrics'] as const).map(mode => (
              <Button key={mode} variant={online === mode ? 'filled' : 'light'} size="sm" aria-expanded={online === mode}
                onClick={() => setOnline(online === mode ? null : mode)}>
                {t(mode === 'tags' ? 'fileEdit.online' : 'lyricSearch.open')}
              </Button>
            ))}
          </div>
          {online === 'tags' && <OnlineMatch file={file} draft={draft} onChange={edit} disabled={locked} />}
          {online === 'lyrics' && (
            <LyricSearch key={file.revision} file={file} draft={draft} disabled={locked}
              onImport={change => edit(withLyricEdits(draft, [...(draft.lyric_edits ?? []), change]))}
              onQueue={download.mutate}
            />
          )}
          {download.isError && <ErrorNote error={download.error} onRetry={() => {
            download.reset();
            void query.refetch();
          }} retryLabel={t('fileEdit.reload')} />}
          <ul className={classes.fields} aria-label={t('fileEdit.tagList')}>
            {TEXT_FIELDS.map((field) => (
              <FieldRow
                key={field}
                file={file}
                draft={draft}
                field={field}
                disabled={locked}
                error={errors[field]}
                lock={lockFor(field)}
                onChange={edit}
              />
            ))}
          </ul>
          <div className={classes.lyrics}>
            <div className={classes.lyricsLock}>
              <Text size="xs" c="dimmed">{lyricsLocked ? t('fileEdit.lyricsLocked') : t('fileEdit.lyricsUnlocked')}</Text>
              <LockToggle label={t('editorCommon.fields.lyrics')} {...lockFor('lyrics')} />
            </div>
            <LyricVersions
              file={file}
              edits={(phase.kind === 'queued' ? phase.submitted : draft).lyric_edits ?? []}
              onChange={(edits) => edit(withLyricEdits(draft, edits))}
              disabled={locked}
            />
          </div>
        </div>
      </div>

      <EditorFooter host={footerHost}>
        <div className={layout.footerNote} role="status">
          <FooterStatus phase={phase} saving={save.isPending} unchanged={unchanged} changes={changes} onViewJob={onViewJob} />
          {save.isError ? (
            <ErrorNote error={save.error} onRetry={conflict ? reload : undefined} retryLabel={t('fileEdit.reload')} />
          ) : null}
        </div>
        <div className={layout.footerActions}>
          <Button variant="default" size="sm" disabled={!isDirty(draft) || locked} onClick={discard}>
            {t('fileEdit.discard')}
          </Button>
          <Button
            size="sm"
            disabled={patch === null || Object.keys(errors).length > 0 || locked}
            loading={save.isPending}
            onClick={() => patch !== null && save.mutate({ patch, draft })}
          >
            {t('fileEdit.save')}
          </Button>
        </div>
      </EditorFooter>
    </div>
  );
}

function FooterStatus({
  phase,
  saving,
  unchanged,
  changes,
  onViewJob,
}: {
  phase: Phase;
  saving: boolean;
  unchanged: boolean;
  changes: number;
  onViewJob?: (job: Job) => void;
}) {
  const { t } = useTranslation();
  if (phase.kind === 'queued' || saving) {
    return (
      <span className={classes.statusLine}>
        <Loader size={12} />
        {t(phase.kind === 'queued' && phase.download ? 'lyricSearch.downloading' : 'fileEdit.saving')}
        {phase.kind === 'queued' && phase.download && onViewJob && (
          <Button variant="subtle" size="compact-xs" onClick={() => onViewJob(phase.job)}>{t('fileEdit.viewJob')}</Button>
        )}
      </span>
    );
  }
  if (phase.kind === 'done' || phase.kind === 'failed') {
    const job = phase.job;
    let label = phase.kind === 'done' ? 'fileEdit.saved' : 'fileEdit.notSaved';
    if (phase.download && job.unchanged > 0) label = 'lyricSearch.existing';
    return (
      <span className={classes.statusLine}>
        <Text span size="xs" c={phase.kind === 'done' ? undefined : 'red'}>
          {phase.reason ? reasonLabel(t, phase.reason) : t(label)}
        </Text>
        {onViewJob === undefined ? null : (
          <Button variant="subtle" size="compact-xs" onClick={() => onViewJob(job)}>
            {t('fileEdit.viewJob')}
          </Button>
        )}
      </span>
    );
  }
  if (unchanged) {
    return <>{t('fileEdit.unchanged')}</>;
  }
  return changes === 0 ? <>{t('fileEdit.noChanges')}</> : <>{t('fileEdit.changeCount', { count: changes })}</>;
}

interface FieldRowProps {
  file: EditorFile;
  draft: FileDraft;
  field: EditField;
  disabled: boolean;
  error: 'required' | 'number' | 'id' | undefined;
  lock: Omit<LockToggleProps, 'label'>;
  onChange: (draft: FileDraft) => void;
}

function FieldRow({ file, draft, field, disabled, error, lock, onChange }: FieldRowProps) {
  const { t } = useTranslation();
  const label = t(`editorCommon.fields.${field}`);
  const edit = draft[field];
  const stored = storedValue(file.tags as EditableTags, field);
  const state =
    edit === undefined ? null : (
      <>
        {edit.kind === 'clear' ? t('fileEdit.willBeRemoved') : t('fileEdit.edited')}
        {stored !== null ? ` · ${t('fileEdit.was', { value: String(stored) })}` : null}
      </>
    );
  return (
    <li className={classes.field} data-changed={edit === undefined ? undefined : true}>
      <TextInput
        data-edit-field={field}
        label={label}
        value={shownText(file, draft, field)}
        placeholder={t('fileEdit.empty')}
        disabled={disabled}
        error={error === undefined ? undefined : t(`editorCommon.fieldError.${error}`)}
        description={state}
        classNames={{ description: classes.changeNote }}
        inputMode={fieldKind(field) === 'number' ? 'numeric' : undefined}
        onChange={(event) => onChange(typeValue(file, draft, field, event.currentTarget.value))}
      />
      <div className={classes.actions}>
        {edit?.kind === 'clear' ? (
          <Badge variant="light" color="red" size="sm">
            {t('fileEdit.removed')}
          </Badge>
        ) : null}
        <LockToggle label={label} {...lock} />
        <ActionIcon
          variant="subtle"
          color="gray"
          disabled={disabled}
          aria-label={t('fileEdit.clearField', { field: label })}
          title={t('fileEdit.clearField', { field: label })}
          onClick={() => onChange(clearValue(file, draft, field))}
        >
          <IconEraser size={16} aria-hidden />
        </ActionIcon>
        {edit === undefined ? null : (
          <ActionIcon
            variant="subtle"
            color="gray"
            disabled={disabled}
            aria-label={t('fileEdit.undoField', { field: label })}
            title={t('fileEdit.undoField', { field: label })}
            onClick={() => onChange(undoValue(draft, field))}
          >
            <IconArrowBackUp size={16} aria-hidden />
          </ActionIcon>
        )}
      </div>
    </li>
  );
}
