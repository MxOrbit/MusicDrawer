import { Button, Group, Stack, Text, Title } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { EditField, RefinementFile } from '../../api/refinement';
import { useFormatters } from '../../i18n/format';
import { baseName } from '../library/paths';
import { Cover } from './Cover';
import { effectiveValue, isChanged, type FieldEdit, type FileEdits } from './edits';
import { FieldInput } from './FieldInput';
import classes from './FileForm.module.css';
import { FILE_FIELDS, tagValue } from './fields';

interface FileFormProps {
  file: RefinementFile;
  edits: FileEdits;
  onEdit: (field: EditField, edit: FieldEdit | null) => void;
  onUndoAll: () => void;
}

/** Edits every tag of a single file next to the cover stored in it. */
export function FileForm({ file, edits, onEdit, onUndoAll }: FileFormProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const name = baseName(file.path);

  return (
    <Stack gap="md">
      <Group justify="space-between" align="flex-start" wrap="nowrap">
        <div className={classes.heading}>
          <Title order={3} size="h5" className={classes.name}>
            {name}
          </Title>
          <Text size="xs" c="dimmed" className={classes.path}>{`/${file.path}`}</Text>
        </div>
        <Button size="compact-sm" variant="default" disabled={!isChanged(edits)} onClick={onUndoAll}>
          {t('refinement.undoAll')}
        </Button>
      </Group>

      <div className={classes.layout}>
        <Cover file={file} />
        <div className={classes.fields}>
          {FILE_FIELDS.map(({ field, kind }) => {
            const edit = edits[field];
            const value = effectiveValue(file, edits, field);
            const stored = tagValue(file.tags, field);
            const lyricsBytes = file.lyrics_bytes ?? (stored === null ? 0 : new Blob([String(stored)]).size);
            const hiddenLyrics = field === 'lyrics' && stored === null && lyricsBytes > 0 && edit === undefined;
            return (
              <FieldInput
                key={field}
                field={field}
                kind={kind}
                text={value === null ? '' : String(value)}
                mixed={false}
                change={edit?.kind ?? null}
                stored={field === 'lyrics' ? (lyricsBytes > 0 ? format.bytes(lyricsBytes) : null) : stored === null ? null : String(stored)}
                hiddenLyricsBytes={hiddenLyrics ? format.bytes(lyricsBytes) : null}
                onEdit={(next) => onEdit(field, next)}
                onClear={() => onEdit(field, { kind: 'clear' })}
                onUndo={() => onEdit(field, null)}
              />
            );
          })}
        </div>
      </div>
    </Stack>
  );
}
