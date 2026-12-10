import { useLocalStorage } from '@mantine/hooks';
import { useState } from 'react';
import type { Catalog } from '../../api/refinement';
import { useCatalogs } from '../refinement/queries';
import { isTaggingValid, normalizeTagging, parseStoredCatalogs, TAGGING_CATALOGS_STORAGE_KEY, type TaggingOptions } from './options';

export function useTaggingOptions() {
  const catalogs = useCatalogs();
  const [remembered, setRemembered, forgetRemembered] = useLocalStorage<Catalog[] | undefined>({
    key: TAGGING_CATALOGS_STORAGE_KEY,
    deserialize: parseStoredCatalogs,
    getInitialValueInEffect: false,
  });
  const [draft, setDraft] = useState<Partial<TaggingOptions>>({});
  const value = normalizeTagging({
    ...draft,
    ...(remembered === undefined ? {} : { catalogs: remembered }),
  }, catalogs.data);
  const rememberSources = remembered !== undefined;

  function onChange(next: TaggingOptions) {
    // Field edits made while the catalog query is loading still inherit the eventual default order.
    setDraft((current) => ({
      ...current,
      match_mode: next.match_mode,
      overwrite: next.overwrite,
      fields: next.fields,
      ...(!rememberSources && next.catalogs !== value.catalogs ? { catalogs: next.catalogs } : {}),
    }));
    if (rememberSources && next.catalogs !== value.catalogs) {
      setRemembered(next.catalogs);
    }
  }

  function onRememberSourcesChange(remember: boolean) {
    if (remember) {
      setRemembered(value.catalogs);
    } else {
      setDraft((current) => ({ ...current, catalogs: value.catalogs }));
      forgetRemembered();
    }
  }

  return {
    value, onChange, rememberSources, onRememberSourcesChange,
    isValid: catalogs.isSuccess && isTaggingValid(value, catalogs.data),
  };
}
