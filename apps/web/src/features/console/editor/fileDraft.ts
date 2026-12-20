import { fieldKind, parseValue, storedValue, withValue, displayText, type FieldError } from './fields';
import type { EditableTags, EditorFile, EditField, LyricEdit, TagPatch } from './types';

/** One unsaved change. A set keeps the text as typed so half-typed IDs stay visible. */
export type FieldEdit = { kind: 'set'; text: string } | { kind: 'clear' };

/**
 * The unsaved changes of one file. A field without an entry keeps the stored value. `cover` is a standard
 * base64 JPEG or PNG without a data URL prefix, or the empty string to remove the cover. Without it the cover is kept.
 */
export type FileDraft = Partial<Record<EditField, FieldEdit>> & { cover?: string; lyric_edits?: LyricEdit[] };

/** The largest cover the server accepts, the same limit as its `COVER_BYTES`. */
export const MAX_COVER_BYTES = 5 * 1024 * 1024;

/** Whether the file stores something for the field. Lyrics may exist only as a size the server did not send. */
export function hasStored(file: EditorFile, field: EditField): boolean {
  if (field === 'lyrics' && (file.lyrics_bytes ?? 0) > 0) {
    return true;
  }
  return storedValue(file.tags, field) !== null;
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

/** Replaces the cover with a new image, as base64 without a prefix. */
export function setCover(draft: FileDraft, base64: string): FileDraft {
  return { ...draft, cover: base64 };
}

/** Removes the cover. A file without a cover only drops a pending replacement. */
export function removeCover(file: EditorFile, draft: FileDraft): FileDraft {
  return (file.has_front_cover ?? file.has_cover) ? { ...draft, cover: '' } : undoCover(draft);
}

/** Keeps the cover stored in the file. */
export function undoCover(draft: FileDraft): FileDraft {
  const next = { ...draft };
  delete next.cover;
  return next;
}

/** Replaces the pending lyric changes. An empty list keeps every lyric version as stored. */
export function withLyricEdits(draft: FileDraft, edits: LyricEdit[]): FileDraft {
  const next = { ...draft };
  delete next.lyric_edits;
  return edits.length === 0 ? next : { ...next, lyric_edits: edits };
}

/** The image type of a base64 cover, read from its first bytes. Null for anything but JPEG and PNG. */
export function coverMime(base64: string): 'image/jpeg' | 'image/png' | null {
  if (base64.startsWith('/9j/')) return 'image/jpeg';
  if (base64.startsWith('iVBORw0KGgo')) return 'image/png';
  return null;
}

export function isDirty(draft: FileDraft): boolean {
  return changeCount(draft) > 0;
}

/** Tag fields with an unsaved change, without the cover and the lyric versions. */
export function changedFields(draft: FileDraft): EditField[] {
  return (Object.keys(draft) as (keyof FileDraft)[]).filter((key): key is EditField => key !== 'cover' && key !== 'lyric_edits');
}

/** Changed fields, the cover and each lyric change count once. */
export function changeCount(draft: FileDraft): number {
  return changedFields(draft).length + (draft.cover === undefined ? 0 : 1) + (draft.lyric_edits?.length ?? 0);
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
  if (Object.keys(set).length === 0 && clear.length === 0 && draft.cover === undefined && draft.lyric_edits === undefined) {
    return null;
  }
  return {
    set,
    clear,
    ...(draft.cover === undefined ? {} : { cover: draft.cover }),
    ...(draft.lyric_edits === undefined ? {} : { lyric_edits: draft.lyric_edits }),
  };
}

/** What the file stores after a saved patch, shown while the job writes it. */
export function applyPatch(tags: EditableTags, patch: TagPatch): EditableTags {
  const next: EditableTags = { ...tags, ...patch.set };
  for (const field of patch.clear ?? []) {
    Object.assign(next, { [field]: fieldKind(field) === 'number' ? null : '' });
  }
  return next;
}
