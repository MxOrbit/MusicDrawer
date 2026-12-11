import { fieldKind, parseValue, storedValue, withValue, displayText, type FieldError } from './fields';
import type { EditableTags, EditorFile, EditField, TagPatch } from './types';

/** One unsaved change. A set keeps the text as typed so half-typed IDs stay visible. */
export type FieldEdit = { kind: 'set'; text: string } | { kind: 'clear' };

/** The unsaved changes of one file. A field without an entry keeps the stored value. */
export type FileDraft = Partial<Record<EditField, FieldEdit>>;

/** Whether the file stores something for the field. Lyrics may exist only as a size the server did not send. */
export function hasStored(file: EditorFile, field: EditField): boolean {
  if (field === 'lyrics' && (file.lyrics_bytes ?? 0) > 0) {
    return true;
  }
  return storedValue(file.tags, field) !== null;
}

/** Lyrics that exist in the file while the server did not send their text. */
export function hasHiddenLyrics(file: EditorFile): boolean {
  return storedValue(file.tags, 'lyrics') === null && (file.lyrics_bytes ?? 0) > 0;
}

/** Records typed text. Text that restores the stored value drops the change. Blank text removes the value. */
export function typeValue(file: EditorFile, draft: FileDraft, field: EditField, text: string): FileDraft {
  const next = { ...draft };
  delete next[field];
  if (text.trim() === '') {
    return hasStored(file, field) ? { ...next, [field]: { kind: 'clear' } } : next;
  }
  const stored = storedValue(file.tags, field);
  const parsed = parseValue(field, text);
  if (parsed.error === undefined && stored !== null && parsed.value === stored) {
    return next;
  }
  return { ...next, [field]: { kind: 'set', text } };
}

export function clearValue(file: EditorFile, draft: FileDraft, field: EditField): FileDraft {
  const next = { ...draft };
  delete next[field];
  return hasStored(file, field) ? { ...next, [field]: { kind: 'clear' } } : next;
}

export function undoValue(draft: FileDraft, field: EditField): FileDraft {
  const next = { ...draft };
  delete next[field];
  return next;
}

export function isDirty(draft: FileDraft): boolean {
  return Object.keys(draft).length > 0;
}

export function changedFields(draft: FileDraft): EditField[] {
  return Object.keys(draft) as EditField[];
}

/** The text an input shows for the field. */
export function shownText(file: EditorFile, draft: FileDraft, field: EditField): string {
  const edit = draft[field];
  if (edit === undefined) {
    return displayText(storedValue(file.tags, field));
  }
  return edit.kind === 'clear' ? '' : edit.text;
}

/** The problems that block saving, per field. */
export function draftErrors(draft: FileDraft): Partial<Record<EditField, FieldError>> {
  const errors: Partial<Record<EditField, FieldError>> = {};
  for (const field of changedFields(draft)) {
    const edit = draft[field];
    if (edit?.kind === 'set') {
      const { error } = parseValue(field, edit.text);
      if (error !== undefined) {
        errors[field] = error;
      }
    }
  }
  return errors;
}

/** The patch of the draft, or null when there is nothing valid to send. */
export function draftPatch(draft: FileDraft): TagPatch | null {
  let set: EditableTags = {};
  const clear: EditField[] = [];
  for (const field of changedFields(draft)) {
    const edit = draft[field];
    if (edit?.kind === 'clear') {
      clear.push(field);
    } else if (edit?.kind === 'set') {
      const parsed = parseValue(field, edit.text);
      if (parsed.error !== undefined) {
        return null;
      }
      set = withValue(set, field, parsed.value);
    }
  }
  return Object.keys(set).length === 0 && clear.length === 0 ? null : { set, clear };
}

/** What the file stores after a saved patch, shown while the job writes it. */
export function applyPatch(tags: EditableTags, patch: TagPatch): EditableTags {
  const next: EditableTags = { ...tags, ...patch.set };
  for (const field of patch.clear) {
    Object.assign(next, { [field]: fieldKind(field) === 'number' ? null : '' });
  }
  return next;
}
