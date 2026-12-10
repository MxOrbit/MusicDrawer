import { ActionIcon, Badge, Group, Text, TextInput, Textarea } from '@mantine/core';
import { IconArrowBackUp, IconEraser } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import type { EditField } from '../../api/refinement';
import type { FieldEdit } from './edits';
import { parsePositiveInteger, type FieldKind } from './fields';
import classes from './FieldInput.module.css';

/** Turns typed text into an edit. Returns undefined for text a number field cannot accept. */
export function editFromText(kind: FieldKind, text: string): FieldEdit | undefined {
  if (text.trim() === '') {
    return { kind: 'clear' };
  }
  if (kind !== 'number') {
    return { kind: 'set', value: text };
  }
  const value = parsePositiveInteger(text);
  return value === null ? undefined : { kind: 'set', value };
}

interface FieldInputProps {
  field: EditField;
  kind: FieldKind;
  /** The text shown. Blank when the files disagree. */
  text: string;
  mixed: boolean;
  /** How the pending edit changes the field, or null when it is untouched. */
  change: FieldEdit['kind'] | 'mixed' | null;
  /** What the file stores now, shown while an edit is pending. */
  stored: string | null;
  /** Size of lyrics that exist in the file but were not sent to the browser. */
  hiddenLyricsBytes?: string | null;
  onEdit: (edit: FieldEdit) => void;
  onClear: () => void;
  onUndo: () => void;
}

export function FieldInput({ field, kind, text, mixed, change, stored, hiddenLyricsBytes, onEdit, onClear, onUndo }: FieldInputProps) {
  const { t } = useTranslation();
  const label = t(`refinement.fields.${field}`);
  const placeholder = mixed
    ? t('refinement.mixedValues')
    : hiddenLyricsBytes
      ? t('refinement.lyricsKept', { size: hiddenLyricsBytes })
      : t('refinement.empty');

  function handleText(next: string) {
    const edit = editFromText(kind, next);
    if (edit !== undefined) {
      onEdit(edit);
    }
  }

  const description =
    change === null ? undefined : (
      <span>
        {change === 'clear' ? t('refinement.willBeRemoved') : t('refinement.edited')}
        {change !== 'mixed' && stored !== null ? ` · ${t('refinement.was', { value: stored })}` : null}
      </span>
    );

  return (
    <div className={classes.field} data-changed={change !== null || undefined}>
      {kind === 'multiline' ? (
        <Textarea
          label={label}
          value={text}
          placeholder={placeholder}
          autosize
          minRows={3}
          maxRows={10}
          onChange={(event) => handleText(event.currentTarget.value)}
          description={description}
        />
      ) : (
        <TextInput
          label={label}
          value={text}
          placeholder={placeholder}
          inputMode={kind === 'number' ? 'numeric' : undefined}
          onChange={(event) => handleText(event.currentTarget.value)}
          description={description}
        />
      )}
      <Group gap={4} className={classes.actions}>
        {change === 'clear' ? (
          <Badge variant="light" color="red" size="sm">
            {t('refinement.removed')}
          </Badge>
        ) : null}
        <ActionIcon
          variant="subtle"
          color="gray"
          aria-label={t('refinement.clearField', { field: label })}
          title={t('refinement.clearField', { field: label })}
          onClick={onClear}
        >
          <IconEraser size={16} aria-hidden />
        </ActionIcon>
        <ActionIcon
          variant="subtle"
          color="gray"
          disabled={change === null}
          aria-label={t('refinement.undoField', { field: label })}
          title={t('refinement.undoField', { field: label })}
          onClick={onUndo}
        >
          <IconArrowBackUp size={16} aria-hidden />
        </ActionIcon>
      </Group>
      {mixed ? (
        <Text size="xs" c="dimmed" className={classes.note}>
          {t('refinement.mixedNote')}
        </Text>
      ) : null}
    </div>
  );
}
