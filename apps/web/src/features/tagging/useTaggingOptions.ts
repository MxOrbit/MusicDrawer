import { useLocalStorage } from '@mantine/hooks';
import { DEFAULT_TAGGING_OPTIONS, parseStoredTaggingOptions, TAGGING_STORAGE_KEY } from './options';

export function useTaggingOptions() {
  return useLocalStorage({
    key: TAGGING_STORAGE_KEY,
    defaultValue: DEFAULT_TAGGING_OPTIONS,
    serialize: JSON.stringify,
    deserialize: parseStoredTaggingOptions,
    getInitialValueInEffect: false,
  });
}
