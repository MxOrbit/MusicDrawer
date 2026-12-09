import type { MatchMode, TaggingOptions } from '../../api/types';

export const TAGGING_STORAGE_KEY = 'musicdrawer.tagging-options';

export const MATCH_MODES: readonly MatchMode[] = ['strict', 'relaxed'];

export const DEFAULT_TAGGING_OPTIONS: TaggingOptions = { match_mode: 'strict', overwrite: false };

export function parseStoredTaggingOptions(raw: string | undefined): TaggingOptions {
  try {
    const parsed: unknown = raw === undefined ? null : JSON.parse(raw);
    if (typeof parsed === 'object' && parsed !== null) {
      const { match_mode, overwrite } = parsed as Record<string, unknown>;
      return {
        match_mode: MATCH_MODES.find((mode) => mode === match_mode) ?? DEFAULT_TAGGING_OPTIONS.match_mode,
        overwrite: typeof overwrite === 'boolean' ? overwrite : DEFAULT_TAGGING_OPTIONS.overwrite,
      };
    }
  } catch {
    // Fall through to defaults when the stored value is not valid JSON.
  }
  return DEFAULT_TAGGING_OPTIONS;
}
