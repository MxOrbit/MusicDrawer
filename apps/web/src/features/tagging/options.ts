import type { Job, MatchMode, TaggingOptions } from '../../api/types';
import { isDefaultCatalog, isKnownCatalog } from './catalogs';

export const TAGGING_STORAGE_KEY = 'musicdrawer.tagging-options';

export const MATCH_MODES: readonly MatchMode[] = ['strict', 'relaxed'];

export const DEFAULT_TAGGING_OPTIONS: TaggingOptions = { match_mode: 'strict', overwrite: false };

/** Fills in the server defaults of options that were saved without them. */
export function normalizeTagging(options: Job['tagging'] | null | undefined): TaggingOptions {
  const { catalog, match_mode, overwrite } = options ?? {};
  return {
    match_mode: match_mode ?? DEFAULT_TAGGING_OPTIONS.match_mode,
    overwrite: overwrite ?? DEFAULT_TAGGING_OPTIONS.overwrite,
    ...(isDefaultCatalog(catalog) ? {} : { catalog }),
  };
}

/** Selects a catalog. The default catalog is never written, so default options keep their original shape. */
export function withCatalog(options: TaggingOptions, catalog: string): TaggingOptions {
  const { catalog: _previous, ...rest } = options;
  return isKnownCatalog(catalog) && !isDefaultCatalog(catalog) ? { ...rest, catalog } : rest;
}

export function parseStoredTaggingOptions(raw: string | undefined): TaggingOptions {
  try {
    const parsed: unknown = raw === undefined ? null : JSON.parse(raw);
    if (typeof parsed === 'object' && parsed !== null) {
      const { match_mode, overwrite, catalog } = parsed as Record<string, unknown>;
      const options: TaggingOptions = {
        match_mode: MATCH_MODES.find((mode) => mode === match_mode) ?? DEFAULT_TAGGING_OPTIONS.match_mode,
        overwrite: typeof overwrite === 'boolean' ? overwrite : DEFAULT_TAGGING_OPTIONS.overwrite,
      };
      return isKnownCatalog(catalog) && !isDefaultCatalog(catalog) ? { ...options, catalog } : options;
    }
  } catch {
    // Fall through to defaults when the stored value is not valid JSON.
  }
  return DEFAULT_TAGGING_OPTIONS;
}
