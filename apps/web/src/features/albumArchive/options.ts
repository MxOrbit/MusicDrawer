import type { Catalog } from '../../api/refinement';
import type { ArchiveAlbumsOptions, AttachmentPolicy, MatchMode } from '../../api/types';
import { validateFolderTemplate, type ArchiveTemplateError } from '../archive/options';
import { defaultTaggingOptions, isCatalogChoiceValid } from '../tagging/options';

export const ARCHIVE_ALBUMS_STORAGE_KEY = 'musicdrawer.archive-albums-options';

/** Every tag the server accepts in an album folder template. */
export const ALBUM_FOLDER_FIELDS = ['album_artist', 'album', 'date'] as const;

export const ALBUM_FOLDER_PRESETS = ['artist_album', 'artist_album_date', 'album_date_artist', 'album', 'custom'] as const;
export type AlbumFolderPreset = (typeof ALBUM_FOLDER_PRESETS)[number];

const PRESET_TEMPLATES: Record<Exclude<AlbumFolderPreset, 'custom'>, string> = {
  artist_album: '{album_artist}/{album}',
  artist_album_date: '{album_artist}/{album} ({date})',
  album_date_artist: '{album} ({date}) - {album_artist}',
  album: '{album} ({date})',
};

/** The server applies this album folder template when a request omits one. */
export const DEFAULT_ALBUM_FOLDER_TEMPLATE = PRESET_TEMPLATES.artist_album;

/** The archive-albums form as the user edits it. The API options are derived from it with toArchiveAlbumsOptions. */
export interface ArchiveAlbumsForm {
  updateCue?: boolean;
  attachmentPolicy?: AttachmentPolicy;
  /** Root-relative destination folder. An empty string is the music root. */
  destination: string;
  preset: AlbumFolderPreset;
  customTemplate: string;
  /** Allow online lookups for missing album artist or release date used by the template. */
  lookupAlbumInfo: boolean;
  matchMode: MatchMode;
  preferCache: boolean;
  /** The sources to ask, in order. Null leaves the choice to the defaults of the sources that are set up. */
  catalogs: Catalog[] | null;
}

export const DEFAULT_ARCHIVE_ALBUMS_FORM: ArchiveAlbumsForm = {
  destination: '',
  preset: 'artist_album',
  customTemplate: '{album_artist}/{date} - {album}',
  lookupAlbumInfo: true,
  matchMode: 'strict',
  preferCache: true,
  catalogs: null,
};

/** The album folder template a form stands for. */
export function albumFolderTemplate(form: ArchiveAlbumsForm): string {
  return form.preset === 'custom' ? form.customTemplate : PRESET_TEMPLATES[form.preset];
}

const DATED_PRESET_TEMPLATES: readonly string[] = [
  PRESET_TEMPLATES.artist_album_date,
  PRESET_TEMPLATES.album_date_artist,
  PRESET_TEMPLATES.album,
];

/** These exact templates omit the date suffix when no release date is available. */
export function hasOptionalDate(form: ArchiveAlbumsForm): boolean {
  return DATED_PRESET_TEMPLATES.includes(albumFolderTemplate(form));
}

export function supportsAlbumLookup(form: ArchiveAlbumsForm): boolean {
  const template = albumFolderTemplate(form);
  return (template.includes('{album_artist}') || template.includes('{date}'))
    && validateFolderTemplate(template, ALBUM_FOLDER_FIELDS) === null;
}

export function needsCatalogs(form: ArchiveAlbumsForm): boolean {
  return form.lookupAlbumInfo && supportsAlbumLookup(form);
}

export function archiveCatalogs(form: ArchiveAlbumsForm, available?: readonly Catalog[]): Catalog[] {
  return form.catalogs ?? defaultTaggingOptions(available).catalogs;
}

export interface ArchiveAlbumsFormErrors {
  template: ArchiveTemplateError | null;
}

export function getArchiveAlbumsErrors(form: ArchiveAlbumsForm): ArchiveAlbumsFormErrors {
  return {
    template: validateFolderTemplate(albumFolderTemplate(form), ALBUM_FOLDER_FIELDS),
  };
}

export function isArchiveAlbumsFormValid(form: ArchiveAlbumsForm, available?: readonly Catalog[]): boolean {
  const errors = getArchiveAlbumsErrors(form);
  return errors.template === null && (!needsCatalogs(form) || isCatalogChoiceValid(archiveCatalogs(form, available), available));
}

export function toArchiveAlbumsOptions(form: ArchiveAlbumsForm, available?: readonly Catalog[]): ArchiveAlbumsOptions {
  const lookup = supportsAlbumLookup(form) ? form.lookupAlbumInfo : undefined;
  return {
    destination: form.destination,
    directory_template: albumFolderTemplate(form),
    ...(form.updateCue === undefined ? {} : { update_cue: form.updateCue }),
    ...(form.attachmentPolicy === undefined ? {} : { attachment_policy: form.attachmentPolicy }),
    ...(lookup === undefined ? {} : { lookup_release_date: lookup }),
    ...(lookup ? { catalogs: archiveCatalogs(form, available), match_mode: form.matchMode } : {}),
    ...(lookup || !form.preferCache ? { prefer_cache: form.preferCache } : {}),
  };
}

/** Rebuilds the form a saved set of API options was made from. */
export function toArchiveAlbumsForm(options: ArchiveAlbumsOptions): ArchiveAlbumsForm {
  const template = options.directory_template ?? DEFAULT_ALBUM_FOLDER_TEMPLATE;
  const preset = ALBUM_FOLDER_PRESETS.find((candidate) => candidate !== 'custom' && PRESET_TEMPLATES[candidate] === template);
  return {
    destination: options.destination,
    ...(options.update_cue === undefined ? {} : { updateCue: options.update_cue }),
    ...(options.attachment_policy === undefined ? {} : { attachmentPolicy: options.attachment_policy }),
    preset: preset ?? 'custom',
    customTemplate: preset === undefined ? template : DEFAULT_ARCHIVE_ALBUMS_FORM.customTemplate,
    lookupAlbumInfo: options.lookup_release_date ?? DEFAULT_ARCHIVE_ALBUMS_FORM.lookupAlbumInfo,
    matchMode: options.match_mode ?? DEFAULT_ARCHIVE_ALBUMS_FORM.matchMode,
    preferCache: options.prefer_cache ?? DEFAULT_ARCHIVE_ALBUMS_FORM.preferCache,
    catalogs: options.catalogs ?? DEFAULT_ARCHIVE_ALBUMS_FORM.catalogs,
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
  return JSON.stringify({ destination: form.destination, preset: form.preset, lookupReleaseDate: form.lookupAlbumInfo });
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
        lookupAlbumInfo: typeof stored.lookupReleaseDate === 'boolean' ? stored.lookupReleaseDate : DEFAULT_ARCHIVE_ALBUMS_FORM.lookupAlbumInfo,
        matchMode: DEFAULT_ARCHIVE_ALBUMS_FORM.matchMode,
        preferCache: DEFAULT_ARCHIVE_ALBUMS_FORM.preferCache,
        catalogs: DEFAULT_ARCHIVE_ALBUMS_FORM.catalogs,
      };
    }
  } catch {
    // Fall through to defaults when the stored value is not valid JSON.
  }
  return DEFAULT_ARCHIVE_ALBUMS_FORM;
}
