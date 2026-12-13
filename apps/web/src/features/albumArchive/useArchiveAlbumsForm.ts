import { useLocalStorage } from '@mantine/hooks';
import { useState } from 'react';
import type { Catalog } from '../../api/refinement';
import type { CreateJobRequest } from '../../api/types';
import { resolveRemember, useArchivePreferences, type RememberControl } from '../archive/preferences';
import { useCatalogs } from '../refinement/queries';
import { useTaggingPreferences } from '../tagging/preferences';
import {
  ARCHIVE_ALBUMS_STORAGE_KEY,
  DEFAULT_ARCHIVE_ALBUMS_FORM,
  needsCatalogs,
  parseStoredArchiveAlbumsForm,
  serializeArchiveAlbumsForm,
  type ArchiveAlbumsForm,
} from './options';

/** What the user changed in this form. Nothing reaches the server until a job is submitted. */
interface Draft extends Partial<Pick<ArchiveAlbumsForm, 'updateCue' | 'attachmentPolicy' | 'matchMode'>> {
  customTemplate?: string;
  remember?: boolean;
  catalogs?: Catalog[];
  rememberSources?: boolean;
  preferCache?: boolean;
}

export function useArchiveAlbumsForm(enabled: boolean) {
  const preferences = useArchivePreferences(enabled);
  const sourcePreferences = useTaggingPreferences(enabled);
  const catalogs = useCatalogs();
  const [stored, setStored] = useLocalStorage({
    key: ARCHIVE_ALBUMS_STORAGE_KEY,
    defaultValue: DEFAULT_ARCHIVE_ALBUMS_FORM,
    serialize: serializeArchiveAlbumsForm,
    deserialize: parseStoredArchiveAlbumsForm,
    getInitialValueInEffect: false,
  });
  const [draft, setDraft] = useState<Draft>({});
  const saved = preferences.data?.album_directory_template;
  const savedSources = sourcePreferences.data?.catalogs ?? undefined;
  const form: ArchiveAlbumsForm = {
    ...stored,
    updateCue: draft.updateCue,
    attachmentPolicy: draft.attachmentPolicy,
    matchMode: draft.matchMode ?? preferences.data?.match_mode ?? DEFAULT_ARCHIVE_ALBUMS_FORM.matchMode,
    preferCache: draft.preferCache ?? DEFAULT_ARCHIVE_ALBUMS_FORM.preferCache,
    customTemplate: draft.customTemplate ?? saved ?? DEFAULT_ARCHIVE_ALBUMS_FORM.customTemplate,
    catalogs: draft.catalogs ?? savedSources ?? DEFAULT_ARCHIVE_ALBUMS_FORM.catalogs,
  };
  const preferencesPending = enabled && preferences.isPending;
  const template = resolveRemember(draft.remember, saved);
  const sourcesNeeded = needsCatalogs(form);

  function setForm(next: ArchiveAlbumsForm) {
    if (next.destination !== stored.destination || next.preset !== stored.preset || next.lookupAlbumInfo !== stored.lookupAlbumInfo) {
      setStored(next);
    }
    setDraft((current) => ({
      ...current,
      updateCue: next.updateCue,
      attachmentPolicy: next.attachmentPolicy,
      preferCache: next.preferCache,
      ...(next.matchMode === form.matchMode ? {} : { matchMode: next.matchMode }),
      ...(next.customTemplate === form.customTemplate ? {} : { customTemplate: next.customTemplate }),
      ...(next.catalogs === form.catalogs || next.catalogs === null ? {} : { catalogs: next.catalogs }),
    }));
  }

  const remember: RememberControl = {
    checked: template.checked,
    disabled: preferencesPending,
    onChange: (checked) => setDraft((current) => ({ ...current, remember: checked })),
  };

  const sources: RememberControl = {
    checked: draft.rememberSources ?? savedSources !== undefined,
    disabled: sourcePreferences.isPending,
    onChange: (checked) => setDraft((current) => ({ ...current, rememberSources: checked })),
  };

  // If the saved source order is unavailable, only send an explicit opt-in or opt-out.
  const sourcesRequest = draft.rememberSources ?? (savedSources === undefined ? undefined : true);
  const rememberRequest: Pick<CreateJobRequest, 'remember_directory_template' | 'remember_sources'> = {
    ...(form.preset === 'custom' && template.request !== undefined ? { remember_directory_template: template.request } : {}),
    ...(sourcesNeeded && sourcesRequest !== undefined ? { remember_sources: sourcesRequest } : {}),
  };
  const awaitingPreferences = (preferencesPending && (form.preset === 'custom' || sourcesNeeded))
    || (sourcesNeeded && (sourcePreferences.isPending || !catalogs.isSuccess));

  return { form, setForm, remember, sources, rememberRequest, awaitingPreferences, available: catalogs.data };
}
