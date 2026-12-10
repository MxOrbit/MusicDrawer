import type { Catalog } from '../../api/refinement';
import type { MatchMode } from '../../api/types';
import { DEFAULT_CATALOG, isKnownCatalog } from './catalogs';

export const TAGGING_CATALOGS_STORAGE_KEY = 'musicdrawer.tagging-catalogs';
export const MATCH_MODES: readonly MatchMode[] = ['strict', 'relaxed'];
export const TAG_FIELDS = ['title', 'artist', 'album', 'album_artist', 'date', 'track', 'disc', 'recording_id', 'release_id', 'lyrics', 'artwork'] as const;
export type TagField = (typeof TAG_FIELDS)[number];

export interface TaggingOptions {
  match_mode: MatchMode;
  overwrite: boolean;
  catalogs: Catalog[];
  fields: TagField[];
}

export function defaultTaggingOptions(available: readonly Catalog[] = []): TaggingOptions {
  return {
    match_mode: 'strict',
    overwrite: false,
    catalogs: available.includes('discogs') ? [DEFAULT_CATALOG, 'discogs'] : [DEFAULT_CATALOG],
    fields: [...TAG_FIELDS],
  };
}

export function normalizeTagging(
  options: Partial<TaggingOptions> | null | undefined,
  available?: readonly Catalog[],
): TaggingOptions {
  const defaults = defaultTaggingOptions(available);
  return {
    match_mode: options?.match_mode ?? defaults.match_mode,
    overwrite: options?.overwrite ?? defaults.overwrite,
    catalogs: options?.catalogs ?? defaults.catalogs,
    fields: options?.fields ?? defaults.fields,
  };
}

export function isTaggingValid({ catalogs, fields }: TaggingOptions, available?: readonly Catalog[]): boolean {
  return catalogs.length > 0 && fields.length > 0
    && new Set(catalogs).size === catalogs.length && new Set(fields).size === fields.length
    && (available === undefined || catalogs.every((catalog) => available.includes(catalog)));
}

export function parseStoredCatalogs(raw: string | undefined): Catalog[] | undefined {
  if (raw === undefined) return undefined;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (Array.isArray(parsed) && parsed.every(isKnownCatalog)) {
      return [...new Set(parsed)];
    }
  } catch {
    // An unreadable preference falls back to the initial source order.
  }
  return undefined;
}
