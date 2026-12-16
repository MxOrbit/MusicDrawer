import type { TFunction } from 'i18next';

/** Formats a source folder the way job folders are shown. */
export function sourceFolderLabel(t: TFunction, directory: string): string {
  return directory === '' ? t('directoryPicker.root') : `/${directory}`;
}
