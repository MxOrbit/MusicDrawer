import { ActionIcon, Badge, Checkbox, Tooltip, UnstyledButton, VisuallyHidden } from '@mantine/core';
import { IconAlertCircle, IconArrowBackUp, IconCopy, IconEdit, IconFileOff, IconFileText, IconPhoto } from '@tabler/icons-react';
import { useAnimate } from 'motion/react';
import { memo, useLayoutEffect, useRef, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import type { MissingTag } from '../../api/query';
import type { FileResult, InventoryChange, JobKind } from '../../api/types';
import { uiTransition, useReducedUiMotion } from '../../app/motion';
import { useFormatters } from '../../i18n/format';
import { isAttachmentRecoveryResult, reasonLabel, resultReasons, selectedTagFieldLabel, tagFieldLabel } from '../jobs/labels';
import { OUTCOME_COLORS, outcomeLabel } from '../jobs/outcomes';
import { LibraryAlbumLink } from '../library/albumLocation';
import { splitFilePath } from '../library/paths';
import { isSelectable, isTombstone, rowPath, rowState, type ListRow } from './model';
import classes from './FileRow.module.css';

export const OBSERVATION_COLORS: Record<InventoryChange, string> = {
  discovered: 'green',
  updated: 'green',
  moved: 'blue',
  removed: 'gray',
  replaced: 'violet',
  unchanged: 'gray',
  unreadable: 'orange',
};

/** The reason a badge already says. The provider's no-data marker reason is not for people either. */
const REASON_OF_OUTCOME: Partial<Record<FileResult['outcome'], string>> = { missing_tags: 'missing_tags', no_data: 'tag_no_data' };

export interface FileRowProps {
  row: ListRow;
  variant: 'console' | 'job';
  kind?: JobKind;
  missing?: MissingTag;
  selected: boolean;
  /** The one row of the list that Tab reaches. Its controls are tabbable, the others are reached with the arrow keys. */
  tabbable: boolean;
  onToggle: (key: string, shiftKey: boolean) => void;
  onView: (row: ListRow, editField?: MissingTag) => void;
  onCopyPath: (path: string) => void;
}

export const FileRow = memo(function FileRow({ row, variant, kind, missing, selected, tabbable, onToggle, onView, onCopyPath }: FileRowProps) {
  const { t } = useTranslation();
  const path = rowPath(row);
  const { name } = splitFilePath(path);
  const state = rowState(row);
  const tombstone = isTombstone(row);
  const selectable = isSelectable(row);
  const run = variant === 'job' && row.result !== null ? <RunZone result={row.result} kind={kind ?? 'scan'} /> : null;
  const [element, animate] = useAnimate<HTMLDivElement>();
  const reduced = useReducedUiMotion();
  const signature = JSON.stringify([row.current?.revision, row.current?.availability, path, row.result?.status,
    row.result?.reason, row.result?.actual_path, row.result?.updated_fields]);
  const previous = useRef(signature);
  useLayoutEffect(() => {
    const changed = previous.current !== signature;
    previous.current = signature;
    const node = element.current;
    if (node === null || !changed || reduced) return;
    const animation = animate(node, { '--row-highlight': ['85%', '0%'] }, uiTransition);
    return () => {
      animation.stop();
      node.style.removeProperty('--row-highlight');
    };
  }, [animate, element, reduced, signature]);

  const checkbox = (
    <Checkbox
      className={classes.check}
      checked={selected}
      disabled={!selectable}
      tabIndex={tabbable ? 0 : -1}
      onChange={() => undefined}
      onClick={(event) => onToggle(row.key, event.shiftKey)}
      aria-label={selectable ? t('files.selectFile', { name }) : t('fileList.noLongerAvailable', { name })}
    />
  );
  const copyButton = (
    <Tooltip label={t('fileList.copyPath', { name })} withArrow>
      <ActionIcon
        className={classes.copy}
        variant="subtle"
        color="gray"
        size="sm"
        tabIndex={tabbable ? 0 : -1}
        aria-label={t('fileList.copyPath', { name })}
        onClick={() => onCopyPath(path)}
      >
        <IconCopy size={14} aria-hidden />
      </ActionIcon>
    </Tooltip>
  );

  if (tombstone) {
    const attachment = state === 'unidentified' && isAttachmentRecoveryResult(row.result);
    return (
      <div ref={element} className={classes.row} data-variant={variant} data-tombstone data-state={state}>
        {attachment ? null : checkbox}
        <div className={classes.main}>
          <span className={classes.tombstoneName}>
            {attachment ? <IconFileText size={16} aria-hidden /> : <IconFileOff size={16} aria-hidden />}
            <UnstyledButton
              className={classes.name}
              data-view-key={row.key}
              tabIndex={tabbable ? 0 : -1}
              title={path}
              aria-label={t('fileList.openRecord', { name })}
              onClick={() => onView(row)}
            >
              {name}
            </UnstyledButton>
            {state === 'unidentified' ? null : (
              <Badge variant="outline" color="gray" size="sm">
                {state === 'replaced' ? t('fileList.replaced') : t('fileList.deleted')}
              </Badge>
            )}
          </span>
          <span className={classes.pathLine}>
            <span className={classes.path}>{path}</span>
            {copyButton}
          </span>
        </div>
        {run}
      </div>
    );
  }

  return (
    <div ref={element} className={classes.row} data-variant={variant} data-selected={selected || undefined} data-state={state}>
      {checkbox}
      <CurrentFile row={row} path={path} name={name} missing={missing} tabbable={tabbable} onView={onView} copyButton={copyButton} linkAlbum={variant === 'console'} />
      {run}
    </div>
  );
});

interface CurrentFileProps extends Pick<FileRowProps, 'row' | 'missing' | 'tabbable' | 'onView'> {
  path: string;
  name: string;
  copyButton: ReactNode;
  linkAlbum: boolean;
}

function CurrentFile({ row, path, name, missing, tabbable, onView, copyButton, linkAlbum }: CurrentFileProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const media = row.current?.media ?? null;
  const title = media?.title || name;
  const album = media?.album?.trim() ?? '';
  const numbers = media?.track == null
    ? ''
    : media.disc == null
      ? String(media.track)
      : `${media.disc}-${String(media.track).padStart(2, '0')}`;
  const unreadable = row.current?.availability === 'unreadable';
  const lyrics = media?.lyrics_bytes ?? 0;
  const unverifiedLyrics = media?.lyrics_unknown === true;

  return (
    <>
      <div className={classes.main}>
        <div className={classes.nameLine}>
          <UnstyledButton
            className={classes.name}
            data-view-key={row.key}
            tabIndex={tabbable ? 0 : -1}
            title={path}
            aria-label={t('viewer.open', { name })}
            onClick={() => onView(row)}
          >
            {title}
          </UnstyledButton>
          {missing && !unreadable && (
            <UnstyledButton className={classes.editMissing} tabIndex={tabbable ? 0 : -1} onClick={() => onView(row, missing)}>
              <IconEdit size={14} aria-hidden />
              {t('tagging.editField', { field: selectedTagFieldLabel(t, missing) })}
              <VisuallyHidden> · {name}</VisuallyHidden>
            </UnstyledButton>
          )}
        </div>
        <span className={classes.pathLine}>
          <span className={classes.path}>{path}</span>
          {copyButton}
        </span>
        {unreadable ? <span className={classes.unreadable}>{t('fileList.cantRead')}</span> : null}
      </div>
      <div className={classes.meta}>
        {media === null ? (
          <span>{t('files.noTags')}</span>
        ) : (
          <>
            {media.artist ? <span className={classes.metaPrimary}>{media.artist}</span> : null}
            {album !== '' || media.date ? (
              <span>
                {linkAlbum && album !== '' && row.fileId !== null ? (
                  <LibraryAlbumLink trackId={row.fileId} className={classes.albumLink} tabIndex={tabbable ? 0 : -1}>{album}</LibraryAlbumLink>
                ) : album}
                {media.date ? `${album === '' ? '' : ' · '}${media.date}` : null}
              </span>
            ) : null}
          </>
        )}
      </div>
      <div className={classes.numbers}>{numbers}</div>
      <div className={classes.flags}>
        {media?.has_cover ? (
          <span className={classes.flagIcon} title={t('files.cover')}>
            <IconPhoto size={14} aria-hidden />
            <VisuallyHidden>{t('files.cover')}</VisuallyHidden>
          </span>
        ) : null}
        {lyrics > 0 ? (
          <span className={classes.flagIcon} title={t('files.lyrics', { size: format.bytes(lyrics) })}>
            <IconFileText size={14} aria-hidden />
            <VisuallyHidden>{t('files.lyrics', { size: format.bytes(lyrics) })}</VisuallyHidden>
          </span>
        ) : null}
        {unverifiedLyrics ? (
          <span className={classes.flagIcon} title={t('files.lyricsUnknown')}>
            <IconAlertCircle size={14} aria-hidden />
            <VisuallyHidden>{t('files.lyricsUnknown')}</VisuallyHidden>
          </span>
        ) : null}
      </div>
    </>
  );
}

export function RunZone({ result, kind, block = false, showOutputs = true }: { result: FileResult; kind: JobKind; block?: boolean; showOutputs?: boolean }) {
  const { t } = useTranslation();
  const original = splitFilePath(result.path);
  const current = splitFilePath(result.actual_path === '' ? result.path : result.actual_path);
  const previousName = current.name === original.name ? null : original.name;
  const folderChanged = result.actual_path !== '' && current.directory !== original.directory;
  const folderText = (directory: string) => (directory === '' ? t('directoryPicker.root') : `/${directory}`);
  const tagResultField = (field: string) => (field === 'artwork' ? t('tagging.artwork') : t(`refinement.fields.${field}`));
  const reasonLabels = new Set(resultReasons(result)
    .filter((reason) => reason !== REASON_OF_OUTCOME[result.outcome])
    .map((reason) => reasonLabel(t, reason)));

  return (
    <div className={classes.run} data-block={block || undefined} data-outcome={result.outcome}>
      <span className={classes.runCaption}>{t('fileList.thisRun')}</span>
      <Badge variant="light" color={OUTCOME_COLORS[result.outcome]} size="sm"
        classNames={{ root: classes.resultBadge, label: classes.resultBadgeLabel }}>
        {outcomeLabel(t, kind, result.outcome)}
      </Badge>
      {[...reasonLabels].map((label) => <span className={classes.reason} key={label}>{label}</span>)}
      {previousName === null ? null : (
        <span className={classes.renamed} title={result.path}>
          <IconArrowBackUp size={14} aria-hidden />
          <span>{t('files.previousName', { name: previousName })}</span>
        </span>
      )}
      {folderChanged ? (
        <>
          <span className={classes.folderChange} title={original.directory}>
            <span className={classes.folderLabel}>{t('files.oldFolder')}</span>
            <span className={classes.folderPath}>{folderText(original.directory)}</span>
          </span>
          <span className={classes.folderChange} title={current.directory}>
            <span className={classes.folderLabel}>{t('files.newFolder')}</span>
            <span className={classes.folderPath}>{folderText(current.directory)}</span>
          </span>
        </>
      ) : null}
      {showOutputs && result.links.map((link) => (
        <span key={link} className={classes.folderChange} title={link}>
          <span className={classes.folderLabel}>{t('files.linkedAs')}</span>
          <span className={classes.folderPath}>{`/${link}`}</span>
        </span>
      ))}
      {showOutputs && (result.copies ?? []).map((copy) => (
        <span key={copy} className={classes.folderChange} title={copy}>
          <span className={classes.folderLabel}>{t('diagnostics.copies')}</span>
          <span className={classes.folderPath}>{`/${copy}`}</span>
        </span>
      ))}
      {kind === 'tag' && result.updated_fields.length > 0 ? (
        <span className={classes.muted}>
          {t('files.updatedFields')}
          {' · '}
          {result.updated_fields.map(tagResultField).join(', ')}
        </span>
      ) : null}
      {result.missing.length > 0 ? (
        <span className={classes.fields}>
          {kind === 'tag' ? <span className={classes.muted}>{t('files.remainingFields')}</span> : null}
          {result.missing.map((field) => (
            <span key={field} className={classes.field}>
              {kind === 'tag' ? tagResultField(field) : t('files.missingField', { field: tagFieldLabel(t, field) })}
            </span>
          ))}
        </span>
      ) : null}
    </div>
  );
}
