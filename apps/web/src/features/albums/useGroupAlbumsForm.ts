import { useLocalStorage } from '@mantine/hooks';
import { useState } from 'react';
import {
  DEFAULT_GROUP_ALBUMS_FORM,
  GROUP_ALBUMS_STORAGE_KEY,
  parseStoredGroupAlbumsForm,
  serializeGroupAlbumsForm,
  type GroupAlbumsForm,
} from './options';

/**
 * Remembers the destination and release mode. The extra link folder, CUE and attachment options belong to one job.
 */
export function useGroupAlbumsForm() {
  const [stored, setStored] = useLocalStorage({
    key: GROUP_ALBUMS_STORAGE_KEY,
    defaultValue: DEFAULT_GROUP_ALBUMS_FORM,
    serialize: serializeGroupAlbumsForm,
    deserialize: parseStoredGroupAlbumsForm,
    getInitialValueInEffect: false,
  });
  const [draft, setDraft] = useState<Pick<GroupAlbumsForm, 'additionalDirectory' | 'attachmentPolicy' | 'updateCue'>>({
    additionalDirectory: DEFAULT_GROUP_ALBUMS_FORM.additionalDirectory,
  });

  const form: GroupAlbumsForm = { ...stored, ...draft };

  function setForm(next: GroupAlbumsForm) {
    setStored(next);
    setDraft({ additionalDirectory: next.additionalDirectory, attachmentPolicy: next.attachmentPolicy, updateCue: next.updateCue });
  }

  function resetDraft() {
    setDraft({ additionalDirectory: DEFAULT_GROUP_ALBUMS_FORM.additionalDirectory });
  }

  return [form, setForm, resetDraft] as const;
}
