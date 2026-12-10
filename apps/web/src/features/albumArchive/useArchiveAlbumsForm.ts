import { useLocalStorage } from '@mantine/hooks';
import { ARCHIVE_ALBUMS_STORAGE_KEY, DEFAULT_ARCHIVE_ALBUMS_FORM, parseStoredArchiveAlbumsForm } from './options';

export function useArchiveAlbumsForm() {
  return useLocalStorage({
    key: ARCHIVE_ALBUMS_STORAGE_KEY,
    defaultValue: DEFAULT_ARCHIVE_ALBUMS_FORM,
    serialize: JSON.stringify,
    deserialize: parseStoredArchiveAlbumsForm,
    getInitialValueInEffect: false,
  });
}
