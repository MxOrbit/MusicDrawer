import { Alert, Button, Loader, SegmentedControl, TextInput, Textarea } from '@mantine/core';
import { useMutation } from '@tanstack/react-query';
import { IconChevronDown, IconChevronRight } from '@tabler/icons-react';
import type { TFunction } from 'i18next';
import { useEffect, useId, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { MotionDisclosure } from '../../../app/MotionDisclosure';
import { useFormatters } from '../../../i18n/format';
import {
  BULK_FIELDS,
  bulkErrors,
  bulkPatch,
  changedFields,
  emptyBulkDraft,
  withRow,
  type BulkDraft,
  type BulkMode,
} from './bulkDraft';
import { EditorFooter } from './EditorFooter';
import { ErrorNote } from './ErrorNote';
import { fieldKind, TRACK_FIELDS, type FieldError } from './fields';
import { editableRecords, useEditorApi, useFileRecords } from './queries';
import { ReviewSummary } from './ReviewSummary';
import { summarizeField, type FieldSummary } from './summary';
import type { EditField, EditorCallbacks, Job, RefinementPreview, SelectionScope, TagPatch } from './types';
import layout from './Layout.module.css';
import classes from './BulkEditPanel.module.css';

interface BulkEditPanelProps extends EditorCallbacks {
  fileIds: readonly string[];
  /** The hidden and unavailable counts from the selection review. Without it the panel counts the unavailable files itself. */
  scope?: SelectionScope;
}

interface Review {
  preview: RefinementPreview;
  actions: Partial<Record<EditField, string>>;
}

const ALBUM_ROWS = BULK_FIELDS.filter((field) => !TRACK_FIELDS.includes(field));
const TRACK_ROWS = BULK_FIELDS.filter((field) => TRACK_FIELDS.includes(field));

/**
 * Edits the same fields of every selected file. Each field is kept, set to one value or cleared. Nothing
 * changes until the user reviews the counts the server calculated and starts the job.
 */
export function BulkEditPanel({ fileIds, scope, onJobCreated, onViewJob, onDirtyChange, footerHost }: BulkEditPanelProps) {
  const { t } = useTranslation();
  const trackFieldsId = useId();
  const format = useFormatters();
  const api = useEditorApi();
  const ids = useMemo(() => [...new Set(fileIds)], [fileIds]);
  const lookup = useFileRecords(ids);
  const [draft, setDraft] = useState<BulkDraft>(emptyBulkDraft);
  const [review, setReview] = useState<Review | null>(null);
  const [started, setStarted] = useState<Job | null>(null);
  const [showTrackFields, setShowTrackFields] = useState(false);

  const available = useMemo(() => editableRecords(lookup.records), [lookup.records]);
  const unavailable = scope?.unavailable ?? (lookup.done ? ids.length - available.length : 0);
  const errors = useMemo(() => bulkErrors(draft), [draft]);
  const chosen = changedFields(draft);
  const patch = useMemo(() => bulkPatch(draft), [draft]);
  const summaries = useMemo(
    () => Object.fromEntries(BULK_FIELDS.map((field) => [field, summarizeField(available, field)])) as Record<EditField, FieldSummary>,
    [available],
  );

  const dirty = started === null && (chosen.length > 0 || review !== null);
  useEffect(() => onDirtyChange?.(dirty), [dirty, onDirtyChange]);

  const prepare = useMutation({
    mutationFn: async (next: TagPatch): Promise<Review> => {
      const preview = await api.previewRefinement({ kind: 'bulk_patch', file_ids: ids, patch: next });
      return { preview, actions: describeActions(draft, t) };
    },
    onSuccess: setReview,
  });

  const start = useMutation({
    mutationFn: (confirmationId: string) => api.confirmRefinement(confirmationId),
    onSuccess: (job) => {
      setStarted(job);
      onJobCreated(job);
    },
  });

  const scopeLine = [
    t('editorCommon.fileCount', { count: ids.length }),
    ...(scope !== undefined && scope.hidden > 0 ? [t('bulkEdit.scopeHidden', { count: scope.hidden })] : []),
    ...(unavailable > 0 ? [t('bulkEdit.scopeUnavailable', { count: unavailable })] : []),
  ].join(' · ');

  if (started !== null) {
    return (
      <div className={layout.body} data-hosted={footerHost !== undefined || undefined}>
        <div className={classes.stack} role="status">
          <p className={classes.scope}>{t('bulkEdit.started')}</p>
          {onViewJob === undefined ? null : (
            <Button variant="default" size="sm" onClick={() => onViewJob(started)}>
              {t('bulkEdit.viewJob')}
            </Button>
          )}
        </div>
      </div>
    );
  }

  if (review !== null) {
    const confirmationId = review.preview.confirmation_id ?? null;
    return (
      <div className={layout.panel}>
        <div className={layout.body} data-hosted={footerHost !== undefined || undefined}>
          <div className={classes.stack}>
            <p className={classes.scope}>{scopeLine}</p>
            <ReviewSummary preview={review.preview} actions={review.actions} />
            {start.isError ? <ErrorNote error={start.error} /> : null}
          </div>
        </div>
        <EditorFooter host={footerHost}>
          <span className={layout.footerNote}>{t('bulkEdit.keepHint')}</span>
          <div className={layout.footerActions}>
            <Button
              variant="default"
              size="sm"
              disabled={start.isPending}
              onClick={() => {
                start.reset();
                setReview(null);
              }}
            >
              {t('bulkEdit.back')}
            </Button>
            <Button size="sm" disabled={confirmationId === null} loading={start.isPending} onClick={() => confirmationId !== null && start.mutate(confirmationId)}>
              {t('bulkEdit.start')}
            </Button>
          </div>
        </EditorFooter>
      </div>
    );
  }

  const rowProps = (field: EditField) => ({
    field,
    row: draft[field],
    error: errors[field],
    summary: summaries[field],
    summarized: lookup.done,
    onMode: (mode: BulkMode) => setDraft((current) => withRow(current, field, { mode })),
    onText: (text: string) => setDraft((current) => withRow(current, field, { text })),
  });
  const trackFieldsOpen = showTrackFields || TRACK_ROWS.some((field) => draft[field].mode !== 'keep');

  return (
    <div className={layout.panel}>
      <div className={layout.body} data-hosted={footerHost !== undefined || undefined}>
        <div className={classes.stack}>
          <p className={classes.scope}>{scopeLine}</p>
          {lookup.error !== null ? (
            <Alert color="yellow" variant="light" p="xs" role="alert">
              {t('bulkEdit.summaryFailed')}{' '}
              <Button size="compact-xs" variant="default" onClick={lookup.retry}>
                {t('editorCommon.retry')}
              </Button>
            </Alert>
          ) : lookup.done ? null : (
            <div className={`${classes.progress} live-value`} role="status">
              <Loader size={12} />
              {t('bulkEdit.summarizing', { loaded: format.number(lookup.loaded), total: format.number(lookup.total) })}
            </div>
          )}
          <ul className={classes.rows} aria-label={t('bulkEdit.fieldList')}>
            {ALBUM_ROWS.map((field) => (
              <BulkRowView key={field} {...rowProps(field)} />
            ))}
          </ul>
          <Button
            className={classes.disclosure}
            variant="subtle"
            size="compact-sm"
            aria-expanded={trackFieldsOpen}
            aria-controls={trackFieldsId}
            leftSection={trackFieldsOpen ? <IconChevronDown size={14} aria-hidden /> : <IconChevronRight size={14} aria-hidden />}
            onClick={() => setShowTrackFields(!trackFieldsOpen)}
          >
            {t('bulkEdit.trackFields')}
          </Button>
          <MotionDisclosure id={trackFieldsId} open={trackFieldsOpen}>
            <ul className={classes.rows} aria-label={t('bulkEdit.trackFieldList')}>
              {TRACK_ROWS.map((field) => (
                <BulkRowView key={field} {...rowProps(field)} />
              ))}
            </ul>
          </MotionDisclosure>
          {prepare.isError ? <ErrorNote error={prepare.error} /> : null}
        </div>
      </div>
      <EditorFooter host={footerHost}>
        <span className={layout.footerNote}>{t('bulkEdit.keepHint')}</span>
        <div className={layout.footerActions}>
          <Button
            size="sm"
            disabled={patch === null || Object.keys(errors).length > 0 || ids.length === 0}
            loading={prepare.isPending}
            onClick={() => patch !== null && prepare.mutate(patch)}
          >
            {t('bulkEdit.review', { count: chosen.length })}
          </Button>
        </div>
      </EditorFooter>
    </div>
  );
}

function describeActions(draft: BulkDraft, t: TFunction): Partial<Record<EditField, string>> {
  const actions: Partial<Record<EditField, string>> = {};
  for (const field of changedFields(draft)) {
    const row = draft[field];
    const value = field === 'lyrics' ? t('bulkEdit.newLyrics') : row.text.trim();
    actions[field] = row.mode === 'clear' ? t('bulkEdit.actionClear') : t('bulkEdit.actionSet', { value });
  }
  return actions;
}

interface BulkRowViewProps {
  field: EditField;
  row: BulkDraft[EditField];
  error: FieldError | undefined;
  summary: FieldSummary;
  summarized: boolean;
  onMode: (mode: BulkMode) => void;
  onText: (text: string) => void;
}

function BulkRowView({ field, row, error, summary, summarized, onMode, onText }: BulkRowViewProps) {
  const { t } = useTranslation();
  const label = t(`editorCommon.fields.${field}`);
  const kind = fieldKind(field);
  const shownError = row.text === '' || error === undefined ? undefined : t(`editorCommon.fieldError.${error}`);
  const description = row.text === '' ? t('bulkEdit.needsValue') : undefined;
  return (
    <li className={classes.row} data-mode={row.mode}>
      <div className={classes.head}>
        <span className={classes.label} id={`bulk-${field}`}>
          {label}
        </span>
        <SegmentedControl
          size="xs"
          aria-labelledby={`bulk-${field}`}
          value={row.mode}
          onChange={(value) => onMode(value as BulkMode)}
          data={[
            { value: 'keep', label: t('bulkEdit.keep') },
            { value: 'set', label: t('bulkEdit.set') },
            { value: 'clear', label: t('bulkEdit.clear') },
          ]}
        />
      </div>
      <p className={classes.current}>{describeSummary(summary, summarized, t)}</p>
      <MotionDisclosure open={row.mode === 'set'}>
        {kind === 'multiline' ? (
          <Textarea
            aria-label={t('bulkEdit.valueFor', { field: label })}
            value={row.text}
            autosize
            minRows={3}
            maxRows={8}
            error={shownError}
            description={description}
            onChange={(event) => onText(event.currentTarget.value)}
          />
        ) : (
          <TextInput
            aria-label={t('bulkEdit.valueFor', { field: label })}
            value={row.text}
            inputMode={kind === 'number' ? 'numeric' : undefined}
            error={shownError}
            description={description}
            onChange={(event) => onText(event.currentTarget.value)}
          />
        )}
      </MotionDisclosure>
    </li>
  );
}

/** The current values of the selected files, in one short line. */
function describeSummary(summary: FieldSummary, summarized: boolean, t: TFunction): string {
  if (summary.kind === 'unknown') {
    return t('bulkEdit.notSummarized');
  }
  if (!summarized) {
    return '';
  }
  if (summary.kind === 'lyrics') {
    if (summary.withLyrics === 0) return t(summary.hasUnverified ? 'files.lyricsUnknown' : 'bulkEdit.lyricsNone');
    const found = t('bulkEdit.lyricsIn', { count: summary.withLyrics, total: summary.total });
    return summary.hasUnverified ? `${found} · ${t('files.lyricsUnknown')}` : found;
  }
  if (summary.empty === summary.total) {
    return t('bulkEdit.emptyAll');
  }
  if (summary.distinct === 1 && summary.empty === 0) {
    return t('bulkEdit.allSame', { value: summary.sample });
  }
  const parts = [summary.distinct === 1 ? t('bulkEdit.oneValue', { value: summary.sample }) : t('bulkEdit.differentValues', { count: summary.distinct })];
  if (summary.empty > 0) {
    parts.push(t('bulkEdit.emptyIn', { count: summary.empty }));
  }
  return parts.join(' · ');
}
