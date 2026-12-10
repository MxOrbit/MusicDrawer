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
 * Remembers the destination and link choice across jobs. The extra link folder is kept
 * only while the form is open, so a later job starts without it.
 */
export function useGroupAlbumsForm() {
  const [stored, setStored] = useLocalStorage({
    key: GROUP_ALBUMS_STORAGE_KEY,
    defaultValue: DEFAULT_GROUP_ALBUMS_FORM,
    serialize: serializeGroupAlbumsForm,
    deserialize: parseStoredGroupAlbumsForm,
    getInitialValueInEffect: false,
  });
  const [additionalDirectory, setAdditionalDirectory] = useState<string | null>(null);

  const form: GroupAlbumsForm = { ...stored, additionalDirectory };

  function setForm(next: GroupAlbumsForm) {
    setStored(next);
    setAdditionalDirectory(next.additionalDirectory);
  }

  function forgetAdditionalDirectory() {
    setAdditionalDirectory(null);
  }

  return [form, setForm, forgetAdditionalDirectory] as const;
}
