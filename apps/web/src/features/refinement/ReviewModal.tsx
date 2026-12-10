import { Alert, Button, Checkbox, Group, Modal, ScrollArea, Stack, Text } from '@mantine/core';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import type { EditField, RefinementFile, RefinementEdit } from '../../api/refinement';
import { useFormatters } from '../../i18n/format';
import { errorLabel } from '../jobs/labels';
import { baseName } from '../library/paths';
import { changedFields, normalizedValue, toRefinementEdit, type FileEdits } from './edits';
import { FILE_FIELDS, tagValue } from './fields';
import classes from './ReviewModal.module.css';

export interface ReviewedFile {
  file: RefinementFile;
  edits: FileEdits;
}

interface ReviewModalProps {
  opened: boolean;
  files: readonly ReviewedFile[];
  saving: boolean;
  error: Error | null;
  onClose: () => void;
  onSave: (files: RefinementEdit[]) => void;
}

export function ReviewModal({ opened, files, saving, error, onClose, onSave }: ReviewModalProps) {
  const { t } = useTranslation();
  return (
    <Modal
      opened={opened}
      onClose={onClose}
      title={t('refinement.reviewTitle')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      size="xl"
      centered
    >
      {opened ? <ReviewBody files={files} saving={saving} error={error} onClose={onClose} onSave={onSave} /> : null}
    </Modal>
  );
}

function ReviewBody({ files, saving, error, onClose, onSave }: Omit<ReviewModalProps, 'opened'>) {
  const { t } = useTranslation();
  const format = useFormatters();
  const [skipped, setSkipped] = useState<ReadonlySet<string>>(new Set());
  const included = files.filter(({ file }) => !skipped.has(file.path));

  function toggle(path: string) {
    setSkipped((current) => {
      const next = new Set(current);
      if (!next.delete(path)) {
        next.add(path);
      }
      return next;
    });
  }

  function describe(file: RefinementFile, edits: FileEdits, field: EditField): string {
    const edit = edits[field];
    const stored = tagValue(file.tags, field);
    const lyricsSize = (value: string | number) => format.bytes(new Blob([String(value)]).size);
    const storedLyricsBytes = file.lyrics_bytes ?? 0;
    const before =
      field === 'lyrics'
        ? stored !== null
          ? lyricsSize(stored)
          : storedLyricsBytes > 0
            ? format.bytes(storedLyricsBytes)
            : t('refinement.empty')
        : stored === null
          ? t('refinement.empty')
          : String(stored);
    const after =
      edit?.kind !== 'set'
        ? t('refinement.removed')
        : field === 'lyrics'
          ? lyricsSize(edit.value)
          : String(normalizedValue(field, edit.value));
    return `${before} → ${after}`;
  }

  function save() {
    const patches = included.flatMap(({ file, edits }) => toRefinementEdit(file, edits) ?? []);
    onSave(patches);
  }

  return (
    <Stack gap="md">
      <Text size="sm">{t('refinement.reviewHint')}</Text>
      <ScrollArea.Autosize mah="min(55vh, 28rem)" type="auto">
        <ul className={classes.list} aria-label={t('refinement.changedFiles')}>
          {files.map(({ file, edits }) => (
            <li key={file.path} className={classes.entry}>
              <Checkbox
                checked={!skipped.has(file.path)}
                onChange={() => toggle(file.path)}
                aria-label={t('refinement.saveFile', { name: baseName(file.path) })}
                label={
                  <span className={classes.name} title={file.path}>
                    {baseName(file.path)}
                  </span>
                }
              />
              <dl className={classes.changes}>
                {FILE_FIELDS.filter(({ field }) => changedFields(edits).includes(field)).map(({ field }) => (
                  <div key={field}>
                    <dt>{t(`refinement.fields.${field}`)}</dt>
                    <dd>{describe(file, edits, field)}</dd>
                  </div>
                ))}
              </dl>
            </li>
          ))}
        </ul>
      </ScrollArea.Autosize>

      {error === null ? null : (
        <Alert color="red" role="alert">
          {error instanceof ApiError ? errorLabel(t, error) : t('refinement.saveFailed')}
        </Alert>
      )}

      <Group justify="space-between">
        <Text size="sm" c="dimmed">
          {t('refinement.reviewNote')}
        </Text>
        <Group gap="xs">
          <Button variant="default" onClick={onClose}>
            {t('refinement.keepEditing')}
          </Button>
          <Button loading={saving} disabled={included.length === 0} onClick={save}>
            {t('refinement.saveFiles', { count: included.length })}
          </Button>
        </Group>
      </Group>
    </Stack>
  );
}
