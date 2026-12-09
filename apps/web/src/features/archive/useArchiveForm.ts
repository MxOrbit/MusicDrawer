import { useLocalStorage } from '@mantine/hooks';
import { ARCHIVE_STORAGE_KEY, DEFAULT_ARCHIVE_FORM, parseStoredArchiveForm } from './options';

export function useArchiveForm() {
  return useLocalStorage({
    key: ARCHIVE_STORAGE_KEY,
    defaultValue: DEFAULT_ARCHIVE_FORM,
    serialize: JSON.stringify,
    deserialize: parseStoredArchiveForm,
    getInitialValueInEffect: false,
  });
}
