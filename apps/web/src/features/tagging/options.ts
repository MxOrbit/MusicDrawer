import type { Catalog } from '../../api/refinement';
import type { MatchMode, TagField as ApiTagField } from '../../api/types';
import { DEFAULT_CATALOG } from './catalogs';

export const MATCH_MODES: readonly MatchMode[] = ['strict', 'relaxed'];
export const TAG_FIELDS = ['title', 'artist', 'album', 'album_artist', 'date', 'track', 'disc', 'recording_id', 'release_id', 'lyrics', 'artwork'] as const;
export type TagField = (typeof TAG_FIELDS)[number];

export interface TaggingOptions {
  match_mode: MatchMode;
  overwrite: boolean;
  prefer_cache?: boolean;
  catalogs: Catalog[];
  fields: TagField[];
}

export function defaultTaggingOptions(available: readonly Catalog[] = []): TaggingOptions {
  return {
    match_mode: 'strict',
    overwrite: false,
    prefer_cache: true,
    catalogs: available.includes('discogs') ? [DEFAULT_CATALOG, 'discogs'] : [DEFAULT_CATALOG],
    fields: [...TAG_FIELDS],
  };
}

export function normalizeTagging(
  options: Partial<Omit<TaggingOptions, 'fields'>> & { fields?: ApiTagField[] } | null | undefined,
  available?: readonly Catalog[],
): TaggingOptions {
  const defaults = defaultTaggingOptions(available);
  return {
    match_mode: options?.match_mode ?? defaults.match_mode,
    overwrite: options?.overwrite ?? defaults.overwrite,
    prefer_cache: options?.prefer_cache ?? defaults.prefer_cache,
    catalogs: options?.catalogs ?? defaults.catalogs,
    fields: options?.fields?.filter((field): field is TagField => TAG_FIELDS.some((supported) => supported === field)) ?? defaults.fields,
  };
}

export function isCatalogChoiceValid(catalogs: readonly Catalog[], available?: readonly Catalog[]): boolean {
  return catalogs.length > 0
    && new Set(catalogs).size === catalogs.length
    && (available === undefined || catalogs.every((catalog) => available.includes(catalog)));
}

export function isTaggingValid({ catalogs, fields }: TaggingOptions, available?: readonly Catalog[]): boolean {
  return isCatalogChoiceValid(catalogs, available) && fields.length > 0 && new Set(fields).size === fields.length;
}
