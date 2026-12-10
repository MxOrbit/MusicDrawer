import type { EditableTags, EditField, RefinementEdit, RefinementFile } from '../../api/refinement';
import { tagValue, withTagValue, type TagValue } from './fields';

export type FieldEdit = { kind: 'set'; value: TagValue } | { kind: 'clear' };

/** The unsaved changes of one file. A field without an entry keeps the value stored in the file. */
export type FileEdits = Partial<Record<EditField, FieldEdit>>;

export type EditsByPath = Readonly<Record<string, FileEdits>>;

/** Text fields ignore surrounding spaces. Lyrics keep them. */
export function normalizedValue(field: EditField, value: TagValue): TagValue {
  return typeof value === 'string' && field !== 'lyrics' ? value.trim() : value;
}

/** Whether the file stores something for the field, including lyrics the server reports only by size. */
export function hasStoredValue(file: RefinementFile, field: EditField): boolean {
  if (field === 'lyrics' && (file.lyrics_bytes ?? 0) > 0) {
    return true;
  }
  return tagValue(file.tags, field) !== null;
}

/** The value the file will have after saving, or null when the field ends up empty. */
export function effectiveValue(file: RefinementFile, edits: FileEdits, field: EditField): TagValue | null {
  const edit = edits[field];
  if (edit === undefined) {
    return tagValue(file.tags, field);
  }
  return edit.kind === 'clear' ? null : edit.value;
}

/** Returns the edits with one field changed. Edits that restore the stored value are dropped. */
export function withEdit(file: RefinementFile, edits: FileEdits, field: EditField, edit: FieldEdit | null): FileEdits {
  const next = { ...edits };
  delete next[field];
  if (edit === null) {
    return next;
  }
  if (edit.kind === 'clear') {
    return hasStoredValue(file, field) ? { ...next, [field]: edit } : next;
  }
  if (typeof edit.value === 'string' && edit.value.trim() === '') {
    return hasStoredValue(file, field) ? { ...next, [field]: { kind: 'clear' } } : next;
  }
  return edit.value === tagValue(file.tags, field) ? next : { ...next, [field]: edit };
}

export function isChanged(edits: FileEdits | undefined): boolean {
  return edits !== undefined && Object.keys(edits).length > 0;
}

export function changedFields(edits: FileEdits): EditField[] {
  return Object.keys(edits) as EditField[];
}

/** Builds the patch of one file with only the changed values, or null when nothing changed. */
export function toRefinementEdit(file: RefinementFile, edits: FileEdits): RefinementEdit | null {
  let set: EditableTags = {};
  const clear: EditField[] = [];
  for (const field of changedFields(edits)) {
    const edit = edits[field];
    if (edit?.kind === 'set') {
      const value = normalizedValue(field, edit.value);
      if (value !== tagValue(file.tags, field)) {
        set = withTagValue(set, field, value);
      }
    } else if (edit?.kind === 'clear') {
      clear.push(field);
    }
  }
  const patch: RefinementEdit = { path: file.path, revision: file.revision };
  if (Object.keys(set).length > 0) {
    patch.set = set;
  }
  if (clear.length > 0) {
    patch.clear = clear;
  }
  return patch.set === undefined && patch.clear === undefined ? null : patch;
}

/** Stores the edits of one file, or forgets the file when nothing is left to change. */
export function withFileEdits(edits: EditsByPath, path: string, fileEdits: FileEdits): EditsByPath {
  const next = { ...edits };
  if (isChanged(fileEdits)) {
    next[path] = fileEdits;
  } else {
    delete next[path];
  }
  return next;
}

/** Applies one edit to the same field of several files, skipping files that are not loaded. */
export function editMany(
  files: readonly RefinementFile[],
  edits: EditsByPath,
  field: EditField,
  edit: FieldEdit | null,
): EditsByPath {
  const next: Record<string, FileEdits> = { ...edits };
  for (const file of files) {
    const fields = withEdit(file, edits[file.path] ?? {}, field, edit);
    if (isChanged(fields)) next[file.path] = fields;
    else delete next[file.path];
  }
  return next;
}

/** Returns the value every file agrees on, or undefined when they differ. Null means all are empty. */
export function sharedValue(
  files: readonly RefinementFile[],
  edits: EditsByPath,
  field: EditField,
): TagValue | null | undefined {
  const [first, ...rest] = files.map((file) => effectiveValue(file, edits[file.path] ?? {}, field));
  if (first === undefined) {
    return null;
  }
  return rest.every((value) => value === first) ? first : undefined;
}

/** Summarizes the pending edits of one field across files. Files that differ count as mixed. */
export function sharedChange(
  files: readonly RefinementFile[],
  edits: EditsByPath,
  field: EditField,
): FieldEdit['kind'] | 'mixed' | null {
  const kinds = files.map((file) => edits[file.path]?.[field]?.kind);
  if (kinds.every((kind) => kind === undefined)) {
    return null;
  }
  const [first] = kinds;
  const uniform = first !== undefined && kinds.every((kind) => kind === first);
  return uniform && (first === 'clear' || sharedValue(files, edits, field) !== undefined) ? first : 'mixed';
}
