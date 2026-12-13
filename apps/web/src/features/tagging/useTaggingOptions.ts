import { useState } from 'react';
import { useCatalogs } from '../refinement/queries';
import { isTaggingValid, normalizeTagging, type TaggingOptions } from './options';
import { useTaggingPreferences } from './preferences';

/** What the user changed in this form. Nothing reaches the server until a job is submitted. */
interface Draft extends Partial<TaggingOptions> {
  remember?: boolean;
}

export function useTaggingOptions(enabled: boolean) {
  const catalogs = useCatalogs();
  const preferences = useTaggingPreferences(enabled);
  const [draft, setDraft] = useState<Draft>({});
  const saved = preferences.data?.catalogs ?? undefined;
  const value = normalizeTagging({ catalogs: saved, match_mode: preferences.data?.match_mode ?? undefined, ...draft }, catalogs.data);
  const rememberSources = draft.remember ?? (saved !== undefined);
  // If the saved source order is unavailable, only send an explicit opt-in or opt-out.
  const rememberRequest = draft.remember ?? (saved === undefined ? undefined : true);

  function onChange(next: TaggingOptions) {
    setDraft((current) => ({
      ...current,
      ...(next.match_mode === value.match_mode ? {} : { match_mode: next.match_mode }),
      overwrite: next.overwrite,
      prefer_cache: next.prefer_cache,
      fields: next.fields,
      ...(next.catalogs === value.catalogs ? {} : { catalogs: next.catalogs }),
    }));
  }

  function onRememberSourcesChange(remember: boolean) {
    setDraft((current) => ({ ...current, remember }));
  }

  return {
    value, onChange, rememberSources, onRememberSourcesChange, rememberRequest,
    rememberPending: preferences.isPending,
    isValid: catalogs.isSuccess && !preferences.isPending && isTaggingValid(value, catalogs.data),
  };
}
