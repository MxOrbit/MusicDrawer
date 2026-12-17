import { ActionIcon, Badge, Button, Loader, Text, TextInput, Textarea } from '@mantine/core';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { IconArrowBackUp, IconEraser } from '@tabler/icons-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../../api/errors';
import { isJobActive } from '../../../api/types';
import { useFormatters } from '../../../i18n/format';
import { Cover } from './Cover';
import { forgetDraft, recallDraft, rememberDraft } from './draftCache';
import { EditorFooter } from './EditorFooter';
import { ErrorNote } from './ErrorNote';
import { editorErrorCode } from './errors';
import { fieldKind, FILE_FIELDS, storedValue } from './fields';
import {
  applyPatch,
  changedFields,
  clearValue,
  draftErrors,
  draftPatch,
  hasHiddenLyrics,
  isDirty,
  shownText,
  typeValue,
  undoValue,
  type FileDraft,
} from './fileDraft';
import { editorKeys, useEditorApi, useEditorFile, useEditorJob } from './queries';
import type { EditableTags, EditField, EditorCallbacks, EditorFile, Job, TagPatch } from './types';
import layout from './Layout.module.css';
import classes from './FileTagsEditor.module.css';

type Phase =
  | { kind: 'idle' }
  | { kind: 'queued'; job: Job; shown: EditorFile }
  | { kind: 'done'; job: Job }
  | { kind: 'failed'; job: Job };

interface FileTagsEditorProps extends EditorCallbacks {
  fileId: string;
  /** Shows the embedded cover above the fields. The shell's file view may show its own. */
  showCover?: boolean;
}

/**
 * Edits the tags of one file. Saving previews the change against the file revision that was opened,
 * then queues one edit job. The fields keep the saved values while the job writes them.
 */
export function FileTagsEditor({ fileId, showCover = false, onJobCreated, onViewJob, onDirtyChange, footerHost }: FileTagsEditorProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const api = useEditorApi();
  const queryClient = useQueryClient();
  const query = useEditorFile(fileId);
  const [draft, setDraft] = useState<FileDraft>({});
  const [phase, setPhase] = useState<Phase>({ kind: 'idle' });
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
    void refetchFile().then(() => setPhase({ kind: saved ? 'done' : 'failed', job }));
  }, [jobQuery.data, phase.kind, refetchFile]);

  const dirty = isDirty(draft) && phase.kind !== 'queued';
  useEffect(() => onDirtyChange?.(dirty), [dirty, onDirtyChange]);

  const save = useMutation({
    mutationFn: async ({ patch }: { patch: TagPatch; draft: FileDraft }) => {
      const file = query.data as EditorFile;
      const preview = await api.previewRefinement({ kind: 'single_file', file_id: file.file_id, revision: file.revision, patch });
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
      setPhase({ kind: 'queued', job, shown: { ...file, tags: applyPatch(file.tags, patch) } });
      onJobCreated(job);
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

  const file = phase.kind === 'queued' ? phase.shown : query.data;
  const locked = phase.kind === 'queued' || save.isPending;
  const changed = changedFields(draft);
  const conflict = editorErrorCode(save.error) === 'refinement_changed';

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

  function edit(next: FileDraft) {
    changeDraft(next);
    setUnchanged(false);
    if (phase.kind === 'done' || phase.kind === 'failed') setPhase({ kind: 'idle' });
  }

  return (
    <div className={layout.panel}>
      <div className={layout.body} data-hosted={footerHost !== undefined || undefined}>
        <div className={classes.layout}>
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
          {showCover ? (
            <div className={classes.top}>
              <Cover file={file} />
              <p className={classes.coverNote}>{t('fileEdit.coverReadOnly')}</p>
            </div>
          ) : null}
          <ul className={classes.fields} aria-label={t('fileEdit.tagList')}>
            {FILE_FIELDS.map((field) => (
              <FieldRow
                key={field}
                file={file}
                draft={draft}
                field={field}
                disabled={locked}
                error={errors[field]}
                lyricsSize={hasHiddenLyrics(file) ? format.bytes(file.lyrics_bytes ?? 0) : null}
                onChange={edit}
              />
            ))}
          </ul>
        </div>
      </div>

      <EditorFooter host={footerHost}>
        <div className={layout.footerNote} role="status">
          <FooterStatus phase={phase} saving={save.isPending} unchanged={unchanged} changes={changed.length} onViewJob={onViewJob} />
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
        {t('fileEdit.saving')}
      </span>
    );
  }
  if (phase.kind === 'done' || phase.kind === 'failed') {
    const job = phase.job;
    return (
      <span className={classes.statusLine}>
        <Text span size="xs" c={phase.kind === 'done' ? undefined : 'red'}>
          {phase.kind === 'done' ? t('fileEdit.saved') : t('fileEdit.notSaved')}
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
  lyricsSize: string | null;
  onChange: (draft: FileDraft) => void;
}

function FieldRow({ file, draft, field, disabled, error, lyricsSize, onChange }: FieldRowProps) {
  const { t } = useTranslation();
  const label = t(`editorCommon.fields.${field}`);
  const edit = draft[field];
  const kind = fieldKind(field);
  const stored = storedValue(file.tags as EditableTags, field);
  const text = shownText(file, draft, field);
  const placeholder = field === 'lyrics' && lyricsSize !== null && edit === undefined ? t('fileEdit.lyricsKept', { size: lyricsSize }) : t('fileEdit.empty');
  const state =
    edit === undefined ? null : (
      <>
        {edit.kind === 'clear' ? t('fileEdit.willBeRemoved') : t('fileEdit.edited')}
        {stored !== null && field !== 'lyrics' ? ` · ${t('fileEdit.was', { value: String(stored) })}` : null}
      </>
    );
  const common = {
    label,
    value: text,
    placeholder,
    disabled,
    error: error === undefined ? undefined : t(`editorCommon.fieldError.${error}`),
    description: state,
    classNames: { description: classes.changeNote },
  };
  return (
    <li className={classes.field} data-changed={edit === undefined ? undefined : true}>
      {kind === 'multiline' ? (
        <Textarea {...common} autosize minRows={3} maxRows={10} onChange={(event) => onChange(typeValue(file, draft, field, event.currentTarget.value))} />
      ) : (
        <TextInput
          {...common}
          inputMode={kind === 'number' ? 'numeric' : undefined}
          onChange={(event) => onChange(typeValue(file, draft, field, event.currentTarget.value))}
        />
      )}
      <div className={classes.actions}>
        {edit?.kind === 'clear' ? (
          <Badge variant="light" color="red" size="sm">
            {t('fileEdit.removed')}
          </Badge>
        ) : null}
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
