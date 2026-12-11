import { useCallback } from 'react';
import { useTranslation } from 'react-i18next';

/** Names a root-relative folder, with the music root spelled out. */
export function useFolderLabel(): (directory: string) => string {
  const { t } = useTranslation();
  return useCallback((directory: string) => (directory === '' ? t('directoryPicker.root') : `/${directory}`), [t]);
}
