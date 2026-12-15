/** Every tag the server accepts in a folder or file name template. */
export const ARCHIVE_FIELDS = ['artist', 'album_artist', 'album', 'date', 'disc', 'track', 'title'] as const;

/** Every tag the server accepts in an album folder template. */
export const ALBUM_FOLDER_FIELDS = ['album_artist', 'album', 'date'] as const;

/** The longest name, in bytes, the server accepts for one folder. */
const MAX_FOLDER_NAME_BYTES = 255;

export type ArchiveTemplateError =
  | { code: 'empty' }
  | { code: 'unbalanced' }
  | { code: 'pathSeparator' }
  | { code: 'unsafeCharacter' }
  | { code: 'invalidFolder' }
  | { code: 'tooLong' }
  | { code: 'unknownField'; field: string };

const PLACEHOLDER_PATTERN = /\{([^{}]*)\}/g;
const UNSAFE_CHARACTERS = /[\u0000-\u001f\u007f:*?"<>|]/;

function validateComponent(
  component: string,
  onEmpty: ArchiveTemplateError,
  fields: readonly string[],
): ArchiveTemplateError | null {
  if (/^[\s.]*$/.test(component)) {
    return onEmpty;
  }
  if (UNSAFE_CHARACTERS.test(component)) {
    return { code: 'unsafeCharacter' };
  }
  for (const match of component.matchAll(PLACEHOLDER_PATTERN)) {
    const field = match[1] ?? '';
    if (!fields.includes(field)) {
      return { code: 'unknownField', field: `{${field}}` };
    }
  }
  return /[{}]/.test(component.replace(PLACEHOLDER_PATTERN, '')) ? { code: 'unbalanced' } : null;
}

/** Counts the bytes the fixed text of a folder name needs. A field value only adds to it. */
function literalByteLength(component: string): number {
  const literal = component.replace(PLACEHOLDER_PATTERN, '').replace(/^[\s.]+|[\s.]+$/g, '');
  return new TextEncoder().encode(literal).length;
}

/** Checks a slash-separated folder template. Only the listed fields are accepted. */
export function validateFolderTemplate(template: string, fields: readonly string[] = ARCHIVE_FIELDS): ArchiveTemplateError | null {
  if (template.includes('\\')) {
    return { code: 'pathSeparator' };
  }
  for (const component of template.split('/')) {
    const error = validateComponent(component, template.trim() === '' ? { code: 'empty' } : { code: 'invalidFolder' }, fields);
    if (error !== null) {
      return error;
    }
    if (literalByteLength(component) > MAX_FOLDER_NAME_BYTES) {
      return { code: 'tooLong' };
    }
  }
  return null;
}

export function validateFilenameTemplate(template: string): ArchiveTemplateError | null {
  if (/[/\\]/.test(template)) {
    return { code: 'pathSeparator' };
  }
  return validateComponent(template, { code: 'empty' }, ARCHIVE_FIELDS);
}
