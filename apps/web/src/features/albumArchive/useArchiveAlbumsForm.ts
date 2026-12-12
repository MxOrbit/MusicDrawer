import { useLocalStorage } from '@mantine/hooks';
import { useState } from 'react';
import type { CreateJobRequest } from '../../api/types';
import { resolveRemember, useArchivePreferences, type RememberControl } from '../archive/preferences';
import {
  ARCHIVE_ALBUMS_STORAGE_KEY,
  DEFAULT_ARCHIVE_ALBUMS_FORM,
  parseStoredArchiveAlbumsForm,
  serializeArchiveAlbumsForm,
  type ArchiveAlbumsForm,
} from './options';

interface Draft {
  customTemplate?: string;
  remember?: boolean;
}

export function useArchiveAlbumsForm(enabled: boolean) {
  const preferences = useArchivePreferences(enabled);
  const [stored, setStored] = useLocalStorage({
    key: ARCHIVE_ALBUMS_STORAGE_KEY,
    defaultValue: DEFAULT_ARCHIVE_ALBUMS_FORM,
    serialize: serializeArchiveAlbumsForm,
    deserialize: parseStoredArchiveAlbumsForm,
    getInitialValueInEffect: false,
  });
  const [draft, setDraft] = useState<Draft>({});
  const saved = preferences.data?.album_directory_template;
  const form: ArchiveAlbumsForm = {
    ...stored,
    customTemplate: draft.customTemplate ?? saved ?? DEFAULT_ARCHIVE_ALBUMS_FORM.customTemplate,
  };
  const preferencesPending = enabled && preferences.isPending;
  const template = resolveRemember(draft.remember, saved);

  function setForm(next: ArchiveAlbumsForm) {
    if (next.destination !== stored.destination || next.preset !== stored.preset) {
      setStored(next);
    }
    if (next.customTemplate !== form.customTemplate) {
      setDraft((current) => ({ ...current, customTemplate: next.customTemplate }));
    }
  }

  const remember: RememberControl = {
    checked: template.checked,
    disabled: preferencesPending,
    onChange: (checked) => setDraft((current) => ({ ...current, remember: checked })),
  };

  const rememberRequest: Pick<CreateJobRequest, 'remember_directory_template'> =
    form.preset === 'custom' && template.request !== undefined ? { remember_directory_template: template.request } : {};
  const awaitingPreferences = preferencesPending && form.preset === 'custom';

  return { form, setForm, remember, rememberRequest, awaitingPreferences };
}
