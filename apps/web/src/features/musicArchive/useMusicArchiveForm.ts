import { useState } from 'react';
import type { ArchivePreferences, CreateJobRequest, MusicArchiveOptions, TaggingPreferences } from '../../api/types';
import { resolveRemember, useArchivePreferences, type RememberControl } from '../archive/preferences';
import { useCatalogs } from '../refinement/queries';
import { useTaggingPreferences } from '../tagging/preferences';
import {
  defaultMusicArchiveForm, isMusicArchiveFormValid, needsCatalogs, toMusicArchiveForm, toMusicArchiveOptions,
  usesOnlineAlbumMetadata, type MusicArchiveForm,
} from './options';

type RememberKey = 'album_directory_template' | 'album_filename_template' | 'track_directory_template' | 'track_filename_template' | 'sources' | 'match_mode';
export type ArchiveMemory = Record<RememberKey, RememberControl>;

function initialForm(preferences?: ArchivePreferences, catalogs?: TaggingPreferences['catalogs']): MusicArchiveForm {
  const form = defaultMusicArchiveForm();
  form.albums.catalogs = catalogs ?? null;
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
  const [draft, setDraft] = useState<MusicArchiveForm>();
  const [choices, setChoices] = useState<Partial<Record<RememberKey, boolean>>>({});
  const [loaded, setLoaded] = useState(false);
  const preferences = useArchivePreferences(enabled && !loaded);
  const sources = useTaggingPreferences(enabled && !loaded);
  const catalogs = useCatalogs();
  const pending = preferences.pending || sources.pending;
  const savedSources = sources.data?.catalogs;
  const form = draft ?? initialForm(preferences.data, savedSources);
  const online = needsCatalogs(form);
  const rememberRequest: Partial<CreateJobRequest> = {};

  function control(key: RememberKey, effective: boolean): RememberControl {
    const saved = key === 'sources' ? savedSources : preferences.data?.[key];
    const value = resolveRemember(choices[key], saved != null);
    if (enabled && !pending && effective && value !== undefined) rememberRequest[`remember_${key}`] = value;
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
    match_mode: control('match_mode', online && !usesOnlineAlbumMetadata(form.albums)),
  };

  function load(options: MusicArchiveOptions | undefined) {
    setDraft((current) => options === undefined ? undefined : toMusicArchiveForm({
      ...options, mode: current?.mode ?? form.mode, include_target_extras: false,
    }));
    setChoices({});
    setLoaded(options !== undefined);
  }

  return {
    form, setForm: setDraft, load, remember, pending, rememberRequest,
    ready: !pending && (!online || catalogs.isSuccess),
    valid: isMusicArchiveFormValid(form, catalogs.data, scopeDirectory),
    options: toMusicArchiveOptions(form, catalogs.data, sourceDirectory),
  };
}
