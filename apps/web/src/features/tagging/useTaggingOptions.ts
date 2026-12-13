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
  const value = normalizeTagging({ ...(saved === undefined ? {} : { catalogs: saved }), ...draft }, catalogs.data);
  const rememberSources = draft.remember ?? (saved !== undefined);
  // A failed or pending read must never change what the server remembers, unless the user asks for it.
  const rememberRequest = draft.remember ?? (saved === undefined ? undefined : true);

  function onChange(next: TaggingOptions) {
    setDraft((current) => ({
      ...current,
      match_mode: next.match_mode,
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
