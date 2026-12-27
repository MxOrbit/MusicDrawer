import type { Catalog } from '../../api/refinement';
import type { AlbumRule, AttachmentPolicy, MatchMode, MusicArchiveOptions, TrackRule } from '../../api/types';
import { ALBUM_FOLDER_FIELDS, ARCHIVE_FIELDS, validateFilenameTemplate, validateFolderTemplate } from '../archive/options';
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
type UnitSelection = NonNullable<AlbumRule['unit_selection']>;
export type UnitStrategy = NonNullable<UnitSelection['strategy']>;
export type LoserDisposition = NonNullable<UnitSelection['disposition']>;
export type MetadataPreference = NonNullable<AlbumRule['album_metadata_preference']>;
export const unitStrategies = ['independent', 'best', 'merge'] as const satisfies readonly UnitStrategy[];
export const loserDispositions = ['keep', 'standard_path', 'move_to_directory', 'delete'] as const satisfies readonly LoserDisposition[];
export const metadataPreferences = ['target', 'source', 'online'] as const satisfies readonly MetadataPreference[];

interface UnitSelectionForm {
  strategy: UnitStrategy;
  disposition: LoserDisposition;
  directory: string | null;
}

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
  unitSelection: UnitSelectionForm;
}

export interface AlbumPaths extends Paths {
  discMode: NonNullable<AlbumRule['disc_mode']>;
  discTemplate: string;
  fallbackDisc: string | null;
  merge: boolean;
  unifyAlbumMetadata: boolean;
  albumMetadataPreference: MetadataPreference;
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

export function unitSelection(rule: Paths): UnitSelectionForm {
  const { output, unitSelection: selection } = rule;
  const strategy = !rule.enabled || rule.layout === 'keep' || (output === 'link' && selection.strategy === 'merge')
    ? 'independent' : selection.strategy;
  const disposition = strategy === 'independent' || output !== 'move' ? 'keep' : selection.disposition;
  return { strategy, disposition, directory: disposition === 'move_to_directory' ? selection.directory : null };
}

export function supportsAlbumMetadata(rule: Paths) {
  return unitSelection(rule).strategy === 'merge';
}

function normalizeSelection<T extends Paths>(rule: T): T {
  return { ...rule, unitSelection: unitSelection(rule) };
}

function normalizeAlbumSelection(rule: AlbumPaths): AlbumPaths {
  const unifyAlbumMetadata = supportsAlbumMetadata(rule) && rule.unifyAlbumMetadata;
  const albumMetadataPreference = !unifyAlbumMetadata || (!rule.lookup && rule.albumMetadataPreference === 'online')
    ? 'target' : rule.albumMetadataPreference;
  return { ...normalizeSelection(rule), unifyAlbumMetadata, albumMetadataPreference };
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
    unitSelection: {
      strategy: rule?.unit_selection?.strategy ?? 'independent',
      disposition: rule?.unit_selection?.disposition ?? 'keep',
      directory: rule?.unit_selection?.directory ?? null,
    },
  };
}

export function toMusicArchiveForm(options: MusicArchiveOptions): MusicArchiveForm {
  const { albums, tracks } = options;
  const albumPaths = paths(albums, true);
  return {
    mode: options.mode ?? 'scan',
    includeTargetExtras: options.include_target_extras ?? false,
    albums: normalizeAlbumSelection({
      ...albumPaths,
      discMode: albums?.disc_mode ?? 'auto',
      discTemplate: albums?.disc_template ?? 'CD{disc}',
      fallbackDisc: albums?.fallback_disc ?? null,
      merge: albums?.merge_albums ?? true,
      unifyAlbumMetadata: albums?.unify_album_metadata ?? false,
      albumMetadataPreference: albums?.album_metadata_preference ?? 'target',
      releaseMode: albums?.release_mode === 'first' ? 'first'
        : albumPaths.output === 'move' && albums?.release_mode === 'copy' ? 'copy' : 'follow',
      additional: albums?.additional_directory ?? null,
      attachments: albums?.attachment_policy ?? 'best',
      lookup: albums?.lookup_release_date ?? false,
      catalogs: albums?.catalogs?.slice() ?? null,
      matchMode: albums?.match_mode ?? 'strict',
      preferCache: albums?.prefer_cache ?? true,
    }),
    tracks: normalizeSelection({ ...paths(tracks, false), includeAlbumTracks: tracks?.include_album_tracks ?? false }),
    updateCue: options.update_cue ?? true,
  };
}

export function defaultMusicArchiveForm(): MusicArchiveForm {
  return toMusicArchiveForm({ albums: { destination: '' }, tracks: { destination: '' } });
}

export function folderTemplate(rule: Paths) {
  return rule.layout === 'custom' ? rule.customFolder : rule.layout;
}

export function supportsNamingLookup(rule: AlbumPaths) {
  if (rule.layout === 'keep') return false;
  const templates = [folderTemplate(rule), rule.layout === 'custom' ? rule.fallbackFolder : null];
  return templates.some((template) => template && /\{(album_artist|date)\}/.test(template));
}

export function usesOnlineAlbumMetadata(rule: AlbumPaths) {
  return supportsAlbumMetadata(rule) && rule.unifyAlbumMetadata && rule.lookup && rule.albumMetadataPreference === 'online';
}

export function albumLookupEnabled(rule: AlbumPaths) {
  return rule.enabled && rule.lookup && (supportsNamingLookup(rule) || usesOnlineAlbumMetadata(rule));
}

export function effectiveMatchMode(rule: AlbumPaths): MatchMode {
  return usesOnlineAlbumMetadata(rule) ? 'strict' : rule.matchMode;
}

export function needsCatalogs({ albums }: MusicArchiveForm) {
  return albumLookupEnabled(albums);
}

export function usesBestAttachment({ albums }: MusicArchiveForm) {
  return affectsDestinationPeers(albums) && albums.attachments === 'best';
}

export function archiveDecisionRisks(form: MusicArchiveForm) {
  const { albums, tracks } = form;
  const choices = [albums, tracks].map((rule) => ({ ...unitSelection(rule), output: rule.output }));
  return {
    attachments: usesBestAttachment(form),
    archiveSelection: choices.some(({ strategy }) => strategy !== 'independent'),
    archiveMerge: choices.some(({ strategy }) => strategy === 'merge'),
    archiveLink: choices.some(({ output, strategy }) => output === 'link' && strategy === 'best'),
    archiveUnify: supportsAlbumMetadata(albums) && albums.unifyAlbumMetadata,
    archiveDelete: choices.some(({ disposition }) => disposition === 'delete'),
  };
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

export function archiveExtrasUnavailable(form: MusicArchiveForm, sourceDirectory?: string): boolean {
  return sourceDirectory !== undefined && form.mode === 'scan' && form.includeTargetExtras
    && archiveTargets(form, sourceDirectory).length === 0;
}

// Compare each branch before deduplication. Two rules can share a folder but authorize different music.
export function updateArchiveForm(current: MusicArchiveForm, next: MusicArchiveForm): MusicArchiveForm {
  next = { ...next, albums: normalizeAlbumSelection(next.albums), tracks: normalizeSelection(next.tracks) };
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

function selectionOptions(rule: Paths): { unit_selection?: UnitSelection } {
  const { strategy, disposition, directory } = unitSelection(rule);
  if (strategy === 'independent') return {};
  return {
    unit_selection: {
      strategy,
      ...(rule.output === 'move' ? { disposition } : {}),
      ...(disposition === 'move_to_directory' ? { directory } : {}),
    },
  };
}

function pathOptions(rule: Paths) {
  return {
    destination: rule.layout === 'keep' ? null : rule.destination,
    ...(rule.layout === 'keep' ? {} : { directory_template: folderTemplate(rule) }),
    ...(rule.layout !== 'keep' && rule.output !== 'move' ? { output: rule.output, conflict: effectiveConflict(rule) } : {}),
    ...(rule.layout === 'custom' ? { custom_directory: true, fallback_directory: rule.fallbackFolder } : {}),
    filename_template: rule.filename === 'keep' ? null : rule.filename === 'custom' ? rule.customName : rule.filename,
    ...(rule.filename === 'custom' ? { custom_filename: true, skip_missing_filename: rule.layout === 'keep' || rule.skipMissingName } : {}),
    ...selectionOptions(rule),
  };
}

export function toMusicArchiveOptions(form: MusicArchiveForm, available?: readonly Catalog[], sourceDirectory?: string): MusicArchiveOptions {
  const { albums, tracks } = form;
  const online = needsCatalogs(form);
  const { unifyAlbumMetadata, albumMetadataPreference } = normalizeAlbumSelection(albums);
  return {
    ...archiveScopeOptions(form, sourceDirectory),
    albums: !albums.enabled ? null : {
      ...pathOptions(albums),
      ...(albums.layout === 'keep' ? {} : {
        disc_mode: albums.discMode,
        ...(albums.discMode === 'custom' ? { disc_template: albums.discTemplate, fallback_disc: albums.fallbackDisc } : {}),
        merge_albums: albums.merge,
        ...(unifyAlbumMetadata ? { unify_album_metadata: true, album_metadata_preference: albumMetadataPreference } : {}),
        release_mode: effectiveReleaseMode(albums),
        ...(hasAdditionalDirectory(albums) ? { additional_directory: albums.additional } : {}),
        attachment_policy: affectsDestinationPeers(albums) ? albums.attachments : 'keep_all',
        lookup_release_date: online,
        ...(online ? {
          catalogs: chosenCatalogs(albums, available), match_mode: effectiveMatchMode(albums), prefer_cache: albums.preferCache,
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

function normalizedDirectory(path: string) {
  return Array.from(path.normalize('NFKC'), (character) => character.toLowerCase()).join('');
}

function containsPath(folder: string, path: string) {
  return folder === '' || path === folder || path.startsWith(`${folder}/`);
}

export function dispositionDirectoryError(form: MusicArchiveForm, rule: Paths, sourceDirectory?: string) {
  const { disposition, directory } = unitSelection(rule);
  if (disposition !== 'move_to_directory') return null;
  if (!directory) return 'directoryRequired';
  const chosen = normalizedDirectory(directory);
  if (sourceDirectory !== undefined && containsPath(chosen, normalizedDirectory(sourceDirectory))) return 'directorySource';
  const { albums, tracks } = form;
  const additional = albums.enabled && hasAdditionalDirectory(albums) ? albums.additional : null;
  const outputs = [activeDestination(albums), activeDestination(tracks), additional].filter((path) => path !== null);
  if (outputs.map(normalizedDirectory).some((output) => containsPath(chosen, output)
    || (output !== '' && containsPath(output, chosen)))) return 'directoryOutput';
  return null;
}

export function isMusicArchiveFormValid(form: MusicArchiveForm, available?: readonly Catalog[], sourceDirectory?: string) {
  const enabled = [form.albums, form.tracks].filter((rule) => rule.enabled);
  return enabled.length > 0
    && enabled.every((rule) => !Object.values(pathErrors(rule)).some(Boolean) && !dispositionDirectoryError(form, rule, sourceDirectory))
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
