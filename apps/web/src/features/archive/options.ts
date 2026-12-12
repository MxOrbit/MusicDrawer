import type { ArchiveOptions } from '../../api/types';

export const ARCHIVE_STORAGE_KEY = 'musicdrawer.archive-options';

export const FOLDER_LAYOUTS = ['artist', 'custom', 'none'] as const;
export type FolderLayout = (typeof FOLDER_LAYOUTS)[number];

/** Every tag the server accepts in a folder or file name template. */
export const ARCHIVE_FIELDS = ['artist', 'album_artist', 'album', 'date', 'disc', 'track', 'title'] as const;

/** The longest name, in bytes, the server accepts for one folder. */
const MAX_FOLDER_NAME_BYTES = 255;

/** The server applies this folder template when a request omits one. */
export const DEFAULT_ARCHIVE_FOLDER_TEMPLATE = '{artist}';

/** The archive form as the user edits it. The API options are derived from it with toArchiveOptions. */
export interface ArchiveForm {
  /** Root-relative destination folder. An empty string is the music root. Null until the user chooses one. */
  destination: string | null;
  layout: FolderLayout;
  customFolders: string;
  renameFiles: boolean;
  filenameTemplate: string;
  includeAlbumTracks: boolean;
}

export const DEFAULT_ARCHIVE_FORM: ArchiveForm = {
  destination: null,
  layout: 'artist',
  customFolders: '{artist}/Singles',
  renameFiles: false,
  filenameTemplate: '{artist} - {title}',
  includeAlbumTracks: false,
};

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

export interface ArchiveFormErrors {
  destination: boolean;
  folders: ArchiveTemplateError | null;
  filename: ArchiveTemplateError | null;
}

export function getArchiveErrors(form: ArchiveForm): ArchiveFormErrors {
  return {
    destination: form.destination === null,
    folders: form.layout === 'custom' ? validateFolderTemplate(form.customFolders) : null,
    filename: form.renameFiles ? validateFilenameTemplate(form.filenameTemplate) : null,
  };
}

export function isArchiveFormValid(form: ArchiveForm): boolean {
  const errors = getArchiveErrors(form);
  return !errors.destination && errors.folders === null && errors.filename === null;
}

/** Converts a valid form to API options. The destination must have been chosen. */
export function toArchiveOptions(form: ArchiveForm & { destination: string }): ArchiveOptions {
  const directoryTemplates: Record<FolderLayout, string> = {
    artist: DEFAULT_ARCHIVE_FOLDER_TEMPLATE,
    custom: form.customFolders,
    none: '',
  };
  return {
    destination: form.destination,
    directory_template: directoryTemplates[form.layout],
    filename_template: form.renameFiles ? form.filenameTemplate : null,
    include_album_tracks: form.includeAlbumTracks,
  };
}

/** Rebuilds the form a saved set of API options was made from. */
export function toArchiveForm(options: ArchiveOptions): ArchiveForm {
  const directoryTemplate = options.directory_template ?? DEFAULT_ARCHIVE_FOLDER_TEMPLATE;
  const layout: FolderLayout =
    directoryTemplate === DEFAULT_ARCHIVE_FOLDER_TEMPLATE ? 'artist' : directoryTemplate === '' ? 'none' : 'custom';
  const filenameTemplate = options.filename_template;
  return {
    destination: options.destination,
    layout,
    customFolders: layout === 'custom' ? directoryTemplate : DEFAULT_ARCHIVE_FORM.customFolders,
    renameFiles: filenameTemplate !== null && filenameTemplate !== undefined,
    filenameTemplate: filenameTemplate ?? DEFAULT_ARCHIVE_FORM.filenameTemplate,
    includeAlbumTracks: options.include_album_tracks ?? DEFAULT_ARCHIVE_FORM.includeAlbumTracks,
  };
}

const SAMPLE_VALUES: Record<string, string> = {
  artist: 'Example Artist',
  album_artist: 'Example Artist',
  album: 'Example Album',
  date: '2020',
  disc: '1',
  track: '01',
  title: 'Example Song',
};
const SAMPLE_FILE_NAME = 'track01.flac';

function fillSampleValues(template: string): string {
  return template.replace(PLACEHOLDER_PATTERN, (_, field: string) => SAMPLE_VALUES[field] ?? '');
}

/** Builds the root-relative path a sample track would get from a valid form. */
export function sampleArchivePath(form: ArchiveForm, destinationPlaceholder: string): string {
  const options = toArchiveOptions({ ...form, destination: form.destination ?? destinationPlaceholder });
  const destination = options.destination === '' ? [] : options.destination.split('/');
  const folders = (options.directory_template ?? '').split('/').filter((folder) => folder !== '').map(fillSampleValues);
  const file =
    options.filename_template === null || options.filename_template === undefined
      ? SAMPLE_FILE_NAME
      : `${fillSampleValues(options.filename_template)}.flac`;
  return `/${[...destination, ...folders, file].join('/')}`;
}

export function serializeArchiveForm(form: ArchiveForm): string {
  return JSON.stringify({
    destination: form.destination,
    layout: form.layout,
    renameFiles: form.renameFiles,
    includeAlbumTracks: form.includeAlbumTracks,
  });
}

export function parseStoredArchiveForm(raw: string | undefined): ArchiveForm {
  try {
    const parsed: unknown = raw === undefined ? null : JSON.parse(raw);
    if (typeof parsed === 'object' && parsed !== null) {
      const stored = parsed as Record<string, unknown>;
      return {
        destination: typeof stored.destination === 'string' ? stored.destination : DEFAULT_ARCHIVE_FORM.destination,
        layout: FOLDER_LAYOUTS.find((layout) => layout === stored.layout) ?? DEFAULT_ARCHIVE_FORM.layout,
        customFolders: DEFAULT_ARCHIVE_FORM.customFolders,
        renameFiles: typeof stored.renameFiles === 'boolean' ? stored.renameFiles : DEFAULT_ARCHIVE_FORM.renameFiles,
        filenameTemplate: DEFAULT_ARCHIVE_FORM.filenameTemplate,
        includeAlbumTracks:
          typeof stored.includeAlbumTracks === 'boolean' ? stored.includeAlbumTracks : DEFAULT_ARCHIVE_FORM.includeAlbumTracks,
      };
    }
  } catch {
    // Fall through to defaults when the stored value is not valid JSON.
  }
  return DEFAULT_ARCHIVE_FORM;
}
