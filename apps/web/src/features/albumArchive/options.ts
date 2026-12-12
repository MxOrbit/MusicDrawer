import type { ArchiveAlbumsOptions } from '../../api/types';
import { validateFolderTemplate, type ArchiveTemplateError } from '../archive/options';

export const ARCHIVE_ALBUMS_STORAGE_KEY = 'musicdrawer.archive-albums-options';

/** Every tag the server accepts in an album folder template. */
export const ALBUM_FOLDER_FIELDS = ['album_artist', 'album', 'date'] as const;

export const ALBUM_FOLDER_PRESETS = ['artist_album', 'artist_album_date', 'album', 'custom'] as const;
export type AlbumFolderPreset = (typeof ALBUM_FOLDER_PRESETS)[number];

const PRESET_TEMPLATES: Record<Exclude<AlbumFolderPreset, 'custom'>, string> = {
  artist_album: '{album_artist}/{album}',
  artist_album_date: '{album_artist}/{album} ({date})',
  album: '{album} ({date})',
};

/** The server applies this album folder template when a request omits one. */
export const DEFAULT_ALBUM_FOLDER_TEMPLATE = PRESET_TEMPLATES.artist_album;

/** The archive-albums form as the user edits it. The API options are derived from it with toArchiveAlbumsOptions. */
export interface ArchiveAlbumsForm {
  /** Root-relative destination folder. An empty string is the music root. */
  destination: string;
  preset: AlbumFolderPreset;
  customTemplate: string;
}

export const DEFAULT_ARCHIVE_ALBUMS_FORM: ArchiveAlbumsForm = {
  destination: '',
  preset: 'artist_album',
  customTemplate: '{album_artist}/{date} - {album}',
};

/** The album folder template a form stands for. */
export function albumFolderTemplate(form: ArchiveAlbumsForm): string {
  return form.preset === 'custom' ? form.customTemplate : PRESET_TEMPLATES[form.preset];
}

/** Whether the folder name is one of the two dated presets, however it was entered. The server's release date rule applies to exactly these names. */
export function usesReleaseDate(form: ArchiveAlbumsForm): boolean {
  const template = albumFolderTemplate(form);
  return template === PRESET_TEMPLATES.artist_album_date || template === PRESET_TEMPLATES.album;
}

export interface ArchiveAlbumsFormErrors {
  template: ArchiveTemplateError | null;
}

export function getArchiveAlbumsErrors(form: ArchiveAlbumsForm): ArchiveAlbumsFormErrors {
  return {
    template: validateFolderTemplate(albumFolderTemplate(form), ALBUM_FOLDER_FIELDS),
  };
}

export function isArchiveAlbumsFormValid(form: ArchiveAlbumsForm): boolean {
  const errors = getArchiveAlbumsErrors(form);
  return errors.template === null;
}

/** Converts a valid form to API options. */
export function toArchiveAlbumsOptions(form: ArchiveAlbumsForm): ArchiveAlbumsOptions {
  return { destination: form.destination, directory_template: albumFolderTemplate(form) };
}

/** Rebuilds the form a saved set of API options was made from. */
export function toArchiveAlbumsForm(options: ArchiveAlbumsOptions): ArchiveAlbumsForm {
  const template = options.directory_template ?? DEFAULT_ALBUM_FOLDER_TEMPLATE;
  const preset = ALBUM_FOLDER_PRESETS.find((candidate) => candidate !== 'custom' && PRESET_TEMPLATES[candidate] === template);
  return {
    destination: options.destination,
    preset: preset ?? 'custom',
    customTemplate: preset === undefined ? template : DEFAULT_ARCHIVE_ALBUMS_FORM.customTemplate,
  };
}

const SAMPLE_VALUES: Record<string, string> = {
  album_artist: 'Example Artist',
  album: 'Example Album',
  date: '2020',
};

/** Builds the root-relative path a sample album folder would get from a valid form. */
export function sampleAlbumPath(form: ArchiveAlbumsForm): string {
  const folders = albumFolderTemplate(form)
    .split('/')
    .map((folder) => folder.replace(/\{([^{}]*)\}/g, (_, field: string) => SAMPLE_VALUES[field] ?? ''));
  return `/${[...(form.destination === '' ? [] : form.destination.split('/')), ...folders].join('/')}`;
}

export function serializeArchiveAlbumsForm(form: ArchiveAlbumsForm): string {
  return JSON.stringify({ destination: form.destination, preset: form.preset });
}

export function parseStoredArchiveAlbumsForm(raw: string | undefined): ArchiveAlbumsForm {
  try {
    const parsed: unknown = raw === undefined ? null : JSON.parse(raw);
    if (typeof parsed === 'object' && parsed !== null) {
      const stored = parsed as Record<string, unknown>;
      return {
        destination: typeof stored.destination === 'string' ? stored.destination : DEFAULT_ARCHIVE_ALBUMS_FORM.destination,
        preset: ALBUM_FOLDER_PRESETS.find((preset) => preset === stored.preset) ?? DEFAULT_ARCHIVE_ALBUMS_FORM.preset,
        customTemplate: DEFAULT_ARCHIVE_ALBUMS_FORM.customTemplate,
      };
    }
  } catch {
    // Fall through to defaults when the stored value is not valid JSON.
  }
  return DEFAULT_ARCHIVE_ALBUMS_FORM;
}
