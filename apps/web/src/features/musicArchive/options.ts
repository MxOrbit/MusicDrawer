import type { Catalog } from '../../api/refinement';
import type { AlbumRule, AttachmentPolicy, MatchMode, MusicArchiveOptions, TrackRule } from '../../api/types';
import { ALBUM_FOLDER_FIELDS } from '../albumArchive/options';
import { ARCHIVE_FIELDS, validateFilenameTemplate, validateFolderTemplate } from '../archive/options';
import { defaultTaggingOptions, isCatalogChoiceValid } from '../tagging/options';

export const albumLayouts = [
  '{album_artist}/{album}',
  '{album_artist}/{album} ({date})',
  '{album} ({date}) - {album_artist}',
  '{album} ({date})',
] as const;
export const trackLayouts = ['{artist}', ''] as const;
export const filenames = ['{track} - {title}', '{disc}-{track} - {title}', '{artist} - {title}', '{title}'] as const;
export type OutputMode = NonNullable<AlbumRule['output']>;
export type OutputConflict = NonNullable<AlbumRule['conflict']>;
export const outputModes = ['move', 'copy', 'link'] as const satisfies readonly OutputMode[];
export type ArchiveMode = NonNullable<MusicArchiveOptions['mode']>;
export const archiveModes = ['full', 'database', 'scan'] as const satisfies readonly ArchiveMode[];

export interface Paths {
  enabled: boolean;
  destination: string;
  output: OutputMode;
  conflict: OutputConflict;
  layout: string;
  customFolder: string;
  fallbackFolder: string | null;
  filename: string;
  customName: string;
  skipMissingName: boolean;
}

export interface AlbumPaths extends Paths {
  discMode: NonNullable<AlbumRule['disc_mode']>;
  discTemplate: string;
  fallbackDisc: string | null;
  merge: boolean;
  releaseMode: 'follow' | 'copy' | 'first';
  additional: string | null;
  attachments: AttachmentPolicy;
  lookup: boolean;
  catalogs: Catalog[] | null;
  matchMode: MatchMode;
  preferCache: boolean;
}

export interface MusicArchiveForm {
  mode: ArchiveMode;
  includeTargetExtras: boolean;
  albums: AlbumPaths;
  tracks: Paths & { includeAlbumTracks: boolean };
  updateCue: boolean;
}

function paths(rule: AlbumRule | TrackRule | null | undefined, album: boolean): Paths {
  const layouts: readonly string[] = album ? albumLayouts : trackLayouts;
  const template = rule?.directory_template ?? layouts[0]!;
  const name = rule?.filename_template;
  const output = rule?.output ?? 'move';
  const customFolder = rule?.custom_directory || !layouts.includes(template);
  const customName = rule?.custom_filename || !filenames.some((preset) => preset === name);
  return {
    enabled: rule != null,
    destination: rule?.destination ?? '',
    output,
    conflict: output === 'move' ? 'skip' : rule?.conflict ?? 'skip',
    layout: rule && rule.destination == null ? 'keep' : customFolder ? 'custom' : template,
    customFolder: customFolder ? template : album ? '{album_artist}/{date} - {album}' : '{artist}/Singles',
    fallbackFolder: rule?.fallback_directory ?? null,
    filename: name == null ? 'keep' : customName ? 'custom' : name,
    customName: name && customName ? name : album ? '{track} - {title}' : '{artist} - {title}',
    skipMissingName: rule?.skip_missing_filename ?? false,
  };
}

export function toMusicArchiveForm(options: MusicArchiveOptions): MusicArchiveForm {
  const { albums, tracks } = options;
  const albumPaths = paths(albums, true);
  return {
    mode: options.mode ?? 'scan',
    includeTargetExtras: options.include_target_extras ?? false,
    albums: {
      ...albumPaths,
      discMode: albums?.disc_mode ?? 'auto',
      discTemplate: albums?.disc_template ?? 'CD{disc}',
      fallbackDisc: albums?.fallback_disc ?? null,
      merge: albums?.merge_albums ?? true,
      releaseMode: albums?.release_mode === 'first' ? 'first'
        : albumPaths.output === 'move' && albums?.release_mode === 'copy' ? 'copy' : 'follow',
      additional: albums?.additional_directory ?? null,
      attachments: albums?.attachment_policy ?? 'best',
      lookup: albums?.lookup_release_date ?? true,
      catalogs: albums?.catalogs ?? null,
      matchMode: albums?.match_mode ?? 'strict',
      preferCache: albums?.prefer_cache ?? true,
    },
    tracks: { ...paths(tracks, false), includeAlbumTracks: tracks?.include_album_tracks ?? false },
    updateCue: options.update_cue ?? true,
  };
}

export function defaultMusicArchiveForm(): MusicArchiveForm {
  return toMusicArchiveForm({ albums: { destination: '' }, tracks: { destination: '' } });
}

export function folderTemplate(rule: Paths) {
  return rule.layout === 'custom' ? rule.customFolder : rule.layout;
}

export function supportsLookup(rule: AlbumPaths) {
  if (rule.layout === 'keep') return false;
  const templates = [folderTemplate(rule), rule.layout === 'custom' ? rule.fallbackFolder : null];
  return templates.some((template) => template && /\{(album_artist|date)\}/.test(template));
}

export function needsCatalogs({ albums }: MusicArchiveForm) {
  return albums.enabled && albums.lookup && supportsLookup(albums);
}

export function usesBestAttachment({ albums }: MusicArchiveForm) {
  return affectsDestinationPeers(albums) && albums.attachments === 'best';
}

export function affectsDestinationPeers(rule: AlbumPaths) {
  return rule.enabled && rule.layout !== 'keep' && rule.output === 'move' && rule.merge;
}

export function effectiveConflict(rule: Paths): OutputConflict {
  return rule.output === 'move' ? 'keep_both' : rule.conflict;
}

export function effectiveReleaseMode(rule: AlbumPaths): NonNullable<AlbumRule['release_mode']> {
  if (rule.releaseMode === 'first') return 'first';
  return rule.output === 'copy' || (rule.output === 'move' && rule.releaseMode === 'copy') ? 'copy' : 'link';
}

export function hasAdditionalDirectory(rule: AlbumPaths) {
  return rule.layout !== 'keep' && rule.output !== 'copy' && effectiveReleaseMode(rule) === 'link';
}

function activeDestination(rule: Paths) {
  return rule.enabled && rule.layout !== 'keep' ? rule.destination : null;
}

export function archiveTargets({ albums, tracks }: MusicArchiveForm, sourceDirectory: string): string[] {
  const destinations = [activeDestination(albums), activeDestination(tracks)];
  return [...new Set(destinations.filter((path): path is string => path !== null && path !== sourceDirectory))];
}

// Compare each branch before deduplication. Two rules can share a folder but authorize different music.
export function updateArchiveForm(current: MusicArchiveForm, next: MusicArchiveForm): MusicArchiveForm {
  if (current.mode !== next.mode
    || activeDestination(current.albums) !== activeDestination(next.albums)
    || activeDestination(current.tracks) !== activeDestination(next.tracks)) {
    return { ...next, includeTargetExtras: false };
  }
  return next;
}

export function archiveScopeOptions(form: MusicArchiveForm, sourceDirectory?: string) {
  if (sourceDirectory === undefined) return {};
  return {
    mode: form.mode,
    ...(form.mode === 'scan' && archiveTargets(form, sourceDirectory).length > 0
      ? { include_target_extras: form.includeTargetExtras } : {}),
  };
}

export function chosenCatalogs(rule: AlbumPaths, available?: readonly Catalog[]) {
  return rule.catalogs ?? defaultTaggingOptions(available).catalogs;
}

function pathOptions(rule: Paths) {
  return {
    destination: rule.layout === 'keep' ? null : rule.destination,
    ...(rule.layout === 'keep' ? {} : { directory_template: folderTemplate(rule) }),
    ...(rule.layout !== 'keep' && rule.output !== 'move' ? { output: rule.output, conflict: effectiveConflict(rule) } : {}),
    ...(rule.layout === 'custom' ? { custom_directory: true, fallback_directory: rule.fallbackFolder } : {}),
    filename_template: rule.filename === 'keep' ? null : rule.filename === 'custom' ? rule.customName : rule.filename,
    ...(rule.filename === 'custom' ? { custom_filename: true, skip_missing_filename: rule.layout === 'keep' || rule.skipMissingName } : {}),
  };
}

export function toMusicArchiveOptions(form: MusicArchiveForm, available?: readonly Catalog[], sourceDirectory?: string): MusicArchiveOptions {
  const { albums, tracks } = form;
  const online = needsCatalogs(form);
  return {
    ...archiveScopeOptions(form, sourceDirectory),
    albums: !albums.enabled ? null : {
      ...pathOptions(albums),
      ...(albums.layout === 'keep' ? {} : {
        disc_mode: albums.discMode,
        ...(albums.discMode === 'custom' ? { disc_template: albums.discTemplate, fallback_disc: albums.fallbackDisc } : {}),
        merge_albums: albums.merge,
        release_mode: effectiveReleaseMode(albums),
        ...(hasAdditionalDirectory(albums) ? { additional_directory: albums.additional } : {}),
        attachment_policy: affectsDestinationPeers(albums) ? albums.attachments : 'keep_all',
        lookup_release_date: online,
        ...(online ? {
          catalogs: chosenCatalogs(albums, available), match_mode: albums.matchMode, prefer_cache: albums.preferCache,
        } : {}),
      }),
    },
    tracks: !tracks.enabled ? null : {
      ...pathOptions(tracks),
      include_album_tracks: !albums.enabled && tracks.includeAlbumTracks,
    },
    update_cue: form.updateCue,
  };
}

export function pathErrors(rule: Paths | AlbumPaths) {
  const album = 'discMode' in rule;
  const fields = album ? ALBUM_FOLDER_FIELDS : ARCHIVE_FIELDS;
  const customDisc = album && rule.layout !== 'keep' && rule.discMode === 'custom' ? rule : null;
  return {
    folder: rule.layout === 'custom' ? validateFolderTemplate(rule.customFolder, fields) : null,
    fallbackFolder: rule.layout === 'custom' && rule.fallbackFolder !== null ? validateFolderTemplate(rule.fallbackFolder, fields) : null,
    filename: rule.filename === 'custom' ? validateFilenameTemplate(rule.customName) : null,
    disc: customDisc ? validateFolderTemplate(customDisc.discTemplate, ['disc']) : null,
    fallbackDisc: customDisc?.fallbackDisc != null ? validateFolderTemplate(customDisc.fallbackDisc, ['disc']) : null,
  };
}

export function isMusicArchiveFormValid(form: MusicArchiveForm, available?: readonly Catalog[]) {
  const enabled = [form.albums, form.tracks].filter((rule) => rule.enabled);
  return enabled.length > 0
    && enabled.every((rule) => !Object.values(pathErrors(rule)).some(Boolean))
    && (!needsCatalogs(form) || isCatalogChoiceValid(chosenCatalogs(form.albums, available), available));
}

const exampleTags: Record<string, string> = {
  album_artist: 'Mira Lane', artist: 'Mira Lane', album: 'Night Train', date: '2024', disc: '2', track: '03', title: 'After Rain',
};

export function preview(rule: Paths | AlbumPaths) {
  const album = 'discMode' in rule;
  const inPlace = rule.layout === 'keep';
  const missingAlbum = (template: string) => !album && template.includes('{album}');
  const original = { path: '/Inbox/take03.flac', skipped: true };
  let directory = inPlace ? 'Inbox' : folderTemplate(rule);
  if (missingAlbum(directory)) {
    if (!rule.fallbackFolder || missingAlbum(rule.fallbackFolder)) return original;
    directory = rule.fallbackFolder;
  }
  const parts = [directory];
  if (!inPlace && album) {
    if (rule.discMode === 'auto') parts.push('CD2');
    if (rule.discMode === 'custom') parts.push(rule.discTemplate);
  }
  const name = rule.filename === 'custom' ? rule.customName : rule.filename;
  if (missingAlbum(name) && (inPlace || rule.skipMissingName)) return original;
  parts.push(rule.filename === 'keep' || missingAlbum(name) ? 'take03' : name);
  const relative = parts.filter(Boolean).join('/').replace(/\{([^{}]*)\}/g, (_, key: string) => exampleTags[key] ?? '');
  const parent = inPlace || rule.destination === '' ? '' : `${rule.destination}/`;
  return { path: `/${parent}${relative}.flac`, skipped: false };
}

export function examplePath(rule: Paths | AlbumPaths) {
  return preview(rule).path;
}
