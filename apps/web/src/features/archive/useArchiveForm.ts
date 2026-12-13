import { useLocalStorage } from '@mantine/hooks';
import { useState } from 'react';
import type { CreateJobRequest } from '../../api/types';
import {
  ARCHIVE_STORAGE_KEY,
  DEFAULT_ARCHIVE_FORM,
  parseStoredArchiveForm,
  serializeArchiveForm,
  type ArchiveForm,
} from './options';
import { resolveRemember, useArchivePreferences, type RememberControl } from './preferences';

interface Draft extends Pick<ArchiveForm, 'updateCue'> {
  customFolders?: string;
  filenameTemplate?: string;
  rememberFolders?: boolean;
  rememberFilename?: boolean;
}

export function useArchiveForm(enabled: boolean) {
  const preferences = useArchivePreferences(enabled);
  const [stored, setStored] = useLocalStorage({
    key: ARCHIVE_STORAGE_KEY,
    defaultValue: DEFAULT_ARCHIVE_FORM,
    serialize: serializeArchiveForm,
    deserialize: parseStoredArchiveForm,
    getInitialValueInEffect: false,
  });
  const [draft, setDraft] = useState<Draft>({});
  const savedFolders = preferences.data?.track_directory_template;
  const savedFilename = preferences.data?.track_filename_template;
  const form: ArchiveForm = {
    ...stored,
    updateCue: draft.updateCue,
    customFolders: draft.customFolders ?? savedFolders ?? DEFAULT_ARCHIVE_FORM.customFolders,
    filenameTemplate: draft.filenameTemplate ?? savedFilename ?? DEFAULT_ARCHIVE_FORM.filenameTemplate,
  };
  const preferencesPending = enabled && preferences.isPending;
  const folders = resolveRemember(draft.rememberFolders, savedFolders);
  const filename = resolveRemember(draft.rememberFilename, savedFilename);

  function setForm(next: ArchiveForm) {
    const optionsChanged =
      next.destination !== stored.destination
      || next.layout !== stored.layout
      || next.renameFiles !== stored.renameFiles
      || next.includeAlbumTracks !== stored.includeAlbumTracks;
    if (optionsChanged) {
      setStored(next);
    }
    setDraft((current) => ({
      ...current,
      updateCue: next.updateCue,
      ...(next.customFolders === form.customFolders ? {} : { customFolders: next.customFolders }),
      ...(next.filenameTemplate === form.filenameTemplate ? {} : { filenameTemplate: next.filenameTemplate }),
    }));
  }

  const remember: { folders: RememberControl; filename: RememberControl } = {
    folders: {
      checked: folders.checked,
      disabled: preferencesPending,
      onChange: (rememberFolders) => setDraft((current) => ({ ...current, rememberFolders })),
    },
    filename: {
      checked: filename.checked,
      disabled: preferencesPending,
      onChange: (rememberFilename) => setDraft((current) => ({ ...current, rememberFilename })),
    },
  };

  const rememberRequest: Pick<CreateJobRequest, 'remember_directory_template' | 'remember_filename_template'> = {
    ...(form.layout === 'custom' && folders.request !== undefined ? { remember_directory_template: folders.request } : {}),
    ...(form.renameFiles && filename.request !== undefined ? { remember_filename_template: filename.request } : {}),
  };
  const awaitingPreferences = preferencesPending && (form.layout === 'custom' || form.renameFiles);

  return { form, setForm, remember, rememberRequest, awaitingPreferences };
}
