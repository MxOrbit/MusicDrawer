import { useState } from 'react';
import type { ArchivePreferences, CreateJobRequest } from '../../api/types';
import { useArchivePreferences, type RememberControl } from '../archive/preferences';
import { useCatalogs } from '../refinement/queries';
import { useTaggingPreferences } from '../tagging/preferences';
import { defaultMusicArchiveForm, isMusicArchiveFormValid, needsCatalogs, toMusicArchiveOptions, type MusicArchiveForm } from './options';

type RememberKey = 'album_directory_template' | 'album_filename_template' | 'track_directory_template' | 'track_filename_template' | 'sources';
export type ArchiveMemory = Record<RememberKey, RememberControl>;

function initialForm(preferences?: ArchivePreferences): MusicArchiveForm {
  const form = defaultMusicArchiveForm();
  if (!preferences) return form;
  for (const kind of ['album', 'track'] as const) {
    const rule = kind === 'album' ? form.albums : form.tracks;
    rule.customFolder = preferences[`${kind}_directory_template`] ?? rule.customFolder;
    rule.customName = preferences[`${kind}_filename_template`] ?? rule.customName;
    rule.fallbackFolder = preferences[`${kind}_fallback_directory`] ?? null;
    rule.skipMissingName = preferences[`${kind}_skip_missing_filename`] ?? false;
  }
  form.albums.matchMode = preferences.match_mode ?? 'strict';
  return form;
}

export function useMusicArchiveForm(enabled: boolean, sourceDirectory?: string, scopeDirectory = sourceDirectory) {
  const preferences = useArchivePreferences(enabled);
  const sources = useTaggingPreferences(enabled);
  const catalogs = useCatalogs();
  const [draft, setDraft] = useState<MusicArchiveForm>();
  const [choices, setChoices] = useState<Partial<Record<RememberKey, boolean>>>({});
  const pending = enabled && (preferences.isPending || sources.isPending);
  const savedSources = sources.data?.catalogs;
  const form = draft ?? initialForm(preferences.data);
  if (!draft) form.albums.catalogs = savedSources ?? null;
  const online = needsCatalogs(form);
  const rememberRequest: Partial<CreateJobRequest> = {};

  function control(key: RememberKey, effective: boolean): RememberControl {
    const saved = key === 'sources' ? savedSources : preferences.data?.[key];
    const value = choices[key] ?? (saved != null ? true : undefined);
    if (effective && value !== undefined) rememberRequest[`remember_${key}`] = value;
    return {
      checked: value ?? false,
      disabled: pending,
      onChange: (checked) => setChoices((previous) => ({ ...previous, [key]: checked })),
    };
  }

  const remember: ArchiveMemory = {
    album_directory_template: control('album_directory_template', form.albums.enabled && form.albums.layout === 'custom'),
    album_filename_template: control('album_filename_template', form.albums.enabled && form.albums.filename === 'custom'),
    track_directory_template: control('track_directory_template', form.tracks.enabled && form.tracks.layout === 'custom'),
    track_filename_template: control('track_filename_template', form.tracks.enabled && form.tracks.filename === 'custom'),
    sources: control('sources', online),
  };
  return {
    form, setForm: setDraft, remember, pending, rememberRequest,
    ready: !pending && (!online || catalogs.isSuccess),
    valid: isMusicArchiveFormValid(form, catalogs.data, scopeDirectory),
    options: toMusicArchiveOptions(form, catalogs.data, sourceDirectory),
  };
}
