import { ActionIcon, Button, FileButton, Text } from '@mantine/core';
import { IconArrowBackUp, IconLock, IconLockOpen, IconPhotoSearch, IconPhotoUp, IconTrash } from '@tabler/icons-react';
import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { CoverSearch } from './CoverSearch';
import { coverMime, MAX_COVER_BYTES, type FileDraft } from './fileDraft';
import { useEditorApi } from './queries';
import type { EditorFile } from './types';
import classes from './Cover.module.css';

function baseName(path: string): string {
  return path.slice(path.lastIndexOf('/') + 1);
}

type CoverProblem = 'type' | 'size' | 'read';

const PNG_SIGNATURE = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

/** Reads a local image as base64 without a prefix. Only JPEG and PNG up to the server limit are accepted. */
async function readCover(image: File): Promise<{ base64: string } | { problem: CoverProblem }> {
  if (image.size > MAX_COVER_BYTES) return { problem: 'size' };
  try {
    const head = new Uint8Array(await image.slice(0, 8).arrayBuffer());
    const jpeg = head[0] === 0xff && head[1] === 0xd8 && head[2] === 0xff;
    const png = PNG_SIGNATURE.every((byte, index) => head[index] === byte);
    if (!jpeg && !png) return { problem: 'type' };
    const dataUrl = await new Promise<string>((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result));
      reader.onerror = () => reject(reader.error);
      reader.readAsDataURL(image);
    });
    return { base64: dataUrl.slice(dataUrl.indexOf(',') + 1) };
  } catch {
    return { problem: 'read' };
  }
}

export interface LockToggleProps {
  /** The name of the field or cover, as the user reads it. */
  label: string;
  locked: boolean;
  pending: boolean;
  disabled: boolean;
  onToggle: () => void;
}

/** Locks one field against online imports and automatic tasks. The change is saved at once. */
export function LockToggle({ label, locked, pending, disabled, onToggle }: LockToggleProps) {
  const { t } = useTranslation();
  const name = t(locked ? 'fileEdit.unlockField' : 'fileEdit.lockField', { field: label });
  return (
    <ActionIcon
      variant={locked ? 'light' : 'subtle'}
      color={locked ? undefined : 'gray'}
      aria-label={name}
      aria-pressed={locked}
      title={`${name}. ${t('onlineMatch.lockTiming')} ${t('fileEdit.lockHint')}`}
      loading={pending}
      disabled={disabled}
      onClick={onToggle}
    >
      {locked ? <IconLock size={16} aria-hidden /> : <IconLockOpen size={16} aria-hidden />}
    </ActionIcon>
  );
}

interface CoverEditorProps {
  file: EditorFile;
  draft: FileDraft;
  /** The unsaved cover. Base64 replaces the cover, the empty string removes it, undefined keeps it. */
  cover: string | undefined;
  disabled: boolean;
  lock: Omit<LockToggleProps, 'label'>;
  onReading: (reading: boolean) => void;
  onReplace: (base64: string) => void;
  onRemove: () => void;
  onRestore: () => void;
}

/** Shows the cover the file will have and lets the user replace, remove or restore it. */
export function CoverEditor({ file, draft, cover, disabled, lock, onReading, onReplace, onRemove, onRestore }: CoverEditorProps) {
  const { t } = useTranslation();
  const api = useEditorApi();
  const [failed, setFailed] = useState(false);
  const [problem, setProblem] = useState<CoverProblem | null>(null);
  const [reading, setReading] = useState(false);
  const [searching, setSearching] = useState(false);
  const storedUrl = api.refinementCoverUrl(file.file_id, file.revision);
  const label = t('fileEdit.cover');
  const replaced = cover !== undefined && cover !== '';
  const removed = cover === '';
  const hasFront = file.has_front_cover ?? file.has_cover;
  const empty = t(!removed && (file.front_cover_unavailable || failed) ? 'fileEdit.coverUnavailable' : 'fileEdit.noCover');
  const shown = replaced
    ? `data:${coverMime(cover) ?? 'image/jpeg'};base64,${cover}`
    : removed || !file.has_cover || file.front_cover_unavailable || failed
      ? null
      : storedUrl;

  useEffect(() => setFailed(false), [storedUrl]);

  async function choose(image: File | null) {
    if (image === null) return;
    onReading(true);
    setReading(true);
    const result = await readCover(image);
    setReading(false);
    onReading(false);
    if ('problem' in result) {
      setProblem(result.problem);
      return;
    }
    setProblem(null);
    onReplace(result.base64);
  }

  return (
    <section className={classes.editor} aria-label={label} data-changed={cover === undefined ? undefined : true}>
      {shown === null ? (
        <div className={classes.empty} role="img" aria-label={empty}>
          {empty}
        </div>
      ) : (
        <img
          className={classes.cover}
          src={shown}
          alt={t(replaced ? 'fileEdit.newCoverOf' : 'fileEdit.coverOf', { name: baseName(file.path) })}
          onError={replaced ? undefined : () => setFailed(true)}
        />
      )}
      <div className={classes.side}>
        <div className={classes.heading}>
          <Text size="sm" fw={500}>{!hasFront && shown && !replaced ? t('fileEdit.fallbackCover') : label}</Text>
          <LockToggle label={label} {...lock} />
        </div>
        {cover === undefined ? null : (
          <Text size="xs" className={classes.state}>
            {removed ? t('fileEdit.coverWillBeRemoved') : t('fileEdit.coverWillBeReplaced')}
          </Text>
        )}
        <div className={classes.actions}>
          <FileButton accept="image/jpeg,image/png" onChange={(image) => void choose(image)} disabled={disabled}>
            {(props) => (
              <Button {...props} size="compact-sm" variant="default" loading={reading} leftSection={<IconPhotoUp size={14} aria-hidden />}>
                {t('fileEdit.coverReplace')}
              </Button>
            )}
          </FileButton>
          <Button
            size="compact-sm"
            variant="light"
            leftSection={<IconPhotoSearch size={14} aria-hidden />}
            disabled={disabled || lock.locked}
            aria-expanded={searching && !lock.locked}
            onClick={() => setSearching(!searching)}
          >
            {t('onlineMatch.findCover')}
          </Button>
          {removed || (!replaced && !hasFront) ? null : (
            <Button size="compact-sm" variant="subtle" color="red" disabled={disabled} leftSection={<IconTrash size={14} aria-hidden />} onClick={onRemove}>
              {t('fileEdit.coverRemove')}
            </Button>
          )}
          {cover === undefined ? null : (
            <Button size="compact-sm" variant="subtle" color="gray" disabled={disabled} leftSection={<IconArrowBackUp size={14} aria-hidden />} onClick={onRestore}>
              {t('fileEdit.coverRestore')}
            </Button>
          )}
        </div>
        {lock.locked && <Text size="xs" fw={500}>{t('onlineMatch.coverLocked')}</Text>}
        <Text size="xs" c={problem === null ? 'dimmed' : 'red'} role={problem === null ? undefined : 'alert'}>
          {problem === null ? t('fileEdit.coverHint') : t(`fileEdit.coverProblem.${problem}`)}
        </Text>
      </div>
      {searching && !lock.locked && (
        <CoverSearch
          file={file}
          draft={draft}
          disabled={disabled}
          onReplace={(base64) => {
            setProblem(null);
            onReplace(base64);
            setSearching(false);
          }}
        />
      )}
    </section>
  );
}
