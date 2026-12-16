import { useState } from 'react';
import type { CreateJobRequest } from '../../api/types';
import { resolveRemember, type RememberControl } from '../archive/preferences';
import { useCatalogs } from '../refinement/queries';
import { isTaggingValid, normalizeTagging, type TaggingOptions } from './options';
import { useTaggingPreferences } from './preferences';

type RememberKey = 'sources' | 'match_mode';

export function useTaggingOptions(enabled: boolean) {
  const [draft, setDraft] = useState<Partial<TaggingOptions>>({});
  const [choices, setChoices] = useState<Partial<Record<RememberKey, boolean>>>({});
  const [loaded, setLoaded] = useState(false);
  const catalogs = useCatalogs();
  const { data: saved, pending } = useTaggingPreferences(enabled && !loaded);
  const value = normalizeTagging({ catalogs: saved?.catalogs ?? undefined, match_mode: saved?.match_mode ?? undefined, ...draft }, catalogs.data);
  const rememberRequest: Partial<CreateJobRequest> = {};

  function control(key: RememberKey, hasSaved: boolean): RememberControl {
    const request = resolveRemember(choices[key], hasSaved);
    if (enabled && !pending && request !== undefined) rememberRequest[`remember_${key}`] = request;
    return {
      checked: request ?? false,
      disabled: pending,
      onChange: (checked) => setChoices((current) => ({ ...current, [key]: checked })),
    };
  }

  const sources = control('sources', saved?.catalogs != null);
  const rememberMode = control('match_mode', saved?.match_mode != null);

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

  function load(options: TaggingOptions | undefined) {
    setDraft(options === undefined ? {} : { ...options, catalogs: [...options.catalogs], fields: [...options.fields] });
    setChoices({});
    setLoaded(options !== undefined);
  }

  return {
    value, onChange, load, rememberMode, rememberRequest,
    rememberSources: sources.checked,
    onRememberSourcesChange: sources.onChange,
    rememberPending: pending,
    isValid: enabled && catalogs.isSuccess && !pending && isTaggingValid(value, catalogs.data),
  };
}
